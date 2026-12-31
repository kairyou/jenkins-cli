use std::io::{BufRead, BufReader};

use super::{normalize_default_value, PARAMETER_DEFINITIONS};
use crate::jenkins::JenkinsJobParameter;

/// extract text from xml
fn extract_text(e: quick_xml::events::BytesText) -> String {
    let text = e.decode().unwrap_or_default();
    quick_xml::escape::unescape(&text)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn read_element_text<R: BufRead>(
    reader: &mut quick_xml::Reader<R>,
    end: quick_xml::name::QName<'_>,
    buf: &mut Vec<u8>,
) -> String {
    buf.clear();
    let text = reader.read_text_into(end, buf).map(extract_text).unwrap_or_default();
    buf.clear();
    text
}

/// Parse Jenkins job parameters from XML data.
pub fn parse_job_parameters_from_xml(xml_data: &str) -> Vec<JenkinsJobParameter> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(BufReader::new(xml_data.as_bytes()));
    let mut buf = vec![];
    let mut text_buf = vec![];

    let mut parameters = vec![];
    let mut current_param = JenkinsJobParameter::default();

    let mut inside_choices = false;
    let mut choices = vec![];

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e.name().as_ref() {
                val if PARAMETER_DEFINITIONS.contains_key(val) => {
                    current_param.param_type = Some(PARAMETER_DEFINITIONS[val].clone());
                }
                b"name" => {
                    current_param.name = read_element_text(&mut reader, e.name(), &mut text_buf);
                }
                b"description" => {
                    current_param.description = Some(read_element_text(&mut reader, e.name(), &mut text_buf));
                }
                b"defaultValue" => {
                    let value = read_element_text(&mut reader, e.name(), &mut text_buf);
                    current_param.default_value =
                        normalize_default_value(current_param.param_type.as_ref(), Some(value));
                }
                b"trim" => {
                    current_param.trim = Some(read_element_text(&mut reader, e.name(), &mut text_buf) == "true");
                }
                b"credentialType" => {
                    current_param.credential_type = Some(read_element_text(&mut reader, e.name(), &mut text_buf));
                }
                b"required" => {
                    current_param.required = Some(read_element_text(&mut reader, e.name(), &mut text_buf) == "true");
                }
                b"filter" => {
                    current_param.filter = Some(read_element_text(&mut reader, e.name(), &mut text_buf));
                }
                b"projectName" => {
                    current_param.project_name = Some(read_element_text(&mut reader, e.name(), &mut text_buf));
                }
                b"choices" => {
                    inside_choices = true;
                }
                b"string" if inside_choices => {
                    choices.push(read_element_text(&mut reader, e.name(), &mut text_buf));
                }
                _ => {}
            },
            Ok(Event::Empty(ref e)) => match e.name().as_ref() {
                b"string" if inside_choices => {
                    choices.push(String::new()); // handles self-closing <string/>
                }
                _ => {}
            },
            Ok(Event::End(ref e)) => match e.name().as_ref() {
                b"choices" => {
                    inside_choices = false;
                    current_param.choices = Some(std::mem::take(&mut choices));
                }
                val if PARAMETER_DEFINITIONS.contains_key(val) => {
                    // println!("type: {:?}, name: {:?}", current_param.param_type, current_param.name);
                    parameters.push(std::mem::take(&mut current_param));
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => panic!("Error: {:?}", e),
            _ => {}
        }
        buf.clear();
    }

    parameters
}
