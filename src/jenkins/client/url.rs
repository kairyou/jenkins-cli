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

    pub(super) fn resolve_configured_url(&self, raw_url: &str) -> Option<String> {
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
            // Avoid duplicating a non-job context prefix on relative links (e.g. `jenkins/job/stage/`
            // under `/jenkins`), while keeping standard relative `job/...` / `view/...` paths intact.
            let candidate = if base_path != "/" && !raw_url.starts_with("job/") && !raw_url.starts_with("view/") {
                let rel_prefix = base_path.trim_start_matches('/');
                match raw_url.strip_prefix(rel_prefix) {
                    Some(rest)
                        if rest.starts_with("job/") || rest.starts_with("view/") || rest.starts_with("queue/") =>
                    {
                        rest
                    }
                    _ => raw_url,
                }
            } else {
                raw_url
            };
            return base.join(candidate).ok().map(|url| url.to_string());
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

    pub(super) fn configured_base_path(&self) -> String {
        self.base_url_with_trailing_slash()
            .map(|url| url.path().to_string())
            .unwrap_or_else(|_| "/".to_string())
    }

    fn resolve_configured_relative_path(&self, raw_url: &str) -> Option<(Url, String)> {
        let base = self.base_url_with_trailing_slash().ok()?;
        let base_path = base.path();
        let rebased = self.resolve_configured_url(raw_url)?;
        let mut parsed = Url::parse(&rebased).ok()?;
        parsed.set_query(None);
        parsed.set_fragment(None);
        if parsed.scheme() != base.scheme() || parsed.host_str() != base.host_str() || parsed.port() != base.port() {
            return None;
        }
        if base_path != "/" && !parsed.path().starts_with(base_path) {
            return None;
        }
        let rel = strip_context_path_from_abs_path(parsed.path(), base_path).to_string();
        Some((base, rel))
    }

    pub(super) fn upstream_job_path_from_build(
        &self,
        polled_build_url: &str,
        reported_build_url: Option<&str>,
        number: u64,
    ) -> String {
        let base_path = self.configured_base_path();
        let extract = |raw_url: &str| {
            let rel = normalize_context_relative_path(raw_url, &base_path);
            let job_rel = build_relative_url_to_job_url(&rel, number);
            let canonical = canonical_jenkins_job_path(&job_rel);
            (job_rel, canonical)
        };

        // Prefer the known polled URL when it resolves to a canonical Jenkins job path
        // (handles reverse proxies where Jenkins reports a different internal prefix/host).
        // Fall back to the server-reported build URL for non-canonical alias URLs.
        let (polled_rel, polled_canonical) = extract(polled_build_url);
        if let Some(canonical) = polled_canonical {
            return canonical;
        }
        if let Some(reported) = reported_build_url {
            let (_, reported_canonical) = extract(reported);
            if let Some(canonical) = reported_canonical {
                return canonical;
            }
        }
        polled_rel
    }

    pub(super) fn resolve_configured_job_url(&self, href: &str) -> Option<String> {
        let (base, rel) = self.resolve_configured_relative_path(href)?;
        let canonical = canonical_jenkins_job_path(&rel)?;
        base.join(&canonical)
            .ok()
            .map(|url| url.to_string().trim_end_matches('/').to_string())
    }

    pub(super) fn resolve_downstream_build_url(&self, job_url: &str, build: &JsonValue) -> Option<String> {
        let normalized_job_url = job_url.trim_end_matches('/');
        if let Some(number) = build["number"].as_u64() {
            return Some(format_url(&format!("{normalized_job_url}/{number}")));
        }

        // URL-only compatibility fallback when `number` is absent:
        // rebase onto the configured origin/context and verify it matches this exact job + numeric build ID.
        let raw_url = build["url"].as_str()?;
        let (base, rel) = self.resolve_configured_relative_path(raw_url)?;
        let (job_part, number_part) = rel.trim_matches('/').rsplit_once('/')?;
        if number_part.is_empty() || !number_part.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        let number = number_part.parse::<u64>().ok()?;
        let canonical_job = canonical_jenkins_job_path(job_part)?;
        let expected_job_url = base.join(&canonical_job).ok()?;
        if expected_job_url.as_str().trim_end_matches('/') != normalized_job_url {
            return None;
        }
        Some(format_url(&format!("{normalized_job_url}/{number}")))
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

fn strip_context_path_from_abs_path<'a>(abs_path: &'a str, base_path: &str) -> &'a str {
    if base_path == "/" {
        return abs_path.trim_start_matches('/');
    }
    if let Some(rest) = abs_path.strip_prefix(base_path) {
        // Strip the configured context path once at a segment boundary only when the
        // remaining path begins with a Jenkins root segment (`job/` or `view/`).
        if rest.starts_with("job/") || rest.starts_with("view/") {
            return rest;
        }
    }
    abs_path.trim_start_matches('/')
}

