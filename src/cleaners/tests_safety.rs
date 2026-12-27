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
