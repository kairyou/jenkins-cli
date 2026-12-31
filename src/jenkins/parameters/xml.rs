use anyhow::{anyhow, bail, Result};
use quick_xml::events::Event;
use std::collections::HashSet;

use super::{is_java_fqcn, normalize_default_value, PARAMETER_DEFINITIONS};
use crate::constants::ParamType;
use crate::jenkins::JenkinsJobParameter;

const INVALID_XML_ERROR: &str = "Invalid Jenkins job config XML";
const UNEXPECTED_HTML_ERROR: &str = "Unexpected HTML response instead of Jenkins job config XML";

const KNOWN_JOB_ROOTS: &[&[u8]] = &[
    b"project",
    b"flow-definition",
    b"maven2-moduleset",
    b"matrix-project",
    b"hudson.maven.MavenModuleSet",
    b"hudson.matrix.MatrixProject",
    b"hudson.ivy.IvyModuleSet",
    b"com.tikal.jenkins.plugins.multijob.MultiJobProject",
    b"org.jenkinsci.plugins.workflow.job.WorkflowJob",
];

const REJECTED_NON_JOB_ROOTS: &[&str] = &[
    "html",
    "error",
    "errors",
    "exception",
    "fault",
    "response",
    "status",
    "message",
    "rss",
    "feed",
    "svg",
    "null",
];

const ERROR_MARKER_TAGS: &[&str] = &["error", "errors", "exception", "fault", "html"];

const REJECTED_DIRECT_JOB_CHILDREN: &[&str] = &["message", "status"];

