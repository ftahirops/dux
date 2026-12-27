//! Regression tests for the 1.2.3 cleanup safety fixes: consent bound to the
//! previewed set, apply-time retention, mount crossing, local-rule activity
//! and filters, CI infrastructure files and approved-root limits. Every test
//! works in its own temp folder; nothing touches the host.

use super::activity::{ProcessRow, ProcessTable};
use super::apply::{self, ConfirmMethod};
use super::preview::{self, ExecStatus, FileItem, InstancePlan, Reason, Status};
use super::providers;
use super::registry;
use super::schema::{CleanerDef, OriginKind, RuleSafety};
use std::cell::{Cell, RefCell};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

struct Tmp(PathBuf);

impl Tmp {
    fn new(tag: &str) -> Tmp {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("dux-safe-{tag}-{}-{ns}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_at(path: &Path, mtime: i64, bytes: usize) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![b'x'; bytes]).unwrap();
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let ts = [libc::timespec {
        tv_sec: mtime as _,
        tv_nsec: 0,
    }; 2];
    // SAFETY: valid path and timespec array.
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
        0
    );
}

fn item_of(p: &Path, now: i64) -> FileItem {
    let m = std::fs::symlink_metadata(p).unwrap();
    FileItem {
        path: p.to_path_buf(),
        allocated: m.blocks() * 512,
        dev: m.dev(),
        ino: m.ino(),
        mtime: m.mtime(),
        size: m.len(),
        uid: m.uid(),
        age_days: preview::age_days(now, m.mtime()),
        include: true,
        reason: None,
    }
}

fn plan_with(target: &Path, files: Vec<FileItem>) -> InstancePlan {
    let mut p = InstancePlan::blank("local.app-cache", OriginKind::Local, target.to_path_buf());
    p.status = Status::Eligible;
    p.reason = None;
    p.fingerprint = "fp".into();
    p.min_age_days = 1;
    p.files = files;
    p
}

/// apply_one for tests: removes the planned files of a RemoveFiles item.
fn remover(calls: &Cell<u32>) -> impl FnMut(&crate::cleanup::Item) -> anyhow::Result<()> + '_ {
    move |it| {
        calls.set(calls.get() + 1);
        if let crate::cleanup::Action::RemoveFiles { paths } = &it.action {
            for f in paths {
                std::fs::remove_file(&f.path)?;
            }
        }
        Ok(())
    }
}

fn run(
    preview: &InstancePlan,
    fresh: InstancePlan,
    calls: &Cell<u32>,
    audits: &RefCell<Vec<serde_json::Value>>,
) -> Result<preview::ExecuteReport, String> {
    let brake = std::env::temp_dir().join("dux-safe-no-brake");
    apply::run_cleaner_apply(
        preview,
        &ConfirmMethod::TypedPath(apply::expected_confirmation(preview)),
        &mut || vec![fresh.clone()],
        &brake,
        &mut || Ok(ProcessTable::default()),
        &mut remover(calls),
        &mut |_| true,
        crate::util::now_secs(),
        &mut |v| audits.borrow_mut().push(v),
    )
}

#[test]
fn a_fresh_plan_with_a_new_file_is_refused_with_zero_callbacks() {
    let t = Tmp::new("arrival");
    let now = crate::util::now_secs();
    write_at(&t.0.join("old1.cache"), now - 20 * 86_400, 100);
    let shown = plan_with(&t.0, vec![item_of(&t.0.join("old1.cache"), now)]);
    // A second eligible old file shows up only in the refreshed plan.
    write_at(&t.0.join("old2.cache"), now - 20 * 86_400, 100);
    let mut fresh = shown.clone();
    fresh.files.push(item_of(&t.0.join("old2.cache"), now));
    let (calls, audits) = (Cell::new(0), RefCell::new(Vec::new()));
    let e = run(&shown, fresh, &calls, &audits).unwrap_err();
    assert!(e.contains(Reason::ScopeChanged.as_str()), "{e}");
    assert_eq!(calls.get(), 0);
    assert!(t.0.join("old1.cache").exists() && t.0.join("old2.cache").exists());
    assert_eq!(audits.borrow()[0]["outcome"], "revoked");
}

#[test]
fn a_same_name_replacement_between_preview_and_apply_is_refused() {
    let t = Tmp::new("replaced");
    let now = crate::util::now_secs();
    let f = t.0.join("old.cache");
    write_at(&f, now - 20 * 86_400, 100);
    let shown = plan_with(&t.0, vec![item_of(&f, now)]);
    // Replaced by another (still old, still idle) file under the same name:
    // written aside first, so it has its own inode, then renamed over it.
    write_at(&t.0.join("swap.tmp"), now - 20 * 86_400, 100);
    std::fs::rename(t.0.join("swap.tmp"), &f).unwrap();
    let fresh = plan_with(&t.0, vec![item_of(&f, now)]);
    let (calls, audits) = (Cell::new(0), RefCell::new(Vec::new()));
    assert!(run(&shown, fresh, &calls, &audits).is_err());
    assert_eq!(calls.get(), 0);
    assert!(f.exists());
}

