use axum::body::Body;
use axum::http::Response;

use crate::content::KNOWN_MIME_TYPES;
use crate::upnp::SERVICE_CONNECTION_MANAGER;
use crate::upnp::soap::{parse_action, write_fault, write_response};

pub fn handle_control(soap_action: &str) -> Response<Body> {
    let (_, action) = parse_action(soap_action);
    match action {
        "GetProtocolInfo" => {
            let src = source_protocol_info();
            write_response(
                SERVICE_CONNECTION_MANAGER,
                action,
                &[("Source", &src), ("Sink", "")],
            )
        }
        "GetCurrentConnectionIDs" => write_response(
            SERVICE_CONNECTION_MANAGER,
            action,
            &[("ConnectionIDs", "0")],
        ),
        "GetCurrentConnectionInfo" => write_response(
            SERVICE_CONNECTION_MANAGER,
            action,
            &[
                ("RcsID", "-1"),
                ("AVTransportID", "-1"),
                ("ProtocolInfo", ""),
                ("PeerConnectionManager", ""),
                ("PeerConnectionID", "-1"),
                ("Direction", "Output"),
                ("Status", "OK"),
            ],
        ),
        _ => write_fault(401, "Invalid Action"),
    }
}

fn source_protocol_info() -> String {
    let mut parts = Vec::with_capacity(KNOWN_MIME_TYPES.len() + 1);
    for m in KNOWN_MIME_TYPES {
        parts.push(format!("http-get:*:{m}:*"));
    }
    parts.push("http-get:*:*:*".to_string());
    parts.join(",")
}
