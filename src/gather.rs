//! One shared snapshot of everything dux knows about a host, for `dux ui`
//! and `dux web`: disks, the folder tree, logs, biggest files, projects,
//! apps, Docker, and one combined, rated fix list.

use crate::cleanup::{self, Action, Item};
use crate::fix::{self, Safety, Suggestion};
use crate::insight::{self, LogFile, Project};
use crate::util::CommandExt;
use crate::walker::{self, FileView, FoundFile, Tree, WalkOptions};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Disk {
    pub path: String,
    pub fstype: String,
    pub usage: crate::sentinel::Usage,
}

#[derive(Default)]
pub struct Gathered {
    pub at: i64,
    pub disks: Vec<Disk>,
    pub tree: Option<Tree>,
    pub logs: Vec<LogFile>,
    pub journal_bytes: Option<u64>,
    pub biggest: Vec<FoundFile>,
    pub projects: Vec<Project>,
    pub apps: Vec<(String, String, u64, i64)>,
    pub docker: Option<crate::docker::Report>,
    pub fixes: Vec<Suggestion>,
    pub services: Vec<ServiceUse>,
    /// Files the cleanup catalog matched by name (leftovers, backups, dumps).
    pub leftovers: Vec<FoundFile>,
    pub errors: Vec<String>,
    /// Set when the tree came from the sentinel's snapshot: when that walk started.
    pub snapshot_at: Option<i64>,
    /// Log rotation: rules of big logs, rotated logs to compress.
    pub rotation: Option<crate::logrotate::Report>,
}

/// Disk use of one running systemd service: its data folders and logs.
#[derive(Clone, Debug, Default)]
pub struct ServiceUse {
    pub name: String,
    pub folders: Vec<(String, u64)>,
    pub logs: u64,
    pub total: u64,
}

fn running_services() -> Vec<String> {
    let Ok(out) = crate::util::command("systemctl")
        .args([
            "list-units",
            "--type=service",
            "--state=running",
            "--no-legend",
            "--plain",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .capped_output(std::time::Duration::from_secs(30), 8 << 20)
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| u.ends_with(".service"))
        .map(str::to_string)
        .collect()
}

/// Where a service's data usually lives, by its name ("mysqld" -> mysql).
fn service_bases(unit: &str) -> Vec<String> {
    let base = unit.trim_end_matches(".service");
    let base = base.split('@').next().unwrap_or(base);
    let mut v = vec![base.to_string()];
    for suffix in ["d", "-server", "-agent", "-daemon"] {
        if let Some(b) = base.strip_suffix(suffix).filter(|b| b.len() >= 3) {
            v.push(b.to_string());
        }
    }
    v
}

pub fn services(units: &[String], tree: &Tree, logs: &[LogFile]) -> Vec<ServiceUse> {
    let root = tree.root_path.trim_end_matches('/');
    let mut out = Vec::new();
    for unit in units {
        let bases = service_bases(unit);
        let mut s = ServiceUse {
            name: unit.trim_end_matches(".service").to_string(),
            ..ServiceUse::default()
        };
        for b in &bases {
            for dir in ["/var/lib", "/var/cache", "/srv", "/opt"] {
                let p = format!("{dir}/{b}");
                if s.folders.iter().any(|(q, _)| *q == p) {
                    continue;
                }
                let Some(rel) = p.strip_prefix(root).map(|r| r.trim_start_matches('/')) else {
                    continue;
                };
                if let Some(n) = tree.root.find(rel).filter(|n| n.total_bytes > 0) {
                    s.folders.push((p, n.total_bytes));
                }
            }
        }
        s.logs = logs
            .iter()
            .filter(|l| {
                l.service.as_deref() == Some(unit.as_str())
                    || bases
                        .iter()
                        .any(|b| l.path.starts_with(&format!("/var/log/{b}/")))
            })
            .map(|l| l.bytes)
            .sum();
        s.total = s.folders.iter().map(|(_, b)| b).sum::<u64>() + s.logs;
        if s.total >= 1 << 20 {
            out.push(s);
        }
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.total));
    out
}

pub fn disks() -> Vec<Disk> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    crate::sentinel::parse_mountinfo(&text)
        .into_iter()
        .filter_map(|m| {
            crate::sentinel::statvfs(&m.path).ok().map(|u| Disk {
                path: m.path,
                fstype: m.fstype,
                usage: u,
            })
        })
        .collect()
}

