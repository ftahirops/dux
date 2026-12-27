//! Gated legacy catalog ID migration (C06, C11, T17).
//! New and legacy versions NEVER emit together for one rule ID. Only IDs on
//! the reviewed allowlist can migrate, and only via explicit `[cleaners] migrate`
//! opt-in in `dux.toml`. Native-tool rules (`npm cache clean`, `pip cache purge`)
//! stay on bespoke legacy providers per the C01 cut line.

use super::preview::{InstancePlan, Status};
use super::schema::RuleSafety;
use crate::cleanup::{Action, Item, PlannedFile, Provenance};
use crate::fix::{Safety, Suggestion};
use std::path::Path;

/// Cleaner IDs whose shadow parity and containment have been reviewed for
/// optional legacy `dux fix` replacement.
pub const REVIEWED_MIGRATIONS: [&str; 1] = ["builtin.cargo-downloads"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanerFlags {
    pub enabled: bool,
    pub migrate: Vec<String>,
}

impl Default for CleanerFlags {
    fn default() -> Self {
        Self {
            enabled: true,
            migrate: Vec::new(),
        }
    }
}

pub fn parse_flags_str(text: &str) -> CleanerFlags {
    let Ok(t) = toml::from_str::<toml::Table>(text) else {
        // Unparseable config fails closed for new cleaner execution/migration.
        return CleanerFlags {
            enabled: false,
            migrate: Vec::new(),
        };
    };
    let Some(sec) = t.get("cleaners").and_then(|c| c.as_table()) else {
        return CleanerFlags::default();
    };
    let enabled = match sec.get("enabled") {
        None => true,
        Some(v) => v.as_bool().unwrap_or(false),
    };
    let migrate = sec
        .get("migrate")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    CleanerFlags { enabled, migrate }
}

pub fn flags_from_config(path: &Path) -> CleanerFlags {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_flags_str(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CleanerFlags::default(),
        Err(_) => CleanerFlags {
            enabled: false,
            migrate: Vec::new(),
        },
    }
}

/// Filter requested migration IDs to the reviewed allowlist. When `enabled`
/// is false (rollback switch), returns no migrations so legacy rules are
/// restored cleanly.
pub fn reviewed_migrations(requested: &[String], enabled: bool) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    let mut v: Vec<String> = requested
        .iter()
        .filter(|id| REVIEWED_MIGRATIONS.contains(&id.as_str()))
        .cloned()
        .collect();
    v.sort();
    v.dedup();
    v
}

fn legacy_safety(s: RuleSafety) -> Safety {
    match s {
        RuleSafety::Safe => Safety::Safe,
        RuleSafety::Caution => Safety::Caution,
        RuleSafety::Risky => Safety::Risky,
    }
}

/// Identify the legacy whole-tree `cargo download cache` suggestion that
/// `builtin.cargo-downloads` replaces.
pub fn is_legacy_cargo_suggestion(x: &Suggestion) -> bool {
    if x.category != Some(crate::catalog::TOOL_CACHES)
        || !x.why.starts_with("cargo download cache:")
    {
        return false;
    }
    let Some(item) = &x.item else {
        return false;
    };
    let path = match &item.action {
        Action::RemoveTree { path } | Action::Remove { path } => path,
        _ => return false,
    };
    crate::catalog::is_legacy_cargo_download_cache(&path.to_string_lossy())
}

