//! Built-in registry, selective cache providers and package preview providers
//! (C06, C08, C09). Built-in TOML is parsed by the same strict validator as
//! local rules. New plans are never auto-eligible.

use super::activity::{ProbeState, ProcessTable};
use super::local::{ApprovedRoot, LocalLoadOutcome};
use super::pkg::{self, PackageChange};
use super::preview::{self, age_days, FileItem, InstancePlan, Reason, Status};
use super::schema::*;
use super::validate;
use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub fn builtin_defs() -> Result<Vec<CleanerDef>, Vec<String>> {
    let mut out = Vec::new();
    let mut ids = HashSet::new();
    for text in super::defs::BUILTIN_TOMLS {
        let d = validate::validate_str(text, OriginKind::Builtin).map_err(|e| {
            e.into_iter()
                .map(|x| format!("built-in definition: {x}"))
                .collect::<Vec<_>>()
        })?;
        if !ids.insert(d.id.clone()) {
            return Err(vec![format!("duplicate built-in id {}", d.id)]);
        }
        out.push(d);
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub home: PathBuf,
}

pub fn parse_accounts(passwd: &str) -> Vec<Account> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for line in passwd.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 {
            continue;
        }
        let home = f[5];
        if home != "/root" && !home.starts_with("/home/") {
            continue;
        }
        let Ok(uid) = f[2].parse::<u32>() else {
            continue;
        };
        if home.len() > 1 && home.ends_with('/') {
            continue;
        }
        if seen.insert((uid, home.to_string())) {
            out.push(Account {
                name: f[0].to_string(),
                uid,
                home: PathBuf::from(home),
            });
        }
    }
    out.sort_by_key(|a| a.uid);
    out
}

pub fn system_accounts() -> Vec<Account> {
    parse_accounts(&std::fs::read_to_string("/etc/passwd").unwrap_or_default())
}

pub(crate) fn markers_present(home_or_base: &Path, markers: &[String]) -> bool {
    markers.iter().all(|m| {
        validate::join_rel(home_or_base, m)
            .ok()
            .and_then(|p| std::fs::symlink_metadata(p).ok())
            .is_some_and(|md| !md.file_type().is_symlink())
    })
}

pub struct EnumOutcome {
    pub files: Vec<FileItem>,
    pub hardlinks_skipped: u64,
    /// True if `st_blocks * 512` overflowed on an entry (plan must fail closed).
    pub overflow: bool,
}

pub(crate) fn never_selected_cache_file(name: &str) -> bool {
    name == "lock"
        || name == "db.lck"
        || name == ".package-cache"
        || name.ends_with(".lock")
        || name.ends_with(".pid")
        || name.ends_with(".sock")
        || name.ends_with(".sqlite")
        || name.ends_with(".sqlite3")
        || name.ends_with(".db")
}

pub(crate) fn is_credential_file_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    const EXACT: &[&str] = &[
        ".env",
        ".netrc",
        ".npmrc",
        ".pypirc",
        "auth.json",
        "credentials",
        "credentials.json",
        "credentials.xml",
        "kubeconfig",
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
    ];
    if EXACT.contains(&low.as_str())
        || low.starts_with(".env.")
        || low.starts_with("id_rsa")
        || low.starts_with("id_ed25519")
        || low.starts_with("id_ecdsa")
        || low.starts_with("credentials")
    {
        return true;
    }
    const SUF: &[&str] = &[
        ".pem",
        ".key",
        ".p12",
        ".pfx",
        ".keystore",
        ".jks",
        ".kubeconfig",
    ];
    SUF.iter().any(|s| low.ends_with(s))
}

#[cfg(test)]
/// Enumerate regular single-link files beneath `dir` (never following symlinks),
/// classifying inclusion by mtime age only. Skips non-cache control files.
pub fn enumerate_cache_files(
    dir: &Path,
    min_age_days: u64,
    now: i64,
    ext_filter: Option<&str>,
    max_depth: usize,
) -> EnumOutcome {
    let exts: Vec<String> = ext_filter.map(|s| vec![s.to_string()]).unwrap_or_default();
    enumerate_walk(
        dir,
        min_age_days,
        now,
        &exts,
        max_depth,
        &[],
        false,
        false,
        false,
        0,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn enumerate_walk(
    dir: &Path,
    min_age_days: u64,
    now: i64,
    exts: &[String],
    max_depth: usize,
    exclude_dirs: &[String],
    exclude_local_maven: bool,
    exclude_cred_names: bool,
    enforce_never: bool,
    series_keep: usize,
    check_age_now: bool,
) -> EnumOutcome {
    let mut out = EnumOutcome {
        files: Vec::new(),
        hardlinks_skipped: 0,
        overflow: false,
    };
    // Never leave the target's filesystem (SAFE-6): a mount inside a cache
    // folder (a bind mount, another disk) is skipped with everything on it.
    let Ok(root_md) = std::fs::symlink_metadata(dir) else {
        return out;
    };
    let root_dev = root_md.dev();
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.file_type().is_symlink() || md.dev() != root_dev {
                continue;
            }
            if md.is_dir() {
                let dn = p
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                if dn == ".git" || exclude_dirs.contains(&dn) {
                    continue;
                }
                if exclude_local_maven
                    && std::fs::symlink_metadata(p.join("maven-metadata-local.xml")).is_ok()
                {
                    // Locally `mvn install`ed artifacts live next to
                    // maven-metadata-local.xml; never touch their directory.
                    continue;
                }
                if depth < max_depth {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if !md.is_file() {
                continue;
            }
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            if never_selected_cache_file(&name) {
                continue;
            }
            if exclude_cred_names && is_credential_file_name(&name) {
                continue;
            }
            if !exts.is_empty() && !exts.iter().any(|ext| name.ends_with(ext.as_str())) {
                continue;
            }
            if enforce_never && crate::catalog::never(&p.to_string_lossy()) {
                continue;
            }
            if md.nlink() != 1 {
                out.hardlinks_skipped += 1;
                continue;
            }
            let Some(allocated) = super::retention::blocks_to_bytes(md.blocks()) else {
                out.overflow = true;
                continue;
            };
            let mtime = md.mtime();
            let age = age_days(now, mtime);
            let include = if check_age_now {
                age >= min_age_days
            } else {
                true
            };
            out.files.push(FileItem {
                path: p,
                allocated,
                dev: md.dev(),
                ino: md.ino(),
                mtime,
                size: md.len(),
                uid: md.uid(),
                age_days: age,
                include,
                reason: if include {
                    None
                } else {
                    Some(Reason::Retained)
                },
            });
        }
    }
    // Newest-N series retention runs BEFORE minimum-age filtering (C09).
    if series_keep > 0 {
        super::retention::apply_series_retention(
            &mut out.files,
            series_keep,
            &super::retention::directory_family_key,
        );
    }
    for f in &mut out.files {
        if f.include && f.age_days < min_age_days {
            f.include = false;
            f.reason = Some(Reason::Retained);
        }
    }
    out.files
        .sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    out
}

/// Minimum-bytes retention gate on included bytes with checked addition (T23).
pub fn apply_retention_gate(p: &mut InstancePlan, minimum_bytes: u64) {
    if p.status != Status::Eligible || p.native_program.is_some() || p.uses_native_counts() {
        return;
    }
    if p.estimate == preview::Estimate::Unknown {
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
        p.finalize_status();
        return;
    }
    let sum = p
        .files
        .iter()
        .filter(|f| f.include)
        .try_fold(0u64, |acc, f| acc.checked_add(f.allocated));
    match sum {
        Some(b) if b >= minimum_bytes => {}
        Some(_) => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
        }
        None => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.estimate = preview::Estimate::Unknown;
        }
    }
    p.finalize_status();
}

pub(crate) fn apply_activity_and_retention(
    p: &mut InstancePlan,
    def: &CleanerDef,
    table: &ProcessTable,
) {
    apply_retention_gate(p, def.retention.minimum_bytes);

    if p.status == Status::Eligible && crate::protect::check(&p.target).is_err() {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Protected);
    }

    let inos: HashSet<(u64, u64)> = p
        .files
        .iter()
        .filter(|f| f.include)
        .map(|f| (f.dev, f.ino))
        .collect();
    if p.status == Status::Eligible {
        let rep = super::activity::evaluate(
            table,
            &p.target,
            if inos.is_empty() { None } else { Some(&inos) },
            &p.base_dir,
            p.owner_uid,
            &p.activity,
        );
        match rep.state {
            ProbeState::Idle => {}
            ProbeState::Busy => {
                p.status = Status::Blocked;
                p.reason = Some(if rep.lock_held {
                    Reason::LockHeld
                } else {
                    Reason::Busy
                });
            }
            ProbeState::Unknown => {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
            }
        }
    }
    p.finalize_status();
}

pub(crate) fn base_instance_from_def(
    def: &CleanerDef,
    target: PathBuf,
    base_dir: PathBuf,
    owner_uid: u32,
) -> InstancePlan {
    let mut p = InstancePlan::blank(&def.id, def.origin, target);
    p.revision = def.revision;
    p.fingerprint = def_fingerprint(def);
    p.base_dir = base_dir;
    p.owner_uid = owner_uid;
    p.safety = def.safety;
    p.category = def.category.clone();
    p.summary = def.summary.clone();
    p.recovery = def.recovery.clone();
    p.provider = def.provider.clone();
    p.provider_rank = provider_class_rank(&def.provider, def.origin);
    p.min_age_days = def.retention.minimum_age_days;
    p.min_bytes = def.retention.minimum_bytes;
    p.activity = def.activity.clone();
    p.status = Status::Eligible;
    p.reason = None;
    p.manual_hint = "manual selection only; automatic cleanup disabled".into();
    p
}