#[test]
fn a_fresh_subset_runs_only_what_was_shown_and_still_selected() {
    let t = Tmp::new("subset");
    let now = crate::util::now_secs();
    let (a, b) = (t.0.join("a.cache"), t.0.join("b.cache"));
    write_at(&a, now - 20 * 86_400, 100);
    write_at(&b, now - 20 * 86_400, 100);
    let shown = plan_with(&t.0, vec![item_of(&a, now), item_of(&b, now)]);
    let mut fresh = shown.clone();
    fresh.files[1].include = false;
    fresh.files[1].reason = Some(Reason::Busy);
    let (calls, audits) = (Cell::new(0), RefCell::new(Vec::new()));
    let rep = run(&shown, fresh, &calls, &audits).unwrap();
    assert_eq!(rep.status, ExecStatus::Completed);
    assert_eq!(calls.get(), 1);
    assert!(!a.exists() && b.exists(), "b was dropped by the fresh plan");
    assert_eq!(audits.borrow().last().unwrap()["outcome"], "completed");
    // Nothing still selected at all: refused, not "completed".
    write_at(&a, now - 20 * 86_400, 100);
    let shown = plan_with(&t.0, vec![item_of(&a, now)]);
    let mut fresh = shown.clone();
    fresh.files[0].include = false;
    fresh.status = Status::Eligible;
    let calls = Cell::new(0);
    assert!(run(&shown, fresh, &calls, &audits).is_err());
    assert_eq!(calls.get(), 0);
}

#[test]
fn a_policy_change_since_preview_is_refused() {
    let t = Tmp::new("policy");
    let now = crate::util::now_secs();
    write_at(&t.0.join("a.cache"), now - 20 * 86_400, 100);
    let shown = plan_with(&t.0, vec![item_of(&t.0.join("a.cache"), now)]);
    let edits: [fn(&mut InstancePlan); 6] = [
        |p| p.safety = RuleSafety::Risky,
        |p| p.min_age_days = 0,
        |p| p.min_bytes = 1,
        |p| p.series_keep = 3,
        |p| p.native_args = vec!["x".into()],
        |p| p.activity.processes.push("other".into()),
    ];
    for edit in edits {
        let mut fresh = shown.clone();
        edit(&mut fresh);
        let (calls, audits) = (Cell::new(0), RefCell::new(Vec::new()));
        assert!(run(&shown, fresh, &calls, &audits).is_err());
        assert_eq!(calls.get(), 0);
    }
    assert!(t.0.join("a.cache").exists());
}

fn native_plan(pkgs: &[(&str, &str)]) -> InstancePlan {
    let mut p = InstancePlan::blank(
        "builtin.apt-autoclean",
        OriginKind::Builtin,
        PathBuf::from("/var/cache/apt/archives"),
    );
    p.status = Status::Eligible;
    p.reason = None;
    p.fingerprint = "fp".into();
    p.native_program = Some("apt-get".into());
    p.native_args = vec!["autoclean".into()];
    p.native_items = pkgs.len() as u64;
    p.native_bytes = Some(1);
    p.packages = pkgs
        .iter()
        .map(|(n, v)| (n.to_string(), Some(v.to_string())))
        .collect();
    p
}

#[test]
fn a_package_set_may_only_shrink_between_preview_and_apply() {
    let brake = std::env::temp_dir().join("dux-safe-no-brake");
    let go = |shown: &InstancePlan, fresh: InstancePlan| {
        let calls = Cell::new(0);
        let rechecked = RefCell::new(Vec::new());
        let r = apply::run_cleaner_apply(
            shown,
            &ConfirmMethod::YesFlag,
            &mut || vec![fresh.clone()],
            &brake,
            &mut || Ok(ProcessTable::default()),
            &mut |_| {
                calls.set(calls.get() + 1);
                Ok(())
            },
            &mut |p| {
                rechecked.borrow_mut().push(p.packages.clone());
                true
            },
            1_800_000_000,
            &mut |_| {},
        );
        (r, calls.get(), rechecked.into_inner())
    };
    let shown = native_plan(&[("a", "1"), ("b", "1")]);
    // Broader: a package the preview never showed.
    let (r, calls, _) = go(&shown, native_plan(&[("a", "1"), ("b", "1"), ("c", "1")]));
    assert!(r.is_err() && calls == 0);
    // Replaced: same name, another version.
    let (r, calls, _) = go(&shown, native_plan(&[("a", "2")]));
    assert!(r.is_err() && calls == 0);
    // Narrower: runs, and the recheck compares against the preview's set.
    let (r, calls, rechecked) = go(&shown, native_plan(&[("a", "1")]));
    assert_eq!(r.unwrap().status, ExecStatus::Completed);
    assert_eq!(calls, 1);
    assert_eq!(rechecked, vec![shown.packages.clone()]);
}

