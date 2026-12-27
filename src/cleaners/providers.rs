//! Specialized built-in providers for milestones 1.4 and 1.5 (C08, C09).
//! Pure/injectable planners plus thin production collectors. Every selection
//! respects C03 activity probes, `nlink == 1` selective files, never-touch and
//! the normative C10 status/reason matrix.

use super::activity::{self, ProbeState, ProcessTable};
use super::pkg::{self, PackageChange};
use super::preview::{self, Estimate, FileItem, InstancePlan, Reason, Status};
use super::registry::{self, Account};
use super::retention;
use super::schema::CleanerDef;
use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct FilePolicy {
    pub exts: Vec<String>,
    pub exclude_dirs: Vec<String>,
    pub report_only: bool,
    pub estimate: Estimate,
    pub max_depth: usize,
    pub series_keep: usize,
    pub whole_idle_days: u64,
    pub exclude_local_maven: bool,
    pub exclude_credentials: bool,
    pub enforce_never: bool,
}

fn default_policy() -> FilePolicy {
    FilePolicy {
        exts: Vec::new(),
        exclude_dirs: Vec::new(),
        report_only: false,
        estimate: Estimate::Estimated,
        max_depth: 5,
        series_keep: 0,
        whole_idle_days: 0,
        exclude_local_maven: false,
        exclude_credentials: false,
        enforce_never: true,
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

pub fn file_policy(provider: &str) -> FilePolicy {
    let mut p = default_policy();
    match provider {
        "cargo_downloads" => {
            p.exts = strings(&[".crate"]);
            p.estimate = Estimate::Allocated;
        }
        "npm_cache" => {
            p.exclude_dirs = strings(&["tmp", "index-v5"]);
        }
        "pip_cache" => {}
        "pnpm_store" => {
            p.report_only = true;
            p.enforce_never = false;
            p.max_depth = 4;
        }
        "cargo_sources" => {
            p.report_only = true;
            p.max_depth = 4;
        }
        "poetry_cache" => {
            p.exclude_dirs = strings(&["virtualenvs", "envs"]);
            p.max_depth = 6;
        }
        "uv_cache" => {
            p.exclude_dirs = strings(&[".tmp", "tmp"]);
            p.max_depth = 6;
        }
        "conda_cache" => {
            p.exts = strings(&[".conda", ".tar.bz2"]);
            p.exclude_dirs = strings(&["envs"]);
            p.max_depth = 2;
        }
        "gradle_cache" => {
            p.exclude_dirs = strings(&["daemon", "notifications"]);
            p.max_depth = 7;
        }
        "maven_cache" => {
            p.exts = strings(&[".jar", ".pom", ".aar", ".war"]);
            p.exclude_local_maven = true;
            p.max_depth = 10;
        }
        "composer_cache" => {
            p.exclude_dirs = strings(&["vcs", "git"]);
            p.max_depth = 6;
        }
        "ci_github_actions" | "ci_gitlab_runner" | "ci_jenkins" => {
            p.exclude_dirs = strings(&["artifacts"]);
            p.exclude_credentials = true;
            p.max_depth = 6;
            p.whole_idle_days = 7;
        }
        "terraform_cache" => {
            p.report_only = true;
            p.enforce_never = false;
            p.max_depth = 6;
        }
        "ansible_cache" => {
            p.max_depth = 3;
        }
        "pulumi_plugins" => {
            p.max_depth = 6;
        }
        _ => {}
    }
    p
}

fn set_report_only_defaults(p: &mut InstancePlan, policy: &FilePolicy) {
    p.report_only = policy.report_only;
    p.estimate = policy.estimate;
    p.native_program = None;
    p.native_args.clear();
    if policy.report_only {
        p.manual_hint =
            "report-only preview: dux never executes this cleaner; review and run the native tool yourself"
                .into();
    }
}

pub(crate) fn fill_user_files(
    p: &mut InstancePlan,
    def: &CleanerDef,
    policy: &FilePolicy,
    target: &Path,
    table: &ProcessTable,
    now: i64,
) {
    p.observed_at = now;
    p.min_age_days = def.retention.minimum_age_days;
    p.series_keep = policy.series_keep;
    let walk = registry::enumerate_walk(
        target,
        def.retention.minimum_age_days,
        now,
        &policy.exts,
        policy.max_depth,
        &policy.exclude_dirs,
        policy.exclude_local_maven,
        policy.exclude_credentials,
        policy.enforce_never && !policy.report_only,
        policy.series_keep,
        true,
    );
    if walk.overflow {
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
        p.estimate = Estimate::Unknown;
        p.finalize_status();
        return;
    }
    p.files = walk.files;
    if !policy.report_only {
        // Defense in depth: no cache plan may ever select stack state, tfvars,
        // credentials or secret-store paths (T28).
        p.files.retain(|f| !infra_secret_or_state_path(&f.path));
    }
    set_report_only_defaults(p, policy);
    registry::apply_activity_and_retention(p, def, table);
    p.finalize_status();
}

fn unavailable_row(def: &CleanerDef, status: Status, reason: Reason) -> InstancePlan {
    let mut p = registry::base_instance_from_def(def, PathBuf::from("/"), PathBuf::from("/"), 0);
    p.status = status;
    p.reason = Some(reason);
    p.finalize_status();
    p
}

/// Unified selective user-home provider (existing and 1.4a file rules).
pub fn plan_selective_user(
    def: &CleanerDef,
    accounts: &[Account],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    let policy = file_policy(&def.provider);
    let tools_ok: Vec<&Account> = accounts
        .iter()
        .filter(|a| {
            def.detect
                .requires_tools
                .iter()
                .all(|t| tool_available_for_account(&a.home, t))
        })
        .collect();
    if tools_ok.is_empty() {
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingTool,
        )];
    }
    let mut plans = Vec::new();
    for a in &tools_ok {
        let Ok(target) = super::validate::join_rel(&a.home, &def.detect.relative_path) else {
            continue;
        };
        if !registry::markers_present(&a.home, &def.detect.marker) {
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(&target) else {
            continue;
        };
        if !md.is_dir() || md.file_type().is_symlink() || (md.uid() != a.uid && md.uid() != 0) {
            continue;
        }
        let mut p = registry::base_instance_from_def(def, target.clone(), a.home.clone(), a.uid);
        fill_user_files(&mut p, def, &policy, &target, table, now);
        plans.push(p);
    }
    if plans.is_empty() {
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingMarker,
        )];
    }
    plans
}

