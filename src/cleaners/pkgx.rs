//! Package-manager actions beyond the 1.2–1.3 previews (C08): APT autoremove
//! --purge, paccache -rk2, zypper clean --all and DNF obsoleted packages made
//! actionable after their screened previews; `yum clean all`, unused Flatpak
//! runtimes and old RPM kernels. Every action is a fixed argument vector run
//! through `cleanup::apply`, only when its tool exists, CAUTION or SAFE as
//! rated, never automatic, and rechecked against the preview at apply time.

use super::activity::ProcessTable;
use super::pkg;
use super::preview::{Estimate, InstancePlan, Reason, Status};
use super::registry;
use super::schema::CleanerDef;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const T30: Duration = Duration::from_secs(30);

fn tool(name: &str) -> bool {
    pkg::trusted_tool(name).is_some()
}

fn text_of(name: &str, args: &[&str]) -> Result<String, String> {
    let out = pkg::run_pinned(name, args, T30)?;
    if !out.status.success() {
        return Err(format!("{name} exited {}", out.status.code().unwrap_or(-1)));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("{name} output not UTF-8"))
}

fn unavailable(def: &CleanerDef, target: &str, reason: Reason, hint: &str) -> InstancePlan {
    let mut p =
        registry::base_instance_from_def(def, PathBuf::from(target), PathBuf::from(target), 0);
    p.status = Status::Unavailable;
    p.reason = Some(reason);
    p.manual_hint = hint.into();
    p.finalize_status();
    p
}

// ------------------------------------------------------------ APT autoremove

/// `dpkg-query -W -f '${Package}\t${Installed-Size}\n'` (KiB) → bytes per
/// package name (multi-arch copies summed).
pub fn parse_dpkg_installed_sizes(text: &str) -> BTreeMap<String, u64> {
    let mut m = BTreeMap::new();
    for line in text.lines() {
        let Some((name, kib)) = line.split_once('\t') else {
            continue;
        };
        if !pkg::valid_pkg_name(name) {
            continue;
        }
        if let Ok(k) = kib.trim().parse::<u64>() {
            let e = m.entry(name.to_string()).or_insert(0u64);
            *e = e.saturating_add(k.saturating_mul(1024));
        }
    }
    m
}

pub fn dpkg_installed_sizes() -> BTreeMap<String, u64> {
    text_of(
        "dpkg-query",
        &["-W", "-f", "${Package}\t${Installed-Size}\n"],
    )
    .map(|t| parse_dpkg_installed_sizes(&t))
    .unwrap_or_default()
}

pub const APT_AUTOREMOVE_ARGS: [&str; 5] =
    ["-o", "Debug::NoLocking=0", "-y", "--purge", "autoremove"];

/// The screened autoremove preview becomes `apt-get autoremove --purge -y`.
/// Frees about the installed size of the listed packages (dpkg's own
/// Installed-Size; config files and shared data make it an estimate).
pub fn promote_apt_autoremove(p: &mut InstancePlan, sizes: &BTreeMap<String, u64>) {
    if p.status != Status::Eligible || p.packages.is_empty() {
        return;
    }
    let total = p
        .packages
        .iter()
        .map(|(n, _)| sizes.get(n).copied().unwrap_or(0))
        .fold(0u64, u64::saturating_add);
    p.report_only = false;
    p.native_program = Some("apt-get".into());
    p.native_args = APT_AUTOREMOVE_ARGS.iter().map(|s| s.to_string()).collect();
    p.native_bytes = Some(total);
    p.estimate = Estimate::Estimated;
    p.manual_hint = format!(
        "apt-get autoremove --purge -y removes the {} listed packages and their configuration; apply re-simulates and refuses if the list grew or changed.",
        p.packages.len()
    );
}

/// Apply-time: a fresh screened simulation lists a non-empty subset of the
/// previewed packages (same names and versions) and the locks are free.
pub fn recheck_apt_autoremove(shown: &[(String, Option<String>)]) -> bool {
    if pkg::apt_locks_busy().0 {
        return false;
    }
    let Ok(fresh) = pkg::simulate_apt("autoremove") else {
        return false;
    };
    let forbidden = match pkg::load_dpkg_forbidden() {
        Ok(f) => f,
        Err(_) => return false,
    };
    let protected = pkg::load_protected_packages(Path::new("/etc/dux/cleaner-protect-packages"))
        .unwrap_or_else(|_| fresh.iter().map(|p| p.name.clone()).collect());
    if pkg::screen_removals(&fresh, &forbidden, &protected).is_err() {
        return false;
    }
    let shown: BTreeSet<&(String, Option<String>)> = shown.iter().collect();
    !fresh.is_empty()
        && fresh
            .iter()
            .all(|c| shown.contains(&(c.name.clone(), c.version.clone())))
}

// ----------------------------------------------------------------- Pacman

pub const PACMAN_CACHE: &str = "/var/cache/pacman/pkg";

pub fn promote_pacman(p: &mut InstancePlan) {
    if p.status != Status::Eligible || p.packages.is_empty() {
        return;
    }
    p.report_only = false;
    p.native_program = Some("paccache".into());
    p.native_args = ["-r", "-k", "2", "--nocolor", "-c", PACMAN_CACHE]
        .iter()
        .map(|s| s.to_string())
        .collect();
    p.manual_hint = "paccache -r -k 2 removes the listed archives, keeping the newest 2 versions of every package; apply re-runs the dry run and refuses if the list grew.".into();
}

pub fn recheck_pacman(shown: &[(String, Option<String>)]) -> bool {
    let (held, unknown) = pkg::pacman_lock_busy();
    if held || unknown {
        return false;
    }
    let cache = Path::new(PACMAN_CACHE);
    let Ok(cands) = pkg::run_paccache_dry_run(cache) else {
        return false;
    };
    let all = super::providers::top_level_package_files(cache);
    if pkg::verify_pacman_keep_two(&all, &cands).is_err() {
        return false;
    }
    let shown: BTreeSet<&str> = shown.iter().filter_map(|(_, f)| f.as_deref()).collect();
    !cands.is_empty()
        && cands.iter().all(|c| {
            c.file_name()
                .is_some_and(|f| shown.contains(f.to_string_lossy().as_ref()))
        })
}