#[test]
fn the_cleaner_lock_is_held_while_the_fresh_plan_is_collected() {
    let t = Tmp::new("lockorder");
    let now = crate::util::now_secs();
    write_at(&t.0.join("a.cache"), now - 20 * 86_400, 100);
    let shown = plan_with(&t.0, vec![item_of(&t.0.join("a.cache"), now)]);
    let held = Cell::new(None);
    let calls = Cell::new(0);
    let r = apply::run_cleaner_apply(
        &shown,
        &ConfirmMethod::TypedPath(apply::expected_confirmation(&shown)),
        &mut || {
            held.set(Some(
                preview::acquire_cross_process_lock_at(&preview::test_lock_path()).is_err(),
            ));
            vec![shown.clone()]
        },
        &t.0.join("no-brake"),
        &mut || Ok(ProcessTable::default()),
        &mut remover(&calls),
        &mut |_| true,
        now,
        &mut |_| {},
    );
    assert_eq!(
        held.get(),
        Some(true),
        "lock must be taken before the snapshot"
    );
    assert_eq!(r.unwrap().status, ExecStatus::Completed);
}

#[test]
fn apply_time_minimum_bytes_is_enforced_before_any_unlink() {
    let t = Tmp::new("minbytes");
    let now = crate::util::now_secs();
    let (a, b) = (t.0.join("a.cache"), t.0.join("b.cache"));
    write_at(&a, now - 20 * 86_400, 8192);
    write_at(&b, now - 20 * 86_400, 8192);
    let mut p = plan_with(&t.0, vec![item_of(&a, now), item_of(&b, now)]);
    p.min_bytes = p.files.iter().map(|f| f.allocated).sum();
    // b changes after the plan: what is left is below the rule minimum.
    write_at(&b, now - 20 * 86_400, 10);
    let calls = Cell::new(0);
    let rep = preview::execute_files(
        &p,
        false,
        true,
        now,
        &t.0.join("no-brake"),
        &mut || Ok(ProcessTable::default()),
        &mut remover(&calls),
    );
    assert_eq!(rep.status, ExecStatus::Skipped, "{rep:?}");
    assert_eq!(calls.get(), 0);
    assert!(a.exists(), "nothing removed below minimum_bytes");
    assert!(rep.errors[0].contains(Reason::Retained.as_str()));
}

#[test]
fn apply_time_newest_n_series_retention_is_enforced() {
    let t = Tmp::new("series");
    let now = crate::util::now_secs();
    let f = |n: u32| t.0.join(format!("backup-{n}.tar"));
    write_at(&f(1), now - 40 * 86_400, 100);
    write_at(&f(2), now - 35 * 86_400, 100);
    write_at(&f(3), now - 30 * 86_400, 100);
    let mut p = plan_with(&t.0, vec![item_of(&f(1), now), item_of(&f(2), now)]);
    p.series_keep = 1;
    // The newest of the series disappears: backup-2 is now the newest.
    std::fs::remove_file(f(3)).unwrap();
    let calls = Cell::new(0);
    let rep = preview::execute_files(
        &p,
        false,
        true,
        now,
        &t.0.join("no-brake"),
        &mut || Ok(ProcessTable::default()),
        &mut remover(&calls),
    );
    assert_eq!(calls.get(), 0, "{rep:?}");
    assert!(f(1).exists() && f(2).exists());
    // With the newest still there the older two may go.
    write_at(&f(3), now - 30 * 86_400, 100);
    let rep = preview::execute_files(
        &p,
        false,
        true,
        now,
        &t.0.join("no-brake"),
        &mut || Ok(ProcessTable::default()),
        &mut remover(&calls),
    );
    assert_eq!(rep.status, ExecStatus::Completed, "{rep:?}");
    assert!(!f(1).exists() && !f(2).exists() && f(3).exists());
}

/// A tmpfs mounted inside a temp folder, unmounted on drop (root only).
struct TmpMount(PathBuf);

impl TmpMount {
    fn new(at: &Path) -> Option<TmpMount> {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return None;
        }
        std::fs::create_dir_all(at).unwrap();
        let ok = std::process::Command::new("mount")
            .args(["-t", "tmpfs", "-o", "size=1m", "dux-test"])
            .arg(at)
            .status()
            .is_ok_and(|s| s.success());
        ok.then(|| TmpMount(at.to_path_buf()))
    }
}

impl Drop for TmpMount {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount").arg(&self.0).status();
    }
}

#[test]
fn enumeration_never_crosses_into_a_filesystem_mounted_inside_the_cache() {
    let t = Tmp::new("mount");
    let now = crate::util::now_secs();
    let cache = t.0.join("cache");
    write_at(&cache.join("own.crate"), now - 40 * 86_400, 100);
    let Some(m) = TmpMount::new(&cache.join("mnt")) else {
        eprintln!("skipped: needs root and tmpfs");
        return;
    };
    write_at(&m.0.join("other-disk.crate"), now - 40 * 86_400, 100);
    std::fs::create_dir_all(m.0.join("deeper")).unwrap();
    write_at(&m.0.join("deeper/x.crate"), now - 40 * 86_400, 100);
    let walk = registry::enumerate_walk(&cache, 1, now, &[], 5, &[], false, false, false, 0, true);
    let paths: Vec<&Path> = walk.files.iter().map(|f| f.path.as_path()).collect();
    assert_eq!(paths, vec![cache.join("own.crate").as_path()], "{paths:?}");
    drop(m);
}

