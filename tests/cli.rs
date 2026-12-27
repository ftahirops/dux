//! End-to-end tests of the `dux` binary: read-only commands on temporary
//! folders, their JSON shapes and exit codes (spec OUT-7: 0 ok, 1 error,
//! 2 usage, 3 refused for safety). Nothing here changes the host: cleanup
//! is only ever previewed with --dry-run on temporary files, and every walk
//! uses --fresh so the sentinel's snapshot is never read.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

const DUX: &str = env!("CARGO_BIN_EXE_dux");

/// A temporary folder removed on drop.
struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "dux-cli-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // The canonical path: what dux reports.
        Tmp(std::fs::canonicalize(&d).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn s(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A small tree: a project with build output, logs, a big file.
fn sample_tree() -> Tmp {
    let t = Tmp::new("tree");
    let p = t.path();
    std::fs::create_dir_all(p.join("app/target/debug")).unwrap();
    std::fs::write(p.join("app/Cargo.toml"), b"[package]\nname = \"app\"\n").unwrap();
    std::fs::write(p.join("app/target/debug/big.bin"), vec![1u8; 3 << 20]).unwrap();
    std::fs::create_dir_all(p.join("logs")).unwrap();
    std::fs::write(p.join("logs/app.log"), vec![b'x'; 200_000]).unwrap();
    std::fs::write(p.join("logs/app.log.1"), vec![b'y'; 300_000]).unwrap();
    std::fs::create_dir_all(p.join("data/deep/er")).unwrap();
    std::fs::write(p.join("data/deep/er/blob"), vec![2u8; 1 << 20]).unwrap();
    t
}

fn dux(args: &[&str]) -> Output {
    Command::new(DUX)
        .args(args)
        .stdin(Stdio::null())
        // Keep the run independent of the caller's terminal and config.
        .env_remove("DUX_WEB_TOKEN")
        .env("NO_COLOR", "1")
        .output()
        .expect("run dux")
}

fn code(o: &Output) -> i32 {
    o.status.code().expect("exited normally")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("not JSON ({e}): {}\n{}", stdout(o), stderr(o)))
}

#[track_caller]
fn ok(o: &Output) {
    assert_eq!(code(o), 0, "stdout:\n{}\nstderr:\n{}", stdout(o), stderr(o));
}

#[test]
fn version_and_help() {
    let o = dux(&["--version"]);
    ok(&o);
    let v = stdout(&o);
    assert!(
        v.starts_with(&format!("dux {}", env!("CARGO_PKG_VERSION"))),
        "{v}"
    );
    assert!(v.contains("source-sha256="), "{v}");
    let o = dux(&["--help"]);
    ok(&o);
    for cmd in [
        "analyze", "doctor", "where", "biggest", "logs", "docker", "fix", "web",
    ] {
        assert!(stdout(&o).contains(cmd), "{cmd} missing from --help");
    }
    for cmd in ["analyze", "doctor", "biggest", "cleaners", "rescan"] {
        let o = dux(&[cmd, "--help"]);
        ok(&o);
        assert!(stdout(&o).contains("Usage:"), "{cmd}");
    }
    // `help` documents the analyze exit codes.
    let o = dux(&["help", "analyze"]);
    ok(&o);
    assert!(stdout(&o).contains("advisory"), "{}", stdout(&o));
}

#[test]
fn usage_errors_exit_2() {
    for args in [
        &["--no-such-flag"][..],
        &["analyze", "--folders", "many"],
        &["fix", "--level", "9"],
        &["cleaners"],
        &["fix", "--explain", "x", "--apply-all"],
    ] {
        let o = dux(args);
        assert_eq!(code(&o), 2, "{args:?}: {}", stderr(&o));
    }
}

#[test]
fn a_word_that_is_neither_a_folder_nor_a_command_exits_1() {
    let o = dux(&["no-such-command-or-folder"]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("is not a folder or a dux command"));
}

#[test]
fn analyze_a_tree() {
    let t = sample_tree();
    let o = dux(&[
        "--fresh",
        "analyze",
        t.s(),
        "--folders",
        "50",
        "--threads",
        "2",
    ]);
    ok(&o);
    let v = json(&o);
    assert_eq!(v["schema"], "dux.analyze/1");
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["path"], t.s());
    for key in [
        "disks",
        "folders",
        "inode_folders",
        "files",
        "owners",
        "deleted_open",
        "space_users",
        "errors",
    ] {
        assert!(!v[key].is_null(), "{key} missing: {v}");
    }
    let folders: Vec<&str> = v["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    let want = format!("{}/data/deep/er", t.s());
    assert!(folders.contains(&want.as_str()), "{folders:?}");
}

#[test]
fn analyze_normalises_the_path() {
    let t = sample_tree();
    let link = Tmp::new("link");
    let l = link.path().join("to-tree");
    std::os::unix::fs::symlink(t.path(), &l).unwrap();
    for form in [
        format!("{}/", t.s()),
        format!("{}/data/..", t.s()),
        l.to_str().unwrap().to_string(),
    ] {
        let o = dux(&["--fresh", "analyze", &form, "--folders", "5"]);
        ok(&o);
        assert_eq!(json(&o)["path"], t.s(), "{form}");
    }
    // A relative path, from inside the tree.
    let o = Command::new(DUX)
        .args(["--fresh", "analyze", ".", "--folders", "5"])
        .current_dir(t.path().join("data"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    ok(&o);
    assert_eq!(json(&o)["path"], format!("{}/data", t.s()));
}

#[test]
fn analyze_and_doctor_fail_on_a_path_they_cannot_walk() {
    let t = Tmp::new("bad");
    let missing = t.path().join("missing");
    std::fs::write(t.path().join("file"), b"x").unwrap();
    for args in [
        vec!["--fresh", "analyze", missing.to_str().unwrap()],
        vec!["--fresh", "--json", "doctor", missing.to_str().unwrap()],
        vec![
            "--fresh",
            "analyze",
            t.path().join("file").to_str().unwrap(),
        ],
        vec!["--fresh", "biggest", missing.to_str().unwrap()],
        vec!["--fresh", "logs", missing.to_str().unwrap()],
        vec!["--fresh", "projects", missing.to_str().unwrap()],
    ] {
        let o = dux(&args);
        assert_eq!(code(&o), 1, "{args:?}: {}", stdout(&o));
        assert!(stderr(&o).starts_with("dux: "), "{args:?}: {}", stderr(&o));
    }
}

#[test]
fn doctor_json_is_the_analyze_document_and_text_is_a_report() {
    let t = sample_tree();
    let o = dux(&["--fresh", "--json", "doctor", t.s(), "--threads", "2"]);
    ok(&o);
    let v = json(&o);
    assert_eq!(v["schema"], "dux.analyze/1");
    assert_eq!(v["path"], t.s());
    let o = dux(&["--fresh", "doctor", t.s(), "--threads", "2"]);
    ok(&o);
    let text = stdout(&o);
    assert!(text.contains("BIGGEST FOLDERS"), "{text}");
    assert!(text.contains("scanned"), "{text}");
}

#[test]
fn biggest_in_every_form() {
    let t = sample_tree();
    let o = dux(&[
        "--fresh",
        "--json",
        "biggest",
        t.s(),
        "--min",
        "1K",
        "-n",
        "5",
    ]);
    ok(&o);
    let v = json(&o);
    let files = v["files"].as_array().expect("files");
    assert!(
        files
            .iter()
            .any(|f| f["path"].as_str().unwrap().ends_with("/big.bin")),
        "{v}"
    );
    for extra in [&["-l"][..], &["--files"], &["--folders"], &["--no-fix"]] {
        let mut args = vec!["--fresh", "biggest", t.s(), "--min", "1K"];
        args.extend_from_slice(extra);
        let o = dux(&args);
        ok(&o);
        assert!(stdout(&o).contains(t.s()), "{extra:?}: {}", stdout(&o));
    }
    // Biggest files under a huge floor: none.
    let o = dux(&["--fresh", "biggest", t.s(), "--min", "1T", "--files"]);
    ok(&o);
    assert!(stdout(&o).contains("none over 1T"));
    let o = dux(&["--fresh", "biggest", t.s(), "--min", "lots"]);
    assert_eq!(code(&o), 1);
}

#[test]
fn a_dry_run_only_previews_and_changes_nothing() {
    let t = sample_tree();
    let big = t.path().join("app/target/debug/big.bin");
    let o = dux(&[
        "--fresh",
        "biggest",
        t.s(),
        "--min",
        "1M",
        "--files",
        "--dry-run",
    ]);
    ok(&o);
    let text = stdout(&o);
    // RISKY items are listed but never picked, even by a dry run.
    assert!(text.contains("RISKY"), "{text}");
    assert!(!text.contains("would run"), "{text}");
    assert!(big.exists(), "a dry run must not delete anything");
    // Without a terminal and without a choice, --fix only lists.
    let o = dux(&[
        "--fresh",
        "biggest",
        t.s(),
        "--min",
        "1M",
        "--files",
        "--fix",
    ]);
    ok(&o);
    assert!(stdout(&o).contains("Pick fixes with"), "{}", stdout(&o));
    assert!(big.exists());
    let o = dux(&[
        "--fresh",
        "logs",
        t.s(),
        "--min",
        "1K",
        "--sample",
        "0",
        "--dry-run",
    ]);
    ok(&o);
    assert!(t.path().join("logs/app.log.1").exists());
}

#[test]
fn logs_report() {
    let t = sample_tree();
    let o = dux(&[
        "--fresh",
        "--json",
        "logs",
        t.s(),
        "--min",
        "1K",
        "--sample",
        "0",
    ]);
    ok(&o);
    let v = json(&o);
    let paths: Vec<String> = v["logs"]
        .as_array()
        .expect("logs")
        .iter()
        .map(|l| l["path"].as_str().unwrap().to_string())
        .collect();
    assert!(paths.iter().any(|p| p.ends_with("/logs/app.log")), "{v}");
    for extra in [&[][..], &["-l"], &["-n", "1"]] {
        let mut args = vec!["--fresh", "logs", t.s(), "--min", "1K", "--sample", "0"];
        args.extend_from_slice(extra);
        let o = dux(&args);
        ok(&o);
        assert!(stdout(&o).contains("Logs on"), "{}", stdout(&o));
        assert!(stdout(&o).contains("Rotation: "), "{}", stdout(&o));
    }
}

#[test]
fn logs_rotation_check_lists_rotated_logs_to_compress() {
    let t = sample_tree();
    let rotated = t.path().join("logs/app.log.1");
    let three_days = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&rotated)
        .unwrap()
        .set_modified(three_days)
        .unwrap();
    let base = ["--fresh", "logs", t.s(), "--min", "1K", "--sample", "0"];
    let mut args = vec!["--json"];
    args.extend_from_slice(&base);
    let o = dux(&args);
    ok(&o);
    let v = json(&o);
    let unc = v["rotation"]["uncompressed"].as_array().expect("rotation");
    assert!(
        unc.iter()
            .any(|c| c["path"].as_str().unwrap().ends_with("/logs/app.log.1")
                && c["frees_about"].as_u64().unwrap() > 0),
        "{v}"
    );
    assert!(v["rotation"]["logs"].is_array() && v["rotation"]["broken"].is_array());
    // --details lists it; a dry run checks the compress and changes nothing.
    let mut args = base.to_vec();
    args.push("--details");
    let o = dux(&args);
    ok(&o);
    assert!(stdout(&o).contains("uncompressed"), "{}", stdout(&o));
    let mut args = base.to_vec();
    args.extend_from_slice(&["--fix", "--dry-run", "--details"]);
    let o = dux(&args);
    ok(&o);
    assert!(stdout(&o).contains("would compress"), "{}", stdout(&o));
    assert!(rotated.exists() && !t.path().join("logs/app.log.1.gz").exists());
}

#[test]
fn remove_rule_refuses_what_dux_did_not_write() {
    // Nothing named dux-<this> exists: refused before anything is recorded.
    for name in ["dux-no-such-rule-for-a-test", "../../etc/passwd", "nginx"] {
        let o = dux(&["logs", "--remove-rule", name]);
        assert_ne!(code(&o), 0, "{name}: {}", stdout(&o));
        assert!(
            stderr(&o).contains("/etc/logrotate.d/dux-"),
            "{}",
            stderr(&o)
        );
    }
    // Not with a fix switch.
    assert_eq!(
        code(&dux(&["logs", "--remove-rule", "x", "--apply-all"])),
        2
    );
}

#[test]
fn projects_report() {
    let t = sample_tree();
    let o = dux(&["--fresh", "--json", "projects", t.s()]);
    ok(&o);
    let v = json(&o);
    let p = &v["projects"][0];
    assert_eq!(p["path"], format!("{}/app", t.s()), "{v}");
    assert!(p["build_output"].as_u64().unwrap() >= 3 << 20, "{v}");
    let o = dux(&["--fresh", "pp", t.s(), "--dry-run"]);
    ok(&o);
    assert!(stdout(&o).contains("projects found"), "{}", stdout(&o));
    assert!(t.path().join("app/target/debug/big.bin").exists());
}

#[test]
fn rescan_writes_only_the_given_snapshot_folder_and_where_reads_snapshots() {
    let t = sample_tree();
    let snaps = Tmp::new("snaps");
    let o = dux(&[
        "rescan",
        t.s(),
        "--all",
        "--dir",
        snaps.s(),
        "--json",
        "--threads",
        "2",
    ]);
    ok(&o);
    let v = json(&o);
    assert_eq!(v["ok"], true);
    assert_eq!(v["path"], t.s());
    assert!(v["entries"].as_u64().unwrap() >= 8, "{v}");
    let files: Vec<_> = std::fs::read_dir(snaps.path()).unwrap().collect();
    assert_eq!(files.len(), 1, "one snapshot file, no temporary left");
    // One folder patched into that snapshot.
    std::fs::write(t.path().join("data/new"), vec![3u8; 500_000]).unwrap();
    let data = format!("{}/data", t.s());
    let o = dux(&["rescan", &data, "--dir", snaps.s(), "--json"]);
    ok(&o);
    let v = json(&o);
    assert!(
        v["bytes"].as_u64().unwrap() > v["before"].as_u64().unwrap(),
        "{v}"
    );
    let o = dux(&["rescan", &data, "--dir", snaps.s()]);
    ok(&o);
    assert!(stdout(&o).starts_with("rescanned "));
    let o = dux(&["rescan", t.s(), "--all", "--dir", snaps.s()]);
    ok(&o);
    // A folder with no snapshot above it.
    let other = Tmp::new("other");
    let o = dux(&["rescan", other.s(), "--dir", snaps.s()]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("rescan --all"), "{}", stderr(&o));
    // `where` uses the snapshot of the folder's filesystem: none in this
    // directory, so it says how to get one.
    let o = dux(&["where", t.s(), "--dir", other.s()]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("no snapshot for"), "{}", stderr(&o));
}

#[test]
fn read_only_status_commands() {
    let o = dux(&["actions"]);
    ok(&o);
    assert!(stdout(&o).starts_with("actions are "));
    let o = dux(&["--json", "actions"]);
    ok(&o);
    assert!(json(&o)["actions_allowed"].is_boolean());
    let o = dux(&["setup", "--print-example"]);
    ok(&o);
    assert!(stdout(&o).starts_with("# dux configuration"));
    let o = dux(&["--json", "leaks"]);
    ok(&o);
    assert!(json(&o).is_array());
    let o = dux(&["leaks"]);
    ok(&o);
    let o = dux(&["--json", "never-touch", "list"]);
    // Readable list (or none) -> 0; an unreadable one is an error.
    if code(&o) == 0 {
        assert!(json(&o)["paths"].is_array());
        let o = dux(&["never-touch"]);
        ok(&o);
    }
    let o = dux(&["never-touch", "add"]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("usage: dux never-touch"));
}

#[test]
fn sentinel_once_json_and_auto_status_read_a_given_config() {
    let t = Tmp::new("cfg");
    let cfg = t.path().join("dux.toml");
    std::fs::write(&cfg, b"").unwrap();
    let cfg = cfg.to_str().unwrap();
    let o = dux(&["--json", "sentinel", "--once", "--config", cfg]);
    ok(&o);
    let v = json(&o);
    assert!(v.is_array() || v["disks"].is_array(), "{v}");
    let o = dux(&["--json", "auto", "--config", cfg]);
    ok(&o);
    assert_eq!(json(&o)["enabled"], false);
    let o = dux(&["auto", "--config", cfg]);
    ok(&o);
    assert!(stdout(&o).contains("Automatic cleanup: off"));
    let o = dux(&["auto", "keep", "--config", cfg]);
    assert_eq!(code(&o), 1);
}

#[test]
fn io_samples_once() {
    let o = dux(&["--json", "io", "--interval", "1", "--count", "1"]);
    ok(&o);
    assert!(json(&o)["disks"].is_array());
    let o = dux(&["io", "--interval", "1", "--count", "1", "--top", "3"]);
    ok(&o);
    assert!(stdout(&o).starts_with("Disk I/O over"));
}

#[test]
fn cleaner_registry_is_read_only_by_default() {
    let o = dux(&["--json", "cleaners", "list"]);
    ok(&o);
    let v = json(&o);
    assert!(v.is_object(), "{v}");
    let o = dux(&["cleaners", "list", "--all"]);
    ok(&o);
    let o = dux(&["--json", "cleaners", "validate"]);
    // Host rules decide the result; the document has a fixed shape.
    assert!(matches!(code(&o), 0 | 1));
    assert!(json(&o)["ok"].is_boolean());
    let o = dux(&["fix", "--explain", "no.such.cleaner"]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("unknown cleaner id"));
}

#[test]
fn docker_report_is_json_or_a_clear_error() {
    let o = dux(&["--json", "docker"]);
    match code(&o) {
        0 => {
            let v = json(&o);
            assert!(v["images"].is_array() && v["warnings"].is_array(), "{v}");
        }
        1 => assert!(stderr(&o).starts_with("dux: "), "{}", stderr(&o)),
        c => panic!("exit {c}: {}", stderr(&o)),
    }
}

#[test]
fn the_terminal_ui_refuses_a_missing_folder() {
    let o = dux(&["ui", "/nonexistent-dux-folder"]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("cannot open"), "{}", stderr(&o));
}

#[test]
fn web_refuses_a_short_token() {
    let o = dux(&["web", "/", "--token", "short"]);
    assert_eq!(code(&o), 1);
    assert!(stderr(&o).contains("at least 16 characters"));
}

#[test]
fn web_never_echoes_or_stores_a_supplied_token() {
    use std::io::{BufRead, BufReader};
    let t = sample_tree();
    let token = "cli-test-token-0123456789";
    let file = |dir: &str| PathBuf::from(dir).join("web-token");
    let run = Tmp::new("webrun");
    // Where a random token would go for root (else the runtime dir).
    let stored = file("/run/dux");
    let before = std::fs::metadata(&stored).and_then(|m| m.modified()).ok();
    let mut child = Command::new(DUX)
        .args(["web", t.s(), "--listen", "127.0.0.1:0", "--token", token])
        .env("XDG_RUNTIME_DIR", run.s())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert!(line.contains("use the access token you supplied"), "{line}");
    assert!(!line.contains(token), "{line}");
    assert!(!file(run.s()).exists(), "no token file in the runtime dir");
    let after = std::fs::metadata(&stored).and_then(|m| m.modified()).ok();
    assert_eq!(before, after, "{} untouched", stored.display());
}

#[test]
fn undo_lists_read_only_and_checks_its_arguments() {
    // Listing only reads: JSON with every entry (possibly none).
    let o = dux(&["--json", "undo"]);
    ok(&o);
    let v = json(&o);
    assert_eq!(v["schema"], "dux.undo/1");
    assert!(v["entries"].is_array());
    assert!(v["kept_days"].as_u64().is_some_and(|d| d >= 1));
    let o = dux(&["undo"]);
    ok(&o);
    // --all and --older-than only go with --purge; --all takes no ID.
    for args in [
        &["undo", "--all"][..],
        &["undo", "--older-than", "3"],
        &["undo", "--purge", "--all", "20000101-000000-0000"],
        &["undo", "--purge", "--older-than", "x"],
    ] {
        let o = dux(args);
        assert_eq!(code(&o), 2, "{args:?}: {}", stderr(&o));
    }
    // --purge without a target is refused, changing nothing.
    let o = dux(&["undo", "--purge"]);
    assert_eq!(code(&o), 1, "{}", stderr(&o));
    assert!(stderr(&o).contains("--older-than"), "{}", stderr(&o));
    // An id that is not there: an error (3 when not root: refused first).
    let o = dux(&["undo", "19700101-000000-0000"]);
    assert!(matches!(code(&o), 1 | 3), "{}", stderr(&o));
    let o = dux(&["undo", "--purge", "19700101-000000-0000"]);
    assert!(matches!(code(&o), 1 | 3), "{}", stderr(&o));
    // Delete-now is offered wherever fixes are applied.
    for cmd in [&["fix", "--help"][..], &["cleaners", "apply", "--help"]] {
        let o = dux(cmd);
        ok(&o);
        assert!(stdout(&o).contains("--no-quarantine"), "{cmd:?}");
    }
}

#[test]
fn dupes_finds_copies_and_previews_removal_only() {
    let t = Tmp::new("dupes");
    let p = t.path();
    let a: Vec<u8> = (0..(2u32 << 20)).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::create_dir_all(p.join("x/y")).unwrap();
    std::fs::write(p.join("x/one.bin"), &a).unwrap();
    std::fs::write(p.join("x/y/two.bin"), &a).unwrap();
    // A hard link is the same file, not a third copy.
    std::fs::hard_link(p.join("x/one.bin"), p.join("x/link.bin")).unwrap();
    // Same size, other content.
    let mut b = a.clone();
    b[1 << 20] ^= 1;
    std::fs::write(p.join("other.bin"), &b).unwrap();

    let o = dux(&["dupes", t.s(), "--json"]);
    ok(&o);
    let j = json(&o);
    assert_eq!(j["groups"].as_array().unwrap().len(), 1, "{j}");
    let g = &j["groups"][0];
    assert_eq!(g["copies"], 2);
    assert_eq!(g["size"], 2u64 << 20);
    assert!(g["wasted"].as_u64().unwrap() >= 2 << 20);
    assert_eq!(
        j["images"].as_array().unwrap().len(),
        0,
        "no Docker below /"
    );
    let files: Vec<&str> = g["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(
        files.iter().any(|f| f.ends_with("/x/y/two.bin")),
        "{files:?}"
    );

    // Short by default, every copy with --details.
    let o = dux(&["dupes", t.s(), "--no-docker"]);
    ok(&o);
    let out = stdout(&o);
    assert!(out.contains("1 group of duplicate files"), "{out}");
    assert!(
        out.contains("2 copies, 2") && out.contains(" each, "),
        "{out}"
    );
    assert!(out.contains("Review them with --fix"), "{out}");
    let o = dux(&["dupes", t.s(), "--details"]);
    ok(&o);
    let out = stdout(&o);
    assert!(
        out.contains("two.bin") && out.contains("[kept: has other hard links]"),
        "{out}"
    );

    // A dry run checks the removal and changes nothing.
    let o = dux(&["dupes", t.s(), "--select", "1", "--dry-run"]);
    ok(&o);
    assert!(
        stdout(&o).contains("would remove duplicate"),
        "{}",
        stdout(&o)
    );
    assert!(p.join("x/one.bin").exists() && p.join("x/y/two.bin").exists());

    // Nothing at or above the minimum: no groups.
    let o = dux(&["dupes", t.s(), "--min-size", "3M", "--json"]);
    ok(&o);
    assert_eq!(json(&o)["groups"].as_array().unwrap().len(), 0);
    let o = dux(&["dupes", t.s(), "--min-size", "lots"]);
    assert_eq!(code(&o), 1, "{}", stderr(&o));
    let o = dux(&["dupes", t.s(), "--docker", "--no-docker"]);
    assert_eq!(code(&o), 2);
}
