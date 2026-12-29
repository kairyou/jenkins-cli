use std::path::Path;
#[cfg(unix)]
mod service_match_and_cookie;

#[cfg(unix)]
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

#[cfg(unix)]
use base64::engine::general_purpose::STANDARD;
#[cfg(unix)]
use base64::Engine;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::timeout;
#[cfg(unix)]
use tokio::time::Instant;

#[cfg(unix)]
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};

const CLI_BIN: &str = env!("CARGO_BIN_EXE_jenkins");
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct CliOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutput {
    pub fn stdout_plain(&self) -> String {
        strip_ansi(&self.stdout)
    }

    pub fn stderr_plain(&self) -> String {
        strip_ansi(&self.stderr)
    }
}

pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

type PipeReaderTask = JoinHandle<std::io::Result<Vec<u8>>>;

pub struct RunningCli {
    child: Child,
    stdout_task: Option<PipeReaderTask>,
    stderr_task: Option<PipeReaderTask>,
    exited: bool,
}

impl RunningCli {
    fn spawn(home_dir: Option<&Path>, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(CLI_BIN);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            cmd.env_clear();
            if let Some(home) = home_dir {
                cmd.env("HOME", home);
            }
            let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
            cmd.env("PATH", path);
            cmd.env("LANG", "en_US.UTF-8");
            cmd.env("LC_ALL", "en_US.UTF-8");
            cmd.env("NO_COLOR", "1");
            cmd.env("TERM", "xterm-256color");

            // SAFETY: `libc::setsid` is async-signal-safe and runs between `fork` and `exec`
            // in the child process to detach from any parent controlling `/dev/tty`, preventing
            // `crossterm` raw-mode calls in the background key listener from affecting the
            // developer's terminal.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        #[cfg(not(unix))]
        {
            let _ = home_dir;
            for key in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "NO_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
                "no_proxy",
                "JENKINS_DEBUG",
                "FORCE_UPDATE_CHECK",
                "TERM_PROGRAM",
                "TERM_PROGRAM_VERSION",
                "RUST_BACKTRACE",
            ] {
                cmd.env_remove(key);
            }
            cmd.env("NO_COLOR", "1");
        }

        for (key, value) in extra_env {
            cmd.env(key, value);
        }

        let mut child = cmd.spawn().expect("failed to spawn jenkins CLI binary");
        let stdout_task = child.stdout.take().map(|mut reader| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                reader.read_to_end(&mut buf).await?;
                Ok(buf)
            })
        });
        let stderr_task = child.stderr.take().map(|mut reader| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                reader.read_to_end(&mut buf).await?;
                Ok(buf)
            })
        });

        Self {
            child,
            stdout_task,
            stderr_task,
            exited: false,
        }
    }

    async fn collect_output(&mut self, status: ExitStatus) -> CliOutput {
        self.exited = true;
        let stdout = drain_task_strict("stdout", self.stdout_task.take(), PIPE_DRAIN_TIMEOUT).await;
        let stderr = drain_task_strict("stderr", self.stderr_task.take(), PIPE_DRAIN_TIMEOUT).await;
        CliOutput {
            status_code: status.code(),
            stdout,
            stderr,
        }
    }

    async fn terminate_and_collect(&mut self) -> (String, String) {
        if !self.exited {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
            self.exited = true;
        }
        let stdout = drain_task_best_effort("stdout", self.stdout_task.take(), Duration::from_millis(500)).await;
        let stderr = drain_task_best_effort("stderr", self.stderr_task.take(), Duration::from_millis(500)).await;
        (stdout, stderr)
    }

    pub async fn wait_within(mut self, max_wait: Duration) -> CliOutput {
        match timeout(max_wait, self.child.wait()).await {
            Ok(Ok(status)) => self.collect_output(status).await,
            Ok(Err(error)) => {
                let (stdout, stderr) = self.terminate_and_collect().await;
                panic!(
                    "failed waiting for CLI process: {error}\nstdout:\n{}\nstderr:\n{}",
                    strip_ansi(&stdout),
                    strip_ansi(&stderr)
                );
            }
            Err(_) => {
                let (stdout, stderr) = self.terminate_and_collect().await;
                panic!(
                    "CLI process timed out after {max_wait:?}\nstdout:\n{}\nstderr:\n{}",
                    strip_ansi(&stdout),
                    strip_ansi(&stderr)
                );
            }
        }
    }

    #[cfg(unix)]
    async fn timeout_with_mock_diagnostics(&mut self, max_wait: Duration, recorded: &[CapturedRequest]) -> ! {
        let (stdout, stderr) = self.terminate_and_collect().await;
        let summary: Vec<String> = recorded.iter().map(|r| format!("{} {}", r.method, r.path)).collect();
        panic!(
            "CLI process timed out after {max_wait:?}\nrecorded requests: {summary:?}\nstdout:\n{}\nstderr:\n{}",
            strip_ansi(&stdout),
            strip_ansi(&stderr)
        );
    }

    #[cfg(unix)]
    pub async fn run_with_mock<F>(
        mut self,
        server: &mut MockJenkinsServer,
        max_wait: Duration,
        mut handler: F,
    ) -> (CliOutput, Vec<CapturedRequest>)
    where
        F: FnMut(&CapturedRequest) -> MockResponse,
    {
        let deadline = Instant::now() + max_wait;
        let mut recorded: Vec<CapturedRequest> = Vec::new();

        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                self.timeout_with_mock_diagnostics(max_wait, &recorded).await;
            };

            tokio::select! {
                biased;
                maybe_req = server.try_next_request(remaining) => {
                    match maybe_req {
                        Some(req) => {
                            let captured = CapturedRequest {
                                method: req.method.clone(),
                                path: req.path.clone(),
                                request_line: req.request_line.clone(),
                                headers: req.headers.clone(),
                                body: req.body.clone(),
                            };
                            let reply = handler(&captured);
                            recorded.push(captured);
                            req.respond(reply);
                        }
                        None => {
                            self.timeout_with_mock_diagnostics(max_wait, &recorded).await;
                        }
                    }
                }
                status = self.child.wait() => {
                    let status = status.expect("failed waiting for CLI child process");
                    let output = self.collect_output(status).await;
                    return (output, recorded);
                }
            }
        }
    }
}