const TRUSTED_JOB_CHILD_TAGS: &[&[u8]] = &[
    b"properties",
    b"actions",
    b"definition",
    b"builders",
    b"triggers",
    b"scm",
    b"publishers",
    b"buildWrappers",
    b"keepDependencies",
    b"disabled",
    b"concurrentBuild",
    b"canRoam",
    b"blockBuildWhenDownstreamBuilding",
    b"blockBuildWhenUpstreamBuilding",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarField {
    Name,
    Description,
    DefaultValue,
    Trim,
    CredentialType,
    Required,
    Filter,
    ProjectName,
    ChoiceString,
}

struct ActiveField {
    kind: ScalarField,
    buf: String,
}

struct ActiveXmlParam {
    param: JenkinsJobParameter,
    has_name: bool,
    choices_seen: bool,
    in_choices: bool,
    choices: Vec<String>,
}

impl ActiveXmlParam {
    fn new(param_type: ParamType) -> Self {
        Self {
            param: JenkinsJobParameter {
                param_type: Some(param_type),
                ..Default::default()
            },
            has_name: false,
            choices_seen: false,
            in_choices: false,
            choices: Vec::new(),
        }
    }

    fn is_choice(&self) -> bool {
        self.param.param_type == Some(ParamType::Choice)
    }

    fn set_once_option<T>(slot: &mut Option<T>, value: T) -> Result<()> {
        if slot.replace(value).is_some() {
            bail!(INVALID_XML_ERROR);
        }
        Ok(())
    }

    fn apply_scalar(&mut self, kind: ScalarField, raw: String) -> Result<()> {
        let trimmed = raw.trim().to_string();
        match kind {
            ScalarField::Name => {
                if std::mem::replace(&mut self.has_name, true) {
                    bail!(INVALID_XML_ERROR);
                }
                self.param.name = trimmed;
            }
            ScalarField::Description => Self::set_once_option(&mut self.param.description, trimmed)?,
            ScalarField::DefaultValue => Self::set_once_option(&mut self.param.default_value, trimmed)?,
            ScalarField::Trim => Self::set_once_option(&mut self.param.trim, parse_strict_bool(&trimmed)?)?,
            ScalarField::CredentialType => Self::set_once_option(&mut self.param.credential_type, trimmed)?,
            ScalarField::Required => Self::set_once_option(&mut self.param.required, parse_strict_bool(&trimmed)?)?,
            ScalarField::Filter => Self::set_once_option(&mut self.param.filter, trimmed)?,
            ScalarField::ProjectName => Self::set_once_option(&mut self.param.project_name, trimmed)?,
            ScalarField::ChoiceString => self.choices.push(trimmed),
        }
        Ok(())
    }

    fn finalize(mut self, seen_names: &mut HashSet<String>) -> Result<JenkinsJobParameter> {
        if !self.has_name || self.param.name.is_empty() || !seen_names.insert(self.param.name.clone()) {
            bail!(INVALID_XML_ERROR);
        }

        match self.param.param_type.as_ref() {
            Some(ParamType::Boolean) => {
                if let Some(ref val) = self.param.default_value {
                    let _ = parse_strict_bool(val)?;
                }
            }
            Some(ParamType::Choice) => {
                if !self.choices_seen || self.choices.is_empty() {
                    bail!(INVALID_XML_ERROR);
                }
                self.param.choices = Some(self.choices);
            }
            Some(ParamType::Password) => {
                self.param.default_value =
                    normalize_default_value(self.param.param_type.as_ref(), self.param.default_value);
            }
            _ => {}
        }

        Ok(self.param)
    }
}

#[derive(Default)]
struct XmlParserState {
    depth: usize,
    seen_root: bool,
    known_job_root: bool,
    has_trusted_job_child: bool,
    in_properties: bool,
    in_params_property: bool,
    params_property_saw_definitions: bool,
    in_param_defs: bool,
    active_param: Option<ActiveXmlParam>,
    active_field: Option<ActiveField>,
    parameters: Vec<JenkinsJobParameter>,
    seen_names: HashSet<String>,
}

impl XmlParserState {
    fn handle_start(&mut self, tag: &[u8], has_plugin_attr: bool) -> Result<()> {
        if self.active_field.is_some() {
            bail!(INVALID_XML_ERROR);
        }
        if self.depth == 0 {
            if self.seen_root {
                bail!(INVALID_XML_ERROR);
            }
            self.seen_root = true;
            self.known_job_root = classify_root_tag(tag)?;
        }

        self.depth += 1;

        match self.depth {
            2 => {
                let tag_str = std::str::from_utf8(tag).map_err(|_| anyhow!(INVALID_XML_ERROR))?;
                if is_error_marker_tag(tag)
                    || REJECTED_DIRECT_JOB_CHILDREN
                        .iter()
                        .any(|rejected| tag_str.eq_ignore_ascii_case(rejected))
                    || tag == b"parameterDefinitions"
                    || tag == b"hudson.model.ParametersDefinitionProperty"
                    || PARAMETER_DEFINITIONS.contains_key(tag)
                {
                    bail!(INVALID_XML_ERROR);
                }
                if TRUSTED_JOB_CHILD_TAGS.contains(&tag) {
                    self.has_trusted_job_child = true;
                }
                if tag == b"properties" {
                    self.in_properties = true;
                }
            }
            3 if self.in_properties => {
                if is_error_marker_tag(tag) || tag == b"parameterDefinitions" || PARAMETER_DEFINITIONS.contains_key(tag)
                {
                    bail!(INVALID_XML_ERROR);
                }
                if tag == b"hudson.model.ParametersDefinitionProperty" {
                    self.in_params_property = true;
                    self.params_property_saw_definitions = false;
                }
            }
            3 if !self.in_properties && tag == b"hudson.model.ParametersDefinitionProperty" => {
                // Direct `ParametersDefinitionProperty` under a non-`properties` Job child (e.g.
                // misspelled `<propertie>`) is ambiguous and must not silently degrade to 0 params.
                bail!(INVALID_XML_ERROR);
            }
            4 if self.in_params_property => {
                if is_error_marker_tag(tag) || PARAMETER_DEFINITIONS.contains_key(tag) {
                    bail!(INVALID_XML_ERROR);
                }
                if tag == b"parameterDefinitions" {
                    if self.params_property_saw_definitions {
                        bail!(INVALID_XML_ERROR);
                    }
                    self.params_property_saw_definitions = true;
                    self.in_param_defs = true;
                }
            }
            4 if self.in_properties && tag == b"parameterDefinitions" => {
                // Direct `<parameterDefinitions>` under another property inside `<properties>`
                // (e.g. a misspelled `hudson.model.ParametersDefinitionProper`) is ambiguous and
                // must not silently degrade to 0 parameters.
                bail!(INVALID_XML_ERROR);
            }
            5 if self.in_param_defs => {
                if is_error_marker_tag(tag) {
                    bail!(INVALID_XML_ERROR);
                }
                if let Some(param_type) = PARAMETER_DEFINITIONS.get(tag) {
                    self.active_param = Some(ActiveXmlParam::new(param_type.clone()));
                } else if !is_plausible_unknown_parameter_tag(tag, has_plugin_attr) {
                    bail!(INVALID_XML_ERROR);
                }
            }
            6 => self.enter_param_child(tag)?,
            7 | 8 => self.enter_choices_descendant(tag)?,
            _ if self.active_param.as_ref().is_some_and(|p| p.in_choices) => {
                bail!(INVALID_XML_ERROR);
            }
            _ => {}
        }
        Ok(())
    }

    fn enter_param_child(&mut self, tag: &[u8]) -> Result<()> {
        let Some(param) = self.active_param.as_mut() else {
            return Ok(());
        };
        if is_error_marker_tag(tag) {
            bail!(INVALID_XML_ERROR);
        }
        if tag == b"choices" {
            if param.choices_seen {
                bail!(INVALID_XML_ERROR);
            }
            param.choices_seen = true;
            param.in_choices = true;
        } else if let Some(kind) = scalar_field_for_tag(tag) {
            self.active_field = Some(ActiveField {
                kind,
                buf: String::new(),
            });
        }
        Ok(())
    }

    fn enter_choices_descendant(&mut self, tag: &[u8]) -> Result<()> {
        let Some(param) = self.active_param.as_ref() else {
            return Ok(());
        };
        if !param.in_choices {
            return Ok(());
        }
        if !param.is_choice() {
            // Non-Choice supported parameters must not contain choice items.
            bail!(INVALID_XML_ERROR);
        }
        if tag == b"string" {
            self.active_field = Some(ActiveField {
                kind: ScalarField::ChoiceString,
                buf: String::new(),
            });
            Ok(())
        } else if self.depth == 7 && is_choices_wrapper(tag) {
            Ok(())
        } else {
            bail!(INVALID_XML_ERROR);
        }
    }

    fn handle_text_fragment(&mut self, text: &str) -> Result<()> {
        if self.depth == 0 {
            if !text.trim().is_empty() {
                bail!(INVALID_XML_ERROR);
            }
            return Ok(());
        }
        if let Some(field) = self.active_field.as_mut() {
            field.buf.push_str(text);
        } else if !text.trim().is_empty() && self.forbids_stray_text() {
            bail!(INVALID_XML_ERROR);
        }
        Ok(())
    }

    fn forbids_stray_text(&self) -> bool {
        self.depth == 1
            || (self.in_properties && self.depth == 2)
            || (self.in_params_property && self.depth == 3)
            || (self.in_param_defs && self.depth == 4)
            || (self.active_param.is_some() && self.depth == 5)
            || self.active_param.as_ref().is_some_and(|p| p.in_choices)
    }

    fn handle_end(&mut self, tag: &[u8]) -> Result<()> {
        if self.depth == 0 {
            bail!(INVALID_XML_ERROR);
        }

        if let Some(field) = self.active_field.take() {
            if let Some(param) = self.active_param.as_mut() {
                param.apply_scalar(field.kind, field.buf)?;
            }
        }

        match self.depth {
            2 if self.in_properties && tag == b"properties" => {
                self.in_properties = false;
            }
            3 if self.in_params_property && tag == b"hudson.model.ParametersDefinitionProperty" => {
                if !self.params_property_saw_definitions {
                    bail!(INVALID_XML_ERROR);
                }
                self.in_params_property = false;
                self.params_property_saw_definitions = false;
            }
            4 if self.in_param_defs && tag == b"parameterDefinitions" => {
                self.in_param_defs = false;
            }
            5 => {
                if let Some(finished) = self.active_param.take() {
                    self.parameters.push(finished.finalize(&mut self.seen_names)?);
                }
            }
            6 => {
                if let Some(param) = self.active_param.as_mut() {
                    if tag == b"choices" {
                        param.in_choices = false;
                    }
                }
            }
            _ => {}
        }

        self.depth -= 1;
        Ok(())
    }

    fn finish(self) -> Result<Vec<JenkinsJobParameter>> {
        if !self.seen_root || self.depth != 0 || self.active_param.is_some() || self.active_field.is_some() {
            bail!(INVALID_XML_ERROR);
        }
        if !self.known_job_root && !self.has_trusted_job_child {
            bail!(INVALID_XML_ERROR);
        }
        Ok(self.parameters)
    }
}

fn scalar_field_for_tag(tag: &[u8]) -> Option<ScalarField> {
    match tag {
        b"name" => Some(ScalarField::Name),
        b"description" => Some(ScalarField::Description),
        b"defaultValue" => Some(ScalarField::DefaultValue),
        b"trim" => Some(ScalarField::Trim),
        b"credentialType" => Some(ScalarField::CredentialType),
        b"required" => Some(ScalarField::Required),
        b"filter" => Some(ScalarField::Filter),
        b"projectName" => Some(ScalarField::ProjectName),
        _ => None,
    }
}

fn parse_strict_bool(value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!(INVALID_XML_ERROR),
    }
}