pub(crate) fn tool_available_for_account(home: &Path, tool: &str) -> bool {
    if !super::validate::valid_tool_name(tool) {
        return false;
    }
    if pkg::trusted_tool(tool).is_some() || crate::util::which(tool).is_some() {
        return true;
    }
    for sub in [".cargo/bin", ".local/bin"] {
        let p = home.join(sub).join(tool);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

// ------------------------------------------------------------------ Pacman

/// Pure Pacman report-only planner (T19). Candidates come from
/// `paccache -d -k 2` dry-run; verified to keep ≥2 versions per package and to
/// lie inside `cache_dir`. Never emits an executable Action or native command.
#[allow(clippy::too_many_arguments)]
pub fn plan_pacman_cache_with(
    def: &CleanerDef,
    table: &ProcessTable,
    cache_dir: &Path,
    cache_files: &[PathBuf],
    dry_run: Result<Vec<PathBuf>, String>,
    tool_present: bool,
    lock_busy: bool,
    now: i64,
) -> InstancePlan {
    let mut p =
        registry::base_instance_from_def(def, cache_dir.to_path_buf(), cache_dir.to_path_buf(), 0);
    p.observed_at = now;
    p.report_only = true;
    p.native_program = None;
    p.native_args.clear();
    p.manual_hint = "Report-only preview (`paccache -d -k 2`): review and run `sudo paccache -r -k 2` yourself if appropriate.".into();
    p.estimate = Estimate::Allocated;
    if !tool_present {
        p.status = Status::Unavailable;
        p.reason = Some(Reason::MissingTool);
        p.finalize_status();
        return p;
    }
    match dry_run {
        Err(e) => {
            p.status = Status::Blocked;
            p.reason = Some(if e.contains("lock") {
                Reason::LockHeld
            } else {
                Reason::VisibilityUnknown
            });
            p.manual_hint = format!("paccache dry-run unavailable: {}", safe_short(&e));
        }
        Ok(cands) if cands.is_empty() => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
            p.native_items = 0;
            p.native_bytes = Some(0);
        }
        Ok(cands) => {
            let mut map = std::collections::HashMap::new();
            for f in cache_files {
                if let Ok(md) = std::fs::symlink_metadata(f) {
                    if md.is_file() && !md.file_type().is_symlink() {
                        map.insert(
                            f.clone(),
                            super::retention::blocks_to_bytes(md.blocks()).unwrap_or(0),
                        );
                    }
                }
            }
            let sum: Option<u64> = cands.iter().try_fold(0u64, |acc, c| {
                acc.checked_add(map.get(c).copied().unwrap_or(0))
            });
            let keep_ok = pkg::verify_pacman_keep_two(cache_files, &cands).is_ok();
            p.packages = cands
                .iter()
                .filter_map(|c| {
                    let fname = c.file_name()?.to_string_lossy().into_owned();
                    pkg::arch_pkg_name_from_filename(&fname).map(|n| (n, Some(fname)))
                })
                .collect();
            if !keep_ok {
                p.status = Status::Blocked;
                p.reason = Some(Reason::PolicyDenied);
                p.manual_hint = "Refused: paccache candidates would leave fewer than 2 versions of a package or fell outside cache set.".into();
            } else if lock_busy {
                p.status = Status::Blocked;
                p.reason = Some(Reason::LockHeld);
            } else if sum.is_none() {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
            } else {
                p.native_items = cands.len() as u64;
                p.native_bytes = sum;
                p.status = Status::Eligible;
                p.reason = None;
            }
            if p.status == Status::Blocked {
                p.native_items = 0;
            }
        }
    }
    if p.status == Status::Eligible {
        let rep = activity::evaluate(table, &p.target, None, &p.base_dir, 0, &p.activity);
        match rep.state {
            ProbeState::Idle => {}
            ProbeState::Busy => {
                p.status = Status::Blocked;
                p.reason = Some(if rep.lock_held {
                    Reason::LockHeld
                } else {
                    Reason::Busy
                });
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

pub fn top_level_package_files(cache_dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(cache_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if let Ok(md) = std::fs::symlink_metadata(&p) {
                if md.is_file() && !md.file_type().is_symlink() {
                    v.push(p);
                }
            }
        }
    }
    v.sort();
    v
}

fn safe_short(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect()
}

// ---------------------------------------------------------- DNF / Zypper / APT lists

/// Pure DNF cache preview from measured `.rpm` files under cache roots only
/// (`dnf clean` has no `--dry-run` flag — verified on Fedora 43 DNF5).
pub fn plan_dnf_cache_dir_with(
    def: &CleanerDef,
    table: &ProcessTable,
    cache_root: &Path,
    now: i64,
    lock_busy: bool,
) -> InstancePlan {
    let mut p = registry::base_instance_from_def(
        def,
        cache_root.to_path_buf(),
        cache_root.to_path_buf(),
        0,
    );
    p.observed_at = now;
    p.report_only = true;
    p.native_program = None;
    p.estimate = Estimate::Allocated;
    p.manual_hint = "Report-only preview of *.rpm archives (dnf clean has no dry-run). Run `sudo dnf clean packages` yourself.".into();
    let exts = vec![".rpm".to_string()];
    let walk = registry::enumerate_walk(
        cache_root,
        def.retention.minimum_age_days,
        now,
        &exts,
        5,
        &[],
        false,
        false,
        false,
        0,
        true,
    );
    p.native_items = walk.files.iter().filter(|f| f.include).count() as u64;
    let sum = walk
        .files
        .iter()
        .filter(|f| f.include)
        .try_fold(0u64, |a, f| a.checked_add(f.allocated));
    p.native_bytes = sum;
    if walk.overflow || sum.is_none() {
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
        p.native_items = 0;
        p.estimate = Estimate::Unknown;
        p.finalize_status();
        return p;
    }
    p.files = walk.files;
    // Report-only native counts: compute eligible vs blocked summary without
    // depending on non-empty files so status matrix holds.
    let eligible_ok = p.native_items > 0
        && p.native_bytes
            .is_some_and(|b| b >= def.retention.minimum_bytes)
        && !lock_busy;
    if lock_busy {
        p.status = Status::Blocked;
        p.reason = Some(Reason::LockHeld);
    } else if p.native_items == 0
        || !p
            .native_bytes
            .is_some_and(|b| b >= def.retention.minimum_bytes)
    {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Retained);
    } else if eligible_ok {
        p.status = Status::Eligible;
        p.reason = None;
    }
    // Prevent finalize_status flipping report-only native count checks: keep
    // native_items in sync with eligible status via apply_native_report_status.
    finalize_native_report(&mut p, table);
    p
}

pub fn finalize_native_report(p: &mut InstancePlan, table: &ProcessTable) {
    // When Eligible, keep native_items populated; when not Eligible report
    // blocked via native fields (uses_native_counts covers report_only + empty files).
    let keep_items = p.native_items;
    if p.status == Status::Eligible {
        let rep = activity::evaluate(table, &p.target, None, &p.base_dir, 0, &p.activity);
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
        if p.status == Status::Eligible && keep_items == 0 {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
        }
    }
    if p.status != Status::Eligible {
        // Move native counts into blocked side by keeping native_items in a
        // separate field pattern: InstancePlan::blocked_* reads native_items
        // only when status != Eligible, so store withheld counts for blocked.
        p.native_items = keep_items;
        for f in &mut p.files {
            f.include = false;
        }
        if p.reason.is_none() {
            p.reason = Some(Reason::PolicyDenied);
        }
    }
    debug_assert!(preview::status_reason_valid(p.status, p.reason));
}

pub fn plan_dnf_obsolete_with(
    def: &CleanerDef,
    table: &ProcessTable,
    sim: Result<Vec<PackageChange>, String>,
    sizes: &std::collections::BTreeMap<String, u64>,
    protected: &BTreeSet<String>,
    lock_busy: bool,
) -> InstancePlan {
    let target = PathBuf::from("/var/lib/rpm");
    let mut p = registry::base_instance_from_def(def, target.clone(), target, 0);
    p.report_only = true;
    p.native_program = None;
    p.native_args.clear();
    p.estimate = Estimate::Estimated;
    p.manual_hint = "Report-only preview of installed obsoleted RPM packages. Review and run `sudo dnf list --obsoletes` or remove packages manually with dnf.".into();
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
            if pkg::screen_rpm_removals(&pkgs, protected).is_err() {
                p.status = Status::Blocked;
                p.reason = Some(Reason::PolicyDenied);
                p.manual_hint = "Blocked: removal set includes core system or kernel packages (or protected list).".into();
            } else if lock_busy {
                p.status = Status::Blocked;
                p.reason = Some(Reason::LockHeld);
            } else {
                p.status = Status::Eligible;
                p.reason = None;
            }
            let missing_size = pkgs.iter().any(|c| !sizes.contains_key(&c.name));
            let total = pkgs.iter().try_fold(0u64, |acc, c| {
                let sz = sizes.get(&c.name).copied()?;
                acc.checked_add(sz)
            });
            p.native_items = pkgs.len() as u64;
            p.native_bytes = total;
            // Never report a confident 0-byte (or partial) estimate when size
            // evidence is missing or overflows: fail closed with Unknown.
            if (total.is_none() || missing_size) && p.status == Status::Eligible {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
                p.native_bytes = None;
                p.estimate = Estimate::Unknown;
                p.manual_hint = "Package size lookup incomplete or overflowed; refusing to report an unverified byte estimate.".into();
            }
        }
    }
    let keep_items = p.native_items;
    finalize_native_report(&mut p, table);
    if p.status != Status::Eligible {
        p.native_items = keep_items;
    }
    p
}

/// Archive-only scope verifier (T22 Zypper): every selected file must be a
/// regular single-link `.rpm` file strictly inside `archive_root` with no
/// symlink path component below `archive_root`.
pub fn verify_archive_only_scope(archive_root: &Path, files: &[FileItem]) -> bool {
    for f in files {
        if !f.path.starts_with(archive_root) || f.path == archive_root {
            return false;
        }
        if f.path.extension().and_then(|s| s.to_str()) != Some("rpm") {
            return false;
        }
        let Ok(md) = std::fs::symlink_metadata(&f.path) else {
            return false;
        };
        if !md.is_file() || md.file_type().is_symlink() {
            return false;
        }
    }
    true
}

/// Zypper archive-only report-only planner: strictly `*.rpm` files beneath
/// `/var/cache/zypp/packages` (or injected root); `solv` and `raw` metadata
/// directories are never enumerated or selected.
pub fn plan_zypper_cache_with(
    def: &CleanerDef,
    table: &ProcessTable,
    archive_root: &Path,
    now: i64,
    lock_busy: bool,
) -> InstancePlan {
    let mut p = registry::base_instance_from_def(
        def,
        archive_root.to_path_buf(),
        archive_root.to_path_buf(),
        0,
    );
    p.observed_at = now;
    p.report_only = true;
    p.native_program = None;
    p.estimate = Estimate::Allocated;
    p.manual_hint = "Archive-only report-only preview (only *.rpm under zypper packages/). `sudo zypper clean` (verified on openSUSE 15.6 to clear package cache while keeping solv metadata) is run by the operator.".into();
    let exts = vec![".rpm".to_string()];
    let walk = registry::enumerate_walk(
        archive_root,
        def.retention.minimum_age_days,
        now,
        &exts,
        5,
        &[],
        false,
        false,
        false,
        0,
        true,
    );
    if walk.overflow || !verify_archive_only_scope(archive_root, &walk.files) {
        p.status = Status::Blocked;
        p.reason = Some(Reason::ScopeChanged);
        p.native_items = 0;
        p.estimate = Estimate::Unknown;
        p.finalize_status();
        return p;
    }
    let sum: Option<u64> = walk
        .files
        .iter()
        .try_fold(0u64, |a, f| a.checked_add(f.allocated));
    let total_files = walk.files.len() as u64;
    p.files = walk.files;
    p.native_items = total_files;
    p.native_bytes = sum;
    if sum.is_none() {
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
    } else if lock_busy {
        p.status = Status::Blocked;
        p.reason = Some(Reason::LockHeld);
    } else if total_files == 0 || sum.unwrap_or(0) < def.retention.minimum_bytes {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Retained);
    } else {
        p.status = Status::Eligible;
        p.reason = None;
    }
    finalize_native_report(&mut p, table);
    p
}

