use std::process::ExitStatus;
use std::time::Duration;

use rustix::termios::{tcgetattr, LocalModes};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::time::{timeout, Instant};

use crate::common::mock_jenkins::{CapturedRequest, IncomingRequest, MockJenkinsServer, MockResponse};
use crate::shared::{isolated_unix_command, strip_ansi, IsolatedHome};

const PTY_ROWS: u16 = 32;
const PTY_COLS: u16 = 128;
const TERMIOS_POLL_INTERVAL: Duration = Duration::from_millis(10);
const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PTY_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_DIAGNOSTIC_CHARS: usize = 4096;

pub enum MockReply {
    Respond(MockResponse),
    Hold,
}

impl From<MockResponse> for MockReply {
    fn from(response: MockResponse) -> Self {
        Self::Respond(response)
    }
}

pub struct PtyExit {
    pub status_code: Option<i32>,
    pub raw_output: String,
    pub plain_output: String,
    pub recorded: Vec<CapturedRequest>,
    pub local_modes: LocalModes,
}

pub struct PtySession {
    pty: pty_process::Pty,
    child: Child,
    deadline: Instant,
    raw_output: Vec<u8>,
    cursor: usize,
    pty_eof: bool,
    exited: bool,
    recorded: Vec<CapturedRequest>,
    held_requests: Vec<IncomingRequest>,
}

fn is_pty_eof(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::EIO)
}

fn truncate_tail_chars(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let skip = total_chars - max_chars;
    let tail: String = text.chars().skip(skip).collect();
    format!("...(truncated {} chars)...\n{tail}", skip)
}

impl PtySession {
    pub fn spawn(home: &IsolatedHome, args: &[&str], extra_env: &[(&str, &str)], total_timeout: Duration) -> Self {
        let (pty, pts) = pty_process::open().expect("failed to allocate Linux PTY");
        pty.resize(pty_process::Size::new(PTY_ROWS, PTY_COLS))
            .expect("failed to resize Linux PTY");

        let tokio_cmd = isolated_unix_command(Some(home.path()), home.path(), args, extra_env);
        let child = pty_process::Command::from(tokio_cmd)
            .spawn(pts)
            .expect("failed to spawn jenkins CLI in PTY");

        Self {
            pty,
            child,
            deadline: Instant::now() + total_timeout,
            raw_output: Vec::new(),
            cursor: 0,
            pty_eof: false,
            exited: false,
            recorded: Vec::new(),
            held_requests: Vec::new(),
        }
    }

    pub fn new_plain_output(&self) -> String {
        strip_ansi(&String::from_utf8_lossy(&self.raw_output[self.cursor..]))
    }

    pub fn recorded_requests(&self) -> &[CapturedRequest] {
        &self.recorded
    }

    pub fn is_raw_key_mode(&self) -> bool {
        tcgetattr(&self.pty)
            .map(|termios| {
                !termios.local_modes.contains(LocalModes::ICANON) && !termios.local_modes.contains(LocalModes::ISIG)
            })
            .unwrap_or(false)
    }

    async fn append_pty_bytes_strict(&mut self, step_label: &str, chunk: &[u8]) {
        if self.raw_output.len() + chunk.len() > MAX_PTY_OUTPUT_BYTES {
            let remaining = MAX_PTY_OUTPUT_BYTES.saturating_sub(self.raw_output.len());
            self.raw_output.extend_from_slice(&chunk[..remaining]);
            self.kill_and_panic(
                step_label,
                &format!("PTY output exceeded {MAX_PTY_OUTPUT_BYTES}-byte limit"),
            )
            .await;
        }
        self.raw_output.extend_from_slice(chunk);
    }

    fn append_pty_bytes_capped(&mut self, chunk: &[u8]) -> bool {
        let remaining = MAX_PTY_OUTPUT_BYTES.saturating_sub(self.raw_output.len());
        if remaining == 0 {
            return false;
        }
        let take = remaining.min(chunk.len());
        self.raw_output.extend_from_slice(&chunk[..take]);
        take == chunk.len()
    }

