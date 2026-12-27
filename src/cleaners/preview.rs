//! Deterministic plans, overlap accounting, `dux.cleaners/1` JSON and the
//! guarded revalidating executor (C04, C05, C10). New plans are never emitted
//! with auto-eligible provenance.

use super::activity::{self, ProbeState, ProcessTable};
use super::schema::{ActivityReq, OriginKind, RuleSafety};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Eligible,
    Blocked,
    Unavailable,
    Invalid,
    Disabled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Eligible => "eligible",
            Status::Blocked => "blocked",
            Status::Unavailable => "unavailable",
            Status::Invalid => "invalid",
            Status::Disabled => "disabled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Busy,
    LockHeld,
    VisibilityUnknown,
    Protected,
    Retained,
    MissingTool,
    MissingMarker,
    ScopeChanged,
    Conflict,
    PolicyDenied,
    InvalidRule,
}

impl Reason {
    #[cfg(test)]
    pub const ALL: [Reason; 11] = [
        Reason::Busy,
        Reason::LockHeld,
        Reason::VisibilityUnknown,
        Reason::Protected,
        Reason::Retained,
        Reason::MissingTool,
        Reason::MissingMarker,
        Reason::ScopeChanged,
        Reason::Conflict,
        Reason::PolicyDenied,
        Reason::InvalidRule,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Busy => "busy",
            Reason::LockHeld => "lock_held",
            Reason::VisibilityUnknown => "visibility_unknown",
            Reason::Protected => "protected",
            Reason::Retained => "retained",
            Reason::MissingTool => "missing_tool",
            Reason::MissingMarker => "missing_marker",
            Reason::ScopeChanged => "scope_changed",
            Reason::Conflict => "conflict",
            Reason::PolicyDenied => "policy_denied",
            Reason::InvalidRule => "invalid_rule",
        }
    }
}