fn local_def(extra: &str) -> CleanerDef {
    let text = format!(
        r#"
schema = 1
id = "local.app-cache"
revision = 1
name = "App cache"
category = "tool_caches"
provider = "aged_cache_files"
safety = "caution"
summary = "App cache"
recovery = "Rebuilds"
[detect]
scope = "approved_cache"
root_id = "app-cache"
relative_path = "cache"
requires_tools = []
[retention]
minimum_age_days = 7
minimum_bytes = 0
{extra}"#
    );
    super::validate::validate_str(&text, OriginKind::Local).unwrap()
}

#[test]
fn a_local_rule_process_match_sees_processes_of_any_user() {
    let t = Tmp::new("localproc");
    let now = crate::util::now_secs();
    write_at(&t.0.join("cache/old.cache"), now - 20 * 86_400, 4096);
    let def =
        local_def("[activity]\nprocesses = [\"myapp\"]\nlock_files = []\nscope = \"owner\"\n");
    let roots = vec![super::local::ApprovedRoot {
        id: "app-cache".into(),
        path: t.0.clone(),
    }];
    let idle = registry::plan_local_provider(&def, &roots, &ProcessTable::default(), now);
    assert_eq!(idle.status, Status::Eligible, "{:?}", idle.reason);
    // `myapp` runs as an ordinary user (uid 1000), not root.
    let table = ProcessTable {
        rows: vec![ProcessRow::test_row(4242, 1000, "myapp")],
        ..Default::default()
    };
    let busy = registry::plan_local_provider(&def, &roots, &table, now);
    assert_eq!(busy.status, Status::Blocked);
    assert_eq!(busy.reason, Some(Reason::Busy));
}

#[test]
fn local_rules_never_select_credentials_never_listed_or_infra_files() {
    let t = Tmp::new("localfilter");
    let now = crate::util::now_secs();
    let old = now - 20 * 86_400;
    let c = t.0.join("cache");
    for n in [
        "old.cache",
        ".env",
        "credentials.json",
        "server.key",
        "vault.kdbx",
        "prod.tfvars",
        "group_vars/all.yml",
    ] {
        write_at(&c.join(n), old, 4096);
    }
    let roots = vec![super::local::ApprovedRoot {
        id: "app-cache".into(),
        path: t.0.clone(),
    }];
    let p = registry::plan_local_provider(&local_def(""), &roots, &ProcessTable::default(), now);
    let picked: Vec<PathBuf> = p
        .files
        .iter()
        .filter(|f| f.include)
        .map(|f| f.path.clone())
        .collect();
    assert_eq!(picked, vec![c.join("old.cache")], "{picked:?}");
}

#[test]
fn approved_roots_never_name_system_top_level_or_never_listed_folders() {
    for bad in [
        "r=/usr",
        "r=/usr/local/cache",
        "r=/home",
        "r=/var/log",
        "r=/var/lib/docker/tmp",
        "r=/etc/app",
        "r=/srv",
        "r=/home/alice/.config/app",
    ] {
        assert!(super::local::parse_root_entry(bad).is_err(), "{bad}");
    }
    assert!(super::local::parse_root_entry("r=/srv/app/cache").is_ok());
    assert!(super::local::parse_root_entry("r=/home/alice/app-cache").is_ok());
}

#[test]
fn a_ci_workspace_never_offers_infrastructure_state_or_secrets() {
    let t = Tmp::new("ci-infra");
    let now = crate::util::now_secs();
    let old = now - 30 * 86_400;
    let ws = t.0.join("workspace");
    let job = ws.join("deploy-job");
    for n in [
        "build/out.bin",
        "infra/prod.tfvars",
        "infra/terraform.tfstate",
        "ansible/group_vars/all.yml",
        "ansible/secrets.vault",
        "ansible/inventories/prod/hosts",
    ] {
        write_at(&job.join(n), old, 4096);
    }
    let mut d = registry::builtin_defs()
        .unwrap()
        .into_iter()
        .find(|d| d.provider == "ci_jenkins")
        .unwrap();
    d.retention.minimum_bytes = 1;
    let plans = providers::plan_ci_workspaces(&d, &[ws], &ProcessTable::default(), now);
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].status, Status::Eligible, "{:?}", plans[0].reason);
    let picked: Vec<PathBuf> = plans[0]
        .files
        .iter()
        .filter(|f| f.include)
        .map(|f| f.path.clone())
        .collect();
    assert_eq!(picked, vec![job.join("build/out.bin")], "{picked:?}");
}