/// Adapt an eligible selective file plan into one legacy `fix::Suggestion`
/// carrying `Action::RemoveFiles` (exact selected files only — never the
/// whole folder). Always `Unprovenanced` so auto cleanup can never pick it.
pub fn plan_to_suggestion(p: &InstancePlan) -> Option<Suggestion> {
    if p.report_only || p.status != Status::Eligible || p.native_program.is_some() {
        return None;
    }
    // Each file keeps the identity it was planned with: `cleanup::apply`
    // refuses a file replaced or changed since (same name, other inode, size
    // or mtime). Never-listed places are dropped here because migration runs
    // after the legacy never filter.
    // An unknown estimate never migrates (fail closed).
    p.eligible_bytes()?;
    let kept: Vec<&super::preview::FileItem> = p
        .files
        .iter()
        .filter(|f| f.include && !crate::catalog::never(&f.path.to_string_lossy()))
        .collect();
    if kept.is_empty() {
        return None;
    }
    let bytes = kept
        .iter()
        .try_fold(0u64, |acc, f| acc.checked_add(f.allocated))?;
    let mut paths: Vec<PlannedFile> = kept
        .iter()
        .map(|f| PlannedFile {
            path: f.path.clone(),
            dev: f.dev,
            ino: f.ino,
            mtime: f.mtime,
            size: f.size,
            single_link: true,
        })
        .collect();
    paths.sort_by(|a, b| a.path.as_os_str().cmp(b.path.as_os_str()));
    let item = Item {
        level: 4,
        what: format!("{} [{}]", p.summary, p.id),
        action: Action::RemoveFiles { paths },
        frees: bytes,
        provenance: Provenance::Unprovenanced,
    };
    // Never SAFE: a selective batch is picked by number only (never by
    // `safe`, `all`, --apply-safe or --apply-all), so it is at least CAUTION.
    let safety = legacy_safety(p.safety).max(Safety::Caution);
    Some(Suggestion {
        safety,
        title: item.what.clone(),
        why: format!(
            "{} (cleaner {} rev {}; manual only, never auto-applied)",
            p.summary, p.id, p.revision
        ),
        undo: p.recovery.clone(),
        frees: bytes,
        item: Some(item),
        manual: None,
        category: Some(crate::catalog::TOOL_CACHES),
    })
}