/// APT package lists report-only (T22): CAUTION, explains index refresh and
/// offline impact; excludes `partial/` and `lock`; never executes.
pub fn plan_apt_lists_with(
    def: &CleanerDef,
    table: &ProcessTable,
    lists_dir: &Path,
    now: i64,
    lock_busy: bool,
) -> InstancePlan {
    let mut p =
        registry::base_instance_from_def(def, lists_dir.to_path_buf(), lists_dir.to_path_buf(), 0);
    p.observed_at = now;
    p.report_only = true;
    p.native_program = None;
    p.estimate = Estimate::Allocated;
    p.manual_hint = "Report-only: never deletes package lists. Removing them breaks `apt install` offline until `sudo apt-get update` runs while online.".into();
    let walk = registry::enumerate_walk(
        lists_dir,
        def.retention.minimum_age_days,
        now,
        &[],
        2,
        &["partial".into()],
        false,
        false,
        false,
        0,
        true,
    );
    let sum: Option<u64> = walk
        .files
        .iter()
        .filter(|f| f.include)
        .try_fold(0u64, |a, f| a.checked_add(f.allocated));
    let count = walk.files.iter().filter(|f| f.include).count() as u64;
    p.files = walk.files;
    p.native_items = count;
    p.native_bytes = sum;
    if walk.overflow || sum.is_none() {
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
    } else if lock_busy {
        p.status = Status::Blocked;
        p.reason = Some(Reason::LockHeld);
    } else if count == 0 || sum.unwrap_or(0) < def.retention.minimum_bytes {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Retained);
    } else {
        p.status = Status::Eligible;
        p.reason = None;
    }
    finalize_native_report(&mut p, table);
    p
}

