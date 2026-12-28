//! Engine integration tests against a local HTTP server that injects faults.

mod common;

use common::*;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rget_core::{Error, Progress, Request, RetryPolicy, download};
use sha2::Digest;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------- helpers

fn fast_request(url: String, dir: &Path) -> Request {
    let mut r = Request::new(url, dir);
    r.retry = RetryPolicy {
        max_retries: 5,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(50),
    };
    r.save_interval = Duration::from_millis(50);
    r
}

async fn run(req: &Request) -> (Result<rget_core::Finished, Error>, Progress) {
    let client = rget_core::client().unwrap();
    let (tx, rx) = watch::channel(Progress::default());
    let res = download(&client, req, &tx, &CancellationToken::new()).await;
    let p = rx.borrow().clone();
    (res, p)
}

fn leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".part"))
        .collect()
}

fn range_start(l: &Logged) -> Option<u64> {
    parse_range(l.range.as_deref()?).map(|(s, _)| s as u64)
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn downloads_whole_file() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (res, p) = run(&fast_request(srv.url("/files/data.bin"), dir.path())).await;
    let fin = res.unwrap();
    assert_eq!(fin.path, dir.path().join("data.bin"));
    let got = std::fs::read(&fin.path).unwrap();
    assert!(got == srv.expected(), "content differs");
    assert!(
        fin.verified.is_none(),
        "no checksum given: nothing verified"
    );
    assert_eq!(p.downloaded, got.len() as u64);
    assert!(leftovers(dir.path()).is_empty());
    assert_eq!(srv.log().len(), 1);
    // The server's Last-Modified becomes the file time.
    let mtime = std::fs::metadata(&fin.path).unwrap().modified().unwrap();
    assert_eq!(httpdate::fmt_http_date(mtime), last_modified(1));
}

