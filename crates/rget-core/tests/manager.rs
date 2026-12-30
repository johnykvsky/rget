//! Download manager (queue) tests, against the fault-injecting test server.

mod common;

use std::path::Path;
use std::time::Duration;

use common::*;
use rget_core::ipc::{Client, Request, Response, Selection};
use rget_core::manager::{self, Handle, Tuning};
use rget_core::model::{Download, Id, NewDownload, State};
use rget_core::store::Store;

fn fast() -> Tuning {
    Tuning {
        retry_base: Duration::from_millis(10),
        retry_max: Duration::from_millis(50),
        min_segment: 128 * 1024,
        stall_timeout: Duration::from_secs(5),
        save_interval: Duration::from_millis(50),
    }
}

fn start(store: Store) -> (Handle, tokio::task::JoinHandle<()>) {
    manager::start(store, fast(), None).unwrap()
}

fn item(url: String, dir: &Path) -> NewDownload {
    let mut n = NewDownload::new(url);
    n.dir = Some(dir.to_path_buf());
    n
}

async fn add(h: &Handle, items: Vec<NewDownload>) -> Vec<Id> {
    match h
        .call(Request::Add {
            items,
            force: false,
            paused: false,
        })
        .await
    {
        Response::Added { ids, skipped } => {
            assert!(skipped.is_empty(), "{skipped:?}");
            ids
        }
        r => panic!("{r:?}"),
    }
}

async fn list(h: &Handle) -> Vec<Download> {
    match h.call(Request::List).await {
        Response::List { downloads } => downloads,
        r => panic!("{r:?}"),
    }
}

/// Polls the list until `cond` holds (10 s limit).
async fn wait_until(h: &Handle, what: &str, cond: impl Fn(&[Download]) -> bool) -> Vec<Download> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let l = list(h).await;
        if cond(&l) {
            return l;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}: {l:#?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn state_of(l: &[Download], id: Id) -> State {
    l.iter().find(|d| d.id == id).unwrap().state
}

fn all_done(l: &[Download]) -> bool {
    l.iter().all(|d| d.state == State::Done)
}

fn count(r: Response) -> usize {
    match r {
        Response::Count { count } => count,
        r => panic!("{r:?}"),
    }
}

