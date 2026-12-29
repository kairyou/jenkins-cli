use ::url::Url;
use anyhow::{anyhow, Result};
use serde_json::Value as JsonValue;

use super::JenkinsClient;
use crate::utils::format_url;

impl JenkinsClient {
    fn base_url_with_trailing_slash(&self) -> Result<Url, anyhow::Error> {
        let mut url =
            Url::parse(&self.base_url).map_err(|e| anyhow!("Invalid Jenkins base URL '{}': {}", self.base_url, e))?;
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(url)
    }

    fn resolve_configured_url(&self, raw_url: &str) -> Option<String> {
        let base = self.base_url_with_trailing_slash().ok()?;
        let base_path = base.path(); // always ends with '/'

        let (raw_path, raw_query) = if let Ok(parsed) = Url::parse(raw_url) {
            (parsed.path().to_string(), parsed.query().map(|q| q.to_string()))
        } else if let Some(rest) = raw_url.strip_prefix('/') {
            let mut joined = base.join(raw_url).ok()?;
            // Preserve the configured context path (e.g. /jenkins/) without duplicating it.
            let joined_path = joined.path().to_string();
            let prefix_no_slash = base_path.trim_end_matches('/');
            if base_path != "/" && !joined_path.starts_with(base_path) && joined_path != prefix_no_slash {
                joined = base.join(rest).ok()?;
            }
            return Some(joined.to_string());
        } else {
            return base.join(raw_url).ok().map(|url| url.to_string());
        };

        // Rebase absolute URLs onto the configured base_url origin so Authorization/Cookie
        // headers are never sent to a different host (e.g. behind a reverse proxy).
        let mut target = base.clone();
        let prefix_no_slash = base_path.trim_end_matches('/');
        let final_path = if base_path == "/" || raw_path.starts_with(base_path) || raw_path == prefix_no_slash {
            raw_path
        } else {
            format!("{}{}", base_path, raw_path.trim_start_matches('/'))
        };
        target.set_path(&final_path);
        target.set_query(raw_query.as_deref());
        Some(target.to_string())
    }

    pub(super) fn absolute_jenkins_url(&self, href: &str) -> String {
        self.resolve_configured_url(href).unwrap_or_else(|| format_url(href))
    }

    pub(super) fn relative_jenkins_url(&self, url: &str) -> Option<String> {
        let base = Url::parse(&self.base_url).ok()?;
        let parsed = Url::parse(url).ok()?;
        if base.scheme() != parsed.scheme() || base.host_str() != parsed.host_str() || base.port() != parsed.port() {
            return None;
        }

        Some(parsed.path().trim_start_matches('/').to_string())
    }

    pub(super) fn queue_item_api_url(&self, queue_id: u64) -> Result<String, anyhow::Error> {
        let base = self.base_url_with_trailing_slash()?;
        let url = base
            .join(&format!("queue/item/{queue_id}/api/json"))
            .map_err(|e| anyhow!("Failed to build queue item URL: {}", e))?;
        Ok(url.to_string())
    }

    pub(super) fn queue_cancel_url(&self, queue_id: u64) -> Result<String, anyhow::Error> {
        let base = self.base_url_with_trailing_slash()?;
        let mut url = base
            .join("queue/cancelItem")
            .map_err(|e| anyhow!("Failed to build queue cancel URL: {}", e))?;
        url.query_pairs_mut().append_pair("id", &queue_id.to_string());
        Ok(url.to_string())
    }

    pub(super) fn build_url_from_queue_executable(
        &self,
        executable: &serde_json::Map<String, JsonValue>,
    ) -> Option<String> {
        if let Some(number) = executable.get("number").and_then(|v| v.as_i64()) {
            if let Some(job_url) = self.job_url.as_ref() {
                return Some(format_url(&format!("{}/{}", job_url, number)));
            }
        }
        executable
            .get("url")
            .and_then(|v| v.as_str())
            .and_then(|url| self.resolve_configured_url(url))
    }
}

pub(super) fn extract_queue_item_id(queue_url: &str, base_url: Option<&str>) -> Option<u64> {
    let parsed = Url::parse(queue_url).ok().or_else(|| {
        let mut base = Url::parse(base_url.unwrap_or("http://jenkins.local/")).ok()?;
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.join(queue_url).ok()
    })?;
    let segments: Vec<&str> = parsed.path_segments()?.filter(|seg| !seg.is_empty()).collect();
    if segments.len() >= 3
        && segments[segments.len() - 3] == "queue"
        && segments[segments.len() - 2] == "item"
        && segments[segments.len() - 1].chars().all(|ch| ch.is_ascii_digit())
    {
        segments[segments.len() - 1].parse::<u64>().ok()
    } else {
        None
    }
}

pub(super) fn normalize_upstream_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

pub(super) fn relative_path_from_url(url: &str) -> String {
    Url::parse(url)
        .map(|parsed| parsed.path().trim_start_matches('/').to_string())
        .unwrap_or_else(|_| url.trim_start_matches('/').to_string())
}

pub(super) fn build_relative_url_to_job_url(build_relative_url: &str, build_number: u64) -> String {
    let suffix = format!("/{build_number}");
    let normalized = normalize_upstream_url(build_relative_url);
    normalized
        .strip_suffix(&suffix)
        .unwrap_or(normalized.as_str())
        .to_string()
}
