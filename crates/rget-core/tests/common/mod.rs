//! Shared test helpers: a local HTTP server that injects faults.
#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;

pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
}

// ---------------------------------------------------------------- test server

#[derive(Clone)]
pub struct Config {
    pub size: usize,
    /// Changes the content, ETag and Last-Modified.
    pub version: u64,
    pub ranges: bool,
    /// Send no Content-Length (chunked transfer).
    pub chunked: bool,
    pub content_disposition: Option<String>,
    /// Abort the connection after this many body bytes, for the next `drop_count` responses.
    pub drop_after: usize,
    pub drop_count: usize,
    /// Stop sending (but keep the connection open) after this many bytes, for the next `stall_count` responses.
    pub stall_after: usize,
    pub stall_count: usize,
    /// Answer the next `fail_count` requests with `fail_status`.
    pub fail_status: u16,
    pub fail_count: usize,
    pub retry_after: Option<u64>,
    /// Answer 503 while this many bodies are already streaming (0 = no limit).
    pub max_conns: usize,
    /// The status for connections over the limit.
    pub limit_status: u16,
    /// Answer range requests with 206 even if `If-Range` does not match.
    pub ignore_if_range: bool,
    /// A different ETag in every response, like several machines behind one name.
    pub etag_per_request: bool,
    /// Pause between 16 KiB chunks, to make transfers take time.
    pub chunk_delay: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            size: 2 * 1024 * 1024 + 123,
            version: 1,
            ranges: true,
            chunked: false,
            content_disposition: None,
            drop_after: 0,
            drop_count: 0,
            stall_after: 0,
            stall_count: 0,
            fail_status: 503,
            fail_count: 0,
            retry_after: None,
            max_conns: 0,
            limit_status: 503,
            ignore_if_range: false,
            etag_per_request: false,
            chunk_delay: Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Logged {
    pub range: Option<String>,
    pub if_range: Option<String>,
}

pub struct Server {
    pub cfg: Mutex<Config>,
    pub log: Mutex<Vec<Logged>>,
    pub base: String,
    /// Bodies streaming right now, and the most at any one time.
    pub active: Arc<AtomicUsize>,
    pub peak: Arc<AtomicUsize>,
    /// Generated content for (version, size), so requests don't regenerate it.
    pub cache: Mutex<Option<(u64, usize, Bytes)>>,
}

impl Server {
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
    pub fn set(&self, f: impl FnOnce(&mut Config)) {
        f(&mut self.cfg.lock().unwrap());
    }
    pub fn log(&self) -> Vec<Logged> {
        self.log.lock().unwrap().clone()
    }
    pub fn expected(&self) -> Vec<u8> {
        let c = self.cfg.lock().unwrap();
        content(c.version, c.size)
    }
    pub fn content(&self, version: u64, size: usize) -> Bytes {
        let mut cache = self.cache.lock().unwrap();
        match &*cache {
            Some((v, s, b)) if (*v, *s) == (version, size) => b.clone(),
            _ => {
                let b = Bytes::from(content(version, size));
                *cache = Some((version, size, b.clone()));
                b
            }
        }
    }
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
}

pub fn content(version: u64, size: usize) -> Vec<u8> {
    (0..size as u64)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 9) ^ version.wrapping_mul(0x9e)) as u8)
        .collect()
}

pub fn etag(version: u64) -> String {
    format!("\"v{version}\"")
}

pub fn last_modified(version: u64) -> String {
    httpdate::fmt_http_date(
        std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + version * 3600),
    )
}

