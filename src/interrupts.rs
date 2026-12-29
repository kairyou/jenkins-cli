// Ctrl+C handling and build cancellation flow.

use colored::Colorize;
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tokio::sync::{mpsc, Mutex, Notify};

use crate::i18n::macros::t;
use crate::jenkins::{
    client::{ActiveTarget, JenkinsClient, StopAttempt, TargetInspectError, TargetState},
    Event,
};
use crate::prompt;
use crate::spinner;
use crate::utils::{debug_enabled, debug_line, flush_stdin, prepare_terminal_for_exit, reset_terminal_line};

// Configuration constants.
const CTRL_C_DOUBLE_PRESS_WINDOW_MS: u64 = 500;
const CTRL_C_EVENT_DEDUPE_WINDOW_MS: u64 = 120;
const CANCEL_MAX_ATTEMPTS: u32 = 10;
const CANCEL_UNKNOWN_MAX_ATTEMPTS: u32 = 3;
const CANCEL_MAX_WAIT: tokio::time::Duration = tokio::time::Duration::from_secs(30);
const CANCEL_REQUEST_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(5);
const CANCEL_RETRY_DELAY_MS: u64 = 1000;
const CANCEL_VERIFY_DELAY_MS: u64 = 3000;

// Shared Ctrl+C context used by the build/queue cancellation prompt.
struct CtrlCContext {
    client: std::sync::Arc<tokio::sync::RwLock<JenkinsClient>>,
    event_sender: mpsc::Sender<Event>,
}

// Ctrl+C phase transitions:
// Idle -> Polling (queue/build polling begins)
// Polling -> Cancelling (user confirms cancel)
// Polling -> Idle (build/queue completes)
// Cancelling -> Idle (cancel flow ends or times out)
// Ctrl+C during Cancelling or a double-press anywhere forces immediate exit.
#[derive(Copy, Clone, PartialEq, Eq)]
#[repr(u8)]
pub enum CtrlCPhase {
    Idle = 0,
    Polling = 1,
    Cancelling = 2,
}

#[derive(Copy, Clone, PartialEq, Eq)]
#[repr(u8)]
enum CtrlCSource {
    Signal = 1,
    KeyListener = 2,
}

pub struct CtrlCControl {
    ctx: Mutex<Option<CtrlCContext>>,
    // Current input/cancel phase used by Ctrl+C handling.
    phase: AtomicU8,
    // Drives shutdown of the background key listener.
    app_running: AtomicBool,
    // Allows main to await completion of cancel flow.
    cancel_notify: Notify,
    // Used to dedupe duplicate Ctrl+C events from multiple sources.
    last_event_ms: std::sync::atomic::AtomicU64,
    last_event_source: AtomicU8,
    // Used to detect user-intended double Ctrl+C exit (on deduped events).
    last_press_ms: std::sync::atomic::AtomicU64,
}

impl CtrlCControl {
    fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            phase: AtomicU8::new(CtrlCPhase::Idle as u8),
            app_running: AtomicBool::new(true),
            cancel_notify: Notify::new(),
            last_event_ms: std::sync::atomic::AtomicU64::new(0),
            last_event_source: AtomicU8::new(0),
            last_press_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn set_phase(&self, phase: CtrlCPhase) {
        self.phase.store(phase as u8, Ordering::SeqCst);
    }

    /// Reset polling state only if no cancel flow is active.
    pub fn finish_polling(&self) {
        if self.phase() == CtrlCPhase::Polling {
            self.set_phase(CtrlCPhase::Idle);
        }
    }

    /// Current Ctrl+C phase used by handlers and the key listener.
    pub fn phase(&self) -> CtrlCPhase {
        match self.phase.load(Ordering::SeqCst) {
            1 => CtrlCPhase::Polling,
            2 => CtrlCPhase::Cancelling,
            _ => CtrlCPhase::Idle,
        }
    }

