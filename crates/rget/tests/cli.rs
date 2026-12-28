//! End-to-end: the real `rget` binary, its auto-started daemon and the CLI commands,
//! isolated in temporary folders and talking to a local test server.

#[path = "../../rget-core/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use common::*;

struct Env {
    _tmp: tempfile::TempDir,
    data: PathBuf,
    runtime: PathBuf,
    dl: PathBuf,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let (data, runtime, dl) = (
            tmp.path().join("data"),
            tmp.path().join("run"),
            tmp.path().join("dl"),
        );
        Env {
            _tmp: tmp,
            data,
            runtime,
            dl,
        }
    }

    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_rget"));
        c.args(args)
            .env("RGET_DATA_DIR", &self.data)
            .env("RGET_RUNTIME_DIR", &self.runtime)
            .env_remove("RGET_LOG")
            // Keep test daemons away from the real desktop: no notifications pop up.
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/nonexistent/rget-test-bus",
            )
            // And away from your real autostart folder.
            .env("XDG_CONFIG_HOME", self.data.join("config"));
        c
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut c = tokio::process::Command::from(self.command(args));
        let out = c.output().await.unwrap();
        if !out.status.success() {
            eprintln!(
                "rget {args:?} failed:\n{}{}",
                stdout(&out),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        out
    }

    async fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args).await;
        assert!(out.status.success(), "rget {args:?} failed");
        stdout(&out)
    }

    async fn list(&self) -> Vec<serde_json::Value> {
        serde_json::from_str(&self.ok(&["ls", "--json"]).await).unwrap()
    }

    async fn wait(
        &self,
        what: &str,
        cond: impl Fn(&[serde_json::Value]) -> bool,
    ) -> Vec<serde_json::Value> {
        for _ in 0..200 {
            let l = self.list().await;
            if cond(&l) {
                return l;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {what}: {:#?}", self.list().await);
    }
}

/// Started without the session's environment, e.g. by cron.
#[tokio::test]
async fn only_one_daemon_per_list() {
    let env = Env::new();
    env.ok(&["add", "--paused", "http://127.0.0.1:9/a"]).await;
    let mut second = env.command(&["daemon"]);
    second.env("RGET_RUNTIME_DIR", env.data.join("other-run"));
    let mut second = tokio::process::Command::from(second);
    let out = tokio::time::timeout(Duration::from_secs(10), second.kill_on_drop(true).output());
    let out = out.await.expect("it must not keep running").unwrap();
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(error.contains("same download list"), "{error}");
}

/// `rget shutdown` returns a little before the old daemon has released its lock.
#[tokio::test]
async fn a_new_daemon_waits_for_a_stopping_one() {
    use std::os::unix::fs::DirBuilderExt;
    let env = Env::new();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&env.runtime)
        .unwrap();
    let lock = std::fs::File::create(env.runtime.join("rget.lock")).unwrap();
    lock.lock().unwrap();
    let release = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(lock);
    };
    let (list, ()) = tokio::join!(env.list(), release);
    assert!(list.is_empty());
}