// -------------------------------------------------------------- Go build cache

/// Go build cache native preview (T21): `go clean -n -cache` dry-run result is
/// checked (pure planner receives the dry-run result) and candidate files are
/// measured on disk. Execution stays manual via owner-scoped `go clean -cache`
/// (report-only here so root never cleans a user's cache with root HOME).
pub fn plan_go_build_with(
    def: &CleanerDef,
    accounts: &[Account],
    table: &ProcessTable,
    tool_present: bool,
    dry_run: &dyn Fn(&Account) -> Result<(), String>,
    now: i64,
) -> Vec<InstancePlan> {
    if !tool_present {
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingTool,
        )];
    }
    let policy = file_policy("go_clean_cache");
    let mut out = Vec::new();
    for a in accounts {
        let target = a.home.join(&def.detect.relative_path);
        if !registry::markers_present(&a.home, &def.detect.marker) {
            continue;
        }
        if !target.is_dir() {
            continue;
        }
        let mut p = registry::base_instance_from_def(def, target.clone(), a.home.clone(), a.uid);
        fill_user_files(&mut p, def, &policy, &target, table, now);
        p.report_only = true;
        p.native_program = None;
        p.manual_hint = format!(
            "Native preview (`go clean -n -cache` checked): run `go clean -cache` as user {} (HOME={}) to apply.",
            a.name, a.home.display()
        );
        if p.status == Status::Eligible {
            if let Err(e) = dry_run(a) {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
                p.manual_hint = format!("go clean dry-run failed: {}", safe_short(&e));
            }
        }
        p.finalize_status();
        out.push(p);
    }
    if out.is_empty() {
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingMarker,
        )];
    }
    out
}

// --------------------------------------------------------------------- CI

const GHA_RESERVED: &[&str] = &[
    "_tool",
    "_actions",
    "_temp",
    "_PipelineMapping",
    "_diag",
    "_common",
];