    pub fn phase_label(&self) -> &'static str {
        match self.phase() {
            CtrlCPhase::Idle => "idle",
            CtrlCPhase::Polling => "polling",
            CtrlCPhase::Cancelling => "cancelling",
        }
    }

    pub fn notify_cancel_waiters(&self) {
        self.cancel_notify.notify_waiters();
    }

    /// Block until the cancel flow has completed.
    pub async fn wait_for_cancel(&self) {
        self.cancel_notify.notified().await;
    }

    pub async fn set_ctx(
        &self,
        client: std::sync::Arc<tokio::sync::RwLock<JenkinsClient>>,
        event_sender: mpsc::Sender<Event>,
    ) {
        let mut guard = self.ctx.lock().await;
        *guard = Some(CtrlCContext { client, event_sender });
    }

    pub async fn get_ctx(&self) -> Option<(std::sync::Arc<tokio::sync::RwLock<JenkinsClient>>, mpsc::Sender<Event>)> {
        let guard = self.ctx.lock().await;
        guard
            .as_ref()
            .map(|state| (state.client.clone(), state.event_sender.clone()))
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    fn is_duplicate_event(&self, source: CtrlCSource, window_ms: u64) -> bool {
        let now_ms = Self::now_ms();
        let prev_ms = self.last_event_ms.load(Ordering::SeqCst);
        let prev_source = self.last_event_source.load(Ordering::SeqCst);
        let duplicated = prev_source != 0 && prev_source != source as u8 && now_ms.saturating_sub(prev_ms) <= window_ms;
        if !duplicated {
            self.last_event_ms.store(now_ms, Ordering::SeqCst);
            self.last_event_source.store(source as u8, Ordering::SeqCst);
        }
        duplicated
    }

    pub fn should_force_exit(&self, window_ms: u64) -> bool {
        let now_ms = Self::now_ms();
        let prev = self.last_press_ms.swap(now_ms, Ordering::SeqCst);
        now_ms.saturating_sub(prev) <= window_ms
    }

    pub fn reset_double_press(&self) {
        self.last_press_ms.store(0, Ordering::SeqCst);
    }

    /// Process a Ctrl+C event for dedupe and double-press force-exit.
    /// Returns `Some(true)` if this event should force exit, `Some(false)` for a fresh single press,
    /// or `None` if it is a duplicate event from another input source for the same keypress.
    fn classify_event(&self, source: CtrlCSource, dedupe_window_ms: u64, double_press_window_ms: u64) -> Option<bool> {
        if self.is_duplicate_event(source, dedupe_window_ms) {
            return None;
        }
        Some(self.should_force_exit(double_press_window_ms))
    }

    pub fn set_app_running(&self, running: bool) {
        self.app_running.store(running, Ordering::SeqCst);
    }

    pub fn app_running(&self) -> bool {
        self.app_running.load(Ordering::SeqCst)
    }
}

pub static CTRL_C: Lazy<CtrlCControl> = Lazy::new(CtrlCControl::new);

macro_rules! debug_ctrlc {
    ($($arg:tt)*) => {
        if debug_enabled() {
            debug_line(&format!(
                "[debug] ctrlc: {}",
                format_args!($($arg)*)
            ));
        }
    };
}

macro_rules! debug_cancel {
    ($($arg:tt)*) => {
        if debug_enabled() {
            debug_line(&format!(
                "[debug] cancel_build: {}",
                format_args!($($arg)*)
            ));
        }
    };
}

fn force_exit() -> ! {
    spinner::clear_active_spinner();
    prepare_terminal_for_exit();
    CTRL_C.notify_cancel_waiters();
    println!("Ctrl+C pressed again, exiting immediately.");
    std::process::exit(1);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseWaitOutcome {
    Paused,
    ForceExit,
    TimedOutOrClosed,
}

async fn wait_for_polling_pause(
    ctrl: &CtrlCControl,
    mut paused: tokio::sync::oneshot::Receiver<()>,
    ctrlc_rx: &mut mpsc::UnboundedReceiver<()>,
    wait_timeout: tokio::time::Duration,
    dedupe_window_ms: u64,
    double_press_window_ms: u64,
) -> PauseWaitOutcome {
    let deadline = tokio::time::sleep(wait_timeout);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            result = &mut paused => {
                return match result {
                    Ok(()) => PauseWaitOutcome::Paused,
                    Err(_) => PauseWaitOutcome::TimedOutOrClosed,
                };
            }
            _ = tokio::signal::ctrl_c() => {
                if ctrl.classify_event(CtrlCSource::Signal, dedupe_window_ms, double_press_window_ms) == Some(true) {
                    return PauseWaitOutcome::ForceExit;
                }
            }
            msg = ctrlc_rx.recv() => {
                if msg.is_some()
                    && ctrl.classify_event(CtrlCSource::KeyListener, dedupe_window_ms, double_press_window_ms)
                        == Some(true)
                {
                    return PauseWaitOutcome::ForceExit;
                }
            }
            _ = &mut deadline => {
                return PauseWaitOutcome::TimedOutOrClosed;
            }
        }
    }
}

