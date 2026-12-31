use serde_json::json;

use super::{
    parse_job_parameters_from_json, parse_job_parameters_from_xml, try_parse_job_parameters_from_json,
    try_parse_job_parameters_from_json_api, try_parse_job_parameters_from_xml, try_parse_job_parameters_from_xml_bytes,
};
use crate::constants::{ParamType, DEFAULT_PARAM_VALUE};

#[test]
fn xml_valid_job_roots_empty_jobs_bom_cdata_entities_and_unicode() {
    for (idx, valid_empty) in [
        "<project/>",
        "<project></project>",
        "<flow-definition/>",
        "<maven2-moduleset/>",
        "<matrix-project></matrix-project>",
        "\u{FEFF}<?xml version='1.1' encoding='UTF-8'?><flow-definition><properties/></flow-definition>",
        "<com.example.CustomJob><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions/></hudson.model.ParametersDefinitionProperty></properties></com.example.CustomJob>",
        "<com.example.CustomJob><actions/><keepDependencies>false</keepDependencies></com.example.CustomJob>",
    ]
    .iter()
    .enumerate()
    {
        let parsed = try_parse_job_parameters_from_xml(valid_empty).expect("valid empty job XML should parse");
        assert!(parsed.is_empty(), "case {idx}: expected 0 params");
    }

    let xml_with_bom_cdata_and_unicode = "\u{FEFF}<?xml version='1.1' encoding='UTF-8'?>
        <project>
            <description>Job-level description must not bleed</description>
            <scm><branches><hudson.plugins.git.BranchSpec><name>*/main</name></hudson.plugins.git.BranchSpec></branches></scm>
            <properties>
                <hudson.model.ParametersDefinitionProperty>
                    <parameterDefinitions>
                        <hudson.model.FileParameterDefinition>
                            <name>SHARED_NAME</name>
                            <description>Unsupported file desc must not bleed</description>
                        </hudson.model.FileParameterDefinition>
                        <custom-param plugin=\"custom@1.0\">
                            <name>PLUGIN_PARAM</name>
                        </custom-param>
                        <hudson.model.StringParameterDefinition>
                            <name>SHARED_NAME</name>
                            <description><![CDATA[Raw <tag> & 中文描述 🚀]]></description>
                            <defaultValue>a &amp; b &#65; &#x42;</defaultValue>
                            <trim>false</trim>
                        </hudson.model.StringParameterDefinition>
                        <hudson.model.PasswordParameterDefinition>
                            <name>SECRET_NO_DEFAULT</name>
                        </hudson.model.PasswordParameterDefinition>
                        <hudson.model.PasswordParameterDefinition>
                            <name>SECRET_EMPTY_DEFAULT</name>
                            <defaultValue/>
                        </hudson.model.PasswordParameterDefinition>
                        <hudson.model.ChoiceParameterDefinition>
                            <name>ENV</name>
                            <choices class=\"java.util.Arrays$ArrayList\">
                                <a class=\"string-array\">
                                    <string/>
                                    <string>prod</string>
                                </a>
                            </choices>
                        </hudson.model.ChoiceParameterDefinition>
                    </parameterDefinitions>
                </hudson.model.ParametersDefinitionProperty>
            </properties>
        </project>";

    let params = try_parse_job_parameters_from_xml(xml_with_bom_cdata_and_unicode).unwrap();
    assert_eq!(params.len(), 4);
    assert!(params[0].name == "SHARED_NAME");
    assert!(params[0].param_type == Some(ParamType::String));
    assert!(params[0].description.as_deref() == Some("Raw <tag> & 中文描述 🚀"));
    assert!(params[0].default_value.as_deref() == Some("a & b A B"));
    assert!(params[0].trim == Some(false));

    assert!(params[1].name == "SECRET_NO_DEFAULT");
    assert!(params[1].default_value.as_deref() == Some(DEFAULT_PARAM_VALUE));
    assert!(params[2].name == "SECRET_EMPTY_DEFAULT");
    assert!(params[2].default_value.as_deref() == Some(DEFAULT_PARAM_VALUE));

    assert!(params[3].name == "ENV");
    assert!(params[3].choices.as_deref() == Some(&["".to_string(), "prod".to_string()][..]));
}

