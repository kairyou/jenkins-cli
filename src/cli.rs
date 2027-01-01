use clap::{Arg, Command};
use colored::*;
use dialoguer::{theme::ColorfulTheme, FuzzySelect};
use regex::Regex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

static HISTORY_LOAD_WARNED: AtomicBool = AtomicBool::new(false);

// use crate::i18n::I18n;
use crate::i18n::macros::t;
use crate::{
    config::{self, CookiePersistTarget, CONFIG},
    env_checks::check_unsupported_terminal,
    flow::{handle_back_and_route, RouteAction, StepTracker},
    interrupts::{exit_with_error, handle_ctrl_c, spawn_ctrl_c_key_listener, CtrlCPhase, CTRL_C},
    jenkins::{
        self, blocking_reason_message,
        client::{JenkinsClient, PollEndReason},
        history::{History, HistoryEntry},
        plan_parameters,
        presets::{
            self, JobPresetIdentity, ParameterSource, PresetBuildAction, PresetSnapshot, PresetStore, SaveFlowOutcome,
        },
        ClientConfig, Event, ParameterBlockingIssue,
    },
    models::JenkinsConfig,
    prompt::{
        self,
        job_parameters::{prompt_job_parameters, prompt_job_parameters_for_plan},
    },
    update::{check_update, notify_if_update_available, precheck_update_status},
    utils::{clear_screen, current_timestamp, format_url, prepare_terminal_for_exit, sanitize_url_for_display},
};

pub async fn run() {
    let matches = Command::new("jenkins")
        .version(env!("CARGO_PKG_VERSION"))
        // .author("Your Name <your.email@example.com>")
        .about("A CLI tool for deploying projects using Jenkins")
        .arg(
            Arg::new("url")
                .short('U') // cargo run -- -u 123
                .long("url")
                .value_name("URL")
                .help("Sets the Jenkins URL")
                .required(false),
        )
        .arg(
            Arg::new("user")
                .short('u')
                .long("user")
                .value_name("USER")
                .help("Sets the Jenkins User ID")
                .required(false),
        )
        .arg(
            Arg::new("token")
                .short('t')
                .long("token")
                .value_name("TOKEN")
                .help("Sets the Jenkins API Token")
                .required(false),
        )
        .arg(
            Arg::new("cookie")
                .short('c')
                .long("cookie")
                .value_name("COOKIE")
                .help("Sets the Jenkins auth cookie (e.g. jwt_token=...)")
                .required(false),
        )
        .arg(
            Arg::new("preset")
                .long("preset")
                .value_name("PRESET")
                .help("Uses a saved parameter preset for the specified Jenkins job URL")
                .required(false),
        )
        .get_matches();
    check_unsupported_terminal();

    precheck_update_status();
    notify_if_update_available(); // before loading config

    let (global_config, service_step_enabled, mut cookie_persist_target) =
        match config::initialize_config_with_target(&matches).await {
            Ok(result) => result,
            Err(e) => {
                exit_with_error(format!("Failed to initialize configuration: {:#}", e));
            }
        };
    let should_check_update = global_config.check_update.unwrap_or(true);

    clear_screen();

    if should_check_update {
        tokio::spawn(async {
            check_update().await;
        });
    }

    let (ctrlc_tx, ctrlc_rx) = mpsc::unbounded_channel();
    // Background key listener for queue/build phase
    tokio::spawn(async move {
        spawn_ctrl_c_key_listener(ctrlc_tx).await;
    });
    // Global Ctrl+C handler (selection uses dialoguer, build uses cancel flow)
    tokio::spawn(async move {
        handle_ctrl_c(ctrlc_rx).await;
    });

    // main logic - loop to allow returning to service selection
    let preset_arg = matches.get_one::<String>("preset").cloned();

    loop {
        if menu(
            service_step_enabled,
            preset_arg.as_deref(),
            cookie_persist_target.clone(),
        )
        .await
        {
            clear_screen();
            match config::select_jenkins_service_with_target().await {
                Ok(target) => cookie_persist_target = target,
                Err(e) => {
                    exit_with_error(format!("Failed to select service: {}", e));
                }
            }
            continue;
        }
        break;
    }

    if CTRL_C.phase() == CtrlCPhase::Cancelling {
        // Keep the process alive until the cancel flow completes.
        CTRL_C.wait_for_cancel().await;
        return;
    }
    CTRL_C.set_app_running(false);
    prepare_terminal_for_exit();
}