/// Global Ctrl+C handler. During selection it lets dialoguer handle the interrupt.
/// During build/queue it asks whether to cancel and then exits.
pub async fn handle_ctrl_c(mut ctrlc_rx: mpsc::UnboundedReceiver<()>) {
    use tokio::signal;

    // Central Ctrl+C loop:
    // - Selection/idle phase: translate Ctrl+C into prompt back navigation when possible.
    // - Polling/cancelling phase: prompt for build cancellation and support force-exit.
    loop {
        let source = tokio::select! {
            _ = signal::ctrl_c() => Some(CtrlCSource::Signal),
            msg = ctrlc_rx.recv() => msg.map(|_| CtrlCSource::KeyListener),
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(100)) => None,
        };

        let Some(source) = source else {
            continue;
        };

        let Some(is_double_press) =
            CTRL_C.classify_event(source, CTRL_C_EVENT_DEDUPE_WINDOW_MS, CTRL_C_DOUBLE_PRESS_WINDOW_MS)
        else {
            debug_ctrlc!("deduped duplicate event, phase={}", CTRL_C.phase_label());
            continue;
        };

        if CTRL_C.phase() == CtrlCPhase::Cancelling || is_double_press {
            force_exit();
        }

        if CTRL_C.phase() != CtrlCPhase::Polling {
            if prompt::is_prompting() {
                #[cfg(windows)]
                {
                    debug_ctrlc!("received during prompt, requesting back");
                    prompt::request_prompt_back();
                }
                #[cfg(not(windows))]
                {
                    debug_ctrlc!("received during prompt, waiting for dialoguer interrupt");
                }
                // Prompt stage behavior:
                // - single press: back
                // - double press (deduped): force exit (handled above)
                continue;
            }
            continue;
        }

        debug_ctrlc!("received, phase={}", CTRL_C.phase_label());

        let (client, event_sender) = match CTRL_C.get_ctx().await {
            Some(ctx) => ctx,
            None => continue,
        };

        // Wait for in-flight polling output and spinner cleanup before drawing the prompt.
        // While waiting, still observe Ctrl+C so an intentional rapid double-press force-exits
        // while slower/duplicate presses do not queue phantom prompts.
        let (acknowledged, paused) = tokio::sync::oneshot::channel();
        if event_sender.send(Event::StopSpinner(acknowledged)).await.is_err() {
            continue;
        }
        match wait_for_polling_pause(
            &CTRL_C,
            paused,
            &mut ctrlc_rx,
            std::time::Duration::from_secs(35),
            CTRL_C_EVENT_DEDUPE_WINDOW_MS,
            CTRL_C_DOUBLE_PRESS_WINDOW_MS,
        )
        .await
        {
            PauseWaitOutcome::Paused => {}
            PauseWaitOutcome::ForceExit => force_exit(),
            PauseWaitOutcome::TimedOutOrClosed => {
                let _ = event_sender.send(Event::ResumeSpinner).await;
                continue;
            }
        }
        let prompt = t!("cancel-build-prompt").red().bold().to_string();
        let confirm = prompt::handle_confirm(prompt::with_prompt_kind(prompt::PromptKind::Confirm, || {
            flush_stdin();
            dialoguer::Confirm::new().with_prompt(prompt).default(false).interact()
        }));

        let Some(confirm) = confirm else {
            force_exit();
        };

        if !confirm {
            CTRL_C.reset_double_press();
            let _ = event_sender.send(Event::ResumeSpinner).await;
            spinner::resume_active_spinner();
            continue;
        }

        // Fix the target snapshot before signalling polling to exit so subsequent
        // cancel/verify requests cannot drift to another build if polling moves on.
        let target_snapshot = {
            let guard = client.read().await;
            guard.snapshot_active_target()
        };
        CTRL_C.set_phase(CtrlCPhase::Cancelling);
        let _ = event_sender.send(Event::CancelPolling).await;
        println!("{}", t!("cancelling-build").yellow());
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = cancel_running_build(client, target_snapshot).await;
            let _ = done_tx.send(());
        });
        tokio::select! {
          _ = signal::ctrl_c() => {
              CTRL_C.set_phase(CtrlCPhase::Idle);
              force_exit();
          },
          _ = ctrlc_rx.recv() => {
              CTRL_C.set_phase(CtrlCPhase::Idle);
              force_exit();
          },
          _ = tokio::time::sleep(tokio::time::Duration::from_secs(60)) => {
              CTRL_C.set_phase(CtrlCPhase::Idle);
              eprintln!("{}", t!("cancel-build-unconfirmed").yellow());
          },
          _ = &mut done_rx => {
              // Cancellation completed (or timed out internally)
          }
        }

        CTRL_C.set_phase(CtrlCPhase::Idle);
        spinner::clear_active_spinner();
        prepare_terminal_for_exit();
        CTRL_C.notify_cancel_waiters();
        println!("{}", t!("bye"));
        std::process::exit(0);
    }
}

