use std::path::Path;
use std::process::Command;
use std::time::Instant;

use prometheus_checkpoint::{GitCheckpoints, NoopCheckpoints};
use prometheus_protocol::{CheckpointBackend, CheckpointId};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn write(p: &Path, content: &str) {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(p, content).unwrap();
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

/// A repo with one commit, a staged change, a stash entry and an ignored file.
fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    git(p, &["init", "-q", "-b", "main"]);
    write(&p.join(".gitignore"), "*.log\nbuild/\n");
    write(&p.join("src/a.txt"), "alpha\n");
    write(&p.join("src/b.txt"), "beta\n");
    write(&p.join("README.md"), "readme\n");
    git(p, &["add", "-A"]);
    git(p, &["commit", "-qm", "init"]);
    write(&p.join("README.md"), "stash me\n");
    git(p, &["stash", "-q"]);
    write(&p.join("src/a.txt"), "alpha staged\n");
    git(p, &["add", "src/a.txt"]);
    write(&p.join("keep.log"), "ignored\n");
    write(&p.join("build/out.bin"), "ignored build\n");
    d
}

struct UserState {
    index: Vec<u8>,
    status: String,
    head: String,
    branches: String,
    stash: String,
}

fn user_state(p: &Path) -> UserState {
    UserState {
        index: std::fs::read(p.join(".git/index")).unwrap(),
        status: git(p, &["status", "--porcelain=v1", "--untracked-files=all"]),
        head: git(p, &["rev-parse", "HEAD"]),
        branches: git(p, &["for-each-ref", "refs/heads"]),
        stash: git(p, &["stash", "list"]),
    }
}

#[tokio::test]
async fn snapshot_and_restore_in_git_repo_leaves_user_state_alone() {
    let d = repo();
    let p = d.path();
    let ck = GitCheckpoints::new(p);
    ck.begin_task("t1").await.unwrap();
    assert_eq!(ck.is_shadow().await, Some(false));
    write(&p.join("untracked.txt"), "untracked\n");
    let before = user_state(p);

    let id = ck.snapshot("c1-s1").await.unwrap();
    // Mutate: modify tracked, delete tracked, add untracked in a new dir,
    // delete untracked, touch ignored files.
    write(&p.join("src/a.txt"), "changed\n");
    std::fs::remove_file(p.join("src/b.txt")).unwrap();
    write(&p.join("new/deep/file.txt"), "new\n");
    std::fs::remove_file(p.join("untracked.txt")).unwrap();
    write(&p.join("keep.log"), "ignored changed\n");
    write(&p.join("build/new.bin"), "new ignored\n");

    let sum = ck.restore(&id).await.unwrap();
    assert_eq!(read(&p.join("src/a.txt")), "alpha staged\n");
    assert_eq!(read(&p.join("src/b.txt")), "beta\n");
    assert_eq!(read(&p.join("untracked.txt")), "untracked\n");
    assert!(
        !p.join("new").exists(),
        "new dir and its emptied parents are removed"
    );
    // Ignored files are never touched by a restore.
    assert_eq!(read(&p.join("keep.log")), "ignored changed\n");
    assert!(p.join("build/new.bin").exists());
    assert_eq!(sum.files_restored, 3);
    assert_eq!(sum.files_removed, 1);

    let after = user_state(p);
    assert!(before.index == after.index, "user index modified");
    assert_eq!(before.status, after.status);
    assert_eq!(before.head, after.head);
    assert_eq!(before.branches, after.branches);
    assert_eq!(before.stash, after.stash);

    let refs = git(
        p,
        &["for-each-ref", "--format=%(refname)", "refs/prometheus/"],
    );
    assert_eq!(refs.trim(), "refs/prometheus/t1/c1-s1");
    ck.end_task().await.unwrap();
    assert_eq!(git(p, &["for-each-ref", "refs/prometheus/"]).trim(), "");
    assert!(user_state(p).index == before.index);
}

#[tokio::test]
async fn restores_earlier_of_several_checkpoints_and_reports_nothing_when_clean() {
    let d = repo();
    let p = d.path();
    let ck = GitCheckpoints::new(p);
    ck.begin_task("multi").await.unwrap();
    let c0 = ck.snapshot("c1-s1").await.unwrap();
    write(&p.join("src/a.txt"), "one\n");
    let c1 = ck.snapshot("c1-s2").await.unwrap();
    write(&p.join("src/a.txt"), "two\n");
    write(&p.join("x.txt"), "x\n");
    assert_eq!(ck.restore(&c1).await.unwrap().files_restored, 1);
    assert_eq!(read(&p.join("src/a.txt")), "one\n");
    assert!(!p.join("x.txt").exists());
    ck.restore(&c0).await.unwrap();
    assert_eq!(read(&p.join("src/a.txt")), "alpha staged\n");
    let again = ck.restore(&c0).await.unwrap();
    assert_eq!((again.files_restored, again.files_removed), (0, 0));
    // Same tree twice reuses the commit.
    let c2 = ck.snapshot("c2-s1").await.unwrap();
    assert_ne!(c2, c1);
    assert_eq!(ck.snapshot("c2-s2").await.unwrap(), c2);
    assert!(ck.restore(&CheckpointId("deadbeef".into())).await.is_err());
    ck.end_task().await.unwrap();
}