// ----------------------------------------------------------------- Zypper

pub const ZYPP_CACHE: &str = "/var/cache/zypp";

/// Allocated bytes and regular-file count under a package cache root (no
/// age filter: `clean --all` removes everything it manages there).
pub fn cache_tree_size(root: &Path) -> Option<(u64, u64)> {
    let walk = registry::enumerate_walk(root, 0, 0, &[], 8, &[], false, false, false, 0, false);
    if walk.overflow {
        return None;
    }
    let bytes = walk
        .files
        .iter()
        .try_fold(0u64, |a, f| a.checked_add(f.allocated))?;
    Some((walk.files.len() as u64, bytes))
}

/// The archive preview becomes `zypper --non-interactive clean --all`, which
/// also drops repository metadata (raw/ and solv/), so the honest estimate
/// is the whole zypper cache, not only the aged archives.
pub fn promote_zypper(p: &mut InstancePlan, whole_cache: Option<(u64, u64)>) {
    if p.status != Status::Eligible || !tool("zypper") {
        return;
    }
    let Some((items, bytes)) = whole_cache else {
        return;
    };
    p.files.clear();
    p.native_items = items;
    p.native_bytes = Some(bytes);
    p.estimate = Estimate::Allocated;
    p.report_only = false;
    p.native_program = Some("zypper".into());
    p.native_args = ["--non-interactive", "clean", "--all"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    p.manual_hint = "zypper clean --all clears package archives and repository metadata; the next zypper refresh downloads metadata again.".into();
}

pub fn zypper_busy(table: &ProcessTable) -> bool {
    super::activity::probe_lock(Path::new("/var/run/zypp.pid")) == super::activity::LockProbe::Held
        || table
            .rows
            .iter()
            .any(|r| r.comm == "zypper" || r.comm == "rpm")
}

// ------------------------------------------------------------ DNF obsolete

/// `name.arch` + `[epoch:]version-release` → `name-version-release.arch`.
pub fn rpm_nvra(name_arch: &str, evr: &str) -> Option<String> {
    let (name, arch) = name_arch.rsplit_once('.')?;
    let vr = evr.split_once(':').map(|(_, r)| r).unwrap_or(evr);
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-~^".contains(&b))
    };
    (ok(name) && ok(arch) && ok(vr) && vr.contains('-') && !name.starts_with('-'))
        .then(|| format!("{name}-{vr}.{arch}"))
}

/// The screened obsolete preview becomes `dnf remove` of exactly those
/// packages, only when `rpm -e --test` shows nothing installed needs them
/// (so dnf removes no dependents) and dependency cleanup is off.
pub fn promote_dnf_obsolete(
    p: &mut InstancePlan,
    rpm_test: &dyn Fn(&[String]) -> Result<(), String>,
) {
    if p.status != Status::Eligible || p.packages.is_empty() {
        return;
    }
    let mut nvras = Vec::new();
    for (n, v) in &p.packages {
        match v.as_deref().and_then(|v| rpm_nvra(n, v)) {
            Some(x) => nvras.push(x),
            None => {
                p.status = Status::Blocked;
                p.reason = Some(Reason::VisibilityUnknown);
                p.finalize_status();
                return;
            }
        }
    }
    if let Err(e) = rpm_test(&nvras) {
        p.status = Status::Blocked;
        p.reason = Some(Reason::PolicyDenied);
        p.manual_hint = format!(
            "Refused: other installed packages still need them (rpm -e --test: {}).",
            e.chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect::<String>()
        );
        p.finalize_status();
        return;
    }
    p.report_only = false;
    p.native_program = Some("dnf".into());
    let mut args: Vec<String> = [
        "-y",
        "--setopt=clean_requirements_on_remove=False",
        "remove",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend(nvras);
    p.native_args = args;
    p.manual_hint = "dnf remove of exactly the listed obsoleted packages; rpm -e --test showed nothing installed depends on them.".into();
}

pub fn rpm_erase_test(nvras: &[String]) -> Result<(), String> {
    let mut args: Vec<&str> = vec!["-e", "--test"];
    args.extend(nvras.iter().map(String::as_str));
    let out = pkg::run_pinned("rpm", &args, T30)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr)
            .lines()
            .next()
            .unwrap_or("failed")
            .to_string())
    }
}

pub fn recheck_dnf_obsolete(p: &InstancePlan) -> bool {
    let Ok(fresh) = pkg::simulate_dnf_obsoletes() else {
        return false;
    };
    let fresh: BTreeSet<(String, Option<String>)> =
        fresh.into_iter().map(|c| (c.name, c.version)).collect();
    let shown: BTreeSet<(String, Option<String>)> = p.packages.iter().cloned().collect();
    // The command names every package: the set must be exactly the preview.
    fresh == shown
        && rpm_erase_test(p.native_args.get(3..).unwrap_or(&[])).is_ok()
        && !registry::dnf_locks_busy().0
}

// -------------------------------------------------------------------- YUM

pub const YUM_CACHE: &str = "/var/cache/yum";