fn validate_attributes(e: &quick_xml::events::BytesStart<'_>) -> Result<bool> {
    let mut has_plugin_attr = false;
    for attr in e.attributes() {
        let attr = attr.map_err(|_| anyhow!(INVALID_XML_ERROR))?;
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|_| anyhow!(INVALID_XML_ERROR))?;
        if value.contains('\0') {
            bail!(INVALID_XML_ERROR);
        }
        if attr.key.as_ref() == b"plugin" && !value.trim().is_empty() {
            has_plugin_attr = true;
        }
    }
    Ok(has_plugin_attr)
}

fn validate_xml_decl(e: &quick_xml::events::BytesDecl<'_>) -> Result<()> {
    e.version().map_err(|_| anyhow!(INVALID_XML_ERROR))?;
    if let Some(enc_res) = e.encoding() {
        let enc_bytes = enc_res.map_err(|_| anyhow!(INVALID_XML_ERROR))?;
        let enc = std::str::from_utf8(enc_bytes.as_ref())
            .map_err(|_| anyhow!(INVALID_XML_ERROR))?
            .trim();
        if !enc.eq_ignore_ascii_case("utf-8") && !enc.eq_ignore_ascii_case("utf8") {
            bail!(INVALID_XML_ERROR);
        }
    }
    Ok(())
}

