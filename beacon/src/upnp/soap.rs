use std::fmt::Write;
use std::sync::Mutex;

use axum::body::Body;
use axum::http::{Response, StatusCode, header};
use bytes::Bytes;
use quick_xml::Reader;
use quick_xml::events::Event;

const MAX_POOLED_BUF: usize = 256 << 10;
const MAX_POOL_LEN: usize = 4;

const ENVELOPE_OPEN: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>";
const ENVELOPE_CLOSE: &str = "</s:Body></s:Envelope>";

static BUF_POOL: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn get_buf() -> String {
    let mut pool = BUF_POOL.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = pool.pop().unwrap_or_default();
    s.clear();
    s
}

pub fn put_buf(mut s: String) {
    if s.capacity() <= MAX_POOLED_BUF {
        s.clear();
        let mut pool = BUF_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < MAX_POOL_LEN {
            pool.push(s);
        }
    }
}

pub fn parse_action(soap_action: &str) -> (&str, &str) {
    let h = soap_action.trim().trim_matches('"');
    match h.rfind('#') {
        Some(i) => (&h[..i], &h[i + 1..]),
        None => ("", h),
    }
}

/// Parses a SOAP action body's direct child elements as `(local_name, text)` pairs,
/// descending through `Envelope`/`Body` and skipping optional `Header` subtrees wholesale.
pub fn parse_action_args(body: &[u8]) -> Result<Vec<(String, String)>, String> {
    let mut reader = Reader::from_reader(body);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut depth = 0usize; // inside action element
    let mut cur_name: Option<String> = None;
    let mut cur_val = String::new();
    let mut args = Vec::new();
    let mut in_action = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let qname = e.name();
                let local = local_name(qname.as_ref());
                if !in_action {
                    match local {
                        "Envelope" | "Body" => {}
                        "Header" => {
                            reader
                                .read_to_end_into(e.name(), &mut Vec::new())
                                .map_err(|err| format!("soap header skip: {err}"))?;
                        }
                        _ => {
                            in_action = true;
                            depth = 1;
                        }
                    }
                } else {
                    depth += 1;
                    if depth == 2 {
                        cur_name = Some(local.to_string());
                        cur_val.clear();
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if in_action && depth == 1 {
                    args.push((local_name(e.name().as_ref()).to_string(), String::new()));
                }
            }
            Ok(Event::Text(e)) => {
                if in_action && depth == 2 && cur_name.is_some() {
                    let text = e
                        .unescape()
                        .map_err(|err| format!("soap text unescape: {err}"))?;
                    cur_val.push_str(&text);
                }
            }
            Ok(Event::CData(e)) => {
                if in_action && depth == 2 && cur_name.is_some() {
                    cur_val.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::End(_)) => {
                if in_action {
                    if depth == 2
                        && let Some(name) = cur_name.take()
                    {
                        args.push((name, std::mem::take(&mut cur_val)));
                    }
                    depth -= 1;
                    if depth == 0 {
                        return Ok(args);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("soap xml: {e}")),
            _ => {}
        }
        buf.clear();
    }
    if in_action {
        Ok(args)
    } else {
        Err("soap: no action element found".to_string())
    }
}

fn local_name(raw: &[u8]) -> &str {
    let s = std::str::from_utf8(raw).unwrap_or("");
    match s.rfind(':') {
        Some(i) => &s[i + 1..],
        None => s,
    }
}

pub fn write_response(service_type: &str, action: &str, args: &[(&str, &str)]) -> Response<Body> {
    let mut b = get_buf();
    let est: usize = ENVELOPE_OPEN.len()
        + ENVELOPE_CLOSE.len()
        + 64
        + args
            .iter()
            .map(|(k, v)| v.len() + 2 * k.len() + 5)
            .sum::<usize>();
    b.reserve(est + est / 8);

    b.push_str(ENVELOPE_OPEN);
    let _ = write!(b, "<u:{action}Response xmlns:u=\"{service_type}\">");
    for (k, v) in args {
        b.push('<');
        b.push_str(k);
        b.push('>');
        write_escaped(&mut b, v);
        b.push_str("</");
        b.push_str(k);
        b.push('>');
    }
    let _ = write!(b, "</u:{action}Response>");
    b.push_str(ENVELOPE_CLOSE);

    let bytes = Bytes::copy_from_slice(b.as_bytes());
    let len = bytes.len();
    put_buf(b);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)
        .header("Ext", "")
        .header(header::CONTENT_LENGTH, len.to_string())
        .body(Body::from(bytes))
        .unwrap()
}

pub fn write_fault(code: i32, desc: &str) -> Response<Body> {
    let mut b = get_buf();
    b.push_str(ENVELOPE_OPEN);
    b.push_str(
        "<s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
         <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">",
    );
    let _ = write!(b, "<errorCode>{code}</errorCode><errorDescription>");
    write_escaped(&mut b, desc);
    b.push_str("</errorDescription></UPnPError></detail></s:Fault>");
    b.push_str(ENVELOPE_CLOSE);

    let bytes = Bytes::copy_from_slice(b.as_bytes());
    let len = bytes.len();
    put_buf(b);

    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)
        .header(header::CONTENT_LENGTH, len.to_string())
        .body(Body::from(bytes))
        .unwrap()
}

/// Escapes XML character/attribute data in place, copying unescaped spans wholesale.
pub fn write_escaped(dst: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut last = 0usize;
    for (i, &ch) in bytes.iter().enumerate() {
        let repl = match ch {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&#34;",
            b'\'' => "&#39;",
            b'\r' => "&#xD;",
            _ => continue,
        };
        dst.push_str(&s[last..i]);
        dst.push_str(repl);
        last = i + 1;
    }
    dst.push_str(&s[last..]);
}
