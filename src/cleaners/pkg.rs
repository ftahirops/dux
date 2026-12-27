//! APT and Pacman previews (C08). Fixed argv, trusted executable resolution,
//! pinned `LC_ALL=C` environment, bounded output and strict grammar parsers.
//! Package autoremove is report-only in milestones 1.2–1.3.

use super::activity::{self, LockProbe};
use crate::util::CommandExt;
use std::collections::{BTreeSet, HashSet};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CAP: usize = 16 << 20;

pub fn is_trusted_binary_meta(m: &std::fs::Metadata) -> bool {
    m.is_file()
        && m.uid() == 0
        && m.permissions().mode() & 0o022 == 0
        && m.permissions().mode() & 0o111 != 0
}

pub fn trusted_tool(name: &str) -> Option<PathBuf> {
    if name.contains('/') || name.is_empty() {
        return None;
    }
    let p = crate::util::which(name)?;
    let m = std::fs::metadata(&p).ok()?;
    is_trusted_binary_meta(&m).then_some(p)
}

/// Run a package tool with fixed args, cleared environment, pinned C locale
/// and hardened PATH. Refuses timeouts and stdout cap truncation.
pub fn run_pinned(
    name: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<crate::util::CappedOutput, String> {
    trusted_tool(name)
        .ok_or_else(|| format!("{name} is not installed in a trusted system directory"))?;
    let mut cmd = crate::util::command(name);
    cmd.args(args)
        .env_clear()
        .env("PATH", crate::util::SAFE_PATH)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env("HOME", "/root")
        .current_dir("/");
    let co = cmd
        .capped_output(timeout, CAP)
        .map_err(|e| format!("running {name} failed: {e}"))?;
    if co.timed_out {
        return Err(format!("{name} timed out after {}s", timeout.as_secs()));
    }
    if co.stdout.len() >= CAP {
        return Err(format!(
            "{name} simulation output exceeded cap (refusing partial parse)"
        ));
    }
    Ok(co)
}

pub fn valid_pkg_name(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageChange {
    pub name: String,
    pub version: Option<String>,
}

fn valid_ver(v: &str) -> bool {
    !v.is_empty()
        && !v
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '[' || c == ']')
}

/// Strict `LC_ALL=C` parser for APT simulation removals (`Remv` lines).
/// Malformed `Remv` lines or unknown capitalized action tokens fail closed.
pub fn parse_apt_removals(stdout: &str) -> Result<Vec<PackageChange>, String> {
    parse_apt_lines(stdout, &["Remv"])
}

/// Strict parser for APT `autoclean` simulated archive deletions (`Del` lines,
/// plus `Remv` if present — callers combine/dedup as needed).
pub fn parse_apt_autoclean(stdout: &str) -> Result<Vec<PackageChange>, String> {
    parse_apt_lines(stdout, &["Del", "Remv"])
}

const ALLOWED_UPPER_PREFIXES: &[&str] = &[
    "Remv ",
    "Del ",
    "Conf ",
    "Inst ",
    "NOTE:",
    "Reading ",
    "Building ",
    "The following",
    "0 upgraded,",
    "Need to get",
    "After this",
    "Do you want",
    "Get:",
    "Fetched",
    "WARNING:",
    "Package ",
    "This package",
    "It is ",
    "Some packages",
    "The following packages have been kept back:",
];

fn parse_apt_lines(stdout: &str, verbs: &[&str]) -> Result<Vec<PackageChange>, String> {
    let mut out: Vec<PackageChange> = Vec::new();
    let mut seen: HashSet<(String, Option<String>)> = HashSet::new();
    for raw in stdout.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((verb, rest)) = line.split_once(' ') else {
            if line.bytes().next().is_some_and(|b| b.is_ascii_uppercase()) {
                return Err(format!(
                    "unrecognized simulation line (single token): {:.40}",
                    line
                ));
            }
            continue;
        };
        if verbs.contains(&verb) {
            if rest.trim().is_empty() {
                return Err(format!("{verb} line with missing package name"));
            }
            let (name, tail) = match rest.split_once(char::is_whitespace) {
                Some((n, t)) => (n, t.trim()),
                None => (rest.trim(), ""),
            };
            if !valid_pkg_name(name) {
                return Err(format!("invalid package name in {verb} line: {name:.60}"));
            }
            let mut version = None;
            if !tail.is_empty() {
                if let Some(after_open) = tail.strip_prefix('[') {
                    let Some((ver, after_bracket)) = after_open.split_once(']') else {
                        return Err(format!("unclosed version bracket in {verb} line"));
                    };
                    if !valid_ver(ver) {
                        return Err(format!("invalid version in {verb} line"));
                    }
                    version = Some(ver.to_string());
                    let t2 = after_bracket.trim();
                    if !t2.is_empty() {
                        let ok_tail = if verb == "Remv" {
                            t2.starts_with('(') && t2.ends_with(')')
                        } else {
                            (verb == "Del") && t2.starts_with('[') && t2.ends_with(']')
                        };
                        if !ok_tail {
                            return Err(format!("unexpected trailing text in {verb} line"));
                        }
                    }
                } else if verb == "Del" {
                    // `Del pkg ver [size]` form: first bare token is version.
                    let (ver, after) = match tail.split_once(char::is_whitespace) {
                        Some((v, r)) => (v, r.trim()),
                        None => (tail, ""),
                    };
                    if !valid_ver(ver) || ver.starts_with('(') {
                        return Err(format!("invalid bare version in {verb} line"));
                    }
                    version = Some(ver.to_string());
                    if !after.is_empty() && !(after.starts_with('[') && after.ends_with(']')) {
                        return Err(format!("unexpected trailing text in {verb} line"));
                    }
                } else if tail.starts_with('(') && tail.ends_with(')') {
                    // Parenthesized note without version — allowed for Remv.
                } else {
                    return Err(format!("unexpected tail in {verb} line"));
                }
            }
            if out.len() >= 100_000 {
                return Err("simulation exceeds 100000 package changes".into());
            }
            if seen.insert((name.to_string(), version.clone())) {
                out.push(PackageChange {
                    name: name.to_string(),
                    version,
                });
            }
        } else if line.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
            && !ALLOWED_UPPER_PREFIXES.iter().any(|p| line.starts_with(p))
            && verb != "Conf"
            && verb != "Inst"
            && verb != "Del"
            && verb != "Remv"
        {
            return Err(format!("unknown capitalized simulation token `{verb}`"));
        }
    }
    Ok(out)
}

