use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, Response};
use axum::routing::{delete, get, post};
use serde::{Deserialize, Serialize};

use crate::logging::Logger;
use crate::store::{StoreError, SyncRecord, SyncState};

const INDEX_HTML: &str = include_str!("../assets/index.html");

const SYNC_PAGE_SIZE: i64 = 1000;
const SYNC_MAX_PUSH: usize = 1000;
const SYNC_MAX_BODY: usize = 4 << 20; // 4 MiB
const SYNC_MAX_KEY_LEN: usize = 512;
const SYNC_MAX_VALUE_SIZE: usize = 256 << 10; // 256 KiB

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderDto {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusDto {
    pub version: String,
    pub http_addr: String,
    pub library_size: i64,
    pub folders: Vec<FolderDto>,
    pub watcher_active: bool,
    pub watcher_degraded: bool,
    pub ffprobe: bool,
    pub ffmpeg: bool,
    pub reconcile_interval: String,
    pub integrity_interval: String,
    pub uptime_seconds: i64,
    pub scanning: bool,
}

pub trait Controller: Send + Sync + 'static {
    fn status(&self) -> StatusDto;
    fn rescan(&self);
    fn add_folder(&self, name: String, path: String) -> Result<(), String>;
    fn remove_folder(&self, path: String) -> Result<(), String>;
    fn logs(&self) -> Vec<String>;
    fn sync_changes(
        &self,
        since: i64,
        limit: i64,
    ) -> Result<(SyncState, Vec<SyncRecord>, bool), StoreError>;
    fn sync_push(&self, from: &SyncState, recs: &[SyncRecord]) -> Result<SyncState, StoreError>;
}

#[derive(Clone)]
struct AdminState {
    ctrl: Arc<dyn Controller>,
    log: Logger,
}

pub fn router(ctrl: Arc<dyn Controller>, log: Logger) -> Router {
    let state = AdminState { ctrl, log };
    let writes = Router::new()
        .route("/admin/api/rescan", post(post_rescan))
        .route(
            "/admin/api/folders",
            post(post_folder).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/admin/api/folders", delete(delete_folder))
        .route(
            "/admin/api/sync",
            post(post_sync).layer(DefaultBodyLimit::max(SYNC_MAX_BODY)),
        )
        .route_layer(middleware::from_fn(csrf_guard));

    Router::new()
        .route("/", get(serve_index))
        .route("/admin/api/status", get(get_status))
        .route("/admin/api/folders", get(get_folders))
        .route("/admin/api/logs", get(get_logs))
        .route("/admin/api/sync", get(get_sync))
        .merge(writes)
        .with_state(state)
}

/// Blocks cross-site form posts and non-JSON mutations against the unauthenticated LAN dashboard.
async fn csrf_guard(req: Request, next: Next) -> Response {
    if !same_origin(req.headers()) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross-origin request refused; use the Beacon dashboard on this host",
        );
    }
    let has_body = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .map(|n| n > 0)
        .unwrap_or(false)
        || req.headers().contains_key(header::TRANSFER_ENCODING);
    let ctype = req.headers().get(header::CONTENT_TYPE);
    if has_body || ctype.is_some() {
        let is_json = ctype
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                let media = s.split(';').next().unwrap_or("").trim();
                media.eq_ignore_ascii_case("application/json")
            })
            .unwrap_or(false);
        if !is_json {
            return json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json",
            );
        }
    }
    next.run(req).await
}

fn same_origin(headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if origin.is_empty() {
            return true;
        }
        return extract_url_host(origin)
            .map(|oh| !oh.is_empty() && oh.eq_ignore_ascii_case(host))
            .unwrap_or(false);
    }
    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok())
        && !referer.is_empty()
    {
        return extract_url_host(referer)
            .map(|rh| !rh.is_empty() && rh.eq_ignore_ascii_case(host))
            .unwrap_or(false);
    }
    true
}

fn extract_url_host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(authority)
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn get_status(State(st): State<AdminState>) -> Response {
    json_ok(StatusCode::OK, &st.ctrl.status())
}

async fn post_rescan(State(st): State<AdminState>) -> Response {
    st.ctrl.rescan();
    json_ok(
        StatusCode::OK,
        &serde_json::json!({ "status": "rescan started" }),
    )
}

async fn get_folders(State(st): State<AdminState>) -> Response {
    json_ok(StatusCode::OK, &st.ctrl.status().folders)
}

async fn post_folder(State(st): State<AdminState>, body: axum::body::Bytes) -> Response {
    let Ok(mut req) = serde_json::from_slice::<FolderDto>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid JSON body");
    };
    req.path = req.path.trim().to_string();
    req.name = req.name.trim().to_string();
    if req.path.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "path is required");
    }
    if let Err(e) = st.ctrl.add_folder(req.name, req.path) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    json_ok(StatusCode::OK, &st.ctrl.status())
}

#[derive(Deserialize)]
struct DeleteFolderQuery {
    #[serde(default)]
    path: String,
}