// actions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProjectFilterCompileError {
    field: &'static str,
    index: usize,
}

impl ProjectFilterCompileError {
    fn user_message(&self) -> String {
        let index = (self.index + 1).to_string();
        t!(
            "invalid-project-filter",
            "field" => self.field,
            "index" => index.as_str()
        )
    }
}

struct ProjectFilters {
    includes: Vec<Regex>,
    excludes: Vec<Regex>,
}

impl ProjectFilters {
    fn compile(config: &JenkinsConfig) -> Result<Self, ProjectFilterCompileError> {
        let compile = |field: &'static str, patterns: &[String]| {
            patterns
                .iter()
                .enumerate()
                .map(|(index, pattern)| Regex::new(pattern).map_err(|_| ProjectFilterCompileError { field, index }))
                .collect::<Result<Vec<_>, _>>()
        };

        Ok(Self {
            includes: compile("includes", &config.includes)?,
            excludes: compile("excludes", &config.excludes)?,
        })
    }

    fn filter(&self, projects: Vec<jenkins::JenkinsJob>) -> Vec<jenkins::JenkinsJob> {
        projects
            .into_iter()
            .filter(|project| {
                let display_name = &project.display_name;
                let name = &project.name;

                let matches_include = self.includes.is_empty()
                    || self
                        .includes
                        .iter()
                        .any(|re| re.is_match(display_name) || re.is_match(name));
                let matches_exclude = self
                    .excludes
                    .iter()
                    .any(|re| re.is_match(display_name) || re.is_match(name));
                matches_include && !matches_exclude
            })
            .collect()
    }
}

fn is_queue_poll_cancellation(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<PollEndReason>(),
        Some(PollEndReason::CancelledByUser | PollEndReason::QueueItemCancelled)
    )
}

fn format_preset_drift_rejection(preset_name: &str, issues: &[ParameterBlockingIssue]) -> String {
    let details = issues
        .iter()
        .map(|issue| format!("{} ({})", issue.name, blocking_reason_message(issue.reason)))
        .collect::<Vec<_>>()
        .join(", ");
    t!(
        "preset-drift-blocked",
        "name" => preset_name,
        "details" => details.as_str()
    )
}

fn format_preset_drift_warning(preset_name: &str, added: &[String], removed: &[String]) -> String {
    let mut parts = Vec::new();
    if !added.is_empty() {
        let names = added.join(", ");
        parts.push(t!("preset-drift-added", "names" => names.as_str()));
    }
    if !removed.is_empty() {
        let names = removed.join(", ");
        parts.push(t!("preset-drift-removed", "names" => names.as_str()));
    }
    let details = parts.join("; ");
    t!(
        "preset-drift-warning",
        "name" => preset_name,
        "details" => details.as_str()
    )
}

fn handle_menu_back(steps: &mut StepTracker) -> Option<bool> {
    match handle_back_and_route(steps, &t!("bye")) {
        RouteAction::ReturnService => Some(true),
        RouteAction::ContinueProject => {
            clear_screen();
            None
        }
    }
}

enum ParameterResolution {
    Selected((HashMap<String, jenkins::ParamInfo>, Option<PresetSnapshot>)),
    Back,
}