pub async fn serve() -> Arc<Server> {
    init_tracing();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let srv = Arc::new(Server {
        cfg: Mutex::new(Config::default()),
        log: Mutex::new(Vec::new()),
        base,
        active: Arc::new(AtomicUsize::new(0)),
        peak: Arc::new(AtomicUsize::new(0)),
        cache: Mutex::new(None),
    });
    let app = axum::Router::new()
        .route("/{*path}", axum::routing::get(handler))
        .with_state(srv.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    srv
}

/// Parses `bytes=START-` or `bytes=START-END` (END inclusive).
pub fn parse_range(r: &str) -> Option<(usize, Option<usize>)> {
    let (s, e) = r.strip_prefix("bytes=")?.split_once('-')?;
    let end = if e.is_empty() {
        None
    } else {
        Some(e.parse().ok()?)
    };
    Some((s.parse().ok()?, end))
}

pub async fn handler(State(srv): State<Arc<Server>>, headers: HeaderMap) -> Response {
    let h = |n: header::HeaderName| {
        headers
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let range = h(header::RANGE);
    let if_range = h(header::IF_RANGE);
    srv.log.lock().unwrap().push(Logged {
        range: range.clone(),
        if_range: if_range.clone(),
    });

    let (cfg, drop_at, stall_at) = {
        let mut c = srv.cfg.lock().unwrap();
        let over_limit = c.max_conns > 0 && srv.active.load(Ordering::SeqCst) >= c.max_conns;
        if c.fail_count > 0 || over_limit {
            c.fail_count = c.fail_count.saturating_sub(usize::from(!over_limit));
            let mut r = Response::builder().status(if over_limit {
                c.limit_status
            } else {
                c.fail_status
            });
            if let Some(s) = c.retry_after {
                r = r.header(header::RETRY_AFTER, s.to_string());
            }
            return r.body(Body::from("fail")).unwrap();
        }
        let drop_at = (c.drop_count > 0).then(|| {
            c.drop_count -= 1;
            c.drop_after
        });
        let stall_at = (c.stall_count > 0).then(|| {
            c.stall_count -= 1;
            c.stall_after
        });
        (c.clone(), drop_at, stall_at)
    };

    let data = srv.content(cfg.version, cfg.size);
    let current_etag = if cfg.etag_per_request {
        format!("\"r{}\"", srv.log.lock().unwrap().len())
    } else {
        etag(cfg.version)
    };
    let validator_ok = cfg.ignore_if_range
        || if_range
            .as_deref()
            .is_none_or(|v| v == current_etag || v == last_modified(cfg.version));
    let range = match (&range, cfg.ranges && validator_ok) {
        (Some(r), true) => parse_range(r),
        _ => None,
    };

    let mut resp = Response::builder()
        .header(header::ETAG, current_etag)
        .header(header::LAST_MODIFIED, last_modified(cfg.version));
    if cfg.ranges {
        resp = resp.header(header::ACCEPT_RANGES, "bytes");
    }
    if let Some(cd) = &cfg.content_disposition {
        resp = resp.header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_bytes(cd.as_bytes()).unwrap(),
        );
    }
    let body = match range {
        Some((s, _)) if s >= cfg.size => {
            return resp
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{}", cfg.size))
                .body(Body::empty())
                .unwrap();
        }
        Some((s, e)) => {
            let e = e.unwrap_or(usize::MAX).min(cfg.size - 1);
            resp = resp
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {s}-{e}/{}", cfg.size));
            data.slice(s..=e)
        }
        None => data,
    };
    if !cfg.chunked {
        resp = resp.header(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    }
    let guard = ConnGuard::new(&srv);
    resp.body(faulty_body(body, drop_at, stall_at, cfg.chunk_delay, guard))
        .unwrap()
}

/// Counts a streaming body as an active connection until it is dropped.
pub struct ConnGuard(Arc<AtomicUsize>);

impl ConnGuard {
    pub fn new(srv: &Server) -> Self {
        let now = srv.active.fetch_add(1, Ordering::SeqCst) + 1;
        srv.peak.fetch_max(now, Ordering::SeqCst);
        ConnGuard(srv.active.clone())
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Streams `data` in small chunks, optionally aborting or stalling part-way.
pub fn faulty_body(
    data: Bytes,
    drop_at: Option<usize>,
    stall_at: Option<usize>,
    delay: Duration,
    guard: ConnGuard,
) -> Body {
    const CHUNK: usize = 16 * 1024;
    let stream = futures_util::stream::unfold((0usize, guard), move |(pos, guard)| {
        let data = data.clone();
        async move {
            if stall_at.is_some_and(|at| pos >= at) {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
            if drop_at.is_some_and(|at| pos >= at) {
                return Some((
                    Err(std::io::Error::other("injected connection drop")),
                    (usize::MAX, guard),
                ));
            }
            if pos >= data.len() {
                return None;
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut end = (pos + CHUNK).min(data.len());
            for limit in [drop_at, stall_at].into_iter().flatten() {
                if pos < limit {
                    end = end.min(limit);
                }
            }
            Some((Ok(data.slice(pos..end)), (end, guard)))
        }
    });
    Body::from_stream(stream)
}
