use serde::{Deserialize, Serialize};

use crate::constants::ParamType;
pub mod client;
mod console_html;
pub mod cookie;
#[doc(hidden)]
pub mod history;
mod parameters;
#[doc(hidden)]
pub mod presets;

pub use client::ClientConfig;
pub(crate) use parameters::{
    blocking_reason_message, is_submitted_param_value, plan_parameters, ParamPromptMode, ParameterBlockingIssue,
    ParameterPlan,
};
pub use parameters::{parse_job_parameters_from_json, parse_job_parameters_from_xml};

#[derive(Debug)]
#[doc(hidden)]
pub enum Event {
    StopSpinner(tokio::sync::oneshot::Sender<()>),
    ResumeSpinner,
    CancelPolling,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ParamInfo {
    pub value: String,
    #[serde(default = "default_param_type")]
    pub r#type: ParamType, // param_type
}

fn default_param_type() -> ParamType {
    ParamType::String
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct JenkinsJob {
    pub name: String,
    // #[serde(rename = "fullName")]
    // pub full_name: String, // folder/folder/test
    #[serde(rename = "displayName")]
    pub display_name: String,
    // #[serde(rename = "fullDisplayName")]
    // pub full_display_name: String, // folder » folder » test
    pub url: String,
    pub _class: String,
    pub jobs: Option<Vec<JenkinsJob>>,
}

#[derive(Deserialize, Serialize, Debug)]
struct JenkinsResponse {
    jobs: Vec<JenkinsJob>,
}

// job config
#[derive(Debug, Default, Clone)]
pub struct JenkinsJobParameter {
    pub param_type: Option<ParamType>, // ParamType string, text, choice, boolean, password
    pub name: String,                  // parameter name
    pub description: Option<String>,   // parameter description
    pub default_value: Option<String>, // default value
    pub choices: Option<Vec<String>>,  // choices for select type
    pub trim: Option<bool>,            // trim string
    pub required: Option<bool>,        // CredentialsParameterDefinition
    pub credential_type: Option<String>, // CredentialsParameterDefinition
    pub project_name: Option<String>,  // RunParameterDefinition
    pub filter: Option<String>,        // RunParameterDefinition
}
