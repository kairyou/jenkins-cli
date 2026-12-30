use tokio::time::{Duration, Instant};

use super::target::{ActiveTarget, StopAttempt, TargetInspectError, TargetState};
use super::JenkinsClient;
use crate::utils::{debug_enabled, debug_line};

const CANCEL_MAX_ATTEMPTS: u32 = 10;
const CANCEL_UNKNOWN_MAX_ATTEMPTS: u32 = 3;
const CANCEL_MAX_WAIT: Duration = Duration::from_secs(30);
const CANCEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_RETRY_DELAY_MS: u64 = 1000;
const CANCEL_VERIFY_DELAY_MS: u64 = 3000;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CancelOutcome {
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
    max_wait: Duration,
    request_timeout: Duration,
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

enum StopStepResult {
    Continue { accepted: bool },
    Finish(CancelOutcome),
}

fn remaining_budget(deadline: Instant, cap: Duration) -> Option<Duration> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    if remaining.is_zero() {
        None
    } else {
        Some(remaining.min(cap))
    }
}

fn timeout_outcome(stop_sent: bool) -> CancelOutcome {
    debug_cancel!("timed out cancelling target");
    if stop_sent {
        CancelOutcome::Unknown
    } else {
        CancelOutcome::Failed
    }
}

async fn sleep_within_deadline(deadline: Instant, delay_ms: u64) -> bool {
    let Some(remaining) = remaining_budget(deadline, Duration::from_millis(delay_ms)) else {
        return false;
    };
    tokio::time::sleep(remaining).await;
    deadline > Instant::now()
}

pub(super) fn format_target_for_debug(target: &Option<ActiveTarget>) -> String {
    match target {
        None => "None".to_string(),
        Some(ActiveTarget::Queue(queue_id)) => format!("Queue({queue_id})"),
        Some(ActiveTarget::Build(_)) => "Build".to_string(),
    }
}

pub(super) fn format_state_for_debug(state: &TargetState) -> String {
    match state {
        TargetState::Queued { queue_id } => format!("Queued(queue_id={queue_id})"),
        TargetState::Running { id } => format!("Running(id={id:?})"),
        TargetState::Cancelled { id } => format!("Cancelled(id={id:?})"),
        TargetState::Completed { id, result } => {
            let safe_result = match result.as_deref() {
                Some(r @ ("SUCCESS" | "FAILURE" | "UNSTABLE" | "NOT_BUILT" | "ABORTED")) => r,
                Some(_) => "<other>",
                None => "<none>",
            };
            format!("Completed(id={id:?}, result={safe_result})")
        }
        TargetState::NotFoundNoMatchingBuild => "NotFoundNoMatchingBuild".to_string(),
        TargetState::Unknown => "Unknown".to_string(),
    }
}

impl JenkinsClient {
    /// Inspect target snapshot with a short timeout to avoid hanging the cancel flow.
    async fn inspect_target_with_timeout(
        &self,
        target: &mut Option<ActiveTarget>,
        request_timeout: Duration,
    ) -> Result<TargetState, TargetInspectError> {
        match tokio::time::timeout(request_timeout, self.inspect_target(target)).await {
            Ok(result) => result,
            Err(_) => Err(TargetInspectError::Transient),
        }
    }

    /// Send a stop request for the fixed target snapshot with a timeout to prevent long stalls.
    async fn stop_target_with_timeout(&self, target: &Option<ActiveTarget>, request_timeout: Duration) -> StopAttempt {
        match tokio::time::timeout(request_timeout, self.stop_target(target)).await {
            Ok(attempt) => attempt,
            Err(_) => StopAttempt::Uncertain,
        }
    }

