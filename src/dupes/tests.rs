//! Duplicate search and removal on temporary folders only.

use super::*;
use crate::cleanup::{apply, set_test_audit_log, set_test_kill_switch};

/// A temporary folder removed on drop (canonical path, as dux reports it).
struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "dux-dupes-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(std::fs::canonicalize(&d).unwrap())
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
    fn s(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `len` bytes from a seed: same seed, same content.
fn content(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u64).wrapping_mul(2_654_435_761) >> 7) as u8 ^ seed)
        .collect()
}

fn put(p: &Path, data: &[u8]) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

fn set_mtime(p: &Path, t: i64) {
    let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
    let ts = [
        libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        },
    ];
    // SAFETY: c is NUL-terminated; ts holds two timespecs.
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
        0
    );
}

fn opts(min: u64) -> Options {
    Options {
        min_size: min,
        docker: false,
        threads: 2,
        readers: 2,
        ..Options::default()
    }
}

fn host(root: &str) -> Vec<Place> {
    vec![Place {
        root: root.into(),
        label: String::new(),
        kind: PlaceKind::Host,
    }]
}

fn run(t: &Tmp, min: u64) -> Report {
    scan(&host(&t.s()), &opts(min), &Progress::default())
}

fn paths(g: &Group) -> Vec<String> {
    let mut v: Vec<String> = g.copies.iter().map(|c| c.path.clone()).collect();
    v.sort();
    v
}

fn ps(t: &Tmp, rel: &str) -> String {
    t.p(rel).to_string_lossy().into_owned()
}

const MB: usize = 1 << 20;

#[test]
fn identical_files_form_one_group_and_others_do_not() {
    let t = Tmp::new("same");
    let a = content(1, 2 * MB + 17);
    put(&t.p("a/one.bin"), &a);
    put(&t.p("b/two.bin"), &a);
    put(&t.p("b/c/three.bin"), &a);
    // Same size, different content.
    put(&t.p("other.bin"), &content(2, 2 * MB + 17));
    // Same size, same first and last 64 KiB, one byte differs in the middle.
    let mut mid = a.clone();
    mid[MB] ^= 0xff;
    put(&t.p("middle.bin"), &mid);
    // Under the minimum: never compared.
    put(&t.p("small1"), &content(3, 1000));
    put(&t.p("small2"), &content(3, 1000));
    let r = run(&t, MB as u64);
    assert_eq!(r.groups.len(), 1, "{:?}", r.groups);
    let g = &r.groups[0];
    assert_eq!(
        paths(g),
        vec![
            ps(&t, "a/one.bin"),
            ps(&t, "b/c/three.bin"),
            ps(&t, "b/two.bin")
        ]
    );
    assert_eq!(g.size, a.len() as u64);
    let each = g.copies[0].bytes;
    assert_eq!(g.wasted(), 2 * each);
    assert_eq!(g.removable(), 2 * each, "one copy always stays");
    assert!(summary(g).starts_with("3 copies, "), "{}", summary(g));
    assert_eq!(r.files, 5, "the five big files: {r:?}");
    assert_eq!(
        r.compared, 4,
        "the different-content file is never read in full"
    );
    assert!(g.copies.iter().all(|c| c.kept.is_none()), "{g:?}");
    // The hash is the SHA-256 of the content.
    assert_eq!(g.hash, hex(&Sha256::digest(&a)));
}

#[test]
fn small_files_compare_whole_and_min_size_applies() {
    let t = Tmp::new("small");
    put(&t.p("a"), &content(5, 100_000));
    put(&t.p("b"), &content(5, 100_000));
    let mut c = content(5, 100_000);
    c[50_000] ^= 1;
    put(&t.p("c"), &c);
    let r = run(&t, 50_000);
    assert_eq!(r.groups.len(), 1);
    assert_eq!(r.groups[0].copies.len(), 2);
    assert!(run(&t, 200_000).groups.is_empty());
}

