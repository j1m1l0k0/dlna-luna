//! SOAP 1.1 request parsing, action dispatch and response generation.
//!
//! Incoming control requests are untrusted XML. The parser caps body size,
//! depth, event count and argument sizes, rejects DOCTYPE declarations and
//! never resolves external entities.

use std::sync::Arc;

use quick_xml::events::Event;
use quick_xml::Reader;

use crate::core::errors::{UpnpErrorCode, UpnpFault};
use crate::core::state::SharedState;
use crate::dlna::connection_manager;
use crate::dlna::content_directory::{self, ContentDirectoryContext};
use crate::dlna::device_description::{
    CD_SERVICE_TYPE, CM_SERVICE_TYPE, REGISTRAR_SERVICE_TYPE,
};
use crate::dlna::xml::{escape_text, unescape};

/// Maximum accepted SOAP request body.
pub const MAX_SOAP_BODY_BYTES: usize = 64 * 1024;
const MAX_SOAP_EVENTS: usize = 20_000;
const MAX_SOAP_DEPTH: usize = 16;
const MAX_ARGS: usize = 64;
const MAX_ARG_TEXT: usize = 16 * 1024;

/// A parsed SOAP control request.
#[derive(Debug, Clone)]
pub struct SoapRequest {
    pub service_type: String,
    pub action: String,
    pub arguments: Vec<(String, String)>,
}

