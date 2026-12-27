//! Dispatch for the 1.4 providers (Kubernetes nodes, package managers,
//! browser/IDE caches, database logs) and the apply-time recheck of every
//! native command plan. A native command only runs when this recheck,
//! made right before `cleanup::apply`, confirms the fresh state is still
//! within what the operator previewed.

use super::activity::ProcessTable;
use super::preview::InstancePlan;
use super::registry::Account;
use super::schema::CleanerDef;

/// Plans for providers this module owns; empty for any other provider.
pub fn collect(
    def: &CleanerDef,
    accounts: &[Account],
    table: &ProcessTable,
    now: i64,
) -> Vec<InstancePlan> {
    match def.provider.as_str() {
        "kubelet_pod_logs" | "kubelet_emptydir_orphans" => super::kube::collect(def, table, now),
        "yum_clean" | "flatpak_unused" | "rpm_old_kernels" => super::pkgx::collect(def, table),
        "browser_cache" | "firefox_cache2" | "ide_server_old" | "vscode_server_data"
        | "jetbrains_cache" => super::devcache::plan_with(def, accounts, table, now),
        "mysql_binlogs" | "pg_replication_slot" | "pg_wal_report" => {
            super::dblogs::collect(def, table)
        }
        _ => Vec::new(),
    }
}

/// Fresh check of a confirmed native plan right before it runs. Unknown
/// providers are refused.
pub fn recheck(plan: &InstancePlan) -> bool {
    match plan.provider.as_str() {
        "apt_autoclean" => {
            let shown: std::collections::HashSet<&(String, Option<String>)> =
                plan.packages.iter().collect();
            match super::pkg::simulate_apt("autoclean") {
                Ok(fresh) => {
                    let v: Vec<(String, Option<String>)> =
                        fresh.into_iter().map(|c| (c.name, c.version)).collect();
                    !v.is_empty() && v.iter().all(|p| shown.contains(p))
                }
                Err(_) => false,
            }
        }
        "apt_autoremove_preview" => super::pkgx::recheck_apt_autoremove(&plan.packages),
        "pacman_cache_preview" => super::pkgx::recheck_pacman(&plan.packages),
        "zypper_cache_preview" => {
            super::activity::ProcessTable::collect(std::path::Path::new("/proc"))
                .is_ok_and(|t| !t.partial_any && !super::pkgx::zypper_busy(&t))
        }
        "dnf_obsolete_preview" => super::pkgx::recheck_dnf_obsolete(plan),
        "yum_clean" => !super::pkgx::yum_lock_busy(),
        "flatpak_unused" => super::pkgx::recheck_flatpak(&plan.packages),
        "rpm_old_kernels" => super::pkgx::recheck_rpm_kernels(plan),
        "containerd_runtime_preview" => super::kube::recheck_cri(&plan.packages),
        "mysql_binlogs" => super::dblogs::recheck_mysql(plan),
        "pg_replication_slot" => super::dblogs::recheck_slot(plan),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::pkg::trusted_tool;

    fn def_for(provider: &str) -> Option<CleanerDef> {
        super::super::registry::builtin_defs()
            .unwrap()
            .into_iter()
            .find(|d| d.provider == provider)
    }

    fn missing(tool: &str) -> bool {
        trusted_tool(tool).is_none()
    }

    /// Providers whose collector would query a tool present on this host
    /// are skipped: tests never run package, database or CRI clients.
    fn collect_runs_no_client(provider: &str) -> bool {
        match provider {
            "kubelet_pod_logs" | "kubelet_emptydir_orphans" => missing("crictl"),
            "flatpak_unused" => missing("flatpak"),
            "rpm_old_kernels" => missing("rpm") || (missing("dnf") && missing("yum")),
            "mysql_binlogs" => missing("mysql"),
            "pg_replication_slot" | "pg_wal_report" => missing("psql") || missing("runuser"),
            _ => true,
        }
    }

    #[test]
    fn collect_dispatches_each_owned_provider_and_nothing_else() {
        let table = ProcessTable::default();
        let now = crate::util::now_secs();
        for provider in [
            "kubelet_pod_logs",
            "kubelet_emptydir_orphans",
            "yum_clean",
            "flatpak_unused",
            "rpm_old_kernels",
            "browser_cache",
            "firefox_cache2",
            "ide_server_old",
            "vscode_server_data",
            "jetbrains_cache",
            "mysql_binlogs",
            "pg_replication_slot",
            "pg_wal_report",
        ] {
            let Some(def) = def_for(provider) else {
                continue;
            };
            if !collect_runs_no_client(provider) {
                continue;
            }
            // No accounts: the browser/IDE providers plan nothing; the
            // others always explain themselves with at least one row.
            let plans = collect(&def, &[], &table, now);
            for p in &plans {
                assert_eq!(p.provider, provider);
            }
        }
        let mut other = def_for("yum_clean").unwrap();
        other.provider = "no_such_provider".into();
        assert!(collect(&other, &[], &table, now).is_empty());
    }

    #[test]
    fn recheck_refuses_unknown_and_empty_previews() {
        let base = |provider: &str| {
            let def = def_for(provider).or_else(|| def_for("yum_clean")).unwrap();
            let mut p = super::super::registry::base_instance_from_def(
                &def,
                "/nonexistent-dux".into(),
                "/nonexistent-dux".into(),
                0,
            );
            p.provider = provider.into();
            p
        };
        assert!(!recheck(&base("no_such_provider")));
        // Answered from the plan alone: no kept count / no slot name.
        assert!(!recheck(&base("rpm_old_kernels")));
        assert!(!recheck(&base("pg_replication_slot")));
        // Lock probes and the process table only.
        let _ = recheck(&base("yum_clean"));
        let _ = recheck(&base("zypper_cache_preview"));
        // A missing tool refuses; a present one is never run from tests.
        for (provider, tool) in [
            ("pacman_cache_preview", "paccache"),
            ("dnf_obsolete_preview", "dnf"),
            ("flatpak_unused", "flatpak"),
            ("containerd_runtime_preview", "crictl"),
            ("mysql_binlogs", "mysql"),
        ] {
            if missing(tool) {
                assert!(!recheck(&base(provider)), "{provider}");
            }
        }
    }
}