#[test]
fn native_execution_refuses_local_unconfigured_braked_or_unrechecked_plans() {
    let t = Tmp::new("native");
    let brake = t.0.join("brake");
    let calls = Cell::new(0);
    let mut apply_one = |_: &crate::cleanup::Item| -> anyhow::Result<()> {
        calls.set(calls.get() + 1);
        Ok(())
    };
    let ok = native_plan(&[("a", "1")]);
    let mut local = ok.clone();
    local.origin = OriginKind::Local;
    let mut no_prog = ok.clone();
    no_prog.native_program = None;
    for (p, confirmed) in [(&ok, false), (&local, true), (&no_prog, true)] {
        let r = preview::execute_native(p, confirmed, &brake, &mut || true, &mut apply_one);
        assert_eq!(r.status, ExecStatus::Skipped);
    }
    let r = preview::execute_native(&ok, true, &brake, &mut || false, &mut apply_one);
    assert!(r.errors[0].contains("parity"));
    std::fs::write(&brake, b"").unwrap();
    let r = preview::execute_native(&ok, true, &brake, &mut || true, &mut apply_one);
    assert_eq!(r.status, ExecStatus::Skipped);
    assert_eq!(calls.get(), 0);
    std::fs::remove_file(&brake).unwrap();
    let mut failing = |_: &crate::cleanup::Item| -> anyhow::Result<()> { anyhow::bail!("boom") };
    let r = preview::execute_native(&ok, true, &brake, &mut || true, &mut failing);
    assert_eq!((r.status, r.failed), (ExecStatus::Failed, 1));
}

#[test]
fn the_executor_refuses_every_ineligible_shape_without_callbacks() {
    let t = Tmp::new("shapes");
    let now = crate::util::now_secs();
    write_at(&t.0.join("a.cache"), now - 20 * 86_400, 100);
    let ok = plan_with(&t.0, vec![item_of(&t.0.join("a.cache"), now)]);
    let calls = Cell::new(0);
    let brake = t.0.join("brake");
    let mut report_only = ok.clone();
    report_only.report_only = true;
    let mut blocked = ok.clone();
    blocked.status = Status::Blocked;
    blocked.reason = Some(Reason::Busy);
    let mut empty = ok.clone();
    empty.files[0].include = false;
    for p in [&report_only, &blocked, &empty] {
        let r = preview::execute_files(
            p,
            false,
            true,
            now,
            &brake,
            &mut || Ok(ProcessTable::default()),
            &mut remover(&calls),
        );
        assert_eq!(r.status, ExecStatus::Skipped, "{r:?}");
    }
    // A failed /proc observation stops before anything is removed.
    let r = preview::execute_files(
        &ok,
        false,
        true,
        now,
        &brake,
        &mut || Err("no /proc".into()),
        &mut remover(&calls),
    );
    assert!(r.errors[0].contains("process observation"));
    // The brake stops it too.
    std::fs::write(&brake, b"").unwrap();
    let r = preview::execute_files(
        &ok,
        false,
        true,
        now,
        &brake,
        &mut || Ok(ProcessTable::default()),
        &mut remover(&calls),
    );
    assert!(r.errors[0].contains("brake"));
    std::fs::remove_file(&brake).unwrap();
    // Too young now (min age raised): identity check stops it.
    let mut young = ok.clone();
    young.min_age_days = 365;
    let r = preview::execute_files(
        &young,
        false,
        true,
        now,
        &brake,
        &mut || Ok(ProcessTable::default()),
        &mut remover(&calls),
    );
    assert!(r.errors[0].contains(Reason::ScopeChanged.as_str()));
    assert_eq!(calls.get(), 0);
    // A failing apply_one is counted as failed.
    let mut failing = |_: &crate::cleanup::Item| -> anyhow::Result<()> { anyhow::bail!("no") };
    let r = preview::execute_files(
        &ok,
        false,
        true,
        now,
        &brake,
        &mut || Ok(ProcessTable::default()),
        &mut failing,
    );
    assert_eq!((r.status, r.failed), (ExecStatus::Failed, 1));
    assert!(t.0.join("a.cache").exists());
}

#[test]
fn explanations_metrics_and_reasons_render_every_state() {
    let mut p = native_plan(&[("a", "1")]);
    p.report_only = true;
    p.packages = (0..15)
        .map(|i| (format!("pkg{i}"), (i % 2 == 0).then(|| "1.0".to_string())))
        .collect();
    let txt = preview::cleaner_explanation_text(&p);
    assert!(txt.contains("REPORT-ONLY") && txt.contains("15 total") && txt.contains("3 more"));
    let j = p.to_explain_json(false, 0, 10);
    assert_eq!(j["packages"].as_array().unwrap().len(), 15);
    let mut weird = p.clone();
    weird.category = "not-a-category".into();
    weird.status = Status::Blocked;
    weird.reason = Some(Reason::LockHeld);
    let m = preview::prometheus_cleaner_metrics(&[p.clone(), weird]);
    assert!(m.contains("category=\"other\",reason=\"lock_held\""));
    assert!(!m.contains("pkg1"), "no package names in labels");
    for (s, r) in [
        (Status::Disabled, Some(Reason::PolicyDenied)),
        (Status::Invalid, Some(Reason::InvalidRule)),
        (Status::Blocked, Some(Reason::Retained)),
        (Status::Blocked, Some(Reason::Busy)),
        (Status::Blocked, Some(Reason::LockHeld)),
        (Status::Blocked, Some(Reason::Protected)),
        (Status::Blocked, Some(Reason::Conflict)),
        (Status::Blocked, Some(Reason::PolicyDenied)),
        (Status::Blocked, Some(Reason::VisibilityUnknown)),
        (Status::Blocked, Some(Reason::ScopeChanged)),
        (Status::Unavailable, Some(Reason::MissingTool)),
        (Status::Unavailable, Some(Reason::MissingMarker)),
        (Status::Eligible, None),
        (Status::Blocked, None),
    ] {
        assert!(!registry::reason_explanation(s, r).is_empty());
    }
}