#[test]
fn xml_isolates_job_scm_and_unsupported_sibling_fields_from_supported_params() {
    let xml = r#"<project>
        <description>Top Job Desc</description>
        <properties>
            <hudson.model.ParametersDefinitionProperty>
                <parameterDefinitions>
                    <com.cloudbees.plugins.credentials.CredentialsParameterDefinition>
                        <name>CRED</name>
                        <description>Cred Desc</description>
                        <defaultValue>cred-id-secret</defaultValue>
                        <credentialType>SomeCredType</credentialType>
                        <required>true</required>
                    </com.cloudbees.plugins.credentials.CredentialsParameterDefinition>
                    <hudson.model.StringParameterDefinition>
                        <name>CLEAN_PARAM</name>
                        <defaultValue/>
                    </hudson.model.StringParameterDefinition>
                </parameterDefinitions>
            </hudson.model.ParametersDefinitionProperty>
        </properties>
    </project>"#;

    let params = try_parse_job_parameters_from_xml(xml).unwrap();
    assert_eq!(params.len(), 1);
    assert!(params[0].name == "CLEAN_PARAM");
    assert!(params[0].description.is_none());
    assert!(params[0].default_value.as_deref() == Some(""));
    assert!(params[0].credential_type.is_none());
    assert!(params[0].required.is_none());
}

#[test]
fn xml_rejects_malformed_containers_entities_nul_encoding_and_ambiguous_fields() {
    let canary = "SECRET_XML_CANARY_中文";

    let bad_utf8: Vec<u8> = [b"<project>".as_slice(), &[0xff, 0xfe], b"</project>"].concat();
    let utf8_err = try_parse_job_parameters_from_xml_bytes(&bad_utf8)
        .expect_err("invalid UTF-8 bytes must fail")
        .to_string();
    assert!(utf8_err.contains("Invalid UTF-8"));

    let nul_name = "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A\0B</name></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>";

    let invalid_cases = [
        "",
        "   \n\t  ",
        "<!DOCTYPE html><html><body>SECRET_XML_CANARY_中文</body></html>",
        "<html><body>SECRET_XML_CANARY_中文</body></html>",
        "<error><message>SECRET_XML_CANARY_中文</message></error>",
        "<unknown/>",
        "<unknown><foo>SECRET_XML_CANARY_中文</foo></unknown>",
        "<project></project><project></project>",
        "<project><properties>",
        // NUL char, char ref &#0;, attribute undefined entity, conflicting XML encoding
        nul_name,
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A&#0;B</name></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project attr=\"&bogus;\"/>",
        "<?xml version='1.0' encoding='UTF-16'?><project/>",
        "<?xml version='1.0' encoding='ISO-8859-1'?><project/>",
        "<project/><?xml version='1.0'?>",
        "<?xml version='1.0'?><?xml version='1.0'?><project/>",
        // Stray text and error/misplaced containers directly in Job / properties / parameterDefinitions / supported param
        "<project>error</project>",
        "<project><error>SECRET_XML_CANARY_中文</error></project>",
        "<project><properties>error</properties></project>",
        "<project><properties><error>SECRET_XML_CANARY_中文</error></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><error>SECRET_XML_CANARY_中文</error><parameterDefinitions/></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><error>SECRET_XML_CANARY_中文</error></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><parameterDefinitions/></properties></project>",
        "<project><propertie><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>GIT_BRANCH</name></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></propertie></project>",
        "<project><properties><hudson.model.ParametersDefinitionProper><parameterDefinitions><hudson.model.StringParameterDefinition><name>GIT_BRANCH</name></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProper></properties></project>",
        "<project><parameterDefinitions/></project>",
        "<project><hudson.model.ParametersDefinitionProperty><parameterDefinitions/></hudson.model.ParametersDefinitionProperty></project>",
        // Junk tags in parameterDefinitions must not pass as unknown plugins
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><null/></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><error>SECRET_XML_CANARY_中文</error></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><oops/></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        // Undefined or malformed entities
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><defaultValue>&bogus;</defaultValue></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><defaultValue>&#xZZZ;</defaultValue></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        // ParametersDefinitionProperty missing or misspelled parameterDefinitions
        "<project><properties><hudson.model.ParametersDefinitionProperty/></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinition/></hudson.model.ParametersDefinitionProperty></properties></project>",
        // Missing / empty / duplicate supported parameter names
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition/></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>   </name></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>DUP</name></hudson.model.StringParameterDefinition><hudson.model.TextParameterDefinition><name>DUP</name></hudson.model.TextParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        // Duplicate scalar fields or duplicate choices on same supported parameter
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><defaultValue>one</defaultValue><defaultValue>two</defaultValue></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><trim>true</trim><trim>false</trim></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.ChoiceParameterDefinition><name>ENV</name><choices><a><string>a</string></a></choices><choices><a><string>b</string></a></choices></hudson.model.ChoiceParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        // Non-Choice supported parameter with non-empty choices
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><choices><a><string>x</string></a></choices></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        // Invalid booleans
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name>A</name><trim>yes</trim></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.BooleanParameterDefinition><name>FLAG</name><defaultValue>maybe</defaultValue></hudson.model.BooleanParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        // Unusable Choice (missing, empty, stray text) and nested tag in scalar field
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.ChoiceParameterDefinition><name>ENV</name></hudson.model.ChoiceParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.ChoiceParameterDefinition><name>ENV</name><choices/></hudson.model.ChoiceParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.ChoiceParameterDefinition><name>ENV</name><choices>sit,uat</choices></hudson.model.ChoiceParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
        "<project><properties><hudson.model.ParametersDefinitionProperty><parameterDefinitions><hudson.model.StringParameterDefinition><name><bad/></name></hudson.model.StringParameterDefinition></parameterDefinitions></hudson.model.ParametersDefinitionProperty></properties></project>",
    ];

    for (idx, raw) in invalid_cases.iter().enumerate() {
        let err = try_parse_job_parameters_from_xml(raw)
            .expect_err("expected XML rejection")
            .to_string();
        assert!(!err.contains(canary), "case {idx}: XML error leaked canary");
        assert!(
            parse_job_parameters_from_xml(raw).is_empty(),
            "case {idx}: public wrapper must return empty"
        );
    }
}