pub(super) fn canonical_jenkins_job_path(rel_path: &str) -> Option<String> {
    let trimmed = rel_path.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.len() < 2 || !segments.len().is_multiple_of(2) {
        return None;
    }

    let mut canonical = Vec::with_capacity(segments.len());
    let mut last_kind = "";
    for pair in segments.chunks_exact(2) {
        let (kind, name) = (pair[0], pair[1]);
        if name.is_empty() || name == "." || name == ".." {
            return None;
        }
        match kind {
            "job" => {
                canonical.push("job");
                canonical.push(name);
                last_kind = "job";
            }
            "view" => {
                last_kind = "view";
            }
            _ => return None,
        }
    }
    if last_kind != "job" || canonical.is_empty() {
        return None;
    }
    Some(canonical.join("/"))
}

fn parse_path_with_url_encoding(raw: &str) -> (bool, String) {
    if let Ok(parsed) = Url::parse(raw) {
        return (true, parsed.path().to_string());
    }
    let is_root_relative = raw.starts_with('/');
    let with_slash = if is_root_relative {
        raw.to_string()
    } else {
        format!("/{raw}")
    };
    let abs_path = Url::parse("http://jenkins.local/")
        .ok()
        .and_then(|base| base.join(&with_slash).ok())
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_else(|| {
            let without_query = with_slash.split(['?', '#']).next().unwrap_or(&with_slash);
            without_query.to_string()
        });
    (is_root_relative, abs_path)
}

pub(super) fn normalize_context_relative_path(raw: &str, base_path: &str) -> String {
    let (is_server_rooted, abs_path) = parse_path_with_url_encoding(raw);
    let rel = if is_server_rooted {
        strip_context_path_from_abs_path(&abs_path, base_path)
    } else {
        let trimmed = abs_path.trim_start_matches('/');
        // Standard Jenkins context-relative paths (`job/...`, `view/...`) must keep their full
        // hierarchy and must not have `base_path` stripped (e.g. `job/team/job/top` under `/job/team`).
        if trimmed.starts_with("job/") || trimmed.starts_with("view/") {
            trimmed
        } else {
            strip_context_path_from_abs_path(&abs_path, base_path)
        }
    };
    normalize_upstream_url(rel)
}

pub(super) fn normalize_relative_job_path(raw: &str) -> String {
    let (_, abs_path) = parse_path_with_url_encoding(raw);
    let rel = normalize_upstream_url(abs_path.trim_start_matches('/'));
    canonical_jenkins_job_path(&rel).unwrap_or(rel)
}

pub(super) fn normalize_upstream_job_path(raw: &str, base_path: &str) -> String {
    let rel = normalize_context_relative_path(raw, base_path);
    canonical_jenkins_job_path(&rel).unwrap_or(rel)
}

pub(super) fn normalize_upstream_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

pub(super) fn build_relative_url_to_job_url(build_relative_url: &str, build_number: u64) -> String {
    let suffix = format!("/{build_number}");
    let normalized = normalize_upstream_url(build_relative_url);
    normalized
        .strip_suffix(&suffix)
        .unwrap_or(normalized.as_str())
        .to_string()
}
