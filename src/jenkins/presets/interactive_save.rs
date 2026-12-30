use super::{
    confirm_action, prompt_preset_name, run_preset_blocking, JobPresetIdentity, ParameterPreset, PresetCreateOutcome,
    PresetSnapshot, PresetStore, PresetUpdateOutcome, SaveFlowOutcome,
};
use crate::i18n::macros::t;
use crate::jenkins::ParamInfo;
use crate::prompt;
use colored::Colorize;
use dialoguer::{theme::ColorfulTheme, FuzzySelect};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConflictResolutionChoice {
    SaveAsNew,
    ChooseAnotherName,
    OverwriteLatest,
    BuildWithoutSaving,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveErrorChoice {
    Retry,
    BuildWithoutSaving,
    Cancel,
}

enum SaveTarget {
    Update(PresetSnapshot),
    PromptNewName {
        allow_overwrite_on_collision: bool,
        fallback_conflict: Option<ConflictContext>,
    },
    CreateNamed {
        name: String,
        allow_overwrite_on_collision: bool,
        fallback_conflict: Option<ConflictContext>,
    },
}

#[derive(Clone)]
enum ConflictContext {
    Modified { current: ParameterPreset },
    Missing,
}

enum ConflictAction {
    Next(SaveTarget),
    Done(SaveFlowOutcome),
}

fn prompt_conflict_choice(
    prompt_text: String,
    options: &[(&str, ConflictResolutionChoice)],
) -> Option<ConflictResolutionChoice> {
    let labels: Vec<&str> = options.iter().map(|(label, _)| *label).collect();
    let selection = prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(prompt_text)
            .items(&labels)
            .default(0)
            .vim_mode(true)
            .with_initial_text("")
            .interact_opt()
    }));
    selection.map(|idx| options[idx].1)
}

fn prompt_save_error_choice(allow_build_without_save: bool) -> Option<SaveErrorChoice> {
    let retry = t!("preset-conflict-retry-save");
    let build_once = t!("preset-conflict-build-without-save");
    let cancel = t!("preset-conflict-cancel");

    let mut labels = vec![retry.as_str()];
    let mut choices = vec![SaveErrorChoice::Retry];
    if allow_build_without_save {
        labels.push(build_once.as_str());
        choices.push(SaveErrorChoice::BuildWithoutSaving);
    }
    labels.push(cancel.as_str());
    choices.push(SaveErrorChoice::Cancel);

    let selection = prompt::handle_selection_opt(prompt::with_prompt_kind(prompt::PromptKind::FuzzySelectVim, || {
        FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt(t!("preset-save-failed-prompt"))
            .items(&labels)
            .default(0)
            .vim_mode(true)
            .with_initial_text("")
            .interact_opt()
    }));
    selection.map(|idx| choices[idx])
}

fn resolve_update_conflict(
    identity: &JobPresetIdentity,
    context: ConflictContext,
    allow_build_without_save: bool,
) -> ConflictAction {
    let save_as_label = t!("preset-conflict-save-as");
    let overwrite_label = t!("preset-conflict-overwrite");
    let build_once_label = t!("preset-conflict-build-without-save");
    let cancel_label = t!("preset-conflict-cancel");

    let mut options = vec![(save_as_label.as_str(), ConflictResolutionChoice::SaveAsNew)];
    if matches!(context, ConflictContext::Modified { .. }) {
        options.push((overwrite_label.as_str(), ConflictResolutionChoice::OverwriteLatest));
    }
    if allow_build_without_save {
        options.push((build_once_label.as_str(), ConflictResolutionChoice::BuildWithoutSaving));
    }
    options.push((cancel_label.as_str(), ConflictResolutionChoice::Cancel));

    loop {
        match prompt_conflict_choice(t!("preset-conflict-prompt"), &options) {
            Some(ConflictResolutionChoice::SaveAsNew) => {
                return ConflictAction::Next(SaveTarget::PromptNewName {
                    allow_overwrite_on_collision: false,
                    fallback_conflict: Some(context),
                });
            }
            Some(ConflictResolutionChoice::OverwriteLatest) => {
                if let ConflictContext::Modified { ref current } = context {
                    if confirm_action(t!("preset-overwrite-confirm", "name" => current.name.clone())) == Some(true) {
                        // Re-verify inside lock against the latest snapshot the user confirmed.
                        return ConflictAction::Next(SaveTarget::Update(PresetSnapshot::from_preset(
                            identity, current,
                        )));
                    }
                }
            }
            Some(ConflictResolutionChoice::BuildWithoutSaving) => {
                return ConflictAction::Done(SaveFlowOutcome::BuildWithoutSaving);
            }
            Some(ConflictResolutionChoice::Cancel) | None => return ConflictAction::Done(SaveFlowOutcome::Cancelled),
            Some(ConflictResolutionChoice::ChooseAnotherName) => {}
        }
    }
}

