use anyhow::{anyhow, Result};
use reqwest::StatusCode;
use std::sync::{Mutex, MutexGuard};

use super::{BuildStatus, JenkinsClient};
use crate::utils::{debug_enabled, debug_line, format_url};

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum TargetState {
    Queued { queue_id: u64 },
    Running { id: Option<u32> },
    Cancelled { id: Option<u32> },
    Completed { id: Option<u32>, result: Option<String> },
    NotFoundNoMatchingBuild,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum TargetInspectError {
    PermissionDenied,
    Transient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum StopAttempt {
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

/// Encapsulates the shared active build/queue target so the mutex is never held across `.await`
/// and queue-to-build promotion only updates when the shared target still points to the same queue ID.
pub(super) struct TargetTracker {
    inner: Mutex<Option<ActiveTarget>>,
}

impl TargetTracker {
    pub(super) fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<ActiveTarget>> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn set(&self, target: Option<ActiveTarget>) {
        *self.lock() = target;
    }

    fn snapshot(&self) -> Option<ActiveTarget> {
        self.lock().clone()
    }

    fn promote_queue(&self, queue_id: u64, build_url: &str) {
        let mut guard = self.lock();
        if *guard == Some(ActiveTarget::Queue(queue_id)) {
            *guard = Some(ActiveTarget::Build(build_url.to_string()));
        }
    }
}

impl JenkinsClient {
    pub(super) fn set_active_target(&self, target: Option<ActiveTarget>) {
        self.active_target.set(target);
    }

    pub(crate) fn snapshot_active_target(&self) -> Option<ActiveTarget> {
        self.active_target.snapshot()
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

    fn log_target_http_failure(action: &str, response: &reqwest::Response) {
        if debug_enabled() {
            debug_line(&format!(
                "[debug] target: {} failed (HTTP {})",
                action,
                response.status()
            ));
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
                Self::log_target_http_failure("inspect build", &response);
                Err(TargetInspectError::PermissionDenied)
            }
            status if !status.is_success() => Err(TargetInspectError::Transient),
            _ => {
                let info: serde_json::Value = Self::read_response_json(response)
                    .await
                    .map_err(|_| TargetInspectError::Transient)?;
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
                Self::log_target_http_failure("lookup build by queueId", &response);
                return Err(TargetInspectError::PermissionDenied);
            }
            status if !status.is_success() => return Ok(TargetState::Unknown),
            _ => {}
        }
        let job_info: serde_json::Value = match Self::read_response_json(response).await {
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
                    self.active_target.promote_queue(queue_id, &build_url);
                    return Self::parse_build_target_state(build);
                }
            }
        }
        Ok(TargetState::NotFoundNoMatchingBuild)
    }

    pub(super) async fn inspect_target(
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
                        Self::log_target_http_failure("inspect queue item", &response);
                        Err(TargetInspectError::PermissionDenied)
                    }
                    StatusCode::NOT_FOUND => self.find_build_by_queue_id(queue_id, target).await,
                    status if !status.is_success() => Err(TargetInspectError::Transient),
                    _ => {
                        let queue_item: serde_json::Value = Self::read_response_json(response)
                            .await
                            .map_err(|_| TargetInspectError::Transient)?;
                        if let Some(executable) = queue_item["executable"].as_object() {
                            if let Some(build_url) = self.build_url_from_queue_executable(executable) {
                                *target = Some(ActiveTarget::Build(build_url.clone()));
                                self.active_target.promote_queue(queue_id, &build_url);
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
                    Self::log_target_http_failure("stop target", &response);
                    StopAttempt::PermissionDenied
                }
                status if status == StatusCode::NOT_FOUND || status.is_server_error() => StopAttempt::Uncertain,
                _ => {
                    Self::log_target_http_failure("stop target", &response);
                    StopAttempt::Failed
                }
            },
            Err(_) => StopAttempt::Uncertain,
        }
    }

    pub(super) async fn stop_target(&self, target: &Option<ActiveTarget>) -> StopAttempt {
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

    fn configured_job_url(&self, action: &str) -> Result<&str, anyhow::Error> {
        self.job_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow!("Cannot {action}: no active build target or job_url configured"))
    }

    /// Check if there is an ongoing build and return the build status and number.
    ///
    /// When an active target (queue item or build) is tracked, inspects that target directly
    /// even if `job_url` is unset. Otherwise requires a non-empty `job_url` and falls back to
    /// job-level build status inspection; returns an error without issuing HTTP requests if
    /// neither is available.
    #[allow(dead_code)]
    pub async fn is_building(&self) -> Result<BuildStatus, anyhow::Error> {
        let mut target = self.snapshot_active_target();
        if target.is_some() {
            return match self.inspect_target(&mut target).await {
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
        let job_url = self.configured_job_url("check build status")?;
        let job_api_url = format_url(&format!(
            "{}/api/json?tree=inQueue,lastBuild[number],lastCompletedBuild[number]",
            job_url
        ));
        let response = self.get_with_refresh(&job_api_url).await?;
        let job_info: serde_json::Value = Self::read_response_json(response).await?;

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
        let build_info: serde_json::Value = Self::read_response_json(response).await?;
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

    /// Cancel the active build/queue item, or fall back to cancelling on `job_url`.
    ///
    /// When an active target is tracked, cancels that exact target even if `job_url` is unset.
    /// Otherwise requires a non-empty `job_url`: `Some(number)` sends `POST {job_url}/{number}/stop`,
    /// while `None` keeps legacy compatibility by sending `POST {job_url}/lastBuild/stop`.
    /// Returns an error without issuing any HTTP request if neither an active target nor a
    /// non-empty `job_url` is configured.
    #[allow(dead_code)]
    pub async fn cancel_build(&self, build_number: Option<u32>) -> Result<(), anyhow::Error> {
        let target = self.snapshot_active_target();
        if target.is_some() {
            return match self.stop_target(&target).await {
                StopAttempt::Accepted => Ok(()),
                StopAttempt::Uncertain => Err(anyhow!("Cancellation outcome uncertain")),
                StopAttempt::PermissionDenied => Err(anyhow!("Permission denied cancelling build")),
                StopAttempt::Failed => Err(anyhow!("Failed to cancel build")),
            };
        }
        let job_url = self.configured_job_url("cancel build")?;
        let api_url = match build_number {
            Some(number) => format_url(&format!("{}/{}/stop", job_url, number)),
            None => format_url(&format!("{}/lastBuild/stop", job_url)),
        };
        self.post_with_crumb_retry(&api_url, None).await?;
        Ok(())
    }
}
