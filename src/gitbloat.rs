//! Git repository bloat in `dux projects`: loose objects, extra packs and
//! garbage counted from the object store itself (the `git count-objects -v`
//! fields, read without running git as root inside someone's repository),
//! and a CAUTION `git gc` run as the repository's owner through `runuser`.
//! `gc` is refused while a rebase, merge, cherry-pick or revert is in
//! progress or a git lock file is held; the never-touch list applies to the
//! `.git` folder (DUX_SCOPE) like every other command.

use crate::cleanup::{Action, Item};
use crate::fix::{Safety, Suggestion};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The `git count-objects -v` fields (sizes in KiB, like git prints them).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjStats {
    pub count: u64,
    pub size_kib: u64,
    pub packs: u64,
    pub size_pack_kib: u64,
    pub garbage: u64,
    pub size_garbage_kib: u64,
}

/// Parse `git count-objects -v` output: the contract [`stats_from_gitdir`]
/// is tested against (fixtures and, where git exists, a real repository).
#[cfg(test)]
pub fn parse_count_objects(text: &str) -> Result<ObjStats, String> {
    let mut s = ObjStats::default();
    let mut seen = 0;
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| "count-objects line without ':'".to_string())?;
        let n: u64 = v
            .trim()
            .parse()
            .map_err(|_| format!("count-objects {k} is not a number"))?;
        match k.trim() {
            "count" => s.count = n,
            "size" => s.size_kib = n,
            "packs" => s.packs = n,
            "size-pack" => s.size_pack_kib = n,
            "garbage" => s.garbage = n,
            "size-garbage" => s.size_garbage_kib = n,
            "in-pack" | "prune-packable" => {}
            _ => return Err(format!("unknown count-objects field {k}")),
        }
        seen += 1;
    }
    if seen < 4 {
        return Err("count-objects output incomplete".into());
    }
    Ok(s)
}

fn hex(s: &str, len: &[usize]) -> bool {
    len.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn kib(m: &std::fs::Metadata) -> u64 {
    m.blocks().saturating_mul(512) / 1024
}

/// Count loose objects, packs and garbage like `git count-objects -v`.
/// Never follows symlinks; `None` when the object store cannot be read.
pub fn stats_from_gitdir(gitdir: &Path) -> Option<ObjStats> {
    let objects = gitdir.join("objects");
    let md = std::fs::symlink_metadata(&objects).ok()?;
    if !md.is_dir() || md.file_type().is_symlink() {
        return None;
    }
    let mut s = ObjStats::default();
    for e in std::fs::read_dir(&objects).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !hex(&name, &[2]) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(e.path()) else {
            continue;
        };
        for o in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(o.path()) else {
                continue;
            };
            if !m.is_file() {
                continue;
            }
            if hex(&o.file_name().to_string_lossy(), &[38, 62]) {
                s.count += 1;
                s.size_kib += kib(&m);
            } else {
                s.garbage += 1;
                s.size_garbage_kib += kib(&m);
            }
        }
    }
    let pack = objects.join("pack");
    if let Ok(rd) = std::fs::read_dir(&pack) {
        let names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        for n in &names {
            let Ok(m) = std::fs::symlink_metadata(pack.join(n)) else {
                continue;
            };
            if !m.is_file() {
                continue;
            }
            let stem = n.rsplit_once('.').map(|(a, _)| a).unwrap_or(n);
            let ext = n.rsplit_once('.').map(|(_, b)| b).unwrap_or("");
            let has = |e: &str| names.contains(&format!("{stem}.{e}"));
            match ext {
                "pack" if stem.starts_with("pack-") && has("idx") => {
                    s.packs += 1;
                    s.size_pack_kib += kib(&m);
                }
                "idx" if stem.starts_with("pack-") && has("pack") => s.size_pack_kib += kib(&m),
                "keep" | "promisor" | "rev" | "bitmap" | "mtimes" if has("pack") => {}
                _ => {
                    s.garbage += 1;
                    s.size_garbage_kib += kib(&m);
                }
            }
        }
    }
    Some(s)
}

/// About what `git gc` frees: loose objects shrink to deltas in a pack
/// (most of their size) and old garbage goes. An estimate, never exact.
pub fn reclaim_estimate(s: &ObjStats) -> u64 {
    let loose = s.size_kib.saturating_mul(1024);
    let garbage = s.size_garbage_kib.saturating_mul(1024);
    garbage.saturating_add(loose / 4 * 3)
}