fn is_error_marker_tag(tag: &[u8]) -> bool {
    std::str::from_utf8(tag)
        .map(|s| ERROR_MARKER_TAGS.iter().any(|m| s.eq_ignore_ascii_case(m)))
        .unwrap_or(false)
}

fn classify_root_tag(tag: &[u8]) -> Result<bool> {
    let tag_str = std::str::from_utf8(tag).map_err(|_| anyhow!(INVALID_XML_ERROR))?;
    if tag_str.eq_ignore_ascii_case("html") {
        bail!(UNEXPECTED_HTML_ERROR);
    }
    if REJECTED_NON_JOB_ROOTS
        .iter()
        .any(|rejected| tag_str.eq_ignore_ascii_case(rejected))
    {
        bail!(INVALID_XML_ERROR);
    }
    Ok(KNOWN_JOB_ROOTS.contains(&tag))
}

fn is_plausible_unknown_parameter_tag(tag: &[u8], has_plugin_attr: bool) -> bool {
    let Ok(tag_str) = std::str::from_utf8(tag) else {
        return false;
    };
    if REJECTED_NON_JOB_ROOTS
        .iter()
        .any(|rejected| tag_str.eq_ignore_ascii_case(rejected))
    {
        return false;
    }
    has_plugin_attr || is_java_fqcn(tag_str) || tag_str.ends_with("ParameterDefinition")
}