pub fn plan_yum_clean_with(
    def: &CleanerDef,
    table: &ProcessTable,
    cache: &Path,
    yum_present: bool,
    dnf_present: bool,
    size: Option<(u64, u64)>,
    lock_busy: bool,
) -> InstancePlan {
    if !yum_present {
        return unavailable(def, YUM_CACHE, Reason::MissingTool, "yum is not installed");
    }
    if dnf_present {
        return unavailable(
            def,
            YUM_CACHE,
            Reason::MissingTool,
            "yum is DNF on this system; see builtin.dnf-cache-preview",
        );
    }
    if !cache.is_dir() {
        return unavailable(def, YUM_CACHE, Reason::MissingMarker, "no /var/cache/yum");
    }
    let mut p = registry::base_instance_from_def(def, cache.to_path_buf(), cache.to_path_buf(), 0);
    p.native_program = Some("yum".into());
    p.native_args = vec!["clean".into(), "all".into()];
    p.estimate = Estimate::Allocated;
    p.manual_hint = "yum clean all removes downloaded packages and repository metadata; yum fetches metadata again on its next run.".into();
    match size {
        None => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
        }
        Some((n, b)) => {
            p.native_items = n;
            p.native_bytes = Some(b);
            if b < def.retention.minimum_bytes || n == 0 {
                p.status = Status::Blocked;
                p.reason = Some(Reason::Retained);
            } else if lock_busy {
                p.status = Status::Blocked;
                p.reason = Some(Reason::LockHeld);
            }
        }
    }
    super::providers::finalize_native_report(&mut p, table);
    p
}

pub fn yum_lock_busy() -> bool {
    super::activity::probe_lock(Path::new("/var/run/yum.pid")) == super::activity::LockProbe::Held
}

// ---------------------------------------------------------------- Flatpak

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatpakRef {
    pub r#ref: String,
    pub bytes: u64,
}

/// GLib `g_format_size` text ("1.2 GB", "345.6 MB", "12 kB", "900 bytes";
/// the separator may be a no-break space).
pub fn parse_glib_size(s: &str) -> Option<u64> {
    let s = s.replace('\u{a0}', " ");
    let mut it = s.split_whitespace();
    let num: f64 = it.next()?.replace(',', ".").parse().ok()?;
    let mul: f64 = match it.next().unwrap_or("bytes") {
        "bytes" | "byte" | "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    (num.is_finite() && num >= 0.0).then_some((num * mul) as u64)
}

fn valid_flatpak_ref(r: &str) -> bool {
    let parts: Vec<&str> = r.split('/').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

/// `flatpak list --system --runtime --columns=ref,size` rows.
pub fn parse_flatpak_runtimes(text: &str) -> Result<Vec<FlatpakRef>, String> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (r, size) = line
            .split_once('\t')
            .or_else(|| line.split_once(' '))
            .ok_or_else(|| "flatpak list row without size".to_string())?;
        let r = r.trim();
        if !valid_flatpak_ref(r) {
            return Err("flatpak ref is not name/arch/branch".into());
        }
        let bytes =
            parse_glib_size(size.trim()).ok_or_else(|| "flatpak size unreadable".to_string())?;
        out.push(FlatpakRef {
            r#ref: r.to_string(),
            bytes,
        });
    }
    Ok(out)
}

/// `flatpak list --system --app --columns=runtime` rows (runtime refs).
pub fn parse_flatpak_app_runtimes(text: &str) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !valid_flatpak_ref(l) {
            return Err("flatpak app runtime is not name/arch/branch".into());
        }
        out.insert(l.to_string());
    }
    Ok(out)
}