    async fn execute_stop_step(
        &self,
        target: &Option<ActiveTarget>,
        running_build_id: Option<u32>,
        deadline: Instant,
        config: CancelConfig,
        phase_attempts: &mut u32,
        stop_sent: &mut bool,
    ) -> StopStepResult {
        if *phase_attempts >= config.max_attempts {
            return StopStepResult::Finish(CancelOutcome::Failed);
        }
        let Some(stop_timeout) = remaining_budget(deadline, config.request_timeout) else {
            return StopStepResult::Finish(timeout_outcome(*stop_sent));
        };
        match target {
            Some(ActiveTarget::Queue(queue_id)) => {
                debug_cancel!("sending queue cancel for queue_id={}", queue_id);
            }
            Some(ActiveTarget::Build(_)) => {
                debug_cancel!("sending build stop for id={:?}", running_build_id);
            }
            None => {}
        }
        let had_prior_stop = *phase_attempts > 0;
        let attempt = self.stop_target_with_timeout(target, stop_timeout).await;
        *stop_sent = true;
        *phase_attempts += 1;

        match attempt {
            StopAttempt::Accepted => {
                if had_prior_stop && !sleep_within_deadline(deadline, config.verify_delay_ms).await {
                    return StopStepResult::Finish(timeout_outcome(*stop_sent));
                }
                StopStepResult::Continue { accepted: true }
            }
            StopAttempt::Uncertain => {
                // Re-inspect immediately on the first uncertain attempt in case a queue item
                // raced into execution (404/500/redirect/network uncertainty), and back off on
                // repeated attempts for the same phase.
                if had_prior_stop && !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                    return StopStepResult::Finish(timeout_outcome(*stop_sent));
                }
                StopStepResult::Continue { accepted: false }
            }
            StopAttempt::PermissionDenied => StopStepResult::Finish(CancelOutcome::PermissionDenied),
            StopAttempt::Failed => StopStepResult::Finish(CancelOutcome::Failed),
        }
    }

    /// Cancel a fixed active-target snapshot using the default bounded retry and deadline policy.
    ///
    /// Operates purely on the caller-provided snapshot (promoting only a matching queue item into
    /// its own build) and notifies `on_build_id` once per distinct running build ID observed.
    pub(crate) async fn cancel_target_snapshot<F>(&self, target: Option<ActiveTarget>, on_build_id: F) -> CancelOutcome
    where
        F: FnMut(u32),
    {
        self.cancel_target_snapshot_with_config(target, CancelConfig::default(), on_build_id)
            .await
    }

    async fn cancel_target_snapshot_with_config<F>(
        &self,
        mut target: Option<ActiveTarget>,
        config: CancelConfig,
        mut on_build_id: F,
    ) -> CancelOutcome
    where
        F: FnMut(u32),
    {
        debug_cancel!("start target={}", format_target_for_debug(&target));

        if target.is_none() {
            debug_cancel!("no active target snapshot to cancel");
            return CancelOutcome::Unknown;
        }

        let deadline = Instant::now() + config.max_wait;
        // Keep strictly monotonic per-phase attempt budgets so a Queue -> Build promotion always
        // gets an independent stop budget while preventing any target from looping endlessly.
        let mut transient_attempts = 0u32;
        let mut queue_stop_attempts = 0u32;
        let mut build_stop_attempts = 0u32;
        let mut unknown_attempts = 0u32;
        let mut reported_build_id: Option<u32> = None;
        let mut stop_sent = false;
        let mut queue_cancel_accepted = false;

        loop {
            let Some(inspect_timeout) = remaining_budget(deadline, config.request_timeout) else {
                return timeout_outcome(stop_sent);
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

            let state = match self.inspect_target_with_timeout(&mut target, inspect_timeout).await {
                Ok(state) => state,
                Err(TargetInspectError::PermissionDenied) => {
                    debug_cancel!("permission denied querying target");
                    return CancelOutcome::PermissionDenied;
                }
                Err(TargetInspectError::Transient) => {
                    debug_cancel!("transient error querying target");
                    transient_attempts += 1;
                    if transient_attempts >= config.max_attempts {
                        return if stop_sent {
                            CancelOutcome::Unknown
                        } else {
                            CancelOutcome::Failed
                        };
                    }
                    if !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                        return timeout_outcome(stop_sent);
                    }
                    continue;
                }
            };

            debug_cancel!("state={}", format_state_for_debug(&state));

            match state {
                TargetState::Cancelled { .. } => return CancelOutcome::Cancelled,
                TargetState::Completed { .. } => return CancelOutcome::AlreadyCompleted,
                TargetState::NotFoundNoMatchingBuild if queue_cancel_accepted => return CancelOutcome::Cancelled,
                TargetState::NotFoundNoMatchingBuild | TargetState::Unknown => {
                    unknown_attempts += 1;
                    if unknown_attempts >= config.unknown_max_attempts {
                        return CancelOutcome::Unknown;
                    }
                    if !sleep_within_deadline(deadline, config.retry_delay_ms).await {
                        return timeout_outcome(stop_sent);
                    }
                }
                TargetState::Queued { .. } => {
                    match self
                        .execute_stop_step(
                            &target,
                            None,
                            deadline,
                            config,
                            &mut queue_stop_attempts,
                            &mut stop_sent,
                        )
                        .await
                    {
                        StopStepResult::Continue { accepted } => {
                            if accepted {
                                queue_cancel_accepted = true;
                            }
                        }
                        StopStepResult::Finish(outcome) => return outcome,
                    }
                }
                TargetState::Running { id } => {
                    queue_cancel_accepted = false;
                    if let Some(num) = id {
                        if reported_build_id != Some(num) {
                            reported_build_id = Some(num);
                            on_build_id(num);
                        }
                    }
                    if let StopStepResult::Finish(outcome) = self
                        .execute_stop_step(&target, id, deadline, config, &mut build_stop_attempts, &mut stop_sent)
                        .await
                    {
                        return outcome;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
