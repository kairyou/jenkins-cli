use anyhow::{anyhow, Result};
use colored::*;
use std::collections::HashSet;
use std::io::IsTerminal;
use std::time::Duration;
use tokio::sync::mpsc;

use super::downstream::{BuildIdentity, DownstreamBuild};
use super::url::{extract_queue_item_id, normalize_upstream_url};
use super::{ActiveTarget, JenkinsClient, PollEndReason};
use crate::i18n::macros::t;
use crate::jenkins::console_html::{self, DownstreamJobLink};
use crate::jenkins::Event;
use crate::utils::{
    clear_screen, delay, finish_terminal_line, format_url, reset_terminal_line, sanitize_url_for_display,
};
use crate::{spinner, terminal};

const RETRY_WARNING_SUPPRESS_AT: u32 = 15;

pub(super) fn should_emit_retry_warning(failures: u32) -> Option<bool> {
    match failures {
        1 | 5 => Some(false),
        RETRY_WARNING_SUPPRESS_AT => Some(true),
        _ => None,
    }
}

fn emit_polling_warning(spinner: Option<&spinner::Spinner>, failures: u32, message: impl std::fmt::Display) {
    let Some(is_final_before_suppress) = should_emit_retry_warning(failures) else {
        return;
    };
    let rendered = if is_final_before_suppress {
        format!("{message} (further repeated warnings suppressed until recovery)")
    } else {
        message.to_string()
    };
    let styled = rendered.yellow();
    if let Some(sp) = spinner {
        sp.suspend(|| {
            terminal::print_stderr_line(&styled);
        });
    } else {
        terminal::print_stderr_line(&styled);
    }
}

impl JenkinsClient {
    /// Poll the queue item until it is executed and get the build URL
    /// e.g. http://jenkins_url/job/job_name/1/
    pub async fn poll_queue_item(
        &self,
        queue_url: &str,
        event_receiver: &mut mpsc::Receiver<Event>,
    ) -> Result<String, anyhow::Error> {
        let queue_id =
            extract_queue_item_id(queue_url, Some(&self.base_url)).ok_or_else(|| anyhow!("Invalid queue URL"))?;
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
                            emit_polling_warning(
                                spinner.as_ref(),
                                status_failures,
                                format!("Queue status unavailable; retrying: {}", error),
                            );
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    let queue_item: serde_json::Value = match Self::read_response_json(response).await {
                        Ok(queue_item) => queue_item,
                        Err(error) => {
                            status_failures += 1;
                            emit_polling_warning(
                                spinner.as_ref(),
                                status_failures,
                                format!("Invalid queue response; retrying: {}", error),
                            );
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
                            let display_build_url = sanitize_url_for_display(&build_url);
                            if let Some(sp) = spinner.take() {
                                sp.finish_with_message(format!("Build URL: {}", display_build_url.underline().blue()));
                            } else {
                                println!("Build URL: {}", display_build_url.underline().blue());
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
                            emit_polling_warning(
                                spinner.as_ref(),
                                status_failures,
                                format!("Build status unavailable; retrying: {}", error),
                            );
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    let build_info: serde_json::Value = match Self::read_response_json(response).await {
                        Ok(build_info) => build_info,
                        Err(error) => {
                            status_failures += 1;
                            emit_polling_warning(
                                spinner.as_ref(),
                                status_failures,
                                format!("Invalid build status response; retrying: {}", error),
                            );
                            self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                            continue;
                        }
                    };
                    let Some(building) = build_info["building"].as_bool() else {
                        status_failures += 1;
                        emit_polling_warning(spinner.as_ref(), status_failures, "Build status incomplete; retrying");
                        self.wait_for_retry_or_cancel(event_receiver, 1000).await?;
                        continue;
                    };

                    // Retrieve and print the incremental part of Jenkins console log
                    match self.get_jenkins_progressive_html(build_url, last_log_offset).await {
                        Ok((html, new_offset)) => {
                            console_failures = 0;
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
                            emit_polling_warning(
                                spinner.as_ref(),
                                console_failures,
                                format!("Console log unavailable; retrying: {}", e),
                            );
                        }
                    }

                    if building {
                        status_failures = 0;
                        self.wait_for_retry_or_cancel(event_receiver, 500).await?;
                    } else {
                        let Some(result) = build_info["result"].as_str() else {
                            status_failures += 1;
                            emit_polling_warning(
                                spinner.as_ref(),
                                status_failures,
                                "Build result incomplete; retrying",
                            );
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
                                if std::io::stderr().is_terminal() {
                                    finish_terminal_line();
                                }
                            } else {
                                println!("Build result: {}", result.bold().red());
                            }
                            terminal::print_line(format!(
                                "Log URL: {}",
                                sanitize_url_for_display(&format_url(&format!("{}/consoleText", build_url)))
                                    .underline()
                                    .blue()
                            ));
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
                            )
                            .await?;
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

        let console_log = Self::read_response_text(response).await?;

        Ok((console_log, new_offset))
    }

    /// Get Jenkins build log
    #[allow(dead_code)]
    pub async fn get_jenkins_console_log(&self, build_url: &str) -> Result<(), anyhow::Error> {
        let api_url = format_url(&format!("{}/consoleText", build_url));
        let response = self.get_with_refresh(&api_url).await?;
        let console_log = Self::read_response_text(response).await?;
        clear_screen();
        println!("{}", console_log);
        Ok(())
    }

    pub(super) async fn maybe_follow_downstream_builds(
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
            None => match self.get_build_identity(upstream_build_url).await {
                Ok(upstream) => upstream,
                Err(e) => {
                    terminal::print_stderr_line(
                        t!("downstream-upstream-identity-failed", "error" => e.to_string()).yellow(),
                    );
                    return Err(e);
                }
            },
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
                sanitize_url_for_display(&build.build_url).underline().blue()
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