#[tokio::test]
async fn restore_is_byte_exact_despite_crlf_settings_and_attributes() {
    let d = repo();
    let p = d.path();
    git(p, &["config", "core.autocrlf", "true"]);
    write(&p.join(".gitattributes"), "* text=auto eol=lf\n");
    std::fs::write(p.join("crlf.txt"), b"a\r\nb\r\n").unwrap();
    std::fs::write(p.join("mixed.txt"), b"a\nb\r\nc").unwrap();
    let ck = GitCheckpoints::new(p);
    ck.begin_task("eol").await.unwrap();
    let id = ck.snapshot("c1-s1").await.unwrap();
    std::fs::write(p.join("crlf.txt"), b"z\n").unwrap();
    std::fs::write(p.join("mixed.txt"), b"z\n").unwrap();
    ck.restore(&id).await.unwrap();
    assert_eq!(std::fs::read(p.join("crlf.txt")).unwrap(), b"a\r\nb\r\n");
    assert_eq!(std::fs::read(p.join("mixed.txt")).unwrap(), b"a\nb\r\nc");
    ck.end_task().await.unwrap();
}

#[tokio::test]
async fn file_and_directory_swaps_restore() {
    let d = repo();
    let p = d.path();
    let ck = GitCheckpoints::new(p);
    ck.begin_task("swap").await.unwrap();
    write(&p.join("thing"), "a file\n");
    let id = ck.snapshot("c1-s1").await.unwrap();
    std::fs::remove_file(p.join("thing")).unwrap();
    write(&p.join("thing/inner.txt"), "now a dir\n");
    std::fs::remove_dir_all(p.join("src")).unwrap();
    write(&p.join("src"), "src is a file now\n");
    ck.restore(&id).await.unwrap();
    assert_eq!(read(&p.join("thing")), "a file\n");
    assert_eq!(read(&p.join("src/b.txt")), "beta\n");
    ck.end_task().await.unwrap();
}

#[tokio::test]
async fn unicode_and_spaces_in_paths() {
    let d = repo();
    let p = d.path().join("dir with space ü");
    std::fs::create_dir_all(&p).unwrap();
    // A workspace that is a subdirectory of the repo: only it is checkpointed.
    let ck = GitCheckpoints::new(&p);
    ck.begin_task("sub").await.unwrap();
    write(&p.join("naïve file.txt"), "one\n");
    let id = ck.snapshot("c1-s1").await.unwrap();
    write(&p.join("naïve file.txt"), "two\n");
    write(&p.join("日本.txt"), "new\n");
    write(&d.path().join("outside.txt"), "outside the workspace\n");
    ck.restore(&id).await.unwrap();
    assert_eq!(read(&p.join("naïve file.txt")), "one\n");
    assert!(!p.join("日本.txt").exists());
    assert!(
        d.path().join("outside.txt").exists(),
        "files outside the workspace are untouched"
    );
    ck.end_task().await.unwrap();
}

#[tokio::test]
async fn non_git_workspace_uses_a_shadow_repo() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    write(&p.join("main.py"), "print(1)\n");
    write(&p.join("node_modules/dep/index.js"), "dep\n");
    write(&p.join(".prometheus/logs/c1-s1.log"), "log\n");
    let ck = GitCheckpoints::new(p);
    ck.begin_task("shadow").await.unwrap();
    assert_eq!(ck.is_shadow().await, Some(true));
    let git_dir = ck.git_dir().await.unwrap();
    assert!(!git_dir.starts_with(p));
    let id = ck.snapshot("c1-s1").await.unwrap();
    write(&p.join("main.py"), "print(2)\n");
    write(&p.join("extra/x.py"), "x\n");
    write(&p.join("node_modules/dep/index.js"), "dep changed\n");
    write(&p.join(".prometheus/logs/c1-s2.log"), "later log\n");
    let sum = ck.restore(&id).await.unwrap();
    assert_eq!((sum.files_restored, sum.files_removed), (1, 1));
    assert_eq!(read(&p.join("main.py")), "print(1)\n");
    assert!(!p.join("extra").exists());
    assert_eq!(read(&p.join("node_modules/dep/index.js")), "dep changed\n");
    assert!(
        p.join(".prometheus/logs/c1-s2.log").exists(),
        "logs survive restores"
    );
    assert!(!p.join(".git").exists());
    ck.end_task().await.unwrap();
    assert!(!git_dir.exists(), "shadow repo removed at task end");
}

#[tokio::test]
async fn snapshot_without_begin_task_starts_a_session() {
    let d = tempfile::tempdir().unwrap();
    write(&d.path().join("a"), "a\n");
    let ck = GitCheckpoints::new(d.path());
    let id = ck.snapshot("c1-s1").await.unwrap();
    write(&d.path().join("a"), "b\n");
    ck.restore(&id).await.unwrap();
    assert_eq!(read(&d.path().join("a")), "a\n");
    assert!(ck.task_id().await.unwrap().starts_with("auto-"));
    ck.end_task().await.unwrap();
}

