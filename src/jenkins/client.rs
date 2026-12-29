use anyhow::{anyhow, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use reqwest::StatusCode;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;

// use super::{JenkinsJob, JenkinsResponse, JenkinsJobConfig, JenkinsJobParameter};
mod downstream;
mod jobs;
mod polling;
mod transport;
mod url;

use crate::i18n::macros::t;
use crate::prompt;
use crate::{
    jenkins::{cookie::CookieStore, JenkinsJobParameter, ParamInfo},
    models::CookieRefreshConfig,
    utils::format_url,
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

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum TargetState {
    Queued { queue_id: u64 },
    Running { id: Option<u32> },
    Cancelled { id: Option<u32> },
    Completed { id: Option<u32>, result: Option<String> },
    NotFoundNoMatchingBuild,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum TargetInspectError {
    PermissionDenied,
    Transient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum StopAttempt {
    Accepted,
    Uncertain,
    PermissionDenied,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActiveTarget {
    Queue(u64),
    Build(String),
}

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
    active_target: std::sync::Mutex<Option<ActiveTarget>>,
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
            active_target: std::sync::Mutex::new(None),
            job_url: None,
        }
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

    fn set_active_target(&self, target: Option<ActiveTarget>) {
        *self.active_target.lock().unwrap_or_else(|error| error.into_inner()) = target;
    }

    pub(crate) fn snapshot_active_target(&self) -> Option<ActiveTarget> {
        self.active_target
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn promote_shared_queue_target(&self, queue_id: u64, build_url: &str) {
        let mut guard = self.active_target.lock().unwrap_or_else(|error| error.into_inner());
        if *guard == Some(ActiveTarget::Queue(queue_id)) {
            *guard = Some(ActiveTarget::Build(build_url.to_string()));
        }
    }

    fn has_active_target_ref(&self) -> bool {
        self.active_target
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    fn parse_build_target_state(info: &serde_json::Value) -> Result<TargetState, TargetInspectError> {
        let Some(building) = info["building"].as_bool() else {
            return Err(TargetInspectError::Transient);
        };
        let id = info["number"].as_u64().and_then(|number| u32::try_from(number).ok());
        if building {
            return Ok(TargetState::Running { id });
        }
        match info["result"].as_str() {
            Some("ABORTED") => Ok(TargetState::Cancelled { id }),
            Some(result) => Ok(TargetState::Completed {
                id,
                result: Some(result.to_string()),
            }),
            None => Ok(TargetState::Unknown),
        }
    }

    async fn inspect_build_url(&self, build_url: &str) -> Result<TargetState, TargetInspectError> {
        let api_url = format_url(&format!("{build_url}/api/json"));
        let response = self
            .get_with_refresh_raw(&api_url)
            .await
            .map_err(|_| TargetInspectError::Transient)?;
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                let _ = self.handle_response(Ok(response)).await;
                Err(TargetInspectError::PermissionDenied)
            }
            status if !status.is_success() => Err(TargetInspectError::Transient),
            _ => {
                let info: serde_json::Value = response.json().await.map_err(|_| TargetInspectError::Transient)?;
                Self::parse_build_target_state(&info)
            }
        }
    }

    /// Strict fallback when a queue item returns 404 (e.g. LeftItem cache expired):
    /// locate the build ONLY by matching `queueId` exactly; never guess via `lastBuild`.
    async fn find_build_by_queue_id(
        &self,
        queue_id: u64,
        target: &mut Option<ActiveTarget>,
    ) -> Result<TargetState, TargetInspectError> {
        let Some(job_url) = self.job_url.as_ref() else {
            return Ok(TargetState::Unknown);
        };
        let api_url = format_url(&format!(
            "{}/api/json?tree=builds[number,queueId,building,result]{{0,20}}",
            job_url
        ));
        let response = match self.get_with_refresh_raw(&api_url).await {
            Ok(response) => response,
            Err(_) => return Ok(TargetState::Unknown),
        };
        match response.status() {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                let _ = self.handle_response(Ok(response)).await;
                return Err(TargetInspectError::PermissionDenied);
            }
            status if !status.is_success() => return Ok(TargetState::Unknown),
            _ => {}
        }
        let job_info: serde_json::Value = match response.json().await {
            Ok(info) => info,
            Err(_) => return Ok(TargetState::Unknown),
        };
        let Some(builds) = job_info["builds"].as_array() else {
            return Ok(TargetState::Unknown);
        };
        for build in builds {
            if build["queueId"].as_u64() == Some(queue_id) {
                if let Some(number) = build["number"].as_u64() {
                    let build_url = format_url(&format!("{}/{}", job_url, number));
                    *target = Some(ActiveTarget::Build(build_url.clone()));
                    self.promote_shared_queue_target(queue_id, &build_url);
                    return Self::parse_build_target_state(build);
                }
            }
        }
        Ok(TargetState::NotFoundNoMatchingBuild)
    }

    pub(crate) async fn inspect_target(
        &self,
        target: &mut Option<ActiveTarget>,
    ) -> Result<TargetState, TargetInspectError> {
        match target.clone() {
            Some(ActiveTarget::Build(build_url)) => self.inspect_build_url(&build_url).await,
            Some(ActiveTarget::Queue(queue_id)) => {
                let api_url = self
                    .queue_item_api_url(queue_id)
                    .map_err(|_| TargetInspectError::Transient)?;
                let response = self
                    .get_with_refresh_raw(&api_url)
                    .await
                    .map_err(|_| TargetInspectError::Transient)?;
                match response.status() {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                        let _ = self.handle_response(Ok(response)).await;
                        Err(TargetInspectError::PermissionDenied)
                    }
                    StatusCode::NOT_FOUND => self.find_build_by_queue_id(queue_id, target).await,
                    status if !status.is_success() => Err(TargetInspectError::Transient),
                    _ => {
                        let queue_item: serde_json::Value =
                            response.json().await.map_err(|_| TargetInspectError::Transient)?;
                        if let Some(executable) = queue_item["executable"].as_object() {
                            if let Some(build_url) = self.build_url_from_queue_executable(executable) {
                                *target = Some(ActiveTarget::Build(build_url.clone()));
                                self.promote_shared_queue_target(queue_id, &build_url);
                                return self.inspect_build_url(&build_url).await;
                            }
                        }
                        if queue_item["cancelled"].as_bool() == Some(true) {
                            return Ok(TargetState::Cancelled { id: None });
                        }
                        Ok(TargetState::Queued { queue_id })
                    }
                }
            }
            None => Ok(TargetState::Unknown),
        }
    }

    pub(crate) async fn inspect_active_target(&self) -> Result<TargetState, TargetInspectError> {
        let mut target = self.snapshot_active_target();
        self.inspect_target(&mut target).await
    }

    async fn send_stop_post(&self, api_url: &str, is_queue_cancel: bool) -> StopAttempt {
        let result = if is_queue_cancel {
            // Queue cancellation uses a no-redirect client so 302 redirects (e.g. to /login, /,
            // or another /queue/cancelItem?id=...) are never mistaken for a direct 204 confirmation.
            self.post_with_crumb_retry_no_redirect_raw(api_url, None).await
        } else {
            self.post_with_crumb_retry_raw(api_url, None).await
        };
        match result {
            Ok(response) => match response.status() {
                status if is_queue_cancel && status == StatusCode::NO_CONTENT => StopAttempt::Accepted,
                status if is_queue_cancel && (status.is_success() || status.is_redirection()) => StopAttempt::Uncertain,
                status if !is_queue_cancel && status.is_success() => StopAttempt::Accepted,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    let _ = self.handle_response(Ok(response)).await;
                    StopAttempt::PermissionDenied
                }
                status if status == StatusCode::NOT_FOUND || status.is_server_error() => StopAttempt::Uncertain,
                _ => {
                    let _ = self.handle_response(Ok(response)).await;
                    StopAttempt::Failed
                }
            },
            Err(_) => StopAttempt::Uncertain,
        }
    }

    pub(crate) async fn stop_target(&self, target: &Option<ActiveTarget>) -> StopAttempt {
        match target {
            Some(ActiveTarget::Build(build_url)) => {
                let api_url = format_url(&format!("{build_url}/stop"));
                self.send_stop_post(&api_url, false).await
            }
            Some(ActiveTarget::Queue(queue_id)) => match self.queue_cancel_url(*queue_id) {
                Ok(api_url) => self.send_stop_post(&api_url, true).await,
                Err(_) => StopAttempt::Failed,
            },
            None => StopAttempt::Failed,
        }
    }

    pub(crate) async fn stop_active_target(&self) -> StopAttempt {
        let target = self.snapshot_active_target();
        self.stop_target(&target).await
    }

    /// Check if there is an ongoing build and return the build status and number
    #[allow(dead_code)]
    pub async fn is_building(&self) -> Result<BuildStatus, anyhow::Error> {
        if self.has_active_target_ref() {
            return match self.inspect_active_target().await {
                Ok(TargetState::Queued { .. }) => Ok(BuildStatus {
                    building: false,
                    id: None,
                    last_build: None,
                    last_completed: None,
                    in_queue: true,
                }),
                Ok(TargetState::Running { id }) => Ok(BuildStatus {
                    building: true,
                    id,
                    last_build: id,
                    last_completed: None,
                    in_queue: false,
                }),
                Ok(TargetState::Cancelled { id }) | Ok(TargetState::Completed { id, .. }) => Ok(BuildStatus {
                    building: false,
                    id,
                    last_build: id,
                    last_completed: id,
                    in_queue: false,
                }),
                Ok(TargetState::NotFoundNoMatchingBuild | TargetState::Unknown) => {
                    Err(anyhow!("Unable to confirm build status"))
                }
                Err(TargetInspectError::PermissionDenied) => Err(anyhow!("Permission denied checking build status")),
                Err(TargetInspectError::Transient) => Err(anyhow!("Failed to check build status")),
            };
        }
        let job_url = self.job_url.as_ref().unwrap();
        let job_api_url = format_url(&format!(
            "{}/api/json?tree=inQueue,lastBuild[number],lastCompletedBuild[number]",
            job_url
        ));
        let response = self.get_with_refresh(&job_api_url).await?;
        let job_info: serde_json::Value = response.json().await?;

        let last_build_num = job_info["lastBuild"]["number"].as_u64().map(|n| n as u32);
        let last_completed_num = job_info["lastCompletedBuild"]["number"].as_u64().map(|n| n as u32);
        let in_queue = job_info["inQueue"].as_bool().unwrap_or(false);

        if let (Some(last), Some(completed)) = (last_build_num, last_completed_num) {
            if last > completed {
                return Ok(BuildStatus {
                    building: true,
                    id: Some(last),
                    last_build: last_build_num,
                    last_completed: last_completed_num,
                    in_queue,
                });
            }
        }

        let api_url = format_url(&format!("{}/lastBuild/api/json", job_url));
        let response = self.get_with_refresh(&api_url).await?;
        let build_info: serde_json::Value = response.json().await?;
        let is_building = build_info["building"].as_bool().unwrap_or(false);
        let build_number = build_info["number"].as_u64().map(|n| n as u32);
        if !is_building && !in_queue {
            let builds_api_url = format_url(&format!("{}/api/json?tree=builds[number,building]", job_url));
            if let Ok(response) = self.get_with_refresh(&builds_api_url).await {
                if let Ok(builds_info) = response.json::<serde_json::Value>().await {
                    if let Some(builds) = builds_info["builds"].as_array() {
                        if let Some(running) = builds.iter().find(|b| b["building"].as_bool().unwrap_or(false)) {
                            let running_id = running["number"].as_u64().map(|n| n as u32);
                            return Ok(BuildStatus {
                                building: true,
                                id: running_id,
                                last_build: last_build_num,
                                last_completed: last_completed_num,
                                in_queue,
                            });
                        }
                    }
                }
            }
        }
        Ok(BuildStatus {
            building: is_building,
            id: build_number,
            last_build: last_build_num,
            last_completed: last_completed_num,
            in_queue,
        })
    }

    #[allow(dead_code)]
    pub async fn cancel_build(&self, build_number: Option<u32>) -> Result<(), anyhow::Error> {
        if self.has_active_target_ref() {
            return match self.stop_active_target().await {
                StopAttempt::Accepted => Ok(()),
                StopAttempt::Uncertain => Err(anyhow!("Cancellation outcome uncertain")),
                StopAttempt::PermissionDenied => Err(anyhow!("Permission denied cancelling build")),
                StopAttempt::Failed => Err(anyhow!("Failed to cancel build")),
            };
        }
        let api_url = match &self.job_url {
            Some(url) => match build_number {
                Some(number) => format_url(&format!("{}/{}/stop", url, number)),
                _ => format_url(&format!("{}/lastBuild/stop", url)),
            },
            None => return Ok(()),
        };
        match self.post_with_crumb_retry(&api_url, None).await {
            Ok(_) => Ok(()),
            Err(e) => {
                println!("{}", t!("cancel-build-error", "error" => e.to_string()));
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests;