/// Rated fixes for logs: rotated copies (SAFE), big active text logs (CAUTION),
/// an oversized journal (SAFE vacuum). Binary and protected logs are skipped.
/// Is this a "compress rotated log" suggestion for a file already offered
/// for removal?
fn compress_of_removed(
    x: &Suggestion,
    removed: &std::collections::HashSet<std::path::PathBuf>,
) -> bool {
    matches!(
        x.item.as_ref().map(|i| &i.action),
        Some(Action::Log(crate::logops::LogOp::Compress { file })) if removed.contains(&file.path)
    )
}

pub fn log_fixes(logs: &[LogFile], journal: Option<u64>) -> Vec<Suggestion> {
    let mut s = Vec::new();
    if let Some(j) = journal.filter(|j| *j > 1 << 30) {
        s.push(fix::assess(Item {
            level: 1,
            what: format!(
                "shrink the systemd journal from {} to 1 GiB",
                crate::util::human(j as i64)
            ),
            action: Action::Run {
                program: "journalctl".into(),
                args: vec!["--vacuum-size=1G".into()],
            },
            provenance: crate::cleanup::Provenance::JournalVacuum,
            frees: j - (1 << 30),
        }));
    }
    for l in logs
        .iter()
        .filter(|l| !l.protected && !cleanup::is_binary_log(std::path::Path::new(&l.path)))
    {
        if l.rotated && l.writer.is_none() {
            let item = Item {
                level: 2,
                what: format!("remove rotated log {}", l.path),
                action: Action::Remove {
                    path: l.path.clone().into(),
                },
                provenance: crate::cleanup::Provenance::RotatedLog,
                frees: l.bytes,
            };
            s.push(fix::suggestion(
                Safety::Safe,
                item.what.clone(),
                "An old rotated copy; the active log is untouched.",
                "Not needed unless investigating that period.",
                l.bytes,
                Some(item),
                None,
            ));
        } else if !l.rotated && l.bytes >= 50 << 20 {
            s.push(fix::assess(Item {
                level: 2,
                what: format!("truncate {} (keep its last 10 MiB)", l.path),
                action: Action::TailAndTruncate {
                    path: l.path.clone().into(),
                    keep: 10 << 20,
                },
                provenance: crate::cleanup::Provenance::LogTail,
                frees: l.bytes.saturating_sub(10 << 20),
            }));
        }
    }
    s
}

/// Gather everything. `progress` counts walked entries for display.
/// The files every report needs from a walk: logs of 10 MiB or more, files
/// of 50 MiB or more, and leftover files the catalog knows. The sentinel's
/// walk collects the same set into its snapshot (spec CACHE-1).
pub fn report_walk_options(progress: Option<Arc<AtomicU64>>) -> WalkOptions {
    use crate::catalog::FileRule;
    // Dumps and backups under 1 MiB are never worth cleaning (schema files in
    // repositories are .sql too); in a web root they still matter, as a leak.
    let web: Vec<Vec<u8>> = crate::catalog::web_roots()
        .into_iter()
        .map(|w| w.into_bytes())
        .collect();
    WalkOptions {
        filter: Some(Box::new(move |f: &FileView| {
            if (f.bytes >= 10 << 20 && insight::is_log(f.dir, f.name)) || f.bytes >= 50 << 20 {
                return true;
            }
            match crate::catalog::file_rule(f.dir, f.name) {
                None => false,
                Some(FileRule::Dump | FileRule::Backup | FileRule::CmsBackup)
                    if f.bytes < 1 << 20 =>
                {
                    web.iter().any(|w| {
                        f.dir.starts_with(w)
                            && (f.dir.len() == w.len() || f.dir.get(w.len()) == Some(&b'/'))
                    })
                }
                Some(_) => true,
            }
        })),
        max_found: 300_000,
        progress,
        ..Default::default()
    }
}

/// Everything dux reports about `root`. Never fails as a whole: a failed
/// walk leaves `tree` as None with a `walk <root>: ...` line in `errors`
/// (callers that need the tree treat that as an error), while Docker and
/// other collector failures are advisory lines in `errors` only.
pub fn gather(root: &str, threads: usize, progress: Option<Arc<AtomicU64>>) -> Gathered {
    gather_with(root, threads, progress, 10)
}

/// `gather` with a walk now, never the snapshot (a rescan, or after a cleanup).
pub fn gather_fresh(root: &str, threads: usize, progress: Option<Arc<AtomicU64>>) -> Gathered {
    gather_opts(root, threads, progress, 10, false)
}

/// `gather`, offering build output of projects idle `stale_days` or more.
pub fn gather_with(
    root: &str,
    threads: usize,
    progress: Option<Arc<AtomicU64>>,
    stale_days: u64,
) -> Gathered {
    gather_opts(root, threads, progress, stale_days, true)
}