/// Worth a gc: git's own auto thresholds (6700 loose objects, 50 packs) or
/// at least 128 MiB likely to be freed.
pub fn worth_gc(s: &ObjStats) -> bool {
    s.count >= 6700 || s.packs >= 50 || reclaim_estimate(s) >= 128 << 20
}

/// Why `git gc` must not run now, if anything.
pub fn busy_reason(gitdir: &Path) -> Option<String> {
    for (f, why) in [
        ("rebase-merge", "a rebase is in progress"),
        ("rebase-apply", "a rebase or am is in progress"),
        ("MERGE_HEAD", "a merge is in progress"),
        ("CHERRY_PICK_HEAD", "a cherry-pick is in progress"),
        ("REVERT_HEAD", "a revert is in progress"),
        ("BISECT_LOG", "a bisect is in progress"),
        ("index.lock", "another git process holds index.lock"),
        ("HEAD.lock", "another git process holds HEAD.lock"),
        (
            "packed-refs.lock",
            "another git process holds packed-refs.lock",
        ),
        ("gc.pid", "a git gc is already running"),
    ] {
        if std::fs::symlink_metadata(gitdir.join(f)).is_ok() {
            return Some(why.into());
        }
    }
    None
}

fn name_by_id(file: &str, id: u32) -> Option<(String, String)> {
    let t = std::fs::read_to_string(file).ok()?;
    t.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 3 && f[2].parse::<u32>().ok() == Some(id))
            .then(|| (f[0].to_string(), f.get(5).unwrap_or(&"").to_string()))
    })
}

fn uid_of_user(name: &str) -> Option<u32> {
    let t = std::fs::read_to_string("/etc/passwd").ok()?;
    t.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 3 && f[0] == name)
            .then(|| f[2].parse().ok())
            .flatten()
    })
}

fn real_gitdir(repo: &Path) -> Option<(PathBuf, std::fs::Metadata)> {
    let g = repo.join(".git");
    let m = std::fs::symlink_metadata(&g).ok()?;
    (m.is_dir() && !m.file_type().is_symlink()).then_some((g, m))
}

/// `runuser -u OWNER -g GROUP -- env HOME=.. DUX_SCOPE=<.git> git -C REPO gc`
/// with the owner and group of the `.git` folder.
pub fn gc_action(repo: &Path) -> Result<Action, String> {
    let (gitdir, m) = real_gitdir(repo).ok_or("not a repository with a real .git folder")?;
    let (user, home) =
        name_by_id("/etc/passwd", m.uid()).ok_or("the repository owner has no account")?;
    let git = crate::util::which("git").ok_or("git is not installed")?;
    let mut args = vec!["-u".to_string(), user];
    if let Some((group, _)) = name_by_id("/etc/group", m.gid()) {
        args.extend(["-g".to_string(), group]);
    }
    args.extend([
        "--".to_string(),
        "env".into(),
        format!("HOME={home}"),
        format!("DUX_SCOPE={}", gitdir.display()),
        git.to_string_lossy().into_owned(),
        "-C".into(),
        repo.to_string_lossy().into_owned(),
        "gc".into(),
        "--quiet".into(),
    ]);
    Ok(Action::Run {
        program: "runuser".into(),
        args,
    })
}

/// The repository a `git gc` action targets, if this is one.
pub fn gc_repo(action: &Action) -> Option<(String, PathBuf)> {
    let Action::Run { program, args } = action else {
        return None;
    };
    if program != "runuser" || args.last().map(String::as_str) != Some("--quiet") {
        return None;
    }
    let n = args.len();
    if n < 4 || args[n - 2] != "gc" || args[n - 4] != "-C" {
        return None;
    }
    let user = args.get(1)?.clone();
    Some((user, PathBuf::from(&args[n - 3])))
}

