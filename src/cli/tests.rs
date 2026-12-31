use super::{is_queue_poll_cancellation, ProjectFilterCompileError, ProjectFilters};
use crate::jenkins::client::PollEndReason;
use crate::jenkins::JenkinsJob;
use crate::models::JenkinsConfig;

fn sample_job(name: &str, display_name: &str) -> JenkinsJob {
    JenkinsJob {
        name: name.to_string(),
        display_name: display_name.to_string(),
        url: format!("http://127.0.0.1/job/{name}/"),
        _class: "hudson.model.FreeStyleProject".to_string(),
        jobs: None,
    }
}

#[test]
fn project_filters_preserve_name_display_name_and_exclude_precedence() {
    let config = JenkinsConfig {
        includes: vec!["^api-".to_string(), "Frontend".to_string()],
        excludes: vec!["deprecated$".to_string(), "Secret".to_string()],
        ..Default::default()
    };
    let filters = ProjectFilters::compile(&config).expect("valid filters");
    let kept = filters.filter(vec![
        sample_job("api-orders", "Orders"),
        sample_job("api-deprecated", "Old API"),
        sample_job("web-app", "Frontend Portal"),
        sample_job("web-internal", "Frontend Secret"),
        sample_job("batch-worker", "Worker"),
    ]);
    let names: Vec<&str> = kept.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(names, vec!["api-orders", "web-app"]);
}

#[test]
fn project_filters_reject_invalid_regex_without_leaking_pattern_or_engine_details() {
    let secret_pattern = "(?P<SECRET_FILTER_CANARY_中文>[unclosed";
    let includes_cfg = JenkinsConfig {
        includes: vec!["^ok-".to_string(), secret_pattern.to_string()],
        ..Default::default()
    };
    let err = ProjectFilters::compile(&includes_cfg)
        .err()
        .expect("invalid includes regex must fail");
    assert_eq!(
        err,
        ProjectFilterCompileError {
            field: "includes",
            index: 1,
        }
    );
    let msg = err.user_message();
    assert!(msg.contains("includes"), "expected field name in error message");
    assert!(msg.contains('2'), "expected 1-based entry number in error message");
    assert!(!msg.contains("SECRET_FILTER_CANARY_中文"), "must not leak raw pattern");
    assert!(!msg.contains("unclosed"), "must not leak raw pattern fragment");
    assert!(!msg.contains("regex parse error"), "must not leak regex engine error");

    let excludes_cfg = JenkinsConfig {
        excludes: vec!["*".to_string()],
        ..Default::default()
    };
    let err = ProjectFilters::compile(&excludes_cfg)
        .err()
        .expect("bare '*' is not a valid regex and must not be treated as glob");
    assert_eq!(
        err,
        ProjectFilterCompileError {
            field: "excludes",
            index: 0,
        }
    );
    let msg = err.user_message();
    assert!(msg.contains("excludes"), "expected field name in error message");
    assert!(msg.contains('1'), "expected 1-based entry number in error message");
    assert!(!msg.contains('*'), "must not echo raw '*' pattern");
}

#[test]
fn queue_poll_cancellation_classifier_distinguishes_cancellations_from_unexpected_errors() {
    assert!(is_queue_poll_cancellation(&anyhow::Error::new(
        PollEndReason::CancelledByUser
    )));
    assert!(is_queue_poll_cancellation(&anyhow::Error::new(
        PollEndReason::QueueItemCancelled
    )));
    assert!(is_queue_poll_cancellation(
        &anyhow::Error::new(PollEndReason::QueueItemCancelled).context("wrapped context")
    ));
    assert!(!is_queue_poll_cancellation(&anyhow::anyhow!("Invalid queue URL")));
    assert!(!is_queue_poll_cancellation(&anyhow::anyhow!(
        "Invalid Jenkins base URL"
    )));
}