/// Stack for one gather: it calls every collector (walk, logs, projects,
/// Docker, the cleanup plan) from one deep frame, which in a debug build
/// needs more than the 2 MiB a spawned thread (dux web's refresh, tests)
/// gets by default.
const GATHER_STACK: usize = 16 << 20;

fn gather_opts(
    root: &str,
    threads: usize,
    progress: Option<Arc<AtomicU64>>,
    stale_days: u64,
    use_snapshot: bool,
) -> Gathered {
    std::thread::scope(|s| {
        let worker = std::thread::Builder::new()
            .name("dux-gather".into())
            .stack_size(GATHER_STACK)
            .spawn_scoped(s, || {
                gather_on_this_thread(root, threads, progress, stale_days, use_snapshot)
            });
        match worker {
            Ok(h) => h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            // No thread to be had: gather here rather than not at all.
            Err(_) => gather_on_this_thread(root, threads, None, stale_days, use_snapshot),
        }
    })
}

fn gather_on_this_thread(
    root: &str,
    threads: usize,
    progress: Option<Arc<AtomicU64>>,
    stale_days: u64,
    use_snapshot: bool,
) -> Gathered {
    let canonical = walker::canonical_root(root);
    let root = canonical.as_str();
    let mut g = Gathered {
        at: crate::util::now_secs(),
        disks: disks(),
        ..Gathered::default()
    };
    // The sentinel's snapshot when it is young enough (spec CACHE-3).
    let snap = if use_snapshot {
        crate::cache::load(root, g.at)
    } else {
        None
    };
    let walked = match snap {
        Some(c) => {
            g.snapshot_at = Some(c.at);
            Ok((c.tree, c.found))
        }
        None => walker::walk_with(root, threads, report_walk_options(progress)),
    };
    match walked {
        Ok((tree, found)) => {
            let (leftovers, found): (Vec<FoundFile>, Vec<FoundFile>) =
                found.into_iter().partition(|f| {
                    let (dir, name) = f.path.rsplit_once('/').unwrap_or(("", &f.path));
                    crate::catalog::file_rule(dir.as_bytes(), name.as_bytes()).is_some()
                });
            g.leftovers = leftovers;
            let (logs, big): (Vec<FoundFile>, Vec<FoundFile>) = found.into_iter().partition(|f| {
                let (dir, name) = f.path.rsplit_once('/').unwrap_or(("", &f.path));
                f.bytes >= 10 << 20 && insight::is_log(dir.as_bytes(), name.as_bytes())
            });
            g.logs = insight::logs_from_found(logs);
            g.rotation = Some(crate::logrotate::check_host(root, &g.logs));
            g.journal_bytes = (root == "/").then(cleanup::journal_usage).flatten();
            let mut big = big;
            big.sort_by_key(|f| std::cmp::Reverse(f.bytes));
            big.truncate(50);
            g.biggest = big;
            g.projects = insight::projects(&tree);
            g.apps = insight::apps(&tree);
            g.services = services(&running_services(), &tree, &g.logs);
            g.tree = Some(tree);
        }
        Err(e) => g.errors.push(format!("walk {root}: {e:#}")),
    }
    match crate::docker::collect() {
        Ok(r) => {
            g.errors.extend(r.warnings.iter().cloned());
            g.docker = Some(r);
        }
        Err(e) => g.errors.push(format!("docker: {e:#}")),
    }
    // One combined fix list.
    let used = g
        .disks
        .iter()
        .find(|d| d.path == "/")
        .map(|d| d.usage.used_pct())
        .unwrap_or(0.0);
    let mut fixes: Vec<Suggestion> = cleanup::plan(&cleanup::Options {
        level: 3,
        used_pct: used,
        ..cleanup::Options::default()
    })
    .into_iter()
    .filter(|i| {
        !matches!(
            i.action,
            Action::Remove { .. } | Action::TailAndTruncate { .. }
        )
    })
    .map(fix::assess)
    .collect();
    let has_journal_fix = fixes.iter().any(|f| f.title.contains("journal"));
    fixes.extend(
        log_fixes(&g.logs, g.journal_bytes)
            .into_iter()
            .filter(|s| !(has_journal_fix && s.title.starts_with("shrink the systemd journal"))),
    );
    if let Some(r) = &g.rotation {
        // A rotated copy already offered for removal is not also offered for
        // compressing: picking both would do one and skip the other.
        let removed: std::collections::HashSet<std::path::PathBuf> = fixes
            .iter()
            .filter_map(|x| x.item.as_ref())
            .flat_map(|i| match &i.action {
                Action::Remove { path } => vec![path.clone()],
                Action::RemoveFiles { paths } => paths.iter().map(|f| f.path.clone()).collect(),
                _ => Vec::new(),
            })
            .collect();
        fixes.extend(
            crate::logrotate::suggestions(r, g.at)
                .into_iter()
                .filter(|x| !compress_of_removed(x, &removed)),
        );
    }
    if let Some(r) = &g.docker {
        fixes.extend(
            crate::docker::plan(r, true, true, 100 << 20)
                .into_iter()
                .filter(|i| !matches!(i.action, Action::TailAndTruncate { .. }))
                .map(fix::assess),
        );
        fixes.extend(crate::catalog::volume_suggestions(r, g.at));
    }
    // Project build output, only in projects nothing uses (spec A6.19).
    let in_use = crate::catalog::InUse::collect(g.docker.as_ref());
    let idle: Vec<insight::Project> = g
        .projects
        .iter()
        .filter(|p| !in_use.uses(&p.path))
        .cloned()
        .collect();
    fixes.extend(
        insight::pp_plan(&idle, stale_days, g.at)
            .into_iter()
            .map(|i| fix::assess(i).with_category(crate::catalog::PROJECTS)),
    );
    let idle10: Vec<insight::Project> = idle
        .iter()
        .filter(|p| g.at - p.last_activity >= stale_days as i64 * 86_400)
        .cloned()
        .collect();
    if let Some(t) = &g.tree {
        fixes.extend(crate::catalog::pulumi_suggestions(t, &idle10));
    }
    // The catalog: leftovers, old backups, web app caches, tool caches, CI
    // folders, server items (spec A6.19-A6.23).
    fixes.extend(crate::catalog::file_suggestions(
        &g.leftovers,
        g.at,
        &in_use.web_roots,
    ));
    if let Some(t) = &g.tree {
        fixes.extend(crate::catalog::folder_suggestions(t, g.at));
        fixes.extend(crate::catalog::tool_suggestions(t));
    }
    if root == "/" {
        fixes.extend(crate::catalog::server_suggestions(g.at));
    }
    // Big files are information (Disk usage, `dux biggest`), never a delete
    // suggestion: being big says nothing about being deletable.
    let mut held: std::collections::BTreeMap<(i32, String), i64> = Default::default();
    for d in crate::deleted::deleted_open().unwrap_or_default() {
        *held.entry((d.pid, d.process)).or_default() += d.size;
    }
    for ((pid, name), size) in held.into_iter().filter(|(_, s)| *s >= 100 << 20) {
        fixes.push(fix::risky(
            format!("deleted files still held open by pid {pid} ({name})"),
            "Already deleted; the space returns when this process closes them.",
            format!("restart the service of pid {pid} at a quiet time"),
            size as u64,
        ));
    }
    // The same action can come from two planners (e.g. the Docker build-cache
    // prune from both the cleanup plan and the Docker plan): keep one.
    let mut seen = std::collections::HashSet::new();
    fixes.retain(|f| match &f.item {
        Some(i) => seen.insert(format!("{:?}", i.action)),
        None => true,
    });
    // An action that frees nothing measurable is noise, not a suggestion.
    fixes.retain(|x| x.item.is_none() || x.frees > 0);
    // From a snapshot, a folder or file may be gone since the walk (spec
    // CACHE-3): offer only what is still there.
    if g.snapshot_at.is_some() {
        fixes.retain(|x| {
            x.item
                .as_ref()
                .and_then(cleanup::targets)
                .is_none_or(|t| t.iter().all(|p| std::fs::symlink_metadata(p).is_ok()))
        });
    }
    // Final guard (spec A6.18): nothing in a never-listed place, whatever
    // produced it.
    fixes.retain(|x| {
        !crate::fix::target_paths(x)
            .iter()
            .any(|p| crate::catalog::never(p))
    });
    // Nothing inside the dux quarantine: only `dux undo --purge` empties it.
    fixes.retain(|x| {
        !crate::fix::target_paths(x)
            .iter()
            .any(|p| crate::quarantine::inside(std::path::Path::new(p)))
    });
    // Never-touch fixes stay listed (marked by the views), so protecting
    // one can be undone where it was done.
    // T17: reviewed opt-in legacy migration (never emits both old and new for
    // one rule ID). Default `migrate = []` leaves legacy suggestions untouched.
    let cflags = crate::cleaners::migrate::flags_from_config(std::path::Path::new(
        crate::config::DEFAULT_FILE,
    ));
    let mig_ids = crate::cleaners::migrate::reviewed_migrations(&cflags.migrate, cflags.enabled);
    if !mig_ids.is_empty() {
        let snap = crate::cleaners::registry::collect_snapshot();
        fixes = crate::cleaners::migrate::apply_migration_to_fixes(fixes, &mig_ids, &snap.plans);
    }
    fixes.sort_by(|a, b| a.safety.cmp(&b.safety).then(b.frees.cmp(&a.frees)));
    g.fixes = fixes;
    g
}