/// Build instance plans for `user_home` providers against an explicit account
/// list (injected for tests; `system_accounts()` in production).
pub fn plan_user_provider(
    def: &CleanerDef,
    accounts: &[Account],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    super::providers::plan_selective_user(def, accounts, table, now)
}

pub fn plan_local_provider(
    def: &CleanerDef,
    roots: &[ApprovedRoot],
    table: &ProcessTable,
    now: i64,
) -> InstancePlan {
    let root = def
        .detect
        .root_id
        .as_deref()
        .and_then(|rid| roots.iter().find(|r| r.id == rid));
    let Some(root) = root else {
        let mut p = base_instance_from_def(def, PathBuf::from("/"), PathBuf::from("/"), 0);
        p.status = Status::Invalid;
        p.reason = Some(Reason::InvalidRule);
        p.finalize_status();
        return p;
    };
    let target = root.path.join(&def.detect.relative_path);
    // Verify target resolves beneath the approved root with no symlink escape.
    let canon_root = std::fs::canonicalize(&root.path);
    let canon_target = std::fs::canonicalize(&target);
    let valid_target = match (&canon_root, &canon_target) {
        (Ok(cr), Ok(ct)) => ct.starts_with(cr) && ct != cr && target.starts_with(&root.path),
        _ => false,
    };
    if !valid_target {
        let mut p = base_instance_from_def(def, target, root.path.clone(), root.uid_or_zero());
        p.status = Status::Unavailable;
        p.reason = Some(Reason::MissingMarker);
        p.finalize_status();
        return p;
    }
    let mut p = base_instance_from_def(def, target.clone(), target.clone(), 0);
    // A local rule has no owning account: its process-name rules must match
    // a process of any user, not only uid 0.
    p.activity.scope = ActivityScope::System;
    p.observed_at = now;
    p.manual_hint = "local rule: explicit per-instance confirmation required; never bulk".into();
    // Never-listed places (A6.18), credential files and infrastructure state
    // are never selected, whatever an administrator's rule says.
    let walk = enumerate_walk(
        &target,
        def.retention.minimum_age_days,
        now,
        &[],
        4,
        &[],
        false,
        true,
        true,
        0,
        true,
    );
    if walk.overflow {
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
        p.estimate = preview::Estimate::Unknown;
        p.finalize_status();
        return p;
    }
    p.files = walk.files;
    p.files
        .retain(|f| !super::providers::infra_secret_or_state_path(&f.path));
    apply_activity_and_retention(&mut p, def, table);
    p
}

/// Build APT autoclean plan from an injected simulation result (pure wrt
/// package manager state; `archives_dir` and `table` injected for tests).
pub fn plan_apt_autoclean_with(
    def: &CleanerDef,
    table: &ProcessTable,
    archives_dir: &Path,
    sim: Result<Vec<PackageChange>, String>,
    native_lock_busy: bool,
) -> InstancePlan {
    let mut p = base_instance_from_def(
        def,
        archives_dir.to_path_buf(),
        archives_dir.to_path_buf(),
        0,
    );
    p.observed_at = crate::util::now_secs();
    p.native_program = Some("apt-get".into());
    p.native_args = vec![
        "-o".into(),
        "Debug::NoLocking=0".into(),
        "-y".into(),
        "autoclean".into(),
    ];
    p.choice_group = Some("apt-archives".into());
    p.manual_hint =
        "manual apply rechecks simulation parity before running native autoclean".into();
    match sim {
        Err(e) => {
            p.status = Status::Blocked;
            p.reason = Some(if e.contains("lock") {
                Reason::LockHeld
            } else {
                Reason::VisibilityUnknown
            });
            p.native_items = 0;
            p.native_bytes = Some(0);
            p.manual_hint = format!("simulation unavailable: {}", safe_line(&e));
        }
        Ok(pkgs) if pkgs.is_empty() => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
            p.native_items = 0;
            p.native_bytes = Some(0);
            p.manual_hint = "no obsolete apt archives to remove".into();
        }
        Ok(pkgs) => {
            let dir_ok = archives_dir.is_dir();
            let sizes = pkg::archive_sizes_for_packages(archives_dir, &pkgs);
            let sum: u64 = pkgs
                .iter()
                .map(|c| sizes.get(&c.name).copied().unwrap_or(0))
                .fold(0u64, u64::saturating_add);
            p.native_items = pkgs.len() as u64;
            p.native_bytes = if dir_ok { Some(sum) } else { None };
            p.estimate = if dir_ok {
                preview::Estimate::Allocated
            } else {
                preview::Estimate::Unknown
            };
            p.packages = pkgs
                .iter()
                .map(|c| (c.name.clone(), c.version.clone()))
                .collect();
            let size_ok = p
                .native_bytes
                .is_none_or(|b| b >= def.retention.minimum_bytes);
            if !size_ok {
                p.status = Status::Blocked;
                p.reason = Some(Reason::Retained);
            } else if native_lock_busy {
                p.status = Status::Blocked;
                p.reason = Some(Reason::LockHeld);
            } else {
                p.status = Status::Eligible;
                p.reason = None;
            }
        }
    }
    // Activity check (apt/dpkg comms under system scope) — do not override
    // already-blocked reason with activity unless it was only size/retained?
    // C03: busy apt blocks autoclean even if size eligible; keep existing
    // non-busy status otherwise.
    apply_activity_and_retention(&mut p, def, table);
    p
}

/// Build report-only APT autoremove plan. Never emits a native command or
/// file action for execution; screening refusal marks `blocked/policy_denied`.
pub fn plan_apt_autoremove_with(
    def: &CleanerDef,
    table: &ProcessTable,
    sim: Result<Vec<PackageChange>, String>,
    forbidden: &BTreeSet<String>,
    protected: &BTreeSet<String>,
    native_lock_busy: bool,
) -> InstancePlan {
    let archives = PathBuf::from("/var/cache/apt/archives");
    let mut p = base_instance_from_def(def, archives.clone(), archives, 0);
    p.report_only = true;
    p.observed_at = crate::util::now_secs();
    p.native_program = None;
    p.native_args.clear();
    p.manual_hint = "Report-only preview: review packages and run `sudo apt-get autoremove` yourself if appropriate.".into();
    match sim {
        Err(e) => {
            p.status = Status::Blocked;
            p.reason = Some(if e.contains("lock") {
                Reason::LockHeld
            } else {
                Reason::VisibilityUnknown
            });
        }
        Ok(pkgs) if pkgs.is_empty() => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
        }
        Ok(pkgs) => {
            p.packages = pkgs
                .iter()
                .map(|c| (c.name.clone(), c.version.clone()))
                .collect();
            if let Err(reasons) = pkg::screen_removals(&pkgs, forbidden, protected) {
                p.status = Status::Blocked;
                p.reason = Some(Reason::PolicyDenied);
                p.manual_hint = format!(
                    "Blocked for safety: {}. {}",
                    reasons
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; "),
                    p.manual_hint
                );
            } else if native_lock_busy {
                p.status = Status::Blocked;
                p.reason = Some(Reason::LockHeld);
            } else {
                p.status = Status::Eligible;
                p.reason = None;
            }
            p.native_items = if p.status == Status::Eligible {
                pkgs.len() as u64
            } else {
                0
            };
        }
    }
    // Report-only has no action; do not require file includes for Eligible.
    // `uses_native_counts` handles report_only native_items via eligible_files;
    // for native_bytes estimate mark Estimated (not exact bytes freed).
    if p.native_program.is_none() && p.report_only {
        p.estimate = preview::Estimate::Unknown;
    }
    // Run process activity check for apt/dpkg comms without requiring native_program.
    let rep = super::activity::evaluate(table, &p.target, None, &p.base_dir, 0, &p.activity);
    if p.status == Status::Eligible {
        match rep.state {
            ProbeState::Idle => {}
            ProbeState::Busy => {
                p.status = Status::Blocked;
                p.reason = Some(Reason::Busy);
                p.native_items = 0;
            }
            ProbeState::Unknown => {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
                p.native_items = 0;
            }
        }
    }
    debug_assert!(preview::status_reason_valid(p.status, p.reason));
    p
}

fn safe_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect()
}

pub struct SnapshotOut {
    pub plans: Vec<InstancePlan>,
    pub local: LocalLoadOutcome,
    pub roots_error: Option<String>,
}