fn slow(srv: &Server) {
    srv.set(|c| {
        c.size = 4 * 1024 * 1024;
        c.chunk_delay = Duration::from_millis(2);
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_added_items() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let ids = add(
        &h,
        vec![
            item(srv.url("/a.bin"), dir.path()),
            item(srv.url("/b.bin"), dir.path()),
        ],
    )
    .await;
    let l = wait_until(&h, "done", all_done).await;
    for (d, name) in l.iter().zip(["a.bin", "b.bin"]) {
        assert_eq!(d.file_name.as_deref(), Some(name));
        assert_eq!(d.total, Some(srv.expected().len() as u64));
        assert!(d.finished_at.is_some());
        assert_eq!(d.received, srv.expected().len() as u64);
        assert!(std::fs::read(dir.path().join(name)).unwrap() == srv.expected());
    }
    assert_eq!(ids.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn respects_max_active() {
    let srv = serve().await;
    slow(&srv);
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let r = h
        .call(Request::SetConfig {
            key: "max-active".into(),
            value: "2".into(),
        })
        .await;
    assert!(matches!(r, Response::Config { .. }), "{r:?}");
    let items = (0..5)
        .map(|i| item(srv.url(&format!("/f{i}.bin")), dir.path()))
        .collect();
    add(&h, items).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let l = list(&h).await;
        let running = l.iter().filter(|d| d.state == State::Running).count();
        assert!(running <= 2, "{running} running");
        if all_done(&l) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_and_resume() {
    let srv = serve().await;
    slow(&srv);
    // Slower still, so that it cannot finish before it is stopped, even on a busy machine.
    srv.set(|c| c.chunk_delay = Duration::from_millis(50));
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let started = std::time::Instant::now();
    let id = add(&h, vec![item(srv.url("/p.bin"), dir.path())]).await[0];
    wait_until(&h, "running", |l| l[0].state == State::Running).await;
    let running = std::time::Instant::now();
    wait_until(&h, "progress", |l| l[0].downloaded > 512 * 1024).await;
    let first_run = running.elapsed();

    assert_eq!(
        count(
            h.call(Request::Pause {
                ids: Selection::Ids(vec![id])
            })
            .await
        ),
        1
    );
    let l = wait_until(&h, "paused", |l| {
        l[0].state == State::Paused && l[0].connections == 0
    })
    .await;
    let paused_at = l[0].downloaded;
    assert!(dir.path().join("p.bin.part.rget").exists());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state_of(&list(&h).await, id), State::Paused, "stays paused");

    srv.set(|c| c.chunk_delay = Duration::from_millis(2));
    let before = srv.log().len();
    assert_eq!(
        count(
            h.call(Request::Resume {
                ids: Selection::All
            })
            .await
        ),
        1
    );
    let l = wait_until(&h, "done", all_done).await;
    assert!(std::fs::read(dir.path().join("p.bin")).unwrap() == srv.expected());
    // Both runs count for the average speed, the pause between them does not.
    assert!(l[0].received >= srv.expected().len() as u64);
    assert!(l[0].average_speed().is_some());
    let active = Duration::from_millis(l[0].active_ms);
    assert!(
        active < started.elapsed() - Duration::from_millis(300),
        "{active:?} includes the pause"
    );
    assert!(active > first_run, "{active:?} lacks the first run");
    let resumed = &srv.log()[before..];
    assert!(
        resumed.iter().all(|l| range_start(l) != Some(0)),
        "continues from {paused_at}, not from 0"
    );
}

fn range_start(l: &Logged) -> Option<u64> {
    parse_range(l.range.as_deref()?).map(|(s, _)| s as u64)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_running_with_files() {
    let srv = serve().await;
    slow(&srv);
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let id = add(&h, vec![item(srv.url("/r.bin"), dir.path())]).await[0];
    wait_until(&h, "progress", |l| l[0].downloaded > 0).await;
    let r = h
        .call(Request::Remove {
            ids: Selection::Ids(vec![id]),
            delete_files: true,
        })
        .await;
    assert_eq!(count(r), 1);
    assert!(list(&h).await.is_empty(), "gone from the list at once");
    // Files go once the download has stopped.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while std::fs::read_dir(dir.path()).unwrap().count() > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "partial files left behind"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remove_finished_keeps_file_unless_asked() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let ids = add(
        &h,
        vec![
            item(srv.url("/k.bin"), dir.path()),
            item(srv.url("/d.bin"), dir.path()),
        ],
    )
    .await;
    wait_until(&h, "done", all_done).await;
    count(
        h.call(Request::Remove {
            ids: Selection::Ids(vec![ids[0]]),
            delete_files: false,
        })
        .await,
    );
    count(
        h.call(Request::Remove {
            ids: Selection::Ids(vec![ids[1]]),
            delete_files: true,
        })
        .await,
    );
    assert!(dir.path().join("k.bin").exists());
    assert!(!dir.path().join("d.bin").exists());
    assert!(list(&h).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failure_then_retry() {
    let srv = serve().await;
    srv.set(|c| {
        c.fail_status = 404;
        c.fail_count = 1;
    });
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let id = add(&h, vec![item(srv.url("/gone.bin"), dir.path())]).await[0];
    let l = wait_until(&h, "failed", |l| l[0].state == State::Failed).await;
    assert_eq!(l[0].error.as_deref(), Some("HTTP 404"));
    assert_eq!(
        count(
            h.call(Request::Resume {
                ids: Selection::Ids(vec![id])
            })
            .await
        ),
        1
    );
    let l = wait_until(&h, "done", all_done).await;
    assert_eq!(l[0].error, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_validates_and_skips_duplicates() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let url = srv.url("/dup.bin");
    add(&h, vec![item(url.clone(), dir.path())]).await;
    let r = h
        .call(Request::Add {
            items: vec![
                item(url.clone(), dir.path()),
                item("ftp://x/y".into(), dir.path()),
                item("nonsense".into(), dir.path()),
                item(srv.url("/rel.bin"), Path::new("relative/dir")),
            ],
            force: false,
            paused: false,
        })
        .await;
    let Response::Added { ids, skipped } = r else {
        panic!("{r:?}")
    };
    assert!(ids.is_empty());
    let reasons: Vec<_> = skipped.iter().map(|s| s.reason.as_str()).collect();
    assert!(
        reasons[0].contains("already in the list as #1"),
        "{reasons:?}"
    );
    assert!(reasons[1].contains("unsupported scheme"));
    assert!(reasons[2].contains("invalid URL"));
    assert!(reasons[3].contains("absolute"));

    let r = h
        .call(Request::Add {
            items: vec![item(url, dir.path())],
            force: true,
            paused: true,
        })
        .await;
    let Response::Added { ids, .. } = r else {
        panic!("{r:?}")
    };
    assert_eq!(ids, [2]);
    let l = list(&h).await;
    assert_eq!(state_of(&l, 2), State::Paused);

    let r = h
        .call(Request::Pause {
            ids: Selection::Ids(vec![99]),
        })
        .await;
    assert!(matches!(r, Response::Error { message } if message.contains("#99")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_removes_only_finished() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    add(&h, vec![item(srv.url("/c1.bin"), dir.path())]).await;
    wait_until(&h, "done", all_done).await;
    h.call(Request::Add {
        items: vec![item(srv.url("/c2.bin"), dir.path())],
        force: false,
        paused: true,
    })
    .await;
    assert_eq!(count(h.call(Request::Clean).await), 1);
    let l = list(&h).await;
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].state, State::Paused);
    assert!(dir.path().join("c1.bin").exists(), "clean keeps files");
}

/// The daemon stops mid-download (graceful shutdown); a new one continues where it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continues_after_restart() {
    let srv = serve().await;
    slow(&srv);
    // Slower still, so that it cannot finish before it is stopped, even on a busy machine.
    srv.set(|c| c.chunk_delay = Duration::from_millis(50));
    let dir = tempfile::tempdir().unwrap();
    let list_file = dir.path().join("state/downloads.json");
    let dl = dir.path().join("dl");

    let (h, task) = start(Store::open(&list_file).unwrap());
    add(&h, vec![item(srv.url("/big.iso"), &dl)]).await;
    wait_until(&h, "progress", |l| {
        l[0].downloaded > 1024 * 1024 && l[0].file_name.is_some()
    })
    .await;
    assert!(matches!(h.call(Request::Shutdown).await, Response::Ok));
    task.await.unwrap();

    let stored = Store::open(&list_file).unwrap().list();
    assert_eq!(
        stored[0].state,
        State::Queued,
        "interrupted download is queued again"
    );
    assert_eq!(stored[0].file_name.as_deref(), Some("big.iso"));

    srv.set(|c| c.chunk_delay = Duration::from_millis(2));
    let before = srv.log().len();
    let (h, _) = start(Store::open(&list_file).unwrap());
    wait_until(&h, "done", all_done).await;
    assert!(std::fs::read(dl.join("big.iso")).unwrap() == srv.expected());
    let after = &srv.log()[before..];
    assert!(
        after.iter().all(|l| range_start(l) != Some(0)),
        "resumed, not restarted: {after:?}"
    );
}

/// The daemon is killed mid-download: the download comes back paused, and Resume continues it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pauses_downloads_cut_off_by_a_crash() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let list_file = dir.path().join("state/downloads.json");
    let dl = dir.path().join("dl");

    // What a killed daemon leaves behind: one download marked running, one still queued.
    let mut store = Store::open(&list_file).unwrap();
    let running = store
        .insert(&item(srv.url("/cut.iso"), &dl), &dl, State::Running)
        .unwrap();
    store
        .insert(&item(srv.url("/waiting.iso"), &dl), &dl, State::Queued)
        .unwrap();
    drop(store);

    let (h, _) = start(Store::open(&list_file).unwrap());
    let l = wait_until(&h, "queued one done", |l| l[1].state == State::Done).await;
    assert_eq!(l[0].state, State::Paused, "not restarted by itself");
    assert_eq!(
        Store::open(&list_file).unwrap().get(running).unwrap().state,
        State::Paused
    );

    assert!(matches!(
        h.call(Request::Resume {
            ids: Selection::Ids(vec![running])
        })
        .await,
        Response::Count { count: 1 }
    ));
    wait_until(&h, "done", all_done).await;
    assert!(std::fs::read(dl.join("cut.iso")).unwrap() == srv.expected());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_roundtrip() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("rget.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (h, _) = start(Store::in_memory());
    let stop = tokio_util::sync::CancellationToken::new();
    tokio::spawn(rget_core::ipc::serve(listener, h.clone(), stop.clone()));

    let mut c = Client::connect(&sock).await.unwrap();
    assert!(matches!(
        c.call(&Request::Ping).await.unwrap(),
        Response::Pong { protocol: 1, .. }
    ));
    let add = Request::Add {
        items: vec![item(srv.url("/s.bin"), dir.path())],
        force: false,
        paused: false,
    };
    assert!(matches!(
        c.call(&add).await.unwrap(),
        Response::Added { .. }
    ));
    wait_until(&h, "done", all_done).await;
    let Response::Download { download } = c.call(&Request::Get { id: 1 }).await.unwrap() else {
        panic!()
    };
    assert_eq!(download.state, State::Done);
    stop.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_finished_and_failed_downloads() {
    use rget_core::manager::Event;
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (h, _) = manager::start(Store::in_memory(), fast(), Some(tx)).unwrap();

    add(&h, vec![item(srv.url("/ok.bin"), dir.path())]).await;
    match tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap()
    {
        Event::Finished {
            name, path, size, ..
        } => {
            assert_eq!(name, "ok.bin");
            assert_eq!(path, dir.path().join("ok.bin"));
            assert_eq!(size, srv.expected().len() as u64);
        }
        e => panic!("{e:?}"),
    }

    srv.set(|c| {
        c.fail_status = 404;
        c.fail_count = 1;
    });
    add(&h, vec![item(srv.url("/missing.bin"), dir.path())]).await;
    match tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap()
    {
        Event::Failed { name, error, .. } => {
            assert_eq!((name.as_str(), error.as_str()), ("missing.bin", "HTTP 404"))
        }
        e => panic!("{e:?}"),
    }

    // Switched off: silence.
    h.call(Request::SetConfig {
        key: "notifications".into(),
        value: "off".into(),
    })
    .await;
    add(&h, vec![item(srv.url("/quiet.bin"), dir.path())]).await;
    wait_until(&h, "done", |l| {
        l.iter().filter(|d| d.state == State::Done).count() == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(rx.try_recv().is_err());
}

/// Removing a download with its files must not touch those of another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_files_spares_other_downloads() {
    let srv = serve().await;
    slow(&srv);
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    h.call(Request::SetConfig {
        key: "max-active".into(),
        value: "1".into(),
    })
    .await;
    let named = |path: &str| {
        let mut i = item(srv.url(path), dir.path());
        i.file_name = Some("same.bin".into());
        i
    };
    let ids = add(&h, vec![named("/a.bin"), named("/b.bin")]).await;
    wait_until(&h, "progress", |l| l[0].downloaded > 0).await;
    let remove = |id| Request::Remove {
        ids: Selection::Ids(vec![id]),
        delete_files: true,
    };
    assert_eq!(count(h.call(remove(ids[1])).await), 1);
    assert!(dir.path().join("same.bin.part").exists());
    wait_until(&h, "done", all_done).await;
    assert!(std::fs::read(dir.path().join("same.bin")).unwrap() == srv.expected());
}

/// While the list cannot be saved (full disk), downloads still run and nothing gets stuck.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn works_while_the_list_cannot_be_saved() {
    let srv = serve().await;
    let dir = tempfile::tempdir().unwrap();
    let list_file = dir.path().join("state/downloads.json");
    let dl = dir.path().join("dl");
    let (h, _) = start(Store::open(&list_file).unwrap());
    let r = h
        .call(Request::Add {
            items: vec![item(srv.url("/x.bin"), &dl)],
            force: false,
            paused: true,
        })
        .await;
    assert!(matches!(r, Response::Added { .. }));

    // A folder in place of the temporary file: saving fails.
    let block = list_file.with_extension("json.tmp");
    std::fs::create_dir(&block).unwrap();
    let r = h
        .call(Request::Resume {
            ids: Selection::All,
        })
        .await;
    assert!(matches!(r, Response::Error { .. }), "says so: {r:?}");
    wait_until(&h, "done", all_done).await;

    std::fs::remove_dir(&block).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while Store::open(&list_file).unwrap().list()[0].state != State::Done {
        assert!(tokio::time::Instant::now() < deadline, "never saved");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skips_urls_given_twice() {
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    let one = item("http://127.0.0.1:1/x".into(), dir.path());
    let r = h
        .call(Request::Add {
            items: vec![one.clone(), one],
            force: false,
            paused: true,
        })
        .await;
    let Response::Added { ids, skipped } = r else {
        panic!("{r:?}")
    };
    assert_eq!((ids.len(), skipped.len()), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_alone_does_not_save_the_list_all_the_time() {
    use std::os::unix::fs::MetadataExt;
    let srv = serve().await;
    slow(&srv);
    srv.set(|c| c.chunk_delay = Duration::from_millis(50));
    let dir = tempfile::tempdir().unwrap();
    let list_file = dir.path().join("state/downloads.json");
    let (h, _) = start(Store::open(&list_file).unwrap());
    add(&h, vec![item(srv.url("/x.bin"), &dir.path().join("dl"))]).await;
    wait_until(&h, "running", |l| l[0].downloaded > 0).await;

    let stamp = || {
        let m = std::fs::metadata(&list_file).unwrap();
        (m.ino(), m.mtime(), m.mtime_nsec())
    };
    let (mut last, mut saves) = (stamp(), 0);
    for _ in 0..125 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let now = stamp();
        saves += usize::from(now != last);
        last = now;
    }
    assert_eq!(state_of(&list(&h).await, 1), State::Running);
    assert!(saves <= 1, "{saves} saves in 2.5 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_that_cannot_be_saved_leaves_it_paused() {
    let srv = serve().await;
    slow(&srv);
    let dir = tempfile::tempdir().unwrap();
    let list_file = dir.path().join("state/downloads.json");
    let (h, _) = start(Store::open(&list_file).unwrap());
    add(&h, vec![item(srv.url("/x.bin"), &dir.path().join("dl"))]).await;
    wait_until(&h, "running", |l| l[0].downloaded > 0).await;

    let block = list_file.with_extension("json.tmp");
    std::fs::create_dir(&block).unwrap();
    h.call(Request::Remove {
        ids: Selection::All,
        delete_files: true,
    })
    .await;
    wait_until(&h, "paused", |l| {
        l.first().is_some_and(|d| d.state == State::Paused)
    })
    .await;
    std::fs::remove_dir(&block).unwrap();

    let r = h
        .call(Request::Resume {
            ids: Selection::All,
        })
        .await;
    assert_eq!(count(r), 1);
    wait_until(&h, "done", all_done).await;
}

/// A paused download is listed as paused at once, while its task is still stopping. Pause and
/// Resume must count in that moment too: the last one wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_right_after_pause_is_not_lost() {
    let srv = serve().await;
    slow(&srv);
    let dir = tempfile::tempdir().unwrap();
    let (h, _) = start(Store::in_memory());
    add(&h, vec![item(srv.url("/x.bin"), dir.path())]).await;
    let pause = || Request::Pause {
        ids: Selection::All,
    };
    let resume = || Request::Resume {
        ids: Selection::All,
    };

    wait_until(&h, "progress", |l| l[0].downloaded > 0).await;
    assert_eq!(count(h.call(pause()).await), 1);
    assert_eq!(count(h.call(resume()).await), 1, "resumed");
    assert_ne!(state_of(&list(&h).await, 1), State::Paused);
    assert_eq!(count(h.call(pause()).await), 1, "paused again");
    wait_until(&h, "stopped", |l| l[0].connections == 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state_of(&list(&h).await, 1), State::Paused, "stays paused");

    assert_eq!(count(h.call(resume()).await), 1);
    wait_until(&h, "running", |l| {
        l[0].state == State::Running && l[0].connections > 0
    })
    .await;
    assert_eq!(count(h.call(pause()).await), 1);
    assert_eq!(count(h.call(resume()).await), 1);
    wait_until(&h, "done", all_done).await;
    assert!(std::fs::read(dir.path().join("x.bin")).unwrap() == srv.expected());
}

/// The daemon exits right after shutting down: answers still being sent must arrive whole.
#[test]
fn stopping_sends_the_answers_still_due() {
    use rget_core::ipc::{read_msg, write_msg};
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("rget.sock");
    let runtime = || tokio::runtime::Runtime::new().unwrap();
    // The daemon's own runtime is dropped at the end, like when the process exits.
    let (client_rt, daemon_rt) = (runtime(), runtime());
    let mut answer = None;
    daemon_rt.block_on(async {
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (h, manager) = start(Store::in_memory());
        // A list of over 1 MB: more than the socket holds, so sending waits for the client.
        let long = "x".repeat(4096);
        let items = (0..300)
            .map(|i| item(format!("http://127.0.0.1:1/{i}/{long}"), dir.path()))
            .collect();
        h.call(Request::Add {
            items,
            force: false,
            paused: true,
        })
        .await;
        let stop = tokio_util::sync::CancellationToken::new();
        let server = tokio::spawn(rget_core::ipc::serve(listener, h.clone(), stop.clone()));

        let mut stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        write_msg(&mut stream, &Request::List).await.unwrap();
        stream.readable().await.unwrap(); // the answer is on its way
        let stream = stream.into_std().unwrap();
        answer = Some(client_rt.spawn(async move {
            let mut stream = tokio::net::UnixStream::from_std(stream).unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            read_msg::<_, Response>(&mut stream).await
        }));

        assert!(matches!(h.call(Request::Shutdown).await, Response::Ok));
        manager.await.unwrap();
        stop.cancel();
        server.await.unwrap();
    });
    daemon_rt.shutdown_background();
    match client_rt.block_on(answer.unwrap()).unwrap() {
        Ok(Some(Response::List { downloads })) => assert_eq!(downloads.len(), 300),
        r => panic!("cut off: {:?}", r.map(|_| ())),
    }
}