#[test]
fn hard_links_are_one_file_and_symlinks_are_ignored() {
    let t = Tmp::new("links");
    let a = content(7, MB + 1);
    put(&t.p("orig"), &a);
    std::fs::hard_link(t.p("orig"), t.p("link")).unwrap();
    std::os::unix::fs::symlink(t.p("orig"), t.p("sym")).unwrap();
    // Only hard links and a symlink: no duplicates.
    assert!(run(&t, MB as u64).groups.is_empty());
    // A real copy: one group of two, the hard-linked file counted once and
    // kept (removing one of its names frees nothing).
    put(&t.p("copy"), &a);
    let r = run(&t, MB as u64);
    assert_eq!(r.groups.len(), 1);
    let g = &r.groups[0];
    assert_eq!(g.copies.len(), 2, "{g:?}");
    let linked = g
        .copies
        .iter()
        .find(|c| c.path.ends_with("/orig") || c.path.ends_with("/link"))
        .unwrap();
    assert_eq!(linked.kept.as_deref(), Some("has other hard links"));
    assert!(g
        .copies
        .iter()
        .any(|c| c.path.ends_with("/copy") && c.removable()));
    assert!(!g.copies.iter().any(|c| c.path.ends_with("/sym")));
}

#[test]
fn groups_sort_by_waste_and_copies_newest_first() {
    let t = Tmp::new("sort");
    let small = content(1, MB + 5);
    let big = content(2, 3 * MB);
    put(&t.p("s1"), &small);
    put(&t.p("s2"), &small);
    put(&t.p("b1"), &big);
    put(&t.p("b2"), &big);
    set_mtime(&t.p("b1"), 1_000_000);
    set_mtime(&t.p("b2"), 2_000_000);
    let r = run(&t, MB as u64);
    assert_eq!(r.groups.len(), 2);
    assert!(r.groups[0].wasted() > r.groups[1].wasted());
    let g = &r.groups[0];
    assert!(g.copies[0].path.ends_with("/b2"), "newest first: {g:?}");
    assert_eq!(g.keeper(true), Some(0));
    assert_eq!(g.keeper(false), Some(1));
    assert_eq!(g.all_but(true), vec![1]);
    assert_eq!(g.all_but(false), vec![0]);
    assert_eq!(r.wasted(), r.groups.iter().map(Group::wasted).sum::<u64>());
}

#[test]
fn databases_are_shown_but_kept() {
    let t = Tmp::new("kept");
    let a = content(9, MB);
    put(&t.p("app.sqlite"), &a);
    put(&t.p("copy.sqlite"), &a);
    let r = run(&t, MB as u64);
    assert_eq!(r.groups.len(), 1);
    assert!(r.groups[0]
        .copies
        .iter()
        .all(|c| c.kept.as_deref() == Some("database, swap or app state")));
    assert_eq!(r.groups[0].removable(), 0);
    assert!(r.groups[0].all_but(true).is_empty());
    assert!(removal_items(&r.groups[0], &[1])
        .unwrap_err()
        .contains("kept"));
}

#[test]
fn docker_places_are_labelled_kept_and_left_out_of_the_host_walk() {
    let t = Tmp::new("docker");
    let a = content(4, MB);
    put(&t.p("host/file.bin"), &a);
    put(&t.p("docker/volumes/pgdata/_data/dump.bin"), &a);
    put(&t.p("docker/upper/app/copy.bin"), &a);
    let report = crate::docker::Report {
        root_dir: ps(&t, "docker"),
        volumes: vec![crate::docker::Volume {
            name: "pgdata".into(),
            runtime: "docker",
            ..Default::default()
        }],
        containers: vec![crate::docker::Container {
            name: "web".into(),
            id: "abc".into(),
            runtime: "docker",
            ..Default::default()
        }],
        ..Default::default()
    };
    let upper = ps(&t, "docker/upper");
    let extra = docker_places(&report, |rt, id| {
        assert_eq!((rt, id), ("docker", "abc"));
        Some(upper.clone())
    });
    assert_eq!(extra.len(), 2, "{extra:?}");
    assert_eq!(extra[0].label, "volume pgdata");
    assert_eq!(extra[1].label, "container web");
    let mut places = host(&t.s());
    places.extend(extra);
    let r = scan(&places, &opts(MB as u64), &Progress::default());
    assert_eq!(r.groups.len(), 1);
    let g = &r.groups[0];
    assert_eq!(g.copies.len(), 3, "each file once, by its place: {g:?}");
    let shown: Vec<&str> = g.copies.iter().map(|c| c.shown.as_str()).collect();
    assert!(shown.contains(&"volume pgdata:/dump.bin"), "{shown:?}");
    assert!(shown.contains(&"container web:/app/copy.bin"), "{shown:?}");
    for c in &g.copies {
        match c.place {
            PlaceKind::Host => assert!(c.removable()),
            PlaceKind::Volume => assert_eq!(c.kept.as_deref(), Some("Docker volume")),
            PlaceKind::Layer => {
                assert_eq!(c.kept.as_deref(), Some("container layer (read-only)"))
            }
        }
    }
    // The host copy may go: the volume copy stays.
    let host_i = g
        .copies
        .iter()
        .position(|c| c.place == PlaceKind::Host)
        .unwrap();
    let items = removal_items(g, &[host_i]).unwrap();
    assert!(items[0].what.contains("volume pgdata"), "{}", items[0].what);
}