#[test]
fn snapshots_without_cleaners_and_gitlab_build_dirs() {
    let local = super::local::LocalLoadOutcome {
        defs: vec![local_def("")],
        errors: vec!["bad file".into()],
        rejected: true,
    };
    let snap = registry::disabled_snapshot(local, Some("roots broken".into()));
    assert!(snap.plans.iter().all(|p| p.status == Status::Disabled));
    assert!(snap.plans.iter().any(|p| p.origin == OriginKind::Local));
    let rows = snap.summary_values();
    assert!(rows
        .iter()
        .any(|r| r["id"] == "local" && r["status"] == "invalid"));
    assert_eq!(snap.summary_document()["schema"], "dux.cleaners/1");
    let (ok, errs) = registry::validation_report(
        &registry::builtin_defs(),
        &snap.local,
        snap.roots_error.as_deref(),
    );
    assert!(!ok && errs.iter().any(|e| e.contains("roots broken")));

    let cfg = "[[runners]]\nbuilds_dir = \"/srv/builds\"\n[[runners]]\nbuilds_dir = \"relative\"\n[[runners]]\nname = \"x\"\n";
    assert_eq!(
        registry::gitlab_config_builds_dirs(cfg),
        vec![PathBuf::from("/srv/builds")]
    );
    assert!(registry::gitlab_config_builds_dirs("not toml [").is_empty());
}

fn builtin(provider: &str) -> CleanerDef {
    registry::builtin_defs()
        .unwrap()
        .into_iter()
        .find(|d| d.provider == provider)
        .unwrap()
}

#[test]
fn pacman_preview_matrix_is_report_only_and_fails_closed() {
    let t = Tmp::new("pacman");
    let now = crate::util::now_secs();
    let d = builtin("pacman_cache_preview");
    let f = |n: &str| t.0.join(n);
    for v in 1..=3 {
        write_at(
            &f(&format!("a-{v}-1-any.pkg.tar.zst")),
            now - 90 * 86_400,
            4096,
        );
    }
    let files = providers::top_level_package_files(&t.0);
    assert_eq!(files.len(), 3);
    let idle = ProcessTable::default();
    let plan =
        |cands: Result<Vec<PathBuf>, String>, tool: bool, busy: bool, table: &ProcessTable| {
            providers::plan_pacman_cache_with(&d, table, &t.0, &files, cands, tool, busy, now)
        };
    let one = vec![f("a-1-1-any.pkg.tar.zst")];
    let p = plan(Ok(one.clone()), true, false, &idle);
    assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
    assert!(p.report_only && p.native_program.is_none());
    assert_eq!(p.native_items, 1);
    assert_eq!(p.packages.len(), 1);
    type Case = (Result<Vec<PathBuf>, String>, bool, bool, Status, Reason);
    let cases: Vec<Case> = vec![
        (
            Ok(one.clone()),
            false,
            false,
            Status::Unavailable,
            Reason::MissingTool,
        ),
        (
            Err("db lock held".into()),
            true,
            false,
            Status::Blocked,
            Reason::LockHeld,
        ),
        (
            Err("exit 1\u{7}".into()),
            true,
            false,
            Status::Blocked,
            Reason::VisibilityUnknown,
        ),
        (Ok(vec![]), true, false, Status::Blocked, Reason::Retained),
        (
            Ok(vec![f("a-1-1-any.pkg.tar.zst"), f("a-2-1-any.pkg.tar.zst")]),
            true,
            false,
            Status::Blocked,
            Reason::PolicyDenied,
        ),
        (
            Ok(one.clone()),
            true,
            true,
            Status::Blocked,
            Reason::LockHeld,
        ),
    ];
    for (c, tool, busy, s, r) in cases {
        let p = plan(c, tool, busy, &idle);
        assert_eq!((p.status, p.reason), (s, Some(r)));
    }
    let busy = ProcessTable {
        rows: vec![ProcessRow::test_row(1, 0, "pacman")],
        ..Default::default()
    };
    let p = plan(Ok(one.clone()), true, false, &busy);
    assert_eq!((p.status, p.reason), (Status::Blocked, Some(Reason::Busy)));
    let partial = ProcessTable {
        partial_any: true,
        ..Default::default()
    };
    let p = plan(Ok(one), true, false, &partial);
    assert_eq!(p.reason, Some(Reason::VisibilityUnknown));
}

