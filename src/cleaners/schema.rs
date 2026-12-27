//! Types and closed enum domains for cleaner definitions (C06, C07, C10).

pub const CATEGORIES: [&str; 12] = [
    "tool_caches",
    "package_caches",
    "package_obsolete",
    "logs",
    "temp_files",
    "crash_dumps",
    "containers",
    "build_output",
    "proxy_caches",
    "ci_workspaces",
    "models",
    "system_caches",
];

pub const BUILTIN_PROVIDERS: [&str; 48] = [
    "cargo_downloads",
    "npm_cache",
    "pip_cache",
    "apt_autoclean",
    "apt_autoremove_preview",
    "pacman_cache_preview",
    "yarn_cache",
    "pnpm_store",
    "bun_cache",
    "nextjs_cache",
    "poetry_cache",
    "uv_cache",
    "conda_cache",
    "cargo_sources",
    "go_clean_cache",
    "gradle_cache",
    "maven_cache",
    "dnf_cache_preview",
    "dnf_obsolete_preview",
    "zypper_cache_preview",
    "apt_lists_preview",
    "composer_cache",
    "ci_github_actions",
    "ci_gitlab_runner",
    "ci_jenkins",
    "nginx_proxy_cache",
    "apache_proxy_cache",
    "docker_runtime_preview",
    "podman_runtime_preview",
    "buildkit_runtime_preview",
    "containerd_runtime_preview",
    "terraform_cache",
    "ansible_cache",
    "pulumi_plugins",
    "hf_cache",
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
];

pub const LOCAL_PROVIDER: &str = "aged_cache_files";

/// Built-in IDs allowed to set `auto = true` (empty during milestones 1.2–1.5).
pub const AUTO_ALLOWLIST: [&str; 0] = [];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginKind {
    Builtin,
    Local,
}

impl OriginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OriginKind::Builtin => "builtin",
            OriginKind::Local => "local",
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            OriginKind::Builtin => "builtin.",
            OriginKind::Local => "local.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleSafety {
    Safe,
    Caution,
    Risky,
}

impl RuleSafety {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleSafety::Safe => "safe",
            RuleSafety::Caution => "caution",
            RuleSafety::Risky => "risky",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "safe" => Some(RuleSafety::Safe),
            "caution" => Some(RuleSafety::Caution),
            "risky" => Some(RuleSafety::Risky),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetectScope {
    UserHome,
    ApprovedCache,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityScope {
    Owner,
    System,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Detect {
    pub scope: DetectScope,
    pub relative_path: String,
    pub requires_tools: Vec<String>,
    pub marker: Vec<String>,
    pub root_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Retention {
    pub minimum_age_days: u64,
    pub minimum_bytes: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActivityReq {
    pub processes: Vec<String>,
    /// Relative to the instance base directory (C03.2).
    pub lock_files: Vec<String>,
    pub scope: ActivityScope,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CleanerDef {
    pub schema: u32,
    pub id: String,
    pub revision: u64,
    pub name: String,
    pub category: String,
    pub provider: String,
    pub safety: RuleSafety,
    pub summary: String,
    pub recovery: String,
    pub auto: bool,
    pub detect: Detect,
    pub retention: Retention,
    pub activity: ActivityReq,
    pub origin: OriginKind,
}

/// Required minimum process names a provider always checks; a definition may
/// add more (tightening only), never remove these.
pub fn required_processes(provider: &str) -> &'static [&'static str] {
    match provider {
        "cargo_downloads" | "cargo_sources" => &["cargo"],
        "npm_cache" => &["npm"],
        "pip_cache" => &["pip"],
        "apt_autoclean" | "apt_autoremove_preview" => &["apt", "apt-get", "dpkg"],
        "pacman_cache_preview" => &["pacman"],
        "yarn_cache" => &["yarn"],
        "bun_cache" => &["bun"],
        "poetry_cache" => &["poetry"],
        "uv_cache" => &["uv"],
        "conda_cache" => &["conda"],
        "go_clean_cache" => &["go"],
        "gradle_cache" => &["gradle"],
        "dnf_cache_preview" | "dnf_obsolete_preview" => &["dnf"],
        "zypper_cache_preview" => &["zypper"],
        "composer_cache" => &["composer"],
        "ci_gitlab_runner" => &["gitlab-runner"],
        "yum_clean" => &["yum"],
        "flatpak_unused" => &["flatpak"],
        "rpm_old_kernels" => &["dnf", "rpm"],
        "browser_cache" => &["chrome", "chromium"],
        "firefox_cache2" => &["firefox"],
        "aged_cache_files" => &[],
        _ => &[],
    }
}

/// Provider class rank for overlap precedence (C05): higher claims first.
pub fn provider_class_rank(provider: &str, origin: OriginKind) -> u32 {
    if origin == OriginKind::Local || provider == LOCAL_PROVIDER {
        return 1;
    }
    match provider {
        "apt_autoclean"
        | "apt_autoremove_preview"
        | "apt_lists_preview"
        | "pacman_cache_preview"
        | "dnf_cache_preview"
        | "dnf_obsolete_preview"
        | "zypper_cache_preview"
        | "docker_runtime_preview"
        | "podman_runtime_preview"
        | "buildkit_runtime_preview"
        | "containerd_runtime_preview"
        | "yum_clean"
        | "flatpak_unused"
        | "rpm_old_kernels" => 4,
        "go_clean_cache" => 3,
        _ => 2,
    }
}

/// Provider behavior version incorporated into plan fingerprints so a code
/// change to selection semantics invalidates pending selections.
pub const PROVIDER_VERSION: u32 = 3;

/// Canonical policy fingerprint input: stable field-by-field encoding of the
/// validated definition (never depends on TOML whitespace or key order).
pub fn fingerprint_material(d: &CleanerDef) -> String {
    format!(
        "pv={PROVIDER_VERSION};schema={};id={};rev={};name={};cat={};prov={};safety={};summary={};recovery={};auto={};scope={:?};rel={};tools={:?};marker={:?};root_id={:?};age={};bytes={};procs={:?};locks={:?};act_scope={:?}",
        d.schema,
        d.id,
        d.revision,
        d.name,
        d.category,
        d.provider,
        d.safety.as_str(),
        d.summary,
        d.recovery,
        d.auto,
        d.detect.scope,
        d.detect.relative_path,
        d.detect.requires_tools,
        d.detect.marker,
        d.detect.root_id,
        d.retention.minimum_age_days,
        d.retention.minimum_bytes,
        d.activity.processes,
        d.activity.lock_files,
        d.activity.scope,
    )
}

pub fn def_fingerprint(d: &CleanerDef) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(fingerprint_material(d).as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_material_tracks_semantic_fields() {
        let t = crate::cleaners::validate::tests::CARGO_TOML;
        let d1 = crate::cleaners::validate::validate_str(t, OriginKind::Builtin).unwrap();
        let d2 = d1.clone();
        assert_eq!(fingerprint_material(&d1), fingerprint_material(&d2));
        let mut d3 = d1.clone();
        d3.revision = 2;
        assert_ne!(fingerprint_material(&d1), fingerprint_material(&d3));
        let mut d4 = d1.clone();
        d4.retention.minimum_age_days = 31;
        assert_ne!(fingerprint_material(&d1), fingerprint_material(&d4));
    }
}