#[test]
fn a_container_layer_copy_never_counts_as_the_copy_that_stays() {
    let mk = |place, mtime| Copy {
        path: format!("/x/{mtime}"),
        place,
        shown: String::new(),
        bytes: 10,
        size: 10,
        mtime,
        uid: 0,
        owner: "root".into(),
        dev: 1,
        ino: mtime as u64,
        nlink: 1,
        kept: (place == PlaceKind::Layer).then(|| "layer".to_string()),
    };
    let g = Group {
        hash: "h".into(),
        size: 10,
        copies: vec![mk(PlaceKind::Layer, 3), mk(PlaceKind::Host, 2)],
    };
    assert_eq!(g.keeper(true), Some(1));
    assert!(g.all_but(true).is_empty());
    let e = removal_items(&g, &[1]).unwrap_err();
    assert!(e.contains("must stay"), "{e}");
}

#[test]
fn image_tags_and_dangling_images() {
    let img = |name: &str, id: &str, dangling: bool| crate::docker::Image {
        name: name.into(),
        id: id.into(),
        dangling,
        runtime: "docker",
        size: 100,
        unique: 40,
        ..Default::default()
    };
    let r = crate::docker::Report {
        images: vec![
            img("app:latest", "sha256:aaa", false),
            img("app:1.2", "sha256:aaa", false),
            img("registry.local/app:1.2", "sha256:aaa", false),
            img("solo:1", "sha256:bbb", false),
            img("<none> ccc", "sha256:ccc", true),
            img("<none> ddd", "sha256:ddd", true),
        ],
        ..Default::default()
    };
    let (d, dangling) = image_dups(&r);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].id, "aaa");
    assert_eq!(
        d[0].tags,
        vec!["app:1.2", "app:latest", "registry.local/app:1.2"]
    );
    assert_eq!(dangling, (2, 80));
    let it = untag_item(&d[0], "app:latest", "");
    assert_eq!(it.frees, 0);
    assert_eq!(it.provenance, Provenance::Duplicates);
    assert!(crate::auto::kind_of(&it).is_none(), "never automatic");
    match &it.action {
        Action::RemoveDuplicate { path, dup } => {
            assert_eq!(path, Path::new("/var/lib/docker"));
            assert_eq!(
                **dup,
                Removal::Tag {
                    runtime: "docker".into(),
                    tag: "app:latest".into(),
                    id: "aaa".into()
                }
            );
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        parse_image_tags("sha256:aaa [\"app:1\",\"app:2\"]\n"),
        Some(("sha256:aaa".into(), vec!["app:1".into(), "app:2".into()]))
    );
    assert_eq!(parse_image_tags("garbage"), None);
}

#[test]
fn dpkg_search_output_and_package_files() {
    let out = "coreutils: /usr/bin/ls\nlibc6:amd64, libc6:i386: /usr/share/doc/x\ndiversion by dash from: /bin/sh\ndpkg-query: no path found matching pattern /nope\n";
    let found = parse_dpkg_search(out);
    assert!(found.contains("/usr/bin/ls"));
    assert!(found.contains("/usr/share/doc/x"));
    assert!(found.contains("/bin/sh"));
    assert!(!found.contains("/nope"));
    // On a dpkg host, a packaged file is owned and a temp file is not; a
    // path with wildcard characters cannot be asked and counts as owned.
    if Path::new("/var/lib/dpkg/info").is_dir() && Path::new("/usr/bin/ls").exists() {
        let t = Tmp::new("pkg");
        put(&t.p("mine"), b"x");
        let mine = ps(&t, "mine");
        let star = ps(&t, "a*b");
        let o = package_owned(&["/usr/bin/ls".into(), mine.clone(), star.clone()]);
        assert!(o.contains("/usr/bin/ls"), "{o:?}");
        assert!(!o.contains(&mine));
        assert!(o.contains(&star));
    }
    assert!(package_owned(&[]).is_empty());
}

