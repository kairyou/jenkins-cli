use anyhow::{anyhow, Result};

use super::url::{normalize_relative_job_path, normalize_upstream_job_path};
use super::JenkinsClient;
use crate::jenkins::console_html::DownstreamJobLink;
use crate::utils::format_url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DownstreamBuild {
    pub(super) job: DownstreamJobLink,
    pub(super) build_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BuildIdentity {
    pub(super) number: u64,
    pub(super) upstream_url: String,
}

impl JenkinsClient {
    pub(super) async fn get_build_identity(&self, build_url: &str) -> Result<BuildIdentity, anyhow::Error> {
        let api_url = format_url(&format!("{}/api/json?tree=number,url", build_url));
        let response = self.get_with_refresh(&api_url).await?;
        let build_info: serde_json::Value = Self::read_response_json(response).await?;
        let number = build_info["number"]
            .as_u64()
            .ok_or_else(|| anyhow!("missing upstream build number"))?;
        let upstream_url = self.upstream_job_path_from_build(build_url, build_info["url"].as_str(), number);

        Ok(BuildIdentity { number, upstream_url })
    }

    pub(super) async fn locate_downstream_build(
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
        let job_info: serde_json::Value = Self::read_response_json(response).await?;
        let Some(builds) = job_info["builds"].as_array() else {
            return Ok(None);
        };
        let base_path = self.configured_base_path();

        for build in builds {
            if build_matches_upstream(build, upstream, &base_path) {
                if let Some(build_url) = self.resolve_downstream_build_url(&job_url, build) {
                    return Ok(Some(DownstreamBuild {
                        job: job.clone(),
                        build_url,
                    }));
                }
            }
        }

        Ok(None)
    }

    async fn resolve_downstream_job_url(&self, job: &DownstreamJobLink) -> Result<Option<String>, anyhow::Error> {
        Ok(self.resolve_configured_job_url(&job.href))
    }
}

pub(super) fn build_matches_upstream(build: &serde_json::Value, upstream: &BuildIdentity, base_path: &str) -> bool {
    let Some(actions) = build["actions"].as_array() else {
        return false;
    };
    // `upstream.upstream_url` is already context-relative; do not strip `base_path` again.
    let expected_upstream = normalize_relative_job_path(&upstream.upstream_url);

    for action in actions {
        let Some(causes) = action["causes"].as_array() else {
            continue;
        };

        for cause in causes {
            let upstream_build = cause["upstreamBuild"].as_u64();
            let upstream_url = cause["upstreamUrl"]
                .as_str()
                .map(|url| normalize_upstream_job_path(url, base_path));

            if upstream_build == Some(upstream.number) && upstream_url.as_deref() == Some(expected_upstream.as_str()) {
                return true;
            }
        }
    }

    false
}