/// Normative status/reason matrix (C10). Exact 60-pair domain tested below.
pub fn status_reason_valid(s: Status, r: Option<Reason>) -> bool {
    match s {
        Status::Eligible => r.is_none(),
        Status::Blocked => matches!(
            r,
            Some(
                Reason::Busy
                    | Reason::LockHeld
                    | Reason::VisibilityUnknown
                    | Reason::Protected
                    | Reason::Retained
                    | Reason::ScopeChanged
                    | Reason::Conflict
                    | Reason::PolicyDenied
            )
        ),
        Status::Unavailable => matches!(r, Some(Reason::MissingTool | Reason::MissingMarker)),
        Status::Invalid => matches!(r, Some(Reason::InvalidRule)),
        Status::Disabled => matches!(r, Some(Reason::PolicyDenied)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Estimate {
    Allocated,
    Estimated,
    Unknown,
}

impl Estimate {
    pub fn as_str(self) -> &'static str {
        match self {
            Estimate::Allocated => "allocated",
            Estimate::Estimated => "estimated",
            Estimate::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct FileItem {
    pub path: PathBuf,
    pub allocated: u64,
    pub dev: u64,
    pub ino: u64,
    pub mtime: i64,
    pub size: u64,
    pub uid: u32,
    pub age_days: u64,
    pub include: bool,
    pub reason: Option<Reason>,
}

pub fn age_days(now: i64, mtime: i64) -> u64 {
    now.saturating_sub(mtime).max(0) as u64 / 86_400
}

#[derive(Clone, Debug)]
pub struct InstancePlan {
    pub id: String,
    pub revision: u64,
    pub origin: OriginKind,
    pub owner_uid: u32,
    pub target: PathBuf,
    pub base_dir: PathBuf,
    pub safety: RuleSafety,
    pub category: String,
    pub status: Status,
    pub reason: Option<Reason>,
    pub summary: String,
    pub recovery: String,
    pub estimate: Estimate,
    pub files: Vec<FileItem>,
    pub native_items: u64,
    pub native_bytes: Option<u64>,
    pub provider: String,
    pub provider_rank: u32,
    pub choice_group: Option<String>,
    pub report_only: bool,
    pub native_program: Option<String>,
    pub native_args: Vec<String>,
    pub manual_hint: String,
    pub min_age_days: u64,
    /// Rule `retention.minimum_bytes`, enforced again at apply time.
    pub min_bytes: u64,
    /// Newest-N series retention the plan was built with (0 = none),
    /// enforced again at apply time.
    pub series_keep: usize,
    pub packages: Vec<(String, Option<String>)>,
    pub activity: ActivityReq,
    /// SHA-256 hex of canonical definition policy + provider version (C02).
    pub fingerprint: String,
    /// Single UTC reference time used for age calculations in this plan.
    pub observed_at: i64,
    /// Exact text a typed confirmation must match instead of the target
    /// path (for example a replication slot name). `None` = target path.
    pub confirm_token: Option<String>,
}

impl InstancePlan {
    pub fn blank(id: &str, origin: OriginKind, target: PathBuf) -> Self {
        Self {
            id: id.to_string(),
            revision: 1,
            origin,
            owner_uid: 0,
            target: target.clone(),
            base_dir: target,
            safety: RuleSafety::Caution,
            category: "tool_caches".into(),
            status: Status::Blocked,
            reason: Some(Reason::Retained),
            summary: String::new(),
            recovery: String::new(),
            estimate: Estimate::Allocated,
            files: Vec::new(),
            native_items: 0,
            native_bytes: None,
            provider: String::new(),
            provider_rank: 2,
            choice_group: None,
            report_only: false,
            native_program: None,
            native_args: Vec::new(),
            manual_hint: String::new(),
            min_age_days: 1,
            min_bytes: 0,
            series_keep: 0,
            packages: Vec::new(),
            activity: ActivityReq {
                processes: Vec::new(),
                lock_files: Vec::new(),
                scope: super::schema::ActivityScope::Owner,
            },
            fingerprint: String::new(),
            observed_at: 0,
            confirm_token: None,
        }
    }

    pub(crate) fn uses_native_counts(&self) -> bool {
        self.files.is_empty() && (self.native_program.is_some() || self.report_only)
    }

    pub fn eligible_files(&self) -> u64 {
        if self.status != Status::Eligible {
            return 0;
        }
        if self.uses_native_counts() {
            return self.native_items;
        }
        self.files.iter().filter(|f| f.include).count() as u64
    }

    pub fn eligible_bytes(&self) -> Option<u64> {
        if self.status != Status::Eligible {
            return Some(0);
        }
        if self.uses_native_counts() {
            return self.native_bytes;
        }
        if self.estimate == Estimate::Unknown {
            return None;
        }
        self.files
            .iter()
            .filter(|f| f.include)
            .try_fold(0u64, |acc, f| acc.checked_add(f.allocated))
    }

    pub fn blocked_bytes(&self) -> u64 {
        if self.status != Status::Eligible && self.uses_native_counts() {
            return self.native_bytes.unwrap_or(0);
        }
        self.files
            .iter()
            .filter(|f| !f.include)
            .fold(0u64, |acc, f| acc.saturating_add(f.allocated))
    }

    pub fn blocked_files(&self) -> u64 {
        if self.status != Status::Eligible && self.uses_native_counts() {
            return self.native_items;
        }
        self.files.iter().filter(|f| !f.include).count() as u64
    }

    /// Ensure status and per-file inclusion stay consistent (C10 matrix).
    pub fn finalize_status(&mut self) {
        if self.status == Status::Eligible {
            let has_included = if self.uses_native_counts() {
                self.native_items > 0
            } else {
                self.files.iter().any(|f| f.include)
            };
            if !has_included {
                self.status = Status::Blocked;
                self.reason = Some(Reason::Retained);
            }
        }
        if self.status != Status::Eligible {
            for f in &mut self.files {
                f.include = false;
            }
            if self.status == Status::Blocked && self.reason.is_none() {
                self.reason = Some(Reason::PolicyDenied);
            }
        }
        debug_assert!(status_reason_valid(self.status, self.reason));
    }

    pub fn to_summary_json(&self) -> Value {
        debug_assert!(status_reason_valid(self.status, self.reason));
        json!({
            "id": self.id,
            "revision": self.revision,
            "origin": self.origin.as_str(),
            "owner_uid": self.owner_uid,
            "status": self.status.as_str(),
            "reason": self.reason.map(|r| r.as_str()),
            "safety": self.safety.as_str(),
            "eligible_bytes": self.eligible_bytes(),
            "blocked_bytes": self.blocked_bytes(),
            "eligible_files": self.eligible_files(),
            "blocked_files": self.blocked_files(),
            "estimate": self.estimate.as_str(),
            "auto_eligible": false,
        })
    }

    pub fn to_explain_json(&self, details: bool, offset: usize, limit: usize) -> Value {
        let mut v = self.to_summary_json();
        let o = v.as_object_mut().unwrap();
        o.insert("summary".into(), json!(self.summary));
        o.insert("recovery".into(), json!(self.recovery));
        o.insert("category".into(), json!(self.category));
        o.insert("minimum_age_days".into(), json!(self.min_age_days));
        o.insert("target".into(), json!(self.target.to_string_lossy()));
        o.insert("manual_hint".into(), json!(self.manual_hint));
        o.insert("fingerprint".into(), json!(self.fingerprint));
        o.insert("observed_at".into(), json!(self.observed_at));
        if let Some(a) = super::providers::coverage_audits()
            .into_iter()
            .find(|a| a.provider == self.provider)
        {
            o.insert(
                "coverage".into(),
                json!({"included": a.included, "exclusions": a.exclusions, "evidence": a.evidence}),
            );
        }
        if !self.packages.is_empty() {
            o.insert(
                "packages".into(),
                Value::Array(
                    self.packages
                        .iter()
                        .map(|(n, v)| json!({"name": n, "version": v}))
                        .collect(),
                ),
            );
        }
        if details {
            let sorted = sorted_files(&self.files);
            let total = sorted.len() as u64;
            let start = offset.min(sorted.len());
            let end = start.saturating_add(limit).min(sorted.len());
            let page: Vec<Value> = sorted[start..end]
                .iter()
                .map(|f| {
                    let mut fj = json!({
                        "path": f.path.to_string_lossy(),
                        "allocated": f.allocated,
                        "age_days": f.age_days,
                        "decision": if f.include { "include" } else { "exclude" },
                        "reason": f.reason.map(|r| r.as_str()),
                        "uid": f.uid,
                    });
                    if f.path.to_str().is_none() {
                        let hex: String = f
                            .path
                            .as_os_str()
                            .as_bytes()
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        fj.as_object_mut()
                            .unwrap()
                            .insert("path_hex".into(), json!(hex));
                    }
                    fj
                })
                .collect();
            let returned = page.len() as u64;
            o.insert("offset".into(), json!(offset));
            o.insert("limit".into(), json!(limit));
            o.insert("files_total".into(), json!(total));
            o.insert(
                "files_omitted".into(),
                json!(total.saturating_sub(returned)),
            );
            o.insert("files".into(), json!(page));
        }
        v
    }
}

fn sorted_files(files: &[FileItem]) -> Vec<&FileItem> {
    let mut v: Vec<&FileItem> = files.iter().collect();
    v.sort_by(|a, b| {
        b.allocated.cmp(&a.allocated).then_with(|| {
            a.path
                .as_os_str()
                .as_bytes()
                .cmp(b.path.as_os_str().as_bytes())
        })
    });
    v
}

fn path_depth(p: &Path) -> usize {
    p.components().count()
}

/// Total precedence order (C05): provider class rank desc, path depth desc,
/// rule id asc, revision asc. Pure and deterministic.
pub fn cmp_precedence(a: &InstancePlan, b: &InstancePlan) -> std::cmp::Ordering {
    b.provider_rank
        .cmp(&a.provider_rank)
        .then_with(|| path_depth(&b.target).cmp(&path_depth(&a.target)))
        .then_with(|| a.id.cmp(&b.id))
        .then_with(|| a.revision.cmp(&b.revision))
}

/// Resolve duplicate `(dev, ino)` rows within each plan and overlapping files
/// across eligible plans so no byte or inode is counted or executed twice.
pub fn resolve_overlaps(plans: &mut [InstancePlan]) {
    // Within-plan dedup by inode first (hardlinks, defensive).
    for p in plans.iter_mut() {
        let mut seen = HashSet::new();
        for f in p.files.iter_mut() {
            if f.include && !seen.insert((f.dev, f.ino)) {
                f.include = false;
                f.reason = Some(Reason::Conflict);
            }
        }
    }
    let mut order: Vec<usize> = (0..plans.len()).collect();
    order.sort_by(|&i, &j| cmp_precedence(&plans[i], &plans[j]));
    let mut claimed_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut claimed_paths: HashSet<PathBuf> = HashSet::new();
    for idx in order {
        let p = &mut plans[idx];
        if p.status != Status::Eligible {
            continue;
        }
        for f in p.files.iter_mut() {
            if !f.include {
                continue;
            }
            if claimed_inodes.contains(&(f.dev, f.ino)) || claimed_paths.contains(&f.path) {
                f.include = false;
                f.reason = Some(Reason::Conflict);
            } else {
                claimed_inodes.insert((f.dev, f.ino));
                claimed_paths.insert(f.path.clone());
            }
        }
        if p.eligible_files() == 0 {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Conflict);
            for f in &mut p.files {
                f.include = false;
            }
        }
    }
}

/// Choice groups (C05): at most one alternative per `(group, target)` may be
/// selected. Returns the accepted indices or a conflict error.
pub fn select_with_choices(
    plans: &[InstancePlan],
    selected: &[usize],
) -> Result<Vec<usize>, String> {
    let mut seen_idx = HashSet::new();
    let mut groups: HashSet<(&str, PathBuf)> = HashSet::new();
    let mut out = Vec::new();
    for &i in selected {
        if i >= plans.len() || !seen_idx.insert(i) {
            return Err(format!("invalid or duplicate selection index {i}"));
        }
        let p = &plans[i];
        if p.status != Status::Eligible || p.report_only {
            return Err(format!("instance {} is not eligible for execution", p.id));
        }
        if let Some(g) = &p.choice_group {
            if !groups.insert((g.as_str(), p.target.clone())) {
                return Err(format!(
                    "conflicting selections in choice group `{g}`; select one alternative"
                ));
            }
        }
        out.push(i);
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Completed,
    PartiallyCompleted,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExecuteReport {
    pub status: ExecStatus,
    pub completed: u64,
    pub failed: u64,
    pub skipped: u64,
    pub errors: Vec<String>,
}

static EXEC_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Cross-process advisory lock for competing Dux cleaner runs (C04). Opened
/// with O_CREAT, held for the duration of execution, NEVER unlinked.
pub fn acquire_cross_process_lock_at(lock_path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| format!("cannot open cleaner lock {}: {e}", lock_path.display()))?;
    // SAFETY: fd is open for the duration of this call and owned by `f`.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r != 0 {
        return Err(format!(
            "another dux cleaner process holds {}",
            lock_path.display()
        ));
    }
    Ok(f)
}

/// The cross-process cleaner lock file: /run/lock/dux-cleaner.lock for root,
/// none otherwise; a per-process temp file under `cargo test` so tests never
/// take the host's lock.
fn cross_process_lock_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        Some(std::env::temp_dir().join(format!("dux-cleaner-test-{}.lock", std::process::id())))
    }
    #[cfg(not(test))]
    {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return None;
        }
        let dir = Path::new("/run/lock");
        dir.is_dir().then(|| dir.join("dux-cleaner.lock"))
    }
}

#[cfg(test)]
pub(crate) fn test_lock_path() -> PathBuf {
    cross_process_lock_path().unwrap()
}

/// Held for one whole cleaner execution, from the fresh snapshot to the last
/// unlink: the in-process mutex and the cross-process flock (C04).
pub struct ExecGuard {
    _lock: Option<std::fs::File>,
    _mutex: std::sync::MutexGuard<'static, ()>,
}

pub fn exec_guard() -> Result<ExecGuard, String> {
    let m = EXEC_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let lock = match cross_process_lock_path() {
        Some(p) => Some(acquire_cross_process_lock_at(&p)?),
        None => None,
    };
    Ok(ExecGuard {
        _lock: lock,
        _mutex: m,
    })
}

fn empty_report() -> ExecuteReport {
    ExecuteReport {
        status: ExecStatus::Skipped,
        completed: 0,
        failed: 0,
        skipped: 0,
        errors: Vec::new(),
    }
}

/// Same identity as planned (no-follow stat of the path now)?
fn still_planned(f: &FileItem) -> Option<std::fs::Metadata> {
    let m = std::fs::symlink_metadata(&f.path).ok()?;
    (m.file_type().is_file()
        && m.nlink() == 1
        && m.dev() == f.dev
        && m.ino() == f.ino
        && m.mtime() == f.mtime
        && m.len() == f.size)
        .then_some(m)
}

/// Apply-time retention (C09): the rule's minimum bytes over the files that
/// are still exactly as planned, and newest-N series retention recomputed
/// from what is in each series' folder now.
pub(crate) fn recheck_retention(plan: &InstancePlan, chosen: &[&FileItem]) -> Result<(), String> {
    let mut sum = 0u64;
    for f in chosen.iter().filter(|f| still_planned(f).is_some()) {
        sum = sum.checked_add(f.allocated).ok_or_else(|| {
            format!(
                "{}: eligible bytes overflow",
                Reason::VisibilityUnknown.as_str()
            )
        })?;
    }
    if sum < plan.min_bytes {
        return Err(format!(
            "{}: {sum} bytes still eligible, below the rule minimum of {}",
            Reason::Retained.as_str(),
            plan.min_bytes
        ));
    }
    if plan.series_keep == 0 {
        return Ok(());
    }
    let key = super::retention::directory_family_key;
    let chosen_paths: HashSet<&Path> = chosen.iter().map(|f| f.path.as_path()).collect();
    let mut families: std::collections::BTreeMap<String, PathBuf> = Default::default();
    for f in chosen {
        families
            .entry(key(&f.path))
            .or_insert_with(|| f.path.parent().unwrap_or(Path::new("/")).to_path_buf());
    }
    for (fam, dir) in families {
        let rd = std::fs::read_dir(&dir).map_err(|e| {
            format!(
                "{}: cannot list a series folder: {e}",
                Reason::VisibilityUnknown.as_str()
            )
        })?;
        let mut members: Vec<(i64, PathBuf)> = Vec::new();
        for e in rd {
            let e = e.map_err(|e| format!("{}: {e}", Reason::VisibilityUnknown.as_str()))?;
            let p = e.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if m.file_type().is_file() && key(&p) == fam {
                members.push((m.mtime(), p));
            }
        }
        members.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                b.1.file_name()
                    .unwrap_or_default()
                    .as_bytes()
                    .cmp(a.1.file_name().unwrap_or_default().as_bytes())
            })
        });
        if members
            .iter()
            .take(plan.series_keep)
            .any(|(_, p)| chosen_paths.contains(p.as_path()))
        {
            return Err(format!(
                "{}: a selected file is now one of the newest {} of its series",
                Reason::Retained.as_str(),
                plan.series_keep
            ));
        }
    }
    Ok(())
}