async fn resolve_user_parameters(
    presets: &mut PresetStore,
    identity: &JobPresetIdentity,
    source: ParameterSource,
    history_item: Option<&HistoryEntry>,
    current_parameters: Vec<jenkins::JenkinsJobParameter>,
) -> ParameterResolution {
    match source {
        ParameterSource::Preset(preset) => {
            // Capture raw preset snapshot before merging with Jenkins parameter definitions.
            let base_snapshot = PresetSnapshot::from_preset(identity, &preset);
            let plan = plan_parameters(&preset.params, &current_parameters);
            let prompt_modes = plan.prompt_modes();
            if plan.all_saved_removed(&current_parameters) {
                println!("{}: {}", t!("parameter-preset").bold(), preset.name.bold().green());
                println!();
                presets::print_parameter_plan(&preset.params, &current_parameters, &plan);
                if presets::confirm_build_without_removed_params() {
                    return ParameterResolution::Selected((HashMap::new(), Some(base_snapshot)));
                }
                return ParameterResolution::Back;
            }
            loop {
                let Some(action) = presets::select_preset_action_for_plan(&preset, &current_parameters, &plan).await
                else {
                    return ParameterResolution::Back;
                };
                match action {
                    PresetBuildAction::Build => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        return ParameterResolution::Selected((plan.merged_params.clone(), Some(base_snapshot)));
                    }
                    PresetBuildAction::Edit => {
                        let parameter_definitions = plan.editor_definitions(&current_parameters);
                        let Some(params) = prompt_job_parameters_for_plan(parameter_definitions, &prompt_modes) else {
                            continue;
                        };
                        return ParameterResolution::Selected((params, None));
                    }
                    PresetBuildAction::EditAndUpdate => {
                        let parameter_definitions = plan.editor_definitions(&current_parameters);
                        let Some(params) = prompt_job_parameters_for_plan(parameter_definitions, &prompt_modes) else {
                            continue;
                        };
                        if let Some(result) = handle_preset_save_action(
                            presets,
                            identity,
                            Some(&base_snapshot),
                            params,
                            PresetBuildAction::Update,
                        )
                        .await
                        {
                            return ParameterResolution::Selected(result);
                        }
                        return ParameterResolution::Back;
                    }
                    PresetBuildAction::EditAndSaveAs => {
                        let parameter_definitions = plan.editor_definitions(&current_parameters);
                        let Some(params) = prompt_job_parameters_for_plan(parameter_definitions, &prompt_modes) else {
                            continue;
                        };
                        if let Some(result) = handle_preset_save_action(
                            presets,
                            identity,
                            Some(&base_snapshot),
                            params,
                            PresetBuildAction::SaveAs,
                        )
                        .await
                        {
                            return ParameterResolution::Selected(result);
                        }
                        return ParameterResolution::Back;
                    }
                    PresetBuildAction::Refill => {
                        let Some(params) = prompt_job_parameters_for_plan(current_parameters.clone(), &prompt_modes)
                        else {
                            continue;
                        };
                        let Some(post_action) = presets::select_after_edit_action().await else {
                            continue;
                        };
                        if let Some(result) =
                            handle_preset_save_action(presets, identity, None, params, post_action).await
                        {
                            return ParameterResolution::Selected(result);
                        }
                    }
                    PresetBuildAction::Update => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        if let Some(result) = handle_preset_save_action(
                            presets,
                            identity,
                            Some(&base_snapshot),
                            plan.merged_params.clone(),
                            PresetBuildAction::Update,
                        )
                        .await
                        {
                            return ParameterResolution::Selected(result);
                        }
                        return ParameterResolution::Back;
                    }
                    PresetBuildAction::SaveAs => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        if let Some(result) = handle_preset_save_action(
                            presets,
                            identity,
                            Some(&base_snapshot),
                            plan.merged_params.clone(),
                            PresetBuildAction::SaveAs,
                        )
                        .await
                        {
                            return ParameterResolution::Selected(result);
                        }
                        return ParameterResolution::Back;
                    }
                }
            }
        }
        ParameterSource::LastBuild => {
            let Some(history_item) = history_item else {
                return ParameterResolution::Back;
            };
            let Some(saved_params) = history_item.params.as_ref() else {
                let Some(params) = prompt_job_parameters(current_parameters) else {
                    return ParameterResolution::Back;
                };
                let Some(post_action) = presets::select_after_edit_action().await else {
                    return ParameterResolution::Back;
                };
                return match handle_preset_save_action(presets, identity, None, params, post_action).await {
                    Some(result) => ParameterResolution::Selected(result),
                    None => ParameterResolution::Back,
                };
            };

            let plan = plan_parameters(saved_params, &current_parameters);
            let prompt_modes = plan.prompt_modes();
            if plan.all_saved_removed(&current_parameters) {
                println!("{}:", t!("last-build-params").bold());
                presets::print_parameter_plan(saved_params, &current_parameters, &plan);
                if presets::confirm_build_without_removed_params() {
                    return ParameterResolution::Selected((HashMap::new(), None));
                }
                return ParameterResolution::Back;
            }
            loop {
                println!("{}:", t!("last-build-params").bold());
                presets::print_parameter_plan(saved_params, &current_parameters, &plan);
                let Some(action) = presets::select_last_build_action_for_plan(&plan).await else {
                    return ParameterResolution::Back;
                };

                match action {
                    PresetBuildAction::Build => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        return ParameterResolution::Selected((plan.merged_params.clone(), None));
                    }
                    PresetBuildAction::Edit => {
                        let parameter_definitions = plan.editor_definitions(&current_parameters);
                        let Some(params) = prompt_job_parameters_for_plan(parameter_definitions, &prompt_modes) else {
                            continue;
                        };
                        let Some(post_action) = presets::select_after_edit_action().await else {
                            continue;
                        };
                        if let Some(result) =
                            handle_preset_save_action(presets, identity, None, params, post_action).await
                        {
                            return ParameterResolution::Selected(result);
                        }
                    }
                    PresetBuildAction::EditAndUpdate => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        return ParameterResolution::Selected((plan.merged_params.clone(), None));
                    }
                    PresetBuildAction::EditAndSaveAs => {
                        let parameter_definitions = plan.editor_definitions(&current_parameters);
                        let Some(params) = prompt_job_parameters_for_plan(parameter_definitions, &prompt_modes) else {
                            continue;
                        };
                        if let Some(result) =
                            handle_preset_save_action(presets, identity, None, params, PresetBuildAction::SaveAs).await
                        {
                            return ParameterResolution::Selected(result);
                        }
                    }
                    PresetBuildAction::SaveAs => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        if let Some(result) = handle_preset_save_action(
                            presets,
                            identity,
                            None,
                            plan.merged_params.clone(),
                            PresetBuildAction::SaveAs,
                        )
                        .await
                        {
                            return ParameterResolution::Selected(result);
                        }
                    }
                    PresetBuildAction::Refill => {
                        // Refill starts from current Jenkins definitions (never reusing history values)
                        // while preserving explicit-selection safety for any blocking parameters.
                        let Some(params) = prompt_job_parameters_for_plan(current_parameters.clone(), &prompt_modes)
                        else {
                            continue;
                        };
                        let Some(post_action) = presets::select_after_edit_action().await else {
                            continue;
                        };
                        if let Some(result) =
                            handle_preset_save_action(presets, identity, None, params, post_action).await
                        {
                            return ParameterResolution::Selected(result);
                        }
                    }
                    PresetBuildAction::Update => {
                        if plan.has_blocking_issues() {
                            continue;
                        }
                        return ParameterResolution::Selected((plan.merged_params.clone(), None));
                    }
                }
            }
        }
        ParameterSource::JenkinsDefault => {
            let Some(params) = prompt_job_parameters(current_parameters) else {
                return ParameterResolution::Back;
            };
            let Some(post_action) = presets::select_after_edit_action().await else {
                return ParameterResolution::Back;
            };
            match handle_preset_save_action(presets, identity, None, params, post_action).await {
                Some(result) => ParameterResolution::Selected(result),
                None => ParameterResolution::Back,
            }
        }
        ParameterSource::ManagePresets => ParameterResolution::Back,
    }
}