impl SnapshotOut {
    /// Summary JSON rows (`dux.cleaners/1` items), sorted deterministically by
    /// (id, owner_uid, target bytes). Includes an `invalid` row for a rejected
    /// local set so local failure is visible in `list --json` and the API.
    pub fn summary_values(&self) -> Vec<serde_json::Value> {
        let mut v: Vec<serde_json::Value> =
            self.plans.iter().map(|p| p.to_summary_json()).collect();
        if self.local.rejected {
            let mut p = InstancePlan::blank("local", OriginKind::Local, PathBuf::from("/"));
            p.status = Status::Invalid;
            p.reason = Some(Reason::InvalidRule);
            v.push(p.to_summary_json());
        }
        v.sort_by(|a, b| {
            let ka = (
                a["id"].as_str().unwrap_or("").to_string(),
                a["owner_uid"].as_u64().unwrap_or(0),
            );
            let kb = (
                b["id"].as_str().unwrap_or("").to_string(),
                b["owner_uid"].as_u64().unwrap_or(0),
            );
            ka.cmp(&kb)
        });
        v
    }

    pub fn summary_document(&self) -> serde_json::Value {
        preview::envelope(self.summary_values())
    }
}

/// Production snapshot builder: ONE shared `/proc` table and ONE `now` for the
/// entire pass (asserted in tests via instrumented closure).
pub fn collect_snapshot() -> SnapshotOut {
    collect_snapshot_with(&mut || ProcessTable::collect(Path::new("/proc")))
}

pub fn collect_snapshot_with(
    collect_proc: &mut dyn FnMut() -> Result<ProcessTable, String>,
) -> SnapshotOut {
    let flags = super::migrate::flags_from_config(Path::new(crate::config::DEFAULT_FILE));
    if flags.enabled {
        build_snapshot_with(collect_proc, system_accounts(), None)
    } else {
        build_snapshot_full(collect_proc, system_accounts(), None, false)
    }
}

fn ci_search_roots(provider: &str, accounts: &[Account]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    match provider {
        "ci_github_actions" => {
            for a in accounts {
                roots.push(a.home.join("actions-runner"));
            }
            if let Ok(rd) = std::fs::read_dir("/opt") {
                for e in rd.flatten() {
                    if e.file_name()
                        .to_string_lossy()
                        .starts_with("actions-runner")
                    {
                        roots.push(e.path());
                    }
                }
            }
        }
        "ci_gitlab_runner" => {
            roots.push(PathBuf::from("/home/gitlab-runner/builds"));
            for a in accounts {
                roots.push(a.home.join("builds"));
            }
            if let Ok(text) = std::fs::read_to_string("/etc/gitlab-runner/config.toml") {
                roots.extend(gitlab_config_builds_dirs(&text));
            }
        }
        "ci_jenkins" => {
            roots.push(PathBuf::from("/var/lib/jenkins/workspace"));
            for a in accounts {
                roots.push(a.home.join(".jenkins/workspace"));
                roots.push(a.home.join("jenkins/workspace"));
            }
        }
        _ => {}
    }
    roots.sort();
    roots.dedup();
    roots
}

