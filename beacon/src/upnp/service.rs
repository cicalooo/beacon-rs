use std::io::SeekFrom;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{any, get, post};
use http_body_util::BodyExt;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc;

use crate::content;
use crate::library::backend::Backend;
use crate::logging::Logger;
use crate::meta::subtitle_mime;
use crate::upnp::contentdirectory::ContentDirectory;
use crate::upnp::device::{DeviceInfo, device_description};
use crate::upnp::{
    PATH_CTL_CONN_MGR, PATH_CTL_CONTENT_DIR, PATH_DEVICE_DESC, PATH_EVT_CONN_MGR,
    PATH_EVT_CONTENT_DIR, PATH_SCPD_CONN_MGR, PATH_SCPD_CONTENT_DIR, SCPD_CONNECTION_MANAGER,
    SCPD_CONTENT_DIRECTORY, connectionmanager,
};

const STREAM_CHUNK: usize = 64 * 1024;
const MAX_SOAP_BODY: usize = 1 << 20;

#[derive(Clone)]
pub struct UpnpState {
    pub device_desc: Bytes,
    pub backend: Backend,
    pub cd: Arc<ContentDirectory>,
    pub log: Logger,
}

impl UpnpState {
    pub fn new(info: &DeviceInfo, backend: Backend, log: Logger) -> Self {
        let device_desc = Bytes::from(device_description(info));
        let cd = Arc::new(ContentDirectory::new(backend.clone(), log.clone()));
        Self {
            device_desc,
            backend,
            cd,
            log,
        }
    }
}

pub fn router(state: UpnpState) -> Router {
    Router::new()
        .route(PATH_DEVICE_DESC, get(serve_device_desc))
        .route(PATH_SCPD_CONTENT_DIR, get(serve_scpd_cd))
        .route(PATH_SCPD_CONN_MGR, get(serve_scpd_cm))
        .route(PATH_CTL_CONTENT_DIR, post(serve_ctl_cd))
        .route(PATH_CTL_CONN_MGR, post(serve_ctl_cm))
        .route(PATH_EVT_CONTENT_DIR, any(stub_event))
        .route(PATH_EVT_CONN_MGR, any(stub_event))
        .route("/media/{id}", get(serve_media).head(serve_media))
        .route("/subtitle/{id}", get(serve_subtitle).head(serve_subtitle))
        .route("/thumb/{id}", get(serve_thumb).head(serve_thumb))
        .with_state(state)
}

async fn serve_device_desc(State(st): State<UpnpState>) -> Response<Body> {
    serve_xml(st.device_desc)
}

async fn serve_scpd_cd() -> Response<Body> {
    serve_xml(Bytes::from_static(SCPD_CONTENT_DIRECTORY))
}

async fn serve_scpd_cm() -> Response<Body> {
    serve_xml(Bytes::from_static(SCPD_CONNECTION_MANAGER))
}

fn serve_xml(doc: Bytes) -> Response<Body> {
    let len = doc.len();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, r#"text/xml; charset="utf-8""#)
        .header(header::CONTENT_LENGTH, len.to_string())
        .body(Body::from(doc))
        .unwrap()
}

async fn serve_ctl_cd(State(st): State<UpnpState>, req: Request) -> Response<Body> {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .to_string();
    let soap_action = req
        .headers()
        .get("SOAPAction")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = match read_limited_body(req.into_body(), MAX_SOAP_BODY).await {
        Ok(b) => b,
        Err(_) => return crate::upnp::soap::write_fault(402, "Invalid Args"),
    };
    st.cd.handle_control(
        &soap_action,
        &body,
        |id| format!("http://{host}/media/{id}"),
        |id| format!("http://{host}/subtitle/{id}"),
        |id| format!("http://{host}/thumb/{id}"),
    )
}

async fn serve_ctl_cm(req: Request) -> Response<Body> {
    let soap_action = req
        .headers()
        .get("SOAPAction")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    connectionmanager::handle_control(&soap_action)
}

async fn stub_event(req: Request) -> Response<Body> {
    let mut builder = Response::builder().status(StatusCode::OK);
    if req.method().as_str() == "SUBSCRIBE" {
        let sid = req
            .headers()
            .get("SID")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or("uuid:00000000-0000-0000-0000-000000000001");
        builder = builder.header("SID", sid).header("TIMEOUT", "Second-1800");
    }
    builder.body(Body::empty()).unwrap()
}