impl SoapRequest {
    pub fn arg(&self, name: &str) -> Option<&str> {
        self.arguments
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn require(&self, name: &str) -> Result<&str, UpnpFault> {
        self.arg(name).ok_or_else(|| {
            UpnpFault::with_description(
                UpnpErrorCode::InvalidArgs,
                format!("Missing required argument '{name}'"),
            )
        })
    }

    pub fn require_usize(&self, name: &str) -> Result<usize, UpnpFault> {
        let raw = self.require(name)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        trimmed.parse::<usize>().map_err(|_| {
            UpnpFault::with_description(
                UpnpErrorCode::InvalidArgs,
                format!("Argument '{name}' must be a non-negative integer"),
            )
        })
    }
}

fn invalid(message: impl Into<String>) -> UpnpFault {
    UpnpFault::with_description(UpnpErrorCode::InvalidAction, message)
}

fn local_name(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.rsplit(':').next().unwrap_or(&text).to_string()
}

/// Parse a `SOAPAction` header: `"urn:...:service:ContentDirectory:1#Browse"`.
/// Returns `(service_type, action)`.
pub fn parse_soap_action_header(value: &str) -> Option<(String, String)> {
    let trimmed = value.trim().trim_matches('"').trim();
    let (service, action) = trimmed.split_once('#')?;
    let service = service.trim();
    let action = action.trim();
    if service.is_empty() || action.is_empty() {
        return None;
    }
    Some((service.to_string(), action.to_string()))
}

/// Parse a SOAP envelope into a [`SoapRequest`].
///
/// `header_service` is the service type from the `SOAPAction` header, used
/// when the action element does not declare its own namespace.
pub fn parse_soap_request(
    header_service: Option<&str>,
    body: &str,
) -> Result<SoapRequest, UpnpFault> {
    if body.len() > MAX_SOAP_BODY_BYTES {
        return Err(invalid("SOAP body is too large"));
    }
    let mut reader = Reader::from_str(body);
    reader.config_mut().trim_text(false);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_end_names = true;

    let mut path: Vec<String> = Vec::new();
    let mut action: Option<String> = None;
    let mut service_type: Option<String> = None;
    let mut arguments: Vec<(String, String)> = Vec::new();
    let mut current_arg: Option<String> = None;
    let mut text = String::new();
    let mut events = 0usize;

    loop {
        events += 1;
        if events > MAX_SOAP_EVENTS {
            return Err(invalid("SOAP body has too many XML events"));
        }
        let event = reader
            .read_event()
            .map_err(|e| invalid(format!("Malformed SOAP XML: {e}")))?;
        match event {
            Event::Start(e) => {
                let name = local_name(e.name().as_ref());
                if path.len() >= MAX_SOAP_DEPTH {
                    return Err(invalid("SOAP body nesting is too deep"));
                }
                path.push(name.clone());

                match path.len() {
                    1 => {
                        if name != "Envelope" {
                            return Err(invalid("SOAP body must start with an Envelope element"));
                        }
                    }
                    2 => {
                        if name != "Body" {
                            return Err(invalid("SOAP Envelope must contain a Body element"));
                        }
                    }
                    3 => {
                        if action.is_some() {
                            return Err(invalid("SOAP Body contains more than one action"));
                        }
                        action = Some(name.clone());
                        // Look for the namespace declaration on the action element.
                        for attr in e.attributes().with_checks(false).flatten() {
                            let key = String::from_utf8_lossy(attr.key.as_ref()).to_string();
                            if key == "xmlns" || key.starts_with("xmlns:") {
                                let value = unescape(&String::from_utf8_lossy(attr.value.as_ref()));
                                if value.starts_with("urn:") {
                                    service_type = Some(value);
                                }
                            }
                        }
                    }
                    4 => {
                        if arguments.len() >= MAX_ARGS {
                            return Err(invalid("Too many SOAP arguments"));
                        }
                        current_arg = Some(name.clone());
                        text.clear();
                    }
                    _ => {}
                }
            }
            Event::End(_) => {
                let Some(name) = path.pop() else {
                    return Err(invalid("Unexpected closing tag in SOAP body"));
                };
                match path.len() {
                    3 => {
                        if let Some(arg_name) = current_arg.take() {
                            let value = text.trim().to_string();
                            arguments.push((arg_name, value));
                        }
                        text.clear();
                    }
                    2 => {
                        if let Some(action_name) = &action {
                            if name != *action_name {
                                return Err(invalid("Mismatched SOAP action element"));
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(e) => {
                if current_arg.is_some() {
                    if text.len() > MAX_ARG_TEXT {
                        return Err(invalid("SOAP argument is too long"));
                    }
                    let raw = String::from_utf8_lossy(e.as_ref());
                    text.push_str(&unescape(&raw));
                }
            }
            Event::CData(e) => {
                if current_arg.is_some() {
                    if text.len() > MAX_ARG_TEXT {
                        return Err(invalid("SOAP argument is too long"));
                    }
                    text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Event::DocType(_) => {
                return Err(invalid("DOCTYPE declarations are not allowed in SOAP requests"));
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if !path.is_empty() {
        return Err(invalid("SOAP body is incomplete"));
    }
    let action = action.ok_or_else(|| invalid("SOAP body contains no action"))?;
    let service_type = service_type
        .or_else(|| header_service.map(str::to_string))
        .ok_or_else(|| invalid("SOAP action has no service type"))?;
    if arguments.len() > MAX_ARGS {
        return Err(invalid("Too many SOAP arguments"));
    }
    Ok(SoapRequest {
        service_type,
        action,
        arguments,
    })
}

/// Everything dispatch needs from the running application.
pub struct DispatchContext<'a> {
    pub shared: &'a Arc<SharedState>,
    pub base_url: &'a str,
}

fn parse_browse_int(req: &SoapRequest, name: &str) -> Result<usize, UpnpFault> {
    req.require_usize(name)
}

/// Dispatch a parsed SOAP request to the matching service action.
pub fn dispatch(
    ctx: &DispatchContext<'_>,
    req: &SoapRequest,
) -> Result<Vec<(String, String)>, UpnpFault> {
    let service = req.service_type.to_ascii_lowercase();
    if service.contains(":service:contentdirectory:") {
        dispatch_content_directory(ctx, req)
    } else if service.contains(":service:connectionmanager:") {
        dispatch_connection_manager(req)
    } else if service.contains("x_ms_mediareceiverregistrar") {
        dispatch_registrar(req)
    } else {
        Err(invalid(format!(
            "Unknown service '{}'",
            req.service_type
        )))
    }
}

fn dispatch_content_directory(
    ctx: &DispatchContext<'_>,
    req: &SoapRequest,
) -> Result<Vec<(String, String)>, UpnpFault> {
    let snapshot = ctx.shared.media_snapshot();
    match req.action.as_str() {
        "Browse" => {
            let object_id = req.require("ObjectID")?;
            let browse_flag = req.require("BrowseFlag")?;
            // Filter is accepted but ignored: every supported property is returned.
            let _filter = req.require("Filter")?;
            let starting_index = parse_browse_int(req, "StartingIndex")?;
            let requested_count = parse_browse_int(req, "RequestedCount")?;
            let sort_criteria = req.arg("SortCriteria").unwrap_or("");
            let config = ctx.shared.config_snapshot();
            let cd = ContentDirectoryContext::new(
                &snapshot,
                ctx.base_url,
                &config.server.friendly_name,
                config.streaming.transcoding_enabled,
            );
            let result = content_directory::browse(
                &cd,
                object_id,
                browse_flag,
                starting_index,
                requested_count,
                sort_criteria,
            )?;
            Ok(vec![
                ("Result".to_string(), result.didl),
                ("NumberReturned".to_string(), result.number_returned.to_string()),
                ("TotalMatches".to_string(), result.total_matches.to_string()),
                ("UpdateID".to_string(), result.update_id.to_string()),
            ])
        }
        "Search" => {
            let container_id = req.require("ContainerID")?;
            let criteria = req.require("SearchCriteria")?;
            let _filter = req.require("Filter")?;
            let starting_index = parse_browse_int(req, "StartingIndex")?;
            let requested_count = parse_browse_int(req, "RequestedCount")?;
            let sort_criteria = req.arg("SortCriteria").unwrap_or("");
            let config = ctx.shared.config_snapshot();
            let cd = ContentDirectoryContext::new(
                &snapshot,
                ctx.base_url,
                &config.server.friendly_name,
                config.streaming.transcoding_enabled,
            );
            let result = content_directory::search(
                &cd,
                container_id,
                criteria,
                starting_index,
                requested_count,
                sort_criteria,
            )?;
            Ok(vec![
                ("Result".to_string(), result.didl),
                ("NumberReturned".to_string(), result.number_returned.to_string()),
                ("TotalMatches".to_string(), result.total_matches.to_string()),
                ("UpdateID".to_string(), result.update_id.to_string()),
            ])
        }
        "GetSystemUpdateID" => {
            let id = snapshot.revision.clamp(1, u32::MAX as u64);
            Ok(vec![("Id".to_string(), id.to_string())])
        }
        "GetSearchCapabilities" => Ok(vec![(
            "SearchCaps".to_string(),
            content_directory::search_capabilities().to_string(),
        )]),
        "GetSortCapabilities" => Ok(vec![(
            "SortCaps".to_string(),
            content_directory::sort_capabilities().to_string(),
        )]),
        other => Err(invalid(format!(
            "Action '{other}' is not implemented by ContentDirectory"
        ))),
    }
}

fn dispatch_connection_manager(req: &SoapRequest) -> Result<Vec<(String, String)>, UpnpFault> {
    match req.action.as_str() {
        "GetProtocolInfo" => {
            let (source, sink) = connection_manager::get_protocol_info();
            Ok(vec![
                ("Source".to_string(), source),
                ("Sink".to_string(), sink),
            ])
        }
        "GetCurrentConnectionIDs" => Ok(vec![(
            "ConnectionIDs".to_string(),
            connection_manager::get_current_connection_ids(),
        )]),
        "GetCurrentConnectionInfo" => {
            let id = req.require("ConnectionID")?;
            let info = connection_manager::get_current_connection_info(id)?;
            Ok(info
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect())
        }
        other => Err(invalid(format!(
            "Action '{other}' is not implemented by ConnectionManager"
        ))),
    }
}

fn dispatch_registrar(req: &SoapRequest) -> Result<Vec<(String, String)>, UpnpFault> {
    match req.action.as_str() {
        // Windows Media Player / Xbox queries: always authorize this server.
        "IsAuthorized" | "IsValidated" => {
            let _ = req.require("DeviceID")?;
            Ok(vec![("Result".to_string(), "1".to_string())])
        }
        "RegisterDevice" => {
            let _ = req.require("RegistrationReqMsg")?;
            Ok(vec![("RegistrationRespMsg".to_string(), String::new())])
        }
        other => Err(invalid(format!(
            "Action '{other}' is not implemented by X_MS_MediaReceiverRegistrar"
        ))),
    }
}

/// Build a successful SOAP response envelope.
pub fn success_envelope(service_type: &str, action: &str, args: &[(String, String)]) -> String {
    let mut fields = String::new();
    for (name, value) in args {
        fields.push_str(&format!(
            "<{name}>{}</{name}>",
            escape_text(value)
        ));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action}Response xmlns:u=\"{service}\">{fields}</u:{action}Response></s:Body></s:Envelope>",
        service = crate::dlna::xml::escape_attr(service_type),
    )
}

/// Build a SOAP fault envelope carrying a UPnP error code and description.
pub fn fault_envelope(fault: &UpnpFault) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring>\
         <detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">\
         <errorCode>{}</errorCode><errorDescription>{}</errorDescription>\
         </UPnPError></detail></s:Fault></s:Body></s:Envelope>",
        fault.code as u16,
        escape_text(&fault.description)
    )
}

/// Service type advertised in responses, falling back to the canonical URN
/// when a client used an unexpected (but recognized) alias.
pub fn canonical_service_type(service_type: &str) -> &str {
    let lower = service_type.to_ascii_lowercase();
    if lower.contains(":service:contentdirectory:") {
        CD_SERVICE_TYPE
    } else if lower.contains(":service:connectionmanager:") {
        CM_SERVICE_TYPE
    } else if lower.contains("x_ms_mediareceiverregistrar") {
        REGISTRAR_SERVICE_TYPE
    } else {
        service_type
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BROWSE_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">
  <s:Body>
    <u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1">
      <ObjectID>0</ObjectID>
      <BrowseFlag>BrowseDirectChildren</BrowseFlag>
      <Filter>*</Filter>
      <StartingIndex>0</StartingIndex>
      <RequestedCount>10</RequestedCount>
      <SortCriteria>+dc:title</SortCriteria>
    </u:Browse>
  </s:Body>
</s:Envelope>"#;

    #[test]
    fn parses_browse_request() {
        let req = parse_soap_request(None, BROWSE_BODY).unwrap();
        assert_eq!(req.action, "Browse");
        assert_eq!(req.service_type, "urn:schemas-upnp-org:service:ContentDirectory:1");
        assert_eq!(req.arg("ObjectID"), Some("0"));
        assert_eq!(req.arg("BrowseFlag"), Some("BrowseDirectChildren"));
        assert_eq!(req.arg("RequestedCount"), Some("10"));
        assert_eq!(req.require_usize("StartingIndex").unwrap(), 0);
        assert_eq!(req.require_usize("RequestedCount").unwrap(), 10);
    }

    #[test]
    fn parses_entities_and_default_namespace() {
        let body = r#"<Envelope xmlns="http://schemas.xmlsoap.org/soap/envelope/"><Body><Search xmlns="urn:schemas-upnp-org:service:ContentDirectory:1"><ContainerID>0</ContainerID><SearchCriteria>dc:title contains &quot;A &amp; B&quot;</SearchCriteria><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria/></Search></Body></Envelope>"#;
        let req = parse_soap_request(None, body).unwrap();
        assert_eq!(req.action, "Search");
        assert_eq!(
            req.arg("SearchCriteria"),
            Some("dc:title contains \"A & B\"")
        );
        assert_eq!(req.arg("SortCriteria"), Some(""));
    }

    #[test]
    fn uses_header_service_when_missing_in_body() {
        let body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:GetSystemUpdateID xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"/></s:Body></s:Envelope>"#;
        let req = parse_soap_request(Some("urn:fallback"), body).unwrap();
        assert_eq!(req.action, "GetSystemUpdateID");
        assert_eq!(req.service_type, "urn:schemas-upnp-org:service:ContentDirectory:1");
    }

    #[test]
    fn rejects_doctype_and_malformed_xml() {
        let bad = r#"<?xml version="1.0"?><!DOCTYPE x [<!ENTITY a "b">]><s:Envelope><s:Body><u:Browse/></s:Body></s:Envelope>"#;
        let err = parse_soap_request(None, bad).unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::InvalidAction);
        assert!(parse_soap_request(None, "<not-xml").is_err());
        assert!(parse_soap_request(None, "<s:Envelope><s:Body><u:X></u:Y></s:Body></s:Envelope>").is_err());
    }

    #[test]
    fn parses_soap_action_header() {
        let (service, action) =
            parse_soap_action_header("\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"")
                .unwrap();
        assert_eq!(service, "urn:schemas-upnp-org:service:ContentDirectory:1");
        assert_eq!(action, "Browse");
        assert!(parse_soap_action_header("garbage").is_none());
    }

    #[test]
    fn envelopes_are_well_formed() {
        let ok = success_envelope(
            CD_SERVICE_TYPE,
            "Browse",
            &[("Result".into(), "<DIDL-Lite>&".into()), ("NumberReturned".into(), "0".into())],
        );
        assert!(ok.contains("<u:BrowseResponse xmlns:u=\"urn:schemas-upnp-org:service:ContentDirectory:1\">"));
        assert!(ok.contains("<Result>&lt;DIDL-Lite&gt;&amp;</Result>"));
        let fault = fault_envelope(&UpnpFault::new(UpnpErrorCode::NoSuchObject));
        assert!(fault.contains("<errorCode>701</errorCode>"));
        assert!(fault.contains("<faultstring>UPnPError</faultstring>"));
    }
}