/// Guarded interactive update flow shared by build-time (`allow_build_without_save = true`) and
/// management-time (`allow_build_without_save = false`) preset edits.
pub(crate) async fn save_preset_update_interactive(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    base: &PresetSnapshot,
    params: &HashMap<String, ParamInfo>,
    allow_build_without_save: bool,
) -> SaveFlowOutcome {
    run_save_flow(
        store,
        identity,
        params,
        SaveTarget::Update(base.clone()),
        allow_build_without_save,
    )
    .await
}

/// Guarded interactive save-as-new flow shared by management (`Create`, `Duplicate`, `Edit -> SaveAs`)
/// and build-time (`SaveAs`, `EditAndSaveAs`). Preserves draft parameters on name collision or error.
pub(crate) async fn save_preset_as_new_interactive(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    params: &HashMap<String, ParamInfo>,
    allow_overwrite_on_collision: bool,
    allow_build_without_save: bool,
) -> SaveFlowOutcome {
    run_save_flow(
        store,
        identity,
        params,
        SaveTarget::PromptNewName {
            allow_overwrite_on_collision,
            fallback_conflict: None,
        },
        allow_build_without_save,
    )
    .await
}

async fn run_save_flow(
    store: &mut PresetStore,
    identity: &JobPresetIdentity,
    params: &HashMap<String, ParamInfo>,
    mut target: SaveTarget,
    allow_build_without_save: bool,
) -> SaveFlowOutcome {
    loop {
        match target {
            SaveTarget::Update(expected) => {
                let id_clone = identity.clone();
                let exp_clone = expected.clone();
                let params_clone = params.clone();
                let res = run_preset_blocking(store, move |s| {
                    s.update_preset_if_unchanged(&id_clone, &exp_clone, params_clone)
                })
                .await;

                match res {
                    Ok(PresetUpdateOutcome::Updated(updated)) => {
                        println!("{}", t!("parameter-preset-updated", "name" => updated.name.clone()));
                        return SaveFlowOutcome::Saved(PresetSnapshot::from_preset(identity, &updated));
                    }
                    Ok(PresetUpdateOutcome::ConflictModified { current }) => {
                        println!(
                            "{}",
                            t!("preset-conflict-modified", "name" => expected.name.clone()).yellow()
                        );
                        match resolve_update_conflict(
                            identity,
                            ConflictContext::Modified { current },
                            allow_build_without_save,
                        ) {
                            ConflictAction::Next(next) => target = next,
                            ConflictAction::Done(done) => return done,
                        }
                    }
                    Ok(PresetUpdateOutcome::ConflictMissing) => {
                        println!(
                            "{}",
                            t!("preset-conflict-missing", "name" => expected.name.clone()).yellow()
                        );
                        match resolve_update_conflict(identity, ConflictContext::Missing, allow_build_without_save) {
                            ConflictAction::Next(next) => target = next,
                            ConflictAction::Done(done) => return done,
                        }
                    }
                    Err(e) => {
                        eprintln!("{}", t!("update-preset-failed", "error" => format!("{:#}", e)));
                        match prompt_save_error_choice(allow_build_without_save) {
                            Some(SaveErrorChoice::Retry) => target = SaveTarget::Update(expected),
                            Some(SaveErrorChoice::BuildWithoutSaving) => return SaveFlowOutcome::BuildWithoutSaving,
                            Some(SaveErrorChoice::Cancel) | None => return SaveFlowOutcome::Cancelled,
                        }
                    }
                }
            }
            SaveTarget::PromptNewName {
                allow_overwrite_on_collision,
                fallback_conflict,
            } => {
                let Some(name) = prompt_preset_name(None) else {
                    if let Some(context) = fallback_conflict {
                        match resolve_update_conflict(identity, context, allow_build_without_save) {
                            ConflictAction::Next(next) => {
                                target = next;
                                continue;
                            }
                            ConflictAction::Done(done) => return done,
                        }
                    }
                    return SaveFlowOutcome::Cancelled;
                };
                target = SaveTarget::CreateNamed {
                    name,
                    allow_overwrite_on_collision,
                    fallback_conflict,
                };
            }
            SaveTarget::CreateNamed {
                name,
                allow_overwrite_on_collision,
                fallback_conflict,
            } => {
                let id_clone = identity.clone();
                let name_clone = name.clone();
                let params_clone = params.clone();
                let res = run_preset_blocking(store, move |s| {
                    s.create_preset_if_absent(&id_clone, &name_clone, params_clone)
                })
                .await;

                match res {
                    Ok(PresetCreateOutcome::Created(created)) => {
                        println!("{}", t!("parameter-preset-saved", "name" => created.name.clone()));
                        return SaveFlowOutcome::Saved(PresetSnapshot::from_preset(identity, &created));
                    }
                    Ok(PresetCreateOutcome::AlreadyExists(existing)) => {
                        println!("{}", t!("parameter-preset-exists", "name" => name).yellow());
                        if !allow_overwrite_on_collision {
                            target = SaveTarget::PromptNewName {
                                allow_overwrite_on_collision: false,
                                fallback_conflict,
                            };
                            continue;
                        }

                        let rename_label = t!("preset-conflict-choose-another-name");
                        let overwrite_label = t!("preset-conflict-overwrite");
                        let build_once_label = t!("preset-conflict-build-without-save");
                        let cancel_label = t!("preset-conflict-cancel");
                        let mut options = vec![
                            (rename_label.as_str(), ConflictResolutionChoice::ChooseAnotherName),
                            (overwrite_label.as_str(), ConflictResolutionChoice::OverwriteLatest),
                        ];
                        if allow_build_without_save {
                            options.push((build_once_label.as_str(), ConflictResolutionChoice::BuildWithoutSaving));
                        }
                        options.push((cancel_label.as_str(), ConflictResolutionChoice::Cancel));

                        loop {
                            match prompt_conflict_choice(t!("preset-conflict-prompt"), &options) {
                                Some(ConflictResolutionChoice::ChooseAnotherName)
                                | Some(ConflictResolutionChoice::SaveAsNew) => {
                                    target = SaveTarget::PromptNewName {
                                        allow_overwrite_on_collision: true,
                                        fallback_conflict: None,
                                    };
                                    break;
                                }
                                Some(ConflictResolutionChoice::OverwriteLatest) => {
                                    if confirm_action(t!("preset-overwrite-confirm", "name" => existing.name.clone()))
                                        == Some(true)
                                    {
                                        target = SaveTarget::Update(PresetSnapshot::from_preset(identity, &existing));
                                        break;
                                    }
                                }
                                Some(ConflictResolutionChoice::BuildWithoutSaving) => {
                                    return SaveFlowOutcome::BuildWithoutSaving;
                                }
                                Some(ConflictResolutionChoice::Cancel) | None => return SaveFlowOutcome::Cancelled,
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("{}", t!("update-preset-failed", "error" => format!("{:#}", e)));
                        match prompt_save_error_choice(allow_build_without_save) {
                            Some(SaveErrorChoice::Retry) => {
                                target = SaveTarget::CreateNamed {
                                    name,
                                    allow_overwrite_on_collision,
                                    fallback_conflict,
                                };
                            }
                            Some(SaveErrorChoice::BuildWithoutSaving) => return SaveFlowOutcome::BuildWithoutSaving,
                            Some(SaveErrorChoice::Cancel) | None => return SaveFlowOutcome::Cancelled,
                        }
                    }
                }
            }
        }
    }
}