/// Strict tab-separated `${Package}\t${Essential}\t${Priority}` table parser.
/// Collects packages that are Essential: yes or Priority: required.
pub fn parse_dpkg_status_table(text: &str) -> Result<BTreeSet<String>, String> {
    let mut set = BTreeSet::new();
    for (idx, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 3 || !valid_pkg_name(f[0]) {
            return Err(format!("malformed dpkg-query line {}", idx + 1));
        }
        if f[1] == "yes" || f[2] == "required" {
            set.insert(f[0].to_string());
        }
    }
    Ok(set)
}

pub fn running_kernel_package() -> String {
    // SAFETY: uname writes into a fixed-size zeroed buffer.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    let mut rel = String::new();
    if unsafe { libc::uname(&mut u) } == 0 {
        let bytes: Vec<u8> = u
            .release
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        rel = String::from_utf8_lossy(&bytes).into_owned();
    }
    format!("linux-image-{rel}")
}

pub fn load_dpkg_forbidden() -> Result<BTreeSet<String>, String> {
    let out = run_pinned(
        "dpkg-query",
        &["-W", "-f=${Package}\t${Essential}\t${Priority}\n"],
        Duration::from_secs(30),
    )?;
    if !out.status.success() {
        return Err(format!(
            "dpkg-query failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text =
        String::from_utf8(out.stdout).map_err(|_| "dpkg-query output not UTF-8".to_string())?;
    let mut set = parse_dpkg_status_table(&text)?;
    set.insert(running_kernel_package());
    Ok(set)
}

pub fn load_protected_packages(path: &Path) -> Result<BTreeSet<String>, String> {
    if !path.exists() {
        return Ok(BTreeSet::new());
    }
    let m = std::fs::metadata(path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if !is_trusted_file_meta(&m) {
        return Err(format!(
            "{} is not a trusted root-owned non-writable file",
            path.display()
        ));
    }
    let t = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut s = BTreeSet::new();
    for line in t.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if !valid_pkg_name(l) && !valid_rpm_name(l) {
            return Err(format!("invalid protected package name `{l}`"));
        }
        s.insert(l.to_string());
    }
    Ok(s)
}

fn is_trusted_file_meta(m: &std::fs::Metadata) -> bool {
    m.is_file() && m.uid() == 0 && m.permissions().mode() & 0o022 == 0
}

/// Reject removals touching essential/required, protected or any kernel
/// packages (running or fallback — C08 policy).
pub fn screen_removals(
    pkgs: &[PackageChange],
    essential_required: &BTreeSet<String>,
    protected: &BTreeSet<String>,
) -> Result<(), Vec<String>> {
    let mut reasons = Vec::new();
    for p in pkgs {
        if essential_required.contains(&p.name) {
            reasons.push(format!("{} is essential or required priority", p.name));
        }
        if protected.contains(&p.name) {
            reasons.push(format!("{} is on the protected package list", p.name));
        }
        if p.name.starts_with("linux-image-")
            || p.name.starts_with("linux-modules-")
            || p.name.starts_with("linux-headers-")
        {
            reasons.push(format!(
                "kernel package {} is never autoremoved by dux",
                p.name
            ));
        }
    }
    reasons.sort();
    reasons.dedup();
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons)
    }
}

/// Package manager lock files checked with non-blocking flock probes.
pub fn apt_locks_busy() -> (bool, Option<&'static str>) {
    let mut held = false;
    for p in [
        "/var/lib/dpkg/lock-frontend",
        "/var/lib/dpkg/lock",
        "/var/cache/apt/archives/lock",
    ] {
        match activity::probe_lock(Path::new(p)) {
            LockProbe::Held => held = true,
            LockProbe::Unknown => {
                return (
                    false,
                    Some("lock probe could not verify package lock safety"),
                )
            }
            LockProbe::Free => {}
        }
    }
    (held, None)
}

pub fn simulate_apt(subcommand: &str) -> Result<Vec<PackageChange>, String> {
    if subcommand != "autoclean" && subcommand != "autoremove" {
        return Err("unsupported apt simulation verb".into());
    }
    let (locked, lock_unknown) = apt_locks_busy();
    if let Some(reason) = lock_unknown {
        return Err(reason.into());
    }
    if locked {
        return Err("package manager lock is held by an active transaction".into());
    }
    let args = [
        "-s",
        "-o",
        "Debug::NoLocking=1",
        "-o",
        "APT::Color=0",
        subcommand,
    ];
    let out = run_pinned("apt-get", &args, Duration::from_secs(30))?;
    if !out.status.success() {
        return Err(format!(
            "apt-get simulation exited {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8(out.stdout).map_err(|_| "apt-get stdout not UTF-8".to_string())?;
    if subcommand == "autoclean" {
        parse_apt_autoclean(&text)
    } else {
        parse_apt_removals(&text)
    }
}

/// Attribute allocated archive bytes in `archives_dir` to simulated package
/// names by `<name>_*.deb` filename prefix (never parses localized size text).
pub fn archive_sizes_for_packages(
    archives_dir: &Path,
    pkgs: &[PackageChange],
) -> std::collections::HashMap<String, u64> {
    use std::os::unix::fs::MetadataExt;
    let mut out: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for p in pkgs {
        out.entry(p.name.clone()).or_insert(0);
    }
    let Ok(rd) = std::fs::read_dir(archives_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".deb") {
            continue;
        }
        let Some((pkg, _)) = name.split_once('_') else {
            continue;
        };
        // Apt may percent-encode ':' as %3a in filename; package part has none.
        if !out.contains_key(pkg) {
            continue;
        }
        if let Ok(m) = std::fs::symlink_metadata(entry.path()) {
            if m.file_type().is_file() {
                let b = m.blocks().saturating_mul(512);
                let cur = out.get_mut(pkg).unwrap();
                *cur = cur.saturating_add(b);
            }
        }
    }
    out
}

fn is_pkg_tar_archive(path_str: &str) -> bool {
    let Some(pos) = path_str.find(".pkg.tar") else {
        return false;
    };
    if path_str.rfind(".pkg.tar") != Some(pos) {
        return false;
    }
    let after = &path_str[pos + ".pkg.tar".len()..];
    let b = after.as_bytes();
    b.len() >= 2 && b[0] == b'.' && b[1..].iter().all(|c| c.is_ascii_alphanumeric())
}

/// Pacman `paccache` path parser: absolute paths under the cache directory
/// only; rejects `..` traversal, whitespace, control chars and non-package files.
pub fn parse_paccache_paths(stdout: &str, cache_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let l = line.trim_end_matches('\r');
        if l.trim().is_empty() {
            continue;
        }
        if l.trim() != l || l.chars().any(char::is_control) || l.contains(' ') {
            return Err(format!(
                "paccache line has unexpected whitespace/control chars: {l:.80}"
            ));
        }
        let p = Path::new(l);
        if !p.is_absolute() || !p.starts_with(cache_dir) || p == cache_dir {
            return Err(format!("paccache path outside cache directory: {l:.80}"));
        }
        if l.split('/').any(|c| c == "..") || !is_pkg_tar_archive(l) {
            return Err(format!("paccache unexpected path entry: {l:.80}"));
        }
        if out.len() >= 100_000 {
            return Err("paccache output exceeds 100000 candidate paths".into());
        }
        if !out.contains(&p.to_path_buf()) {
            out.push(p.to_path_buf());
        }
    }
    Ok(out)
}

/// Parse real `paccache -d -k 2 -vv --nocolor` stdout (verified against
/// pacman-contrib 1.13.1 on Arch Linux): optional `==> Candidate packages:`
/// header, absolute package paths, blank lines, and exact footer
/// `==> finished dry run: N candidates (disk space saved: ...)`.
/// The footer candidate count N MUST equal the number of parsed paths.
pub fn parse_paccache_report(stdout: &str, cache_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut path_lines = String::new();
    let mut saw_footer: Option<usize> = None;
    let mut saw_header = false;
    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        if line == "==> Candidate packages:" {
            if saw_header || saw_footer.is_some() || !path_lines.is_empty() {
                return Err("unexpected duplicate paccache header".into());
            }
            saw_header = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("==> finished dry run: ") {
            if saw_footer.is_some() {
                return Err("duplicate paccache footer".into());
            }
            let Some((num_s, tail)) = rest.split_once(' ') else {
                return Err("malformed paccache footer".into());
            };
            let n: usize = num_s
                .parse()
                .map_err(|_| "non-integer paccache candidate count".to_string())?;
            if !tail.starts_with("candidates (disk space saved: ") || !tail.ends_with(')') {
                return Err(format!("unexpected paccache footer text: {line:.100}"));
            }
            saw_footer = Some(n);
            continue;
        }
        if line.starts_with("==>") || line.starts_with("Error") {
            return Err(format!("unknown paccache control line: {line:.100}"));
        }
        if saw_footer.is_some() {
            return Err("paccache path after summary footer".into());
        }
        path_lines.push_str(line);
        path_lines.push('\n');
    }
    let paths = parse_paccache_paths(&path_lines, cache_dir)?;
    match saw_footer {
        Some(n) if n == paths.len() => Ok(paths),
        Some(n) => Err(format!(
            "paccache footer count {n} disagrees with parsed path count {}",
            paths.len()
        )),
        None if paths.is_empty() => Ok(paths),
        None => Err("paccache output missing summary footer".into()),
    }
}

pub fn run_paccache_dry_run(cache_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let Some(cs) = cache_dir.to_str() else {
        return Err("pacman cache directory path is not UTF-8".into());
    };
    let out = run_pinned(
        "paccache",
        &["-d", "-k", "2", "-vv", "--nocolor", "-c", cs],
        Duration::from_secs(30),
    )?;
    if !out.status.success() {
        return Err(format!(
            "paccache exited {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text =
        String::from_utf8(out.stdout).map_err(|_| "paccache stdout not UTF-8".to_string())?;
    parse_paccache_report(&text, cache_dir)
}

/// Extract package name from `<name>-<ver>-<rel>-<arch>.pkg.tar.<ext>`.
pub fn arch_pkg_name_from_filename(file_name: &str) -> Option<String> {
    let mut stem = file_name.to_string();
    for suf in [
        ".pkg.tar.zst",
        ".pkg.tar.xz",
        ".pkg.tar.gz",
        ".pkg.tar.bz2",
        ".pkg.tar",
    ] {
        if let Some(s) = file_name.strip_suffix(suf) {
            stem = s.to_string();
            break;
        }
    }
    if stem == file_name {
        return None;
    }
    let mut cut = stem.as_str();
    for _ in 0..3 {
        let pos = cut.rfind('-')?;
        cut = &cut[..pos];
    }
    if !arch_pkg_name_valid(cut) {
        return None;
    }
    Some(cut.to_string())
}

fn arch_pkg_name_valid(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && !s.starts_with(['-', '.', '+'])
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-' | b'@'))
}

/// Pure keep-≥2-versions verification for a Pacman removal candidate list.
/// `cache_files` is every package archive present in the cache directory.
/// For every package with candidates, remaining versions after removal must
/// be ≥ min(2, total_versions_present) and candidates must belong to the set.
pub fn verify_pacman_keep_two(
    cache_files: &[PathBuf],
    candidates: &[PathBuf],
) -> Result<(), String> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut groups: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    for p in cache_files {
        let Some(name) = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(arch_pkg_name_from_filename)
        else {
            continue;
        };
        groups.entry(name).or_default().insert(p.clone());
    }
    let mut by_pkg: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    for c in candidates {
        let fname = c
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "candidate filename not UTF-8".to_string())?;
        let pkg = arch_pkg_name_from_filename(fname)
            .ok_or_else(|| format!("candidate is not an arch package archive: {fname}"))?;
        by_pkg.entry(pkg).or_default().insert(c.clone());
    }
    for (pkg, remove_set) in &by_pkg {
        let present = groups.get(pkg);
        let total = present.map(|s| s.len()).unwrap_or(0);
        for c in remove_set {
            if !present.is_some_and(|s| s.contains(c)) {
                return Err(format!("candidate {} is not in cache set", c.display()));
            }
        }
        if remove_set.len() > total {
            return Err(format!("remove count exceeds present count for {pkg}"));
        }
        let remaining = total - remove_set.len();
        let must_keep = total.min(2);
        if remaining < must_keep {
            return Err(format!(
                "{pkg} would drop to {remaining} cached versions (must keep at least {must_keep})"
            ));
        }
    }
    Ok(())
}

pub fn pacman_lock_busy() -> (bool, bool) {
    match activity::probe_lock(Path::new("/var/lib/pacman/db.lck")) {
        LockProbe::Free => (false, false),
        LockProbe::Held => (true, false),
        LockProbe::Unknown => (false, true),
    }
}

pub fn valid_rpm_name(s: &str) -> bool {
    (1..=200).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn valid_rpm_arch(s: &str) -> bool {
    (2..=16).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn valid_repo_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Strict `LC_ALL=C` parser for `dnf -q --cacheonly list --obsoletes` (verified
/// on Fedora 43 / DNF5 5.2.17):
/// - first line: `Obsoleting packages`
/// - unindented lines: `<obsoleting name.arch> <evr> <repo>` (NOT removed)
/// - indented lines: `<installed obsoleted name.arch> <evr> <repo-id>` (the
///   installed packages that removal would affect; deduplicated by name.arch + evr).
///
/// Any malformed line fails closed.
pub fn parse_dnf_obsoletes(stdout: &str) -> Result<Vec<PackageChange>, String> {
    let mut out: Vec<PackageChange> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut header_ok = false;
    for raw in stdout.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        if !header_ok {
            if line != "Obsoleting packages" {
                return Err(format!(
                    "dnf obsoletes output missing expected header, got {:.80}",
                    line
                ));
            }
            header_ok = true;
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let body = line.trim();
        let fields: Vec<&str> = body.split_whitespace().collect();
        if fields.len() != 3 {
            return Err(format!(
                "dnf obsoletes line does not have 3 fields: {:.100}",
                line
            ));
        }
        let Some((name, arch)) = fields[0].rsplit_once('.') else {
            return Err(format!(
                "dnf package token missing .arch: {:.60}",
                fields[0]
            ));
        };
        if !valid_rpm_name(name)
            || !valid_rpm_arch(arch)
            || !valid_ver(fields[1])
            || !valid_repo_token(fields[2])
        {
            return Err(format!("dnf package fields invalid: {:.100}", body));
        }
        if indented {
            let key = (format!("{name}.{arch}"), fields[1].to_string());
            if seen.insert(key) {
                if out.len() >= 100_000 {
                    return Err("dnf obsoletes exceeds 100000 packages".into());
                }
                out.push(PackageChange {
                    name: format!("{name}.{arch}"),
                    version: Some(fields[1].to_string()),
                });
            }
        }
    }
    if !header_ok {
        return Err("dnf obsoletes output empty (missing header)".into());
    }
    Ok(out)
}

/// Strict `name.arch\t<size>` parser for fixed-argv `rpm -qa --qf` output.
pub fn parse_rpm_qa_sizes(text: &str) -> Result<std::collections::BTreeMap<String, u64>, String> {
    let mut map = std::collections::BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Some((na, size_s)) = line.split_once('\t') else {
            return Err("rpm query line missing tab separator".into());
        };
        let Some((name, arch)) = na.rsplit_once('.') else {
            return Err("rpm query name missing .arch".into());
        };
        let size: u64 = size_s
            .parse()
            .map_err(|_| "rpm query size is not a non-negative integer".to_string())?;
        // rpm -qa always emits pseudo-entries `gpg-pubkey.(none)\t0` (keyring
        // headers, not size-bearing packages): skip them explicitly rather
        // than failing the whole installed-size table.
        if name == "gpg-pubkey" && arch == "(none)" {
            continue;
        }
        if !valid_rpm_name(name) || !valid_rpm_arch(arch) {
            return Err("rpm query name/arch invalid".into());
        }
        map.insert(format!("{name}.{arch}"), size);
    }
    Ok(map)
}

pub fn rpm_installed_sizes() -> Result<std::collections::BTreeMap<String, u64>, String> {
    let out = run_pinned(
        "rpm",
        &["-qa", "--qf", "%{NAME}.%{ARCH}\t%{SIZE}\n"],
        Duration::from_secs(30),
    )?;
    if !out.status.success() {
        return Err("rpm -qa failed".into());
    }
    let text = String::from_utf8(out.stdout).map_err(|_| "rpm stdout not UTF-8".to_string())?;
    parse_rpm_qa_sizes(&text)
}

pub fn simulate_dnf_obsoletes() -> Result<Vec<PackageChange>, String> {
    let out = run_pinned(
        "dnf",
        &["-q", "--cacheonly", "list", "--obsoletes"],
        Duration::from_secs(30),
    )?;
    if !out.status.success() {
        return Err(format!(
            "dnf list --obsoletes exited {}",
            out.status.code().unwrap_or(-1)
        ));
    }
    let text = String::from_utf8(out.stdout).map_err(|_| "dnf stdout not UTF-8".to_string())?;
    parse_dnf_obsoletes(&text)
}

pub fn rpm_base_name(pkg_name_arch: &str) -> &str {
    pkg_name_arch
        .rsplit_once('.')
        .map(|(n, _)| n)
        .unwrap_or(pkg_name_arch)
}

/// Screen RPM obsolete packages: refuse core/essential RPM names, kernel
/// packages and admin-protected package names (C08 safety boundary).
pub fn screen_rpm_removals(
    pkgs: &[PackageChange],
    protected: &BTreeSet<String>,
) -> Result<(), Vec<String>> {
    const ESSENTIAL_RPM: &[&str] = &[
        "glibc",
        "bash",
        "coreutils",
        "systemd",
        "systemd-libs",
        "rpm",
        "rpm-libs",
        "libdnf5",
        "librepo",
        "dnf",
        "dnf5",
        "setup",
        "filesystem",
        "gawk",
        "grep",
        "sed",
        "util-linux",
        "util-linux-core",
        "libselinux",
        "openssl-libs",
        "zlib",
    ];
    let mut reasons = Vec::new();
    for p in pkgs {
        let base = rpm_base_name(&p.name);
        if ESSENTIAL_RPM.contains(&base) {
            reasons.push(format!("{} is a core system package", p.name));
        }
        if base == "kernel" || base.starts_with("kernel-") {
            reasons.push(format!("kernel package {} is never removed by dux", p.name));
        }
        if protected.contains(base) || protected.contains(&p.name) {
            reasons.push(format!("{} is on the protected package list", p.name));
        }
    }
    reasons.sort();
    reasons.dedup();
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(reasons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_remv_parser_accepts_valid_and_rejects_malformed() {
        let good = concat!(
            "NOTE: This is only a simulation!\n",
            "Reading package lists...\n",
            "The following packages will be REMOVED:\n",
            "  libfoo bar\n",
            "Remv libfoo [1.2-3]\n",
            "Remv bar [1:2.0-1ubuntu1] (extra note)\n",
            "Remv baz [0:1.0]\n",
            "Conf libfoo (1.2-3 Debian [amd64])\n",
        );
        let v = parse_apt_removals(good).unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].name, "libfoo");
        assert_eq!(v[0].version.as_deref(), Some("1.2-3"));
        assert_eq!(v[1].version.as_deref(), Some("1:2.0-1ubuntu1"));

        for bad in [
            "Remv ../etc/passwd [1.0]\n",
            "Remv BadPkg [1.0]\n",
            "Remv foo [unclosed\n",
            "Remv \n",
            "WeirdThing remove foo\n",
            "Remv goodpkg\nBadLocalizedCapital [x]\n",
        ] {
            assert!(parse_apt_removals(bad).is_err(), "accepted: {bad}");
        }
        // Plain `Remv pkg` without version is valid.
        assert_eq!(
            parse_apt_removals("Remv plainpkg\n").unwrap()[0].version,
            None
        );
    }

    #[test]
    fn del_autoclean_parser_handles_common_apt_formats() {
        let s = "Del libfoo 1.2-3 [123 kB]\nDel bar [2.0-1] [45 kB]\n";
        let v = parse_apt_autoclean(s).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].version.as_deref(), Some("1.2-3"));
        assert_eq!(v[1].version.as_deref(), Some("2.0-1"));
    }

    #[test]
    fn dpkg_table_and_removal_screening() {
        let t = "libc6\tyes\trequired\nvim\tno\toptional\nlinux-image-6.8.0-1-generic\tno\toptional\nweirdpkg\tyes\trequired\n";
        let f = parse_dpkg_status_table(t).unwrap();
        assert!(f.contains("libc6") && f.contains("weirdpkg") && !f.contains("vim"));
        assert!(parse_dpkg_status_table("badpkg yes required\n").is_err());
        assert!(parse_dpkg_status_table("../evil\tyes\trequired\n").is_err());

        let prot = BTreeSet::from(["my-protected".to_string()]);
        let ok = vec![PackageChange {
            name: "liboldthing".into(),
            version: Some("1".into()),
        }];
        assert!(screen_removals(&ok, &f, &prot).is_ok());

        for banned in [
            "libc6",
            "my-protected",
            "linux-image-6.8.0-2-generic",
            "linux-modules-extra-6.8",
        ] {
            let pk = vec![PackageChange {
                name: banned.into(),
                version: None,
            }];
            assert!(
                screen_removals(&pk, &f, &prot).is_err(),
                "{banned} must be refused"
            );
        }
    }

    #[test]
    fn trusted_binary_and_archive_attribution() {
        // /bin/sh or /usr/bin/apt-get in system dirs are root-owned 0755.
        let m = std::fs::metadata("/bin/sh").unwrap();
        assert!(is_trusted_binary_meta(&m));
        assert!(trusted_tool("../sh").is_none());
        assert!(trusted_tool("nonexistent-tool-xyz-123").is_none());

        let d = std::env::temp_dir().join(format!("dux-pkg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("foo_1.0_amd64.deb"), vec![b'x'; 8192]).unwrap();
        std::fs::write(d.join("other_1.0_amd64.deb"), vec![b'x'; 8192]).unwrap();
        let m0 = std::fs::metadata(d.join("foo_1.0_amd64.deb")).unwrap();
        let pk = vec![PackageChange {
            name: "foo".into(),
            version: None,
        }];
        let map = archive_sizes_for_packages(&d, &pk);
        assert_eq!(map.get("foo").copied(), Some(m0.blocks() * 512));
        assert!(!map.contains_key("other"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn paccache_parser_strict_paths() {
        let ok = "/var/cache/pacman/pkg/linux-6.1-1-x86_64.pkg.tar.zst\n";
        assert_eq!(
            parse_paccache_paths(ok, Path::new("/var/cache/pacman/pkg"))
                .unwrap()
                .len(),
            1
        );
        assert!(parse_paccache_paths("/etc/passwd\n", Path::new("/var/cache/pacman/pkg")).is_err());
        assert!(parse_paccache_paths(
            "/var/cache/pacman/pkg/../secret\n",
            Path::new("/var/cache/pacman/pkg")
        )
        .is_err());
        assert!(
            parse_paccache_paths("relative.pkg.tar.zst\n", Path::new("/var/cache/pacman/pkg"))
                .is_err()
        );

        // Real captured pacman-contrib 1.13.1 `-d -k 2 -vv --nocolor` output.
        let real = "==> Candidate packages:\n/var/cache/pacman/pkg/linux-6.1-1-x86_64.pkg.tar.zst\n/var/cache/pacman/pkg/linux-6.2-1-x86_64.pkg.tar.zst\n\n==> finished dry run: 2 candidates (disk space saved: 0 B)\n";
        let cd = Path::new("/var/cache/pacman/pkg");
        assert_eq!(parse_paccache_report(real, cd).unwrap().len(), 2);
        // Footer count mismatch must fail closed.
        let wrong = real.replace("2 candidates", "1 candidates");
        assert!(parse_paccache_report(&wrong, cd).is_err());
        // Localized / injected summary header rejected.
        assert!(parse_paccache_report(
            "==> Candidatos:\n/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n",
            cd
        )
        .is_err());
        // Outside path even if footer agrees fails closed.
        assert!(parse_paccache_report(
            "==> Candidate packages:\n/etc/cron.d/a-1-1-x86_64.pkg.tar.zst\n\n==> finished dry run: 1 candidates (disk space saved: 1 B)\n",
            cd
        )
        .is_err());
    }

    #[test]
    fn pacman_keep_two_and_package_name_verification() {
        let mk = |s: &str| PathBuf::from("/var/cache/pacman/pkg").join(s);
        assert_eq!(
            arch_pkg_name_from_filename("linux-6.1-1-x86_64.pkg.tar.zst").as_deref(),
            Some("linux")
        );
        assert_eq!(
            arch_pkg_name_from_filename("my-lib++-1.2-3-x86_64.pkg.tar.zst").as_deref(),
            Some("my-lib++")
        );
        assert!(arch_pkg_name_from_filename("not-a-package.txt").is_none());

        let all = vec![
            mk("linux-6.1-1-x86_64.pkg.tar.zst"),
            mk("linux-6.2-1-x86_64.pkg.tar.zst"),
            mk("linux-6.3-1-x86_64.pkg.tar.zst"),
            mk("linux-6.4-1-x86_64.pkg.tar.zst"),
            mk("solo-1.0-1-x86_64.pkg.tar.zst"),
        ];
        // Removing 2 of 4 keeps 2 -> Ok.
        let ok_rm = vec![
            mk("linux-6.1-1-x86_64.pkg.tar.zst"),
            mk("linux-6.2-1-x86_64.pkg.tar.zst"),
        ];
        assert!(verify_pacman_keep_two(&all, &ok_rm).is_ok());
        // Removing 3 of 4 keeps 1 -> refuse.
        let bad_rm = vec![
            mk("linux-6.1-1-x86_64.pkg.tar.zst"),
            mk("linux-6.2-1-x86_64.pkg.tar.zst"),
            mk("linux-6.3-1-x86_64.pkg.tar.zst"),
        ];
        assert!(verify_pacman_keep_two(&all, &bad_rm).is_err());
        // Removing the ONLY cached version of solo -> refuse.
        assert!(verify_pacman_keep_two(&all, &[mk("solo-1.0-1-x86_64.pkg.tar.zst")]).is_err());
        // Candidate outside cache set -> refuse.
        assert!(
            verify_pacman_keep_two(&all, &[PathBuf::from("/tmp/fake-1-1-x86_64.pkg.tar.zst")])
                .is_err()
        );
    }

    #[test]
    fn dnf_obsoletes_strict_parser_and_rpm_screening() {
        let real = concat!(
            "Obsoleting packages\n",
            "gnupg2.x86_64                           2.4.9-5.fc43    updates\n",
            "    gnupg2.x86_64                       2.4.8-4.fc43    0853d1013d5f4fe6901181b2cbe23df5\n",
            "gnupg2-g13.x86_64                       2.4.9-5.fc43    updates\n",
            "    gnupg2.x86_64                       2.4.8-4.fc43    0853d1013d5f4fe6901181b2cbe23df5\n",
            "    libX11.x86_64                       1.8.10-1.fc43   1234abcd\n",
        );
        let v = parse_dnf_obsoletes(real).unwrap();
        assert_eq!(
            v.len(),
            2,
            "dedup same installed package and ignore unindented obsoleting lines"
        );
        assert_eq!(v[0].name, "gnupg2.x86_64");
        assert_eq!(v[1].name, "libX11.x86_64");

        assert!(parse_dnf_obsoletes("Wrong header\n").is_err());
        assert!(parse_dnf_obsoletes("").is_err());
        assert!(parse_dnf_obsoletes("Obsoleting packages\n  badline onlyone\n").is_err());
        assert!(parse_dnf_obsoletes("Obsoleting packages\n  ../evil.x86_64 1.0 repo\n").is_err());
        assert!(parse_dnf_obsoletes("Obsoleting packages\n")
            .unwrap()
            .is_empty());

        let sizes =
            parse_rpm_qa_sizes("glibc.x86_64\t123456\ngpg-pubkey.(none)\t0\nkernel.x86_64\t9999\n")
                .unwrap();
        assert_eq!(sizes.get("glibc.x86_64"), Some(&123456));
        assert!(!sizes.contains_key("gpg-pubkey.(none)"));
        assert!(parse_rpm_qa_sizes("glibc.x86_64 notanumber\n").is_err());

        let prot = BTreeSet::new();
        assert!(screen_rpm_removals(&v, &prot).is_ok());
        let core = vec![PackageChange {
            name: "glibc.x86_64".into(),
            version: None,
        }];
        assert!(screen_rpm_removals(&core, &prot).is_err());
        let krn = vec![PackageChange {
            name: "kernel-core.x86_64".into(),
            version: None,
        }];
        assert!(screen_rpm_removals(&krn, &prot).is_err());
    }

    #[test]
    fn live_apt_simulation_is_read_only_and_parses() {
        if trusted_tool("apt-get").is_none() {
            return; // non-APT host: skip cleanly
        }
        let before = std::fs::metadata("/var/lib/dpkg/lock-frontend")
            .ok()
            .map(|m| (m.mtime(), m.size()));
        let res = simulate_apt("autoclean");
        let after = std::fs::metadata("/var/lib/dpkg/lock-frontend")
            .ok()
            .map(|m| (m.mtime(), m.size()));
        assert_eq!(before, after, "simulation must not touch dpkg lock");
        // Either Ok (parsed) or an explicit Err from lock held by another process — never panic.
        if let Err(e) = res {
            assert!(!e.is_empty());
        }
    }

    #[test]
    fn apt_simulation_grammar_edge_cases_fail_closed() {
        let ok = "Reading package lists...\nDel libfoo 1.2-3 [100 kB]\nDel libbar [2.0] [5 kB]\nDel libbar [2.0] [5 kB]\nRemv oldpkg [1.0] (stale)\nRemv nover (note)\nRemv plain\n\nlowercase noise\n";
        let v = parse_apt_autoclean(ok).unwrap();
        let names: Vec<(&str, Option<&str>)> = v
            .iter()
            .map(|c| (c.name.as_str(), c.version.as_deref()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("libfoo", Some("1.2-3")),
                ("libbar", Some("2.0")),
                ("oldpkg", Some("1.0")),
                ("nover", None),
                ("plain", None),
            ]
        );
        for bad in [
            "Remv \n",
            "Remv Bad_Name\n",
            "Remv pkg [1.0\n",
            "Remv pkg [ ]\n",
            "Remv pkg [1.0] trailing\n",
            "Del pkg [1.0] (paren)\n",
            "Del pkg (1.0)\n",
            "Del pkg 1.0 trailing\n",
            "Remv pkg junk\n",
            "Purg pkg\n",
            "Unknown\n",
        ] {
            assert!(parse_apt_autoclean(bad).is_err(), "{bad:?}");
        }
        assert!(
            parse_apt_removals("Del x 1\n").is_ok(),
            "Del ignored for removals"
        );
        assert!(simulate_apt("install").is_err());
    }

    #[test]
    fn dpkg_rpm_and_dnf_tables_reject_malformed_rows() {
        let t = parse_dpkg_status_table(
            "libc6\tyes\trequired\nfoo\tno\toptional\n\nbar\tno\trequired\n",
        )
        .unwrap();
        assert_eq!(t.into_iter().collect::<Vec<_>>(), vec!["bar", "libc6"]);
        assert!(parse_dpkg_status_table("only\ttwo\n").is_err());
        assert!(parse_dpkg_status_table("Bad\tno\tx\n").is_err());
        assert!(running_kernel_package().starts_with("linux-image-"));

        let m = parse_rpm_qa_sizes("bash.x86_64\t100\ngpg-pubkey.(none)\t0\n\n").unwrap();
        assert_eq!(m.get("bash.x86_64"), Some(&100));
        for bad in [
            "bash\t1\n",
            "bash.x86_64 1\n",
            "bash.x86_64\t-1\n",
            "ba sh.x86_64\t1\n",
        ] {
            assert!(parse_rpm_qa_sizes(bad).is_err(), "{bad:?}");
        }

        let dnf = "Obsoleting packages\nnew.x86_64 2-1.fc43 updates\n  old.x86_64 1-1.fc43 @System\n  old.x86_64 1-1.fc43 @System\n";
        assert!(parse_dnf_obsoletes(dnf).is_err(), "@ is not a repo token");
        let dnf = "Obsoleting packages\r\nnew.x86_64 2-1.fc43 updates\n\n  old.x86_64 1-1.fc43 installed\n  old.x86_64 1-1.fc43 installed\n";
        let v = parse_dnf_obsoletes(dnf).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].name, "old.x86_64");
        for bad in [
            "",
            "Wrong header\n",
            "Obsoleting packages\n  two fields\n",
            "Obsoleting packages\n  noarch 1 repo\n",
            "Obsoleting packages\n  x.X 1 repo\n",
            "Obsoleting packages\n  x.x86_64 [1] repo\n",
        ] {
            assert!(parse_dnf_obsoletes(bad).is_err(), "{bad:?}");
        }
        assert_eq!(rpm_base_name("kernel-core.x86_64"), "kernel-core");
        assert_eq!(rpm_base_name("plain"), "plain");
        let prot: BTreeSet<String> = ["mine".to_string()].into();
        let pk = |n: &str| PackageChange {
            name: n.into(),
            version: None,
        };
        let r = screen_rpm_removals(
            &[
                pk("bash.x86_64"),
                pk("kernel-core.x86_64"),
                pk("mine.noarch"),
            ],
            &prot,
        )
        .unwrap_err();
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(screen_rpm_removals(&[pk("leaf.noarch")], &prot).is_ok());
        let ess: BTreeSet<String> = ["libc6".to_string()].into();
        let r = screen_removals(
            &[
                pk("libc6"),
                pk("mine"),
                pk("linux-headers-6.8"),
                pk("linux-modules-6.8"),
            ],
            &ess,
            &prot,
        )
        .unwrap_err();
        assert_eq!(r.len(), 4, "{r:?}");
    }

    #[test]
    fn paccache_report_and_archive_sizes_edge_cases() {
        let cache = Path::new("/var/cache/pacman/pkg");
        let good = "==> Candidate packages:\n/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n\n==> finished dry run: 1 candidates (disk space saved: 1 MiB)\n";
        assert_eq!(parse_paccache_report(good, cache).unwrap().len(), 1);
        assert!(parse_paccache_report("", cache).unwrap().is_empty());
        for bad in [
            "==> Candidate packages:\n==> Candidate packages:\n",
            "==> finished dry run: 0 candidates (disk space saved: 0 B)\n==> finished dry run: 0 candidates (disk space saved: 0 B)\n",
            "==> finished dry run: nope\n",
            "==> finished dry run: x candidates (disk space saved: 0 B)\n",
            "==> finished dry run: 0 other\n",
            "==> something else\n",
            "Error: bad\n",
            "==> finished dry run: 0 candidates (disk space saved: 0 B)\n/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n",
            "==> finished dry run: 2 candidates (disk space saved: 0 B)\n",
            "/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n",
        ] {
            assert!(parse_paccache_report(bad, cache).is_err(), "{bad:?}");
        }
        for bad in [
            "/var/cache/pacman/pkg/a b-1-1-x86_64.pkg.tar.zst\n",
            " /var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n",
            "/elsewhere/a-1-1-x86_64.pkg.tar.zst\n",
            "/var/cache/pacman/pkg\n",
            "/var/cache/pacman/pkg/../x-1-1-any.pkg.tar.zst\n",
            "/var/cache/pacman/pkg/a.pkg.tar.zst.pkg.tar.zst\n",
            "/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.\n",
            "/var/cache/pacman/pkg/readme.txt\n",
        ] {
            assert!(parse_paccache_paths(bad, cache).is_err(), "{bad:?}");
        }
        let dup = "/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n/var/cache/pacman/pkg/a-1-1-x86_64.pkg.tar.zst\n";
        assert_eq!(parse_paccache_paths(dup, cache).unwrap().len(), 1);
        assert_eq!(
            arch_pkg_name_from_filename("a-b-1.0-1-any.pkg.tar"),
            Some("a-b".into())
        );
        assert_eq!(arch_pkg_name_from_filename("x.tar.zst"), None);
        assert_eq!(arch_pkg_name_from_filename("1-1-any.pkg.tar.zst"), None);
        assert_eq!(arch_pkg_name_from_filename(".bad-1-1-any.pkg.tar.xz"), None);
        let f = |n: &str| PathBuf::from(format!("/c/{n}"));
        let cache_files = vec![
            f("a-1-1-any.pkg.tar.zst"),
            f("a-2-1-any.pkg.tar.zst"),
            f("a-3-1-any.pkg.tar.zst"),
            f("README"),
        ];
        assert!(verify_pacman_keep_two(&cache_files, &[f("a-1-1-any.pkg.tar.zst")]).is_ok());
        assert!(verify_pacman_keep_two(
            &cache_files,
            &[f("a-1-1-any.pkg.tar.zst"), f("a-2-1-any.pkg.tar.zst")]
        )
        .is_err());
        assert!(verify_pacman_keep_two(&cache_files, &[f("b-1-1-any.pkg.tar.zst")]).is_err());
        assert!(verify_pacman_keep_two(&cache_files, &[f("README")]).is_err());

        let d = std::env::temp_dir().join(format!("dux-pkg-sizes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("foo_1.0_amd64.deb"), vec![b'x'; 5000]).unwrap();
        std::fs::write(d.join("other_1.0_amd64.deb"), b"x").unwrap();
        std::fs::write(d.join("nounderscore.deb"), b"x").unwrap();
        std::fs::write(d.join("foo.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("foo_1.0_amd64.deb"), d.join("foo_2.0_amd64.deb"))
            .unwrap();
        let pk = |n: &str| PackageChange {
            name: n.into(),
            version: None,
        };
        let sizes = archive_sizes_for_packages(&d, &[pk("foo"), pk("gone")]);
        assert!(sizes["foo"] >= 4096, "{sizes:?}");
        assert_eq!(sizes["gone"], 0);
        assert!(!sizes.contains_key("other"));
        assert_eq!(
            archive_sizes_for_packages(&d.join("absent"), &[pk("foo")])["foo"],
            0
        );
        // Protected package list: missing is empty, a bad name is refused.
        assert!(load_protected_packages(&d.join("absent"))
            .unwrap()
            .is_empty());
        let lst = d.join("protect");
        std::fs::write(&lst, "# comment\n\nmine\n").unwrap();
        if unsafe { libc::geteuid() } == 0 {
            std::fs::set_permissions(&lst, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(load_protected_packages(&lst).unwrap().len(), 1);
            std::fs::write(&lst, "Bad Name\n").unwrap();
            assert!(load_protected_packages(&lst).is_err());
            std::fs::set_permissions(&lst, std::fs::Permissions::from_mode(0o666)).unwrap();
            assert!(
                load_protected_packages(&lst).is_err(),
                "world-writable refused"
            );
        }
        std::fs::remove_dir_all(&d).unwrap();
        assert!(trusted_tool("").is_none() && trusted_tool("a/b").is_none());
        assert!(run_pinned("definitely-not-a-tool-xyz", &[], Duration::from_secs(1)).is_err());
    }
}