pub fn is_ci_directory(p: &Path) -> bool {
    is_real_dir(p)
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// Pure registered CI workspace discovery for GitHub Actions, GitLab Runner
/// and Jenkins (T25). Rejects non-workspace siblings and temp/metadata dirs.
pub fn ci_candidate_workspaces(provider: &str, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    match provider {
        "ci_github_actions" => {
            for r in roots {
                if !is_real_dir(r) {
                    continue;
                }
                if std::fs::symlink_metadata(r.join(".runner")).is_ok_and(|m| m.is_file())
                    && is_real_dir(&r.join("_work"))
                {
                    if let Ok(rd) = std::fs::read_dir(r.join("_work")) {
                        for e in rd.flatten() {
                            let name = e.file_name().to_string_lossy().into_owned();
                            if GHA_RESERVED.contains(&name.as_str()) || name.starts_with('.') {
                                continue;
                            }
                            let p = e.path();
                            if is_real_dir(&p) {
                                out.push(p);
                            }
                        }
                    }
                }
            }
        }
        "ci_gitlab_runner" => {
            for b in roots {
                if !is_real_dir(b) {
                    continue;
                }
                let mut stack = vec![b.clone()];
                while let Some(d) = stack.pop() {
                    let Ok(rel) = d.strip_prefix(b) else { continue };
                    let ncomp = rel.components().count();
                    let comps: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect();
                    let is_job_dir = (4..=8).contains(&ncomp)
                        && comps.get(1).is_some_and(|c| {
                            !c.is_empty() && c.bytes().all(|ch| ch.is_ascii_digit())
                        });
                    if is_job_dir
                        && std::fs::symlink_metadata(d.join(".git"))
                            .is_ok_and(|m| !m.file_type().is_symlink())
                    {
                        out.push(d.clone());
                        continue; // do not descend into submodules inside a job
                    }
                    if ncomp >= 8 {
                        continue;
                    }
                    if let Ok(rd) = std::fs::read_dir(&d) {
                        for e in rd.flatten() {
                            let p = e.path();
                            if is_real_dir(&p) {
                                let dn = e.file_name().to_string_lossy().into_owned();
                                if dn == ".git" || dn.starts_with('.') {
                                    continue;
                                }
                                stack.push(p);
                            }
                        }
                    }
                }
            }
        }
        "ci_jenkins" => {
            for w in roots {
                if !is_real_dir(w) {
                    continue;
                }
                if let Ok(rd) = std::fs::read_dir(w) {
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().into_owned();
                        if name.starts_with('.')
                            || name.contains("@tmp")
                            || name.ends_with("@libs")
                            || name == "lost+found"
                        {
                            continue;
                        }
                        let p = e.path();
                        if is_real_dir(&p) {
                            out.push(p);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    out.sort();
    out.dedup();
    out
}

/// Job lease markers that block a CI workspace action (T25).
pub fn ci_job_lease_held(workspace: &Path) -> bool {
    [
        ".git/index.lock",
        ".git/shallow.lock",
        ".git/config.lock",
        ".hg/wlock",
        ".svn/lock",
    ]
    .iter()
    .any(|rel| workspace.join(rel).exists())
}

pub fn plan_ci_workspaces(
    def: &CleanerDef,
    search_roots: &[PathBuf],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    let policy = file_policy(&def.provider);
    let targets = ci_candidate_workspaces(&def.provider, search_roots);
    if targets.is_empty() {
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingMarker,
        )];
    }
    let mut out = Vec::new();
    for target in targets {
        let mut p = registry::base_instance_from_def(def, target.clone(), target.clone(), 0);
        p.owner_uid = std::fs::symlink_metadata(&target)
            .map(|m| m.uid())
            .unwrap_or(0);
        p.observed_at = now;
        p.min_age_days = def.retention.minimum_age_days;
        p.manual_hint = "CI manual rule: typed confirmation required. Credentials, .git and artifacts are excluded; job lease and 7-day idle verified.".into();
        let walk = registry::enumerate_walk(
            &target,
            def.retention.minimum_age_days,
            now,
            &policy.exts,
            policy.max_depth,
            &policy.exclude_dirs,
            false,
            true,
            true,
            0,
            true,
        );
        p.files = walk.files;
        // Stack state, tfvars, vault files, inventories and secrets are never
        // selected from a workspace (T28), like every other cache plan.
        p.files.retain(|f| !infra_secret_or_state_path(&f.path));
        if ci_job_lease_held(&target) {
            p.status = Status::Blocked;
            p.reason = Some(Reason::LockHeld);
            p.finalize_status();
            out.push(p);
            continue;
        }
        // Whole-tree idle check (never delete half of a recently active tree).
        match retention::newest_mtime_in_tree(&target, 8) {
            None => {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
                p.finalize_status();
                out.push(p);
                continue;
            }
            Some(newest) => {
                let idle_cut = now.saturating_sub((policy.whole_idle_days * 86_400) as i64);
                if newest > idle_cut {
                    p.status = Status::Blocked;
                    p.reason = Some(Reason::Retained);
                    p.finalize_status();
                    out.push(p);
                    continue;
                }
            }
        }
        if walk.overflow {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.finalize_status();
            out.push(p);
            continue;
        }
        registry::apply_activity_and_retention(&mut p, def, table);
        out.push(p);
    }
    out
}

// ---------------------------------------------------------- Web proxy caches

fn strip_hash_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut quote: Option<char> = None;
        let mut esc = false;
        for ch in line.chars() {
            if esc {
                out.push(ch);
                esc = false;
                continue;
            }
            if ch == '\\' {
                out.push(ch);
                esc = true;
                continue;
            }
            if let Some(q) = quote {
                out.push(ch);
                if ch == q {
                    quote = None;
                }
            } else if ch == '"' || ch == '\'' {
                quote = Some(ch);
                out.push(ch);
            } else if ch == '#' {
                break;
            } else {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

fn clean_abs_directive_path(tok: &str) -> Option<PathBuf> {
    let t = tok.trim_matches(['"', '\'']);
    if !t.starts_with('/') || t.contains("//") || t.contains('\0') {
        return None;
    }
    let p = PathBuf::from(t.trim_end_matches('/'));
    for c in p.components() {
        if matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        ) {
            return None;
        }
    }
    Some(p)
}

/// Parse `proxy_cache_path <abs_path> ...;` directives (quote/comment aware,
/// multi-line safe). Malformed cache path directive in a matching line fails closed.
fn nginx_tokens(text: &str) -> Vec<String> {
    let mut toks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut comment = false;
    let mut has_tok = false;
    for ch in text.chars() {
        if comment {
            if ch == '\n' {
                comment = false;
            }
            continue;
        }
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        if ch == '\\' {
            esc = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '#' {
            comment = true;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            has_tok = true;
            continue;
        }
        if ch.is_whitespace() || ch == '{' || ch == '}' || ch == ';' {
            if has_tok || !cur.is_empty() {
                toks.push(std::mem::take(&mut cur));
                has_tok = false;
            }
            if ch == '{' || ch == '}' || ch == ';' {
                toks.push(ch.to_string());
            }
            continue;
        }
        cur.push(ch);
        has_tok = true;
    }
    if has_tok || !cur.is_empty() {
        toks.push(cur);
    }
    toks
}

pub fn parse_nginx_proxy_cache_roots(text: &str) -> Result<Vec<PathBuf>, String> {
    let toks = nginx_tokens(text);
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if toks[i] == ";" || toks[i] == "}" || toks[i] == "{" {
            i += 1;
            continue;
        }
        let is_target = toks[i] == "proxy_cache_path";
        if is_target {
            let Some(arg) = toks.get(i + 1) else {
                return Err("proxy_cache_path missing root argument".into());
            };
            if arg == ";" || arg == "{" || arg == "}" {
                return Err("proxy_cache_path missing root argument".into());
            }
            let Some(p) = clean_abs_directive_path(arg) else {
                return Err(format!("proxy_cache_path invalid root `{arg}`"));
            };
            out.push(p);
        }
        // Skip directive arguments through `;` or block opening `{`.
        i += 1;
        while i < toks.len() && toks[i] != ";" && toks[i] != "{" && toks[i] != "}" {
            i += 1;
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Parse Apache `CacheRoot <abs_path>` directives (case-insensitive keyword).
pub fn parse_apache_cache_roots(text: &str) -> Result<Vec<PathBuf>, String> {
    let clean = strip_hash_comments(text).replace("\\\n", " ");
    let mut out = Vec::new();
    for line in clean.lines() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.is_empty() {
            continue;
        }
        if toks[0].eq_ignore_ascii_case("CacheRoot") {
            let Some(raw) = toks.get(1) else {
                return Err("Apache CacheRoot missing path".into());
            };
            let Some(p) = clean_abs_directive_path(raw) else {
                return Err(format!("CacheRoot invalid root `{raw}`"));
            };
            out.push(p);
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Pure configured-root qualification against web content roots (T26).
pub fn qualify_proxy_root(root: &Path, web_roots: &[PathBuf]) -> Result<PathBuf, Reason> {
    if !root.is_absolute() || root.components().count() < 4 {
        return Err(Reason::ScopeChanged);
    }
    for c in root.components() {
        if matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        ) {
            return Err(Reason::ScopeChanged);
        }
    }
    let Ok(md) = std::fs::symlink_metadata(root) else {
        return Err(Reason::MissingMarker);
    };
    if !md.is_dir() || md.file_type().is_symlink() {
        return Err(Reason::ScopeChanged);
    }
    if std::fs::canonicalize(root).ok().as_deref() != Some(root) {
        return Err(Reason::ScopeChanged);
    }
    for w in web_roots {
        if w.as_os_str().is_empty() || w == Path::new("/") {
            continue;
        }
        if root.starts_with(w) || w.starts_with(root) {
            return Err(Reason::Protected);
        }
    }
    Ok(root.to_path_buf())
}

pub fn plan_proxy_cache_provider(
    def: &CleanerDef,
    configured_roots: &[PathBuf],
    web_roots: &[PathBuf],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    let policy = file_policy(&def.provider);
    let mut out = Vec::new();
    let mut saw_protected_reject = false;
    for root in configured_roots {
        match qualify_proxy_root(root, web_roots) {
            Ok(canon_root) => {
                let mut p = registry::base_instance_from_def(
                    def,
                    canon_root.clone(),
                    canon_root.clone(),
                    0,
                );
                p.owner_uid = std::fs::symlink_metadata(&canon_root)
                    .map(|m| m.uid())
                    .unwrap_or(0);
                fill_user_files(&mut p, def, &policy, &canon_root, table, now);
                p.report_only = false;
                p.manual_hint = "Configured cache root verified; manual typed confirmation required. Never touches web content roots.".into();
                out.push(p);
            }
            Err(Reason::Protected) => {
                saw_protected_reject = true;
                let mut p = registry::base_instance_from_def(def, root.clone(), root.clone(), 0);
                p.status = Status::Blocked;
                p.reason = Some(Reason::Protected);
                p.manual_hint =
                    "Configured proxy cache root overlaps a web content root — refused.".into();
                p.finalize_status();
                out.push(p);
            }
            Err(_) => {}
        }
    }
    if out.is_empty() {
        if saw_protected_reject {
            return out;
        }
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingMarker,
        )];
    }
    out
}

// --------------------------------------------------------- Hugging Face cache

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::RootDir => out.push("/"),
            Component::Normal(s) => out.push(s),
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            Component::Prefix(_) => {}
        }
    }
    out
}

/// Resolve every symlink under `<repo>/snapshots` to find which blob filenames
/// are referenced by any snapshot. Symlinks are NEVER followed to disk targets;
/// only their link text is resolved lexically and confined to `<repo>/blobs`.
pub fn referenced_hf_blobs(repo: &Path) -> BTreeSet<std::ffi::OsString> {
    let mut refs = BTreeSet::new();
    let blobs_dir = repo.join("blobs");
    let snap_root = repo.join("snapshots");
    if !is_real_dir(&snap_root) {
        return refs;
    }
    let mut stack = vec![snap_root];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.file_type().is_symlink() {
                if let Ok(target) = std::fs::read_link(&p) {
                    let combined = if target.is_absolute() {
                        target
                    } else {
                        p.parent().unwrap_or(repo).join(target)
                    };
                    let norm = normalize_lexical(&combined);
                    if norm.starts_with(&blobs_dir) {
                        if let Some(bn) = norm.file_name() {
                            refs.insert(bn.to_os_string());
                        }
                    }
                }
            } else if md.is_dir() {
                stack.push(p);
            }
        }
    }
    refs
}

fn looks_like_blob_name(name: &[u8]) -> bool {
    if name.ends_with(b".incomplete") {
        return true;
    }
    (40..=64).contains(&name.len()) && name.iter().all(|b| b.is_ascii_hexdigit())
}

/// Hugging Face hub cache planner (T28): selects ONLY unreferenced regular
/// single-link blobs and stale `.incomplete` downloads inside `blobs/`, while
/// retaining snapshot-referenced blobs and never touching `refs/`, snapshot
/// files, lock files or local-only weights outside hub blobs. Any open/mapped
/// file under the hub cache blocks via `activity::evaluate`.
pub fn plan_hf_cache(
    def: &CleanerDef,
    accounts: &[Account],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    let mut plans = Vec::new();
    for a in accounts {
        let hub = a.home.join(&def.detect.relative_path);
        if !registry::markers_present(&a.home, &def.detect.marker) || !is_real_dir(&hub) {
            continue;
        }
        let mut p = registry::base_instance_from_def(def, hub.clone(), a.home.clone(), a.uid);
        p.observed_at = now;
        p.min_age_days = def.retention.minimum_age_days;
        p.estimate = Estimate::Estimated;
        p.manual_hint = "CAUTION: only unreferenced blobs and stale .incomplete downloads in blobs/ are selected; blobs referenced by snapshots are retained.".into();
        let mut all_files: Vec<FileItem> = Vec::new();
        let mut overflow = false;
        if let Ok(rd) = std::fs::read_dir(&hub) {
            for entry in rd.flatten() {
                let repo = entry.path();
                let rname = entry.file_name();
                let rb = rname.as_bytes();
                if !(rb.starts_with(b"models--") || rb.starts_with(b"datasets--"))
                    || !is_real_dir(&repo)
                {
                    continue;
                }
                let referenced = referenced_hf_blobs(&repo);
                let blobs_dir = repo.join("blobs");
                if !is_real_dir(&blobs_dir) {
                    continue;
                }
                let Ok(b_rd) = std::fs::read_dir(&blobs_dir) else {
                    continue;
                };
                for be in b_rd.flatten() {
                    let bp = be.path();
                    let Ok(md) = std::fs::symlink_metadata(&bp) else {
                        continue;
                    };
                    if md.file_type().is_symlink() || !md.is_file() || md.nlink() != 1 {
                        continue;
                    }
                    let bname = be.file_name();
                    if !looks_like_blob_name(bname.as_bytes()) || never_lock_like(&bname) {
                        continue;
                    }
                    let Some(allocated) = retention::blocks_to_bytes(md.blocks()) else {
                        overflow = true;
                        continue;
                    };
                    let age = preview::age_days(now, md.mtime());
                    let is_ref = referenced.contains(&bname);
                    let include = !is_ref && age >= def.retention.minimum_age_days;
                    all_files.push(FileItem {
                        path: bp,
                        allocated,
                        dev: md.dev(),
                        ino: md.ino(),
                        mtime: md.mtime(),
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
        }
        all_files.sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
        if overflow {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.estimate = Estimate::Unknown;
            p.finalize_status();
            plans.push(p);
            continue;
        }
        p.files = all_files;
        registry::apply_activity_and_retention(&mut p, def, table);
        plans.push(p);
    }
    if plans.is_empty() {
        return vec![unavailable_row(
            def,
            Status::Unavailable,
            Reason::MissingMarker,
        )];
    }
    plans
}

fn never_lock_like(name: &std::ffi::OsStr) -> bool {
    let b = name.as_bytes();
    b.ends_with(b".lock") || b == b"lock" || b.ends_with(b".pid")
}

/// Verify infrastructure/AI selector never touches state, secrets or inventory
/// paths (T28 pure guard used by tests and documentation).
pub fn infra_secret_or_state_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let low = s.to_ascii_lowercase();
    low.contains(".tfstate")
        || low.ends_with(".tfvars")
        || low.ends_with(".tfvars.json")
        || low.contains("credentials.tfrc.json")
        || low.ends_with("/.terraform/terraform.tfstate")
        || low.contains("/.terraform/modules")
        || low.contains("/ansible/inventory")
        || low.contains("/inventories/")
        || low.contains(".vault")
        || low.contains("group_vars")
        || low.contains("host_vars")
        || low.contains("/.pulumi/stacks")
        || low.ends_with("stack.json")
        || low.ends_with("stack.json.bak")
        || low.contains("/.ssh/")
        || low.contains("/secrets/")
}

// ------------------------------------------------------------- Coverage audit

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageAudit {
    pub provider: &'static str,
    pub included: &'static str,
    pub exclusions: &'static str,
    pub evidence: &'static str,
    pub fixture_names: [&'static str; 5],
}

pub fn coverage_audits() -> Vec<CoverageAudit> {
    // fixture tuple order is normative in tests: positive, near_match, active_use, recovery, measured_preview.
    let mk = |provider: &'static str,
              included: &'static str,
              exclusions: &'static str,
              evidence: &'static str| CoverageAudit {
        provider,
        included,
        exclusions,
        evidence,
        fixture_names: [
            "positive",
            "near_match_rejection",
            "active_use",
            "recovery_text",
            "measured_preview",
        ],
    };
    vec![
        mk("cargo_downloads", ".cargo/registry/cache *.crate single-link files 30d+", "sources, git checkouts, hardlinks, .lock/.sqlite, active cargo/rustc or open files", "selective file plan + Cargo shadow containment"),
        mk("npm_cache", ".npm/_cacache content blobs (no tmp/index-v5) 30d+", "hardlinks, symlinks, node_modules, active npm/node or open files", "selective file plan"),
        mk("pip_cache", ".cache/pip files 30d+", "virtualenvs outside cache, hardlinks, sqlite/locks, active pip/uv", "selective file plan"),
        mk("apt_autoclean", "apt-get -s autoclean Del/Remv obsolete archives >=16MiB", "busy dpkg/apt locks, protected paths, mismatched fresh package-set parity", "LC_ALL=C -s simulation; native manual apply only"),
        mk("apt_autoremove_preview", "apt-get -s autoremove package list; apt-get autoremove --purge -y (CAUTION, manual)", "Essential/required, protected file, all linux-image/modules/headers, busy locks, a grown or changed list at apply", "strict Remv grammar; fresh screened re-simulation at apply"),
        mk("pacman_cache_preview", "paccache -d -k 2 -vv --nocolor candidates in /var/cache/pacman/pkg", "packages leaving <2 versions, non-cache paths, active pacman/db.lck lock", "verified pacman-contrib 1.13.1 output grammar; paccache -r -k 2 after a fresh dry run at apply"),
        mk("yarn_cache", "~/.cache/yarn files 30d+", "project .yarn/cache zero-install dirs (never targeted), hardlinks, active yarn/node", "selective file plan"),
        mk("pnpm_store", "~/.local/share/pnpm/store files 30d+ report-only", "linked store files (nlink>1 skipped); report-only so shared-link store never modified", "report-only plan with explicit rating"),
        mk("bun_cache", "~/.bun/install/cache files 30d+", "global node_modules installs outside cache, hardlinks, active bun", "selective file plan"),
        mk("nextjs_cache", "~/.cache/next-swc user SWC cache files 14d+", "project .next/cache production/ISR build output is NEVER targeted; hardlinks", "selective file plan on SWC binary cache only"),
        mk("poetry_cache", "~/.cache/pypoetry files 30d+", "virtualenvs/ and envs/ subdirectories, installed site-packages, hardlinks", "selective file plan excluding virtualenv dirs"),
        mk("uv_cache", "~/.cache/uv files 14d+", "hard-linked venv files (nlink>1), .tmp, active uv/open files", "selective file plan"),
        mk("conda_cache", "~/.conda/pkgs *.conda and *.tar.bz2 archives 30d+", "extracted package trees and envs/ subdirectories, hardlinks, active conda/mamba", "selective archive-only file plan"),
        mk("cargo_sources", "~/.cargo/registry/src unpacked sources 30d+ report-only", "offline build dependency removal risk -> report-only; active cargo/rustc and package-cache lock", "report-only plan"),
        mk("go_clean_cache", "~/.cache/go-build files 14d+ with go clean -n -cache check", "module cache (separate legacy CAUTION rule), active go/compile/link, non-trusted go", "native dry-run check + measured preview; report-only execution via cleaner apply"),
        mk("gradle_cache", "~/.gradle/caches files 30d+", "daemon/ and notifications/ dirs, daemon and gradle lock files, java/gradle processes, hardlinks", "selective file plan with lock probes"),
        mk("maven_cache", "~/.m2/repository *.jar/*.pom/*.aar/*.war 30d+", "directories with maven-metadata-local.xml (local mvn install output), lock files, active mvn", "selective file plan preserving local artifacts"),
        mk("dnf_cache_preview", "*.rpm archives under /var/cache/libdnf5 and /var/cache/dnf >=16MiB (report-only)", "solv/sqlite metadata, repodata files, busy dnf/rpm processes; dnf clean has no dry-run", "verified Fedora 43 DNF5 layout; report-only"),
        mk("dnf_obsolete_preview", "installed obsoleted RPMs from `dnf -q --cacheonly list --obsoletes`; dnf remove of exactly those", "core RPMs (glibc/bash/systemd/rpm...), kernel packages, protected file list, busy dnf, anything another package requires (rpm -e --test)", "verified Fedora 43 LC_ALL=C grammar; fixed argv cache-only; exact set rechecked at apply"),
        mk("zypper_cache_preview", "*.rpm archives in /var/cache/zypp/packages >=16MiB gate; zypper clean --all frees the whole /var/cache/zypp", "busy zypper/rpm or zypp.pid lock; metadata loss documented (next refresh re-downloads)", "verified openSUSE 15.6 archive layout; whole-cache measured estimate"),
        mk("apt_lists_preview", "files in /var/lib/apt/lists >=7d (report-only)", "partial/ and lock; offline impact documented; never executed", "CAUTION report-only with apt-get update recovery text"),
        mk("composer_cache", "~/.cache/composer files 30d+", "vcs/ and git/ clone dirs, composer.lock in projects (outside cache), hardlinks, active composer", "selective file plan"),
        mk("ci_github_actions", "registered GHA <runner>/.runner + _work/<job> dirs idle 7d+", "reserved _tool/_actions/_temp/_diag, .git, .docker, artifacts, credential filenames, job locks, Runner.Worker", "workspace lease/idle/credential rules verified in fixtures"),
        mk("ci_gitlab_runner", "builds/<token>/<concurrency>/<group>/<proj> with .git idle 7d+", ".git, .docker, artifacts, credential names, .git/index.lock, gitlab-runner process", "workspace lease/idle/credential rules verified in fixtures"),
        mk("ci_jenkins", "workspace/<job> non-@tmp dirs idle 7d+", ".git, .docker, artifacts, credential names, @tmp/@libs siblings, .git/index.lock, open files", "workspace lease/idle/credential rules verified in fixtures"),
        mk("nginx_proxy_cache", "proxy_cache_path roots from nginx config >=7d", "any overlap with root/alias web content roots, symlinks, shallow paths, open cache files", "configured-root qualification tests; TUI/CLI manual"),
        mk("apache_proxy_cache", "CacheRoot dirs from Apache config >=7d", "any overlap with DocumentRoot web content, symlinks, shallow paths, open cache files", "configured-root qualification tests"),
        mk("docker_runtime_preview", "`docker system df` daemon API reclaimable summary (report-only)", "/var/lib/docker never traversed; named volumes/containers not auto-targeted (A6.8-13, A6.24)", "runtime JSON parser fixtures + live runtime API when daemon present"),
        mk("podman_runtime_preview", "`podman system df --format json` API summary (report-only)", "/var/lib/containers never traversed; A6 exclusions preserved in legacy surfaces", "runtime JSON parser fixtures"),
        mk("buildkit_runtime_preview", "Build Cache row from `docker system df` API (report-only)", "internal overlay/snapshot stores never traversed", "runtime API summary parser fixtures"),
        mk("containerd_runtime_preview", "`crictl images -o json` vs `crictl ps -a -o json` unreferenced CRI images; crictl rmi --prune", "images of any running or stopped container and pinned images kept; containerd store never walked; grown set refused at apply", "CRI JSON parser fixtures; kubelet image GC thresholds as advice"),
        mk("terraform_cache", "~/.terraform.d/plugin-cache report-only; .terraform/providers selector guard tested", ".tfstate, .tfstate.backup, *.tfvars, credentials.tfrc.json, .terraform/terraform.tfstate, modules.json", "infra_secret_or_state_path tests; report-only"),
        mk("ansible_cache", "~/.ansible/tmp files 7d+", "inventories, group_vars/host_vars, vault secrets, collections, playbooks outside tmp", "selective file plan on tmp dir only"),
        mk("pulumi_plugins", "~/.pulumi/plugins files 30d+", "~/.pulumi/stacks state/secrets never selected; A6.26 project .pulumi stays separate legacy RISKY typed warning", "selective file plan + PULUMI_WARNING regression check"),
        mk("kubelet_pod_logs", "/var/log/pods/<ns>_<pod>_<uid> logs of pod UIDs crictl pods no longer lists, 1d+", "live pods' logs, unreadable or empty pod list while a kubelet runs, open files, non-log names", "crictl pods JSON fixtures; one instance per dead pod"),
        mk("kubelet_emptydir_orphans", "/var/lib/kubelet/pods/<uid>/volumes/kubernetes.io~empty-dir files of deleted pods", "running pods, pod folders changed in the last day, emptyDir on its own mount, open or in-use files", "crictl pods JSON fixtures; same-device check"),
        mk("yum_clean", "/var/cache/yum on yum-only systems; yum clean all", "dnf systems (yum = dnf), busy yum or yum.pid lock, below 16 MiB", "measured cache tree"),
        mk("flatpak_unused", "system Flatpak runtimes no app uses; flatpak uninstall --unused", "extensions (GL, Locale, Debug...) left out of the estimate, runtimes sharing a used runtime's name, a grown set at apply", "flatpak list fixtures (GLib sizes)"),
        mk("rpm_old_kernels", "kernels beyond the newest installonly_limit (min 2); dnf remove --oldinstallonly", "the running kernel (refused outright), unknown running kernel, yum-only hosts (report only), busy dnf", "rpm -q kernel-core fixtures; running-kernel refusal tests"),
        mk("browser_cache", "~/.cache/google-chrome and ~/.cache/chromium files 7d+", "profiles, cookies, history and logins in ~/.config, running browser, open files", "selective file plan"),
        mk("firefox_cache2", "~/.cache/mozilla/firefox/<profile>/cache2 files 7d+", "~/.mozilla profiles never targeted, running firefox, open files", "selective file plan per profile"),
        mk("ide_server_old", "~/.vscode-server or ~/.cursor-server bin/<commit> and cli/servers versions except the newest", "the newest version, any version a process runs from, works in or has open", "one instance per old version"),
        mk("vscode_server_data", "~/.vscode-server/data/CachedExtensionVSIXs and logs files 7d+", "User settings, extensions, globalStorage and every other data folder; open logs", "selective file plan on two folders only"),
        mk("jetbrains_cache", "~/.cache/JetBrains/<product> files 30d+", "recently used products, open files, running backends", "selective file plan per product"),
        mk("mysql_binlogs", "SHOW BINARY LOGS older than 7 days by file mtime; PURGE BINARY LOGS BEFORE NOW() - INTERVAL 7 DAY (RISKY)", "the current log, replicas still reading or registered but disconnected, unknown facts; no password ever passed", "SHOW BINARY LOGS and processlist fixtures"),
        mk("pg_replication_slot", "one inactive replication slot; pg_drop_replication_slot as postgres (RISKY, typed slot name)", "active slots, invalid names, pg_wal never deleted directly", "pg_replication_slots fixtures"),
        mk("pg_wal_report", "pg_wal size, inactive slots holding WAL, archive_command failures (report only)", "never deletes WAL; pg_archivecleanup only suggested", "pg_ls_waldir and pg_stat_archiver fixtures"),
        mk("hf_cache", "unreferenced blobs + stale >=14d .incomplete files in HF hub blobs/", "snapshot-referenced blobs (resolved from snapshot symlinks), refs/, non-hex metadata, open transfers (fd/mmap check)", "symlink reference graph fixtures without following external links"),
    ]
}
