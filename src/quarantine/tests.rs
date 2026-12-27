//! Quarantine tests: temp folders only. Each test registers its own temp
//! folder as a "mount point", so nothing is ever moved on the host.

use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A temp folder that is its own quarantine filesystem, with a private
/// audit log. Removed on drop.
struct Fs {
    root: PathBuf,
}

impl Fs {
    fn new(tag: &str) -> Fs {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "dux-q-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let root = std::fs::canonicalize(&d).unwrap();
        add_test_mount(&root);
        cleanup::set_test_audit_log(Some(root.join("audit.log")));
        cleanup::set_test_kill_switch(Some(root.join("no-kill-switch")));
        Fs { root }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
    fn put(&self, rel: &str, bytes: usize) -> PathBuf {
        let p = self.p(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, vec![b'x'; bytes]).unwrap();
        p
    }
    fn base(&self) -> PathBuf {
        self.root.join(DIR_NAME)
    }
    /// Entries of this folder's quarantine only (other tests run alongside).
    fn entries(&self) -> Vec<Entry> {
        list()
            .into_iter()
            .filter(|e| e.base == self.base())
            .collect()
    }
    fn audit(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.p("audit.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

impl Drop for Fs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn item(level: u8, action: Action) -> Item {
    Item {
        level,
        what: "test item".into(),
        action,
        frees: 0,
        provenance: cleanup::Provenance::Unprovenanced,
    }
}

fn picked(p: &Path) -> Action {
    let m = std::fs::symlink_metadata(p).unwrap();
    Action::RemovePicked {
        path: p.to_path_buf(),
        dev: m.dev(),
        ino: m.ino(),
    }
}

fn planned(p: &Path) -> PlannedFile {
    let m = std::fs::symlink_metadata(p).unwrap();
    PlannedFile {
        path: p.to_path_buf(),
        dev: m.dev(),
        ino: m.ino(),
        mtime: m.mtime(),
        size: m.len(),
        single_link: true,
    }
}

fn opts(rating: Safety) -> Opts<'static> {
    Opts {
        rating,
        no_quarantine: false,
        fallback: Fallback::Refuse,
    }
}

fn quarantined(d: Done) -> String {
    match d {
        Done::Quarantined(id) => id,
        other => panic!("not quarantined: {other:?}"),
    }
}

fn risky_file(f: &Path) -> String {
    quarantined(
        apply(
            &item(
                4,
                Action::Remove {
                    path: f.to_path_buf(),
                },
            ),
            &mut opts(Safety::Risky),
        )
        .unwrap(),
    )
}

// ------------------------------------------------------------- rules ----

#[test]
fn the_rule_quarantines_caution_risky_and_picks_never_commands_or_safe() {
    let p = PathBuf::from("/srv/x");
    let run = Action::Run {
        program: "docker".into(),
        args: vec!["image".into(), "prune".into()],
    };
    let tail = Action::TailAndTruncate {
        path: p.clone(),
        keep: 1,
    };
    for s in [Safety::Safe, Safety::Caution, Safety::Risky] {
        assert_eq!(disposal(s, &run), Disposal::Delete, "commands never");
        assert_eq!(disposal(s, &tail), Disposal::Delete, "truncation never");
        let pick = Action::RemovePicked {
            path: p.clone(),
            dev: 1,
            ino: 2,
        };
        assert_eq!(disposal(s, &pick), Disposal::Quarantine, "picks always");
    }
    let rm = Action::Remove { path: p.clone() };
    let tree = Action::RemoveTree { path: p.clone() };
    let files = Action::RemoveFiles { paths: vec![] };
    for a in [&rm, &tree, &files] {
        assert_eq!(disposal(Safety::Safe, a), Disposal::Delete);
        assert_eq!(disposal(Safety::Caution, a), Disposal::Quarantine);
        assert_eq!(disposal(Safety::Risky, a), Disposal::Quarantine);
    }
    // Ratings without a suggestion: a rotated log is SAFE, a big file
    // picked by number (level 4) RISKY, build output CAUTION.
    assert_eq!(default_rating(&item(2, rm.clone())), Safety::Safe);
    assert_eq!(default_rating(&item(4, rm.clone())), Safety::Risky);
    assert_eq!(default_rating(&item(3, tree.clone())), Safety::Caution);
    // The rating shown wins over the default.
    let shown = vec![crate::fix::suggestion(
        Safety::Safe,
        "cache".into(),
        "",
        "",
        1,
        Some(item(3, tree.clone())),
        None,
    )];
    assert_eq!(rating_in(&item(3, tree.clone()), &shown), Safety::Safe);
    assert_eq!(rating_in(&item(3, tree), &[]), Safety::Caution);
}

#[test]
fn quarantine_paths_are_recognised_anywhere() {
    assert!(inside(Path::new("/.dux-quarantine")));
    assert!(inside(Path::new(
        "/srv/.dux-quarantine/20261227-101010-abcd/0"
    )));
    assert!(!inside(Path::new("/srv/dux-quarantine")));
    assert!(!inside(Path::new("/srv/.dux-quarantine-old/x")));
}

#[test]
fn ids_are_dated_and_parse_back() {
    assert_eq!(stamp(0), "19700101-000000");
    assert_eq!(stamp(1_798_372_805), "20261227-120005");
    for t in [0, 951_782_400, 1_798_372_805, 4_102_444_799] {
        let id = format!("{}-00ff", stamp(t));
        assert!(is_id(&id), "{id}");
        assert_eq!(stamp_time(&id), Some(t), "{id}");
    }
    let id = new_id(1_798_372_805, 3);
    assert!(id.starts_with("20261227-120005-"), "{id}");
    assert!(is_id(&id), "{id}");
    assert!(!is_id("manifest.json"));
    assert!(!is_id("20261227-090005-zzzz"));
    assert!(!is_id("../20261227-090005"));
}

#[test]
fn mount_points_include_bind_mounts_and_skip_pseudo_and_remote() {
    let text = "\
22 1 8:1 / / rw - ext4 /dev/sda1 rw
23 22 0:5 / /proc rw - proc proc rw
24 22 8:1 /srv/data /mnt/x rw - ext4 /dev/sda1 rw
25 22 0:40 / /mnt/nfs rw - nfs4 host:/e rw
26 22 0:41 / /tmp rw - tmpfs tmpfs rw
27 22 8:2 / /my\\040disk rw - xfs /dev/sdb rw
28 22 0:42 / /var/lib/docker/overlay2/x/merged rw - overlay overlay rw
";
    let v = mount_points_in(text);
    let s: Vec<&str> = v.iter().map(|p| p.to_str().unwrap()).collect();
    assert_eq!(s, vec!["/my disk", "/mnt/x", "/tmp", "/"]);
}

#[test]
fn retention_days_default_to_7_and_are_bounded() {
    assert_eq!(days_from(None), 7);
    assert_eq!(days_from(Some("3")), 3);
    assert_eq!(days_from(Some(" 14 ")), 14);
    assert_eq!(days_from(Some("0")), 7, "0 would delete at once");
    assert_eq!(days_from(Some("-2")), 7);
    assert_eq!(days_from(Some("nan")), 7);
    assert_eq!(days_from(Some("9999")), 365);
}

// ------------------------------------------------- move and restore ----

#[test]
fn a_risky_file_is_moved_kept_and_restored_exactly() {
    let fs = Fs::new("file");
    let f = fs.put("data/report.csv", 5000);
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = std::fs::symlink_metadata(&f).unwrap();
    let id = risky_file(&f);
    assert!(!f.exists(), "moved away");
    let held = fs.base().join(&id).join("0");
    assert_eq!(
        std::fs::symlink_metadata(&held).unwrap().ino(),
        before.ino()
    );
    // The quarantine is private.
    let bm = std::fs::metadata(fs.base()).unwrap();
    assert_eq!(bm.mode() & 0o777, 0o700);
    let es = fs.entries();
    assert_eq!(es.len(), 1);
    let e = &es[0];
    assert_eq!(e.id, id);
    assert_eq!(e.rating, "RISKY");
    assert_eq!(e.files.len(), 1);
    assert_eq!(e.files[0].path, f);
    assert_eq!(e.files[0].mode, 0o640);
    assert!(!e.files[0].dir);
    assert!(e.size >= 4096, "size {}", e.size);
    assert!(e.origin_text().contains("report.csv (file)"));
    let j = e.json(crate::util::now_secs(), 7);
    assert_eq!(j["files"][0]["path"], f.to_str().unwrap());
    assert_eq!(j["expires"], e.t + 7 * 86_400);
    // Audit: an intent and a result naming the entry.
    let a = fs.audit();
    assert!(a
        .iter()
        .any(|x| x["phase"] == "intent" && x["quarantine"] == id.as_str()));
    assert!(a
        .iter()
        .any(|x| x["phase"] == "result" && x["ok"] == true && x["quarantine"] == id.as_str()));

    assert_eq!(restore(e).unwrap(), 1);
    let after = std::fs::symlink_metadata(&f).unwrap();
    assert_eq!(after.ino(), before.ino());
    assert_eq!(after.mode(), before.mode());
    assert_eq!(after.mtime(), before.mtime());
    assert_eq!(after.uid(), before.uid());
    assert_eq!(std::fs::read(&f).unwrap().len(), 5000);
    assert!(fs.entries().is_empty(), "the entry is gone after a restore");
    assert!(!fs.base().join(&id).exists());
    assert!(fs
        .audit()
        .iter()
        .any(|x| x["action"] == "restore" && x["phase"] == "result" && x["ok"] == true));
}

#[test]
fn a_picked_folder_moves_whole_and_comes_back() {
    let fs = Fs::new("dir");
    fs.put("proj/old/a.txt", 10);
    fs.put("proj/old/sub/b.bin", 3000);
    let d = fs.p("proj/old");
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o750)).unwrap();
    // A pick is quarantined whatever its rating.
    let id = quarantined(apply(&item(4, picked(&d)), &mut opts(Safety::Safe)).unwrap());
    assert!(!d.exists());
    assert!(fs.base().join(&id).join("0/sub/b.bin").exists());
    let e = find(&id).unwrap();
    assert!(e.files[0].dir);
    assert_eq!(e.files[0].mode, 0o750);
    restore(&e).unwrap();
    assert_eq!(std::fs::read(d.join("sub/b.bin")).unwrap().len(), 3000);
    assert_eq!(
        std::fs::metadata(&d).unwrap().mode() & 0o777,
        0o750,
        "mode kept"
    );
}

#[test]
fn a_picked_entry_that_was_replaced_is_not_moved() {
    let fs = Fs::new("swap");
    let f = fs.put("a/file", 10);
    let a = picked(&f);
    // Another file renamed over it (a new inode at the same name).
    let other = fs.put("a/other", 20);
    std::fs::rename(&other, &f).unwrap();
    let e = apply(&item(4, a), &mut opts(Safety::Risky)).unwrap_err();
    assert!(format!("{e:#}").contains("not the entry"), "{e:#}");
    assert!(f.exists());
    assert!(fs.entries().is_empty(), "no empty entry is left behind");
}

#[test]
fn a_selective_batch_is_one_entry_and_restores_every_file() {
    let fs = Fs::new("batch");
    let a = fs.put("cache/a", 100);
    let b = fs.put("cache/b", 200);
    let it = item(
        3,
        Action::RemoveFiles {
            paths: vec![planned(&a), planned(&b)],
        },
    );
    let id = quarantined(apply(&it, &mut opts(Safety::Caution)).unwrap());
    assert!(!a.exists() && !b.exists());
    let e = find(&id).unwrap();
    assert_eq!(e.files.len(), 2);
    assert!(e.origin_text().contains("and 1 more"));
    assert_eq!(restore(&e).unwrap(), 2);
    assert!(a.exists() && b.exists());
}

#[test]
fn build_output_is_quarantined_with_the_tree_checks() {
    let fs = Fs::new("tree");
    fs.put("app/package.json", 2);
    fs.put("app/node_modules/x/index.js", 4000);
    let nm = fs.p("app/node_modules");
    let it = item(3, Action::RemoveTree { path: nm.clone() });
    let id = quarantined(apply(&it, &mut opts(Safety::Caution)).unwrap());
    assert!(!nm.exists());
    assert!(fs.base().join(&id).join("0/x/index.js").exists());
    // A folder that is not build output is refused like a delete would be.
    fs.put("app/src/main.js", 1);
    let bad = item(
        3,
        Action::RemoveTree {
            path: fs.p("app/src"),
        },
    );
    assert!(apply(&bad, &mut opts(Safety::Caution)).is_err());
    assert!(fs.p("app/src/main.js").exists());
}

#[test]
fn safe_items_and_no_quarantine_delete_at_once() {
    let fs = Fs::new("safe");
    let f = fs.put("var/log/app.log.4", 10);
    let d = apply(
        &item(2, Action::Remove { path: f.clone() }),
        &mut opts(Safety::Safe),
    )
    .unwrap();
    assert_eq!(d, Done::Deleted);
    assert!(!f.exists());
    let g = fs.put("big/file", 10);
    let mut o = opts(Safety::Risky);
    o.no_quarantine = true;
    assert_eq!(
        apply(&item(4, Action::Remove { path: g.clone() }), &mut o).unwrap(),
        Done::Deleted
    );
    assert!(!g.exists());
    assert!(fs.entries().is_empty());
}

#[test]
fn without_a_quarantine_the_tui_refuses_the_cli_warns_and_auto_logs() {
    // A folder that is no registered mount: no quarantine is possible.
    let d = std::env::temp_dir().join(format!("dux-q-nomount-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let d = std::fs::canonicalize(&d).unwrap();
    cleanup::set_test_audit_log(Some(d.join("audit.log")));
    cleanup::set_test_kill_switch(None);
    let f = d.join("x");
    std::fs::write(&f, b"1").unwrap();
    let it = item(4, Action::Remove { path: f.clone() });
    let e = apply(&it, &mut opts(Safety::Risky)).unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("could not quarantine") && msg.contains("nothing deleted"),
        "{msg}"
    );
    assert!(f.exists(), "the TUI deletes nothing without asking again");
    let mut said = Vec::new();
    let mut warn = |m: &str| said.push(m.to_string());
    let mut o = Opts {
        rating: Safety::Risky,
        no_quarantine: false,
        fallback: Fallback::Warn(&mut warn),
    };
    assert!(matches!(apply(&it, &mut o).unwrap(), Done::FellBack(_)));
    assert!(!f.exists());
    assert!(said[0].contains("could not quarantine"), "{said:?}");
    std::fs::write(&f, b"1").unwrap();
    let auto = item(
        3,
        Action::RemoveFiles {
            paths: vec![planned(&f)],
        },
    );
    apply_auto(&auto).unwrap();
    assert!(!f.exists());
    let log = std::fs::read_to_string(d.join("audit.log")).unwrap();
    assert!(log.contains("quarantine_fallback"), "{log}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_hijacked_quarantine_folder_is_never_used() {
    let fs = Fs::new("hijack");
    std::fs::create_dir(fs.base()).unwrap();
    std::fs::set_permissions(fs.base(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let f = fs.put("a", 1);
    let it = item(4, Action::Remove { path: f.clone() });
    let e = apply(&it, &mut opts(Safety::Risky)).unwrap_err();
    assert!(format!("{e:#}").contains("writable by others"), "{e:#}");
    assert!(f.exists());
    // A symlink in its place is refused too.
    std::fs::remove_dir(fs.base()).unwrap();
    let elsewhere = fs.p("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, fs.base()).unwrap();
    assert!(apply(&it, &mut opts(Safety::Risky)).is_err());
    assert!(f.exists());
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn restore_never_overwrites_and_says_why() {
    let fs = Fs::new("conflict");
    let f = fs.put("d/file", 10);
    let id = risky_file(&f);
    // Something new at the old path.
    std::fs::write(&f, b"new").unwrap();
    let e = find(&id).unwrap();
    let err = restore(&e).unwrap_err();
    assert!(format!("{err:#}").contains("exists again"), "{err:#}");
    assert_eq!(std::fs::read(&f).unwrap(), b"new", "never overwritten");
    assert!(find(&id).is_ok(), "still in quarantine");
    // Its folder gone: said so.
    std::fs::remove_dir_all(fs.p("d")).unwrap();
    let err = restore(&e).unwrap_err();
    assert!(format!("{err:#}").contains("is gone"), "{err:#}");
    // The folder back: restored.
    std::fs::create_dir(fs.p("d")).unwrap();
    restore(&e).unwrap();
    assert_eq!(std::fs::read(&f).unwrap().len(), 10);
}

#[test]
fn restore_refuses_a_parent_swapped_for_a_symlink_and_a_changed_copy() {
    let fs = Fs::new("race");
    let f = fs.put("d/file", 10);
    let id = risky_file(&f);
    let e = find(&id).unwrap();
    std::fs::remove_dir(fs.p("d")).unwrap();
    std::fs::create_dir(fs.p("target")).unwrap();
    std::os::unix::fs::symlink(fs.p("target"), fs.p("d")).unwrap();
    assert!(restore(&e).is_err());
    assert!(
        !fs.p("target/file").exists(),
        "nothing written through the link"
    );
    std::fs::remove_file(fs.p("d")).unwrap();
    std::fs::create_dir(fs.p("d")).unwrap();
    // The held copy replaced by another file: refused.
    let held = fs.base().join(&id).join("0");
    let other = fs.base().join(&id).join("other");
    std::fs::write(&other, b"other").unwrap();
    std::fs::rename(&other, &held).unwrap();
    let err = restore(&e).unwrap_err();
    assert!(format!("{err:#}").contains("not what was moved"), "{err:#}");
    assert!(!f.exists());
}

#[test]
fn the_quarantine_is_never_a_cleanup_target() {
    let fs = Fs::new("target");
    let f = fs.put("x", 10);
    let id = risky_file(&f);
    let held = fs.base().join(&id).join("0");
    let it = item(4, Action::Remove { path: held.clone() });
    assert!(cleanup::apply(&it).is_err());
    assert!(cleanup::allowed(&it).is_err());
    assert!(apply(&item(4, picked(&held)), &mut opts(Safety::Risky)).is_err());
    let m = std::fs::symlink_metadata(fs.base()).unwrap();
    assert!(cleanup::check_picked(&fs.base(), m.dev(), m.ino()).is_err());
    assert!(held.exists());
}

#[test]
fn purge_deletes_for_real_is_audited_and_obeys_the_kill_switch() {
    let fs = Fs::new("purge");
    let f = fs.put("x", 10);
    let id = risky_file(&f);
    let e = find(&id).unwrap();
    std::fs::write(fs.p("kill"), b"").unwrap();
    cleanup::set_test_kill_switch(Some(fs.p("kill")));
    let err = purge(&e).unwrap_err();
    assert!(format!("{err:#}").contains("actions disabled"), "{err:#}");
    assert!(fs.base().join(&id).exists());
    // Expiry obeys it too.
    let r = expire_on(&fs.root, &fs.base(), 0, crate::util::now_secs() + 1);
    assert!(r.is_empty());
    assert!(fs.base().join(&id).exists());
    cleanup::set_test_kill_switch(Some(fs.p("no-kill")));
    assert!(purge(&e).unwrap() > 0);
    assert!(!fs.base().join(&id).exists());
    assert!(find(&id).is_err());
    assert!(fs
        .audit()
        .iter()
        .any(|x| x["action"] == "purge" && x["phase"] == "result" && x["ok"] == true));
}

/// Make an entry look `days` old (its manifest time).
fn age(fs: &Fs, id: &str, days: i64) {
    let m = fs.base().join(id).join(MANIFEST);
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&m).unwrap()).unwrap();
    v["t"] = json!(crate::util::now_secs() - days * 86_400 - 60);
    std::fs::write(&m, v.to_string()).unwrap();
}

#[test]
fn entries_past_their_days_expire_and_newer_ones_stay() {
    let fs = Fs::new("expire");
    let old = risky_file(&fs.put("a", 10));
    let new = risky_file(&fs.put("b", 10));
    age(&fs, &old, 8);
    let r = expire_on(&fs.root, &fs.base(), 7, crate::util::now_secs());
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].0, old);
    let ids: Vec<String> = fs.entries().into_iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![new]);
}

#[test]
fn listing_is_newest_first_and_ids_match_by_unique_start() {
    let fs = Fs::new("list");
    let first = risky_file(&fs.put("a", 10));
    let second = risky_file(&fs.put("b", 10));
    age(&fs, &first, 1);
    let ids: Vec<String> = fs.entries().into_iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![second.clone(), first.clone()]);
    assert!(find(&second).is_ok());
    assert!(find("no-such-id").is_err());
    let line = summary_text(crate::util::now_secs()).unwrap();
    assert!(line.starts_with("Quarantine: "), "{line}");
    let doc = doctor_lines(crate::util::now_secs());
    assert!(
        doc.iter().any(|l| l.contains(fs.root.to_str().unwrap())),
        "{doc:?}"
    );
}

#[test]
fn an_entry_without_manifest_is_listed_and_can_be_purged() {
    let fs = Fs::new("broken");
    let id = risky_file(&fs.put("a", 10));
    std::fs::remove_file(fs.base().join(&id).join(MANIFEST)).unwrap();
    let e = find(&id).unwrap();
    assert!(!e.readable);
    assert!(restore(&e).is_err());
    purge(&e).unwrap();
    assert!(fs.entries().is_empty());
}

#[test]
fn automatic_cleanup_purges_the_oldest_entries_first_until_below_start() {
    let fs = Fs::new("space");
    let old = risky_file(&fs.put("a", 10));
    let new = risky_file(&fs.put("b", 10));
    age(&fs, &old, 2);
    // Full on the first check, fine after one purge.
    let mut calls = 0;
    let mut used = || {
        calls += 1;
        Some((if calls == 1 { 97.0 } else { 50.0 }, 0))
    };
    let done = purge_for_space(fs.root.to_str().unwrap(), 90.0, &mut used);
    assert_eq!(done.len(), 1);
    assert!(done[0].0.contains(&old), "{done:?}");
    let ids: Vec<String> = fs.entries().into_iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![new]);
}