#[tokio::test]
async fn resumes_after_every_connection_drop() {
    let srv = serve().await;
    srv.set(|c| {
        c.drop_after = 300 * 1024;
        c.drop_count = usize::MAX;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, p) = run(&fast_request(srv.url("/data.bin"), dir.path())).await;
    let fin = res.unwrap();
    assert!(std::fs::read(&fin.path).unwrap() == srv.expected());
    let log = srv.log();
    assert!(
        log.len() >= 7,
        "expected many ranged requests, got {}",
        log.len()
    );
    // Each request continues where the previous one stopped, with a validator.
    for w in log.windows(2) {
        assert!(range_start(&w[1]).unwrap() > range_start(&w[0]).unwrap());
        assert_eq!(w[1].if_range.as_deref(), Some(etag(1).as_str()));
    }
    // Every attempt made progress, so the retry limit (5) was never reached.
    assert!(p.retries as usize >= log.len() - 1);
}

#[tokio::test]
async fn restarts_when_server_ignores_ranges() {
    let srv = serve().await;
    srv.set(|c| {
        c.ranges = false;
        c.drop_after = 500 * 1024;
        c.drop_count = 1;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&fast_request(srv.url("/data.bin"), dir.path())).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(srv.log().len(), 2);
}

#[tokio::test]
async fn retries_server_errors() {
    let srv = serve().await;
    srv.set(|c| {
        c.fail_status = 503;
        c.fail_count = 3;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, p) = run(&fast_request(srv.url("/data.bin"), dir.path())).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(srv.log().len(), 4);
    assert_eq!(p.retries, 3);
}

#[tokio::test]
async fn honours_retry_after() {
    let srv = serve().await;
    srv.set(|c| {
        c.fail_status = 429;
        c.fail_count = 1;
        c.retry_after = Some(1);
    });
    let dir = tempfile::tempdir().unwrap();
    let t = std::time::Instant::now();
    run(&fast_request(srv.url("/data.bin"), dir.path()))
        .await
        .0
        .unwrap();
    assert!(t.elapsed() >= Duration::from_secs(1));
}

#[tokio::test]
async fn gives_up_after_retry_limit() {
    let srv = serve().await;
    srv.set(|c| {
        c.fail_status = 500;
        c.fail_count = usize::MAX;
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(srv.url("/data.bin"), dir.path());
    req.retry.max_retries = 2;
    let (res, _) = run(&req).await;
    assert!(
        matches!(res, Err(Error::Server { status: 500, .. })),
        "{res:?}"
    );
    assert_eq!(srv.log().len(), 3);
}

#[tokio::test]
async fn client_errors_are_fatal() {
    let srv = serve().await;
    srv.set(|c| {
        c.fail_status = 404;
        c.fail_count = usize::MAX;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&fast_request(srv.url("/missing.bin"), dir.path())).await;
    assert!(matches!(res, Err(Error::Http(404))), "{res:?}");
    assert_eq!(srv.log().len(), 1);
    assert!(leftovers(dir.path()).is_empty());
}

/// Starts a download that stalls at 1 MiB, cancels it there, and returns the server.
async fn start_and_cancel_at_1mib(dir: &Path) -> Arc<Server> {
    let srv = serve().await;
    srv.set(|c| {
        c.stall_after = 1024 * 1024;
        c.stall_count = 1;
    });
    let req = fast_request(srv.url("/big.iso"), dir);
    let client = rget_core::client().unwrap();
    let (tx, mut rx) = watch::channel(Progress::default());
    let cancel = CancellationToken::new();
    let task = {
        let cancel = cancel.clone();
        tokio::spawn(async move { download(&client, &req, &tx, &cancel).await })
    };
    rx.wait_for(|p| p.downloaded >= 1024 * 1024).await.unwrap();
    cancel.cancel();
    let res = task.await.unwrap();
    assert!(matches!(res, Err(Error::Cancelled)), "{res:?}");
    let mut left = leftovers(dir);
    left.sort();
    assert_eq!(left, ["big.iso.part", "big.iso.part.rget"]);
    srv
}

#[tokio::test]
async fn resumes_in_a_new_run_after_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start_and_cancel_at_1mib(dir.path()).await;
    let (res, _) = run(&fast_request(srv.url("/big.iso"), dir.path())).await;
    let fin = res.unwrap();
    assert_eq!(fin.path, dir.path().join("big.iso"));
    assert!(std::fs::read(&fin.path).unwrap() == srv.expected());
    assert!(leftovers(dir.path()).is_empty());
    let log = srv.log();
    // Run 2: a probe from 0 (name not known yet), then a ranged request from exactly 1 MiB.
    let last = log.last().unwrap();
    assert_eq!(range_start(last), Some(1024 * 1024));
    assert_eq!(last.if_range.as_deref(), Some(etag(1).as_str()));
}

#[tokio::test]
async fn restarts_when_remote_file_changed() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start_and_cancel_at_1mib(dir.path()).await;
    srv.set(|c| c.version = 2);
    let mut req = fast_request(srv.url("/big.iso"), dir.path());
    req.file_name = Some("big.iso".into()); // known name: resume directly, no probe
    let (res, _) = run(&req).await;
    let got = std::fs::read(res.unwrap().path).unwrap();
    assert!(
        got == content(2, srv.cfg.lock().unwrap().size),
        "must be the new version, not a mix"
    );
    // Resume attempt (gets the new file's 200), then a fresh ranged start from 0.
    let log = srv.log();
    assert_eq!(log.len(), 3);
    assert_eq!(range_start(&log[1]), Some(1024 * 1024));
    assert_eq!(range_start(&log[2]), Some(0));
    assert_eq!(log[2].if_range.as_deref(), Some(etag(2).as_str()));
}

#[tokio::test]
async fn recovers_from_stalled_connection() {
    let srv = serve().await;
    srv.set(|c| {
        c.stall_after = 200 * 1024;
        c.stall_count = 1;
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(srv.url("/data.bin"), dir.path());
    req.stall_timeout = Duration::from_millis(300);
    let (res, p) = run(&req).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(p.retries, 1);
    assert!(p.last_error.unwrap().contains("stalled"));
}

#[tokio::test]
async fn downloads_unknown_size() {
    let srv = serve().await;
    srv.set(|c| {
        c.chunked = true;
        c.ranges = false;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, p) = run(&fast_request(srv.url("/stream"), dir.path())).await;
    let fin = res.unwrap();
    assert!(std::fs::read(&fin.path).unwrap() == srv.expected());
    assert_eq!(p.total, Some(fin.size));
}

#[tokio::test]
async fn names_files_safely() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();

    let (res, _) = run(&fast_request(srv.url("/dl/my%20file.bin?id=3"), dir.path())).await;
    assert_eq!(res.unwrap().path, dir.path().join("my file.bin"));

    srv.set(|c| c.content_disposition = Some("attachment; filename=\"report.tar.gz\"".into()));
    let (res, _) = run(&fast_request(srv.url("/download?id=1"), dir.path())).await;
    assert_eq!(res.unwrap().path, dir.path().join("report.tar.gz"));
    // Same name again: never overwrite.
    let (res, _) = run(&fast_request(srv.url("/download?id=2"), dir.path())).await;
    assert_eq!(res.unwrap().path, dir.path().join("report (1).tar.gz"));

    srv.set(|c| c.content_disposition = Some("attachment; filename=\"../../evil.sh\"".into()));
    let (res, _) = run(&fast_request(srv.url("/x"), dir.path())).await;
    assert_eq!(res.unwrap().path, dir.path().join("evil.sh"));
}

#[tokio::test]
async fn verifies_checksum() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let good = hex::encode(sha2::Sha256::digest(srv.expected()));

    let mut req = fast_request(srv.url("/a.bin"), dir.path());
    req.checksum = Some(format!("sha256={good}").parse().unwrap());
    let fin = run(&req).await.0.unwrap();
    assert_eq!(fin.verified.unwrap().hex, good);

    let mut req = fast_request(srv.url("/b.bin"), dir.path());
    req.checksum = Some(format!("md5={}", "0".repeat(32)).parse().unwrap());
    let (res, _) = run(&req).await;
    assert!(
        matches!(res, Err(Error::ChecksumMismatch { .. })),
        "{res:?}"
    );
    // The data is kept for inspection, not renamed to the final name.
    assert!(!dir.path().join("b.bin").exists());
    assert!(dir.path().join("b.bin.part").exists());
}

#[tokio::test]
async fn rejects_bad_urls() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        run(&fast_request("ftp://x/y".into(), dir.path())).await.0,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        run(&fast_request("not a url".into(), dir.path())).await.0,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn connection_refused_is_retried_then_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request("http://127.0.0.1:1/x.bin".into(), dir.path());
    req.retry.max_retries = 1;
    let (res, p) = run(&req).await;
    assert!(matches!(res, Err(Error::Network(_))), "{res:?}");
    assert_eq!(p.retries, 1);
}

// ---------------------------------------------------------------- M2: multiple connections

fn multi_request(url: String, dir: &Path, connections: u32) -> Request {
    let mut r = fast_request(url, dir);
    r.connections = connections;
    r.min_segment = 128 * 1024;
    r
}

fn big_slow_server(srv: &Server) {
    srv.set(|c| {
        c.size = 8 * 1024 * 1024 + 7;
        c.chunk_delay = Duration::from_millis(1);
    });
}

#[tokio::test]
async fn uses_several_connections() {
    let srv = serve().await;
    big_slow_server(&srv);
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&multi_request(srv.url("/big.bin"), dir.path(), 4)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(srv.peak(), 4, "expected 4 parallel connections");
    let log = srv.log();
    // Probe from 0, then closed ranges with a validator.
    assert_eq!(log[0].range.as_deref(), Some("bytes=0-"));
    for l in &log[1..] {
        let (_, end) = parse_range(l.range.as_deref().unwrap()).unwrap();
        assert!(end.is_some(), "worker requests use closed ranges: {l:?}");
        assert_eq!(l.if_range.as_deref(), Some(etag(1).as_str()));
    }
    assert!(leftovers(dir.path()).is_empty());
}

#[tokio::test]
async fn single_connection_when_asked() {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| c.chunk_delay = Duration::ZERO);
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&multi_request(srv.url("/big.bin"), dir.path(), 1)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(srv.log().len(), 1);
}

#[tokio::test]
async fn several_connections_survive_constant_drops() {
    let srv = serve().await;
    big_slow_server(&srv);
    // Keep the 1 ms pacing: it makes the server flush data before each injected drop.
    srv.set(|c| {
        c.drop_after = 150 * 1024;
        c.drop_count = usize::MAX;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&multi_request(srv.url("/big.bin"), dir.path(), 4)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert!(srv.log().len() > 50);
}

#[tokio::test]
async fn dropped_working_connections_reconnect_without_waiting() {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| {
        c.drop_after = 512 * 1024;
        c.drop_count = usize::MAX;
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = multi_request(srv.url("/big.bin"), dir.path(), 4);
    // A very long wait: any drop that waited would show in the time taken, and a busy machine
    // is not mistaken for one.
    req.retry.base_delay = Duration::from_secs(60);
    req.retry.max_delay = Duration::from_secs(60);
    let started = std::time::Instant::now();
    let (res, p) = run(&req).await;
    let took = started.elapsed();
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert!(p.retries >= 10, "expected many drops, got {}", p.retries);
    assert!(
        took < Duration::from_secs(30),
        "{} drops took {took:?}: something waited",
        p.retries
    );
}

#[tokio::test]
async fn connections_cut_straight_away_still_wait() {
    let srv = serve().await;
    srv.set(|c| {
        c.drop_after = 16 * 1024;
        c.drop_count = 3;
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(srv.url("/data.bin"), dir.path());
    req.retry.base_delay = Duration::from_millis(200);
    req.retry.max_delay = Duration::from_millis(200);
    let started = std::time::Instant::now();
    let (res, p) = run(&req).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(p.retries, 3);
    assert!(
        started.elapsed() >= Duration::from_millis(600),
        "three early cuts should wait 3 × 200 ms, took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn adapts_to_server_connection_limit() {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| c.max_conns = 2);
    let dir = tempfile::tempdir().unwrap();
    let (res, p) = run(&multi_request(srv.url("/big.bin"), dir.path(), 6)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert!(srv.peak() <= 2);
    assert!(p.retries > 0, "extra connections were refused");
}

#[tokio::test]
async fn server_without_ranges_uses_one_connection() {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| {
        c.ranges = false;
        c.chunk_delay = Duration::ZERO;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&multi_request(srv.url("/big.bin"), dir.path(), 4)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    assert_eq!(srv.log().len(), 1);
    assert_eq!(srv.peak(), 1);
}

/// Cancels a 4-connection download part-way and returns the request to resume it.
async fn cancel_multi_part_way(srv: &Arc<Server>, dir: &Path) -> Request {
    big_slow_server(srv);
    // Every connection stops after 1 MiB: the download cannot end before it is cancelled,
    // however slow or fast the machine is.
    srv.set(|c| {
        c.stall_after = 1024 * 1024;
        c.stall_count = 4;
    });
    let req = multi_request(srv.url("/big.bin"), dir, 4);
    let client = rget_core::client().unwrap();
    let (tx, mut rx) = watch::channel(Progress::default());
    let cancel = CancellationToken::new();
    let task = {
        let (cancel, req) = (cancel.clone(), req.clone());
        tokio::spawn(async move { download(&client, &req, &tx, &cancel).await })
    };
    rx.wait_for(|p| p.downloaded >= 3 * 1024 * 1024 && p.connections == 4)
        .await
        .unwrap();
    cancel.cancel();
    assert!(matches!(task.await.unwrap(), Err(Error::Cancelled)));
    srv.set(|c| c.stall_count = 0);
    let ctrl: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("big.bin.part.rget")).unwrap()).unwrap();
    let segments = ctrl["segments"].as_array().unwrap();
    assert!(segments.len() >= 4, "progress is kept per segment: {ctrl}");
    req
}

#[tokio::test]
async fn resumes_multi_segment_progress() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let mut req = cancel_multi_part_way(&srv, dir.path()).await;
    let before = srv.log().len();
    req.file_name = Some("big.bin".into());
    let (res, _) = run(&req).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
    let resumed = &srv.log()[before..];
    assert!(
        resumed.iter().all(|l| range_start(l) != Some(0)),
        "nothing restarts from zero: {resumed:?}"
    );
}

#[tokio::test]
async fn multi_segment_resume_detects_remote_change() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let mut req = cancel_multi_part_way(&srv, dir.path()).await;
    srv.set(|c| c.version = 2);
    req.file_name = Some("big.bin".into());
    let (res, _) = run(&req).await;
    let got = std::fs::read(res.unwrap().path).unwrap();
    assert!(got == srv.expected(), "must be entirely the new version");
}

/// Simulates crashes: the download task is killed at arbitrary moments (no cleanup runs),
/// then restarted. The final file must still be exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn survives_repeated_hard_kills() {
    let srv = serve().await;
    big_slow_server(&srv);
    let dir = tempfile::tempdir().unwrap();
    let mut req = multi_request(srv.url("/big.bin"), dir.path(), 4);
    req.save_interval = Duration::from_millis(20);
    for kill_after_ms in [40, 90, 15, 130, 60, 75, 25] {
        let client = rget_core::client().unwrap();
        let req = req.clone();
        let task = tokio::spawn(async move {
            let (tx, _rx) = watch::channel(Progress::default());
            download(&client, &req, &tx, &CancellationToken::new()).await
        });
        tokio::time::sleep(Duration::from_millis(kill_after_ms)).await;
        task.abort();
        let _ = task.await;
    }
    let (res, _) = run(&req).await;
    let fin = res.unwrap();
    assert_eq!(
        fin.path,
        dir.path().join("big.bin"),
        "no duplicate files from restarts"
    );
    assert!(std::fs::read(&fin.path).unwrap() == srv.expected());
    assert!(leftovers(dir.path()).is_empty());
}

// ---------------------------------------------------------------- awkward servers and conflicts

/// Two downloads of the same URL into the same folder must not write to the same file.
#[tokio::test]
async fn same_url_twice_at_once_uses_two_files() {
    let srv = serve().await;
    big_slow_server(&srv);
    let dir = tempfile::tempdir().unwrap();
    let mut req = multi_request(srv.url("/big.bin"), dir.path(), 2);
    let first = tokio::spawn({
        let req = req.clone();
        async move { run(&req).await.0 }
    });
    while !dir.path().join("big.bin.part.rget").exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Slow enough that the first is still running after the second waited for the lock.
    srv.set(|c| c.chunk_delay = Duration::from_millis(5));
    req.file_name = Some("big.bin".into());
    let second = run(&req).await.0.unwrap();
    let first = first.await.unwrap().unwrap();
    assert_ne!(first.path, second.path);
    for p in [&first.path, &second.path] {
        assert!(std::fs::read(p).unwrap() == srv.expected());
    }
    assert!(leftovers(dir.path()).is_empty());
}

/// A server that ignores If-Range sends pieces of the new file: never mix them with the old.
#[tokio::test]
async fn detects_a_changed_file_when_if_range_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start_and_cancel_at_1mib(dir.path()).await;
    srv.set(|c| {
        c.version = 2;
        c.ignore_if_range = true;
    });
    let (res, _) = run(&fast_request(srv.url("/big.iso"), dir.path())).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
}

/// "Several connections" must be several TCP connections, so HTTP/2 (which shares one) must
/// not be offered in the TLS handshake.
#[tokio::test]
async fn does_not_offer_http2() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/x", listener.local_addr().unwrap());
    let hello = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let mut head = [0u8; 5];
        s.read_exact(&mut head).await.unwrap();
        let mut body = vec![0u8; u16::from_be_bytes([head[3], head[4]]) as usize];
        s.read_exact(&mut body).await.unwrap();
        (head[0], body)
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(url, dir.path());
    req.retry.max_retries = 0;
    assert!(run(&req).await.0.is_err());
    let (kind, hello) = hello.await.unwrap();
    assert_eq!(kind, 0x16, "a TLS handshake");
    assert!(!hello.windows(3).any(|w| w == b"\x02h2"), "offers HTTP/2");
}

#[tokio::test]
async fn gives_up_when_restarts_never_get_further() {
    let srv = serve().await;
    srv.set(|c| {
        c.ranges = false;
        c.drop_after = 500 * 1024;
        c.drop_count = usize::MAX;
    });
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(srv.url("/data.bin"), dir.path());
    req.retry.max_retries = 2;
    let res = tokio::time::timeout(Duration::from_secs(10), run(&req)).await;
    let (res, _) = res.expect("retries forever");
    assert!(matches!(res, Err(Error::Network(_))), "{res:?}");
    assert!(srv.log().len() <= 5, "{} requests", srv.log().len());
}

#[tokio::test]
async fn forbidden_extra_connections_are_a_limit_not_a_failure() {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| {
        c.max_conns = 1;
        c.limit_status = 403;
    });
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&multi_request(srv.url("/big.bin"), dir.path(), 4)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
}

#[tokio::test]
async fn forbidden_on_resume_is_still_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start_and_cancel_at_1mib(dir.path()).await;
    srv.set(|c| {
        c.fail_status = 403;
        c.fail_count = usize::MAX;
    });
    let before = srv.log().len();
    let mut req = fast_request(srv.url("/big.iso"), dir.path());
    req.file_name = Some("big.iso".into());
    let (res, _) = run(&req).await;
    assert!(matches!(res, Err(Error::Http(403))), "{res:?}");
    assert_eq!(srv.log().len(), before + 1);
}

#[tokio::test]
async fn different_etag_every_time_falls_back_to_one_connection() {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| c.etag_per_request = true);
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&multi_request(srv.url("/big.bin"), dir.path(), 4)).await;
    assert!(std::fs::read(res.unwrap().path).unwrap() == srv.expected());
}