/// Run-time check `cleanup::apply` makes before a `git gc`: still a real
/// repository owned by the user it runs as, and nothing in progress.
pub fn precheck(action: &Action) -> anyhow::Result<()> {
    let Some((user, repo)) = gc_repo(action) else {
        return Ok(());
    };
    let real = real_gitdir(&repo);
    crate::refuse_unless!(
        real.is_some(),
        "{} is no longer a repository; skipped",
        repo.display()
    );
    let Some((gitdir, m)) = real else {
        return Ok(());
    };
    crate::refuse_unless!(
        uid_of_user(&user) == Some(m.uid()),
        "{} changed owner since it was planned; skipped",
        repo.display()
    );
    let busy = busy_reason(&gitdir);
    crate::refuse_unless!(
        busy.is_none(),
        "{}: {}; git gc skipped",
        repo.display(),
        busy.unwrap_or_default()
    );
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Bloat {
    pub repo: String,
    pub stats: ObjStats,
    pub estimate: u64,
    pub busy: Option<String>,
}

/// Repositories among the biggest `limit` git histories worth a gc.
pub fn scan(projects: &[crate::insight::Project], limit: usize) -> Vec<Bloat> {
    let mut v: Vec<&crate::insight::Project> = projects.iter().filter(|p| p.git > 0).collect();
    v.sort_by_key(|p| std::cmp::Reverse(p.git));
    let mut out = Vec::new();
    for p in v.into_iter().take(limit) {
        let repo = Path::new(&p.path);
        if crate::protect::check(repo).is_err() {
            continue;
        }
        let Some((gitdir, _)) = real_gitdir(repo) else {
            continue;
        };
        let Some(stats) = stats_from_gitdir(&gitdir) else {
            continue;
        };
        if worth_gc(&stats) {
            out.push(Bloat {
                repo: p.path.clone(),
                estimate: reclaim_estimate(&stats),
                busy: busy_reason(&gitdir),
                stats,
            });
        }
    }
    out.sort_by_key(|b| std::cmp::Reverse(b.estimate));
    out
}

/// The CAUTION `git gc` suggestion; a manual note while busy.
pub fn suggestion(b: &Bloat) -> Suggestion {
    let s = &b.stats;
    let why = format!(
        "count-objects: count {} (size {} KiB), packs {} (size-pack {} KiB), garbage {} (size-garbage {} KiB). git gc packs loose objects and prunes unreachable ones older than 2 weeks, as the repository owner.",
        s.count, s.size_kib, s.packs, s.size_pack_kib, s.garbage, s.size_garbage_kib
    );
    let undo =
        "Not needed: reachable history is kept; unreachable objects younger than 2 weeks stay.";
    let title = format!("git gc in {}", b.repo);
    match (&b.busy, gc_action(Path::new(&b.repo))) {
        (None, Ok(action)) => crate::fix::suggestion(
            Safety::Caution,
            title.clone(),
            &why,
            undo,
            b.estimate,
            Some(Item {
                level: 3,
                what: title,
                action,
                frees: b.estimate,
                provenance: crate::cleanup::Provenance::Unprovenanced,
            }),
            None,
        ),
        (busy, other) => crate::fix::suggestion(
            Safety::Caution,
            title,
            &why,
            undo,
            b.estimate,
            None,
            Some(format!(
                "not now: {}; later run `git gc` in {} as its owner",
                busy.clone()
                    .unwrap_or_else(|| other.err().unwrap_or_default()),
                b.repo
            )),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dux-gitb-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn count_objects_fixture() {
        let t = "count: 8123\nsize: 412345\nin-pack: 120034\npacks: 3\nsize-pack: 901234\nprune-packable: 12\ngarbage: 2\nsize-garbage: 51200\n";
        let s = parse_count_objects(t).unwrap();
        assert_eq!(s.count, 8123);
        assert_eq!(s.size_garbage_kib, 51200);
        assert!(worth_gc(&s));
        assert_eq!(reclaim_estimate(&s), 51200 * 1024 + 412345 * 1024 / 4 * 3);
        assert!(parse_count_objects("count: x\n").is_err());
        assert!(parse_count_objects("bogus: 1\ncount: 1\nsize: 1\npacks: 1\n").is_err());
        let small = parse_count_objects(
            "count: 10\nsize: 40\npacks: 1\nsize-pack: 100\ngarbage: 0\nsize-garbage: 0\n",
        )
        .unwrap();
        assert!(!worth_gc(&small));
    }

    #[test]
    fn native_stats_match_real_git_count_objects() {
        let Some(git) = crate::util::which("git") else {
            return;
        };
        let repo = tmp("parity");
        let run = |args: &[&str]| {
            std::process::Command::new(&git)
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &repo)
                .output()
                .unwrap()
        };
        assert!(run(&["init", "-q"]).status.success());
        for i in 0..20 {
            std::fs::write(
                repo.join(format!("f{i}")),
                format!("content {i}\n").repeat(500),
            )
            .unwrap();
        }
        assert!(run(&["add", "-A"]).status.success());
        let out = run(&["count-objects", "-v"]);
        let theirs = parse_count_objects(&String::from_utf8_lossy(&out.stdout)).unwrap();
        let ours = stats_from_gitdir(&repo.join(".git")).unwrap();
        assert_eq!(ours.count, theirs.count);
        assert_eq!(ours.size_kib, theirs.size_kib);
        assert_eq!(ours.packs, theirs.packs);
        assert_eq!(ours.garbage, theirs.garbage);
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn native_stats_and_busy_refusals() {
        let repo = tmp("repo");
        let g = repo.join(".git");
        std::fs::create_dir_all(g.join("objects/ab")).unwrap();
        std::fs::create_dir_all(g.join("objects/pack")).unwrap();
        std::fs::write(g.join("objects/ab").join("c".repeat(38)), vec![b'x'; 8192]).unwrap();
        std::fs::write(g.join("objects/ab/tmp_obj_x"), vec![b'x'; 4096]).unwrap();
        std::fs::write(g.join("objects/pack/pack-1.pack"), vec![b'x'; 8192]).unwrap();
        std::fs::write(g.join("objects/pack/pack-1.idx"), vec![b'x'; 4096]).unwrap();
        std::fs::write(g.join("objects/pack/tmp_pack_abc"), vec![b'x'; 4096]).unwrap();
        let s = stats_from_gitdir(&g).unwrap();
        assert_eq!(s.count, 1);
        assert_eq!(s.packs, 1);
        assert_eq!(s.garbage, 2);
        assert!(s.size_kib >= 8);
        assert_eq!(busy_reason(&g), None);
        for f in ["index.lock", "MERGE_HEAD", "rebase-merge"] {
            let p = g.join(f);
            if f == "rebase-merge" {
                std::fs::create_dir_all(&p).unwrap();
            } else {
                std::fs::write(&p, b"").unwrap();
            }
            assert!(busy_reason(&g).is_some(), "{f} must refuse");
            if f == "rebase-merge" {
                std::fs::remove_dir_all(&p).unwrap();
            } else {
                std::fs::remove_file(&p).unwrap();
            }
        }
        // The action runs as the .git owner, scoped to .git, ends in gc.
        if let Ok(a) = gc_action(&repo) {
            let (user, r) = gc_repo(&a).unwrap();
            assert_eq!(r, repo);
            assert!(!user.is_empty());
            let Action::Run { program, args } = &a else {
                unreachable!()
            };
            assert_eq!(program, "runuser");
            assert!(args.contains(&format!("DUX_SCOPE={}", g.display())));
            assert_eq!(
                crate::protect::command_scope(program, args),
                Some(vec![g.clone()])
            );
            assert!(precheck(&a).is_ok());
            std::fs::write(g.join("index.lock"), b"").unwrap();
            assert!(
                precheck(&a).is_err(),
                "held index.lock refuses at apply time"
            );
            std::fs::remove_file(g.join("index.lock")).unwrap();
        }
        // A symlinked .git is never a target.
        let other = tmp("link");
        std::os::unix::fs::symlink(&g, other.join(".git")).unwrap();
        assert!(gc_action(&other).is_err());
        assert!(precheck(&Action::Run {
            program: "runuser".into(),
            args: vec![
                "-u".into(),
                "x".into(),
                "--".into(),
                "env".into(),
                "git".into(),
                "-C".into(),
                other.to_string_lossy().into(),
                "gc".into(),
                "--quiet".into()
            ]
        })
        .is_err());
        // Unrelated actions pass through.
        assert!(precheck(&Action::Run {
            program: "journalctl".into(),
            args: vec![]
        })
        .is_ok());
        std::fs::remove_dir_all(&repo).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
    }

    fn project(path: &Path, git: u64) -> crate::insight::Project {
        crate::insight::Project {
            path: path.to_string_lossy().into_owned(),
            kinds: vec![],
            total: git,
            artifacts: 0,
            artifact_dirs: vec![],
            git,
            last_activity: 0,
            name: String::new(),
            description: String::new(),
            branch: None,
            remote: None,
            components: vec![],
        }
    }

    #[test]
    fn odd_object_stores_and_count_objects_text() {
        assert!(parse_count_objects("count: 1\nsize: 1\n").is_err());
        assert!(parse_count_objects("no colon\n").is_err());
        let repo = tmp("odd");
        let g = repo.join(".git");
        // No objects folder, then objects as a file: unreadable.
        std::fs::create_dir_all(&g).unwrap();
        assert_eq!(stats_from_gitdir(&g), None);
        std::fs::write(g.join("objects"), b"").unwrap();
        assert_eq!(stats_from_gitdir(&g), None);
        std::fs::remove_file(g.join("objects")).unwrap();
        let o = g.join("objects");
        std::fs::create_dir_all(o.join("ab/sub")).unwrap();
        std::fs::write(o.join("cd"), b"a file named like a fan-out folder").unwrap();
        std::fs::write(o.join("info"), b"").unwrap();
        std::fs::create_dir_all(o.join("pack/pack-2.idx")).unwrap();
        std::fs::write(o.join("pack/pack-3.pack"), vec![b'x'; 4096]).unwrap();
        std::fs::write(o.join("pack/pack-4.pack"), vec![b'x'; 4096]).unwrap();
        std::fs::write(o.join("pack/pack-4.idx"), vec![b'x'; 4096]).unwrap();
        std::fs::write(o.join("pack/pack-4.keep"), b"").unwrap();
        std::fs::write(o.join("pack/README"), b"").unwrap();
        let s = stats_from_gitdir(&g).unwrap();
        assert_eq!(s.count, 0, "folders inside fan-out are not objects");
        assert_eq!(s.packs, 1, "a pack without its index is garbage");
        assert_eq!(s.garbage, 2, "pack-3.pack and README: {s:?}");
        std::fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn scan_finds_repositories_worth_a_gc_and_suggests_it() {
        let big = tmp("scan-big");
        let small = tmp("scan-small");
        let plain = tmp("scan-plain");
        for (repo, packs) in [(&big, 50), (&small, 1)] {
            let pack = repo.join(".git/objects/pack");
            std::fs::create_dir_all(&pack).unwrap();
            for i in 0..packs {
                std::fs::write(pack.join(format!("pack-{i}.pack")), b"p").unwrap();
                std::fs::write(pack.join(format!("pack-{i}.idx")), b"i").unwrap();
            }
        }
        let projects = vec![
            project(&big, 3),
            project(&small, 2),
            project(&plain, 1),
            project(&big.join("nogit"), 0),
        ];
        let found = scan(&projects, 10);
        if crate::protect::check(&big).is_err() {
            return;
        }
        assert_eq!(found.len(), 1, "{found:?}");
        let b = &found[0];
        assert_eq!(b.repo, big.to_string_lossy());
        assert_eq!(b.stats.packs, 50);
        assert!(b.busy.is_none());
        assert!(scan(&projects, 0).is_empty(), "limit applies");

        let s = suggestion(b);
        assert_eq!(s.safety, Safety::Caution);
        assert!(s.why.contains("packs 50"), "{}", s.why);
        match gc_action(&big) {
            Ok(_) => {
                let it = s.item.as_ref().expect("a gc item");
                assert_eq!(it.frees, b.estimate);
                assert!(s.manual.is_none());
            }
            Err(e) => {
                assert!(s.item.is_none());
                assert!(s.manual.as_deref().unwrap().contains(&e), "{:?}", s.manual);
            }
        }
        // Busy: a manual note naming why, never an item.
        let mut busy = b.clone();
        busy.busy = Some("a merge is in progress".into());
        let s = suggestion(&busy);
        assert!(s.item.is_none());
        assert!(s.manual.unwrap().contains("a merge is in progress"));
        for d in [big, small, plain] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn precheck_refuses_a_new_owner_and_ignores_other_shapes() {
        let run = |args: &[&str]| Action::Run {
            program: "runuser".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(gc_repo(&run(&["gc", "--quiet"])), None, "too short");
        assert_eq!(
            gc_repo(&run(&["-u", "x", "-C", "/r", "fetch", "--quiet"])),
            None
        );
        assert_eq!(
            gc_repo(&run(&["-u", "x", "-X", "/r", "gc", "--quiet"])),
            None
        );
        assert_eq!(gc_repo(&run(&["-u", "x", "-C", "/r", "gc"])), None);
        assert!(gc_repo(&Action::Run {
            program: "sh".into(),
            args: vec!["--quiet".into()]
        })
        .is_none());
        let repo = tmp("owner");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let r = repo.to_string_lossy().into_owned();
        // An account that does not exist never owns the repository.
        let e = precheck(&run(&[
            "-u",
            "dux-no-such-user",
            "--",
            "git",
            "-C",
            &r,
            "gc",
            "--quiet",
        ]))
        .unwrap_err();
        assert!(format!("{e:#}").contains("changed owner"), "{e:#}");
        assert_eq!(uid_of_user("dux-no-such-user"), None);
        std::fs::remove_dir_all(&repo).unwrap();
    }
}