#[tokio::test]
async fn noop_backend() {
    let ck = NoopCheckpoints::new();
    ck.begin_task("t").await.unwrap();
    let id = ck.snapshot("c1-s1").await.unwrap();
    assert!(id.0.ends_with("c1-s1"));
    assert_eq!(ck.restore(&id).await.unwrap().files_restored, 0);
    ck.end_task().await.unwrap();
}

/// Prints typical timings; run with `--nocapture` to see them.
#[tokio::test]
async fn timing_report() {
    for (label, files) in [
        ("small (200 files)", 200usize),
        ("medium (3000 files)", 3000),
    ] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        git(p, &["init", "-q"]);
        for i in 0..files {
            let body: String = (0..40).map(|l| format!("line {l} of file {i}\n")).collect();
            write(&p.join(format!("src/m{}/f{i}.rs", i % 30)), &body);
        }
        git(p, &["add", "-A"]);
        git(p, &["commit", "-qm", "init"]);
        let ck = GitCheckpoints::new(p);
        let t = Instant::now();
        ck.begin_task("timing").await.unwrap();
        let begin = t.elapsed();
        let mut snaps = Vec::new();
        let mut last = None;
        for i in 0..5 {
            write(&p.join(format!("src/m0/f{i}.rs")), "edited\n");
            // A step runs between checkpoints; the previous snapshot's
            // background ref write finishes meanwhile.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            let t = Instant::now();
            last = Some(ck.snapshot(&format!("c1-s{i}")).await.unwrap());
            snaps.push(t.elapsed());
        }
        write(&p.join("src/m1/f1.rs"), "edited again\n");
        let t = Instant::now();
        ck.restore(last.as_ref().unwrap()).await.unwrap();
        let restore = t.elapsed();
        ck.end_task().await.unwrap();
        snaps.sort();
        eprintln!(
            "checkpoint timing {label}: begin_task {:?}, snapshot median {:?} (min {:?}, max {:?}), restore {:?}",
            begin,
            snaps[snaps.len() / 2],
            snaps[0],
            snaps[snaps.len() - 1],
            restore
        );
    }
}

/// The session log is open for appending while a chain runs; a restore must
/// leave it, and everything written to it afterwards, in place.
#[tokio::test]
async fn restore_keeps_an_open_session_log() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    let log_path = ws.join(".prometheus/sessions/s.jsonl");
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .unwrap();
    writeln!(log, "header").unwrap();
    log.flush().unwrap();

    let cp = GitCheckpoints::new(ws);
    cp.begin_task("t").await.unwrap();
    let before = cp.snapshot("before").await.unwrap();
    writeln!(log, "after-snapshot").unwrap();
    log.flush().unwrap();
    write(&ws.join("index.html"), "<html>");
    cp.snapshot("after").await.unwrap();
    cp.restore(&before).await.unwrap();
    writeln!(log, "after-restore").unwrap();
    log.flush().unwrap();
    cp.end_task().await.unwrap();

    assert!(!ws.join("index.html").exists());
    assert_eq!(read(&log_path), "header\nafter-snapshot\nafter-restore\n");
}

/// A workspace that is a subdirectory of an enclosing git repository (here
/// with a space and glob characters in its name): the default excludes must
/// apply to the workspace's own `.prometheus/`, not only to one at the repo
/// top, or a restore rewrites the open session log.
#[tokio::test]
async fn restore_keeps_an_open_session_log_in_a_repo_subdirectory() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let top = tmp.path();
    git(top, &["init", "-q", "-b", "main"]);
    write(&top.join("README.md"), "top\n");
    git(top, &["add", "-A"]);
    git(top, &["commit", "-qm", "init"]);
    let ws = top.join("loop compare").join("run[1]");
    std::fs::create_dir_all(&ws).unwrap();

    let log_path = ws.join(".prometheus/sessions/s.jsonl");
    std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .unwrap();
    writeln!(log, "header").unwrap();
    log.flush().unwrap();
    write(&ws.join(".prometheus/logs/c1-s1.log"), "step output\n");

    let cp = GitCheckpoints::new(&ws);
    cp.begin_task("t").await.unwrap();
    assert_eq!(cp.is_shadow().await, Some(false));
    let before = cp.snapshot("before").await.unwrap();
    writeln!(log, "after-snapshot").unwrap();
    log.flush().unwrap();
    write(&ws.join("index.html"), "<html>");
    write(&ws.join(".prometheus/logs/c2-s1.log"), "more output\n");
    cp.snapshot("after").await.unwrap();
    let summary = cp.restore(&before).await.unwrap();
    writeln!(log, "after-restore").unwrap();
    log.flush().unwrap();
    cp.end_task().await.unwrap();

    assert!(!ws.join("index.html").exists());
    assert_eq!(summary.files_removed, 1, "{summary:?}");
    assert_eq!(summary.files_restored, 0, "{summary:?}");
    assert_eq!(read(&log_path), "header\nafter-snapshot\nafter-restore\n");
    assert!(ws.join(".prometheus/logs/c2-s1.log").exists());
}
