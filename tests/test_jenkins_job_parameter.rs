use jenkins::{
    constants::DEFAULT_PARAM_VALUE,
    jenkins::{parse_job_parameters_from_json, parse_job_parameters_from_xml},
};

const JOB_PARAMETERS_CONFIG_XML: &str = include_str!("fixtures/job_parameters_config.xml");
const JOB_PARAMETERS_API_JSON: &str = include_str!("fixtures/job_parameters_api.json");

#[test]
fn parse_parameters_from_xml() {
    let parameters = parse_job_parameters_from_xml(JOB_PARAMETERS_CONFIG_XML);

    assert_eq!(parameters.len(), 5);
    assert_eq!(parameters[0].name, "Git_Branch");
    assert_eq!(parameters[0].default_value.as_deref(), Some("master"));
    assert_eq!(parameters[0].trim, Some(true));

    let boolean_param = parameters.iter().find(|param| param.name == "Boolean test").unwrap();
    assert_eq!(boolean_param.description.as_deref(), Some("Boolean & safe!"));

    let choice_values = parameters[1].choices.as_ref().expect("choice values exist");
    assert_eq!(choice_values.len(), 3);
    assert_eq!(choice_values[0], "");

    let password_param = parameters
        .iter()
        .find(|param| param.name == "Password test")
        .expect("password param exists");
    assert_eq!(password_param.default_value.as_deref(), Some(DEFAULT_PARAM_VALUE));
}

#[test]
fn parse_parameters_from_json() {
    let json_data: serde_json::Value = serde_json::from_str(JOB_PARAMETERS_API_JSON).unwrap();

    let parameters = parse_job_parameters_from_json(&json_data);
    // FILE_UPLOAD, Credentials and RUN_BUILD should be filtered out.
    assert_eq!(parameters.len(), 5);

    let string_param = parameters
        .iter()
        .find(|param| param.name == "GIT_BRANCH")
        .expect("string param exists");
    assert_eq!(string_param.default_value.as_deref(), Some("main"));

    let password_param = parameters
        .iter()
        .find(|param| param.name == "PASSWORD")
        .expect("password param exists");
    assert_eq!(password_param.default_value.as_deref(), Some(DEFAULT_PARAM_VALUE));

    let text_param = parameters
        .iter()
        .find(|param| param.name == "Multi-line")
        .expect("text param exists");
    assert_eq!(text_param.default_value.as_deref(), Some("aa\nbb"));
    assert_eq!(text_param.trim, None);

    let choice_param = parameters
        .iter()
        .find(|param| param.name == "APP_ENV")
        .expect("choice param exists");
    assert_eq!(choice_param.choices.as_ref().map(|choices| choices.len()), Some(3));

    let boolean_param = parameters
        .iter()
        .find(|param| param.name == "IS_DEBUG")
        .expect("boolean param exists");
    assert_eq!(boolean_param.default_value.as_deref(), Some("true"));

    assert!(parameters.iter().all(|param| param.name != "Credentials"));
    assert!(parameters.iter().all(|param| param.name != "RUN_BUILD"));
    assert!(parameters.iter().all(|param| param.name != "FILE_UPLOAD"));
}

#[test]
fn public_parameter_parsers_return_empty_on_invalid_input_and_keep_actions_compat() {
    assert!(parse_job_parameters_from_xml("").is_empty());
    assert!(parse_job_parameters_from_xml("<html><body><meta>login</body></html>").is_empty());
    assert!(parse_job_parameters_from_xml("<project><properties>").is_empty());
    assert!(parse_job_parameters_from_json(&serde_json::json!({"error": "denied"})).is_empty());

    let actions_only = serde_json::json!({
        "actions": [{
            "parameterDefinitions": [{
                "_class": "hudson.model.StringParameterDefinition",
                "name": "BRANCH",
                "defaultParameterValue": { "value": "main" }
            }]
        }]
    });
    let parsed = parse_job_parameters_from_json(&actions_only);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, "BRANCH");
    assert_eq!(parsed[0].default_value.as_deref(), Some("main"));
}