#[test]
fn json_api_requires_trusted_property_array_and_rejects_conflicts_and_error_objects() {
    assert!(try_parse_job_parameters_from_json_api(&json!({"property": []}))
        .unwrap()
        .is_empty());
    assert!(try_parse_job_parameters_from_json_api(
        &json!({"_class": "hudson.model.FreeStyleProject", "property": [{}]})
    )
    .unwrap()
    .is_empty());

    let payload = json!({
        "property": [
            null,
            { "_class": "com.other.OtherProperty", "parameterDefinitions": "ignored-other-property" },
            {
                "_class": "hudson.model.ParametersDefinitionProperty",
                "parameterDefinitions": [
                    {
                        "_class": "hudson.model.FileParameterDefinition",
                        "name": "SHARED",
                        "type": "FileParameterDefinition"
                    },
                    {
                        "_class": "hudson.model.StringParameterDefinition",
                        "name": "SHARED",
                        "description": null,
                        "defaultParameterValue": null,
                        "choices": null,
                        "trim": null
                    },
                    {
                        "_class": "hudson.model.PasswordParameterDefinition",
                        "name": "PWD",
                        "defaultParameterValue": null
                    },
                    {
                        "_class": "hudson.model.ChoiceParameterDefinition",
                        "name": "ENV",
                        "choices": ["", "prod"]
                    }
                ]
            }
        ]
    });
    let params = try_parse_job_parameters_from_json_api(&payload).unwrap();
    assert_eq!(params.len(), 3);
    assert!(params[0].name == "SHARED");
    assert!(params[0].param_type == Some(ParamType::String));
    assert!(params[1].name == "PWD");
    assert!(params[1].default_value.as_deref() == Some(DEFAULT_PARAM_VALUE));
    assert!(params[2].choices.as_deref() == Some(&["".to_string(), "prod".to_string()][..]));

    // Public API keeps `actions` + `property` mirror deduplication compatibility.
    let with_actions = json!({
        "actions": [{
            "parameterDefinitions": [
                { "_class": "hudson.model.StringParameterDefinition", "name": "BRANCH", "defaultParameterValue": { "value": "main" } }
            ]
        }],
        "property": [{
            "_class": "hudson.model.ParametersDefinitionProperty",
            "parameterDefinitions": [
                { "_class": "hudson.model.StringParameterDefinition", "name": "BRANCH", "defaultParameterValue": { "value": "main" } }
            ]
        }]
    });
    let public_params = try_parse_job_parameters_from_json(&with_actions).unwrap();
    assert_eq!(public_params.len(), 1);
    assert!(public_params[0].name == "BRANCH");

    let api_invalid_cases = [
        json!(null),
        json!([]),
        json!({}),
        json!({"error": "SECRET_JSON_CANARY"}),
        json!({"error": "SECRET_JSON_CANARY", "property": []}),
        json!({"errors": ["SECRET_JSON_CANARY"], "property": []}),
        json!({"exception": "SECRET_JSON_CANARY", "property": []}),
        json!({"property": [{"error": "SECRET_JSON_CANARY"}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProper", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "name": "GIT_BRANCH"}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "name": "A", "error": "SECRET_JSON_CANARY"}]}]}),
        json!({"_class": "hudson.model.FreeStyleProject"}),
        json!({"actions": []}),
        json!({"property": null}),
        json!({"property": "bad"}),
        json!({"property": [123]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty"}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": null}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": "bad"}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [null]}]}),
        // Error/corrupt definition inside parameterDefinitions must not be skipped as unknown plugin
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"type": "error", "message": "SECRET_JSON_CANARY"}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"name": "NO_TYPE"}]}]}),
        // Conflicting `_class` and `type` (especially String vs Password)
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.PasswordParameterDefinition", "type": "StringParameterDefinition", "name": "SECRET"}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "type": "PasswordParameterDefinition", "name": "SECRET"}]}]}),
        // Non-Choice with non-empty choices
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "name": "A", "choices": ["x"]}]}]}),
        // Duplicate supported names within same or across property entries
        json!({"property": [
            {"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "name": "CROSS_DUP"}]},
            {"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.TextParameterDefinition", "name": "CROSS_DUP"}]}
        ]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [
            {"_class": "hudson.model.StringParameterDefinition", "name": "DUP"},
            {"_class": "hudson.model.TextParameterDefinition", "name": "DUP"}
        ]}]}),
        // Empty name, invalid booleans, unusable Choice
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "name": "   "}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.StringParameterDefinition", "name": "A", "trim": "true"}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.BooleanParameterDefinition", "name": "FLAG", "defaultParameterValue": {"value": "maybe"}}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.ChoiceParameterDefinition", "name": "ENV", "choices": []}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.ChoiceParameterDefinition", "name": "ENV"}]}]}),
        json!({"property": [{"_class": "hudson.model.ParametersDefinitionProperty", "parameterDefinitions": [{"_class": "hudson.model.ChoiceParameterDefinition", "name": "ENV", "choices": [null]}]}]}),
    ];

    for (idx, api_invalid) in api_invalid_cases.iter().enumerate() {
        let err = try_parse_job_parameters_from_json_api(api_invalid)
            .expect_err("expected JSON API rejection")
            .to_string();
        assert!(
            !err.contains("SECRET_JSON_CANARY"),
            "case {idx}: JSON error leaked canary"
        );
    }

    assert!(parse_job_parameters_from_json(&json!({"error": "bad"})).is_empty());
    assert!(parse_job_parameters_from_json(&json!({"property": "bad"})).is_empty());
}