// ------------------------------------------------------------ result cache

/// The last scan's results, so `dux` opens with every view filled at once
/// (owner decision: instant start). Read-only until the fresh scan: cached
/// fixes carry no action.
fn cache_path() -> std::path::PathBuf {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return std::path::PathBuf::from("/var/lib/dux/ui-cache.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    std::path::Path::new(&home).join(".cache/dux/ui-cache.json")
}

fn leak(s: &str) -> &'static str {
    // Intern so repeated cache loads reuse one leaked string per distinct
    // label instead of leaking a fresh copy every time.
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static INTERN: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let table = INTERN.get_or_init(|| Mutex::new(HashMap::new()));
    let mut table = table
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(v) = table.get(s) {
        return v;
    }
    let v: &'static str = Box::leak(s.to_string().into_boxed_str());
    table.insert(s.to_string(), v);
    v
}

pub fn save_cache(root: &str, g: &Gathered) {
    save_cache_to(&cache_path(), root, g);
}

fn save_cache_to(p: &std::path::Path, root: &str, g: &Gathered) {
    use serde_json::json;
    let v = json!({
        "root": root, "at": g.at, "journal_bytes": g.journal_bytes,
        "logs": g.logs.iter().map(|l| json!([l.path, l.bytes, l.mtime, l.kind.label(), l.rotated, l.protected, l.writer, l.service, l.container])).collect::<Vec<_>>(),
        "projects": g.projects.iter().map(|p| json!({"path": p.path, "kinds": p.kinds, "total": p.total, "artifacts": p.artifacts, "dirs": p.artifact_dirs, "git": p.git, "last": p.last_activity, "name": p.name, "desc": p.description, "branch": p.branch, "remote": p.remote, "comps": p.components.iter().map(|c| json!([c.path, c.kinds])).collect::<Vec<_>>()})).collect::<Vec<_>>(),
        "apps": g.apps,
        "services": g.services.iter().map(|s| json!([s.name, s.folders, s.logs, s.total])).collect::<Vec<_>>(),
        "fixes": g.fixes.iter().map(|x| json!([x.safety.label(), x.title, x.why, x.undo, x.frees, x.manual, fix::group(x)])).collect::<Vec<_>>(),
        "biggest": g.biggest.iter().map(|f| json!([f.path, f.bytes, f.apparent, f.mtime, f.uid])).collect::<Vec<_>>(),
    });
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    // Private, per-process temporary file, renamed into place.
    let _ = crate::snapshot::write_atomic(p, v.to_string().as_bytes());
}