/// Revalidate and execute a selective file plan through `apply_one`
/// (production: `cleanup::apply`; tests: temp-root-safe closure).
/// Never executes bulk local plans, non-eligible plans or report-only plans.
/// Stops on failed checks or identity changes; never retries blindly.
/// (Production goes through `apply::run_cleaner_apply`, which holds the
/// guard from before its fresh snapshot.)
#[cfg(test)]
pub fn execute_files(
    plan: &InstancePlan,
    bulk: bool,
    confirmed: bool,
    now: i64,
    brake_path: &Path,
    collect_proc: &mut dyn FnMut() -> Result<ProcessTable, String>,
    apply_one: &mut dyn FnMut(&crate::cleanup::Item) -> anyhow::Result<()>,
) -> ExecuteReport {
    let _guard = match exec_guard() {
        Ok(g) => g,
        Err(e) => {
            let mut out = empty_report();
            out.errors.push(e);
            return out;
        }
    };
    execute_files_locked(
        plan,
        bulk,
        confirmed,
        now,
        brake_path,
        collect_proc,
        apply_one,
    )
}

/// `execute_files` for a caller already holding `exec_guard()`.
pub(crate) fn execute_files_locked(
    plan: &InstancePlan,
    bulk: bool,
    confirmed: bool,
    now: i64,
    brake_path: &Path,
    collect_proc: &mut dyn FnMut() -> Result<ProcessTable, String>,
    apply_one: &mut dyn FnMut(&crate::cleanup::Item) -> anyhow::Result<()>,
) -> ExecuteReport {
    let mut out = empty_report();
    if !confirmed {
        out.errors.push("explicit confirmation required".into());
        return out;
    }
    if plan.origin == OriginKind::Local && bulk {
        out.errors
            .push("local rules are manual-only and cannot run in bulk".into());
        return out;
    }
    if plan.report_only {
        out.errors.push("report-only rule never executes".into());
        return out;
    }
    if plan.status != Status::Eligible {
        out.errors.push("plan is not eligible".into());
        return out;
    }
    let chosen: Vec<&FileItem> = plan.files.iter().filter(|f| f.include).collect();
    if chosen.is_empty() {
        out.errors.push("no included files".into());
        return out;
    }
    let total = chosen.len() as u64;
    if let Err(e) = recheck_retention(plan, &chosen) {
        out.errors.push(e);
        out.skipped = total;
        return out;
    }
    for (batch_no, batch) in chosen.chunks(64).enumerate() {
        if brake_path.exists() {
            out.errors
                .push(format!("action brake {} active", brake_path.display()));
            break;
        }
        let table = match collect_proc() {
            Ok(t) => t,
            Err(e) => {
                out.errors
                    .push(format!("fresh process observation failed: {e}"));
                break;
            }
        };
        let inos: HashSet<(u64, u64)> = batch.iter().map(|f| (f.dev, f.ino)).collect();
        let rep = activity::evaluate(
            &table,
            &plan.target,
            Some(&inos),
            &plan.base_dir,
            plan.owner_uid,
            &plan.activity,
        );
        if rep.state != ProbeState::Idle {
            out.errors.push(format!(
                "activity probe blocked batch {batch_no}: {:?}",
                rep.state
            ));
            break;
        }
        for f in batch {
            if brake_path.exists() || crate::protect::check(&f.path).is_err() {
                out.errors
                    .push("policy/brake check failed for one entry; stopping".to_string());
                break;
            }
            let fresh = match std::fs::symlink_metadata(&f.path) {
                Ok(m) => m,
                Err(e) => {
                    out.errors.push(format!("stat failed before unlink: {e}"));
                    break;
                }
            };
            let age = age_days(now, fresh.mtime());
            if !fresh.file_type().is_file()
                || fresh.nlink() != 1
                || fresh.dev() != f.dev
                || fresh.ino() != f.ino
                || fresh.mtime() != f.mtime
                || fresh.len() != f.size
                || age < plan.min_age_days
            {
                out.errors.push(format!(
                    "{}: target identity or age changed since plan: {}",
                    Reason::ScopeChanged.as_str(),
                    f.path.display()
                ));
                break;
            }
            // The planned identity travels with the path, so the unlink
            // itself (descriptor-relative, no-follow) refuses a replacement.
            let item = crate::cleanup::Item {
                level: 3,
                what: format!("{} (cleaner {})", plan.summary, plan.id),
                action: crate::cleanup::Action::RemoveFiles {
                    paths: vec![crate::cleanup::PlannedFile {
                        path: f.path.clone(),
                        dev: f.dev,
                        ino: f.ino,
                        mtime: f.mtime,
                        size: f.size,
                        single_link: true,
                    }],
                },
                frees: f.allocated,
                provenance: crate::cleanup::Provenance::Unprovenanced,
            };
            match apply_one(&item) {
                Ok(()) => out.completed += 1,
                Err(e) => {
                    out.failed += 1;
                    out.errors.push(format!("apply failed: {e:#}"));
                    break;
                }
            }
        }
        // Inner `break` only breaks the inner loop; stop outer loop when any
        // error has been recorded (no continuing after a failed check).
        if !out.errors.is_empty() {
            break;
        }
    }
    out.skipped = total.saturating_sub(out.completed + out.failed);
    out.status = if out.completed == total && out.failed == 0 && out.skipped == 0 {
        ExecStatus::Completed
    } else if out.completed == 0 && out.failed == 0 {
        ExecStatus::Skipped
    } else if out.completed > 0 {
        ExecStatus::PartiallyCompleted
    } else {
        ExecStatus::Failed
    };
    out
}

