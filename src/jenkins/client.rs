use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;

// use super::{JenkinsJob, JenkinsResponse, JenkinsJobConfig, JenkinsJobParameter};
mod cancellation;
mod downstream;
mod jobs;
mod polling;
mod target;
mod transport;
mod url;

pub(crate) use self::cancellation::CancelOutcome;
pub(crate) use self::target::ActiveTarget;
use self::target::TargetTracker;
use crate::prompt;
use crate::{
    jenkins::{cookie::CookieStore, JenkinsJobParameter, ParamInfo},
    models::CookieRefreshConfig,
};

/// Configuration for the Jenkins client.
#[derive(Debug, Clone, Default)]
pub struct ClientConfig {
    /// HTTP request timeout in seconds (default: 30).
    pub timeout: Option<u64>,
    /// Follow detected downstream builds.
    pub follow_downstream: bool,
    // example:
    // pub max_retries: Option<u32>,
    // pub proxy: Option<String>,
    // pub verify_ssl: Option<bool>,
}

#[allow(dead_code)]
pub struct BuildStatus {
    pub building: bool,
    pub id: Option<u32>,
    pub last_build: Option<u32>,
    pub last_completed: Option<u32>,
    pub in_queue: bool,
}

#[doc(hidden)]
pub struct BranchOptionsInput<'a> {
    pub branches: &'a [String],
    pub default_branch: Option<&'a str>,
    pub current_branch: Option<&'a str>,
    pub manual_input: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PollEndReason {
    CancelledByUser,
    QueueItemCancelled,
}

impl std::fmt::Display for PollEndReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PollEndReason::CancelledByUser => write!(f, "cancelled!"),
            PollEndReason::QueueItemCancelled => write!(f, "queue item cancelled"),
        }
    }
}

impl std::error::Error for PollEndReason {}

/// Represents a Jenkins client.
pub struct JenkinsClient {
    pub base_url: String,
    authorization: Option<String>,
    cookie_store: CookieStore,
    cookie_refresh: Option<CookieRefreshConfig>,
    cookie_refresh_attempted: AtomicBool,
    client: reqwest::Client,
    no_redirect_client: reqwest::Client,
    follow_downstream: bool,
    active_target: TargetTracker,
    // shared states
    pub job_url: Option<String>, // e.g. http://jenkins_url/job/job_name
}

impl JenkinsClient {
    /// Creates a new instance of `JenkinsClient`.
    ///
    /// # Arguments
    ///
    /// * `base_url` - The base URL of the Jenkins server.
    /// * `authorization` - The authorization token for accessing the Jenkins server.
    /// * `config` - Client configuration options.
    ///
    /// # Returns
    ///
    /// A new instance of `JenkinsClient`.
    pub fn new(
        base_url: &str,
        authorization: Option<&str>,
        cookie: Option<&str>,
        cookie_refresh: Option<CookieRefreshConfig>,
        config: Option<ClientConfig>,
    ) -> Self {
        let authorization = authorization.map(|value| format!("Basic {}", STANDARD.encode(value)));
        let persist_keys_hint = cookie_refresh.as_ref().and_then(|config| {
            if config.cookie_updates.is_empty() {
                None
            } else {
                Some(config.cookie_updates.keys().cloned().collect::<HashSet<String>>())
            }
        });
        let cookie_store = CookieStore::new(cookie, persist_keys_hint);
        let config = config.unwrap_or_default();
        let timeout_secs = config.timeout.unwrap_or(30);
        let follow_downstream = config.follow_downstream;

        // println!("Authorization: {}", authorization);
        // std::env::set_var("NO_PROXY", "jenkins.example.com,other.example.com"); // Bypass proxy
        let client = reqwest::Client::builder()
            // Internal Jenkins instances commonly use self-signed certificates.
            // This CLI prioritizes connectivity for those trusted deployments.
            .danger_accept_invalid_certs(true)
            .no_proxy() // Ignore proxy to avoid potential DNS resolution failure
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .user_agent("Jenkins CLI")
            .build()
            .expect("Failed to create reqwest client");
        let no_redirect_client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .user_agent("Jenkins CLI")
            .build()
            .expect("Failed to create no-redirect reqwest client");
        // curl -k --noproxy '*' --user "uusername:token" "http://jenkins_url/api/json"
        Self {
            base_url: base_url.to_string(),
            authorization,
            cookie_store,
            cookie_refresh,
            cookie_refresh_attempted: AtomicBool::new(false),
            client,
            no_redirect_client,
            follow_downstream,
            active_target: TargetTracker::new(),
            job_url: None,
        }
    }

    pub(crate) fn set_cookie_persist_target(&mut self, target: Option<crate::config::CookiePersistTarget>) {
        self.cookie_store.set_persist_target(target);
    }

    /// Build branch picker options for GIT_BRANCH-like parameters.
    ///
    /// Order priority is:
    /// 1) manual input
    /// 2) default branch
    /// 3) current local branch
    /// 4) remaining remote branches
    ///
    /// Remove duplicate branch names while preserving first-seen order in the prioritized list.
    #[doc(hidden)]
    pub fn build_branch_options(input: BranchOptionsInput<'_>) -> Vec<String> {
        prompt::job_parameters::build_branch_options(
            input.branches,
            input.default_branch,
            input.current_branch,
            input.manual_input,
        )
    }

    #[doc(hidden)]
    pub fn default_choice_selection(choices: &[String], default_value: &str) -> usize {
        prompt::job_parameters::default_choice_selection(choices, default_value)
    }

    /// Prompts the user to enter values for the given parameter definitions.
    ///
    /// # Arguments
    ///
    /// * `parameter_definitions` - The parameter definitions.
    ///
    /// # Returns
    ///
    /// `Some(HashMap)` with parameters, or `None` if user pressed Ctrl+C to go back
    pub async fn prompt_job_parameters(
        parameter_definitions: Vec<JenkinsJobParameter>,
    ) -> Option<HashMap<String, ParamInfo>> {
        prompt::job_parameters::prompt_job_parameters(parameter_definitions)
    }
}

#[cfg(test)]
mod tests;
