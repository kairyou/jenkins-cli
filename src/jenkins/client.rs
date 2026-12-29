use anyhow::{anyhow, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use colored::*;
use reqwest::StatusCode;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::mpsc;

// use super::{JenkinsJob, JenkinsResponse, JenkinsJobConfig, JenkinsJobParameter};
mod jobs;
mod transport;
mod url;

use self::url::{build_relative_url_to_job_url, extract_queue_item_id, normalize_upstream_url, relative_path_from_url};
use super::console_html::{self, DownstreamJobLink};
use crate::i18n::macros::t;
use crate::prompt;
use crate::{
    jenkins::{cookie::CookieStore, Event, JenkinsJobParameter, ParamInfo},
    models::CookieRefreshConfig,
    spinner, terminal,
    utils::{clear_screen, delay, finish_terminal_line, format_url, reset_terminal_line},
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct DownstreamBuild {
    pub job: DownstreamJobLink,
    pub build_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BuildIdentity {
    number: u64,
    upstream_url: String,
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

    /// Poll the queue item until it is executed and get the build URL
    /// e.g. http://jenkins_url/job/job_name/1/
    pub async fn poll_queue_item(
        &self,
        queue_url: &str,
        event_receiver: &mut mpsc::Receiver<Event>,
    ) -> Result<String, anyhow::Error> {
        let queue_id = extract_queue_item_id(queue_url, Some(&self.base_url))
            .ok_or_else(|| anyhow!("Invalid queue URL: {}", queue_url))?;
        self.set_active_target(Some(ActiveTarget::Queue(queue_id)));
        let api_url = self.queue_item_api_url(queue_id)?;
        let mut spinner = Some(spinner::Spinner::new(t!("polling-queue-item")));
        let mut status_failures = 0u32;

        loop {
            tokio::select! {
                _ = delay(2 * 1000) => {
                    let response = match self.get_with_refresh(&api_url).await {
                        Ok(response) => response,
                        Err(error) => {
                            status_failures += 1;
                            if status_failures == 1 || status_failures.is_multiple_of(5) {
                                eprintln!("Queue status unavailable; retrying: {}", error);
                            }
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    let queue_item: serde_json::Value = match response.json().await {
                        Ok(queue_item) => queue_item,
                        Err(error) => {
                            status_failures += 1;
                            if status_failures == 1 || status_failures.is_multiple_of(5) {
                                eprintln!("Invalid queue response; retrying: {}", error);
                            }
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    status_failures = 0;
                    // println!("{}, queue: {:?}", api_url, queue_item);
                    if let Some(executable) = queue_item["executable"].as_object() {
                        // if let Some(build_url) = executable["url"].as_str() // maybe domain is different
                        if let Some(build_url) = self.build_url_from_queue_executable(executable) {
                            self.set_active_target(Some(ActiveTarget::Build(build_url.clone())));
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message(format!("Build URL: {}", build_url.underline().blue()));
                            } else {
                                println!("Build URL: {}", build_url.underline().blue());
                            }
                            break Ok(build_url);
                        }
                    }
                    if queue_item["cancelled"].as_bool() == Some(true) {
                        if let Some(sp) = spinner.take() {
                            sp.finish_with_message(format!("Build result: {}", "ABORTED".bold().red()));
                        } else {
                            println!("Build result: {}", "ABORTED".bold().red());
                        }
                        break Err(anyhow::Error::new(PollEndReason::QueueItemCancelled));
                    }
                },
                msg = event_receiver.recv() => {
                    match msg {
                        Some(Event::StopSpinner(acknowledged)) => {
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message("".to_string());
                            }
                            pause_polling(event_receiver, acknowledged).await?;
                            spinner = Some(spinner::Spinner::new(t!("polling-queue-item")));
                        }
                        Some(Event::ResumeSpinner) => {
                            if spinner.is_none() {
                                spinner = Some(spinner::Spinner::new(t!("polling-queue-item")));
                            }
                        }
                        Some(Event::CancelPolling) | None => {
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message("".to_string());
                            }
                            break Err(anyhow::Error::new(PollEndReason::CancelledByUser));
                        }
                    }
                },
            }
        }
    }

    /// Poll the build status until it completes
    ///
    /// # Arguments
    /// * `build_url` - The URL of the build
    /// * `event_receiver` - A channel receiver for cancellation events
    ///
    /// # Returns
    /// * `Ok(())` if the build succeeds
    /// * `Err` with the build result if it fails
    /// * `Err` with "cancelled!" if the polling is cancelled
    pub async fn poll_build_status(
        &self,
        build_url: &str,
        event_receiver: &mut mpsc::Receiver<Event>,
    ) -> Result<(), anyhow::Error> {
        let mut visited_builds = HashSet::new();
        self.poll_build_status_inner(build_url, event_receiver, true, &mut visited_builds)
            .await
    }

    async fn poll_build_status_inner(
        &self,
        build_url: &str,
        event_receiver: &mut mpsc::Receiver<Event>,
        allow_downstream: bool,
        visited_builds: &mut HashSet<String>,
    ) -> Result<(), anyhow::Error> {
        let normalized_build_url = normalize_upstream_url(build_url);
        if !visited_builds.insert(normalized_build_url) {
            return Ok(());
        }
        self.set_active_target(Some(ActiveTarget::Build(build_url.to_string())));

        let api_url = format_url(&format!("{}/api/json", build_url));
        let mut spinner = Some(spinner::Spinner::new("".to_string()));
        let mut last_log_offset = 0; // Initialize the offset of the last read log
        let mut recent_console_html = String::new();
        let mut status_failures = 0u32;
        let mut console_failures = 0u32;
        let mut downstream_jobs = Vec::new();
        let mut downstream_hrefs = HashSet::new();
        let should_follow_downstream = allow_downstream && self.follow_downstream;
        let upstream_info = if should_follow_downstream {
            self.get_build_identity(build_url).await.ok()
        } else {
            None
        };
        let mut located_downstream_builds = Vec::new();
        let mut located_downstream_hrefs = HashSet::new();
        let mut next_downstream_lookup = tokio::time::Instant::now();
        loop {
            tokio::select! {
                _ = delay((1000.0 * 0.2) as u64) => {
                    let response = match self.get_with_refresh(&api_url).await {
                        Ok(response) => response,
                        Err(error) => {
                            status_failures += 1;
                            if status_failures == 1 || status_failures.is_multiple_of(5) {
                                terminal::print_line(
                                    format!("Build status unavailable; retrying: {}", error).yellow(),
                                );
                            }
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    let build_info: serde_json::Value = match response.json().await {
                        Ok(build_info) => build_info,
                        Err(error) => {
                            status_failures += 1;
                            if status_failures == 1 || status_failures.is_multiple_of(5) {
                                terminal::print_line(
                                    format!("Invalid build status response; retrying: {}", error).yellow(),
                                );
                            }
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    let Some(building) = build_info["building"].as_bool() else {
                        status_failures += 1;
                        if status_failures == 1 || status_failures.is_multiple_of(5) {
                            terminal::print_line("Build status incomplete; retrying".yellow());
                        }
                        self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                        continue;
                    };
                    status_failures = 0;

                    // Retrieve and print the incremental part of Jenkins console log
                    match self.get_jenkins_progressive_html(build_url, last_log_offset).await {
                        Ok((html, new_offset)) => {
                            let log = console_html::render_console_html(&html);
                            if should_follow_downstream {
                                recent_console_html.push_str(&html);
                                trim_recent_console_html(&mut recent_console_html);
                                for link in console_html::extract_downstream_links(&recent_console_html) {
                                    if downstream_hrefs.insert(link.key()) {
                                        downstream_jobs.push(link);
                                    }
                                }
                            }
                            if let Some(sp) = spinner.as_ref() {
                                sp.suspend(|| {
                                    terminal::print_stream(&log);
                                });
                            } else {
                                terminal::print_stream(&log);
                            }
                            last_log_offset = new_offset;

                            if should_follow_downstream && tokio::time::Instant::now() >= next_downstream_lookup {
                                if let Some(upstream) = upstream_info.as_ref() {
                                    for job in &downstream_jobs {
                                        if located_downstream_hrefs.contains(&job.key()) {
                                            continue;
                                        }
                                        if let Ok(Some(build)) = self.locate_downstream_build(job, upstream).await {
                                            located_downstream_hrefs.insert(job.key());
                                            located_downstream_builds.push(build);
                                        }
                                    }
                                }
                                next_downstream_lookup = tokio::time::Instant::now() + Duration::from_secs(2);
                            }
                        }
                        Err(e) => {
                            console_failures += 1;
                            if console_failures == 1 || console_failures.is_multiple_of(5) {
                                if let Some(sp) = spinner.as_ref() {
                                    sp.suspend(|| {
                                        println!("Console log unavailable; retrying: {}", e);
                                    });
                                } else {
                                    println!("Console log unavailable; retrying: {}", e);
                                }
                            }
                        }
                    }

                    if building {
                        self.wait_for_retry_or_cancel(event_receiver, 500).await?;
                    } else {
                        let Some(result) = build_info["result"].as_str() else {
                            status_failures += 1;
                            if status_failures == 1 || status_failures.is_multiple_of(5) {
                                terminal::print_line("Build result incomplete; retrying".yellow());
                            }
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        };
                        finish_terminal_line();
                        let build_result = if result == "SUCCESS" {
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message(format!("Build result: {}", result.bold().green()));
                            } else {
                                println!("Build result: {}", result.bold().green());
                            }
                            Ok(())
                        } else {
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message(format!("Build result: {}", result.bold().red()));
                            } else {
                                println!("Build result: {}", result.bold().red());
                            }
                            Err(anyhow!(result.red()))
                        };
                        if should_follow_downstream {
                            self.maybe_follow_downstream_builds(
                                build_url,
                                &downstream_jobs,
                                located_downstream_builds,
                                upstream_info,
                                event_receiver,
                                visited_builds,
                            ).await?;
                        }
                        return build_result;
                    }
                },
                msg = event_receiver.recv() => {
                    match msg {
                        Some(Event::StopSpinner(acknowledged)) => {
                            reset_terminal_line();
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message("".to_string());
                            }
                            pause_polling(event_receiver, acknowledged).await?;
                            spinner = Some(spinner::Spinner::new("".to_string()));
                        }
                        Some(Event::ResumeSpinner) => {
                            if spinner.is_none() {
                                spinner = Some(spinner::Spinner::new("".to_string()));
                            }
                        }
                        Some(Event::CancelPolling) | None => {
                            reset_terminal_line();
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message("".to_string());
                            }
                            return Err(anyhow::Error::new(PollEndReason::CancelledByUser));
                        }
                    }
                },
                // _ = spawn_and_handle_enter_key() => {
                // },
            }
        }
    }

    /// Retrieves the incremental part of the Jenkins build log
    pub async fn get_jenkins_progressive_html(
        &self,
        build_url: &str,
        start: usize,
    ) -> Result<(String, usize), anyhow::Error> {
        let api_url = format_url(&format!("{}/logText/progressiveHtml?start={}", build_url, start));
        let response = self.get_with_refresh(&api_url).await?;

        // Get the new length from the 'X-Text-Size' header
        let new_offset = response
            .headers()
            .get("X-Text-Size")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(start);

        let console_log = response.text().await?;

        Ok((console_log, new_offset))
    }

    async fn maybe_follow_downstream_builds(
        &self,
        upstream_build_url: &str,
        downstream_jobs: &[DownstreamJobLink],
        prelocated_builds: Vec<DownstreamBuild>,
        upstream_info: Option<BuildIdentity>,
        event_receiver: &mut mpsc::Receiver<Event>,
        visited_builds: &mut HashSet<String>,
    ) -> Result<(), anyhow::Error> {
        if downstream_jobs.is_empty() {
            return Ok(());
        }

        reset_terminal_line();
        terminal::print_line(t!("downstream-jobs-detected").bold());
        for job in downstream_jobs {
            terminal::print_line(format!("  - {}", job.label.cyan()));
        }

        finish_terminal_line();
        let upstream_info = match upstream_info {
            Some(upstream) => upstream,
            None => self.get_build_identity(upstream_build_url).await?,
        };
        let mut located = prelocated_builds;
        let mut located_hrefs = located.iter().map(|build| build.job.key()).collect::<HashSet<String>>();
        for job in downstream_jobs {
            if located_hrefs.contains(&job.key()) {
                continue;
            }
            match self
                .locate_downstream_build_with_retry(job, &upstream_info, event_receiver)
                .await
            {
                Ok(Some(build)) => {
                    located_hrefs.insert(job.key());
                    located.push(build);
                }
                Ok(None) => {
                    terminal::print_line(t!("downstream-build-not-found", "name" => job.label.clone()).yellow())
                }
                Err(e) => {
                    if matches!(e.downcast_ref::<PollEndReason>(), Some(PollEndReason::CancelledByUser)) {
                        return Err(e);
                    }
                    terminal::print_line(
                        t!("downstream-build-lookup-failed", "name" => job.label.clone(), "error" => e.to_string())
                            .yellow(),
                    )
                }
            }
        }

        let mut first_error = None;
        for build in located {
            finish_terminal_line();
            terminal::print_line(terminal::separator(&t!("downstream-build-title")).dimmed());
            terminal::print_line(format!(
                "{} {}",
                t!("following-downstream-build", "name" => build.job.label.clone()),
                build.build_url.underline().blue()
            ));
            if let Err(e) =
                Box::pin(self.poll_build_status_inner(&build.build_url, event_receiver, true, visited_builds)).await
            {
                if matches!(e.downcast_ref::<PollEndReason>(), Some(PollEndReason::CancelledByUser)) {
                    return Err(e);
                }
                if first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }

        if let Some(e) = first_error {
            return Err(e);
        }

        Ok(())
    }

    async fn get_build_identity(&self, build_url: &str) -> Result<BuildIdentity, anyhow::Error> {
        let api_url = format_url(&format!("{}/api/json?tree=number,url", build_url));
        let response = self.get_with_refresh(&api_url).await?;
        let build_info: serde_json::Value = response.json().await?;
        let number = build_info["number"]
            .as_u64()
            .ok_or_else(|| anyhow!("missing upstream build number"))?;
        let url = build_info["url"].as_str().unwrap_or(build_url).to_string();
        let build_relative_url = self
            .relative_jenkins_url(&url)
            .unwrap_or_else(|| relative_path_from_url(&url));
        let upstream_url = build_relative_url_to_job_url(&build_relative_url, number);

        Ok(BuildIdentity {
            number,
            upstream_url: normalize_upstream_url(&upstream_url),
        })
    }

    async fn locate_downstream_build(
        &self,
        job: &DownstreamJobLink,
        upstream: &BuildIdentity,
    ) -> Result<Option<DownstreamBuild>, anyhow::Error> {
        let Some(job_url) = self.resolve_downstream_job_url(job).await? else {
            return Ok(None);
        };
        let api_url = format_url(&format!(
            "{}/api/json?tree=builds[number,url,building,result,actions[causes[*]]]{{0,20}}",
            job_url
        ));
        let response = self.get_with_refresh(&api_url).await?;
        let job_info: serde_json::Value = response.json().await?;
        let Some(builds) = job_info["builds"].as_array() else {
            return Ok(None);
        };

        for build in builds {
            if build_matches_upstream(build, upstream) {
                if let Some(url) = build["url"].as_str() {
                    return Ok(Some(DownstreamBuild {
                        job: job.clone(),
                        build_url: url.to_string(),
                    }));
                }
            }
        }

        Ok(None)
    }

    async fn resolve_downstream_job_url(&self, job: &DownstreamJobLink) -> Result<Option<String>, anyhow::Error> {
        Ok(Some(self.absolute_jenkins_url(&job.href)))
    }

    async fn locate_downstream_build_with_retry(
        &self,
        job: &DownstreamJobLink,
        upstream: &BuildIdentity,
        event_receiver: &mut mpsc::Receiver<Event>,
    ) -> Result<Option<DownstreamBuild>, anyhow::Error> {
        let attempts = 15;
        for attempt in 0..attempts {
            if let Some(build) = self.locate_downstream_build(job, upstream).await? {
                return Ok(Some(build));
            }

            if attempt + 1 < attempts {
                self.wait_for_retry_or_cancel(event_receiver, 2000).await?;
            }
        }

        Ok(None)
    }

    async fn wait_for_retry_or_cancel(
        &self,
        event_receiver: &mut mpsc::Receiver<Event>,
        delay_ms: u64,
    ) -> Result<(), anyhow::Error> {
        let sleep = tokio::time::sleep(Duration::from_millis(delay_ms));
        tokio::pin!(sleep);

        loop {
            tokio::select! {
                _ = &mut sleep => return Ok(()),
                msg = event_receiver.recv() => match msg {
                    Some(Event::CancelPolling) | None => {
                        spinner::clear_active_spinner();
                        return Err(anyhow::Error::new(PollEndReason::CancelledByUser));
                    }
                    Some(Event::StopSpinner(acknowledged)) => pause_polling(event_receiver, acknowledged).await?,
                    Some(Event::ResumeSpinner) => continue,
                },
            }
        }
    }

    /// Get Jenkins build log
    #[allow(dead_code)]
    pub async fn get_jenkins_console_log(&self, build_url: &str) -> Result<(), anyhow::Error> {
        let api_url = format_url(&format!("{}/consoleText", build_url));
        let response = self.get_with_refresh(&api_url).await?;
        let console_log = response.text().await?;
        clear_screen();
        println!("{}", console_log);
        Ok(())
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

fn build_matches_upstream(build: &serde_json::Value, upstream: &BuildIdentity) -> bool {
    let Some(actions) = build["actions"].as_array() else {
        return false;
    };

    for action in actions {
        let Some(causes) = action["causes"].as_array() else {
            continue;
        };

        for cause in causes {
            let upstream_build = cause["upstreamBuild"].as_u64();
            let upstream_url = cause["upstreamUrl"].as_str().map(normalize_upstream_url);

            if upstream_build == Some(upstream.number)
                && upstream_url.as_deref() == Some(upstream.upstream_url.as_str())
            {
                return true;
            }
        }
    }

    false
}

/// Yield terminal ownership only after the polling task has stopped writing output.
async fn pause_polling(
    event_receiver: &mut mpsc::Receiver<Event>,
    acknowledged: tokio::sync::oneshot::Sender<()>,
) -> Result<(), anyhow::Error> {
    spinner::pause_active_spinner();
    let _ = acknowledged.send(());
    loop {
        match event_receiver.recv().await {
            Some(Event::ResumeSpinner) => {
                spinner::resume_active_spinner();
                return Ok(());
            }
            Some(Event::StopSpinner(acknowledged)) => {
                let _ = acknowledged.send(());
            }
            Some(Event::CancelPolling) | None => {
                spinner::clear_active_spinner();
                return Err(anyhow::Error::new(PollEndReason::CancelledByUser));
            }
        }
    }
}

fn trim_recent_console_html(html: &mut String) {
    const MAX_RECENT_HTML_BYTES: usize = 64 * 1024;
    if html.len() <= MAX_RECENT_HTML_BYTES {
        return;
    }

    let keep_from = html
        .char_indices()
        .map(|(idx, _)| idx)
        .find(|idx| html.len() - idx <= MAX_RECENT_HTML_BYTES)
        .unwrap_or(0);
    html.drain(..keep_from);
}

#[cfg(test)]
mod tests;
