use anyhow::{anyhow, bail, Result};
use reqwest::header::CONTENT_TYPE;
use reqwest::StatusCode;
use std::collections::HashMap;

use super::url::extract_queue_item_id;
use super::{ActiveTarget, JenkinsClient};
use crate::constants::{JENKINS_AUTO_BUILD_TYPES, JENKINS_BUILDABLE_TYPES, JENKINS_FOLDER_TYPE};
use crate::jenkins::parameters::{
    is_submitted_param_value, try_parse_job_parameters_from_json_api, try_parse_job_parameters_from_xml_bytes,
};
use crate::jenkins::{JenkinsJob, JenkinsJobParameter, JenkinsResponse, ParamInfo};
use crate::utils::format_url;

fn is_html_content_type(headers: &reqwest::header::HeaderMap) -> bool {
    let Some(raw) = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let media_type = raw.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("text/html") || media_type.eq_ignore_ascii_case("application/xhtml+xml")
}

impl JenkinsClient {
    /// Retrieves the list of projects from the Jenkins server.
    ///
    /// # Returns
    ///
    /// A `Result` containing a vector of `JenkinsJob` or an `anyhow::Error` if the request fails.
    pub async fn get_projects(&self) -> Result<Vec<JenkinsJob>, anyhow::Error> {
        let tree = Self::generate_tree_param(5);
        let url = format_url(&format!("{}/api/json?tree={tree}&pretty=false", self.base_url));
        let response = self.get_with_refresh(&url).await?;
        let json_response: JenkinsResponse = Self::read_response_json(response).await?;
        // println!("get_projects: {:?}", json_response);
        fn extract_jobs(jobs: Vec<JenkinsJob>, parent_path: Option<&str>) -> Vec<JenkinsJob> {
            let mut result = Vec::new();
            for mut job in jobs {
                match job._class.as_str() {
                    // Buildable job types
                    job_type if JENKINS_BUILDABLE_TYPES.contains(&job_type) => {
                        if let Some(path) = parent_path {
                            job.name = format!("{}/{}", path, job.name);
                        }
                        result.push(job);
                    }
                    // Folder type - recursively traverse jobs
                    JENKINS_FOLDER_TYPE => {
                        if let Some(sub_jobs) = job.jobs {
                            let folder_path = parent_path.map_or(job.name.clone(), |p| format!("{}/{}", p, job.name));
                            result.extend(extract_jobs(sub_jobs, Some(&folder_path)));
                        }
                    }
                    // Skip auto-build job types
                    job_type if JENKINS_AUTO_BUILD_TYPES.contains(&job_type) => {}
                    // Skip other unknown types
                    _ => {}
                }
            }
            result
        }

        Ok(extract_jobs(json_response.jobs, None))
    }

    /// Generate the tree parameter for the Jenkins API
    fn generate_tree_param(depth: usize) -> String {
        fn build_tree(depth: usize, fields: &str) -> String {
            if depth == 0 {
                format!("[{fields}]")
            } else {
                format!("[{fields},jobs{}]", build_tree(depth - 1, fields))
            }
        }
        let fields = "name,displayName,url,_class";
        format!("jobs{}", build_tree(depth, fields))
    }

    /// Get project info
    pub async fn get_project(&self, job_url: &str) -> Result<JenkinsJob, Box<dyn std::error::Error>> {
        let api_url = format_url(&format!("{}/api/json", job_url));
        let response = self.get_with_refresh(&api_url).await?;
        let project: JenkinsJob = Self::read_response_json(response).await?;
        Ok(project)
    }

    /// Retrieves the parameters of a specific job from the Jenkins server.
    ///
    /// # Arguments
    ///
    /// * `job_url` - The URL of the job. e.g. http://jenkins_url/job/job_name
    ///
    /// # Returns
    ///
    /// A `Result` containing a vector of `JenkinsJobParameter` or an `anyhow::Error` if the request fails.
    pub async fn get_job_parameters(&mut self, job_url: &str) -> Result<Vec<JenkinsJobParameter>, anyhow::Error> {
        self.job_url = Some(job_url.to_string());
        // /api/json doesn't have trim information; get full configuration from /config.xml
        // @zh /api/json 无 trim 信息; 从 /config.xml 获取完整配置
        let url = format_url(&format!("{}/config.xml", job_url));
        // println!("get_job: {}", url);
        let response = self.get_with_refresh_raw(&url).await?;
        if response.status() == StatusCode::FORBIDDEN {
            return self.fetch_job_parameters_from_api(job_url).await;
        }
        let response = Self::check_response_status(response)?;
        if is_html_content_type(response.headers()) {
            bail!("Unexpected HTML response instead of Jenkins job config XML");
        }
        let xml_bytes = Self::read_response_bytes(response).await?;
        try_parse_job_parameters_from_xml_bytes(xml_bytes.as_ref())
    }

    /// Fallback helper that reads parameter metadata via the Jenkins JSON API
    /// when `/config.xml` is not accessible.
    async fn fetch_job_parameters_from_api(&self, job_url: &str) -> Result<Vec<JenkinsJobParameter>, anyhow::Error> {
        let tree = "property[_class,parameterDefinitions[name,description,defaultParameterValue[value],choices,trim,credentialType,required,projectName,filter,_class,type]]";
        let api_url = format_url(&format!("{job_url}/api/json?tree={tree}"));
        let response = self.get_with_refresh(&api_url).await?;
        if is_html_content_type(response.headers()) {
            bail!("Unexpected HTML response instead of Jenkins job parameters JSON");
        }
        let json_response: serde_json::Value = Self::read_response_json(response).await?;
        try_parse_job_parameters_from_json_api(&json_response)
    }

    /// Triggers a build for a specific job on the Jenkins server.
    ///
    /// # Arguments
    /// * `job_url` - The URL of the job.
    /// * `parameters` - The parameters to pass to the job.
    ///
    /// # Returns
    /// A `Result` containing the queue_location or an `anyhow::Error` if the request fails.
    pub async fn trigger_build(
        &self,
        job_url: &str,
        parameters: HashMap<String, ParamInfo>,
    ) -> Result<String, anyhow::Error> {
        // Triggering with format!("{}/build?delay=0sec", job_url) doesn't use a queue
        let params: HashMap<String, String> = parameters
            .into_iter()
            .filter(|(_, v)| is_submitted_param_value(&v.value))
            .map(|(k, v)| (k, v.value))
            .collect();

        let url = format_url(&format!(
            "{}/{}",
            job_url,
            if params.is_empty() {
                "build"
            } else {
                "buildWithParameters"
            }
        ));

        // Do not follow redirects when triggering a build: Jenkins returns 201 Created with a
        // Location header for the queue item, and following a 302 into a 401/403 landing page
        // (even a same-URL redirect) must never trigger a duplicate build submission.
        let response = self.post_with_crumb_retry_no_redirect(&url, Some(&params)).await?;
        // queue URL, e.g. http://jenkins_url/queue/item/1/
        let queue_location = response
            .headers()
            .get("Location")
            .ok_or_else(|| anyhow!("Missing Location header"))?
            .to_str()
            .map_err(|_| anyhow!("Invalid Location header encoding"))?
            .to_string();
        let queue_id = extract_queue_item_id(&queue_location, Some(&self.base_url))
            .ok_or_else(|| anyhow!("Invalid queue Location header"))?;
        self.set_active_target(Some(ActiveTarget::Queue(queue_id)));
        Ok(queue_location)
    }
}
