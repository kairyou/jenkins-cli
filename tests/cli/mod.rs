#[cfg(unix)]
mod cookie_concurrency;
#[cfg(unix)]
mod diagnostics;
#[cfg(unix)]
mod downstream_logs;
#[cfg(unix)]
mod history_and_presets_protection;
#[cfg(unix)]
mod history_concurrency;
#[cfg(unix)]
mod interrupts;
#[cfg(unix)]
mod job_parameters;
#[cfg(unix)]
mod persistence_reliability;
#[cfg(unix)]
mod presets_concurrency;
#[cfg(unix)]
mod project_filters;
#[cfg(unix)]
mod service_match_and_cookie;
mod shared;

pub use shared::strip_ansi;
#[cfg(unix)]
pub use shared::{basic_auth_header, parse_cookie_header, IsolatedHome};

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
#[cfg(not(unix))]
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio::time::timeout;
#[cfg(unix)]
use tokio::time::Instant;

#[cfg(unix)]
use crate::common::mock_jenkins::{CapturedRequest, MockJenkinsServer, MockResponse};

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

type PipeReaderTask = JoinHandle<std::io::Result<Vec<u8>>>;

pub struct RunningCli {
    child: Child,
    stdout_task: Option<PipeReaderTask>,
    stderr_task: Option<PipeReaderTask>,
    exited: bool,
}

impl RunningCli {
    fn spawn(home_dir: Option<&Path>, cwd: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Self {
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = shared::isolated_unix_command(home_dir, cwd, args, extra_env);
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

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
            cmd
        };

        #[cfg(not(unix))]
        let mut cmd = {
            let _ = home_dir;
            let mut cmd = Command::new(shared::CLI_BIN);
            cmd.args(args)
                .current_dir(cwd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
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
            for (key, value) in extra_env {
                cmd.env(key, value);
            }
            cmd
        };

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

    #[cfg(unix)]
    pub fn id(&self) -> Option<u32> {
        self.child.id()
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
impl IsolatedHome {
    pub fn history_path(&self) -> PathBuf {
        self.data_dir().join("history.toml")
    }

    pub fn write_default_config(&self) {
        self.write_config(
            r#"[config]
locale = "en-US"
check_update = false
"#,
        );
    }

    pub fn spawn_cli(&self, args: &[&str], extra_env: &[(&str, &str)]) -> RunningCli {
        RunningCli::spawn(Some(self.path()), self.path(), args, extra_env)
    }

    pub async fn run_cli(&self, args: &[&str], extra_env: &[(&str, &str)], max_wait: Duration) -> CliOutput {
        self.spawn_cli(args, extra_env).wait_within(max_wait).await
    }
}

#[cfg(unix)]
pub(crate) fn job_metadata_json(root: &str, name: &str) -> String {
    serde_json::json!({
        "name": name,
        "displayName": format!("Job {name}"),
        "url": format!("{root}/job/{name}/"),
        "_class": "hudson.model.FreeStyleProject"
    })
    .to_string()
}

#[cfg(unix)]
pub(crate) fn write_minimal_preset(home: &IsolatedHome, root: &str, job_name: &str) -> String {
    let job_url = format!("{root}/job/{job_name}");
    home.write_presets(&format!(
        r#"version = 2

[[jobs]]
service_url = "{root}"
job_url = "{job_url}"
job_name = "{job_name}"

[[jobs.presets]]
name = "release"
"#
    ));
    job_url
}

#[cfg(unix)]
pub(crate) fn assert_none_present(label: &str, text: &str, forbidden: &[&str]) {
    // Never echo canary values or full CLI output in failure messages.
    for (index, needle) in forbidden.iter().enumerate() {
        assert!(
            !text.contains(needle),
            "{label} contained forbidden marker at index {index}"
        );
    }
}

#[cfg(unix)]
pub fn parse_form_body(body: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    pairs.sort();
    pairs
}