/// Execute a native command alternative (e.g. APT autoclean) after fresh
/// simulation parity confirmed by `recheck`.
#[cfg(test)]
pub fn execute_native(
    plan: &InstancePlan,
    confirmed: bool,
    brake_path: &Path,
    recheck: &mut dyn FnMut() -> bool,
    apply_one: &mut dyn FnMut(&crate::cleanup::Item) -> anyhow::Result<()>,
) -> ExecuteReport {
    let _guard = match exec_guard() {
        Ok(g) => g,
        Err(e) => {
            let mut out = empty_report();
            out.errors.push(e);
            return out;
        }
    };
    execute_native_locked(plan, confirmed, brake_path, recheck, apply_one)
}

/// `execute_native` for a caller already holding `exec_guard()`.
pub(crate) fn execute_native_locked(
    plan: &InstancePlan,
    confirmed: bool,
    brake_path: &Path,
    recheck: &mut dyn FnMut() -> bool,
    apply_one: &mut dyn FnMut(&crate::cleanup::Item) -> anyhow::Result<()>,
) -> ExecuteReport {
    let mut out = empty_report();
    if !confirmed || plan.status != Status::Eligible || plan.report_only {
        out.errors
            .push("native action requires confirmation and an eligible executable plan".into());
        return out;
    }
    if plan.origin == OriginKind::Local {
        out.errors
            .push("local rules never execute native package commands".into());
        return out;
    }
    let Some(prog) = plan.native_program.as_deref() else {
        out.errors.push("no native command configured".into());
        return out;
    };
    if brake_path.exists() || !recheck() {
        out.errors
            .push("brake active or fresh package-set parity check failed".into());
        return out;
    }
    let item = crate::cleanup::Item {
        level: 3,
        what: plan.summary.clone(),
        action: crate::cleanup::Action::Run {
            program: prog.to_string(),
            args: plan.native_args.clone(),
        },
        frees: plan.eligible_bytes().unwrap_or(0),
        provenance: crate::cleanup::Provenance::Unprovenanced,
    };
    match apply_one(&item) {
        Ok(()) => {
            out.completed = 1;
            out.status = ExecStatus::Completed;
        }
        Err(e) => {
            out.failed = 1;
            out.status = ExecStatus::Failed;
            out.errors.push(format!("native action failed: {e:#}"));
        }
    }
    out
}