#[test]
fn dates_progress_and_json() {
    assert_eq!(date(0), "1970-01-01 00:00");
    assert_eq!(date(1_798_385_289), "2026-12-27 15:28");
    assert_eq!(date(951_782_400), "2000-02-29 00:00");
    let t = Tmp::new("stop");
    let a = content(1, MB);
    put(&t.p("a"), &a);
    put(&t.p("b"), &a);
    let p = Progress::default();
    p.cancel.store(true, Ordering::Relaxed);
    let r = scan(&host(&t.s()), &opts(MB as u64), &p);
    assert!(r.stopped && r.groups.is_empty());
    let p = Progress::default();
    let r = scan(&host(&t.s()), &opts(MB as u64), &p);
    assert_eq!(p.phase.load(Ordering::Relaxed), 3);
    assert_eq!(p.text(), "done");
    // 1 MiB files: both ends (128 KiB each), then the whole of both.
    assert_eq!(r.read_bytes, 2 * MB as u64);
    let j = to_json(&r);
    assert_eq!(j["groups"][0]["copies"], 2);
    assert_eq!(j["groups"][0]["files"][0]["kept"], serde_json::Value::Null);
    assert_eq!(j["groups"][0]["sha256"], r.groups[0].hash.as_str());
}

// ------------------------------------------------------------- removal

/// Audit records go to the temp folder; the kill switch is a temp path.
fn guard(t: &Tmp) {
    set_test_audit_log(Some(t.p("audit.log")));
    set_test_kill_switch(Some(t.p("kill")));
}

fn unguard() {
    set_test_audit_log(None);
    set_test_kill_switch(None);
}

fn three(t: &Tmp) -> Report {
    let a = content(6, MB + 3);
    put(&t.p("d/a"), &a);
    put(&t.p("d/b"), &a);
    put(&t.p("d/c"), &a);
    set_mtime(&t.p("d/a"), 3_000_000);
    set_mtime(&t.p("d/b"), 2_000_000);
    set_mtime(&t.p("d/c"), 1_000_000);
    let r = scan(&host(&ps(t, "d")), &opts(MB as u64), &Progress::default());
    assert_eq!(r.groups.len(), 1);
    r
}

#[test]
fn picked_copies_are_removed_and_one_stays() {
    let t = Tmp::new("rm");
    guard(&t);
    let r = three(&t);
    let g = &r.groups[0];
    assert!(g.copies[0].path.ends_with("/a"));
    let items = removal_items(g, &g.all_but(true)).unwrap();
    assert_eq!(items.len(), 2);
    for it in &items {
        assert_eq!(
            crate::fix::assess(it.clone()).safety,
            crate::fix::Safety::Risky
        );
        assert!(crate::auto::kind_of(it).is_none(), "never automatic");
        crate::cleanup::check(it).unwrap();
        apply(it).unwrap();
    }
    assert!(t.p("d/a").exists());
    assert!(!t.p("d/b").exists() && !t.p("d/c").exists());
    let audit = std::fs::read_to_string(t.p("audit.log")).unwrap();
    assert!(audit.contains("remove_duplicate("), "{audit}");
    // Picking every copy is refused before anything runs.
    let e = removal_items(g, &[0, 1, 2]).unwrap_err();
    assert!(e.contains("must stay"), "{e}");
    unguard();
}