async fn delete_folder(
    State(st): State<AdminState>,
    Query(q): Query<DeleteFolderQuery>,
) -> Response {
    let path = q.path.trim();
    if path.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "path query parameter is required");
    }
    if let Err(e) = st.ctrl.remove_folder(path.to_string()) {
        return json_error(StatusCode::BAD_REQUEST, &e);
    }
    json_ok(StatusCode::OK, &st.ctrl.status())
}

async fn get_logs(State(st): State<AdminState>) -> Response {
    json_ok(
        StatusCode::OK,
        &serde_json::json!({ "lines": st.ctrl.logs() }),
    )
}

#[derive(Deserialize)]
struct SyncQuery {
    #[serde(default)]
    since: String,
}

#[derive(Serialize)]
struct SyncPull<'a> {
    epoch: &'a str,
    rev: i64,
    records: &'a [SyncRecord],
    more: bool,
}

#[derive(Deserialize)]
struct SyncPushReq {
    epoch: String,
    rev: i64,
    records: Vec<SyncRecord>,
}

async fn get_sync(State(st): State<AdminState>, Query(q): Query<SyncQuery>) -> Response {
    let Ok(since) = q.since.parse::<i64>() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "since must be a revision number (0 for everything)",
        );
    };
    if since < 0 {
        return json_error(
            StatusCode::BAD_REQUEST,
            "since must be a revision number (0 for everything)",
        );
    }
    match st.ctrl.sync_changes(since, SYNC_PAGE_SIZE) {
        Ok((state, recs, more)) => json_ok(
            StatusCode::OK,
            &SyncPull {
                epoch: &state.epoch,
                rev: state.rev,
                records: &recs,
                more,
            },
        ),
        Err(e) => {
            st.log.warn("sync pull failed", &[("err", &e)]);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "sync storage unavailable",
            )
        }
    }
}

async fn post_sync(State(st): State<AdminState>, body: axum::body::Bytes) -> Response {
    if body.len() > SYNC_MAX_BODY {
        return json_error(StatusCode::BAD_REQUEST, "invalid or oversized JSON body");
    }
    let Ok(req) = serde_json::from_slice::<SyncPushReq>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid or oversized JSON body");
    };
    if req.records.len() > SYNC_MAX_PUSH {
        return json_error(StatusCode::BAD_REQUEST, "too many records in one request");
    }
    for rec in &req.records {
        if rec.kind.is_empty()
            || rec.kind.len() > SYNC_MAX_KEY_LEN
            || rec.key.is_empty()
            || rec.key.len() > SYNC_MAX_KEY_LEN
            || rec.value.get().is_empty()
            || rec.value.get().len() > SYNC_MAX_VALUE_SIZE
        {
            return json_error(
                StatusCode::BAD_REQUEST,
                "every record needs a kind, a key and a value within the size limits",
            );
        }
    }
    let from = SyncState {
        epoch: req.epoch,
        rev: req.rev,
    };
    match st.ctrl.sync_push(&from, &req.records) {
        Ok(state) => json_ok(StatusCode::OK, &state),
        Err(StoreError::SyncConflict) => json_error(
            StatusCode::CONFLICT,
            "another TV synced first; pull and try again",
        ),
        Err(StoreError::SyncFull) => {
            json_error(StatusCode::INSUFFICIENT_STORAGE, "sync storage is full")
        }
        Err(e) => {
            st.log.warn("sync push failed", &[("err", &e)]);
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "sync storage unavailable",
            )
        }
    }
}

fn json_ok<T: Serialize>(code: StatusCode, v: &T) -> Response {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, body.len().to_string())
        .body(Body::from(body))
        .unwrap()
}