#[tokio::test]
async fn downloads_again_after_a_checksum_mismatch() {
    let srv = serve().await;
    srv.set(|c| c.version = 2); // stands for data damaged on the way
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(srv.url("/a.bin"), dir.path());
    let good = hex::encode(sha2::Sha256::digest(content(
        1,
        srv.cfg.lock().unwrap().size,
    )));
    req.checksum = Some(format!("sha256={good}").parse().unwrap());
    let (res, p) = run(&req).await;
    assert!(matches!(res, Err(Error::ChecksumMismatch { .. })));

    srv.set(|c| c.version = 1);
    req.file_name = p.file_name;
    let fin = run(&req).await.0.unwrap();
    assert_eq!(fin.path, dir.path().join("a.bin"));
    assert!(std::fs::read(&fin.path).unwrap() == srv.expected());
}

#[tokio::test]
async fn downloads_empty_files() {
    let srv = serve().await;
    srv.set(|c| c.size = 0);
    let dir = tempfile::tempdir().unwrap();
    for (ranges, name) in [(true, "answers-416"), (false, "answers-200")] {
        srv.set(|c| c.ranges = ranges);
        let (res, _) = run(&fast_request(srv.url(&format!("/{name}")), dir.path())).await;
        assert_eq!(res.unwrap().size, 0);
        assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), b"");
    }
    assert!(leftovers(dir.path()).is_empty());
}