#[test]
fn the_last_copy_is_never_removed() {
    let t = Tmp::new("last");
    guard(&t);
    let r = three(&t);
    let g = &r.groups[0];
    // Remove b keeping a, and a keeping b: whichever runs second finds
    // its kept copy gone and refuses.
    let keep_a = removal_items(g, &[1]).unwrap();
    let mut only_ab = g.clone();
    only_ab.copies.truncate(2);
    let keep_b = removal_items(&only_ab, &[0]).unwrap();
    apply(&keep_a[0]).unwrap();
    let e = apply(&keep_b[0]).unwrap_err();
    assert!(
        e.downcast_ref::<crate::util::Refused>().is_some(),
        "refused, not failed: {e:#}"
    );
    assert!(format!("{e:#}").contains("is gone"), "{e:#}");
    assert!(t.p("d/a").exists(), "the last copy stays");
    unguard();
}

#[test]
fn a_copy_changed_after_the_scan_is_not_removed() {
    let t = Tmp::new("changed");
    guard(&t);
    let r = three(&t);
    let g = &r.groups[0];
    let items = removal_items(g, &[1, 2]).unwrap();
    // b gets new content of the same size (new mtime).
    put(&t.p("d/b"), &content(8, MB + 3));
    let e = apply(&items[0]).unwrap_err();
    assert!(
        format!("{e:#}").contains("not the file that was planned"),
        "{e:#}"
    );
    assert!(t.p("d/b").exists());
    // b replaced by another file (new inode) with the old mtime: refused too.
    put(&t.p("d/b.new"), &content(6, MB + 3));
    set_mtime(&t.p("d/b.new"), 2_000_000);
    std::fs::rename(t.p("d/b.new"), t.p("d/b")).unwrap();
    assert!(apply(&items[0]).is_err());
    assert!(t.p("d/b").exists());
    // The copy that stays (a) changes: c is not removed.
    put(&t.p("d/a"), &content(9, MB + 3));
    let e = apply(&items[1]).unwrap_err();
    assert!(
        format!("{e:#}").contains("no longer has the same content"),
        "{e:#}"
    );
    assert!(t.p("d/c").exists());
    unguard();
}

#[test]
fn a_kept_copy_that_became_the_same_file_or_a_symlink_refuses() {
    let t = Tmp::new("same-inode");
    guard(&t);
    let r = three(&t);
    let g = &r.groups[0];
    let items = removal_items(g, &[1]).unwrap();
    // a is now a hard link to b: a is b, so nothing would stay.
    std::fs::remove_file(t.p("d/a")).unwrap();
    std::fs::hard_link(t.p("d/b"), t.p("d/a")).unwrap();
    let e = apply(&items[0]).unwrap_err();
    assert!(format!("{e:#}").contains("is the same file"), "{e:#}");
    assert!(t.p("d/b").exists());
    // a is a symlink to b.
    std::fs::remove_file(t.p("d/a")).unwrap();
    std::os::unix::fs::symlink(t.p("d/b"), t.p("d/a")).unwrap();
    let e = apply(&items[0]).unwrap_err();
    assert!(
        format!("{e:#}").contains("no longer a regular file"),
        "{e:#}"
    );
    assert!(t.p("d/b").exists());
    unguard();
}

#[test]
fn the_kill_switch_stops_removals() {
    let t = Tmp::new("kill");
    guard(&t);
    let r = three(&t);
    let items = removal_items(&r.groups[0], &[1]).unwrap();
    put(&t.p("kill"), b"");
    let e = apply(&items[0]).unwrap_err();
    assert!(format!("{e:#}").contains("disabled"), "{e:#}");
    assert!(t.p("d/b").exists());
    unguard();
}

#[test]
fn system_and_container_paths_are_refused_at_apply() {
    let fake = |path: &str| Removal::File {
        file: PlannedFile {
            path: path.into(),
            dev: 0,
            ino: 0,
            mtime: 0,
            size: 0,
            single_link: true,
        },
        keep: "/nonexistent-dux-test".into(),
        hash: String::new(),
    };
    for p in [
        "/usr/lib/x.so",
        "/etc/passwd",
        "/var/lib/docker/volumes/v/_data/f",
        "/var/lib/containerd/x",
        "/srv/app/data.sqlite",
        "/srv/nonexistent-dux-test/f",
    ] {
        let e = verify(Path::new(p), &fake(p)).unwrap_err();
        assert!(
            e.downcast_ref::<crate::util::Refused>().is_some(),
            "{p}: {e:#}"
        );
    }
    // A plan whose path does not match its action is an error.
    assert!(verify(Path::new("/srv/a"), &fake("/srv/b")).is_err());
}

