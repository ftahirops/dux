//! Per-instance cleaner apply orchestration (C04, C05, C07, C10, T32).
//! Preview always works; mutation requires explicit confirmation:
//! - `--yes`: built-in non-report-only rules only (explicit single instance).
//!   exact target path required for local rules (`local.`) and accepted for
//!   built-ins. Local rules NEVER run in bulk and NEVER via `--yes` alone.
//!
//! Before mutation a FRESH snapshot is collected; if the rule definition
//! fingerprint/revision or instance identity changed (edited/removed rule,
//! broader scope), pending selection is refused (scope_changed).

use super::preview::{self, ExecStatus, ExecuteReport, FileItem, InstancePlan, Reason, Status};
use super::schema::{OriginKind, RuleSafety};
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmMethod {
    YesFlag,
    TypedPath(String),
}

/// Expected typed confirmation token: the plan's explicit token (such as a
/// replication slot name) or else the exact native target path string.
pub fn expected_confirmation(plan: &InstancePlan) -> String {
    match &plan.confirm_token {
        Some(t) => t.clone(),
        None => plan.target.to_string_lossy().into_owned(),
    }
}

/// How to apply an eligible plan after its preview; `None` when it never
/// executes. RISKY plans are never applied with `--yes`.
pub fn apply_hint(plan: &InstancePlan) -> Option<String> {
    if plan.report_only {
        return None;
    }
    if plan.safety == RuleSafety::Risky || plan.origin == OriginKind::Local {
        return Some(format!(
            "to apply, pass --confirm '{}' (typed exactly) or --interactive on a terminal",
            expected_confirmation(plan)
        ));
    }
    Some("to apply this built-in plan, pass --yes (or --confirm <exact target path>)".into())
}

pub fn verify_confirmation(
    plan: &InstancePlan,
    method: &ConfirmMethod,
) -> Result<&'static str, String> {
    if plan.status != Status::Eligible {
        return Err(format!(
            "plan is not eligible (status={} reason={})",
            plan.status.as_str(),
            plan.reason.map(|r| r.as_str()).unwrap_or("-")
        ));
    }
    if plan.report_only {
        return Err(format!(
            "report-only cleaner `{}` never executes ({})",
            plan.id,
            Reason::PolicyDenied.as_str()
        ));
    }
    match method {
        ConfirmMethod::YesFlag => {
            if plan.origin != OriginKind::Builtin {
                return Err("local rules cannot use --yes; use --confirm <exact-target-path> or --interactive typed confirmation".into());
            }
            if plan.safety == RuleSafety::Risky {
                return Err(format!(
                    "RISKY rule `{}` needs typed confirmation: --confirm '{}' or --interactive",
                    plan.id,
                    expected_confirmation(plan)
                ));
            }
            Ok("yes_flag")
        }
        ConfirmMethod::TypedPath(input) => {
            let want = expected_confirmation(plan);
            if input.trim().is_empty() || input != &want {
                return Err(if plan.confirm_token.is_some() {
                    "typed confirmation does not exactly match the required text".into()
                } else {
                    "typed confirmation does not exactly match the instance target path".into()
                });
            }
            Ok("typed_target")
        }
    }
}

fn exec_status_str(s: ExecStatus) -> &'static str {
    match s {
        ExecStatus::Completed => "completed",
        ExecStatus::PartiallyCompleted => "partially_completed",
        ExecStatus::Skipped => "skipped",
        ExecStatus::Failed => "failed",
    }
}

#[allow(clippy::too_many_arguments)]
fn audit_record(
    p: &InstancePlan,
    now: i64,
    decision: &str,
    outcome: &str,
    completed: u64,
    failed: u64,
    skipped: u64,
    error_count: usize,
) -> serde_json::Value {
    // Never includes file paths, file contents, usernames or tool stderr.
    json!({
        "t": now,
        "event": "cleaner_apply",
        "id": p.id,
        "revision": p.revision,
        "origin": p.origin.as_str(),
        "owner_uid": p.owner_uid,
        "category": p.category,
        "decision": decision,
        "outcome": outcome,
        "estimate": p.estimate.as_str(),
        "eligible_bytes": p.eligible_bytes(),
        "planned_files": p.eligible_files(),
        "completed": completed,
        "failed": failed,
        "skipped": skipped,
        "errors": error_count,
        "fingerprint": p.fingerprint,
        "auto": false,
    })
}