#[test]
fn confirmations_say_what_is_quarantined_and_warn_on_a_critical_disk() {
    let fs = Fs::new("note");
    let f = fs.put("a", 10);
    let items = vec![
        (item(4, Action::Remove { path: f.clone() }), Safety::Risky),
        (
            item(
                1,
                Action::Run {
                    program: "journalctl".into(),
                    args: vec![],
                },
            ),
            Safety::Safe,
        ),
    ];
    let n = note(&items, false);
    assert_eq!((n.quarantined, n.deleted), (1, 1));
    let l = n.lines("p");
    assert!(l[0].contains("moved to quarantine"), "{l:?}");
    assert!(l[1].contains("deleted at once"), "{l:?}");
    let n = note(&items, true);
    assert_eq!((n.quarantined, n.deleted), (0, 2));
    assert!(n.lines("p").is_empty());
    // Any disk is at or above 0 % and none above 100 %.
    let c = critical_at(&f, 0.0).unwrap();
    assert_eq!(
        c.0,
        fs.root.to_str().unwrap(),
        "named by its quarantine's mount"
    );
    assert!(critical_at(&f, 100.1).is_none());
    let crit = Note {
        quarantined: 1,
        critical: vec![("/srv".into(), 96.4)],
        days: 7,
        ..Note::default()
    };
    let l = crit.lines("--no-quarantine");
    assert!(
        l.iter().any(|x| x.contains("/srv is 96% full")
            && x.contains("frees nothing")
            && x.contains("--no-quarantine")),
        "{l:?}"
    );
}