#[test]
fn suggestions_keep_the_newest_copy() {
    let t = Tmp::new("sugg");
    let r = three(&t);
    let s = suggestions(&r);
    assert_eq!(s.len(), 2);
    for x in &s {
        assert_eq!(x.safety, crate::fix::Safety::Risky);
        assert!(x.title.contains("/d/a)"), "keeps the newest: {}", x.title);
    }
    assert_eq!(crate::fix::group(&s[0]), "Duplicates");
}

#[test]
fn progress_text_for_every_phase() {
    let p = Progress::default();
    p.walked.store(42, Ordering::Relaxed);
    assert_eq!(p.text(), "walking · 42 entries");
    p.phase.store(1, Ordering::Relaxed);
    assert!(p.text().contains("Docker"));
    p.phase.store(2, Ordering::Relaxed);
    p.read.store(1, Ordering::Relaxed);
    p.to_read.store(3, Ordering::Relaxed);
    assert!(
        p.text().starts_with("comparing · 1 of 3 files"),
        "{}",
        p.text()
    );
    // Without a terminal the progress thread is never started.
    p.phase.store(3, Ordering::Relaxed);
    show_progress(Arc::new(p));
}

#[test]
fn search_without_docker_and_unreadable_places() {
    let t = Tmp::new("search");
    let a = content(3, MB);
    put(&t.p("x"), &a);
    put(&t.p("y"), &a);
    let o = Options {
        root: t.s(),
        docker: false,
        ..opts(MB as u64)
    };
    let r = search(&o, &Progress::default());
    assert_eq!(r.root, t.s());
    assert_eq!(r.groups.len(), 1);
    assert!(r.images.is_empty() && r.docker_root.is_empty());
    // A place that does not exist is a note, not a failure.
    let mut places = host(&ps(&t, "missing"));
    places.push(Place {
        root: ps(&t, "gone-volume"),
        label: "volume gone".into(),
        kind: PlaceKind::Volume,
    });
    let r = scan(&places, &opts(MB as u64), &Progress::default());
    assert!(r.groups.is_empty());
    assert_eq!(r.notes.len(), 2, "{:?}", r.notes);
    assert!(
        r.notes[1].starts_with("volume gone not searched"),
        "{:?}",
        r.notes
    );
}

#[test]
fn docker_places_defaults_drivers_and_short_names() {
    let t = Tmp::new("dplaces");
    let anon = "ab".repeat(32);
    std::fs::create_dir_all(t.p("mnt")).unwrap();
    let report = crate::docker::Report {
        root_dir: String::new(),
        volumes: vec![
            crate::docker::Volume {
                name: "nfs".into(),
                driver: "nfs".into(),
                runtime: "docker",
                ..Default::default()
            },
            crate::docker::Volume {
                name: anon.clone(),
                driver: "local".into(),
                mountpoint: ps(&t, "mnt"),
                runtime: "docker",
                ..Default::default()
            },
            crate::docker::Volume {
                name: "dux-test-no-such-volume".into(),
                runtime: "docker",
                ..Default::default()
            },
        ],
        containers: vec![crate::docker::Container {
            name: "c".into(),
            id: "1".into(),
            runtime: "docker",
            ..Default::default()
        }],
        ..Default::default()
    };
    let places = docker_places(&report, |_, _| Some(ps(&t, "no-such-layer")));
    assert_eq!(places.len(), 1, "{places:?}");
    assert_eq!(places[0].label, format!("volume {}", &anon[..12]));
    assert_eq!(places[0].root, ps(&t, "mnt"));
    assert_eq!(short_name("named"), "named");
}

#[test]
fn image_dups_skip_untagged_rows_and_repeat_tags() {
    let img = |name: &str, id: &str, containers: u32| crate::docker::Image {
        name: name.into(),
        id: id.into(),
        runtime: "docker",
        size: 10,
        containers,
        ..Default::default()
    };
    let r = crate::docker::Report {
        images: vec![
            img("repo:<none>", "sha256:aaa", 0),
            img("<none>", "sha256:bbb", 0),
            img("noid:1", "sha256:", 0),
            img("a:1", "sha256:ccc", 0),
            img("a:1", "sha256:ccc", 2),
            img("a:2", "sha256:ccc", 1),
        ],
        ..Default::default()
    };
    let (d, dangling) = image_dups(&r);
    assert_eq!(dangling, (0, 0), "untagged but not dangling: not counted");
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].tags, vec!["a:1", "a:2"]);
    assert_eq!(d[0].containers, 2);
}