/// The cached results for `root`, if any (at most 7 days old).
pub fn load_cache(root: &str) -> Option<Gathered> {
    load_cache_from(&cache_path(), root)
}

fn load_cache_from(p: &std::path::Path, root: &str) -> Option<Gathered> {
    let t = std::fs::read_to_string(p).ok()?;
    let v: serde_json::Value = serde_json::from_str(&t).ok()?;
    if v["root"].as_str() != Some(root) {
        return None;
    }
    let at = v["at"].as_i64()?;
    if crate::util::now_secs() - at > 7 * 86_400 {
        return None;
    }
    let s = |x: &serde_json::Value| x.as_str().unwrap_or("").to_string();
    let os = |x: &serde_json::Value| x.as_str().map(str::to_string);
    let u = |x: &serde_json::Value| x.as_u64().unwrap_or(0);
    let mut g = Gathered {
        at,
        journal_bytes: v["journal_bytes"].as_u64(),
        ..Gathered::default()
    };
    for l in v["logs"].as_array()? {
        g.logs.push(LogFile {
            path: s(&l[0]),
            bytes: u(&l[1]),
            mtime: l[2].as_i64().unwrap_or(0),
            kind: match l[3].as_str() {
                Some("docker") => insight::LogKind::Docker,
                Some("system") => insight::LogKind::System,
                _ => insight::LogKind::App,
            },
            rotated: l[4].as_bool().unwrap_or(false),
            protected: l[5].as_bool().unwrap_or(true),
            per_min: None,
            writer: os(&l[6]),
            service: os(&l[7]),
            container: os(&l[8]),
        });
    }
    for p in v["projects"].as_array()? {
        g.projects.push(Project {
            path: s(&p["path"]),
            kinds: p["kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|k| k.as_str())
                .map(leak)
                .collect(),
            total: u(&p["total"]),
            artifacts: u(&p["artifacts"]),
            artifact_dirs: p["dirs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| (s(&d[0]), u(&d[1])))
                .collect(),
            git: u(&p["git"]),
            last_activity: p["last"].as_i64().unwrap_or(0),
            name: s(&p["name"]),
            description: s(&p["desc"]),
            branch: os(&p["branch"]),
            remote: os(&p["remote"]),
            components: p["comps"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| insight::Component {
                    path: s(&c[0]),
                    kinds: c[1]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|k| k.as_str())
                        .map(leak)
                        .collect(),
                })
                .collect(),
        });
    }
    for a in v["apps"].as_array().into_iter().flatten() {
        g.apps
            .push((s(&a[0]), s(&a[1]), u(&a[2]), a[3].as_i64().unwrap_or(0)));
    }
    for x in v["services"].as_array().into_iter().flatten() {
        g.services.push(ServiceUse {
            name: s(&x[0]),
            folders: x[1]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| (s(&f[0]), u(&f[1])))
                .collect(),
            logs: u(&x[2]),
            total: u(&x[3]),
        });
    }
    for x in v["fixes"].as_array().into_iter().flatten() {
        let safety = match x[0].as_str() {
            Some("SAFE") => Safety::Safe,
            Some("CAUTION") => Safety::Caution,
            _ => Safety::Risky,
        };
        // No action: a cached suggestion is shown, never applied.
        g.fixes.push(
            fix::suggestion(
                safety,
                s(&x[1]),
                x[2].as_str().unwrap_or(""),
                x[3].as_str().unwrap_or(""),
                u(&x[4]),
                None,
                os(&x[5]),
            )
            .with_category(leak(x[6].as_str().unwrap_or("Other"))),
        );
    }
    for f in v["biggest"].as_array().into_iter().flatten() {
        g.biggest.push(FoundFile {
            path: s(&f[0]),
            bytes: u(&f[1]),
            apparent: u(&f[2]),
            mtime: f[3].as_i64().unwrap_or(0),
            uid: f[4].as_u64().unwrap_or(0) as u32,
            dev: 0,
            ino: 0,
        });
    }
    Some(g)
}