fn json_error(code: StatusCode, msg: &str) -> Response {
    json_ok(code, &serde_json::json!({ "error": msg }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;
    use http_body_util::BodyExt;
    use serde_json::value::RawValue;
    use std::sync::Mutex;
    use tokio::net::TcpListener;

    struct FakeCtrl {
        status: Mutex<StatusDto>,
        rescans: Mutex<usize>,
        added: Mutex<Vec<FolderDto>>,
        removed: Mutex<Vec<String>>,
        sync: Mutex<SyncState>,
    }

    impl Controller for FakeCtrl {
        fn status(&self) -> StatusDto {
            self.status.lock().unwrap().clone()
        }
        fn rescan(&self) {
            *self.rescans.lock().unwrap() += 1;
        }
        fn add_folder(&self, name: String, path: String) -> Result<(), String> {
            self.added.lock().unwrap().push(FolderDto { name, path });
            Ok(())
        }
        fn remove_folder(&self, path: String) -> Result<(), String> {
            self.removed.lock().unwrap().push(path);
            Ok(())
        }
        fn logs(&self) -> Vec<String> {
            vec!["line one".into(), "line two".into()]
        }
        fn sync_changes(
            &self,
            _since: i64,
            _limit: i64,
        ) -> Result<(SyncState, Vec<SyncRecord>, bool), StoreError> {
            let st = self.sync.lock().unwrap().clone();
            Ok((
                st,
                vec![SyncRecord {
                    kind: "settings".into(),
                    key: "theme".into(),
                    value: RawValue::from_string(r#""A""#.into()).unwrap(),
                    rev: Some(7),
                }],
                false,
            ))
        }
        fn sync_push(
            &self,
            from: &SyncState,
            recs: &[SyncRecord],
        ) -> Result<SyncState, StoreError> {
            let mut st = self.sync.lock().unwrap();
            if &*st != from {
                return Err(StoreError::SyncConflict);
            }
            st.rev += recs.len() as i64;
            Ok(st.clone())
        }
    }

    #[tokio::test]
    async fn csrf_guard_and_handlers_work() {
        let ctrl = Arc::new(FakeCtrl {
            status: Mutex::new(StatusDto {
                version: "test".into(),
                http_addr: "127.0.0.1:8322".into(),
                library_size: 42,
                folders: vec![FolderDto {
                    name: "Movies".into(),
                    path: "/m".into(),
                }],
                watcher_active: true,
                watcher_degraded: false,
                ffprobe: true,
                ffmpeg: false,
                reconcile_interval: "15m0s".into(),
                integrity_interval: "24h0m0s".into(),
                uptime_seconds: 5,
                scanning: false,
            }),
            rescans: Mutex::new(0),
            added: Mutex::new(vec![]),
            removed: Mutex::new(vec![]),
            sync: Mutex::new(SyncState {
                epoch: "ep1".into(),
                rev: 7,
            }),
        });
        let app = router(ctrl.clone(), Logger::discard());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Dashboard HTML.
        let (code, body) = raw_http(addr, Method::GET, "/", &[], "").await;
        assert_eq!(code, 200);
        assert!(body.contains("<title>Beacon</title>"));

        // Status JSON.
        let (code, body) = raw_http(addr, Method::GET, "/admin/api/status", &[], "").await;
        assert_eq!(code, 200);
        let st: StatusDto = serde_json::from_str(&body).unwrap();
        assert_eq!(st.library_size, 42);
        assert!(st.watcher_active);
        assert_eq!(st.folders.len(), 1);

        // Cross-origin & null origin & text/plain rejected.
        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/folders",
            &[
                ("Origin", "http://evil.example"),
                ("Content-Type", "text/plain"),
            ],
            r#"{"path":"/"}"#,
        )
        .await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/rescan",
            &[("Origin", "http://evil.example")],
            "",
        )
        .await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(
            addr,
            Method::DELETE,
            "/admin/api/folders?path=/m",
            &[("Origin", "http://evil.example")],
            "",
        )
        .await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/rescan",
            &[("Referer", "http://evil.example/page")],
            "",
        )
        .await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/rescan",
            &[("Origin", "null")],
            "",
        )
        .await;
        assert_eq!(code, 403);
        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/folders",
            &[("Content-Type", "text/plain")],
            r#"{"path":"/"}"#,
        )
        .await;
        assert_eq!(code, 415);

        assert_eq!(*ctrl.rescans.lock().unwrap(), 0);
        assert!(ctrl.added.lock().unwrap().is_empty());

        // Valid mutations.
        let (code, _) = raw_http(addr, Method::POST, "/admin/api/rescan", &[], "").await;
        assert_eq!(code, 200);
        assert_eq!(*ctrl.rescans.lock().unwrap(), 1);

        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/folders",
            &[("Content-Type", "application/json")],
            r#"{"name":"Music","path":"/music"}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(ctrl.added.lock().unwrap().len(), 1);

        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/folders",
            &[("Content-Type", "application/json")],
            r#"{"name":"X"}"#,
        )
        .await;
        assert_eq!(code, 400);

        // Sync pull & push & conflict.
        let (code, body) = raw_http(addr, Method::GET, "/admin/api/sync?since=0", &[], "").await;
        assert_eq!(code, 200);
        assert!(body.contains(r#""epoch":"ep1""#));

        let (code, _) = raw_http(
            addr,
            Method::POST,
            "/admin/api/sync",
            &[("Content-Type", "application/json")],
            r#"{"epoch":"ep1","rev":0,"records":[{"kind":"k","key":"a","value":1}]}"#,
        )
        .await;
        assert_eq!(code, 409);

        let (code, body) = raw_http(
            addr,
            Method::POST,
            "/admin/api/sync",
            &[("Content-Type", "application/json")],
            r#"{"epoch":"ep1","rev":7,"records":[{"kind":"k","key":"a","value":1}]}"#,
        )
        .await;
        assert_eq!(code, 200);
        assert!(body.contains(r#""rev":8"#));

        let _ = BodyExt::collect(Body::empty()).await;
        srv.abort();
    }

    pub async fn raw_http(
        addr: std::net::SocketAddr,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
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
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp).into_owned();
        let (head, body_part) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let code: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (code, body_part.to_string())
    }
}