#[test]
fn kept_reasons_in_order() {
    let c = |path: &str, nlink: u64| Copy {
        path: path.into(),
        place: PlaceKind::Host,
        shown: path.into(),
        bytes: 1,
        size: 1,
        mtime: 0,
        uid: 0,
        owner: "root".into(),
        dev: 1,
        ino: 2,
        nlink,
        kept: None,
    };
    let none = HashSet::new();
    let why = |x: &Copy, open: &HashSet<(u64, u64)>, never: &[String]| kept_reason(x, open, never);
    assert_eq!(
        why(&c("/usr/lib/x", 1), &none, &[]).as_deref(),
        Some("system folder")
    );
    assert_eq!(
        why(&c("/var/lib/containerd/x", 1), &none, &[]).as_deref(),
        Some("system folder")
    );
    assert_eq!(
        why(&c("/srv/keep/x.bin", 1), &none, &["/srv/keep".into()]).as_deref(),
        Some("never-touch")
    );
    let open: HashSet<(u64, u64)> = [(1, 2)].into();
    assert_eq!(
        why(&c("/srv/x.bin", 1), &open, &[]).as_deref(),
        Some("open by a process")
    );
    assert_eq!(
        why(&c("/srv/x.bin", 3), &none, &[]).as_deref(),
        Some("has other hard links")
    );
    assert_eq!(why(&c("/srv/x.bin", 1), &none, &[]), None);
    assert!(under(b"/var/lib/docker", "/var/lib/docker/"));
    assert!(!under(b"/var/lib/dockerx", "/var/lib/docker"));
}

#[test]
fn reading_refuses_a_file_that_is_not_the_one_walked() {
    let t = Tmp::new("read");
    put(&t.p("f"), &content(1, 200_000));
    let m = std::fs::metadata(t.p("f")).unwrap();
    let found = |ino: u64, apparent: u64| FoundFile {
        path: ps(&t, "f"),
        bytes: 0,
        apparent,
        mtime: m.mtime(),
        uid: 0,
        dev: m.dev(),
        ino,
    };
    let p = Progress::default();
    assert!(edge_hash(&found(m.ino(), m.size()), &p).is_ok());
    assert_eq!(p.bytes_read.load(Ordering::Relaxed), 2 * EDGE);
    for f in [found(m.ino() + 1, m.size()), found(m.ino(), m.size() + 1)] {
        assert!(edge_hash(&f, &p).is_err());
        assert!(content_hash(&f, Some(&p)).is_err());
    }
    // A stopped search stops reading.
    p.cancel.store(true, Ordering::Relaxed);
    let e = content_hash(&found(m.ino(), m.size()), Some(&p)).unwrap_err();
    assert_eq!(e.to_string(), "stopped");
    // Symlinks are never followed.
    std::os::unix::fs::symlink(t.p("f"), t.p("l")).unwrap();
    assert!(open_ro(&ps(&t, "l")).is_err());
    assert_eq!(hex(&[0, 255]), "00ff");
}

#[test]
fn tag_checks_fail_closed_without_the_runtime() {
    let tag = Removal::Tag {
        runtime: "dux-no-such-runtime".into(),
        tag: "a:1".into(),
        id: "aaa".into(),
    };
    assert!(verify(Path::new("/var/lib/docker"), &tag).is_err());
    assert!(untag(&tag).is_err());
    let file = Removal::File {
        file: PlannedFile {
            path: "/srv/x".into(),
            dev: 0,
            ino: 0,
            mtime: 0,
            size: 0,
            single_link: true,
        },
        keep: "/srv/y".into(),
        hash: String::new(),
    };
    assert!(format!("{:#}", untag(&file).unwrap_err()).contains("not a tag"));
    assert_eq!(parse_image_tags("sha256:a notjson"), None);
}