async fn handle_preset_save_action(
    presets: &mut PresetStore,
    identity: &JobPresetIdentity,
    base_snapshot: Option<&PresetSnapshot>,
    params: HashMap<String, jenkins::ParamInfo>,
    action: PresetBuildAction,
) -> Option<(HashMap<String, jenkins::ParamInfo>, Option<PresetSnapshot>)> {
    match action {
        PresetBuildAction::Build
        | PresetBuildAction::Edit
        | PresetBuildAction::EditAndUpdate
        | PresetBuildAction::EditAndSaveAs
        | PresetBuildAction::Refill => Some((params, None)),
        PresetBuildAction::Update => {
            let Some(base) = base_snapshot else {
                return Some((params, None));
            };
            match presets::save_preset_update_interactive(presets, identity, base, &params, true).await {
                SaveFlowOutcome::Saved(snapshot) => Some((params, Some(snapshot))),
                SaveFlowOutcome::BuildWithoutSaving => Some((params, None)),
                SaveFlowOutcome::Cancelled => None,
            }
        }
        PresetBuildAction::SaveAs => {
            match presets::save_preset_as_new_interactive(presets, identity, &params, true, true).await {
                SaveFlowOutcome::Saved(snapshot) => Some((params, Some(snapshot))),
                SaveFlowOutcome::BuildWithoutSaving => Some((params, None)),
                SaveFlowOutcome::Cancelled => None,
            }
        }
    }
}