pub fn gitlab_config_builds_dirs(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(t) = toml::from_str::<toml::Table>(text) {
        if let Some(runners) = t.get("runners").and_then(|r| r.as_array()) {
            for r in runners {
                if let Some(d) = r.get("builds_dir").and_then(|d| d.as_str()) {
                    let p = PathBuf::from(d);
                    if p.is_absolute() && !d.is_empty() {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

fn config_files_under(dirs: &[&Path]) -> Vec<PathBuf> {
    fn walk(d: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 4 {
            return;
        }
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let p = e.path();
                let Ok(md) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if md.file_type().is_symlink() {
                    continue;
                }
                if md.is_dir() {
                    walk(&p, depth + 1, out);
                } else if md.is_file() && md.len() <= (1 << 20) {
                    out.push(p);
                }
            }
        }
    }
    let mut out = Vec::new();
    for d in dirs {
        walk(d, 0, &mut out);
    }
    out.sort();
    out
}

fn load_nginx_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let files = config_files_under(&[Path::new("/etc/nginx")]);
    for f in files {
        if let Ok(t) = std::fs::read_to_string(f) {
            if let Ok(r) = super::providers::parse_nginx_proxy_cache_roots(&t) {
                out.extend(r);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn load_apache_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let files = config_files_under(&[Path::new("/etc/apache2"), Path::new("/etc/httpd")]);
    for f in files {
        if let Ok(t) = std::fs::read_to_string(f) {
            if let Ok(r) = super::providers::parse_apache_cache_roots(&t) {
                out.extend(r);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

pub fn disabled_snapshot(local: LocalLoadOutcome, roots_error: Option<String>) -> SnapshotOut {
    let mut plans = Vec::new();
    if let Ok(defs) = builtin_defs() {
        for def in &defs {
            let target = match def.detect.scope {
                DetectScope::UserHome => PathBuf::from("/"),
                DetectScope::ApprovedCache => PathBuf::from("/"),
            };
            let mut p = base_instance_from_def(def, target, PathBuf::from("/"), 0);
            p.status = Status::Disabled;
            p.reason = Some(Reason::PolicyDenied);
            p.manual_hint =
                "[cleaners] enabled = false rolls back new cleaners to legacy `dux fix` rules"
                    .into();
            p.finalize_status();
            plans.push(p);
        }
    }
    for def in &local.defs {
        let mut p = base_instance_from_def(def, PathBuf::from("/"), PathBuf::from("/"), 0);
        p.status = Status::Disabled;
        p.reason = Some(Reason::PolicyDenied);
        p.finalize_status();
        plans.push(p);
    }
    plans.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.owner_uid.cmp(&b.owner_uid)));
    SnapshotOut {
        plans,
        local,
        roots_error,
    }
}

pub fn build_snapshot_with(
    collect_proc: &mut dyn FnMut() -> Result<ProcessTable, String>,
    accounts: Vec<Account>,
    local_override: Option<(
        &Path,
        &[ApprovedRoot],
        crate::cleaners::local::LocalLoadOpts,
    )>,
) -> SnapshotOut {
    build_snapshot_full(collect_proc, accounts, local_override, true)
}

pub fn build_snapshot_full(
    collect_proc: &mut dyn FnMut() -> Result<ProcessTable, String>,
    accounts: Vec<Account>,
    local_override: Option<(
        &Path,
        &[ApprovedRoot],
        crate::cleaners::local::LocalLoadOpts,
    )>,
    cleaners_enabled: bool,
) -> SnapshotOut {
    let roots_res = super::local::load_approved_roots(Path::new(crate::config::DEFAULT_FILE));
    let roots_for_local: Vec<ApprovedRoot> = roots_res.clone().unwrap_or_default();
    let (local, local_roots_used): (LocalLoadOutcome, Vec<ApprovedRoot>) =
        if let Some((dir, roots, opts)) = local_override {
            (
                super::local::load_local_rules(dir, roots, &opts),
                roots.to_vec(),
            )
        } else {
            (
                super::local::load_local_rules(
                    Path::new(super::local::DEFAULT_LOCAL_DIR),
                    &roots_for_local,
                    &crate::cleaners::local::LocalLoadOpts::default(),
                ),
                roots_for_local,
            )
        };
    if !cleaners_enabled {
        return disabled_snapshot(local, roots_res.err());
    }
    let table = collect_proc().unwrap_or_else(|_| ProcessTable {
        partial_any: true,
        ..Default::default()
    });
    let now = crate::util::now_secs();

    let mut plans = Vec::new();
    if let Ok(defs) = builtin_defs() {
        for def in &defs {
            match def.provider.as_str() {
                "cargo_downloads" | "npm_cache" | "pip_cache" => {
                    plans.extend(plan_user_provider(def, &accounts, &table, now));
                }
                "yarn_cache" | "pnpm_store" | "bun_cache" | "nextjs_cache" | "poetry_cache"
                | "uv_cache" | "conda_cache" | "gradle_cache" | "maven_cache" | "cargo_sources"
                | "terraform_cache" | "ansible_cache" | "pulumi_plugins" | "composer_cache" => {
                    plans.extend(super::providers::plan_selective_user(
                        def, &accounts, &table, now,
                    ));
                }
                "hf_cache" => {
                    plans.extend(super::providers::plan_hf_cache(def, &accounts, &table, now));
                }
                "go_clean_cache" => {
                    plans.extend(super::providers::plan_go_build_with(
                        def,
                        &accounts,
                        &table,
                        pkg::trusted_tool("go").is_some() || crate::util::which("go").is_some(),
                        &|_a| {
                            let out = pkg::run_pinned(
                                "go",
                                &["clean", "-n", "-cache"],
                                std::time::Duration::from_secs(30),
                            )?;
                            if out.status.success() {
                                Ok(())
                            } else {
                                Err("go clean -n -cache failed".into())
                            }
                        },
                        now,
                    ));
                }
                "apt_autoclean" => {
                    let (locks_busy, _) = pkg::apt_locks_busy();
                    let sim = pkg::simulate_apt("autoclean");
                    plans.push(plan_apt_autoclean_with(
                        def,
                        &table,
                        Path::new("/var/cache/apt/archives"),
                        sim,
                        locks_busy,
                    ));
                }
                "apt_autoremove_preview" => {
                    let (locks_busy, _) = pkg::apt_locks_busy();
                    let sim = pkg::simulate_apt("autoremove");
                    let forbidden = pkg::load_dpkg_forbidden().unwrap_or_else(|_| {
                        sim.as_ref()
                            .ok()
                            .map(|pk| pk.iter().map(|p| p.name.clone()).collect())
                            .unwrap_or_default()
                    });
                    let protected = pkg::load_protected_packages(Path::new(
                        "/etc/dux/cleaner-protect-packages",
                    ))
                    .unwrap_or_else(|_| {
                        sim.as_ref()
                            .ok()
                            .map(|pk| pk.iter().map(|p| p.name.clone()).collect())
                            .unwrap_or_default()
                    });
                    let mut p = plan_apt_autoremove_with(
                        def, &table, sim, &forbidden, &protected, locks_busy,
                    );
                    if p.status == Status::Eligible && pkg::trusted_tool("apt-get").is_some() {
                        super::pkgx::promote_apt_autoremove(
                            &mut p,
                            &super::pkgx::dpkg_installed_sizes(),
                        );
                    }
                    plans.push(p);
                }
                "pacman_cache_preview" => {
                    let cache_dir = Path::new("/var/cache/pacman/pkg");
                    let tool_present = pkg::trusted_tool("paccache").is_some();
                    if !tool_present {
                        plans.push(super::providers::plan_pacman_cache_with(
                            def,
                            &table,
                            cache_dir,
                            &[],
                            Err("missing".into()),
                            false,
                            false,
                            now,
                        ));
                    } else if !cache_dir.is_dir() {
                        plans.push(unavailable_builtin_row(def, Reason::MissingMarker));
                    } else {
                        let (held, unknown) = pkg::pacman_lock_busy();
                        let cands = pkg::run_paccache_dry_run(cache_dir);
                        let all_files = super::providers::top_level_package_files(cache_dir);
                        let mut p = super::providers::plan_pacman_cache_with(
                            def,
                            &table,
                            cache_dir,
                            &all_files,
                            cands,
                            true,
                            held || unknown,
                            now,
                        );
                        super::pkgx::promote_pacman(&mut p);
                        plans.push(p);
                    }
                }
                "dnf_cache_preview" => {
                    let (locks_busy, _) = dnf_locks_busy();
                    let roots = [
                        PathBuf::from("/var/cache/libdnf5"),
                        PathBuf::from("/var/cache/dnf"),
                    ];
                    let mut n = 0;
                    for r in &roots {
                        if r.is_dir() {
                            n += 1;
                            plans.push(super::providers::plan_dnf_cache_dir_with(
                                def, &table, r, now, locks_busy,
                            ));
                        }
                    }
                    if n == 0 {
                        plans.push(unavailable_builtin_row(def, Reason::MissingMarker));
                    }
                }
                "dnf_obsolete_preview" => {
                    if pkg::trusted_tool("dnf").is_none() && crate::util::which("dnf").is_none() {
                        plans.push(unavailable_builtin_row(def, Reason::MissingTool));
                    } else {
                        let (locks_busy, _) = dnf_locks_busy();
                        let sim = pkg::simulate_dnf_obsoletes();
                        let sizes = pkg::rpm_installed_sizes().unwrap_or_default();
                        let protected = pkg::load_protected_packages(Path::new(
                            "/etc/dux/cleaner-protect-packages",
                        ))
                        .unwrap_or_default();
                        let mut p = super::providers::plan_dnf_obsolete_with(
                            def, &table, sim, &sizes, &protected, locks_busy,
                        );
                        super::pkgx::promote_dnf_obsolete(&mut p, &super::pkgx::rpm_erase_test);
                        plans.push(p);
                    }
                }
                "zypper_cache_preview" => {
                    let archive_root = Path::new("/var/cache/zypp/packages");
                    if !archive_root.is_dir() {
                        plans.push(unavailable_builtin_row(def, Reason::MissingMarker));
                    } else {
                        let lock_busy = super::activity::probe_lock(Path::new("/var/run/zypp.pid"))
                            == super::activity::LockProbe::Held;
                        let mut p = super::providers::plan_zypper_cache_with(
                            def,
                            &table,
                            archive_root,
                            now,
                            lock_busy,
                        );
                        if p.status == Status::Eligible {
                            let whole =
                                super::pkgx::cache_tree_size(Path::new(super::pkgx::ZYPP_CACHE));
                            super::pkgx::promote_zypper(&mut p, whole);
                        }
                        plans.push(p);
                    }
                }
                "apt_lists_preview" => {
                    let lists = Path::new("/var/lib/apt/lists");
                    if !lists.is_dir() {
                        plans.push(unavailable_builtin_row(def, Reason::MissingMarker));
                    } else {
                        let (locks_busy, _) = pkg::apt_locks_busy();
                        plans.push(super::providers::plan_apt_lists_with(
                            def, &table, lists, now, locks_busy,
                        ));
                    }
                }
                "ci_github_actions" | "ci_gitlab_runner" | "ci_jenkins" => {
                    let sr = ci_search_roots(&def.provider, &accounts);
                    plans.extend(super::providers::plan_ci_workspaces(def, &sr, &table, now));
                }
                "nginx_proxy_cache" => {
                    let cr = load_nginx_roots();
                    let web: Vec<PathBuf> = crate::catalog::web_roots()
                        .into_iter()
                        .map(PathBuf::from)
                        .collect();
                    plans.extend(super::providers::plan_proxy_cache_provider(
                        def, &cr, &web, &table, now,
                    ));
                }
                "apache_proxy_cache" => {
                    let cr = load_apache_roots();
                    let web: Vec<PathBuf> = crate::catalog::web_roots()
                        .into_iter()
                        .map(PathBuf::from)
                        .collect();
                    plans.extend(super::providers::plan_proxy_cache_provider(
                        def, &cr, &web, &table, now,
                    ));
                }
                "docker_runtime_preview"
                | "podman_runtime_preview"
                | "buildkit_runtime_preview"
                | "containerd_runtime_preview" => {
                    plans.push(super::runtime::collect_runtime_plan(def));
                }
                _ => plans.extend(super::extra::collect(def, &accounts, &table, now)),
            }
        }
    }

    if !local.rejected {
        for def in &local.defs {
            plans.push(plan_local_provider(def, &local_roots_used, &table, now));
        }
    }

    apply_brake(&mut plans, Path::new(crate::cleanup::KILL_SWITCH).exists());
    preview::resolve_overlaps(&mut plans);
    plans.sort_by(|a, b| {
        a.id.cmp(&b.id)
            .then_with(|| a.owner_uid.cmp(&b.owner_uid))
            .then_with(|| a.target.as_os_str().cmp(b.target.as_os_str()))
    });
    SnapshotOut {
        plans,
        local,
        roots_error: roots_res.err(),
    }
}

pub fn dnf_locks_busy() -> (bool, bool) {
    for p in ["/var/run/dnf.pid", "/var/lib/dnf/lock"] {
        match super::activity::probe_lock(Path::new(p)) {
            super::activity::LockProbe::Held => return (true, false),
            super::activity::LockProbe::Unknown => return (false, true),
            super::activity::LockProbe::Free => {}
        }
    }
    (false, false)
}

fn unavailable_builtin_row(def: &CleanerDef, reason: Reason) -> InstancePlan {
    let mut p = base_instance_from_def(def, PathBuf::from("/"), PathBuf::from("/"), 0);
    p.status = Status::Unavailable;
    p.reason = Some(reason);
    p.finalize_status();
    p
}

/// Shadow parity comparator (T15): every file selected by the new selective
/// Cargo provider must lie inside the legacy rule's removal set (containment).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(test)]
pub struct ShadowReport {
    pub legacy_files: usize,
    pub new_files: usize,
    pub outside_legacy: usize,
    pub legacy_bytes: u64,
    pub new_bytes: u64,
}

#[cfg(test)]
pub fn shadow_compare(
    legacy: &std::collections::BTreeMap<PathBuf, u64>,
    new_included: &[(PathBuf, u64)],
) -> ShadowReport {
    let mut outside = 0usize;
    let mut new_bytes = 0u64;
    for (p, b) in new_included {
        if !legacy.contains_key(p) {
            outside += 1;
        }
        new_bytes = new_bytes.saturating_add(*b);
    }
    ShadowReport {
        legacy_files: legacy.len(),
        new_files: new_included.len(),
        outside_legacy: outside,
        legacy_bytes: legacy.values().fold(0u64, |a, b| a.saturating_add(*b)),
        new_bytes,
    }
}

/// Resolve an explicit instance for apply: refuses zero or ambiguous
/// multi-instance matches unless `--owner-uid` / `--path` narrows to one.
pub fn select_single_instance<'a>(
    plans: &'a [InstancePlan],
    id: &str,
    owner_uid: Option<u32>,
    path: Option<&Path>,
) -> Result<&'a InstancePlan, String> {
    let m: Vec<&InstancePlan> = plans
        .iter()
        .filter(|p| {
            p.id == id
                && owner_uid.is_none_or(|u| p.owner_uid == u)
                && path.is_none_or(|tp| p.target == tp)
        })
        .collect();
    match m.len() {
        0 => Err(format!(
            "no cleaner instance matches id `{id}` and given filters"
        )),
        1 => Ok(m[0]),
        n => Err(format!(
            "{n} instances match `{id}`; narrow with --owner-uid or --path"
        )),
    }
}

/// Apply action brake state to plans (C10 `disabled`/`policy_denied`).
pub fn apply_brake(plans: &mut [InstancePlan], brake_active: bool) {
    if !brake_active {
        return;
    }
    for p in plans.iter_mut() {
        if p.status == Status::Eligible {
            p.status = Status::Disabled;
            p.reason = Some(Reason::PolicyDenied);
            p.finalize_status();
        }
    }
}

/// Pure validation summary for `dux cleaners validate` (built-ins, roots,
/// local set). Returns `(ok, error_messages)`. Never executes anything.
pub fn validation_report(
    builtins: &Result<Vec<CleanerDef>, Vec<String>>,
    local: &LocalLoadOutcome,
    roots_error: Option<&str>,
) -> (bool, Vec<String>) {
    let mut errors = Vec::new();
    match builtins {
        Ok(_) => {}
        Err(e) => errors.extend(e.iter().cloned()),
    }
    if let Some(r) = roots_error {
        errors.push(format!("[cleaners] roots: {r}"));
    }
    if local.rejected {
        errors.extend(local.errors.iter().cloned());
        if local.errors.is_empty() {
            errors.push("local cleaner set rejected".into());
        }
    } else {
        // Individual validation errors outside full set rejection should not
        // silently pass validation (loader already treats any as rejection).
        errors.extend(local.errors.iter().cloned());
    }
    errors.sort();
    errors.dedup();
    (errors.is_empty(), errors)
}

fn human_u64(b: u64) -> String {
    crate::util::human(i64::try_from(b).unwrap_or(i64::MAX))
}

fn esc_text(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().flat_map(|c| c.escape_debug()).collect();
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
    }
    out
}

/// Pad or truncate a PLAIN (no ANSI) string by character count, so wrapping
/// colour codes around padded text never breaks column alignment.
fn pad_plain(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n >= width {
        return s.chars().take(width).collect();
    }
    let mut out = s.to_string();
    for _ in 0..(width - n) {
        out.push(' ');
    }
    out
}

fn pad_left_plain(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n >= width {
        return s.chars().take(width).collect();
    }
    format!("{:>width$}", "", width = width - n) + s
}

fn paint(color: &str, padded: &str, reset: &str) -> String {
    format!("{color}{padded}{reset}")
}

fn safety_color(s: RuleSafety, c: &crate::util::Colors) -> &str {
    match s {
        RuleSafety::Safe => c.green,
        RuleSafety::Caution => c.yellow,
        RuleSafety::Risky => c.red,
    }
}

/// Plain-English explanation of status/reason so `cleaners list` is self-explanatory.
pub fn reason_explanation(status: Status, reason: Option<Reason>) -> String {
    if status == Status::Disabled {
        return "disabled by config or action brake".into();
    }
    if status == Status::Invalid {
        return "rule failed validation (run `dux cleaners validate`)".into();
    }
    match (status, reason) {
        (Status::Blocked, Some(Reason::Retained)) => {
            "held by retention (too young, too small or keep-N rule)".into()
        }
        (Status::Blocked, Some(Reason::Busy)) => {
            "in use right now (process or open file active)".into()
        }
        (Status::Blocked, Some(Reason::LockHeld)) => {
            "lock held by a running package manager / tool".into()
        }
        (Status::Blocked, Some(Reason::Protected)) => {
            "protected by never-touch or web-root policy".into()
        }
        (Status::Blocked, Some(Reason::Conflict)) => {
            "overlaps files already claimed by another rule".into()
        }
        (Status::Blocked, Some(Reason::PolicyDenied)) => {
            "refused by safety policy (core/kernel/protected)".into()
        }
        (Status::Blocked, Some(Reason::VisibilityUnknown)) => {
            "cannot verify process or lock safety (fails closed)".into()
        }
        (Status::Blocked, Some(Reason::ScopeChanged)) => {
            "scope or package set could not be verified".into()
        }
        (Status::Unavailable, Some(Reason::MissingTool)) => {
            "missing tool — executable not installed on this host".into()
        }
        (Status::Unavailable, Some(Reason::MissingMarker)) => {
            "missing marker — cache folder or app not present here".into()
        }
        (Status::Eligible, None) => "eligible for preview".into(),
        _ => status.as_str().to_string(),
    }
}

/// Friendly colorized terminal view of a cleaner snapshot (`dux cleaners list`
/// text only; `--json` keeps the exact `dux.cleaners/1` contract). Groups
/// eligible -> blocked/other -> unavailable (unavailable collapsed unless
/// `show_all`), with human-readable sizes and plain-English explanations.
pub fn format_list_text(snap: &SnapshotOut, show_all: bool, c: &crate::util::Colors) -> String {
    let mut elig: Vec<&InstancePlan> = snap
        .plans
        .iter()
        .filter(|p| p.status == Status::Eligible)
        .collect();
    let mut other: Vec<&InstancePlan> = snap
        .plans
        .iter()
        .filter(|p| !matches!(p.status, Status::Eligible | Status::Unavailable))
        .collect();
    let mut unavail: Vec<&InstancePlan> = snap
        .plans
        .iter()
        .filter(|p| p.status == Status::Unavailable)
        .collect();
    elig.sort_by(|a, b| {
        b.eligible_bytes()
            .unwrap_or(0)
            .cmp(&a.eligible_bytes().unwrap_or(0))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.owner_uid.cmp(&b.owner_uid))
    });
    other.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.owner_uid.cmp(&b.owner_uid)));
    unavail.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.owner_uid.cmp(&b.owner_uid)));

    let elig_bytes: u64 = elig
        .iter()
        .filter_map(|p| p.eligible_bytes())
        .fold(0u64, u64::saturating_add);
    let n_built = snap
        .plans
        .iter()
        .filter(|p| p.origin == OriginKind::Builtin)
        .count();
    let n_local = snap.plans.len() - n_built;

    let mut out = String::new();
    out.push_str(&format!(
        "{}Cleaner registry{}: {} built-in + {} local instances · {}auto cleanup OFF for every new rule{}\n",
        c.bold, c.reset, n_built, n_local, c.green, c.reset
    ));
    out.push_str(&format!(
        "  {}{} eligible{} ({} reclaimable)   ·   {} blocked/other   ·   {} unavailable{}\n\n",
        c.green,
        elig.len(),
        c.reset,
        human_u64(elig_bytes),
        other.len(),
        unavail.len(),
        c.reset
    ));

    if snap.local.rejected || snap.roots_error.is_some() {
        out.push_str(&format!(
            "{}! Local rules rejected or roots invalid — run `dux cleaners validate` for full file/field errors{}\n",
            c.red, c.reset
        ));
        for e in snap.local.errors.iter().take(4) {
            out.push_str(&format!("    {}{}{}\n", c.red, esc_text(e, 120), c.reset));
        }
        out.push('\n');
    }

    let row_cols = |status_badge: &str,
                    st_color: &str,
                    p: &InstancePlan,
                    bytes_plain: &str,
                    items: u64,
                    tail: &str|
     -> String {
        let id_plain = pad_plain(&esc_text(&p.id, 34), 36);
        let rating_plain = pad_plain(&format!("[{}]", p.safety.as_str().to_ascii_uppercase()), 9);
        let b_plain = pad_left_plain(bytes_plain, 11);
        let n_plain = pad_left_plain(&items.to_string(), 6);
        format!(
            "{} {} {} {} {}  {}",
            paint(st_color, &pad_plain(status_badge, 10), c.reset),
            paint(c.bold, &id_plain, c.reset),
            paint(safety_color(p.safety, c), &rating_plain, c.reset),
            b_plain,
            n_plain,
            tail
        )
    };

    // READY section
    out.push_str(&format!(
        "{}{}READY TO PREVIEW / APPLY — eligible ({} rules){}\n",
        c.green,
        c.bold,
        elig.len(),
        c.reset
    ));
    out.push_str(&format!(
        "{}{}{}\n",
        c.dim,
        {
            let hp = format!(
                "{} {} {} {} {}  {}",
                pad_plain("STATUS", 10),
                pad_plain("RULE ID", 36),
                pad_plain("RATING", 9),
                pad_left_plain("BYTES", 11),
                pad_left_plain("ITEMS", 6),
                "EXPLANATION (bytes shown are reclaimable)"
            );
            hp
        },
        c.reset
    ));
    if elig.is_empty() {
        out.push_str(&format!(
            "  {}(none eligible right now){}\n",
            c.dim, c.reset
        ));
    }
    for p in &elig {
        let mode_tag = if p.report_only {
            format!("{}{}{}", c.cyan, "REPORT-ONLY", c.reset)
        } else if p.origin == OriginKind::Local {
            format!("{}typed confirm{}", c.yellow, c.reset)
        } else {
            format!("{}--yes or --confirm{}", c.green, c.reset)
        };
        out.push_str(&row_cols(
            "ELIGIBLE",
            &format!("{}{}", c.bold, c.green),
            p,
            &human_u64(p.eligible_bytes().unwrap_or(0)),
            p.eligible_files(),
            &mode_tag,
        ));
        out.push('\n');
        let detail = format!(
            "{}  ·  at {}",
            esc_text(&p.summary, 72),
            esc_text(&p.target.to_string_lossy(), 48)
        );
        let info = format!("    {}{}{}\n", c.dim, detail, c.reset);
        out.push_str(&info);
    }
    out.push('\n');

    // BLOCKED section
    out.push_str(&format!(
        "{}{}BLOCKED / KEPT BACK FOR SAFETY ({} rules){}\n",
        c.yellow,
        c.bold,
        other.len(),
        c.reset
    ));
    let hp_b = format!(
        "{} {} {} {} {}  {}",
        pad_plain("STATUS", 10),
        pad_plain("RULE ID", 36),
        pad_plain("RATING", 9),
        pad_left_plain("BYTES", 11),
        pad_left_plain("ITEMS", 6),
        "WHY BLOCKED (bytes/items shown are withheld, not deleted)"
    );
    out.push_str(&format!("{}{}{}\n", c.dim, hp_b, c.reset));
    if other.is_empty() {
        out.push_str(&format!("  {}(nothing blocked){}\n", c.dim, c.reset));
    }
    for p in other {
        let st_label = match p.status {
            Status::Blocked => "BLOCKED",
            Status::Disabled => "DISABLED",
            Status::Invalid => "INVALID",
            _ => p.status.as_str(),
        };
        let st_col = match p.status {
            Status::Disabled => c.blue,
            Status::Invalid => c.red,
            _ => c.yellow,
        };
        let tail = esc_text(&reason_explanation(p.status, p.reason), 62);
        out.push_str(&row_cols(
            st_label,
            st_col,
            p,
            &human_u64(p.blocked_bytes()),
            p.blocked_files(),
            &tail,
        ));
        out.push('\n');
    }
    out.push('\n');

    // UNAVAILABLE section
    if unavail.is_empty() {
        // nothing to show
    } else if show_all {
        out.push_str(&format!(
            "{}{}UNAVAILABLE — tool or cache not on this system ({} rules){}\n",
            c.cyan,
            c.bold,
            unavail.len(),
            c.reset
        ));
        for p in &unavail {
            let tail = esc_text(&reason_explanation(p.status, p.reason), 62);
            out.push_str(&row_cols("UNAVAIL", c.dim, p, "—", 0, &tail));
            out.push('\n');
        }
    } else {
        out.push_str(&format!(
            "{}({} unavailable rules hidden — tools/caches not installed here; show them with: dux cleaners list --all){}\n",
            c.dim, unavail.len(), c.reset
        ));
    }

    out.push_str(&format!(
        "\n{}Next steps:  explain: dux fix --explain <id> --details   ·   preview: dux cleaners apply <id>   ·   apply built-in: sudo dux cleaners apply <id> --yes{}\n{}Local rules require exact typed confirmation:  sudo dux cleaners apply <local.id> --confirm <target-path>{}\n",
        c.dim, c.reset, c.dim, c.reset
    ));
    out
}