#[tokio::test]
async fn odd_folders_and_early_readers_do_not_crash_it() {
    use std::os::unix::ffi::OsStrExt;
    let env = Env::new();
    let mut add = env.command(&["add", "http://127.0.0.1:9/a", "-d"]);
    add.arg(std::ffi::OsStr::from_bytes(b"/tmp/\xff"));
    let out = add.output().unwrap();
    let error = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{error}");
    assert!(error.contains("not valid UTF-8"), "{error}");

    env.ok(&["config"]).await;
    for args in [&["ls"][..], &["completions", "bash"], &["config"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = env.command(args).stdout(writer).output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}

impl Drop for Env {
    /// Never leave a daemon behind, even when a test fails.
    fn drop(&mut self) {
        let _ = self.command(&["shutdown"]).output();
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn states(l: &[serde_json::Value]) -> Vec<&str> {
    l.iter().map(|d| d["state"].as_str().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_cli_workflow() {
    let srv = serve().await;
    let env = Env::new();
    let dl = env.dl.to_str().unwrap();

    // Settings first: this also starts the daemon.
    env.ok(&["config", "max-active", "1"]).await;
    assert_eq!(env.ok(&["config", "max-active"]).await.trim(), "1");
    assert!(env.ok(&["config"]).await.contains("download-dir"));
    assert!(
        !env.run(&["config", "max-active", "0"])
            .await
            .status
            .success()
    );

    // One quick download.
    let out = env.ok(&["add", &srv.url("/one.bin"), "-d", dl]).await;
    assert!(out.starts_with("added #1"), "{out}");
    env.wait("done", |l| states(l) == ["done"]).await;
    assert!(std::fs::read(env.dl.join("one.bin")).unwrap() == srv.expected());
    let info = env.ok(&["info", "1"]).await;
    assert!(
        info.contains("one.bin") && !info.contains("sha256"),
        "no checksum given: no hash computed\n{info}"
    );
    assert!(env.ok(&["ls"]).await.contains("one.bin"));

    // Duplicates are refused unless forced.
    let dup = env.run(&["add", &srv.url("/one.bin"), "-d", dl]).await;
    assert!(!dup.status.success());
    assert!(String::from_utf8_lossy(&dup.stderr).contains("already in the list as #1"));

    // A slow download: pause, resume, finish.
    srv.set(|c| {
        c.size = 6 * 1024 * 1024;
        c.chunk_delay = Duration::from_millis(3);
    });
    env.ok(&["add", &srv.url("/slow.bin"), "-d", dl, "-c", "2"])
        .await;
    env.wait("progress", |l| {
        l[1]["downloaded"].as_u64().unwrap() > 256 * 1024
    })
    .await;
    assert_eq!(env.ok(&["pause", "2"]).await.trim(), "paused 1");
    env.wait("paused", |l| l[1]["state"] == "paused").await;
    env.ok(&["resume", "--all"]).await;
    env.wait("done", |l| states(l) == ["done", "done"]).await;
    assert!(std::fs::read(env.dl.join("slow.bin")).unwrap() == srv.expected());

    // rm keeps files; rm --delete-files deletes them; clean only touches finished ones.
    env.ok(&["rm", "1"]).await;
    assert!(env.dl.join("one.bin").exists());
    env.ok(&["rm", "2", "--delete-files"]).await;
    assert!(!env.dl.join("slow.bin").exists());
    env.ok(&["add", &srv.url("/later.bin"), "-d", dl, "--paused"])
        .await;
    env.ok(&["clean"]).await;
    assert_eq!(states(&env.list().await), ["paused"]);

    // Unknown ids are errors.
    assert!(!env.run(&["pause", "42"]).await.status.success());

    assert!(env.ok(&["shutdown"]).await.contains("stopped"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !env.runtime.join("rget.sock").exists(),
        "socket removed on exit"
    );
    assert!(env.ok(&["shutdown"]).await.contains("not running"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_survive_daemon_restart() {
    let srv = serve().await;
    srv.set(|c| {
        c.size = 6 * 1024 * 1024;
        c.chunk_delay = Duration::from_millis(3);
    });
    let env = Env::new();
    env.ok(&["add", &srv.url("/r.iso"), "-d", env.dl.to_str().unwrap()])
        .await;
    env.wait("progress", |l| {
        l[0]["downloaded"].as_u64().unwrap() > 1024 * 1024
    })
    .await;
    env.ok(&["shutdown"]).await;

    // Any command brings the daemon back, and the download continues.
    env.wait("done", |l| states(l) == ["done"]).await;
    assert!(std::fs::read(env.dl.join("r.iso")).unwrap() == srv.expected());
    assert!(list_file(&env.data).exists());
}

fn list_file(data: &Path) -> PathBuf {
    data.join("downloads.json")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_add_from_file_and_stdin() {
    let srv = serve().await;
    let env = Env::new();
    let dl = env.dl.to_str().unwrap();
    std::fs::create_dir_all(&env.dl).unwrap();
    let list = env.dl.join("urls.txt");
    std::fs::write(
        &list,
        format!(
            "# my downloads\nfirst: {}, second: <{}>\n{}\nnot a url\n{}\n",
            srv.url("/a.iso"),
            srv.url("/b.zip"),
            srv.url("/c.iso"),
            srv.url("/a.iso"),
        ),
    )
    .unwrap();

    // From a file, only .iso, no questions asked (stdin is not a terminal here anyway).
    let out = env
        .ok(&[
            "add",
            "-i",
            list.to_str().unwrap(),
            "--filter",
            ".ISO",
            "-d",
            dl,
        ])
        .await;
    assert_eq!(out.lines().count(), 2, "{out}");
    let urls: Vec<String> = env
        .list()
        .await
        .iter()
        .map(|d| d["url"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(urls, [srv.url("/a.iso"), srv.url("/c.iso")]);

    // From standard input; the already-added a.iso is skipped.
    let mut cmd = tokio::process::Command::from(env.command(&["add", "-i", "-", "-d", dl]));
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    use tokio::io::AsyncWriteExt;
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(std::fs::read(&list).unwrap().as_slice())
        .await
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already in the list"));
    assert_eq!(env.list().await.len(), 3, "b.zip added");
    env.wait("done", |l| states(l) == ["done", "done", "done"])
        .await;

    // Nothing usable in the input is an error.
    std::fs::write(&list, "nothing here\n").unwrap();
    assert!(
        !env.run(&["add", "-i", list.to_str().unwrap()])
            .await
            .status
            .success()
    );
}

#[tokio::test]
async fn autostart_and_tray_settings() {
    let env = Env::new();
    let entry = env.data.join("config/autostart/rget.desktop");
    assert_eq!(env.ok(&["config", "autostart"]).await.trim(), "off");
    assert_eq!(env.ok(&["config", "autostart", "on"]).await.trim(), "on");
    let text = std::fs::read_to_string(&entry).unwrap();
    assert!(
        text.contains(&format!("Exec={} daemon", env!("CARGO_BIN_EXE_rget"))),
        "{text}"
    );
    assert!(env.ok(&["config"]).await.contains("autostart  on"));
    env.ok(&["config", "autostart", "off"]).await;
    assert!(!entry.exists());
    assert!(
        !env.run(&["config", "autostart", "maybe"])
            .await
            .status
            .success()
    );

    assert_eq!(env.ok(&["config", "tray"]).await.trim(), "on");
    assert_eq!(env.ok(&["config", "tray", "off"]).await.trim(), "off");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_shows_verified_checksum() {
    let srv = serve().await;
    let env = Env::new();
    let dl = env.dl.to_str().unwrap();
    // With a checksum the file is verified, and info says so.
    use sha2::Digest;
    let good = hex::encode(sha2::Sha256::digest(srv.expected()));
    let checksum = format!("sha256={good}");
    env.ok(&[
        "add",
        &srv.url("/checked.bin"),
        "-d",
        dl,
        "--checksum",
        &checksum,
    ])
    .await;
    env.wait("done", |l| states(l) == ["done"]).await;
    let info = env.ok(&["info", "1"]).await;
    assert!(info.contains(&format!("{checksum} (verified)")), "{info}");
}

#[tokio::test]
async fn completions() {
    let env = Env::new();
    for shell in ["bash", "zsh", "fish"] {
        assert!(env.ok(&["completions", shell]).await.contains("rget"));
    }
}

#[tokio::test]
async fn only_one_daemon() {
    let env = Env::new();
    env.ok(&["config"]).await; // starts one
    let second = env.run(&["daemon"]).await;
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));
}