#[test]
fn rpm_and_apt_list_previews_cover_lock_size_and_activity_states() {
    let t = Tmp::new("rpmlists");
    let now = crate::util::now_secs();
    let old = now - 90 * 86_400;
    let idle = ProcessTable::default();
    // DNF cache folder.
    let mut dnf = builtin("dnf_cache_preview");
    dnf.retention.minimum_bytes = 1;
    let cache = t.0.join("dnf");
    write_at(&cache.join("repo/packages/a.rpm"), old, 4096);
    let p = providers::plan_dnf_cache_dir_with(&dnf, &idle, &cache, now, true);
    assert_eq!(p.reason, Some(Reason::LockHeld));
    let p = providers::plan_dnf_cache_dir_with(&dnf, &idle, &cache, now, false);
    assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
    let partial = ProcessTable {
        partial_any: true,
        ..Default::default()
    };
    let p = providers::plan_dnf_cache_dir_with(&dnf, &partial, &cache, now, false);
    assert_eq!(p.reason, Some(Reason::VisibilityUnknown));
    let busy = ProcessTable {
        rows: vec![ProcessRow::test_row(1, 0, "dnf")],
        ..Default::default()
    };
    let p = providers::plan_dnf_cache_dir_with(&dnf, &busy, &cache, now, false);
    assert_eq!(p.reason, Some(Reason::Busy));
    let empty = t.0.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let p = providers::plan_dnf_cache_dir_with(&dnf, &idle, &empty, now, false);
    assert_eq!(p.reason, Some(Reason::Retained));

    // DNF obsoletes.
    let dob = builtin("dnf_obsolete_preview");
    let pk = |n: &str| super::pkg::PackageChange {
        name: n.into(),
        version: Some("1".into()),
    };
    let sizes: std::collections::BTreeMap<String, u64> =
        [("leaf.noarch".to_string(), 10u64)].into();
    let none = Default::default();
    let p = providers::plan_dnf_obsolete_with(
        &dob,
        &idle,
        Err("rpmdb lock".into()),
        &sizes,
        &none,
        false,
    );
    assert_eq!(p.reason, Some(Reason::LockHeld));
    let p = providers::plan_dnf_obsolete_with(&dob, &idle, Err("x".into()), &sizes, &none, false);
    assert_eq!(p.reason, Some(Reason::VisibilityUnknown));
    let p = providers::plan_dnf_obsolete_with(&dob, &idle, Ok(vec![]), &sizes, &none, false);
    assert_eq!(p.reason, Some(Reason::Retained));
    let p = providers::plan_dnf_obsolete_with(
        &dob,
        &idle,
        Ok(vec![pk("leaf.noarch")]),
        &sizes,
        &none,
        true,
    );
    assert_eq!(p.reason, Some(Reason::LockHeld));
    let p = providers::plan_dnf_obsolete_with(
        &dob,
        &idle,
        Ok(vec![pk("glibc.x86_64")]),
        &sizes,
        &none,
        false,
    );
    assert_eq!(p.reason, Some(Reason::PolicyDenied));
    let p = providers::plan_dnf_obsolete_with(
        &dob,
        &idle,
        Ok(vec![pk("nosize.noarch")]),
        &sizes,
        &none,
        false,
    );
    assert_eq!(p.reason, Some(Reason::VisibilityUnknown));
    let p = providers::plan_dnf_obsolete_with(
        &dob,
        &idle,
        Ok(vec![pk("leaf.noarch")]),
        &sizes,
        &none,
        false,
    );
    assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);

    // Zypper archives.
    let mut zy = builtin("zypper_cache_preview");
    zy.retention.minimum_bytes = 1;
    let zroot = t.0.join("zypp");
    write_at(&zroot.join("repo/x.rpm"), old, 4096);
    let p = providers::plan_zypper_cache_with(&zy, &idle, &zroot, now, true);
    assert_eq!(p.reason, Some(Reason::LockHeld));
    let p = providers::plan_zypper_cache_with(&zy, &idle, &zroot, now, false);
    assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
    let p = providers::plan_zypper_cache_with(&zy, &idle, &empty, now, false);
    assert_eq!(p.reason, Some(Reason::Retained));
    assert!(!providers::verify_archive_only_scope(
        &zroot,
        &[item_of(&zroot.join("repo/x.rpm"), now)].map(|mut f| {
            f.path = t.0.join("elsewhere.rpm");
            f
        })
    ));

    // APT lists.
    let mut al = builtin("apt_lists_preview");
    al.retention.minimum_bytes = 1;
    let lists = t.0.join("lists");
    write_at(&lists.join("deb_dists_main_Packages"), old, 4096);
    let p = providers::plan_apt_lists_with(&al, &idle, &lists, now, true);
    assert_eq!(p.reason, Some(Reason::LockHeld));
    let p = providers::plan_apt_lists_with(&al, &idle, &empty, now, false);
    assert_eq!(p.reason, Some(Reason::Retained));
}