/// Replace legacy rules for migrated IDs with new cleaner suggestions.
/// Never emits both; if the new plan is blocked/unavailable/busy for an ID,
/// no legacy whole-tree fallback is emitted for that ID either (fail closed).
/// When `requested_ids` is empty or `enabled` is false (`migrate = []`), the
/// legacy vector is returned untouched (byte-for-byte legacy behavior).
pub fn apply_migration_to_fixes(
    legacy: Vec<Suggestion>,
    requested_ids: &[String],
    plans: &[InstancePlan],
) -> Vec<Suggestion> {
    let active = reviewed_migrations(requested_ids, true);
    if active.is_empty() {
        return legacy;
    }
    let mut out: Vec<Suggestion> = legacy
        .into_iter()
        .filter(|x| !is_legacy_cargo_suggestion(x))
        .collect();
    for id in &active {
        for p in plans.iter().filter(|p| p.id == *id) {
            if let Some(s) = plan_to_suggestion(p) {
                out.push(s);
            }
        }
    }
    out.sort_by(|a, b| a.safety.cmp(&b.safety).then(b.frees.cmp(&a.frees)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::preview::FileItem;
    use crate::cleaners::schema::OriginKind;
    use crate::cleanup::Item as CItem;
    use std::path::PathBuf;

    fn legacy_cargo() -> Suggestion {
        let p = "/home/alice/.cargo/registry/cache";
        let item = CItem {
            level: 4,
            what: format!("remove {p}"),
            action: Action::RemoveTree {
                path: PathBuf::from(p),
            },
            frees: 100 << 20,
            provenance: Provenance::Unprovenanced,
        };
        Suggestion {
            safety: Safety::Safe,
            title: item.what.clone(),
            why: "cargo download cache: downloaded again when needed.".into(),
            undo: "Downloaded again on the next build.".into(),
            frees: 100 << 20,
            item: Some(item),
            manual: None,
            category: Some(crate::catalog::TOOL_CACHES),
        }
    }

    fn new_plan(status: Status) -> InstancePlan {
        let mut p = InstancePlan::blank(
            "builtin.cargo-downloads",
            OriginKind::Builtin,
            PathBuf::from("/home/alice/.cargo/registry/cache"),
        );
        p.status = status;
        p.reason = if status == Status::Eligible {
            None
        } else {
            Some(super::super::preview::Reason::Busy)
        };
        p.fingerprint = "f".into();
        p.files = vec![
            FileItem {
                path: PathBuf::from("/home/alice/.cargo/registry/cache/old.crate"),
                allocated: 50 << 20,
                dev: 1,
                ino: 1,
                mtime: 1,
                size: 1,
                uid: 1000,
                age_days: 40,
                include: status == Status::Eligible,
                reason: None,
            },
            FileItem {
                path: PathBuf::from("/home/alice/.cargo/registry/cache/young.crate"),
                allocated: 50 << 20,
                dev: 1,
                ino: 2,
                mtime: 1,
                size: 1,
                uid: 1000,
                age_days: 1,
                include: false,
                reason: Some(super::super::preview::Reason::Retained),
            },
        ];
        p
    }

    #[test]
    fn never_emit_both_and_default_unchanged() {
        let legacy = vec![legacy_cargo()];
        // Default off: untouched.
        let off = apply_migration_to_fixes(legacy.clone(), &[], &[]);
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].title, legacy[0].title);
        assert!(matches!(
            off[0].item.as_ref().unwrap().action,
            Action::RemoveTree { .. }
        ));

        // Enabled + eligible plan: legacy removed, exactly one new selective suggestion.
        let on = apply_migration_to_fixes(
            legacy.clone(),
            &["builtin.cargo-downloads".to_string()],
            &[new_plan(Status::Eligible)],
        );
        assert_eq!(on.len(), 1);
        assert!(!on.iter().any(is_legacy_cargo_suggestion));
        match &on[0].item.as_ref().unwrap().action {
            Action::RemoveFiles { paths } => {
                assert_eq!(paths.len(), 1);
                assert!(paths[0].ends_with("old.crate"));
            }
            other => panic!("expected RemoveFiles, got {other:?}"),
        }
        assert_eq!(
            crate::auto::kind_of(on[0].item.as_ref().unwrap()),
            None,
            "migrated cleaner items are never auto-eligible"
        );
        assert_eq!(on[0].frees, 50 << 20);

        // Enabled + blocked/busy new plan: NO legacy fallback and NO new exec -> zero emitted.
        let blocked = apply_migration_to_fixes(
            legacy,
            &["builtin.cargo-downloads".to_string()],
            &[new_plan(Status::Blocked)],
        );
        assert!(
            blocked.is_empty(),
            "never fall back to unsafe legacy while new plan is busy/blocked"
        );
    }

    #[test]
    fn legacy_migration_flag_parse_is_bounded_submillisecond() {
        let text = "[cleaners]\nenabled = true\nmigrate = []\n";
        let start = std::time::Instant::now();
        for _ in 0..10_000 {
            let f = parse_flags_str(text);
            assert!(f.enabled);
            std::hint::black_box(f);
        }
        let total = start.elapsed();
        // Budget guard: average <100 us per parse vs legacy gather baseline of seconds.
        assert!(
            total.as_secs_f64() < 1.0,
            "10k flag parses took {total:?} (>100 us avg)"
        );
    }

    #[test]
    fn only_reviewed_ids_migrate_and_rollback_disables() {
        let req = vec![
            "builtin.npm-cache".to_string(),
            "builtin.cargo-downloads".to_string(),
        ];
        assert_eq!(
            reviewed_migrations(&req, true),
            vec!["builtin.cargo-downloads".to_string()]
        );
        assert!(reviewed_migrations(&req, false).is_empty());

        let f = parse_flags_str(
            "[cleaners]\nenabled = true\nmigrate = [\"builtin.cargo-downloads\", \"local.a,b\"]\n",
        );
        assert!(f.enabled && f.migrate.len() == 2);
        let bad = parse_flags_str("[cleaners\nnot toml");
        assert!(
            !bad.enabled && bad.migrate.is_empty(),
            "malformed config fails closed for cleaners"
        );
        let off = parse_flags_str(
            "[cleaners]\nenabled = false\nmigrate = [\"builtin.cargo-downloads\"]\n",
        );
        assert!(reviewed_migrations(&off.migrate, off.enabled).is_empty());
        // Rollback with enabled=false via apply helper is covered by reviewed_migrations.
    }

    #[test]
    fn a_migrated_plan_is_never_safe_and_carries_planned_identities() {
        let mut p = new_plan(Status::Eligible);
        p.safety = RuleSafety::Safe;
        p.files[0].dev = 7;
        p.files[0].ino = 70;
        p.files[0].mtime = 1234;
        p.files[0].size = 99;
        // A never-listed file that slipped into a plan is dropped.
        p.files.push(FileItem {
            path: PathBuf::from("/home/alice/.cargo/registry/cache/state.sqlite"),
            include: true,
            ino: 3,
            ..p.files[0].clone()
        });
        let s = plan_to_suggestion(&p).unwrap();
        assert_eq!(s.safety, Safety::Caution, "--apply-safe must never pick it");
        assert_eq!(s.frees, 50 << 20);
        match &s.item.as_ref().unwrap().action {
            Action::RemoveFiles { paths } => {
                assert_eq!(paths.len(), 1);
                assert_eq!(
                    (paths[0].dev, paths[0].ino, paths[0].mtime, paths[0].size),
                    (7, 70, 1234, 99)
                );
                assert!(paths[0].single_link);
            }
            other => panic!("{other:?}"),
        }
        let picked = crate::fix::choose("safe", std::slice::from_ref(&s)).unwrap();
        assert!(picked.is_empty(), "--apply-safe picks nothing");
        let picked = crate::fix::choose("all", std::slice::from_ref(&s)).unwrap();
        assert!(picked.is_empty(), "--apply-all picks nothing");
        assert_eq!(crate::fix::choose("1", &[s]).unwrap(), vec![0]);
        // RISKY stays RISKY.
        p.safety = RuleSafety::Risky;
        assert_eq!(plan_to_suggestion(&p).unwrap().safety, Safety::Risky);
        // Nothing left after the never filter: no suggestion.
        let mut only_never = new_plan(Status::Eligible);
        only_never.files.truncate(1);
        only_never.files[0].path = PathBuf::from("/var/lib/mysql/x.crate");
        assert!(plan_to_suggestion(&only_never).is_none());
        // An unknown size estimate never migrates.
        let mut unknown = new_plan(Status::Eligible);
        unknown.estimate = crate::cleaners::preview::Estimate::Unknown;
        assert!(plan_to_suggestion(&unknown).is_none());
        // Native and report-only plans never migrate.
        let mut native = new_plan(Status::Eligible);
        native.native_program = Some("cargo".into());
        assert!(plan_to_suggestion(&native).is_none());
    }

    #[test]
    fn flags_parse_fail_closed_and_legacy_shape_is_recognised() {
        let bad = parse_flags_str("not [ toml");
        assert!(!bad.enabled && bad.migrate.is_empty());
        assert_eq!(parse_flags_str("x = 1\n"), CleanerFlags::default());
        let f = parse_flags_str("[cleaners]\nenabled = \"yes\"\nmigrate = [\"a\", 3]\n");
        assert!(!f.enabled, "a non-bool enabled fails closed");
        assert_eq!(f.migrate, vec!["a".to_string()]);
        let d = std::env::temp_dir().join(format!("dux-migrate-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(
            flags_from_config(&d.join("absent.toml")),
            CleanerFlags::default()
        );
        assert!(
            !flags_from_config(&d).enabled,
            "unreadable config fails closed"
        );
        std::fs::write(
            d.join("dux.toml"),
            "[cleaners]\nmigrate = [\"builtin.cargo-downloads\"]\n",
        )
        .unwrap();
        assert_eq!(
            flags_from_config(&d.join("dux.toml")).migrate,
            vec!["builtin.cargo-downloads".to_string()]
        );
        std::fs::remove_dir_all(&d).unwrap();
        let mut other = legacy_cargo();
        other.category = Some(crate::catalog::LEFTOVERS);
        assert!(!is_legacy_cargo_suggestion(&other));
        let mut no_item = legacy_cargo();
        no_item.item = None;
        assert!(!is_legacy_cargo_suggestion(&no_item));
        let mut run = legacy_cargo();
        run.item.as_mut().unwrap().action = Action::Run {
            program: "cargo".into(),
            args: vec![],
        };
        assert!(!is_legacy_cargo_suggestion(&run));
    }
}