fn clean_text(s: &str) -> String {
    s.chars().flat_map(|c| c.escape_debug()).collect()
}

/// Human-readable cleaner explanation for the read-only TUI view (T33, C10).
/// Every untrusted label is control-escaped; auto_eligible is always false.
pub fn cleaner_explanation_text(p: &InstancePlan) -> String {
    let eb = p
        .eligible_bytes()
        .map(|b| format!("{b} B"))
        .unwrap_or_else(|| "unknown (null)".to_string());
    let mut s = format!(
        "rule       {} (rev {})\nowner      uid {}\nstatus     {} ({})\nsafety     {} · auto_eligible=false\nretention  >= {} days by mtime\nestimate   {}\nlocation   {:?}\neligible   {} files, {}\nblocked    {} files, {} B\nsummary    {}\nrecovery   {}\nnote       {}",
        clean_text(&p.id),
        p.revision,
        p.owner_uid,
        p.status.as_str(),
        p.reason.map(|r| r.as_str()).unwrap_or("-"),
        p.safety.as_str(),
        p.min_age_days,
        p.estimate.as_str(),
        p.target,
        p.eligible_files(),
        eb,
        p.blocked_files(),
        p.blocked_bytes(),
        clean_text(&p.summary),
        clean_text(&p.recovery),
        clean_text(&p.manual_hint),
    );
    if p.report_only {
        s.push_str("\nmode       REPORT-ONLY (dux never executes this cleaner)");
    }
    if !p.packages.is_empty() {
        s.push_str(&format!("\npackages   {} total", p.packages.len()));
        for (n, v) in p.packages.iter().take(12) {
            s.push_str(&format!(
                "\n           - {} ({})",
                clean_text(n),
                v.as_deref().map(clean_text).unwrap_or_else(|| "-".into())
            ));
        }
        if p.packages.len() > 12 {
            s.push_str(&format!(
                "\n           ... {} more (see `dux fix --explain {}`)",
                p.packages.len() - 12,
                clean_text(&p.id)
            ));
        }
    }
    s
}