// Keep filesystem operations and bounded lock waits off Tokio worker threads.
async fn blocking_io_task<T: Send + 'static>(
    task: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|_| anyhow::anyhow!("Background I/O task failed"))?
}

/// Main menu
async fn menu(
    service_step_enabled: bool,
    preset_arg: Option<&str>,
    cookie_persist_target: Option<CookiePersistTarget>,
) -> bool {
    let config = CONFIG.lock().await;
    // println!("runtime_config:\n{:?}\n{:?}", config.global, config.jenkins);

    let client_config = config.global.as_ref().map(|g| ClientConfig {
        timeout: g.timeout,
        follow_downstream: g.follow_downstream.unwrap_or(false),
    });
    let jenkins_config = config
        .jenkins
        .as_ref()
        .expect("Jenkins configuration not found")
        .clone();
    drop(config);

    // Flow steps:
    // - Service selection (optional)
    // - Project selection (skipped if URL points to a job)
    // - Parameter selection
    let can_back_to_project = !jenkins_config.url.contains("/job/");
    let mut steps = StepTracker::new(service_step_enabled, can_back_to_project);
    let auth = if jenkins_config.user.is_empty() || jenkins_config.token.is_empty() {
        None
    } else {
        Some(format!("{}:{}", jenkins_config.user, jenkins_config.token))
    };
    let base_url = if jenkins_config.url.contains("/job/") {
        jenkins_config
            .url
            .split("/job/")
            .next()
            .unwrap_or(&jenkins_config.url)
            .to_string()
    } else {
        jenkins_config.url.clone()
    };
    if preset_arg.is_some() && can_back_to_project {
        exit_with_error(t!("preset-requires-job-url"));
    }
    let project_filters = if can_back_to_project {
        match ProjectFilters::compile(&jenkins_config) {
            Ok(filters) => Some(filters),
            Err(err) => exit_with_error(err.user_message()),
        }
    } else {
        None
    };
    // let mut client = JenkinsClient::new(&config.url, &auth);
    let (event_sender, mut event_receiver) = mpsc::channel::<Event>(100);

    let mut client = JenkinsClient::new(
        &base_url,
        auth.as_deref(),
        if jenkins_config.cookie.is_empty() {
            None
        } else {
            Some(jenkins_config.cookie.as_str())
        },
        jenkins_config.cookie_refresh.clone(),
        client_config,
    );
    client.set_cookie_persist_target(cookie_persist_target);
    let client = std::sync::Arc::new(tokio::sync::RwLock::new(client));
    // println!("config.url: {}", config.url); // client.read().await.base_url
    let enable_history = jenkins_config.enable_history.unwrap_or(true);
    let history = if enable_history {
        match blocking_io_task(History::new).await {
            Ok(history) => Some(history),
            Err(e) => {
                if !HISTORY_LOAD_WARNED.swap(true, Ordering::SeqCst) {
                    eprintln!("{}", t!("load-history-warning", "error" => format!("{:#}", e)).yellow());
                }
                None
            }
        }
    } else {
        None
    };
    let mut presets = match blocking_io_task(PresetStore::new).await {
        Ok(presets) => presets,
        Err(e) => {
            exit_with_error(format!("{}: {:#}", t!("load-presets-failed"), e));
        }
    };

    CTRL_C
        .set_ctx(std::sync::Arc::clone(&client), event_sender.clone())
        .await;

    // Main selection loop - allows going back from param selection to project selection
    let (job, job_url, user_params, preset_identity, used_preset_snapshot) = 'project: loop {
        // Step 1: Select project
        steps.enter_project();
        let job = match get_project(&client, &jenkins_config, history.as_ref(), project_filters.as_ref()).await {
            ProjectSelection::Selected(j) => j,
            ProjectSelection::Back => {
                // Ctrl+C pressed
                if let Some(return_service) = handle_menu_back(&mut steps) {
                    return return_service;
                }
                continue;
            }
            ProjectSelection::Empty => {
                println!("{}", t!("no-projects-available").yellow());
                return false;
            }
        };
        let relative_path = job.url.split("/job/").skip(1).collect::<Vec<&str>>().join("/job/");
        let job_url = format_url(&format!("{}/job/{}", base_url, relative_path));

        notify_if_update_available(); // before prompt params

        // Get build history when enabled
        let history_item = history.as_ref().and_then(|history| {
            history.get_history(
                &HistoryEntry {
                    name: job.name.clone(),
                    job_url: job_url.clone(),
                    ..Default::default()
                },
                &jenkins_config.url,
            )
        });
        let preset_identity = JobPresetIdentity {
            service_url: base_url.clone(),
            job_url: job_url.clone(),
            job_name: job.name.clone(),
            display_name: Some(job.display_name.clone()),
        };

        // Get current Jenkins Job parameters
        let current_parameters = {
            let mut client_guard = client.write().await; // write for set job_url
            client_guard.job_url = Some(job_url.to_string());
            match client_guard.get_job_parameters(&job_url).await {
                Ok(params) => params,
                Err(e) => {
                    exit_with_error(format!("{}: {}", t!("get-job-parameters-failed"), e));
                }
            }
        };

        // Select parameter source and build parameters. Keep this loop inside the
        // selected project so local Back actions do not restart project selection.
        steps.enter_params();
        let (user_params, used_preset_snapshot) = loop {
            let parameter_source = if let Some(preset_name) = preset_arg {
                match presets.find_preset(&preset_identity, preset_name) {
                    Some(preset) => ParameterSource::Preset(preset),
                    None => {
                        exit_with_error(t!("preset-not-found", "name" => preset_name.to_string()));
                    }
                }
            } else {
                if let Err(e) = presets::run_preset_blocking(&mut presets, |s| s.load_presets()).await {
                    eprintln!("{}: {:#}", t!("load-presets-failed"), e);
                }
                match presets::select_parameter_source(&presets, &preset_identity, history_item.is_some()).await {
                    Some(source) => source,
                    None => {
                        if let Some(return_service) = handle_menu_back(&mut steps) {
                            return return_service;
                        }
                        continue 'project;
                    }
                }
            };

            if matches!(parameter_source, ParameterSource::ManagePresets) {
                presets::manage_presets(&mut presets, &preset_identity, &current_parameters).await;
                continue;
            }

            if preset_arg.is_some() {
                match parameter_source {
                    ParameterSource::Preset(preset) => {
                        let base_snapshot = PresetSnapshot::from_preset(&preset_identity, &preset);
                        let plan = plan_parameters(&preset.params, &current_parameters);
                        if plan.has_blocking_issues() {
                            exit_with_error(format_preset_drift_rejection(&preset.name, &plan.blocking_issues));
                        }
                        if plan.has_non_blocking_changes() {
                            eprintln!(
                                "{}",
                                format_preset_drift_warning(&preset.name, &plan.added, &plan.removed).yellow()
                            );
                        }
                        break (plan.merged_params, Some(base_snapshot));
                    }
                    ParameterSource::ManagePresets => unreachable!("--preset always resolves to a preset source"),
                    _ => unreachable!("--preset always resolves to a preset source"),
                }
            }

            match resolve_user_parameters(
                &mut presets,
                &preset_identity,
                parameter_source,
                history_item.as_ref(),
                current_parameters.clone(),
            )
            .await
            {
                ParameterResolution::Selected(result) => break result,
                ParameterResolution::Back => continue,
            }
        };

        // All selections completed
        break (job, job_url, user_params, preset_identity, used_preset_snapshot);
    };

    // clear_screen();
    println!("Job URL: {}", sanitize_url_for_display(&job_url).underline().blue());
    // println!("user_params: {:?}", user_params);
    // std::process::exit(1); // debug params

    notify_if_update_available(); // before trigger build

    let recorded_history = if let Some(mut history) = history {
        let mut history_param = HistoryEntry {
            job_url: job_url.clone(),
            name: job.name.clone(),
            display_name: Some(job.display_name.clone()),
            params: Some(user_params.clone()),
            created_at: Some(0),
            completed_at: Some(0),
        };
        match blocking_io_task(move || {
            let receipt = history.record_build_start(&mut history_param)?;
            Ok((history, receipt))
        })
        .await
        {
            Ok(recorded) => Some(recorded),
            Err(e) => {
                eprintln!("{}", t!("update-history-failed", "error" => format!("{:#}", e)));
                None
            }
        }
    } else {
        None
    };

    if let Some(used_snapshot) = used_preset_snapshot {
        let id_clone = preset_identity.clone();
        if let Err(e) = presets::run_preset_blocking(&mut presets, move |s| {
            s.mark_preset_used_if_unchanged(&id_clone, &used_snapshot)
        })
        .await
        {
            eprintln!("{}", t!("update-preset-failed", "error" => format!("{:#}", e)));
        }
    }

    let queue_location = {
        let client_guard = client.read().await;
        match client_guard.trigger_build(&job_url, user_params).await {
            Ok(location) => location,
            Err(e) => {
                exit_with_error(format!("{}: {}", t!("trigger-build-failed"), e));
            }
        }
    };

    CTRL_C.set_phase(CtrlCPhase::Polling);
    let build_url = {
        let client_guard = client.read().await;
        match client_guard.poll_queue_item(&queue_location, &mut event_receiver).await {
            Ok(url) => {
                CTRL_C.finish_polling();
                url
            }
            Err(e) => {
                CTRL_C.finish_polling();
                if is_queue_poll_cancellation(&e) {
                    return false;
                }
                exit_with_error(t!("poll-queue-item-failed"));
            }
        }
    };

    CTRL_C.set_phase(CtrlCPhase::Polling);
    let client_guard = client.read().await;
    match client_guard.poll_build_status(&build_url, &mut event_receiver).await {
        Ok(_) => {
            CTRL_C.finish_polling();
            // stop loop
            if let Some((mut history, receipt)) = recorded_history {
                let completed_at = current_timestamp();
                if let Err(e) = blocking_io_task(move || history.record_build_completed(&receipt, completed_at)).await {
                    eprintln!("Failed to update completed_at: {e:#}");
                }
            }
        }
        Err(_) => {
            CTRL_C.finish_polling();
        }
    }

    false
}