#[tokio::test]
async fn takes_utf8_names_from_the_server() {
    let srv = serve().await;
    srv.set(|c| c.content_disposition = Some("attachment; filename=\"zażółć.txt\"".into()));
    let dir = tempfile::tempdir().unwrap();
    let (res, _) = run(&fast_request(srv.url("/x"), dir.path())).await;
    assert_eq!(res.unwrap().path, dir.path().join("zażółć.txt"));
}

/// The space is really reserved (where the filesystem can), not just promised.
#[tokio::test]
async fn reserves_disk_space_at_the_start() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let probe = std::fs::File::create(dir.path().join("probe")).unwrap();
    if rustix::fs::fallocate(&probe, rustix::fs::FallocateFlags::empty(), 0, 4096).is_err() {
        return;
    }
    let _srv = start_and_cancel_at_1mib(dir.path()).await;
    let meta = std::fs::metadata(dir.path().join("big.iso.part")).unwrap();
    assert!(
        meta.blocks() * 512 >= meta.len(),
        "{} blocks",
        meta.blocks()
    );
}

/// The link stops working while several connections are busy.
async fn link_dies_midway(status: u16) -> usize {
    let srv = serve().await;
    big_slow_server(&srv);
    srv.set(|c| c.chunk_delay = Duration::from_millis(5));
    let dir = tempfile::tempdir().unwrap();
    let req = multi_request(srv.url("/big.bin"), dir.path(), 4);
    let server = srv.clone();
    let breaker = tokio::spawn(async move {
        while server.peak() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        server.set(|c| {
            c.fail_status = status;
            c.fail_count = usize::MAX;
        });
        server.log().len()
    });
    let (res, _) = run(&req).await;
    assert!(matches!(res, Err(Error::Http(s)) if s == status), "{res:?}");
    srv.log().len() - breaker.await.unwrap()
}

