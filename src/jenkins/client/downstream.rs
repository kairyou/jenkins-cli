use anyhow::{anyhow, Result};

use super::url::{build_relative_url_to_job_url, normalize_upstream_url, relative_path_from_url};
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
}

pub(super) fn build_matches_upstream(build: &serde_json::Value, upstream: &BuildIdentity) -> bool {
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
