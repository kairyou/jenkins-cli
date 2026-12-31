#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use base64::engine::general_purpose::STANDARD;
#[cfg(unix)]
use base64::Engine;
#[cfg(unix)]
use tempfile::TempDir;
#[cfg(unix)]
use tokio::process::Command;

pub const CLI_BIN: &str = env!("CARGO_BIN_EXE_jenkins");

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

#[cfg(unix)]
pub fn isolated_unix_command(
    home_dir: Option<&Path>,
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Command {
    let mut cmd = Command::new(CLI_BIN);
    cmd.args(args).current_dir(cwd).kill_on_drop(true).env_clear();
    if let Some(home) = home_dir {
        cmd.env("HOME", home);
    }
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    cmd.env("PATH", path);
    cmd.env("LANG", "en_US.UTF-8");
    cmd.env("LC_ALL", "en_US.UTF-8");
    cmd.env("NO_COLOR", "1");
    cmd.env("TERM", "xterm-256color");
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd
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

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.path().join(".jenkins.toml")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.dir.path().join(".jenkins-cli")
    }

    pub fn presets_path(&self) -> PathBuf {
        self.data_dir().join("presets.toml")
    }

    pub fn write_config(&self, content: &str) {
        std::fs::write(self.config_path(), content).expect("failed to write isolated .jenkins.toml");
    }

    pub fn write_presets(&self, content: &str) {
        std::fs::create_dir_all(self.data_dir()).expect("failed to create isolated .jenkins-cli dir");
        std::fs::write(self.presets_path(), content).expect("failed to write isolated presets.toml");
    }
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

#[cfg(unix)]
pub fn parse_form_body(body: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
    pairs.sort();
    pairs
}