#[test]
fn a_kept_copy_of_another_size_or_unreadable_refuses() {
    let t = Tmp::new("ksize");
    guard(&t);
    let r = three(&t);
    let g = &r.groups[0];
    let items = removal_items(g, &[1]).unwrap();
    // a (the copy that stays) grows.
    put(&t.p("d/a"), &content(6, MB + 4));
    let e = apply(&items[0]).unwrap_err();
    assert!(format!("{e:#}").contains("changed size"), "{e:#}");
    assert!(t.p("d/b").exists());
    // A picked index that does not exist.
    assert!(removal_items(g, &[7]).unwrap_err().contains("no such copy"));
    unguard();
}

#[test]
fn print_and_suggestions_cover_images_notes_and_long_lists() {
    let t = Tmp::new("print");
    let mut r = three(&t);
    // A kept copy stays in the suggestions.
    let mut g = r.groups[0].clone();
    g.copies[2].kept = Some("open by a process".into());
    let s = suggestions(&Report {
        groups: vec![g.clone()],
        ..Report::default()
    });
    assert_eq!(s.len(), 2);
    assert!(
        s.iter().all(|x| x.title.contains("/d/c)")),
        "{:?}",
        s.iter().map(|x| &x.title).collect::<Vec<_>>()
    );
    r.images = vec![ImageDup {
        runtime: "docker",
        id: "abcdef0123456789".into(),
        size: 100,
        containers: 0,
        tags: vec!["a:1".into(), "a:2".into(), "a:3".into()],
    }];
    r.docker_root = "/srv/docker".into();
    r.dangling = (2, 80);
    r.notes = vec!["a note".into()];
    r.stopped = true;
    let s = suggestions(&r);
    assert_eq!(s.len(), 2 + 2, "two copies and two extra tags");
    for _ in 0..11 {
        r.groups.push(g.clone());
    }
    print(&r, false, 80);
    print(&r, true, 80);
    let one = Report {
        groups: vec![g],
        ..Report::default()
    };
    print(&one, false, 10);
    let j = to_json(&r);
    assert_eq!(j["images"][0]["tags"][2], "a:3");
    assert_eq!(j["dangling"]["count"], 2);
}

#[test]
fn runtime_commands_for_tags_report_failures() {
    // Fixture programs stand in for the runtime: `echo` succeeds with
    // output that is not image-inspect output; `false` fails.
    let tag = |runtime: &str| Removal::Tag {
        runtime: runtime.into(),
        tag: "a:1".into(),
        id: "aaa".into(),
    };
    for echo in ["/bin/echo", "/usr/bin/echo"] {
        if Path::new(echo).exists() {
            let e = verify(Path::new("/var/lib/docker"), &tag(echo)).unwrap_err();
            assert!(format!("{e:#}").contains("unexpected"), "{e:#}");
            untag(&tag(echo)).unwrap();
            break;
        }
    }
    for f in ["/bin/false", "/usr/bin/false"] {
        if Path::new(f).exists() {
            assert!(verify(Path::new("/var/lib/docker"), &tag(f)).is_err());
            assert!(untag(&tag(f)).is_err());
            break;
        }
    }
}

#[test]
fn groups_with_no_copy_that_may_stay_offer_nothing() {
    let layer = |mtime: i64| Copy {
        path: format!("/l/{mtime}"),
        place: PlaceKind::Layer,
        shown: String::new(),
        bytes: 10,
        size: 10,
        mtime,
        uid: 0,
        owner: "root".into(),
        dev: 1,
        ino: mtime as u64,
        nlink: 1,
        kept: Some("container layer (read-only)".into()),
    };
    let g = Group {
        hash: "h".into(),
        size: 10,
        copies: vec![layer(1), layer(2)],
    };
    assert!(g.all_but(true).is_empty());
    let r = Report {
        groups: vec![g],
        places: vec![Place {
            root: "/l".into(),
            label: "container c".into(),
            kind: PlaceKind::Layer,
        }],
        ..Report::default()
    };
    assert!(suggestions(&r).is_empty());
    let j = to_json(&r);
    assert_eq!(j["places"][0]["label"], "container c");
    assert_eq!(j["groups"][0]["files"][0]["place"], "container");
}