async fn serve_media(
    State(st): State<UpnpState>,
    AxumPath(id): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response<Body> {
    let path = match st.backend.file_path(&id) {
        Ok(p) => p,
        Err(e) => {
            st.log.warn("media not found", &[("id", &id), ("err", &e)]);
            return not_found();
        }
    };
    let mime = content::mime_type(&path).unwrap_or("application/octet-stream");
    let default_mode = content::transfer_mode_for(mime);
    serve_file(Path::new(&path), mime, default_mode, None, method, &headers).await
}

async fn serve_subtitle(
    State(st): State<UpnpState>,
    AxumPath(id): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response<Body> {
    let Ok((path, kind)) = st.backend.subtitle_path(&id) else {
        return not_found();
    };
    let mime = subtitle_mime(kind);
    serve_file(
        Path::new(&path),
        mime,
        "Interactive",
        None,
        method,
        &headers,
    )
    .await
}

async fn serve_thumb(
    State(st): State<UpnpState>,
    AxumPath(id): AxumPath<String>,
    method: Method,
    headers: HeaderMap,
) -> Response<Body> {
    let (path, mime) = match st.backend.artwork(&id).await {
        Ok(v) => v,
        Err(e) => {
            if !e.contains("no embedded cover") && !e.contains("artwork disabled") {
                st.log
                    .debug("thumb unavailable", &[("id", &id), ("err", &e)]);
            }
            return not_found();
        }
    };
    serve_file(
        Path::new(&path),
        mime,
        "Interactive",
        Some("max-age=86400"),
        method,
        &headers,
    )
    .await
}

async fn serve_file(
    path: &Path,
    mime: &str,
    default_mode: &str,
    cache_control: Option<&str>,
    method: Method,
    headers: &HeaderMap,
) -> Response<Body> {
    let mut file = match File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return not_found(),
        Err(_) => {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("cannot open file"))
                .unwrap();
        }
    };
    let Ok(meta) = file.metadata().await else {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("cannot stat file"))
            .unwrap();
    };
    let size = meta.len();
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let last_mod_str = format_http_date(modified);

    let transfer_mode = headers
        .get("transferMode.dlna.org")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_mode);
    let features = content::content_features(mime);

    // If-Modified-Since -> 304 Not Modified (truncate to whole seconds).
    if let Some(ims) = headers
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|v| v.to_str().ok())
        && let Some(ims_time) = parse_http_date(ims)
    {
        let mod_secs = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        let ims_secs = ims_time
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        if mod_secs <= ims_secs {
            let mut b = Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::LAST_MODIFIED, &last_mod_str)
                .header("transferMode.dlna.org", transfer_mode)
                .header("contentFeatures.dlna.org", features);
            if let Some(cc) = cache_control {
                b = b.header(header::CACHE_CONTROL, cc);
            }
            return b.body(Body::empty()).unwrap();
        }
    }

    let (status, start, end) = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(range_hdr) => match parse_range(range_hdr, size) {
            Some((s, e)) => (StatusCode::PARTIAL_CONTENT, s, e),
            None => {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                    .header(header::ACCEPT_RANGES, "bytes")
                    .body(Body::empty())
                    .unwrap();
            }
        },
        None => {
            if size == 0 {
                (StatusCode::OK, 0, 0)
            } else {
                (StatusCode::OK, 0, size - 1)
            }
        }
    };

    let content_len = if size == 0 { 0 } else { end - start + 1 };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, content_len.to_string())
        .header(header::LAST_MODIFIED, last_mod_str)
        .header("transferMode.dlna.org", transfer_mode)
        .header("contentFeatures.dlna.org", features);
    if let Some(cc) = cache_control {
        builder = builder.header(header::CACHE_CONTROL, cc);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    if method == Method::HEAD || content_len == 0 {
        return builder.body(Body::empty()).unwrap();
    }

    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("seek failed"))
            .unwrap();
    }

    // Stream file in constant 64 KiB chunks so memory per client stays O(1).
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(2);
    tokio::spawn(async move {
        let mut remaining = content_len;
        let mut buf = vec![0u8; STREAM_CHUNK];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            match file.read(&mut buf[..want]).await {
                Ok(0) => break,
                Ok(n) => {
                    remaining -= n as u64;
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    let stream = ReceiverBody(rx);
    builder.body(Body::new(stream)).unwrap()
}

struct ReceiverBody(mpsc::Receiver<Result<Bytes, std::io::Error>>);

impl http_body::Body for ReceiverBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|opt| opt.map(|res| res.map(http_body::Frame::data)))
    }
}