/// Bytes and items the checked Cleanup list (SAFE and CAUTION) frees under
/// `dir`, leaving out `inner` folders that are counted on their own.
pub fn freeable_in(fixes: &[Suggestion], dir: &str, inner: &[String]) -> (u64, usize) {
    let d = format!("{}/", dir.trim_end_matches('/'));
    let mut out = (0u64, 0usize);
    for x in fixes.iter().filter(|x| x.safety != fix::Safety::Risky) {
        let Some(item) = &x.item else { continue };
        let inside = cleanup::targets(item).is_some_and(|t| {
            t.iter().any(|p| {
                let p = format!("{}/", p.to_string_lossy());
                p.starts_with(&d)
                    && !inner
                        .iter()
                        .any(|i| p.starts_with(&format!("{}/", i.trim_end_matches('/'))))
            })
        });
        if inside {
            out.0 += x.frees;
            out.1 += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gather_a_small_tree() {
        let d = std::env::temp_dir().join(format!("dux-gather-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("p/node_modules/x")).unwrap();
        std::fs::write(d.join("p/package.json"), b"{}").unwrap();
        std::fs::write(d.join("p/node_modules/x/a.js"), vec![1u8; 2 << 20]).unwrap();
        std::fs::create_dir_all(d.join("logs")).unwrap();
        std::fs::write(d.join("logs/app.log.1"), vec![1u8; 11 << 20]).unwrap();
        // Under the 10 MiB floor (spec A7.1): not listed.
        std::fs::write(d.join("logs/small.log"), vec![1u8; 2 << 20]).unwrap();
        let g = gather(d.to_str().unwrap(), 2, Some(Arc::new(AtomicU64::new(0))));
        assert!(g.tree.is_some());
        assert_eq!(g.logs.len(), 1);
        assert_eq!(g.projects.len(), 1);
        assert!(g.fixes.iter().any(|f| f.title.contains("rotated log")));
        // The project was just created: in use, so its build output is not offered.
        assert!(!g.fixes.iter().any(|f| f.title.contains("node_modules")));
        // Big files are never a delete suggestion.
        assert!(!g.fixes.iter().any(|f| f.title.starts_with("delete ")));
        assert!(!g.disks.is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dux-gather-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn log(path: &str, bytes: u64, rotated: bool, protected: bool) -> LogFile {
        LogFile {
            path: path.into(),
            bytes,
            mtime: 1,
            kind: insight::LogKind::App,
            rotated,
            protected,
            per_min: None,
            writer: None,
            service: None,
            container: None,
        }
    }

    #[test]
    fn a_failed_walk_is_an_error_line_and_no_tree() {
        let g = gather("/nonexistent-dux-gather/x/", 1, None);
        assert!(g.tree.is_none());
        assert!(
            g.errors
                .iter()
                .any(|e| e.starts_with("walk /nonexistent-dux-gather/x:")),
            "{:?}",
            g.errors
        );
    }

    #[test]
    fn service_data_folders_and_logs_are_attributed() {
        assert_eq!(service_bases("mysqld.service"), vec!["mysqld", "mysql"]);
        assert_eq!(
            service_bases("postgresql@16-main.service"),
            vec!["postgresql"]
        );
        assert_eq!(
            service_bases("redis-server.service"),
            vec!["redis-server", "redis"]
        );
        let d = tmpdir("services");
        std::fs::create_dir_all(d.join("var/lib/mysql")).unwrap();
        std::fs::write(d.join("var/lib/mysql/ibdata1"), vec![1u8; 2 << 20]).unwrap();
        std::fs::create_dir_all(d.join("srv/tiny")).unwrap();
        std::fs::write(d.join("srv/tiny/f"), b"x").unwrap();
        let mut t = walker::walk(d.to_str().unwrap(), 1).unwrap();
        // As if this were the whole host.
        t.root_path = "/".into();
        let logs = vec![
            log("/var/log/mysql/error.log", 3 << 20, false, false),
            LogFile {
                service: Some("tiny.service".into()),
                ..log("/var/log/other.log", 10, false, false)
            },
        ];
        let s = services(
            &[
                "mysqld.service".into(),
                "tiny.service".into(),
                "none.service".into(),
            ],
            &t,
            &logs,
        );
        assert_eq!(s.len(), 1, "small services are left out: {s:?}");
        assert_eq!(s[0].name, "mysqld");
        assert_eq!(s[0].folders.len(), 1);
        assert_eq!(s[0].folders[0].0, "/var/lib/mysql");
        assert_eq!(s[0].logs, 3 << 20);
        assert_eq!(s[0].total, s[0].folders[0].1 + (3 << 20));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn log_fixes_rate_rotated_big_protected_and_journal() {
        let logs = vec![
            log("/var/log/app.log.1", 5 << 20, true, false),
            log("/var/log/app.log", 80 << 20, false, false),
            log("/var/log/small.log", 1 << 20, false, false),
            log("/var/log/auth.log", 900 << 20, false, true),
            log("/var/log/journal/x/system.journal", 900 << 20, false, false),
        ];
        let s = log_fixes(&logs, Some(3 << 30));
        let titles: Vec<&str> = s.iter().map(|x| x.title.as_str()).collect();
        assert_eq!(s.len(), 3, "{titles:?}");
        assert!(titles[0].starts_with("shrink the systemd journal"));
        assert_eq!(s[0].frees, 2 << 30);
        assert!(titles[1].contains("remove rotated log /var/log/app.log.1"));
        assert_eq!(s[1].safety, Safety::Safe);
        assert!(titles[2].contains("truncate /var/log/app.log"));
        assert_eq!(s[2].frees, 70 << 20);
        assert!(log_fixes(&[], Some(1 << 30)).is_empty());
    }

    #[test]
    fn freeable_in_counts_checked_items_below_a_folder() {
        let rm = |p: &str, frees: u64, safety: Safety| {
            fix::suggestion(
                safety,
                format!("remove {p}"),
                "",
                "",
                frees,
                Some(Item {
                    level: 2,
                    what: format!("remove {p}"),
                    action: Action::Remove { path: p.into() },
                    frees,
                    provenance: crate::cleanup::Provenance::RotatedLog,
                }),
                None,
            )
        };
        let fixes = vec![
            rm("/var/log/a.1", 10, Safety::Safe),
            rm("/var/log/nginx/b.1", 20, Safety::Caution),
            rm("/var/log/c.1", 40, Safety::Risky),
            rm("/var/logs-other/d", 80, Safety::Safe),
        ];
        assert_eq!(freeable_in(&fixes, "/var/log", &[]), (30, 2));
        assert_eq!(
            freeable_in(&fixes, "/var/log/", &["/var/log/nginx".into()]),
            (10, 1)
        );
        assert_eq!(freeable_in(&fixes, "/srv", &[]), (0, 0));
    }

    #[test]
    fn the_result_cache_round_trips_without_actions() {
        let d = tmpdir("cache");
        let p = d.join("sub/ui-cache.json");
        let mut g = Gathered {
            at: crate::util::now_secs(),
            journal_bytes: Some(5),
            logs: vec![log("/var/log/x.log", 7, true, false)],
            apps: vec![("app".into(), "/srv/app".into(), 9, 3)],
            services: vec![ServiceUse {
                name: "svc".into(),
                folders: vec![("/var/lib/svc".into(), 4)],
                logs: 1,
                total: 5,
            }],
            fixes: log_fixes(&[log("/var/log/x.log.1", 5 << 20, true, false)], None),
            biggest: vec![FoundFile {
                path: "/srv/big".into(),
                bytes: 11,
                apparent: 12,
                mtime: 13,
                uid: 14,
                dev: 0,
                ino: 0,
            }],
            ..Gathered::default()
        };
        g.projects.push(Project {
            path: "/srv/p".into(),
            kinds: vec!["rust"],
            total: 100,
            artifacts: 50,
            artifact_dirs: vec![("/srv/p/target".into(), 50)],
            last_activity: 2,
            name: "p".into(),
            git: 0,
            description: String::new(),
            branch: None,
            remote: None,
            components: vec![insight::Component {
                path: "/srv/p/web".into(),
                kinds: vec!["node"],
            }],
        });
        save_cache_to(&p, "/srv", &g);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(load_cache_from(&p, "/other").is_none());
        let back = load_cache_from(&p, "/srv").unwrap();
        assert_eq!(back.journal_bytes, Some(5));
        assert_eq!(back.logs[0].path, "/var/log/x.log");
        assert!(back.logs[0].rotated);
        assert_eq!(back.projects[0].kinds, vec!["rust"]);
        assert_eq!(back.projects[0].artifact_dirs[0].1, 50);
        assert_eq!(back.projects[0].components[0].path, "/srv/p/web");
        assert_eq!(back.projects[0].components[0].kinds, vec!["node"]);
        assert_eq!(back.apps, g.apps);
        assert_eq!(back.services[0].folders, g.services[0].folders);
        assert_eq!(back.biggest[0].uid, 14);
        assert_eq!(back.fixes.len(), 1);
        assert!(
            back.fixes[0].item.is_none(),
            "cached fixes are never actions"
        );
        // Too old: ignored.
        g.at -= 8 * 86_400;
        save_cache_to(&p, "/srv", &g);
        assert!(load_cache_from(&p, "/srv").is_none());
        std::fs::write(&p, b"not json").unwrap();
        assert!(load_cache_from(&p, "/srv").is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn report_walk_options_pick_logs_big_files_and_known_leftovers() {
        let opts = report_walk_options(None);
        let f = opts.filter.as_ref().unwrap();
        let view = |dir: &'static [u8], name: &'static [u8], bytes: u64| FileView {
            dir,
            name,
            bytes,
            apparent: bytes,
            mtime: 0,
            uid: 0,
            mode: 0o100644,
            nlink: 1,
        };
        assert!(f(&view(b"/var/log", b"app.log", 20 << 20)));
        assert!(!f(&view(b"/var/log", b"app.log", 1 << 20)));
        assert!(f(&view(b"/srv", b"disk.img", 60 << 20)));
        assert!(!f(&view(b"/srv", b"notes.txt", 1 << 20)));
    }

    #[test]
    fn a_rotated_copy_offered_for_removal_is_not_also_offered_for_compressing() {
        let f = |p: &str| crate::cleanup::PlannedFile {
            path: p.into(),
            dev: 1,
            ino: 2,
            mtime: 3,
            size: 4,
            single_link: true,
        };
        let gz = |p: &str| {
            fix::assess(Item {
                level: 1,
                what: "compress".into(),
                action: Action::Log(crate::logops::LogOp::Compress { file: f(p) }),
                frees: 1,
                provenance: crate::cleanup::Provenance::CompressRotated,
            })
        };
        let removed: std::collections::HashSet<std::path::PathBuf> =
            ["/var/log/a.log.4".into()].into_iter().collect();
        assert!(compress_of_removed(&gz("/var/log/a.log.4"), &removed));
        assert!(!compress_of_removed(&gz("/var/log/a.log.1"), &removed));
        let other = fix::assess(Item {
            level: 2,
            what: "remove".into(),
            action: Action::Remove {
                path: "/var/log/a.log.4".into(),
            },
            frees: 1,
            provenance: crate::cleanup::Provenance::Unprovenanced,
        });
        assert!(
            !compress_of_removed(&other, &removed),
            "only compress offers are dropped"
        );
    }
}