fn warning_lines(p: &InstancePlan) -> String {
    let mut s = format!(
        "rule {} rev {} ({}) safety={} auto_eligible=false\nsummary: {}\nrecovery: {}\n",
        p.id,
        p.revision,
        p.origin.as_str(),
        p.safety.as_str(),
        p.summary,
        p.recovery
    );
    if p.safety == RuleSafety::Risky || p.origin == OriginKind::Local {
        s.push_str("WARNING: review recovery and never-touch rules before confirming. Deleting cache data requires the documented application recovery procedure.\n");
    }
    s.push_str(&format!(
        "type this exact {} to confirm: {}\n",
        if p.confirm_token.is_some() {
            "text"
        } else {
            "target path"
        },
        expected_confirmation(p)
    ));
    s
}

pub fn confirmation_prompt_text(p: &InstancePlan) -> String {
    warning_lines(p)
}

#[allow(clippy::too_many_arguments)]
pub fn run_cleaner_apply(
    preview_plan: &InstancePlan,
    method: &ConfirmMethod,
    collect_fresh: &mut dyn FnMut() -> Vec<InstancePlan>,
    brake_path: &Path,
    collect_proc: &mut dyn FnMut() -> Result<super::activity::ProcessTable, String>,
    apply_one: &mut dyn FnMut(&crate::cleanup::Item) -> anyhow::Result<()>,
    native_recheck: &mut dyn FnMut(&InstancePlan) -> bool,
    now: i64,
    audit: &mut dyn FnMut(serde_json::Value),
) -> Result<ExecuteReport, String> {
    let decision = match verify_confirmation(preview_plan, method) {
        Ok(d) => d,
        Err(e) => {
            audit(audit_record(
                preview_plan,
                now,
                "refused",
                "refused",
                0,
                0,
                0,
                1,
            ));
            return Err(e);
        }
    };

    // The cleaner lock is held from before the fresh snapshot to the last
    // unlink, so no other dux run can change what was just re-planned.
    let _guard = match preview::exec_guard() {
        Ok(g) => g,
        Err(e) => {
            audit(audit_record(
                preview_plan,
                now,
                decision,
                "refused",
                0,
                0,
                0,
                1,
            ));
            return Err(format!("{e} ({})", Reason::LockHeld.as_str()));
        }
    };
    let fresh_plans = collect_fresh();
    let matches: Vec<usize> = fresh_plans
        .iter()
        .enumerate()
        .filter(|(_, q)| {
            q.id == preview_plan.id
                && q.owner_uid == preview_plan.owner_uid
                && q.target == preview_plan.target
        })
        .map(|(i, _)| i)
        .collect();
    if matches.len() != 1 {
        audit(audit_record(
            preview_plan,
            now,
            decision,
            "revoked",
            0,
            0,
            0,
            1,
        ));
        return Err(format!(
            "instance `{}` is no longer uniquely present on this host ({})",
            preview_plan.id,
            Reason::ScopeChanged.as_str()
        ));
    }
    let idx = matches[0];
    let fresh = &fresh_plans[idx];
    if fresh.fingerprint != preview_plan.fingerprint
        || fresh.revision != preview_plan.revision
        || preview_plan.fingerprint.is_empty()
    {
        audit(audit_record(
            preview_plan,
            now,
            decision,
            "revoked",
            0,
            0,
            0,
            1,
        ));
        return Err(format!(
            "cleaner definition/revision or policy fingerprint changed since preview ({})",
            Reason::ScopeChanged.as_str()
        ));
    }
    if let Err(e) = preview::select_with_choices(&fresh_plans, &[idx]) {
        audit(audit_record(
            preview_plan,
            now,
            decision,
            "refused",
            0,
            0,
            0,
            1,
        ));
        return Err(e);
    }
    // Consent covers exactly what was previewed: the fresh plan may only
    // select a subset of it, never a new or replaced file or package.
    let exec = match bind_to_preview(preview_plan, fresh) {
        Ok(p) => p,
        Err(e) => {
            audit(audit_record(
                preview_plan,
                now,
                decision,
                "revoked",
                0,
                0,
                0,
                1,
            ));
            return Err(e);
        }
    };

    let rep = if exec.native_program.is_some() {
        let mut recheck_wrap = || native_recheck(preview_plan);
        preview::execute_native_locked(&exec, true, brake_path, &mut recheck_wrap, apply_one)
    } else {
        preview::execute_files_locked(
            &exec,
            false, // local rules are manual-only and NEVER bulk
            true,
            now,
            brake_path,
            collect_proc,
            apply_one,
        )
    };
    audit(audit_record(
        &exec,
        now,
        decision,
        exec_status_str(rep.status),
        rep.completed,
        rep.failed,
        rep.skipped,
        rep.errors.len(),
    ));
    Ok(rep)
}