/// Bounded-cardinality Prometheus metrics for cleaner plans (C10, T34).
/// Label values come ONLY from closed domains: `category` (12 categories or
/// `"other"`) and `reason` (11 reasons or `"none"`). Never raw rule IDs, paths,
/// usernames or package names.
pub fn prometheus_cleaner_metrics(plans: &[InstancePlan]) -> String {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<(String, String), (u64, u64, u64, u64)> = BTreeMap::new();
    for p in plans {
        let cat = if super::schema::CATEGORIES.contains(&p.category.as_str()) {
            p.category.clone()
        } else {
            "other".to_string()
        };
        let reason = if p.status == Status::Eligible {
            "none".to_string()
        } else {
            p.reason
                .map(|r| r.as_str())
                .unwrap_or("unknown")
                .to_string()
        };
        let e = groups.entry((cat, reason)).or_default();
        e.0 += 1;
        e.1 = e.1.saturating_add(p.eligible_files());
        e.2 = e.2.saturating_add(p.blocked_files());
        e.3 = e.3.saturating_add(p.eligible_bytes().unwrap_or(0));
    }
    let mut out = String::from(
        "# HELP dux_cleaner_plans Cleaner instance plans by category and reason.\n# TYPE dux_cleaner_plans gauge\n",
    );
    for (key, vals) in &groups {
        out.push_str(&format!(
            "dux_cleaner_plans{{category=\"{}\",reason=\"{}\"}} {}\n",
            key.0, key.1, vals.0
        ));
    }
    out.push_str("# HELP dux_cleaner_eligible_bytes Cleaner eligible bytes by category and reason.\n# TYPE dux_cleaner_eligible_bytes gauge\n");
    for (key, vals) in &groups {
        out.push_str(&format!(
            "dux_cleaner_eligible_bytes{{category=\"{}\",reason=\"{}\"}} {}\n",
            key.0, key.1, vals.3
        ));
    }
    out.push_str("# HELP dux_cleaner_blocked_files Cleaner blocked files by category and reason.\n# TYPE dux_cleaner_blocked_files gauge\n");
    for (key, vals) in &groups {
        out.push_str(&format!(
            "dux_cleaner_blocked_files{{category=\"{}\",reason=\"{}\"}} {}\n",
            key.0, key.1, vals.2
        ));
    }
    out
}