/// Cached `dux.cleaners/1` summary for the read-only HTTP endpoint (30s TTL)
/// so repeated dashboard API polls do not spawn simulation probes each hit.
fn refresh_shared_cache() -> (serde_json::Value, String) {
    static CACHE: std::sync::Mutex<Option<(i64, serde_json::Value, String)>> =
        std::sync::Mutex::new(None);
    let now = crate::util::now_secs();
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ts, doc, metrics)) = guard.as_ref() {
        if cache_entry_fresh(*ts, now, 30) {
            return (doc.clone(), metrics.clone());
        }
    }
    let snap = collect_snapshot();
    let doc = snap.summary_document();
    let metrics = preview::prometheus_cleaner_metrics(&snap.plans);
    *guard = Some((now, doc.clone(), metrics.clone()));
    (doc, metrics)
}

pub fn cached_summary_document() -> serde_json::Value {
    refresh_shared_cache().0
}

pub fn cached_prometheus_metrics() -> String {
    refresh_shared_cache().1
}

pub fn cache_entry_fresh(stored_at: i64, now: i64, ttl_secs: i64) -> bool {
    now >= stored_at && now.saturating_sub(stored_at) < ttl_secs
}

trait RootUid {
    fn uid_or_zero(&self) -> u32;
}
impl RootUid for ApprovedRoot {
    fn uid_or_zero(&self) -> u32 {
        std::fs::metadata(&self.path).map(|m| m.uid()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmpdir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("dux-reg-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_aged(path: &Path, days: u64, bytes: usize, now: i64) {
        if let Some(par) = path.parent() {
            std::fs::create_dir_all(par).unwrap();
        }
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
        let t = now - (days * 86_400) as i64;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        use std::os::unix::ffi::OsStrExt;
        let ts = [
            libc::timespec {
                tv_sec: t as _,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: t as _,
                tv_nsec: 0,
            },
        ];
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
            0
        );
    }

    #[test]
    fn brake_disables_eligible_plans_with_policy_denied() {
        let mut p = InstancePlan::blank("builtin.x", OriginKind::Builtin, PathBuf::from("/t"));
        p.status = Status::Eligible;
        p.reason = None;
        p.native_program = Some("apt-get".into());
        p.native_items = 2;
        p.native_bytes = Some(100);
        p.finalize_status();
        assert_eq!(p.status, Status::Eligible);
        let mut plans = vec![p];
        apply_brake(&mut plans, false);
        assert_eq!(plans[0].status, Status::Eligible);
        apply_brake(&mut plans, true);
        assert_eq!(plans[0].status, Status::Disabled);
        assert_eq!(plans[0].reason, Some(Reason::PolicyDenied));
        assert_eq!(plans[0].to_summary_json()["eligible_bytes"], 0);
    }

    fn test_colors(on: bool) -> crate::util::Colors {
        let p = |s: &'static str| if on { s } else { "" };
        crate::util::Colors {
            bold: p("\x1b[1m"),
            dim: p("\x1b[2m"),
            red: p("\x1b[31m"),
            yellow: p("\x1b[33m"),
            green: p("\x1b[32m"),
            blue: p("\x1b[34m"),
            cyan: p("\x1b[36m"),
            reset: p("\x1b[0m"),
        }
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\u{1b}' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn friendly_list_text_groups_explains_hides_unavailable_and_aligns_colors() {
        let mk = |id: &str, st: Status, rsn: Option<Reason>| {
            let mut p =
                InstancePlan::blank(id, OriginKind::Builtin, PathBuf::from("/tmp/cache-target"));
            p.status = st;
            p.reason = rsn;
            p.safety = RuleSafety::Caution;
            p.summary = "Short summary with control char \u{7} escaped".into();
            if st == Status::Eligible {
                p.native_items = 5;
                p.native_bytes = Some(150 << 20);
                p.report_only = true;
                p.files.clear();
            }
            p
        };
        let plans = vec![
            mk("builtin.aaa-ready", Status::Eligible, None),
            mk("builtin.bbb-block", Status::Blocked, Some(Reason::Retained)),
            mk(
                "builtin.ccc-tool",
                Status::Unavailable,
                Some(Reason::MissingTool),
            ),
            mk(
                "builtin.ddd-marker",
                Status::Unavailable,
                Some(Reason::MissingMarker),
            ),
        ];
        let snap = SnapshotOut {
            plans,
            local: LocalLoadOutcome::default(),
            roots_error: None,
        };
        let plain = format_list_text(&snap, false, &test_colors(false));
        assert!(!plain.contains('\x1b'), "no ANSI when colors off");
        assert!(plain.contains("READY TO PREVIEW / APPLY"));
        assert!(
            plain.contains("REPORT-ONLY"),
            "report-only explicitly tagged"
        );
        assert!(
            plain.contains("held by retention"),
            "plain-English retention reason"
        );
        assert!(
            plain.contains("unavailable rules hidden"),
            "unavailable collapsed by default"
        );
        assert!(
            !plain.contains("builtin.ccc-tool"),
            "unavailable ID hidden by default"
        );
        assert!(
            plain.contains(&human_u64(150 << 20)),
            "human-readable size shown"
        );
        assert!(!plain.contains("short summary") || plain.contains("Short summary"));
        assert!(
            plain.contains("\\u{7}") || plain.contains("Short summary"),
            "control chars escaped"
        );
        assert!(!plain.contains('\u{7}'), "raw control bell never emitted");

        let all_txt = format_list_text(&snap, true, &test_colors(false));
        assert!(all_txt.contains("builtin.ccc-tool") && all_txt.contains("builtin.ddd-marker"));
        assert!(all_txt.contains("missing tool") && all_txt.contains("missing marker"));

        let colored = format_list_text(&snap, false, &test_colors(true));
        assert!(
            colored.contains("\x1b[32m"),
            "ANSI colors emitted when enabled"
        );
        assert_eq!(
            strip_ansi(&colored),
            plain,
            "ANSI codes never change padding/alignment"
        );
    }

    #[test]
    fn select_single_instance_disambiguation() {
        let mut a = InstancePlan::blank("builtin.x", OriginKind::Builtin, PathBuf::from("/h/a"));
        a.owner_uid = 1000;
        let mut b = InstancePlan::blank("builtin.x", OriginKind::Builtin, PathBuf::from("/h/b"));
        b.owner_uid = 1001;
        let plans = vec![a.clone(), b.clone()];
        assert!(select_single_instance(&plans, "builtin.x", None, None).is_err());
        assert!(select_single_instance(&plans, "nope", None, None).is_err());
        assert_eq!(
            select_single_instance(&plans, "builtin.x", Some(1001), None)
                .unwrap()
                .target,
            PathBuf::from("/h/b")
        );
        assert_eq!(
            select_single_instance(&plans, "builtin.x", None, Some(Path::new("/h/a")))
                .unwrap()
                .owner_uid,
            1000
        );
    }

    #[test]
    fn validation_report_and_cache_freshness() {
        let ok_b = builtin_defs();
        let ok_local = LocalLoadOutcome::default();
        assert!(validation_report(&ok_b, &ok_local, None).0);
        let mut bad_local = LocalLoadOutcome {
            rejected: true,
            errors: vec!["10-x.toml: bad field".into()],
            ..Default::default()
        };
        assert!(!validation_report(&ok_b, &bad_local, None).0);
        assert!(!validation_report(&ok_b, &ok_local, Some("bad root")).0);
        let err_b: Result<Vec<CleanerDef>, Vec<String>> = Err(vec!["bad builtin".into()]);
        assert!(!validation_report(&err_b, &ok_local, None).0);
        bad_local.errors.clear();
        assert!(!validation_report(&ok_b, &bad_local, None).0);

        assert!(cache_entry_fresh(100, 129, 30));
        assert!(!cache_entry_fresh(100, 130, 30));
        assert!(
            !cache_entry_fresh(100, 50, 30),
            "clock going backwards is not fresh"
        );
    }

    #[test]
    fn all_embedded_builtins_pass_production_validator() {
        let defs = builtin_defs().unwrap();
        assert_eq!(defs.len(), super::super::defs::BUILTIN_TOMLS.len());
        assert_eq!(defs.len(), 50);
        for d in &defs {
            assert!(d.origin == OriginKind::Builtin && !d.auto);
            assert!(BUILTIN_PROVIDERS.contains(&d.provider.as_str()));
        }
    }

    #[test]
    fn passwd_account_parsing_and_dedup() {
        let t = "root:x:0:0:root:/root:/bin/bash\nu1:x:1000:1000::/home/u1:/bin/sh\nu2:x:1000:1000::/home/u1:/bin/sh\nsys:x:999:999::/nonexistent:/usr/sbin/nologin\nshort:x:1\n";
        let a = parse_accounts(t);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].name, "root");
        assert_eq!(a[1].uid, 1000);
    }

    #[test]
    fn cargo_provider_fixtures_positive_nearmatch_hardlink_active_and_lock() {
        let root = tmpdir("cargo");
        let home = root.join("home/u1");
        let cache = home.join(".cargo/registry/cache");
        std::fs::create_dir_all(cache.join("index.crates.io-abc")).unwrap();
        // Ensure cargo tool discoverable: place fake cargo binary in ~/.cargo/bin.
        let cargo_bin = home.join(".cargo/bin");
        std::fs::create_dir_all(&cargo_bin).unwrap();
        let cb = cargo_bin.join("cargo");
        std::fs::write(&cb, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&cb, PermissionsExt::from_mode(0o755)).unwrap();

        let now = crate::util::now_secs();
        let acct = Account {
            name: "u1".into(),
            uid: 1234,
            home: home.clone(),
        };
        let empty_table = ProcessTable::default();

        // 1. Only old small crates (< minimum_bytes 100 MiB) -> Blocked/Retained.
        let old_crate = cache.join("index.crates.io-abc/foo-1.0.crate");
        write_aged(&old_crate, 40, 4096, now);
        let p = plan_user_provider(
            &builtin_defs().unwrap()[0],
            std::slice::from_ref(&acct),
            &empty_table,
            now,
        );
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].status, Status::Blocked);
        assert_eq!(p[0].reason, Some(Reason::Retained));

        // 2. Add enough old .crate bytes (>100 MiB via sparse file metadata? sparse has 0 blocks!)
        // Use small files but override minimum_bytes via test def clone for pure behavior,
        // plus one real minimum_bytes check using small threshold below.
        let def = {
            let mut d = builtin_defs().unwrap()[0].clone();
            d.retention.minimum_bytes = 4096;
            d
        };
        // Near-match: young crate, non-.crate file, hardlinked crate, symlink crate, sqlite/lock.
        write_aged(&cache.join("young.crate"), 5, 4096, now);
        write_aged(&cache.join("readme.txt"), 90, 4096, now);
        write_aged(&cache.join("bad.sqlite"), 90, 4096, now);
        let hl_orig = root.join("outside-hardlink.crate");
        write_aged(&hl_orig, 90, 8192, now);
        std::fs::hard_link(&hl_orig, cache.join("linked.crate")).unwrap();
        std::os::unix::fs::symlink(&hl_orig, cache.join("sym.crate")).unwrap();

        let p = plan_user_provider(&def, std::slice::from_ref(&acct), &empty_table, now);
        assert_eq!(
            p[0].status,
            Status::Eligible,
            "eligible with small threshold"
        );
        assert_eq!(
            p[0].eligible_files(),
            1,
            "only old single-link .crate selected"
        );
        let inc: Vec<&FileItem> = p[0].files.iter().filter(|f| f.include).collect();
        assert_eq!(inc[0].path, old_crate);
        assert_eq!(
            enumerate_cache_files(&cache, 30, now, Some(".crate"), 5).hardlinks_skipped,
            1
        );

        // 3. Active-use: process has open fd inside cache -> Blocked/Busy.
        let mut busy_row = crate::cleaners::activity::ProcessRow::test_row(555, 1234, "other-proc");
        busy_row.fd_targets.push(old_crate.clone());
        let busy_table = ProcessTable {
            rows: vec![busy_row],
            ..Default::default()
        };
        let pb = plan_user_provider(&def, std::slice::from_ref(&acct), &busy_table, now);
        assert_eq!(pb[0].status, Status::Blocked);
        assert_eq!(pb[0].reason, Some(Reason::Busy));

        // 4. Lock file held on .cargo/.package-cache -> Blocked/LockHeld.
        let lock_path = home.join(".cargo/.package-cache");
        std::fs::write(&lock_path, b"").unwrap();
        let lf = std::fs::File::open(&lock_path).unwrap();
        assert_eq!(
            unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lf), libc::LOCK_EX) },
            0
        );
        let pl = plan_user_provider(&def, std::slice::from_ref(&acct), &empty_table, now);
        assert_eq!(pl[0].status, Status::Blocked);
        assert_eq!(pl[0].reason, Some(Reason::LockHeld));
        unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lf), libc::LOCK_UN) };
        drop(lf);

        // 5. Partial process visibility for owner UID (or root) blocks (Unknown).
        let mut partial = ProcessTable {
            partial_uids: [1234u32].into_iter().collect(),
            ..Default::default()
        };
        assert_eq!(
            plan_user_provider(&def, std::slice::from_ref(&acct), &partial, now)[0].status,
            Status::Blocked
        );
        partial.partial_uids.clear();
        partial.partial_uids.insert(9999); // unrelated UID -> still eligible
        assert_eq!(
            plan_user_provider(&def, std::slice::from_ref(&acct), &partial, now)[0].status,
            Status::Eligible
        );

        // 6. Marker absence -> Unavailable/MissingMarker.
        let acct2 = Account {
            name: "nobodyhome".into(),
            uid: 1235,
            home: root.join("empty-home"),
        };
        std::fs::create_dir_all(&acct2.home).unwrap();
        let mut d_tool_no_check = def.clone();
        d_tool_no_check.detect.requires_tools.clear();
        let pm = plan_user_provider(&d_tool_no_check, &[acct2], &empty_table, now);
        assert_eq!(pm[0].status, Status::Unavailable);
        assert_eq!(pm[0].reason, Some(Reason::MissingMarker));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn local_provider_stays_within_root_and_blocks_hardlinks() {
        let root = tmpdir("locprov");
        let cache = root.join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let now = crate::util::now_secs();
        let f = cache.join("old.cache");
        write_aged(&f, 20, 5000, now);
        let ext_link = root.join("external.bin");
        write_aged(&ext_link, 20, 5000, now);
        std::fs::hard_link(&ext_link, cache.join("hardlink.cache")).unwrap();

        let local_toml = r#"
schema = 1
id = "local.app-cache"
revision = 1
name = "App cache"
category = "tool_caches"
provider = "aged_cache_files"
safety = "caution"
summary = "Old app cache"
recovery = "Rebuilds"
[detect]
scope = "approved_cache"
root_id = "app-cache"
relative_path = "cache"
requires_tools = []
[retention]
minimum_age_days = 14
minimum_bytes = 0
"#;
        let def = validate::validate_str(local_toml, OriginKind::Local).unwrap();
        let roots = vec![ApprovedRoot {
            id: "app-cache".into(),
            path: root.clone(),
        }];
        let p = plan_local_provider(&def, &roots, &ProcessTable::default(), now);
        assert_eq!(p.status, Status::Eligible, "{:?} {:?}", p.status, p.reason);
        assert_eq!(
            p.eligible_files(),
            1,
            "hardlink excluded from local cache plan"
        );
        // Symlinked target escaping approved root -> Unavailable.
        let outside = tmpdir("outside");
        let link_toml =
            local_toml.replace("relative_path = \"cache\"", "relative_path = \"linkcache\"");
        std::os::unix::fs::symlink(&outside, root.join("linkcache")).unwrap();
        let def2 = validate::validate_str(&link_toml, OriginKind::Local).unwrap();
        let p2 = plan_local_provider(&def2, &roots, &ProcessTable::default(), now);
        assert_eq!(p2.status, Status::Unavailable);

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn apt_planners_screening_and_report_only_and_autoclean_manual() {
        let defs = builtin_defs().unwrap();
        let apt_def = defs.iter().find(|d| d.provider == "apt_autoclean").unwrap();
        let aut_def = defs
            .iter()
            .find(|d| d.provider == "apt_autoremove_preview")
            .unwrap();
        let table = ProcessTable::default();

        let tmp = tmpdir("apt");
        std::fs::write(tmp.join("foo_1.0_amd64.deb"), vec![b'x'; 32 << 20]).unwrap();
        let sim_ok = Ok(vec![PackageChange {
            name: "foo".into(),
            version: Some("1.0".into()),
        }]);
        let p = plan_apt_autoclean_with(apt_def, &table, &tmp, sim_ok, false);
        assert_eq!(p.status, Status::Eligible);
        assert!(!p.report_only);
        assert_eq!(p.native_program.as_deref(), Some("apt-get"));
        let summary = p.to_summary_json();
        assert_eq!(summary["auto_eligible"], false);

        // Native lock busy blocks.
        let p_lock = plan_apt_autoclean_with(
            apt_def,
            &table,
            &tmp,
            Ok(vec![PackageChange {
                name: "foo".into(),
                version: None,
            }]),
            true,
        );
        assert_eq!(p_lock.status, Status::Blocked);
        assert_eq!(p_lock.reason, Some(Reason::LockHeld));

        // Autoremove normal leaf package -> Eligible preview with report_only and NO native command.
        let leaf = Ok(vec![PackageChange {
            name: "leafpkg".into(),
            version: Some("2.0".into()),
        }]);
        let empty = BTreeSet::new();
        let r = plan_apt_autoremove_with(aut_def, &table, leaf, &empty, &empty, false);
        assert_eq!(r.status, Status::Eligible);
        assert!(r.report_only);
        assert!(
            r.native_program.is_none(),
            "autoremove preview never emits executable native command"
        );
        assert_eq!(r.packages.len(), 1);
        assert_eq!(r.to_summary_json()["eligible_files"], 1);
        assert_eq!(r.to_summary_json()["auto_eligible"], false);

        // Kernel package in simulation -> Blocked/PolicyDenied.
        let kern = Ok(vec![PackageChange {
            name: "linux-image-6.1.0".into(),
            version: None,
        }]);
        let rk = plan_apt_autoremove_with(aut_def, &table, kern, &empty, &empty, false);
        assert_eq!(rk.status, Status::Blocked);
        assert_eq!(rk.reason, Some(Reason::PolicyDenied));

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn single_proc_observation_per_pass_and_overlap_across_registry() {
        let calls = std::cell::Cell::new(0);
        // Use nonexistent accounts + missing local dir to run full build without host cache side effects.
        let tmp = tmpdir("pass");
        let local_dir = tmp.join("cleaners.d");
        let roots: Vec<ApprovedRoot> = Vec::new();
        let opts = crate::cleaners::local::LocalLoadOpts {
            expect_uid: 0,
            ..Default::default()
        };
        let mut collector = || {
            calls.set(calls.get() + 1);
            Ok(ProcessTable::default())
        };
        let out = build_snapshot_with(&mut collector, Vec::new(), Some((&local_dir, &roots, opts)));
        assert_eq!(
            calls.get(),
            1,
            "exactly one shared /proc observation per pass"
        );
        assert!(!out.local.rejected);
        // Deterministic summary order and envelope.
        let doc = out.summary_document();
        assert_eq!(doc["schema"], "dux.cleaners/1");
        let items = doc["items"].as_array().unwrap();
        let builtin_count = builtin_defs().unwrap().len();
        assert!(
            items.len() >= builtin_count,
            "at least one row per built-in with empty accounts/local: {} vs {}",
            items.len(),
            builtin_count
        );
        let unique_ids: std::collections::HashSet<&str> =
            items.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(unique_ids.len(), builtin_count, "every built-in id present");

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn cargo_shadow_containment_and_delta() {
        let root = tmpdir("shadow");
        let cache = root.join(".cargo/registry/cache");
        std::fs::create_dir_all(&cache).unwrap();
        let now = crate::util::now_secs();
        write_aged(&cache.join("old.crate"), 60, 4096, now);
        write_aged(&cache.join("young.crate"), 3, 4096, now);
        write_aged(&cache.join("metadata.json"), 60, 100, now);

        let legacy: std::collections::BTreeMap<PathBuf, u64> = std::fs::read_dir(&cache)
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let m = std::fs::metadata(&p).ok()?;
                m.is_file().then(|| (p, m.blocks() * 512))
            })
            .collect();
        let new_files: Vec<(PathBuf, u64)> =
            enumerate_cache_files(&cache, 30, now, Some(".crate"), 3)
                .files
                .into_iter()
                .filter(|f| f.include)
                .map(|f| (f.path, f.allocated))
                .collect();
        assert!(crate::catalog::is_legacy_cargo_download_cache(
            &cache.to_string_lossy()
        ));
        assert!(!crate::catalog::is_legacy_cargo_download_cache(
            &root.join("src").to_string_lossy()
        ));
        let rep = shadow_compare(&legacy, &new_files);
        assert_eq!(
            rep.outside_legacy, 0,
            "new selective set must be a subset of legacy scope"
        );
        assert_eq!(rep.legacy_files, 3);
        assert_eq!(rep.new_files, 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn npm_and_pip_selective_providers_and_c12_exclusions() {
        let root = tmpdir("npmpip");
        let now = crate::util::now_secs();
        let home = root.join("home/dev");
        let npm_c = home.join(".npm/_cacache/content-v2/sha512/aa/bb");
        let pip_c = home.join(".cache/pip/wheels/ab/cd");
        std::fs::create_dir_all(&npm_c).unwrap();
        std::fs::create_dir_all(&pip_c).unwrap();
        write_aged(&npm_c.join("content123"), 45, 8192, now);
        write_aged(&pip_c.join("package.whl"), 45, 8192, now);
        // Hardlink inside npm cache must be excluded.
        let ext = root.join("outside-whl");
        write_aged(&ext, 45, 8192, now);
        std::fs::hard_link(&ext, npm_c.join("linked-content")).unwrap();

        let acct = Account {
            name: "dev".into(),
            uid: 777,
            home: home.clone(),
        };
        let defs = builtin_defs().unwrap();
        let npm_def = &{
            let mut d = defs
                .iter()
                .find(|d| d.provider == "npm_cache")
                .unwrap()
                .clone();
            d.retention.minimum_bytes = 1024;
            d
        };
        let pip_def = &{
            let mut d = defs
                .iter()
                .find(|d| d.provider == "pip_cache")
                .unwrap()
                .clone();
            d.retention.minimum_bytes = 1024;
            d
        };

        let npm_plans = plan_user_provider(
            npm_def,
            std::slice::from_ref(&acct),
            &ProcessTable::default(),
            now,
        );
        assert_eq!(npm_plans[0].status, Status::Eligible);
        assert_eq!(
            npm_plans[0].eligible_files(),
            1,
            "hardlink in npm cache excluded"
        );
        assert_eq!(npm_plans[0].estimate, preview::Estimate::Estimated);

        // Active npm process owned by same user blocks npm cache; other user npm does not (owner scope).
        let npm_busy = ProcessTable {
            rows: vec![crate::cleaners::activity::ProcessRow::test_row(
                42, 777, "npm",
            )],
            ..Default::default()
        };
        assert_eq!(
            plan_user_provider(npm_def, std::slice::from_ref(&acct), &npm_busy, now)[0].reason,
            Some(Reason::Busy)
        );
        let other_npm = ProcessTable {
            rows: vec![crate::cleaners::activity::ProcessRow::test_row(
                43, 778, "npm",
            )],
            ..Default::default()
        };
        assert_eq!(
            plan_user_provider(npm_def, std::slice::from_ref(&acct), &other_npm, now)[0].status,
            Status::Eligible
        );

        // pip cache active pip process blocks.
        let pip_busy = ProcessTable {
            rows: vec![crate::cleaners::activity::ProcessRow::test_row(
                44, 777, "pip",
            )],
            ..Default::default()
        };
        assert_eq!(
            plan_user_provider(pip_def, std::slice::from_ref(&acct), &pip_busy, now)[0].status,
            Status::Blocked
        );

        // C12 exclusions regression: built-ins never target browser profiles/cookies or shred/SQLite vacuum.
        for d in &defs {
            assert!(!d.category.contains("browser"));
            for forbidden in [".mozilla", ".config", "cookies", "Login Data"] {
                assert!(
                    !d.detect.relative_path.contains(forbidden),
                    "{} path touches {forbidden}",
                    d.id
                );
            }
            for browser in ["mozilla", "chromium", "firefox"] {
                assert!(
                    !d.detect.relative_path.contains(browser)
                        || d.detect.relative_path.starts_with(".cache/"),
                    "{} names {browser} outside .cache",
                    d.id
                );
            }
            assert!(!d.summary.to_lowercase().contains("shred"));
            assert!(!d.provider.contains("sqlite") && !d.provider.contains("vacuum"));
            assert_ne!(d.category, "browser_history");
        }

        std::fs::remove_dir_all(&root).unwrap();
    }
}