impl Drop for RunningCli {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.start_kill();
            let _ = self.child.try_wait();
        }
        if let Some(task) = self.stdout_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

async fn drain_task_strict(label: &str, task: Option<PipeReaderTask>, max_wait: Duration) -> String {
    let Some(mut handle) = task else {
        return String::new();
    };
    match timeout(max_wait, &mut handle).await {
        Ok(Ok(Ok(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Ok(Err(error))) => panic!("failed reading CLI {label} pipe: {error}"),
        Ok(Err(error)) => panic!("CLI {label} reader task failed: {error}"),
        Err(_) => {
            handle.abort();
            panic!("timed out draining CLI {label} pipe after {max_wait:?}");
        }
    }
}

async fn drain_task_best_effort(label: &str, task: Option<PipeReaderTask>, max_wait: Duration) -> String {
    let Some(mut handle) = task else {
        return String::new();
    };
    match timeout(max_wait, &mut handle).await {
        Ok(Ok(Ok(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
        Ok(Ok(Err(error))) => format!("<failed reading {label}: {error}>"),
        Ok(Err(error)) => format!("<{label} reader failed: {error}>"),
        Err(_) => {
            handle.abort();
            format!("<timed out draining {label}>")
        }
    }
}

/// Run CLI arguments that exit before accessing user HOME/config (safe on all platforms).
pub async fn run_cli_stateless(args: &[&str], max_wait: Duration) -> CliOutput {
    let temp = TempDir::new().expect("failed to create temporary cwd for CLI test");
    let home = if cfg!(unix) { Some(temp.path()) } else { None };
    RunningCli::spawn(home, temp.path(), args, &[])
        .wait_within(max_wait)
        .await
}

#[cfg(unix)]
pub struct IsolatedHome {
    dir: TempDir,
}

#[cfg(unix)]
impl IsolatedHome {
    pub fn new() -> Self {
        Self {
            dir: TempDir::new().expect("failed to create isolated HOME directory"),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join(".jenkins.toml")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().join(".jenkins-cli")
    }

    pub fn history_path(&self) -> PathBuf {
        self.data_dir().join("history.toml")
    }

    pub fn presets_path(&self) -> PathBuf {
        self.data_dir().join("presets.toml")
    }

    pub fn write_config(&self, content: &str) {
        std::fs::write(self.config_path(), content).expect("failed to write isolated .jenkins.toml");
    }

    pub fn write_default_config(&self) {
        self.write_config(
            r#"[config]
locale = "en-US"
check_update = false
"#,
        );
    }

    pub fn write_presets(&self, content: &str) {
        std::fs::create_dir_all(self.data_dir()).expect("failed to create isolated .jenkins-cli dir");
        std::fs::write(self.presets_path(), content).expect("failed to write isolated presets.toml");
    }

    pub fn spawn_cli(&self, args: &[&str], extra_env: &[(&str, &str)]) -> RunningCli {
        RunningCli::spawn(Some(self.dir.path()), self.dir.path(), args, extra_env)
    }

    pub async fn run_cli(&self, args: &[&str], extra_env: &[(&str, &str)], max_wait: Duration) -> CliOutput {
        self.spawn_cli(args, extra_env).wait_within(max_wait).await
    }
}

#[cfg(unix)]
pub fn parse_form_body(body: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    pairs.sort();
    pairs
}

#[cfg(unix)]
pub fn parse_cookie_header(header: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = header
        .split(';')
        .filter_map(|part| {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (name, value) = trimmed.split_once('=')?;
            Some((name.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    pairs.sort();
    pairs
}

#[cfg(unix)]
pub fn basic_auth_header(user: &str, token: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{user}:{token}")))
}