#[test]
fn the_list_text_shows_every_section_with_and_without_colour() {
    let t = Tmp::new("listtext");
    let now = crate::util::now_secs();
    write_at(&t.0.join("a.cache"), now - 20 * 86_400, 100);
    let local = plan_with(&t.0, vec![item_of(&t.0.join("a.cache"), now)]);
    let mut builtin_ok = local.clone();
    builtin_ok.origin = OriginKind::Builtin;
    builtin_ok.id = "builtin.x".into();
    let mut ro = builtin_ok.clone();
    ro.id = "builtin.ro".into();
    ro.report_only = true;
    let mut blocked = builtin_ok.clone();
    blocked.id = "builtin.blocked".into();
    blocked.status = Status::Blocked;
    blocked.reason = Some(Reason::Busy);
    let mut disabled = blocked.clone();
    disabled.id = "builtin.disabled".into();
    disabled.status = Status::Disabled;
    disabled.reason = Some(Reason::PolicyDenied);
    let mut invalid = blocked.clone();
    invalid.id = "local.invalid".into();
    invalid.status = Status::Invalid;
    invalid.reason = Some(Reason::InvalidRule);
    let mut unavailable = blocked.clone();
    unavailable.id = "builtin.gone".into();
    unavailable.status = Status::Unavailable;
    unavailable.reason = Some(Reason::MissingTool);
    let snap = registry::SnapshotOut {
        plans: vec![
            local,
            builtin_ok,
            ro,
            blocked,
            disabled,
            invalid,
            unavailable,
        ],
        local: super::local::LocalLoadOutcome {
            defs: Vec::new(),
            errors: vec!["10-x.toml: bad \u{1b}[31m".into()],
            rejected: true,
        },
        roots_error: None,
    };
    let plain = crate::util::Colors {
        bold: "",
        dim: "",
        red: "",
        yellow: "",
        green: "",
        blue: "",
        cyan: "",
        reset: "",
    };
    let colour = crate::util::Colors {
        bold: "<b>",
        dim: "<d>",
        red: "<r>",
        yellow: "<y>",
        green: "<g>",
        blue: "<bl>",
        cyan: "<c>",
        reset: "</>",
    };
    for c in [&plain, &colour] {
        for all in [false, true] {
            let txt = registry::format_list_text(&snap, all, c);
            for want in [
                "READY",
                "BLOCKED",
                "REPORT-ONLY",
                "typed confirm",
                "DISABLED",
                "INVALID",
            ] {
                assert!(txt.contains(want), "{want} missing in:\n{txt}");
            }
            assert!(!txt.contains('\u{1b}'), "control characters are escaped");
        }
    }
    let empty = registry::SnapshotOut {
        plans: Vec::new(),
        local: Default::default(),
        roots_error: None,
    };
    let txt = registry::format_list_text(&empty, false, &plain);
    assert!(txt.contains("none eligible") && txt.contains("nothing blocked"));
}

#[test]
fn approved_roots_are_real_private_folders_named_in_the_config() {
    let t = Tmp::new("roots");
    let real = t.0.join("cache");
    std::fs::create_dir_all(&real).unwrap();
    let uid = unsafe { libc::geteuid() };
    assert!(super::local::validate_root_fs(&real, uid).is_ok());
    assert!(super::local::validate_root_fs(&t.0.join("absent"), uid).is_err());
    std::fs::write(t.0.join("file"), b"").unwrap();
    assert!(super::local::validate_root_fs(&t.0.join("file"), uid).is_err());
    std::os::unix::fs::symlink(&real, t.0.join("link")).unwrap();
    assert!(super::local::validate_root_fs(&t.0.join("link"), uid).is_err());
    std::fs::create_dir_all(real.join("sub")).unwrap();
    std::os::unix::fs::symlink(&real, t.0.join("via")).unwrap();
    assert!(
        super::local::validate_root_fs(&t.0.join("via/sub"), uid).is_err(),
        "a symlink on the way"
    );
    assert!(
        super::local::validate_root_fs(&real, uid + 1).is_err(),
        "owner"
    );
    // Config file: missing is no roots; bad TOML and bad shapes are errors.
    let cfg = t.0.join("dux.toml");
    assert!(super::local::load_approved_roots(&cfg).unwrap().is_empty());
    std::fs::write(&cfg, "[cleaners\n").unwrap();
    assert!(super::local::load_approved_roots(&cfg).is_err());
    assert!(
        super::local::load_approved_roots(&t.0).is_err(),
        "unreadable"
    );
    let v: toml::Value = toml::from_str("roots = \"x\"\nbad = [1]\n").unwrap();
    assert!(super::local::load_roots_value(v.get("roots"), uid).is_err());
    assert!(super::local::load_roots_value(v.get("bad"), uid).is_err());
    assert!(super::local::load_roots_value(None, uid)
        .unwrap()
        .is_empty());
    // A local rules folder whose parent is writable by others is refused.
    let parent = t.0.join("open");
    std::fs::create_dir_all(parent.join("cleaners.d")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
    let opts = super::local::LocalLoadOpts {
        expect_uid: uid,
        ..Default::default()
    };
    let r = super::local::load_local_rules(&parent.join("cleaners.d"), &[], &opts);
    assert!(r.rejected);
    // A file where the folder should be is refused too.
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(parent.join("notdir"), b"").unwrap();
    assert!(super::local::load_local_rules(&parent.join("notdir"), &[], &opts).rejected);
}