#[test]
fn moves_never_cross_into_another_filesystem() {
    // Two registered "mounts": a file under the inner one goes to the
    // inner quarantine, never the outer one.
    let outer = Fs::new("outer");
    let inner = outer.p("inner");
    std::fs::create_dir(&inner).unwrap();
    add_test_mount(&inner);
    let id = risky_file(&outer.put("inner/file", 10));
    assert!(inner.join(DIR_NAME).join(&id).exists());
    assert!(!outer.base().exists());
}

#[test]
fn log_maintenance_and_image_tags_are_never_quarantined_but_file_duplicates_are() {
    use crate::fix::Safety;
    let rule = Action::Log(crate::logops::LogOp::WriteRule {
        path: "/etc/logrotate.d/dux-x".into(),
        content: String::new(),
    });
    let gone = Action::Log(crate::logops::LogOp::RemoveRule {
        path: "/etc/logrotate.d/dux-x".into(),
    });
    for s in [Safety::Safe, Safety::Caution, Safety::Risky] {
        assert_eq!(disposal(s, &rule), Disposal::Delete);
        assert_eq!(disposal(s, &gone), Disposal::Delete);
    }
    let file = crate::cleanup::PlannedFile {
        path: "/srv/a/copy.bin".into(),
        dev: 1,
        ino: 2,
        mtime: 3,
        size: 4,
        single_link: true,
    };
    let dup = Action::RemoveDuplicate {
        path: "/srv/a/copy.bin".into(),
        dup: Box::new(crate::dupes::Removal::File {
            file,
            keep: "/srv/b/keep.bin".into(),
            hash: "00".into(),
        }),
    };
    assert_eq!(disposal(Safety::Risky, &dup), Disposal::Quarantine);
    assert_eq!(
        disposal(Safety::Safe, &dup),
        Disposal::Quarantine,
        "picked by hand"
    );
    let item = Item {
        level: 4,
        what: "dup".into(),
        action: dup,
        frees: 4,
        provenance: crate::cleanup::Provenance::Duplicates,
    };
    assert_eq!(default_rating(&item), Safety::Risky);
    let tag = Action::RemoveDuplicate {
        path: "/var/lib/docker".into(),
        dup: Box::new(crate::dupes::Removal::Tag {
            runtime: "docker".into(),
            tag: "app:old".into(),
            id: "sha256:1".into(),
        }),
    };
    assert_eq!(disposal(Safety::Risky, &tag), Disposal::Delete, "a command");
}