/// Document envelope for `dux.cleaners/1` (C10).
pub fn envelope(items: Vec<Value>) -> Value {
    json!({
        "schema": "dux.cleaners/1",
        "observed_at": crate::util::now_secs(),
        "items": items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, ino: u64, allocated: u64, include: bool) -> FileItem {
        FileItem {
            path: PathBuf::from(path),
            allocated,
            dev: 8,
            ino,
            mtime: 1_000_000,
            size: allocated,
            uid: 1000,
            age_days: 40,
            include,
            reason: if include {
                None
            } else {
                Some(Reason::Retained)
            },
        }
    }

    fn plan_at(
        id: &str,
        origin: OriginKind,
        target: &str,
        rank: u32,
        files: Vec<FileItem>,
    ) -> InstancePlan {
        let mut p = InstancePlan::blank(id, origin, PathBuf::from(target));
        p.provider_rank = rank;
        p.status = Status::Eligible;
        p.reason = None;
        p.files = files;
        p.min_age_days = 1;
        p
    }

    #[test]
    fn status_reason_matrix_all_60_pairs_exact() {
        for s in [
            Status::Eligible,
            Status::Blocked,
            Status::Unavailable,
            Status::Invalid,
            Status::Disabled,
        ] {
            for r in std::iter::once(None).chain(Reason::ALL.iter().copied().map(Some)) {
                let expected = match s {
                    Status::Eligible => r.is_none(),
                    Status::Blocked => matches!(
                        r,
                        Some(
                            Reason::Busy
                                | Reason::LockHeld
                                | Reason::VisibilityUnknown
                                | Reason::Protected
                                | Reason::Retained
                                | Reason::ScopeChanged
                                | Reason::Conflict
                                | Reason::PolicyDenied
                        )
                    ),
                    Status::Unavailable => {
                        matches!(r, Some(Reason::MissingTool | Reason::MissingMarker))
                    }
                    Status::Invalid => matches!(r, Some(Reason::InvalidRule)),
                    Status::Disabled => matches!(r, Some(Reason::PolicyDenied)),
                };
                assert_eq!(status_reason_valid(s, r), expected, "{s:?} / {r:?}");
            }
        }
    }

    #[test]
    fn summary_json_matches_c10_contract_and_never_has_paths() {
        let mut p = plan_at(
            "builtin.cargo-downloads",
            OriginKind::Builtin,
            "/secret/home/.cargo",
            2,
            vec![file("/secret/home/.cargo/a.crate", 1, 100, true)],
        );
        p.finalize_status();
        let v = p.to_summary_json();
        let o = v.as_object().unwrap();
        assert!(!o.contains_key("schema")); // item row has no schema key; envelope has it
        assert_eq!(o["status"], "eligible");
        assert_eq!(o["reason"], Value::Null);
        assert_eq!(o["eligible_bytes"], 100);
        assert_eq!(o["auto_eligible"], false);
        assert!(o.get("target").is_none() && o.get("path").is_none());
        assert!(!v.to_string().contains("secret"));

        let env = envelope(vec![v]);
        assert_eq!(env["schema"], "dux.cleaners/1");
        assert_eq!(env["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn pagination_offset_limit_totals_sort_and_non_utf8() {
        let mut p = plan_at(
            "x",
            OriginKind::Builtin,
            "/t",
            2,
            vec![
                file("/t/a", 1, 50, true),
                file("/t/b", 2, 100, true),
                file("/t/c", 3, 75, false),
            ],
        );
        let v = p.to_explain_json(true, 1, 1);
        assert_eq!(v["files_total"], 3);
        assert_eq!(v["files_omitted"], 2);
        assert_eq!(v["files"].as_array().unwrap().len(), 1);
        assert_eq!(v["files"][0]["path"], "/t/c");
        assert_eq!(v["files"][0]["decision"], "exclude");
        // Default limit 100 / max limit enforced by CLI; pure function handles overflow offsets safely.
        let empty = p.to_explain_json(true, usize::MAX, 1000);
        assert_eq!(empty["files"].as_array().unwrap().len(), 0);
        assert_eq!(
            empty["files_omitted"], 3,
            "all 3 rows omitted when offset beyond end"
        );

        // Non-UTF-8 path carries path_hex and never panics.
        let weird = PathBuf::from(std::ffi::OsStr::from_bytes(b"/t/bad\xffname"));
        p.files.push(FileItem {
            path: weird,
            allocated: 999,
            ..file("/t/x", 9, 1, true)
        });
        let j = p.to_explain_json(true, 0, 10);
        let row0 = &j["files"][0];
        assert!(row0.get("path_hex").is_some());
    }

    #[test]
    fn overlap_precedence_all_three_tiebreakers_and_non_nested_overlaps() {
        // Non-nested paths claiming the same inode: higher provider_rank wins.
        let shared = file("/b/f.crate", 77, 4096, true);
        let high = plan_at(
            "b.rule",
            OriginKind::Builtin,
            "/b",
            4,
            vec![file("/b/f.crate", 77, 4096, true)],
        );
        let low = plan_at("a.rule", OriginKind::Builtin, "/a", 1, vec![shared]);
        let mut plans = vec![low, high];
        resolve_overlaps(&mut plans);
        assert_eq!(plans[0].status, Status::Blocked);
        assert_eq!(plans[0].reason, Some(Reason::Conflict));
        assert_eq!(plans[1].status, Status::Eligible);
        assert_eq!(plans[1].eligible_bytes(), Some(4096));

        // Path depth tie-breaker: more specific target claims first at equal rank.
        let p_broad = plan_at(
            "broad",
            OriginKind::Builtin,
            "/cache",
            2,
            vec![file("/cache/sub/x", 5, 10, true)],
        );
        let p_deep = plan_at(
            "deep",
            OriginKind::Builtin,
            "/cache/sub",
            2,
            vec![file("/cache/sub/x", 5, 10, true)],
        );
        let mut p2 = vec![p_broad, p_deep];
        resolve_overlaps(&mut p2);
        assert_eq!(
            p2[1].status,
            Status::Eligible,
            "deeper path wins over broad parent"
        );
        assert_eq!(p2[0].status, Status::Blocked);

        // Path overlap where paths differ in string (bind mount alias) caught by inode.
        let p_bind1 = plan_at(
            "zid",
            OriginKind::Builtin,
            "/mnt/a",
            2,
            vec![file("/mnt/a/f", 900, 50, true)],
        );
        let p_bind2 = plan_at(
            "aid",
            OriginKind::Builtin,
            "/mnt/b",
            2,
            vec![file("/mnt/b/f", 900, 50, true)],
        );
        let mut p3 = vec![p_bind2, p_bind1];
        resolve_overlaps(&mut p3);
        // Same rank, same depth -> id asc ("aid") claims; "zid" loses.
        assert_eq!(
            p3[0].status,
            Status::Eligible,
            "aid (id tiebreak) wins regardless of input order"
        );
        assert_eq!(p3[1].status, Status::Blocked);
        assert_eq!(p3[1].blocked_bytes(), 50);
    }

    #[test]
    fn choice_groups_reject_conflicting_selection_and_report_only() {
        let mut a = plan_at(
            "apt-clean",
            OriginKind::Builtin,
            "/var/cache/apt",
            4,
            vec![],
        );
        a.choice_group = Some("apt-archives".into());
        a.native_items = 2;
        a.native_bytes = Some(100 << 20);
        a.native_program = Some("apt-get".into());
        a.native_args = vec!["clean".into()];
        let mut b = a.clone();
        b.id = "apt-autoclean".into();
        b.choice_group = Some("apt-archives".into());
        b.native_args = vec!["autoclean".into()];
        let plans = vec![a.clone(), b.clone()];
        assert!(select_with_choices(&plans, &[0, 1]).is_err());
        assert_eq!(select_with_choices(&plans, &[1]).unwrap(), vec![1]);

        let mut ro = a.clone();
        ro.report_only = true;
        let pl = vec![ro];
        assert!(select_with_choices(&pl, &[0]).is_err());
    }

    #[test]
    fn age_is_mtime_only_and_future_safe() {
        assert_eq!(age_days(1_000_000, 1_000_000 - 86_400), 1);
        assert_eq!(age_days(1_000_000, 1_000_000 - 86_399), 0);
        assert_eq!(
            age_days(1_000_000, 5_000_000),
            0,
            "future mtime = age 0, never negative or wrapped"
        );
    }

    #[test]
    fn executor_revalidates_and_stops_on_change_and_skips_when_unconfirmed_or_busy() {
        let root = std::env::temp_dir().join(format!("dux-exec-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let now = crate::util::now_secs();
        let make_file = |name: &str, age_days: u64| {
            let p = root.join(name);
            std::fs::write(&p, vec![b'x'; 4096]).unwrap();
            let mtime = now - (age_days * 86_400) as i64;
            // Set mtime via utimensat.
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            let ts = [
                libc::timespec {
                    tv_sec: mtime as _,
                    tv_nsec: 0,
                },
                libc::timespec {
                    tv_sec: mtime as _,
                    tv_nsec: 0,
                },
            ];
            assert_eq!(
                unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
                0
            );
            let m = std::fs::symlink_metadata(&p).unwrap();
            FileItem {
                path: p,
                allocated: m.blocks() * 512,
                dev: m.dev(),
                ino: m.ino(),
                mtime: m.mtime(),
                size: m.len(),
                uid: m.uid(),
                age_days,
                include: true,
                reason: None,
            }
        };
        let f1 = make_file("old1.crate", 40);
        let f2 = make_file("old2.crate", 40);
        let f3 = make_file("old3.crate", 40);
        let mut plan = plan_at(
            "test.local",
            OriginKind::Local,
            root.to_str().unwrap(),
            1,
            vec![f1.clone(), f2.clone(), f3.clone()],
        );
        plan.min_age_days = 30;

        let apply_calls = std::cell::Cell::new(0);
        let mut apply = |_i: &crate::cleanup::Item| -> anyhow::Result<()> {
            apply_calls.set(apply_calls.get() + 1);
            Ok(())
        };
        let brake = root.join("no-brake");
        // Unconfirmed never calls apply.
        let r0 = execute_files(
            &plan,
            false,
            false,
            now,
            &brake,
            &mut || Ok(ProcessTable::default()),
            &mut apply,
        );
        assert_eq!(r0.status, ExecStatus::Skipped);
        assert_eq!(apply_calls.get(), 0);

        // Local + bulk refused.
        let r_bulk = execute_files(
            &plan,
            true,
            true,
            now,
            &brake,
            &mut || Ok(ProcessTable::default()),
            &mut apply,
        );
        assert_eq!(r_bulk.status, ExecStatus::Skipped);
        assert_eq!(apply_calls.get(), 0);

        // Busy process table blocks before any apply call.
        let mut busy_t = ProcessTable::default();
        let mut row = crate::cleaners::activity::ProcessRow::test_row(99, plan.owner_uid, "writer");
        row.fd_targets.push(f1.path.clone());
        busy_t.rows.push(row);
        let mut calls = 0;
        let rb = execute_files(
            &plan,
            false,
            true,
            now,
            &brake,
            &mut || Ok(busy_t.clone()),
            &mut |_: &crate::cleanup::Item| {
                calls += 1;
                Ok(())
            },
        );
        assert_eq!(rb.status, ExecStatus::Skipped);
        assert_eq!(calls, 0);
        drop(plan.clone());

        // Change f2 size on disk after planning: executor must delete f1, then STOP on f2 and leave f2/f3.
        std::fs::write(&f2.path, vec![b'y'; 8192]).unwrap();
        let removed = std::cell::RefCell::new(Vec::new());
        let mut apply_real = |it: &crate::cleanup::Item| -> anyhow::Result<()> {
            if let crate::cleanup::Action::RemoveFiles { paths } = &it.action {
                for f in paths {
                    std::fs::remove_file(&f.path)?;
                    removed.borrow_mut().push(f.path.clone());
                }
            }
            Ok(())
        };
        let r = execute_files(
            &plan,
            false,
            true,
            now,
            &brake,
            &mut || Ok(ProcessTable::default()),
            &mut apply_real,
        );
        assert_eq!(r.status, ExecStatus::PartiallyCompleted, "{r:?}");
        assert_eq!(r.completed, 1);
        assert!(!f1.path.exists());
        assert!(f2.path.exists(), "changed file must survive");
        assert!(
            f3.path.exists(),
            "unprocessed remainder survives (no blind continuation)"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn scope_and_retention_reasons_matrix_fields() {
        let mut p = plan_at(
            "x",
            OriginKind::Builtin,
            "/t",
            2,
            vec![file("/t/a", 1, 100, true)],
        );
        p.status = Status::Blocked;
        p.reason = Some(Reason::Busy);
        p.finalize_status();
        let j = p.to_summary_json();
        assert_eq!(j["eligible_bytes"], 0);
        assert_eq!(j["eligible_files"], 0);
        assert_eq!(j["blocked_bytes"], 100);
        assert_eq!(j["blocked_files"], 1);
        assert_eq!(j["reason"], "busy");
        assert!(status_reason_valid(p.status, p.reason));
    }
}
