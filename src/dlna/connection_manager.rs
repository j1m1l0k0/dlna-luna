//! ConnectionManager:1 service.
//!
//! The media server is a source-only device: `GetProtocolInfo` advertises the
//! formats it can serve, connection `0` is always present and represents the
//! server's output.

use std::collections::HashSet;

use crate::core::errors::{UpnpErrorCode, UpnpFault};
use crate::utils::validation::{media_mime, MEDIA_EXTENSIONS};

const DLNA_FLAGS: &str = "DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// Build the `Source` protocol info list from the supported media extensions.
pub fn source_protocol_info() -> String {
    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut entries: Vec<String> = Vec::new();
    for ext in MEDIA_EXTENSIONS {
        let path = std::path::Path::new("placeholder").with_extension(ext);
        let mime = media_mime(&path);
        if !seen.insert(mime) {
            continue;
        }
        let extra = match mime {
            "video/mp4" => format!("DLNA.ORG_PN=AVC_MP4_MP_HD_720p_AAC;DLNA.ORG_OP=01;DLNA.ORG_CI=0;{DLNA_FLAGS}"),
            "video/mpeg" => format!("DLNA.ORG_OP=01;DLNA.ORG_CI=0;{DLNA_FLAGS}"),
            "audio/mpeg" => format!("DLNA.ORG_PN=MP3;DLNA.ORG_OP=01;DLNA.ORG_CI=0;{DLNA_FLAGS}"),
            "image/jpeg" => format!("DLNA.ORG_PN=JPEG_LRG;DLNA.ORG_OP=01;DLNA.ORG_CI=0;{DLNA_FLAGS}"),
            "image/png" => format!("DLNA.ORG_PN=PNG_LRG;DLNA.ORG_OP=01;DLNA.ORG_CI=0;{DLNA_FLAGS}"),
            _ => format!("DLNA.ORG_OP=01;DLNA.ORG_CI=0;{DLNA_FLAGS}"),
        };
        entries.push(format!("http-get:*:{mime}:{extra}"));
    }
    entries.join(",")
}

/// Execute `GetProtocolInfo`.
pub fn get_protocol_info() -> (String, String) {
    (source_protocol_info(), String::new())
}

/// Execute `GetCurrentConnectionIDs`.
pub fn get_current_connection_ids() -> String {
    "0".to_string()
}

/// Execute `GetCurrentConnectionInfo`.
pub fn get_current_connection_info(connection_id: &str) -> Result<Vec<(&'static str, String)>, UpnpFault> {
    let parsed: i64 = connection_id.trim().parse().map_err(|_| {
        UpnpFault::with_description(
            UpnpErrorCode::InvalidConnectionReference,
            format!("ConnectionID '{connection_id}' is not a number"),
        )
    })?;
    if parsed != 0 {
        return Err(UpnpFault::with_description(
            UpnpErrorCode::InvalidConnectionReference,
            format!("Connection {parsed} does not exist"),
        ));
    }
    Ok(vec![
        ("RcsID", "-1".to_string()),
        ("AVTransportID", "-1".to_string()),
        ("ProtocolInfo", String::new()),
        ("PeerConnectionManager", String::new()),
        ("PeerConnectionID", "-1".to_string()),
        ("Direction", "Output".to_string()),
        ("Status", "OK".to_string()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_info_covers_core_formats() {
        let source = source_protocol_info();
        assert!(source.contains("http-get:*:video/mp4:"));
        assert!(source.contains("http-get:*:audio/mpeg:"));
        assert!(source.contains("http-get:*:image/jpeg:"));
        assert!(source.contains("DLNA.ORG_OP=01"));
        // No duplicate MIME entries.
        let count = source.matches("http-get:*:video/mp4:").count();
        assert_eq!(count, 1);
    }

    #[test]
    fn connection_info_validation() {
        assert_eq!(get_current_connection_ids(), "0");
        let info = get_current_connection_info("0").unwrap();
        assert!(info.iter().any(|(k, v)| *k == "Status" && v == "OK"));
        let err = get_current_connection_info("7").unwrap_err();
        assert_eq!(err.code, UpnpErrorCode::InvalidConnectionReference);
        assert!(get_current_connection_info("abc").is_err());
    }
}