#[tokio::test]
async fn gone_midway_is_fatal_at_once() {
    for status in [404, 410] {
        let extra = link_dies_midway(status).await;
        assert!(extra <= 4, "{status}: {extra} more requests");
    }
}

#[tokio::test]
async fn forbidden_midway_is_not_retried_for_long() {
    // Each of the 4 connections may be refused once, then a lone one twice.
    let extra = link_dies_midway(403).await;
    assert!(extra <= 7, "{extra} more requests");
}

/// `rget get` does not know that its file got another name last time.
#[tokio::test]
async fn resumes_beside_a_file_with_the_same_name() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let req = cancel_multi_part_way(&srv, dir.path()).await;
    let path = |name: &str| dir.path().join(name);
    for end in ["part", "part.rget"] {
        let (from, to) = (format!("big.bin.{end}"), format!("big (1).bin.{end}"));
        std::fs::rename(path(&from), path(&to)).unwrap();
    }
    std::fs::write(path("big.bin"), "mine").unwrap();
    let before = srv.log().len();

    let fin = run(&req).await.0.unwrap();
    assert_eq!(fin.path, dir.path().join("big (1).bin"));
    assert!(std::fs::read(&fin.path).unwrap() == srv.expected());
    assert_eq!(std::fs::read(dir.path().join("big.bin")).unwrap(), b"mine");
    assert!(leftovers(dir.path()).is_empty());
    // It went on where it was. The first request only learns the name.
    assert!(
        srv.log()[before + 1..]
            .iter()
            .all(|l| range_start(l) != Some(0))
    );
}

#[tokio::test]
async fn long_names_can_be_downloaded_twice() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let mut req = fast_request(srv.url("/data.bin"), dir.path());
    req.file_name = Some(format!("{}.bin", "x".repeat(300)));
    let first = run(&req).await.0.unwrap();
    let second = run(&req).await.0.unwrap();
    assert_ne!(first.path, second.path);
    assert!(second.path.to_str().unwrap().ends_with(" (1).bin"));
}
