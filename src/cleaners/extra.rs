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