fn parse_range(hdr: &str, size: u64) -> Option<(u64, u64)> {
    let spec = hdr.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || size == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() {
        let suffix: u64 = b.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = size.saturating_sub(suffix);
        return Some((start, size - 1));
    }
    let start: u64 = a.parse().ok()?;
    if start >= size {
        return None;
    }
    let end = if b.is_empty() {
        size - 1
    } else {
        b.parse::<u64>().ok()?.min(size - 1)
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

async fn read_limited_body(body: Body, max: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let mut body = body;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| ())?;
        if let Ok(data) = frame.into_data() {
            if out.len() + data.len() > max {
                return Err(());
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(out)
}

fn not_found() -> Response<Body> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_LENGTH, "0")
        .body(Body::empty())
        .unwrap()
}

pub fn format_http_date(t: SystemTime) -> String {
    let dt: time::OffsetDateTime = t.into();
    dt.format(&time::format_description::well_known::Rfc2822)
        .map(|s| {
            // Convert RFC2822 "+0000" to HTTP-date "GMT".
            if let Some(p) = s.strip_suffix("+0000") {
                format!("{p}GMT")
            } else {
                s
            }
        })
        .unwrap_or_else(|_| "Thu, 01 Jan 1970 00:00:00 GMT".to_string())
}

fn parse_http_date(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    let normalized = if let Some(p) = s.strip_suffix("GMT") {
        format!("{p}+0000")
    } else {
        s.to_string()
    };
    let dt =
        time::OffsetDateTime::parse(&normalized, &time::format_description::well_known::Rfc2822)
            .ok()?;
    Some(dt.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Root;
    use crate::library::enricher::Enricher;
    use crate::library::indexer::{CancelFlag, Indexer};
    use crate::meta::Prober;
    use crate::store::{Metadata, ProbeState, Store};
    use crate::thumbs::Thumbnailer;
    use std::path::PathBuf;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    const SAMPLE_PAYLOAD: &str = "0123456789AB";

    fn temp_dir(tag: &str) -> PathBuf {
        let mut r = [0u8; 6];
        getrandom::fill(&mut r).unwrap();
        let hex: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let d = std::env::temp_dir().join(format!("beacon-upnp-{tag}-{hex}"));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn build_server(
        populate: impl FnOnce(&Path),
    ) -> (
        PathBuf,
        std::net::SocketAddr,
        Arc<Store>,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = temp_dir("srv");
        let movies = dir.join("Movies");
        std::fs::create_dir_all(&movies).unwrap();
        populate(&movies);

        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let ix = Indexer::new(
            st.clone(),
            vec![Root {
                name: "Movies".into(),
                path: movies.to_string_lossy().into_owned(),
            }],
            Duration::ZERO,
            Logger::discard(),
        );
        ix.full_scan(&CancelFlag::new(false)).unwrap();
        let (_tx, rx) = watch::channel(false);
        let enr = Enricher::new(
            st.clone(),
            Prober::unavailable(),
            2,
            Duration::ZERO,
            Logger::discard(),
            Arc::new(|| {}),
        );
        enr.process_batch(&rx).await;

        let be = Backend::new(st.clone(), None);
        let info = DeviceInfo {
            friendly_name: "Test & Beacon".into(),
            udn: "uuid:test-1234".into(),
            manufacturer: "Beacon".into(),
            model_name: "Beacon".into(),
            model_number: "1".into(),
        };
        let state = UpnpState::new(&info, be, Logger::discard());
        let app = router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (dir, addr, st, handle)
    }

    async fn http_req(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, Vec<(String, String)>, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let (head, body_part) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut lines = head.lines();
        let code: u16 = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let hdrs = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        (code, hdrs, body_part.to_string())
    }

    fn hdr<'a>(hdrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
        hdrs.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    async fn browse_raw(
        addr: std::net::SocketAddr,
        oid: &str,
        flag: &str,
        soap_header: &str,
        start: i64,
        count: i64,
        sort: &str,
    ) -> (u16, Vec<(String, String)>, String) {
        let body = format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">{soap_header}<s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{oid}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>*</Filter><StartingIndex>{start}</StartingIndex><RequestedCount>{count}</RequestedCount><SortCriteria>{sort}</SortCriteria></u:Browse></s:Body></s:Envelope>"#
        );
        http_req(
            addr,
            "POST",
            PATH_CTL_CONTENT_DIR,
            &[
                ("Content-Type", r#"text/xml; charset="utf-8""#),
                (
                    "SOAPAction",
                    r#""urn:schemas-upnp-org:service:ContentDirectory:1#Browse""#,
                ),
            ],
            &body,
        )
        .await
    }

    #[tokio::test]
    async fn device_desc_scpd_non_chunked_and_browse_stream_range() {
        let (dir, addr, _st, srv) = build_server(|movies| {
            std::fs::write(movies.join("Sample.mp4"), SAMPLE_PAYLOAD).unwrap();
        })
        .await;

        for p in [PATH_DEVICE_DESC, PATH_SCPD_CONTENT_DIR, PATH_SCPD_CONN_MGR] {
            let (code, hdrs, body) = http_req(addr, "GET", p, &[], "").await;
            assert_eq!(code, 200);
            assert!(hdr(&hdrs, "transfer-encoding").is_none(), "chunked on {p}");
            assert_eq!(
                hdr(&hdrs, "content-length")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap(),
                body.len()
            );
            if p == PATH_DEVICE_DESC {
                assert!(body.contains("Test &amp; Beacon"));
                assert!(body.contains(PATH_CTL_CONTENT_DIR));
            }
        }

        // Browse root with SOAP Header.
        let (code, hdrs, body) = browse_raw(
            addr,
            "0",
            "BrowseDirectChildren",
            r#"<s:Header><foo xmlns="urn:example">bar</foo></s:Header>"#,
            0,
            0,
            "",
        )
        .await;
        assert_eq!(code, 200);
        assert!(hdr(&hdrs, "transfer-encoding").is_none());
        assert_eq!(
            hdr(&hdrs, "content-length")
                .unwrap()
                .parse::<usize>()
                .unwrap(),
            body.len()
        );
        assert!(body.contains("Movies"));

        // Extract Movies container id via unescaped Result.
        let res_start =
            body.find("&lt;container id=&#34;").unwrap() + "&lt;container id=&#34;".len();
        let res_end = body[res_start..].find("&#34;").unwrap() + res_start;
        let movies_id = &body[res_start..res_end];

        // Full stream + Range 206 + Range 416 + HEAD + vanish 404.
        let (_, _, fbody) = browse_raw(addr, movies_id, "BrowseDirectChildren", "", 0, 0, "").await;
        let media_path_start = fbody.find("/media/").unwrap();
        let media_path_end =
            fbody[media_path_start..].find("&lt;/res&gt;").unwrap() + media_path_start;
        let media_path = &fbody[media_path_start..media_path_end];

        let (code, hdrs, full) = http_req(addr, "GET", media_path, &[], "").await;
        assert_eq!(code, 200);
        assert_eq!(full, SAMPLE_PAYLOAD);
        assert_eq!(hdr(&hdrs, "accept-ranges"), Some("bytes"));
        assert!(hdr(&hdrs, "contentfeatures.dlna.org").is_some());

        let (code, hdrs, part) =
            http_req(addr, "GET", media_path, &[("Range", "bytes=2-5")], "").await;
        assert_eq!(code, 206);
        assert_eq!(part, "2345");
        assert_eq!(hdr(&hdrs, "content-range"), Some("bytes 2-5/12"));

        let (code, _, _) =
            http_req(addr, "GET", media_path, &[("Range", "bytes=99-100")], "").await;
        assert_eq!(code, 416);

        let (code, hdrs, hbody) = http_req(addr, "HEAD", media_path, &[], "").await;
        assert_eq!(code, 200);
        assert_eq!(hdr(&hdrs, "content-length"), Some("12"));
        assert!(hbody.is_empty());

        let last_mod = hdr(&hdrs, "last-modified").unwrap().to_string();
        let (code, _, _) = http_req(
            addr,
            "GET",
            media_path,
            &[("If-Modified-Since", &last_mod)],
            "",
        )
        .await;
        assert_eq!(code, 304);

        // Vanished file returns 404.
        std::fs::remove_file(dir.join("Movies/Sample.mp4")).unwrap();
        let (code, _, _) = http_req(addr, "GET", media_path, &[], "").await;
        assert_eq!(code, 404);

        // GENA SUBSCRIBE returns SID & TIMEOUT.
        let (code, hdrs, _) = http_req(addr, "SUBSCRIBE", PATH_EVT_CONTENT_DIR, &[], "").await;
        assert_eq!(code, 200);
        assert!(hdr(&hdrs, "sid").is_some());
        assert!(hdr(&hdrs, "timeout").is_some());

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn browse_pagination_desc_sort_and_search() {
        let (dir, addr, _st, srv) = build_server(|movies| {
            for n in ["Alpha.mp4", "Bravo.mp4", "Charlie.mp4"] {
                std::fs::write(movies.join(n), b"x").unwrap();
            }
        })
        .await;

        let movies_id = content::encode_id(&dir.join("Movies").to_string_lossy());
        let (code, _, body) = browse_raw(
            addr,
            &movies_id,
            "BrowseDirectChildren",
            "",
            0,
            2,
            "+dc:title",
        )
        .await;
        assert_eq!(code, 200);
        assert!(body.contains("<NumberReturned>2</NumberReturned>"));
        assert!(body.contains("<TotalMatches>3</TotalMatches>"));
        assert!(body.find("Alpha").unwrap() < body.find("Bravo").unwrap());

        let (_, _, desc_body) = browse_raw(
            addr,
            &movies_id,
            "BrowseDirectChildren",
            "",
            0,
            0,
            "-dc:title",
        )
        .await;
        assert!(desc_body.find("Charlie").unwrap() < desc_body.find("Alpha").unwrap());

        let search_body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:Search xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ContainerID>0</ContainerID><SearchCriteria>dc:title contains "brav"</SearchCriteria><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>10</RequestedCount><SortCriteria></SortCriteria></u:Search></s:Body></s:Envelope>"#;
        let (code, _, sb) = http_req(
            addr,
            "POST",
            PATH_CTL_CONTENT_DIR,
            &[
                ("Content-Type", r#"text/xml; charset="utf-8""#),
                (
                    "SOAPAction",
                    r#""urn:schemas-upnp-org:service:ContentDirectory:1#Search""#,
                ),
            ],
            search_body,
        )
        .await;
        assert_eq!(code, 200);
        assert!(sb.contains("Bravo"));
        assert!(!sb.contains("Alpha"));

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn audio_without_cover_skips_ffmpeg() {
        let dir = temp_dir("nocover");
        let st = Arc::new(Store::open(dir.join("beacon.db")).unwrap());
        let mp3 = dir.join("song.mp3");
        std::fs::write(&mp3, b"mp3").unwrap();
        let p = mp3.to_string_lossy().into_owned();
        st.put(&crate::store::Item {
            path: p.clone(),
            parent: dir.to_string_lossy().into_owned(),
            name: "song.mp3".into(),
            root_name: "Music".into(),
            class: "object.item.audioItem.musicTrack".into(),
            mime: "audio/mpeg".into(),
            ..Default::default()
        })
        .unwrap();
        st.update_metadata(
            &p,
            &Metadata {
                has_cover: false,
                state: ProbeState::Done,
                ..Default::default()
            },
        )
        .unwrap();

        let marker = dir.join("ffmpeg-was-called");
        let fake = dir.join("fake-ffmpeg");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let tn = Arc::new(Thumbnailer::new(
            Some(fake),
            dir.join("thumbs"),
            320,
            Logger::discard(),
        ));
        let be = Backend::new(st, Some(tn));
        let err = be.artwork(&content::encode_id(&p)).await.unwrap_err();
        assert!(err.contains("no embedded cover"));
        assert!(
            !marker.exists(),
            "ffmpeg must not run for coverless probed audio"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