/// The plan to execute: the confirmed preview, narrowed to what the fresh
/// plan still selects. Refused (scope_changed) when the fresh plan selects
/// any file or package the preview did not show with the same identity
/// (path, device, inode, mtime, size; package name and version), or when
/// its policy (rating, action, retention, activity rules) differs.
pub fn bind_to_preview(
    preview: &InstancePlan,
    fresh: &InstancePlan,
) -> Result<InstancePlan, String> {
    let changed = |what: &str| {
        Err(format!(
            "{what} changed since the confirmed preview ({})",
            Reason::ScopeChanged.as_str()
        ))
    };
    if fresh.origin != preview.origin
        || fresh.safety != preview.safety
        || fresh.category != preview.category
        || fresh.report_only != preview.report_only
        || fresh.base_dir != preview.base_dir
        || fresh.activity != preview.activity
        || fresh.choice_group != preview.choice_group
        || fresh.confirm_token != preview.confirm_token
    {
        return changed("rule policy");
    }
    if fresh.native_program != preview.native_program || fresh.native_args != preview.native_args {
        return changed("the native command");
    }
    if fresh.min_age_days != preview.min_age_days
        || fresh.min_bytes != preview.min_bytes
        || fresh.series_keep != preview.series_keep
    {
        return changed("retention");
    }
    let mut exec = preview.clone();
    if preview.native_program.is_some() {
        let shown: HashSet<&(String, Option<String>)> = preview.packages.iter().collect();
        if fresh.packages.iter().any(|p| !shown.contains(p)) {
            return changed("the package set");
        }
        exec.packages = fresh.packages.clone();
        exec.native_items = fresh.native_items.min(preview.native_items);
        return Ok(exec);
    }
    let ident = |f: &FileItem| (f.path.clone(), f.dev, f.ino, f.mtime, f.size);
    let shown: HashSet<_> = preview
        .files
        .iter()
        .filter(|f| f.include)
        .map(ident)
        .collect();
    let now: HashSet<_> = fresh
        .files
        .iter()
        .filter(|f| f.include)
        .map(ident)
        .collect();
    if let Some(extra) = now.iter().find(|k| !shown.contains(*k)) {
        return Err(format!(
            "the fresh plan selects {} that the confirmed preview did not show ({})",
            extra.0.display(),
            Reason::ScopeChanged.as_str()
        ));
    }
    for f in exec.files.iter_mut() {
        if f.include && !now.contains(&ident(f)) {
            f.include = false;
            f.reason = Some(Reason::ScopeChanged);
        }
    }
    if !exec.files.iter().any(|f| f.include) {
        return changed("every selected file");
    }
    Ok(exec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::preview::FileItem;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    fn make_plan(target: &Path, origin: OriginKind, safety: RuleSafety, id: &str) -> InstancePlan {
        let mut p = InstancePlan::blank(id, origin, target.to_path_buf());
        p.base_dir = target.to_path_buf();
        p.safety = safety;
        p.status = Status::Eligible;
        p.reason = None;
        p.fingerprint = "abc123fingerprint".into();
        p.min_age_days = 1;
        p.files = vec![FileItem {
            path: target.join("f1"),
            allocated: 4096,
            dev: 1,
            ino: 101,
            mtime: 1_000_000_000,
            size: 100,
            uid: 0,
            age_days: 10,
            include: true,
            reason: None,
        }];
        p
    }

    #[test]
    fn confirmation_matrix_local_yes_refused_and_typed_exact_required() {
        let dir = Path::new("/tmp/local-cache-x");
        let local = make_plan(dir, OriginKind::Local, RuleSafety::Caution, "local.a");
        assert!(verify_confirmation(&local, &ConfirmMethod::YesFlag).is_err());
        assert!(verify_confirmation(&local, &ConfirmMethod::TypedPath("f1".into())).is_err());
        assert!(
            verify_confirmation(&local, &ConfirmMethod::TypedPath("/tmp/other".into())).is_err()
        );
        assert_eq!(
            verify_confirmation(
                &local,
                &ConfirmMethod::TypedPath(local.target.to_string_lossy().into_owned())
            )
            .unwrap(),
            "typed_target"
        );
        let builtin = make_plan(dir, OriginKind::Builtin, RuleSafety::Safe, "builtin.a");
        assert!(verify_confirmation(&builtin, &ConfirmMethod::YesFlag).is_ok());
        let mut ro = builtin.clone();
        ro.report_only = true;
        assert!(verify_confirmation(&ro, &ConfirmMethod::YesFlag).is_err());
        assert!(
            verify_confirmation(&ro, &ConfirmMethod::TypedPath(expected_confirmation(&ro)))
                .is_err()
        );
    }

    #[test]
    fn edited_rule_fingerprint_revokes_pending_selection() {
        let mut audit_vec = Vec::new();
        let tmp = std::env::temp_dir().join(format!("dux-apply-revoke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let fpath = tmp.join("f1");
        std::fs::write(&fpath, vec![b'x'; 100]).unwrap();
        let old_t = crate::util::now_secs() - 10 * 86_400;
        let cpath = std::ffi::CString::new(fpath.as_os_str().as_encoded_bytes()).unwrap();
        let ts = [
            libc::timespec {
                tv_sec: old_t as _,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: old_t as _,
                tv_nsec: 0,
            },
        ];
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), ts.as_ptr(), 0) },
            0
        );
        let mut p = make_plan(&tmp, OriginKind::Local, RuleSafety::Caution, "local.a");
        p.min_age_days = 1;
        {
            let mut f = FileItem {
                path: fpath.clone(),
                allocated: 4096,
                dev: 1,
                ino: 1,
                mtime: old_t,
                size: 100,
                uid: 0,
                age_days: 1000,
                include: true,
                reason: None,
            };
            if let Ok(md) = std::fs::symlink_metadata(&fpath) {
                f.dev = md.dev();
                f.ino = md.ino();
                f.mtime = md.mtime();
                f.allocated = md.blocks() * 512;
            }
            p.files = vec![f];
        }
        // Wrong mtime in fake helper: recompute from real file.
        let md = std::fs::symlink_metadata(&fpath).unwrap();
        p.files[0].dev = md.dev();
        p.files[0].ino = md.ino();
        p.files[0].mtime = md.mtime();
        p.files[0].size = md.len();
        p.files[0].allocated = md.blocks() * 512;

        // Edited definition in fresh snapshot -> different fingerprint -> refused, zero unlink.
        let mut fresh_edited = p.clone();
        fresh_edited.fingerprint = "different-hash".into();
        let calls = std::cell::Cell::new(0);
        let res = run_cleaner_apply(
            &p,
            &ConfirmMethod::TypedPath(expected_confirmation(&p)),
            &mut || vec![fresh_edited.clone()],
            &tmp.join("brake-none"),
            &mut || Ok(crate::cleaners::activity::ProcessTable::default()),
            &mut |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            &mut |_| true,
            crate::util::now_secs(),
            &mut |v| audit_vec.push(v),
        );
        assert!(res.is_err());
        assert_eq!(calls.get(), 0);
        assert_eq!(audit_vec[0]["outcome"], "revoked");

        // Matching fingerprint + matching identity -> executes and audits summary.
        audit_vec.clear();
        let res2 = run_cleaner_apply(
            &p,
            &ConfirmMethod::TypedPath(expected_confirmation(&p)),
            &mut || vec![p.clone()],
            &tmp.join("brake-none"),
            &mut || Ok(crate::cleaners::activity::ProcessTable::default()),
            &mut |it| {
                if let crate::cleanup::Action::RemoveFiles { paths } = &it.action {
                    for f in paths {
                        std::fs::remove_file(&f.path)?;
                    }
                }
                Ok(())
            },
            &mut |_| true,
            crate::util::now_secs(),
            &mut |v| audit_vec.push(v),
        )
        .unwrap();
        assert_eq!(res2.status, ExecStatus::Completed);
        assert!(!fpath.exists(), "file actually removed in temp dir");
        assert_eq!(audit_vec.len(), 1);
        assert_eq!(audit_vec[0]["event"], "cleaner_apply");
        assert_eq!(audit_vec[0]["outcome"], "completed");
        assert_eq!(audit_vec[0]["auto"], false);
        let _ = PathBuf::from("x");
        let s = audit_vec[0].to_string();
        assert!(
            !s.contains(&tmp.to_string_lossy().to_string()),
            "audit summary carries no target path"
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn cross_process_lock_contention_and_never_unlinked() {
        let d = std::env::temp_dir().join(format!("dux-xlock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let lp = d.join("dux-cleaner.lock");
        let a = preview::acquire_cross_process_lock_at(&lp).unwrap();
        let b = preview::acquire_cross_process_lock_at(&lp);
        assert!(
            b.is_err(),
            "second flock on same file must fail with contention"
        );
        drop(a);
        let c = preview::acquire_cross_process_lock_at(&lp).unwrap();
        assert!(lp.exists(), "lock released and file kept");
        assert!(lp.exists(), "lock file is never unlinked");
        drop(c);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn prompt_text_includes_recovery_and_target_for_typed_confirmation() {
        let p = make_plan(
            Path::new("/var/cache/myapp"),
            OriginKind::Local,
            RuleSafety::Risky,
            "local.x",
        );
        let txt = confirmation_prompt_text(&p);
        assert!(txt.contains("/var/cache/myapp"));
        assert!(txt.contains("recovery:"));
        assert!(txt.contains("WARNING"));
    }
}