    /// Advance the output cursor to the current tail and write bytes to the PTY.
    pub async fn send_bytes(&mut self, bytes: &[u8]) {
        self.cursor = self.raw_output.len();
        let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
            self.kill_and_panic("send_bytes", "session deadline exceeded before write")
                .await;
        };
        let write_res = timeout(remaining, async {
            self.pty.write_all(bytes).await?;
            self.pty.flush().await
        })
        .await;
        match write_res {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.kill_and_panic("send_bytes", &format!("PTY write failed: {error}"))
                    .await;
            }
            Err(_) => {
                self.kill_and_panic("send_bytes", "timed out writing to PTY").await;
            }
        }
    }

    /// Wait until `pred(self)` becomes true while concurrently serving mock HTTP requests
    /// and draining PTY output under the session's unified deadline.
    pub async fn wait_until<M, R, F>(
        &mut self,
        step_label: &str,
        server: &mut MockJenkinsServer,
        handler: &mut M,
        mut pred: F,
    ) where
        M: FnMut(&CapturedRequest) -> R,
        R: Into<MockReply>,
        F: FnMut(&Self) -> bool,
    {
        loop {
            if pred(self) {
                return;
            }
            let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
                self.kill_and_panic(step_label, "timed out before condition became true")
                    .await;
            };
            if let Some(status) = self
                .drive_once(step_label, remaining.min(TERMIOS_POLL_INTERVAL), server, handler)
                .await
            {
                self.drain_trailing_pty_best_effort(Duration::from_millis(500)).await;
                if pred(self) {
                    return;
                }
                self.panic_with_diagnostics(
                    step_label,
                    &format!("CLI exited unexpectedly with status {:?}", status.code()),
                );
            }
        }
    }

    /// Wait until newly arrived PTY output contains every expected marker AND the terminal
    /// has switched into key-reading mode (`!ICANON && !ISIG`), while concurrently serving mock HTTP.
    pub async fn wait_for_prompt_ready<M, R>(
        &mut self,
        step_label: &str,
        expected_markers: &[&str],
        server: &mut MockJenkinsServer,
        handler: &mut M,
    ) where
        M: FnMut(&CapturedRequest) -> R,
        R: Into<MockReply>,
    {
        self.wait_until(step_label, server, handler, |session| {
            session.matches_prompt_ready(expected_markers)
        })
        .await;
    }

    fn matches_prompt_ready(&self, expected_markers: &[&str]) -> bool {
        let new_plain = self.new_plain_output();
        expected_markers.iter().all(|marker| new_plain.contains(marker)) && self.is_raw_key_mode()
    }

    /// Send `Esc` to enter `dialoguer` vim mode, wait for the prompt redraw in new output,
    /// then send `q` to cancel/back out of the current `FuzzySelect` cleanly.
    pub async fn quit_fuzzy_select_via_vim<M, R>(
        &mut self,
        step_label: &str,
        redraw_marker: &str,
        server: &mut MockJenkinsServer,
        handler: &mut M,
    ) where
        M: FnMut(&CapturedRequest) -> R,
        R: Into<MockReply>,
    {
        self.send_bytes(b"\x1b").await;
        self.wait_for_prompt_ready(
            &format!("{step_label}: wait for vim redraw"),
            &[redraw_marker],
            server,
            handler,
        )
        .await;
        self.send_bytes(b"q").await;
    }

    /// Serve mock HTTP requests and drain PTY output until the child process exits within the deadline.
    pub async fn wait_for_exit<M, R>(mut self, server: &mut MockJenkinsServer, handler: &mut M) -> PtyExit
    where
        M: FnMut(&CapturedRequest) -> R,
        R: Into<MockReply>,
    {
        let status = loop {
            let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
                self.kill_and_panic("wait_for_exit", "timed out waiting for CLI exit")
                    .await;
            };
            if let Some(status) = self.drive_once("wait_for_exit", remaining, server, handler).await {
                break status;
            }
        };

        let drain_budget = self
            .deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default()
            .min(EXIT_DRAIN_TIMEOUT);
        self.drain_trailing_pty_strict(drain_budget).await;

        let local_modes = tcgetattr(&self.pty)
            .expect("failed to query PTY termios after child exit")
            .local_modes;
        let raw_output = String::from_utf8_lossy(&self.raw_output).into_owned();
        let plain_output = strip_ansi(&raw_output);
        let recorded = std::mem::take(&mut self.recorded);

        PtyExit {
            status_code: status.code(),
            raw_output,
            plain_output,
            recorded,
            local_modes,
        }
    }

    async fn drive_once<M, R>(
        &mut self,
        step_label: &str,
        wait_cap: Duration,
        server: &mut MockJenkinsServer,
        handler: &mut M,
    ) -> Option<ExitStatus>
    where
        M: FnMut(&CapturedRequest) -> R,
        R: Into<MockReply>,
    {
        let mut buf = [0u8; 4096];
        tokio::select! {
            biased;
            maybe_req = server.try_next_request(wait_cap) => {
                if let Some(req) = maybe_req {
                    let captured = CapturedRequest {
                        method: req.method.clone(),
                        path: req.path.clone(),
                        request_line: req.request_line.clone(),
                        headers: req.headers.clone(),
                        body: req.body.clone(),
                    };
                    let reply: MockReply = handler(&captured).into();
                    self.recorded.push(captured);
                    match reply {
                        MockReply::Respond(response) => req.respond(response),
                        MockReply::Hold => self.held_requests.push(req),
                    }
                }
                None
            }
            read_res = self.pty.read(&mut buf), if !self.pty_eof => {
                match read_res {
                    Ok(0) => self.pty_eof = true,
                    Ok(n) => self.append_pty_bytes_strict(step_label, &buf[..n]).await,
                    Err(err) if is_pty_eof(&err) => self.pty_eof = true,
                    Err(err) => {
                        self.kill_and_panic(step_label, &format!("PTY read error: {err}")).await;
                    }
                }
                None
            }
            status_res = self.child.wait() => {
                self.exited = true;
                Some(status_res.expect("failed waiting for PTY child process"))
            }
        }
    }

    async fn drain_trailing_pty_strict(&mut self, max_wait: Duration) {
        if self.pty_eof {
            return;
        }
        if max_wait.is_zero() {
            self.panic_with_diagnostics("drain_trailing_pty", "session deadline exhausted before draining PTY");
        }
        let drain_deadline = Instant::now() + max_wait;
        let mut buf = [0u8; 4096];
        while !self.pty_eof {
            let Some(remaining) = drain_deadline.checked_duration_since(Instant::now()) else {
                self.panic_with_diagnostics(
                    "drain_trailing_pty",
                    &format!("timed out draining PTY output after {max_wait:?}"),
                );
            };
            match timeout(remaining, self.pty.read(&mut buf)).await {
                Ok(Ok(0)) => self.pty_eof = true,
                Ok(Ok(n)) => self.append_pty_bytes_strict("drain_trailing_pty", &buf[..n]).await,
                Ok(Err(err)) if is_pty_eof(&err) => self.pty_eof = true,
                Ok(Err(err)) => {
                    self.panic_with_diagnostics("drain_trailing_pty", &format!("PTY read error after exit: {err}"));
                }
                Err(_) => {
                    self.panic_with_diagnostics(
                        "drain_trailing_pty",
                        &format!("timed out draining PTY output after {max_wait:?}"),
                    );
                }
            }
        }
    }

    async fn drain_trailing_pty_best_effort(&mut self, max_wait: Duration) {
        if self.pty_eof || max_wait.is_zero() {
            return;
        }
        let drain_deadline = Instant::now() + max_wait;
        let mut buf = [0u8; 4096];
        while !self.pty_eof {
            let Some(remaining) = drain_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match timeout(remaining, self.pty.read(&mut buf)).await {
                Ok(Ok(0)) => self.pty_eof = true,
                Ok(Ok(n)) => {
                    if !self.append_pty_bytes_capped(&buf[..n]) {
                        break;
                    }
                }
                Ok(Err(err)) if is_pty_eof(&err) => self.pty_eof = true,
                Ok(Err(_)) | Err(_) => break,
            }
        }
    }

    async fn kill_and_panic(&mut self, step_label: &str, reason: &str) -> ! {
        if !self.exited {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
            self.exited = true;
        }
        self.drain_trailing_pty_best_effort(Duration::from_millis(300)).await;
        self.panic_with_diagnostics(step_label, reason);
    }

    fn panic_with_diagnostics(&self, step_label: &str, reason: &str) -> ! {
        // Log only method + path (never Authorization/Cookie headers or credentials).
        let requests: Vec<String> = self
            .recorded
            .iter()
            .map(|req| format!("{} {}", req.method, req.path))
            .collect();
        let all_plain = truncate_tail_chars(
            &strip_ansi(&String::from_utf8_lossy(&self.raw_output)),
            MAX_DIAGNOSTIC_CHARS,
        );
        let new_plain = truncate_tail_chars(&self.new_plain_output(), MAX_DIAGNOSTIC_CHARS);
        panic!(
            "PTY test failed at [{step_label}]: {reason}\n\
             recorded requests (method + path): {requests:?}\n\
             --- new PTY output since cursor ---\n{new_plain}\n\
             --- full PTY output ---\n{all_plain}"
        );
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.start_kill();
            let _ = self.child.try_wait();
        }
    }
}