enum ProjectSelection {
    Selected(jenkins::JenkinsJob),
    Back,
    Empty,
}

/// Get project information from URL or selection
async fn get_project(
    client: &std::sync::Arc<tokio::sync::RwLock<JenkinsClient>>,
    jenkins_config: &JenkinsConfig,
    history: Option<&History>,
    project_filters: Option<&ProjectFilters>,
) -> ProjectSelection {
    let Some(project_filters) = project_filters else {
        return match client.read().await.get_project(&jenkins_config.url).await {
            Ok(job) => ProjectSelection::Selected(job),
            Err(e) => {
                exit_with_error(format!("{}: {}", t!("get-project-failed"), e));
            }
        };
    };

    let projects: Vec<jenkins::JenkinsJob> = {
        let client_guard = client.read().await;
        match client_guard.get_projects().await {
            Ok(projects) => projects,
            Err(e) => {
                exit_with_error(format!("{}: {}", t!("get-projects-failed"), e));
            }
        }
    };
    let mut projects = project_filters.filter(projects);
    if projects.is_empty() {
        return ProjectSelection::Empty;
    }

    // Get recent histories among visible projects and reorder them to the front when enabled.
    if let Some(history) = history {
        let visible_names: std::collections::HashSet<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        let mut seen_recent = std::collections::HashSet::new();
        let recent_visible: Vec<&str> = history
            .get_recent_histories(&jenkins_config.url, None)
            .into_iter()
            .map(|entry| entry.name.as_str())
            .filter(|name| visible_names.contains(name) && seen_recent.insert(*name))
            .take(5)
            .collect();

        // Promote recent visible projects to the front
        for name in recent_visible.into_iter().rev() {
            if let Some(position) = projects.iter().position(|p| p.name == name) {
                if position > 0 {
                    // Remove the project and insert it at the front
                    let project = projects.remove(position);
                    projects.insert(0, project);
                }
            }
        }
    }
    // println!("latest build: {}, {:?}", latest_index, latest_history);

    // Select project
    let project_names: Vec<String> = projects
        .iter()
        .map(|p| format!("{} ({})", p.display_name, p.name))
        .collect();

    notify_if_update_available(); // before select project

    let selection = prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(t!("select-project-prompt"))
            .items(&project_names)
            .default(0)
            // .report(false) // Display the selected project
            .vim_mode(true) // Esc, j|k
            .with_initial_text("")
            .interact_opt()
    }));

    // Check if user pressed Ctrl+C
    match selection {
        Some(idx) => {
            let job = projects.get(idx).expect(&t!("select-project-failed"));
            ProjectSelection::Selected(job.clone())
        }
        None => ProjectSelection::Back, // Ctrl+C pressed - go back
    }
}

#[cfg(test)]
mod tests;