/// Base runtimes no app uses. Extensions (GL drivers, locales, debug,
/// codecs) are left out of the estimate: flatpak decides about them with
/// their runtime, so counting them could only overstate what is freed.
pub fn flatpak_unused(runtimes: &[FlatpakRef], used: &BTreeSet<String>) -> Vec<FlatpakRef> {
    const EXT: &[&str] = &[
        ".GL.",
        ".GL32.",
        ".Locale",
        ".Debug",
        ".Sources",
        ".Codecs",
        ".openh264",
        ".VAAPI",
        ".ffmpeg",
        ".Extension",
        ".Docs",
    ];
    let used_names: BTreeSet<&str> = used.iter().filter_map(|r| r.split('/').next()).collect();
    runtimes
        .iter()
        .filter(|r| !used.contains(&r.r#ref))
        .filter(|r| {
            let name = r.r#ref.split('/').next().unwrap_or("");
            !EXT.iter().any(|e| name.contains(e))
                // A runtime's own .Sdk is unused when no app builds here,
                // but a .Platform with the same name as a used one is not.
                && !(used_names.contains(name))
        })
        .cloned()
        .collect()
}

pub fn plan_flatpak_with(
    def: &CleanerDef,
    table: &ProcessTable,
    runtimes: Result<Vec<FlatpakRef>, String>,
    used: Result<BTreeSet<String>, String>,
) -> InstancePlan {
    let target = PathBuf::from("/var/lib/flatpak");
    let mut p = registry::base_instance_from_def(def, target.clone(), target, 0);
    p.estimate = Estimate::Estimated;
    p.native_program = Some("flatpak".into());
    p.native_args = [
        "uninstall",
        "--system",
        "--unused",
        "-y",
        "--noninteractive",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    match (runtimes, used) {
        (Ok(rt), Ok(used)) => {
            let unused = flatpak_unused(&rt, &used);
            p.native_items = unused.len() as u64;
            p.native_bytes = Some(unused.iter().fold(0u64, |a, r| a.saturating_add(r.bytes)));
            p.packages = unused.iter().map(|r| (r.r#ref.clone(), None)).collect();
            p.manual_hint = "flatpak uninstall --unused removes runtimes no installed app needs (and their extensions); flatpak decides the exact list, so the size is about.".into();
            if p.native_bytes.unwrap_or(0) < def.retention.minimum_bytes {
                p.status = Status::Blocked;
                p.reason = Some(Reason::Retained);
            }
        }
        _ => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.manual_hint = "flatpak list failed; nothing offered".into();
        }
    }
    super::providers::finalize_native_report(&mut p, table);
    p
}

fn flatpak_lists() -> (
    Result<Vec<FlatpakRef>, String>,
    Result<BTreeSet<String>, String>,
) {
    (
        text_of(
            "flatpak",
            &["list", "--system", "--runtime", "--columns=ref,size"],
        )
        .and_then(|t| parse_flatpak_runtimes(&t)),
        text_of(
            "flatpak",
            &["list", "--system", "--app", "--columns=runtime"],
        )
        .and_then(|t| parse_flatpak_app_runtimes(&t)),
    )
}

pub fn recheck_flatpak(shown: &[(String, Option<String>)]) -> bool {
    let (rt, used) = flatpak_lists();
    match (rt, used) {
        (Ok(rt), Ok(used)) => {
            let fresh = flatpak_unused(&rt, &used);
            super::kube::subset_nonempty(fresh.iter().map(|r| r.r#ref.as_str()), shown)
        }
        _ => false,
    }
}

// ------------------------------------------------------- Old RPM kernels

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelPkg {
    /// `VERSION-RELEASE.ARCH`, the form `uname -r` prints.
    pub vra: String,
    pub installtime: i64,
}

fn valid_vra(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.contains('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-~^".contains(&b))
}

/// `rpm -q kernel-core --qf '%{VERSION}-%{RELEASE}.%{ARCH}\t%{INSTALLTIME}\n'`.
pub fn parse_rpm_kernels(text: &str) -> Result<Vec<KernelPkg>, String> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (vra, t) = line
            .split_once('\t')
            .ok_or_else(|| "rpm kernel row without tab".to_string())?;
        if !valid_vra(vra) {
            return Err("rpm kernel version is not VERSION-RELEASE.ARCH".into());
        }
        let installtime = t
            .trim()
            .parse()
            .map_err(|_| "rpm install time".to_string())?;
        out.push(KernelPkg {
            vra: vra.to_string(),
            installtime,
        });
    }
    if out.is_empty() {
        return Err("no installed kernel found".into());
    }
    Ok(out)
}

/// `installonly_limit=N` from dnf.conf/yum.conf `[main]`.
pub fn parse_installonly_limit(conf: &str) -> Option<u32> {
    let mut main = false;
    for l in conf.lines().map(str::trim) {
        if l.starts_with('[') {
            main = l == "[main]";
            continue;
        }
        if !main {
            continue;
        }
        if let Some((k, v)) = l.split_once('=') {
            if k.trim() == "installonly_limit" {
                return v.trim().parse().ok();
            }
        }
    }
    None
}

/// Kernels to keep: installonly_limit when set and at least 2, else 2.
pub fn keep_count(limit: Option<u32>) -> u32 {
    match limit {
        Some(n) if n >= 2 => n,
        _ => 2,
    }
}

/// Every installed kernel except the newest `keep` (by install time, then
/// version text) and the running one. Refuses outright if the result would
/// ever contain the running kernel.
pub fn kernel_removal_set(
    installed: &[KernelPkg],
    running: &str,
    keep: u32,
) -> Result<Vec<String>, String> {
    if keep < 1 {
        return Err("keep at least one kernel".into());
    }
    let mut v: Vec<&KernelPkg> = installed.iter().collect();
    v.sort_by(|a, b| {
        b.installtime
            .cmp(&a.installtime)
            .then_with(|| b.vra.cmp(&a.vra))
    });
    let out: Vec<String> = v
        .iter()
        .skip(keep as usize)
        .map(|k| k.vra.clone())
        .filter(|k| k != running)
        .collect();
    refuse_running_kernel(&out, running)?;
    Ok(out)
}

pub fn refuse_running_kernel(removal: &[String], running: &str) -> Result<(), String> {
    if running.trim().is_empty() {
        return Err("running kernel unknown; refusing".into());
    }
    if removal.iter().any(|k| k == running) {
        return Err(format!(
            "refusing: the running kernel {running} would be removed"
        ));
    }
    Ok(())
}

/// `rpm -qa --qf '%{NAME}\t%{VERSION}-%{RELEASE}.%{ARCH}\t%{SIZE}\n'` →
/// bytes per kernel VRA over every `kernel*` package of that version.
pub fn parse_kernel_sizes(text: &str) -> BTreeMap<String, u64> {
    let mut m = BTreeMap::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 3 || !(f[0] == "kernel" || f[0].starts_with("kernel-")) {
            continue;
        }
        if let Ok(sz) = f[2].trim().parse::<u64>() {
            let e = m.entry(f[1].to_string()).or_insert(0u64);
            *e = e.saturating_add(sz);
        }
    }
    m
}

#[allow(clippy::too_many_arguments)]
pub fn plan_rpm_kernels_with(
    def: &CleanerDef,
    table: &ProcessTable,
    installed: Result<Vec<KernelPkg>, String>,
    running: &str,
    keep: u32,
    sizes: &BTreeMap<String, u64>,
    dnf_present: bool,
    lock_busy: bool,
) -> InstancePlan {
    let target = PathBuf::from("/boot");
    let mut p = registry::base_instance_from_def(def, target.clone(), target, 0);
    p.estimate = Estimate::Estimated;
    let installed = match installed {
        Ok(i) => i,
        Err(e) => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.manual_hint = format!("installed kernels unknown ({e})");
            p.finalize_status();
            return p;
        }
    };
    match kernel_removal_set(&installed, running, keep) {
        Err(e) => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::PolicyDenied);
            p.manual_hint = e;
        }
        Ok(rm) => {
            p.packages = rm.iter().map(|k| (k.clone(), None)).collect();
            p.native_items = rm.len() as u64;
            p.native_bytes = Some(
                rm.iter()
                    .map(|k| sizes.get(k).copied().unwrap_or(0))
                    .fold(0u64, u64::saturating_add),
            );
            p.manual_hint = format!(
                "keeps the running kernel {running} and the newest {keep}; removes {}",
                if rm.is_empty() {
                    "nothing".to_string()
                } else {
                    rm.join(", ")
                }
            );
            if dnf_present {
                p.native_program = Some("dnf".into());
                p.native_args = vec![
                    "-y".into(),
                    "remove".into(),
                    "--oldinstallonly".into(),
                    format!("--setopt=installonly_limit={keep}"),
                ];
            } else {
                p.report_only = true;
                p.manual_hint = format!(
                    "{}; run `package-cleanup --oldkernels --count={keep}` (yum-utils) yourself",
                    p.manual_hint
                );
            }
            if rm.is_empty() {
                p.status = Status::Blocked;
                p.reason = Some(Reason::Retained);
            } else if lock_busy {
                p.status = Status::Blocked;
                p.reason = Some(Reason::LockHeld);
            }
        }
    }
    super::providers::finalize_native_report(&mut p, table);
    p
}

pub fn running_kernel() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn installed_kernels() -> Result<Vec<KernelPkg>, String> {
    let qf = "%{VERSION}-%{RELEASE}.%{ARCH}\t%{INSTALLTIME}\n";
    text_of("rpm", &["-q", "kernel-core", "--qf", qf])
        .or_else(|_| text_of("rpm", &["-q", "kernel", "--qf", qf]))
        .and_then(|t| parse_rpm_kernels(&t))
}

fn kernel_keep() -> u32 {
    let conf = std::fs::read_to_string("/etc/dnf/dnf.conf")
        .or_else(|_| std::fs::read_to_string("/etc/yum.conf"))
        .unwrap_or_default();
    keep_count(parse_installonly_limit(&conf))
}

/// Apply-time: same running kernel, the same kept count, and the fresh
/// removal set is a non-empty subset of the previewed one.
pub fn recheck_rpm_kernels(p: &InstancePlan) -> bool {
    let running = running_kernel();
    let keep = kernel_keep();
    if p.native_args.last() != Some(&format!("--setopt=installonly_limit={keep}")) {
        return false;
    }
    match installed_kernels().and_then(|i| kernel_removal_set(&i, &running, keep)) {
        Ok(rm) => super::kube::subset_nonempty(rm.iter().map(String::as_str), &p.packages),
        Err(_) => false,
    }
}

// ------------------------------------------------------------- Collectors

pub fn collect(def: &CleanerDef, table: &ProcessTable) -> Vec<InstancePlan> {
    match def.provider.as_str() {
        "yum_clean" => {
            let cache = Path::new(YUM_CACHE);
            let size = if cache.is_dir() {
                cache_tree_size(cache)
            } else {
                None
            };
            vec![plan_yum_clean_with(
                def,
                table,
                cache,
                tool("yum"),
                tool("dnf"),
                size,
                yum_lock_busy(),
            )]
        }
        "flatpak_unused" => {
            if !tool("flatpak") {
                return vec![unavailable(
                    def,
                    "/var/lib/flatpak",
                    Reason::MissingTool,
                    "flatpak is not installed",
                )];
            }
            let (rt, used) = flatpak_lists();
            vec![plan_flatpak_with(def, table, rt, used)]
        }
        "rpm_old_kernels" => {
            // rpm alone (as on Debian hosts) does not make an RPM system.
            if !tool("rpm") || !(tool("dnf") || tool("yum")) {
                return vec![unavailable(
                    def,
                    "/boot",
                    Reason::MissingTool,
                    "not an RPM system",
                )];
            }
            let sizes = text_of(
                "rpm",
                &[
                    "-qa",
                    "--qf",
                    "%{NAME}\t%{VERSION}-%{RELEASE}.%{ARCH}\t%{SIZE}\n",
                ],
            )
            .map(|t| parse_kernel_sizes(&t))
            .unwrap_or_default();
            vec![plan_rpm_kernels_with(
                def,
                table,
                installed_kernels(),
                &running_kernel(),
                kernel_keep(),
                &sizes,
                tool("dnf"),
                registry::dnf_locks_busy().0,
            )]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def_for(provider: &str) -> CleanerDef {
        registry::builtin_defs()
            .unwrap()
            .into_iter()
            .find(|d| d.provider == provider)
            .unwrap()
    }

    #[test]
    fn apt_autoremove_fixture_promotes_with_installed_sizes() {
        let sim = "NOTE: This is only a simulation!\n      apt-get needs root privileges for real execution.\n      Keep also in mind that locking is deactivated,\n      so don't depend on the relevance to the real current situation!\nReading package lists...\nRemv libfoo1 [1.2-3]\nRemv python3-bar [0.9-1ubuntu1]\n";
        let pkgs = pkg::parse_apt_removals(sim).unwrap();
        assert_eq!(pkgs.len(), 2);
        let def = def_for("apt_autoremove_preview");
        let forbidden = BTreeSet::new();
        let protected = BTreeSet::new();
        let mut p = registry::plan_apt_autoremove_with(
            &def,
            &ProcessTable::default(),
            Ok(pkgs.clone()),
            &forbidden,
            &protected,
            false,
        );
        assert_eq!(p.status, Status::Eligible);
        assert!(p.report_only, "pure preview stays report-only");
        let sizes = parse_dpkg_installed_sizes("libfoo1\t100\npython3-bar\t2048\nbad name\t5\n");
        assert_eq!(sizes.get("libfoo1"), Some(&102_400));
        promote_apt_autoremove(&mut p, &sizes);
        assert!(!p.report_only);
        assert_eq!(p.native_program.as_deref(), Some("apt-get"));
        assert_eq!(
            p.native_args,
            APT_AUTOREMOVE_ARGS.map(String::from).to_vec()
        );
        assert_eq!(p.eligible_bytes(), Some(102_400 + 2048 * 1024));
        assert_eq!(p.estimate, Estimate::Estimated);

        // A kernel in the removal set refuses and stays without a command.
        let with_kernel =
            pkg::parse_apt_removals("Remv linux-image-6.1.0-9-amd64 [6.1.27-1]\n").unwrap();
        let mut k = registry::plan_apt_autoremove_with(
            &def,
            &ProcessTable::default(),
            Ok(with_kernel),
            &forbidden,
            &protected,
            false,
        );
        promote_apt_autoremove(&mut k, &sizes);
        assert_eq!(k.status, Status::Blocked);
        assert!(k.native_program.is_none());
    }

    #[test]
    fn pacman_and_zypper_promotion_only_when_eligible() {
        let def = def_for("pacman_cache_preview");
        let mut p =
            registry::base_instance_from_def(&def, PACMAN_CACHE.into(), PACMAN_CACHE.into(), 0);
        p.packages = vec![("foo".into(), Some("foo-1.0-1-x86_64.pkg.tar.zst".into()))];
        p.native_items = 1;
        promote_pacman(&mut p);
        assert_eq!(p.native_program.as_deref(), Some("paccache"));
        assert!(
            p.native_args.contains(&"-r".to_string()) && p.native_args.contains(&"2".to_string())
        );
        let mut b = p.clone();
        b.status = Status::Blocked;
        b.reason = Some(Reason::LockHeld);
        b.native_program = None;
        promote_pacman(&mut b);
        assert!(b.native_program.is_none());

        let root = std::env::temp_dir().join(format!("dux-zypp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("raw/repo")).unwrap();
        std::fs::create_dir_all(root.join("packages/repo")).unwrap();
        std::fs::write(root.join("raw/repo/primary.xml.gz"), vec![b'x'; 8192]).unwrap();
        std::fs::write(root.join("packages/repo/a.rpm"), vec![b'x'; 8192]).unwrap();
        let (n, bytes) = cache_tree_size(&root).unwrap();
        assert_eq!(n, 2);
        assert!(bytes >= 16384);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dnf_obsolete_nvra_and_dependency_refusal() {
        assert_eq!(
            rpm_nvra("python3-foo.noarch", "1.2-3.fc43").as_deref(),
            Some("python3-foo-1.2-3.fc43.noarch")
        );
        assert_eq!(
            rpm_nvra("bar.x86_64", "2:1.0-1.el9").as_deref(),
            Some("bar-1.0-1.el9.x86_64")
        );
        assert_eq!(rpm_nvra("bad;rm.x86_64", "1-1"), None);
        assert_eq!(rpm_nvra("noarch", "1-1"), None);
        let def = def_for("dnf_obsolete_preview");
        let mut p =
            registry::base_instance_from_def(&def, "/var/lib/rpm".into(), "/var/lib/rpm".into(), 0);
        p.packages = vec![("python3-foo.noarch".into(), Some("1.2-3.fc43".into()))];
        p.native_items = 1;
        p.native_bytes = Some(10);
        let mut refused = p.clone();
        promote_dnf_obsolete(&mut refused, &|_| Err("error: Failed dependencies".into()));
        assert_eq!(refused.status, Status::Blocked);
        assert_eq!(refused.reason, Some(Reason::PolicyDenied));
        assert!(refused.native_program.is_none());
        promote_dnf_obsolete(&mut p, &|n| {
            assert_eq!(n, ["python3-foo-1.2-3.fc43.noarch".to_string()]);
            Ok(())
        });
        assert_eq!(p.native_program.as_deref(), Some("dnf"));
        assert_eq!(
            p.native_args[..3],
            [
                "-y".to_string(),
                "--setopt=clean_requirements_on_remove=False".into(),
                "remove".into()
            ]
        );
        assert_eq!(p.native_args[3], "python3-foo-1.2-3.fc43.noarch");
    }

    #[test]
    fn yum_only_on_yum_systems() {
        let def = def_for("yum_clean");
        let t = ProcessTable::default();
        let tmp = std::env::temp_dir();
        assert_eq!(
            plan_yum_clean_with(&def, &t, &tmp, false, false, Some((5, 1 << 30)), false).reason,
            Some(Reason::MissingTool)
        );
        assert_eq!(
            plan_yum_clean_with(&def, &t, &tmp, true, true, Some((5, 1 << 30)), false).status,
            Status::Unavailable
        );
        let ok = plan_yum_clean_with(&def, &t, &tmp, true, false, Some((5, 1 << 30)), false);
        assert_eq!(ok.status, Status::Eligible);
        assert_eq!(ok.native_args, ["clean", "all"]);
        assert_eq!(ok.eligible_bytes(), Some(1 << 30));
        assert_eq!(
            plan_yum_clean_with(&def, &t, &tmp, true, false, Some((5, 1 << 30)), true).reason,
            Some(Reason::LockHeld)
        );
        assert_eq!(
            plan_yum_clean_with(&def, &t, &tmp, true, false, Some((5, 10)), false).reason,
            Some(Reason::Retained)
        );
        let busy = ProcessTable {
            rows: vec![super::super::activity::ProcessRow::test_row(9, 0, "yum")],
            ..Default::default()
        };
        assert_eq!(
            plan_yum_clean_with(&def, &busy, &tmp, true, false, Some((5, 1 << 30)), false).reason,
            Some(Reason::Busy)
        );
    }

    #[test]
    fn flatpak_fixture_unused_runtimes() {
        let rt = "org.freedesktop.Platform/x86_64/22.08\t1.2\u{a0}GB\norg.freedesktop.Platform/x86_64/23.08\t1.3 GB\norg.gnome.Platform/x86_64/44\t900.5 MB\norg.freedesktop.Platform.GL.default/x86_64/22.08\t300 MB\norg.gnome.Sdk/x86_64/44\t2.0 GB\n";
        let apps = "org.freedesktop.Platform/x86_64/23.08\norg.gnome.Platform/x86_64/45\n";
        let rts = parse_flatpak_runtimes(rt).unwrap();
        assert_eq!(rts[0].bytes, 1_200_000_000);
        let used = parse_flatpak_app_runtimes(apps).unwrap();
        let unused = flatpak_unused(&rts, &used);
        let names: Vec<&str> = unused.iter().map(|r| r.r#ref.as_str()).collect();
        // 22.08 Platform shares the name of a used runtime: kept out (flatpak
        // may still keep it for an extension); GL extension never counted.
        assert_eq!(names, vec!["org.gnome.Sdk/x86_64/44"]);
        let def = def_for("flatpak_unused");
        let p = plan_flatpak_with(
            &def,
            &ProcessTable::default(),
            Ok(rts.clone()),
            Ok(used.clone()),
        );
        assert_eq!(p.status, Status::Eligible);
        assert_eq!(p.eligible_bytes(), Some(2_000_000_000));
        assert_eq!(
            p.native_args,
            [
                "uninstall",
                "--system",
                "--unused",
                "-y",
                "--noninteractive"
            ]
        );
        let f = plan_flatpak_with(&def, &ProcessTable::default(), Err("x".into()), Ok(used));
        assert_eq!(f.reason, Some(Reason::VisibilityUnknown));
        assert!(parse_flatpak_runtimes("bad ref\t1 MB\n").is_err());
        assert_eq!(parse_glib_size("12 kB"), Some(12_000));
        assert_eq!(parse_glib_size("7 parsecs"), None);
    }

    #[test]
    fn rpm_kernels_keep_running_and_newest_n() {
        let txt = "5.14.0-362.8.1.el9_3.x86_64\t1700000000\n5.14.0-427.13.1.el9_4.x86_64\t1710000000\n5.14.0-427.20.1.el9_4.x86_64\t1720000000\n5.14.0-503.11.1.el9_5.x86_64\t1730000000\n";
        let k = parse_rpm_kernels(txt).unwrap();
        assert!(parse_rpm_kernels("").is_err());
        assert!(parse_rpm_kernels("x;y\t1\n").is_err());
        assert_eq!(
            parse_installonly_limit("[main]\ngpgcheck=1\ninstallonly_limit=3\n"),
            Some(3)
        );
        assert_eq!(
            parse_installonly_limit("[other]\ninstallonly_limit=9\n"),
            None
        );
        assert_eq!(keep_count(Some(3)), 3);
        assert_eq!(keep_count(Some(0)), 2);
        assert_eq!(keep_count(None), 2);
        // Running the newest: keep 2 newest, remove the two oldest.
        let rm = kernel_removal_set(&k, "5.14.0-503.11.1.el9_5.x86_64", 2).unwrap();
        assert_eq!(
            rm,
            vec![
                "5.14.0-427.13.1.el9_4.x86_64",
                "5.14.0-362.8.1.el9_3.x86_64"
            ]
        );
        // Running the OLDEST: it is never in the removal set.
        let rm = kernel_removal_set(&k, "5.14.0-362.8.1.el9_3.x86_64", 2).unwrap();
        assert_eq!(rm, vec!["5.14.0-427.13.1.el9_4.x86_64"]);
        assert!(!rm.contains(&"5.14.0-362.8.1.el9_3.x86_64".to_string()));
        // Explicit refusal of a set containing the running kernel.
        assert!(refuse_running_kernel(&["a-1.x".into()], "a-1.x").is_err());
        assert!(
            refuse_running_kernel(&[], "").is_err(),
            "unknown running kernel refuses"
        );
        assert!(kernel_removal_set(&k, "", 2).is_err());
        let sizes = parse_kernel_sizes("kernel-core\t5.14.0-427.13.1.el9_4.x86_64\t70000000\nkernel-modules\t5.14.0-427.13.1.el9_4.x86_64\t40000000\nbash\t5.1-1.x86_64\t9\n");
        assert_eq!(
            sizes.get("5.14.0-427.13.1.el9_4.x86_64"),
            Some(&110_000_000)
        );
        let def = def_for("rpm_old_kernels");
        let p = plan_rpm_kernels_with(
            &def,
            &ProcessTable::default(),
            Ok(k.clone()),
            "5.14.0-362.8.1.el9_3.x86_64",
            2,
            &sizes,
            true,
            false,
        );
        assert_eq!(p.status, Status::Eligible);
        assert_eq!(p.eligible_bytes(), Some(110_000_000));
        assert_eq!(
            p.native_args,
            [
                "-y",
                "remove",
                "--oldinstallonly",
                "--setopt=installonly_limit=2"
            ]
        );
        let keep4 = plan_rpm_kernels_with(
            &def,
            &ProcessTable::default(),
            Ok(k.clone()),
            "5.14.0-362.8.1.el9_3.x86_64",
            4,
            &sizes,
            true,
            false,
        );
        assert_eq!(keep4.reason, Some(Reason::Retained));
        let yum = plan_rpm_kernels_with(
            &def,
            &ProcessTable::default(),
            Ok(k),
            "5.14.0-503.11.1.el9_5.x86_64",
            2,
            &sizes,
            false,
            false,
        );
        assert!(yum.report_only && yum.native_program.is_none());
        assert!(yum.manual_hint.contains("package-cleanup"));
    }

    #[test]
    fn pinned_text_and_dpkg_sizes_edge_cases() {
        assert!(text_of("no-such-tool-dux", &[]).is_err());
        if tool("true") {
            assert_eq!(text_of("true", &[]).as_deref(), Ok(""));
        }
        if tool("false") {
            assert!(text_of("false", &[]).unwrap_err().contains("exited 1"));
        }
        // Rows without a tab or with an unreadable size are skipped;
        // multi-arch copies add up.
        let m = parse_dpkg_installed_sizes("no-tab-here\nlibx\t1\nlibx\t2\nliby\tlots\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("libx"), Some(&3072));
        // Read-only dpkg-query: whatever this host has, names are valid.
        assert!(dpkg_installed_sizes()
            .keys()
            .all(|n| pkg::valid_pkg_name(n)));
    }

    #[test]
    fn host_rechecks_refuse_without_their_tools() {
        if !tool("paccache") {
            assert!(!recheck_pacman(&[("foo".into(), Some("foo.pkg".into()))]));
        }
        if !tool("dnf") {
            let def = def_for("dnf_obsolete_preview");
            let p = registry::base_instance_from_def(&def, "/x".into(), "/x".into(), 0);
            assert!(!recheck_dnf_obsolete(&p));
        }
        if !tool("flatpak") {
            assert!(!recheck_flatpak(&[("a/b/c".into(), None)]));
            let (rt, used) = flatpak_lists();
            assert!(rt.is_err() && used.is_err());
        }
        // A kept count that differs from the host's refuses at once.
        let def = def_for("rpm_old_kernels");
        let mut p = registry::base_instance_from_def(&def, "/boot".into(), "/boot".into(), 0);
        p.native_args = vec!["--setopt=installonly_limit=999".into()];
        assert!(!recheck_rpm_kernels(&p));
        // The host's own count: an empty preview is never a superset of a
        // non-empty fresh set, and an empty fresh set refuses too.
        p.native_args = vec![format!("--setopt=installonly_limit={}", kernel_keep())];
        assert!(!recheck_rpm_kernels(&p));
        assert!(kernel_keep() >= 2);
        let _ = running_kernel();
    }

    #[test]
    fn zypper_promotion_needs_eligible_zypper_and_a_size() {
        let def = def_for("zypper_cache_preview");
        let mut p = registry::base_instance_from_def(&def, ZYPP_CACHE.into(), ZYPP_CACHE.into(), 0);
        p.status = Status::Blocked;
        promote_zypper(&mut p, Some((3, 4096)));
        assert!(p.native_program.is_none());
        p.status = Status::Eligible;
        promote_zypper(&mut p, None);
        assert!(p.native_program.is_none(), "no size: stays a preview");
        promote_zypper(&mut p, Some((3, 4096)));
        if tool("zypper") {
            assert_eq!(p.native_program.as_deref(), Some("zypper"));
            assert_eq!(p.eligible_bytes(), Some(4096));
        } else {
            assert!(p.native_program.is_none(), "no zypper: nothing to run");
        }
        let busy = ProcessTable {
            rows: vec![super::super::activity::ProcessRow::test_row(9, 0, "zypper")],
            ..Default::default()
        };
        assert!(zypper_busy(&busy));
        let rpm = ProcessTable {
            rows: vec![super::super::activity::ProcessRow::test_row(9, 0, "rpm")],
            ..Default::default()
        };
        assert!(zypper_busy(&rpm));
    }

    #[test]
    fn refusals_of_dnf_yum_flatpak_and_kernel_plans() {
        // dnf: not eligible or empty → untouched; an unreadable version blocks.
        let def = def_for("dnf_obsolete_preview");
        let mut p = registry::base_instance_from_def(&def, "/x".into(), "/x".into(), 0);
        promote_dnf_obsolete(&mut p, &|_| panic!("no packages, no test"));
        assert!(p.native_program.is_none());
        p.packages = vec![("foo.x86_64".into(), None)];
        promote_dnf_obsolete(&mut p, &|_| Ok(()));
        assert_eq!(p.status, Status::Blocked);
        assert_eq!(p.reason, Some(Reason::VisibilityUnknown));

        // yum: no cache folder, unknown size.
        let def = def_for("yum_clean");
        let t = ProcessTable::default();
        let none = Path::new("/nonexistent-dux-yum");
        assert_eq!(
            plan_yum_clean_with(&def, &t, none, true, false, Some((1, 1 << 30)), false).reason,
            Some(Reason::MissingMarker)
        );
        let tmp = std::env::temp_dir();
        let u = plan_yum_clean_with(&def, &t, &tmp, true, false, None, false);
        assert_eq!(u.status, Status::Blocked);
        assert_eq!(u.reason, Some(Reason::VisibilityUnknown));
        assert_eq!(
            plan_yum_clean_with(&def, &t, &tmp, true, false, Some((0, 1 << 30)), false).reason,
            Some(Reason::Retained)
        );

        // flatpak: app list unreadable, nothing unused, bad rows.
        assert!(parse_flatpak_app_runtimes("not a ref\n").is_err());
        assert!(parse_flatpak_runtimes("org.a.B/x86_64/1\n").is_err());
        assert!(parse_flatpak_runtimes("org.a.B/x86_64/1\tmany\n").is_err());
        assert_eq!(parse_glib_size("900 bytes"), Some(900));
        assert_eq!(parse_glib_size("2,5 MB"), Some(2_500_000));
        assert_eq!(parse_glib_size("1 TB"), Some(1_000_000_000_000));
        assert_eq!(parse_glib_size("-1 MB"), None);
        let def = def_for("flatpak_unused");
        let e = plan_flatpak_with(&def, &t, Ok(vec![]), Err("x".into()));
        assert_eq!(e.reason, Some(Reason::VisibilityUnknown));
        let r = plan_flatpak_with(&def, &t, Ok(vec![]), Ok(BTreeSet::new()));
        assert_eq!(r.status, Status::Blocked);
        assert_eq!(r.reason, Some(Reason::Retained));

        // Kernels: config lines outside key=value, keep 0, errors, locks.
        assert_eq!(
            parse_installonly_limit("[main]\n# comment\ninstallonly_limit = 4\n"),
            Some(4)
        );
        assert!(parse_rpm_kernels("5.1-1.x86_64\tsoon\n").is_err());
        assert!(parse_rpm_kernels("no tab\n").is_err());
        let k = parse_rpm_kernels("5.1-1.x86_64\t1\n5.2-1.x86_64\t2\n5.3-1.x86_64\t3\n").unwrap();
        assert!(kernel_removal_set(&k, "5.3-1.x86_64", 0).is_err());
        let def = def_for("rpm_old_kernels");
        let sizes = BTreeMap::new();
        let err = plan_rpm_kernels_with(
            &def,
            &t,
            Err("rpm failed".into()),
            "5.3-1.x86_64",
            2,
            &sizes,
            true,
            false,
        );
        assert_eq!(err.reason, Some(Reason::VisibilityUnknown));
        assert!(err.manual_hint.contains("rpm failed"));
        let unknown = plan_rpm_kernels_with(&def, &t, Ok(k.clone()), "", 2, &sizes, true, false);
        assert_eq!(unknown.reason, Some(Reason::PolicyDenied));
        let locked = plan_rpm_kernels_with(&def, &t, Ok(k), "5.3-1.x86_64", 2, &sizes, true, true);
        assert_eq!(locked.reason, Some(Reason::LockHeld));
    }
}