pub async fn spawn_ctrl_c_key_listener(sender: mpsc::UnboundedSender<()>) {
    tokio::task::spawn_blocking(move || {
        use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
        use std::time::Duration;

        // Dedicated raw-mode listener for polling/cancelling phases.
        loop {
            let input_guard = prompt::lock_terminal_input();
            let raw_enabled = crossterm::terminal::is_raw_mode_enabled().unwrap_or(false);
            if !CTRL_C.app_running() {
                if raw_enabled {
                    let _ = crossterm::terminal::disable_raw_mode();
                }
                break;
            }
            if matches!(CTRL_C.phase(), CtrlCPhase::Polling | CtrlCPhase::Cancelling) {
                if prompt::is_prompting() {
                    drop(input_guard);
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                if !raw_enabled {
                    let _ = crossterm::terminal::enable_raw_mode();
                    debug_ctrlc!("key listener: raw enabled");
                }

                if let Ok(true) = event::poll(Duration::from_millis(100)) {
                    if let Ok(Event::Key(key_event)) = event::read() {
                        if key_event.kind == KeyEventKind::Press {
                            let is_ctrl_c = matches!(key_event.code, KeyCode::Char('\u{3}'))
                                || (matches!(key_event.code, KeyCode::Char('c' | 'C'))
                                    && key_event.modifiers.contains(KeyModifiers::CONTROL));
                            if is_ctrl_c {
                                debug_ctrlc!("key listener: detected");
                                if CTRL_C.phase() == CtrlCPhase::Cancelling {
                                    force_exit();
                                }
                                let _ = sender.send(());
                            }
                        }
                    }
                }
            } else {
                if raw_enabled {
                    let _ = crossterm::terminal::disable_raw_mode();
                    debug_ctrlc!("key listener: raw disabled");
                }
                drop(input_guard);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelOutcome {
    Cancelled,
    AlreadyCompleted,
    PermissionDenied,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct CancelConfig {
    max_attempts: u32,
    unknown_max_attempts: u32,
    max_wait: tokio::time::Duration,
    request_timeout: tokio::time::Duration,
    retry_delay_ms: u64,
    verify_delay_ms: u64,
}

impl Default for CancelConfig {
    fn default() -> Self {
        Self {
            max_attempts: CANCEL_MAX_ATTEMPTS,
            unknown_max_attempts: CANCEL_UNKNOWN_MAX_ATTEMPTS,
            max_wait: CANCEL_MAX_WAIT,
            request_timeout: CANCEL_REQUEST_TIMEOUT,
            retry_delay_ms: CANCEL_RETRY_DELAY_MS,
            verify_delay_ms: CANCEL_VERIFY_DELAY_MS,
        }
    }
}

fn finish_ok<T: std::fmt::Display>(msg: T) {
    spinner::clear_active_spinner();
    prepare_terminal_for_exit();
    println!("{msg}");
}

fn finish_err<T: std::fmt::Display>(msg: T) {
    spinner::clear_active_spinner();
    prepare_terminal_for_exit();
    eprintln!("{msg}");
}

/// Inspect target snapshot with a short timeout to avoid hanging the cancel flow.
async fn inspect_target_with_timeout(
    client: &JenkinsClient,
    target: &mut Option<ActiveTarget>,
    request_timeout: tokio::time::Duration,
) -> Result<TargetState, TargetInspectError> {
    match tokio::time::timeout(request_timeout, client.inspect_target(target)).await {
        Ok(result) => result,
        Err(_) => Err(TargetInspectError::Transient),
    }
}

/// Send a stop request for the fixed target snapshot with a timeout to prevent long stalls.
async fn stop_target_with_timeout(
    client: &JenkinsClient,
    target: &Option<ActiveTarget>,
    request_timeout: tokio::time::Duration,
) -> StopAttempt {
    match tokio::time::timeout(request_timeout, client.stop_target(target)).await {
        Ok(attempt) => attempt,
        Err(_) => StopAttempt::Uncertain,
    }
}

async fn cancel_running_build(
    client: std::sync::Arc<tokio::sync::RwLock<JenkinsClient>>,
    target: Option<ActiveTarget>,
) -> CancelOutcome {
    cancel_running_build_with_config(client, target, CancelConfig::default()).await
}

fn remaining_budget(deadline: tokio::time::Instant, cap: tokio::time::Duration) -> Option<tokio::time::Duration> {
    let remaining = deadline.checked_duration_since(tokio::time::Instant::now())?;
    if remaining.is_zero() {
        None
    } else {
        Some(remaining.min(cap))
    }
}

fn finish_timeout(stop_sent: bool) -> CancelOutcome {
    debug_cancel!("timed out cancelling target");
    if stop_sent {
        finish_err(t!("cancel-build-unconfirmed").yellow());
        return CancelOutcome::Unknown;
    }
    finish_err(t!("cancel-build-failed").red());
    CancelOutcome::Failed
}

async fn sleep_within_deadline(deadline: tokio::time::Instant, delay_ms: u64) -> bool {
    let Some(remaining) = remaining_budget(deadline, tokio::time::Duration::from_millis(delay_ms)) else {
        return false;
    };
    tokio::time::sleep(remaining).await;
    deadline > tokio::time::Instant::now()
}

async fn cancel_running_build_with_config(
    client: std::sync::Arc<tokio::sync::RwLock<JenkinsClient>>,
    mut target: Option<ActiveTarget>,
    config: CancelConfig,
) -> CancelOutcome {
    let client_guard = client.read().await;
    let deadline = tokio::time::Instant::now() + config.max_wait;
    // Keep strictly monotonic per-phase attempt budgets so a Queue -> Build promotion always
    // gets an independent stop budget while preventing any target from looping endlessly.
    let mut transient_attempts = 0u32;
    let mut queue_stop_attempts = 0u32;
    let mut build_stop_attempts = 0u32;
    let mut unknown_attempts = 0u32;
    let mut printed_build_id: Option<u32> = None;
    let mut stop_sent = false;
    let mut queue_cancel_accepted = false;

    debug_cancel!("start target={:?}", target);

    loop {
        let Some(inspect_timeout) = remaining_budget(deadline, config.request_timeout) else {
            return finish_timeout(stop_sent);
        };

        debug_cancel!(
            "checking target (transient={}/{}, queue_stops={}/{}, build_stops={}/{})",
            transient_attempts,
            config.max_attempts,
            queue_stop_attempts,
            config.max_attempts,
            build_stop_attempts,
            config.max_attempts
        );

        let state = match inspect_target_with_timeout(&client_guard, &mut target, inspect_timeout).await {
            Ok(state) => state,
            Err(TargetInspectError::PermissionDenied) => {
                debug_cancel!("permission denied querying target");
                finish_err(t!("cancel-build-failed").red());
                return CancelOutcome::PermissionDenied;
            }
            Err(TargetInspectError::Transient) => {
                debug_cancel!("transient error querying target");
                transient_attempts += 1;
                if transient_attempts >= config.max_attempts {
                    if stop_sent {
                        finish_err(t!("cancel-build-unconfirmed").yellow());
                        return CancelOutcome::Unknown;
                    }
                    finish_err(t!("cancel-build-failed").red());
                    return CancelOutcome::Failed;
                }
                if !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                    return finish_timeout(stop_sent);
                }
                continue;
            }
        };

        debug_cancel!("state={:?}", state);

        match state {
            TargetState::Cancelled { .. } => {
                finish_ok(t!("build-cancelled").green());
                return CancelOutcome::Cancelled;
            }
            TargetState::Completed { .. } => {
                finish_ok(t!("build-already-completed").yellow());
                return CancelOutcome::AlreadyCompleted;
            }
            TargetState::NotFoundNoMatchingBuild => {
                if queue_cancel_accepted {
                    finish_ok(t!("build-cancelled").green());
                    return CancelOutcome::Cancelled;
                }
                unknown_attempts += 1;
                if unknown_attempts >= config.unknown_max_attempts {
                    finish_err(t!("cancel-build-unconfirmed").yellow());
                    return CancelOutcome::Unknown;
                }
                if !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                    return finish_timeout(stop_sent);
                }
            }
            TargetState::Unknown => {
                unknown_attempts += 1;
                if unknown_attempts >= config.unknown_max_attempts {
                    finish_err(t!("cancel-build-unconfirmed").yellow());
                    return CancelOutcome::Unknown;
                }
                if !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                    return finish_timeout(stop_sent);
                }
            }
            TargetState::Queued { queue_id } => {
                if queue_stop_attempts >= config.max_attempts {
                    finish_err(t!("cancel-build-failed").red());
                    return CancelOutcome::Failed;
                }
                let Some(stop_timeout) = remaining_budget(deadline, config.request_timeout) else {
                    return finish_timeout(stop_sent);
                };
                let had_prior_queue_stop = queue_stop_attempts > 0;
                debug_cancel!("sending queue cancel for queue_id={}", queue_id);
                let attempt = stop_target_with_timeout(&client_guard, &target, stop_timeout).await;
                stop_sent = true;
                queue_stop_attempts += 1;
                match attempt {
                    StopAttempt::Accepted => {
                        queue_cancel_accepted = true;
                        if had_prior_queue_stop && !sleep_within_deadline(deadline, config.verify_delay_ms).await {
                            return finish_timeout(stop_sent);
                        }
                    }
                    StopAttempt::Uncertain => {
                        // Do not assume failure or success on 404/500/redirect/network uncertainty:
                        // re-inspect immediately on the first uncertain attempt in case the item
                        // raced into execution, and back off on repeated queued attempts.
                        if had_prior_queue_stop && !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                            return finish_timeout(stop_sent);
                        }
                    }
                    StopAttempt::PermissionDenied => {
                        finish_err(t!("cancel-build-failed").red());
                        return CancelOutcome::PermissionDenied;
                    }
                    StopAttempt::Failed => {
                        finish_err(t!("cancel-build-failed").red());
                        return CancelOutcome::Failed;
                    }
                }
            }
            TargetState::Running { id } => {
                queue_cancel_accepted = false;
                if let Some(num) = id {
                    if printed_build_id != Some(num) {
                        printed_build_id = Some(num);
                        spinner::clear_active_spinner();
                        reset_terminal_line();
                        println!("{}: {}", t!("current-build-id"), num.to_string().cyan().bold());
                    }
                }
                if build_stop_attempts >= config.max_attempts {
                    finish_err(t!("cancel-build-failed").red());
                    return CancelOutcome::Failed;
                }
                let Some(stop_timeout) = remaining_budget(deadline, config.request_timeout) else {
                    return finish_timeout(stop_sent);
                };
                let had_prior_build_stop = build_stop_attempts > 0;
                debug_cancel!("sending build stop for id={:?}", id);
                let attempt = stop_target_with_timeout(&client_guard, &target, stop_timeout).await;
                stop_sent = true;
                build_stop_attempts += 1;
                match attempt {
                    StopAttempt::Accepted => {
                        if had_prior_build_stop && !sleep_within_deadline(deadline, config.verify_delay_ms).await {
                            return finish_timeout(stop_sent);
                        }
                    }
                    StopAttempt::Uncertain => {
                        if had_prior_build_stop && !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                            return finish_timeout(stop_sent);
                        }
                    }
                    StopAttempt::PermissionDenied => {
                        finish_err(t!("cancel-build-failed").red());
                        return CancelOutcome::PermissionDenied;
                    }
                    StopAttempt::Failed => {
                        finish_err(t!("cancel-build-failed").red());
                        return CancelOutcome::Failed;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