fn is_choices_wrapper(tag: &[u8]) -> bool {
    matches!(tag, b"a" | b"list" | b"set")
}

fn resolve_general_ref(e: &quick_xml::events::BytesRef<'_>) -> Result<String> {
    if let Some(ch) = e.resolve_char_ref().map_err(|_| anyhow!(INVALID_XML_ERROR))? {
        if ch == '\0' {
            bail!(INVALID_XML_ERROR);
        }
        return Ok(ch.to_string());
    }
    let name = e.decode().map_err(|_| anyhow!(INVALID_XML_ERROR))?;
    quick_xml::escape::resolve_xml_entity(name.as_ref())
        .map(str::to_string)
        .ok_or_else(|| anyhow!(INVALID_XML_ERROR))
}

/// Strictly validate raw XML bytes (valid UTF-8, optional UTF-8 BOM) and parse Jenkins parameters.
pub(crate) fn try_parse_job_parameters_from_xml_bytes(bytes: &[u8]) -> Result<Vec<JenkinsJobParameter>> {
    let xml_data = std::str::from_utf8(bytes).map_err(|_| anyhow!("Invalid UTF-8 in Jenkins job config XML"))?;
    try_parse_job_parameters_from_xml(xml_data)
}

/// Strictly validate a Jenkins job `/config.xml` document and parse supported parameters.
pub(crate) fn try_parse_job_parameters_from_xml(xml_data: &str) -> Result<Vec<JenkinsJobParameter>> {
    if xml_data.bytes().any(|b| b == 0) {
        bail!(INVALID_XML_ERROR);
    }
    let xml = xml_data.strip_prefix('\u{FEFF}').unwrap_or(xml_data);
    if xml.trim().is_empty() {
        bail!(INVALID_XML_ERROR);
    }

    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().trim_text(false);

    let mut state = XmlParserState::default();

    loop {
        let at_document_start = reader.buffer_position() == 0;
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                let has_plugin_attr = validate_attributes(e)?;
                state.handle_start(e.name().as_ref(), has_plugin_attr)?;
            }
            Ok(Event::End(ref e)) => {
                state.handle_end(e.name().as_ref())?;
            }
            Ok(Event::Text(ref e)) => {
                let decoded = e.decode().map_err(|_| anyhow!(INVALID_XML_ERROR))?;
                state.handle_text_fragment(decoded.as_ref())?;
            }
            Ok(Event::GeneralRef(ref e)) => {
                let resolved = resolve_general_ref(e)?;
                state.handle_text_fragment(&resolved)?;
            }
            Ok(Event::CData(ref e)) => {
                let text = std::str::from_utf8(e.as_ref()).map_err(|_| anyhow!(INVALID_XML_ERROR))?;
                if state.depth == 0 {
                    bail!(INVALID_XML_ERROR);
                }
                state.handle_text_fragment(text)?;
            }
            Ok(Event::DocType(ref e)) => {
                let raw = std::str::from_utf8(e.as_ref()).map_err(|_| anyhow!(INVALID_XML_ERROR))?;
                if raw
                    .split_whitespace()
                    .next()
                    .is_some_and(|head| head.eq_ignore_ascii_case("html"))
                {
                    bail!(UNEXPECTED_HTML_ERROR);
                }
            }
            Ok(Event::Decl(ref e)) => {
                if !at_document_start {
                    bail!(INVALID_XML_ERROR);
                }
                validate_xml_decl(e)?;
            }
            Ok(Event::Comment(_) | Event::PI(_)) => {}
            Ok(Event::Empty(_)) => bail!(INVALID_XML_ERROR),
            Ok(Event::Eof) => break,
            Err(_) => bail!(INVALID_XML_ERROR),
        }
    }

    state.finish()
}
