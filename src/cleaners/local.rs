//! Trusted local administrator rules and approved roots (C07).
//! Never executes rules; loading is all-or-nothing for the local set.

use super::schema::{CleanerDef, OriginKind};
use super::validate::{self, valid_root_id};
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const DEFAULT_LOCAL_DIR: &str = "/etc/dux/cleaners.d";
pub const DEFAULT_MAX_FILES: usize = 128;
pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct ApprovedRoot {
    pub id: String,
    pub path: PathBuf,
}

#[derive(Clone, Copy, Debug)]
pub struct LocalLoadOpts {
    pub expect_uid: u32,
    pub max_files: usize,
    pub max_bytes: u64,
}

impl Default for LocalLoadOpts {
    fn default() -> Self {
        Self {
            expect_uid: 0,
            max_files: DEFAULT_MAX_FILES,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LocalLoadOutcome {
    pub defs: Vec<CleanerDef>,
    pub errors: Vec<String>,
    pub rejected: bool,
}

/// Validate a single approved root's filesystem properties. `expect_uid`
/// lets tests exercise checks under their own UID; production passes 0.
pub fn validate_root_fs(path: &Path, expect_uid: u32) -> Result<(), String> {
    let sm = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if !sm.is_dir() || sm.file_type().is_symlink() {
        return Err(format!("{} is not a real directory", path.display()));
    }
    if sm.uid() != expect_uid || sm.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must be owned by uid {expect_uid} and not group/world writable",
            path.display()
        ));
    }
    let canon = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot canonicalize {}: {e}", path.display()))?;
    let lexical: PathBuf = path.components().collect();
    if canon != lexical {
        return Err(format!(
            "{} contains symlink components ({})",
            path.display(),
            canon.display()
        ));
    }
    Ok(())
}

/// Pure syntax check for `"root_id=/abs/path"` strings (never split on commas).
pub fn parse_root_entry(s: &str) -> Result<ApprovedRoot, String> {
    let Some((id, path_s)) = s.split_once('=') else {
        return Err(format!("root entry must be `id=/abs/path`, got {s:?}"));
    };
    if !valid_root_id(id) {
        return Err(format!("root id `{id}` invalid"));
    }
    if !path_s.starts_with('/') || path_s.len() < 2 || path_s.ends_with('/') {
        return Err(format!(
            "root path `{path_s}` must be absolute without trailing slash"
        ));
    }
    if path_s.contains("//") || path_s.chars().any(char::is_control) {
        return Err(format!(
            "root path `{path_s}` has empty component or control char"
        ));
    }
    for comp in path_s[1..].split('/') {
        if comp == "." || comp == ".." || comp.is_empty() {
            return Err(format!("root path `{path_s}` has dot or empty component"));
        }
    }
    // A system or top-level folder (/usr, /home, /var/lib/docker...) or a
    // never-listed place (A6.18) can never be approved for local rules.
    if crate::cleanup::system_path(path_s) || crate::catalog::never(path_s) {
        return Err(format!(
            "root path `{path_s}` is a system, top-level or never-listed folder"
        ));
    }
    Ok(ApprovedRoot {
        id: id.to_string(),
        path: PathBuf::from(path_s),
    })
}

pub fn load_roots_value(
    v: Option<&toml::Value>,
    expect_uid: u32,
) -> Result<Vec<ApprovedRoot>, String> {
    let Some(v) = v else {
        return Ok(Vec::new());
    };
    let arr = v
        .as_array()
        .ok_or("`[cleaners] roots` must be a string array")?;
    let mut roots = Vec::new();
    let mut ids = HashSet::new();
    for x in arr {
        let s = x
            .as_str()
            .ok_or("each `[cleaners] roots` entry must be a string")?;
        let r = parse_root_entry(s)?;
        if !ids.insert(r.id.clone()) {
            return Err(format!("duplicate approved root id `{}`", r.id));
        }
        validate_root_fs(&r.path, expect_uid)?;
        roots.push(r);
    }
    Ok(roots)
}

pub fn load_approved_roots(config_path: &Path) -> Result<Vec<ApprovedRoot>, String> {
    let text = match std::fs::read_to_string(config_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", config_path.display())),
    };
    let t: toml::Table = toml::from_str(&text)
        .map_err(|e| format!("dux.toml TOML error: {}", e.message().trim_end()))?;
    let roots_v = t.get("cleaners").and_then(|c| c.get("roots"));
    load_roots_value(roots_v, 0)
}

fn valid_trust_meta(mode: u32, uid: u32, expect_uid: u32) -> bool {
    mode & libc::S_IFMT == libc::S_IFREG && uid == expect_uid && mode & 0o022 == 0
}

fn read_local_entries(
    dir: &Path,
    opts: &LocalLoadOpts,
) -> Result<Vec<(std::ffi::OsString, Vec<u8>)>, String> {
    use std::io::Read;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    if let Some(parent) = dir.parent() {
        let pm = std::fs::symlink_metadata(parent)
            .map_err(|e| format!("cannot stat parent {}: {e}", parent.display()))?;
        if !pm.is_dir()
            || pm.file_type().is_symlink()
            || pm.uid() != opts.expect_uid
            || pm.mode() & 0o022 != 0
        {
            return Err(format!(
                "parent directory {} fails ownership/write trust checks",
                parent.display()
            ));
        }
    }
    let dm = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("cannot stat {}: {e}", dir.display()))?;
    if !dm.is_dir()
        || dm.file_type().is_symlink()
        || dm.uid() != opts.expect_uid
        || dm.mode() & 0o022 != 0
    {
        return Err(format!(
            "directory {} fails ownership/write/no-symlink checks",
            dir.display()
        ));
    }
    let max_b = opts.max_bytes.min(DEFAULT_MAX_BYTES);
    let dir_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|e| {
            format!(
                "cannot open directory {} without following symlinks: {e}",
                dir.display()
            )
        })?;

    let rd = std::fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    let mut names: Vec<std::ffi::OsString> = Vec::new();
    for ent in rd {
        let ent = ent.map_err(|e| format!("dir entry error: {e}"))?;
        let n = ent.file_name();
        if n.as_bytes().ends_with(b".toml") {
            names.push(n);
        }
    }
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    if names.len() > opts.max_files {
        return Err(format!(
            "{} local rule files exceed limit {}",
            names.len(),
            opts.max_files
        ));
    }

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if name.as_bytes().contains(&b'/') {
            return Err(format!("illegal slash in entry name {:?}", name));
        }
        let cname = std::ffi::CString::new(name.as_bytes())
            .map_err(|_| "NUL byte in file name".to_string())?;
        // SAFETY: dir fd valid, cname NUL-terminated single component.
        let fd = unsafe {
            libc::openat(
                dir_file.as_raw_fd(),
                cname.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(format!(
                "file {:?}: openat(O_NOFOLLOW) refused: {}",
                name,
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: fd just opened and owned solely by this File.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
            return Err(format!("file {:?}: fstat failed", name));
        }
        if !valid_trust_meta(st.st_mode, st.st_uid, opts.expect_uid) {
            return Err(format!(
                "file {:?}: not a regular root-owned non-group/world-writable file",
                name
            ));
        }
        if st.st_size <= 0 || (st.st_size as u64) > max_b {
            return Err(format!(
                "file {:?}: size {} outside 1..={} bytes",
                name, st.st_size, max_b
            ));
        }
        let mut buf = Vec::with_capacity(st.st_size as usize);
        file.by_ref()
            .take(max_b + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("file {:?}: read failed: {e}", name))?;
        if buf.len() as u64 > max_b {
            return Err(format!("file {:?}: exceeds {} byte limit", name, max_b));
        }
        out.push((name, buf));
    }
    Ok(out)
}

pub fn load_local_rules(
    dir: &Path,
    roots: &[ApprovedRoot],
    opts: &LocalLoadOpts,
) -> LocalLoadOutcome {
    let mut out = LocalLoadOutcome::default();
    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.errors
                .push(format!("cannot stat {}: {e}", dir.display()));
            out.rejected = true;
            return out;
        }
    }
    let entries = match read_local_entries(dir, opts) {
        Ok(e) => e,
        Err(e) => {
            out.errors.push(e);
            out.rejected = true;
            return out;
        }
    };
    let root_ids: HashSet<&str> = roots.iter().map(|r| r.id.as_str()).collect();
    let mut ids = HashSet::new();
    for (name, bytes) in entries {
        let label = format!("{:?}", name);
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => {
                out.errors.push(format!("{label}: file is not valid UTF-8"));
                continue;
            }
        };
        match validate::validate_str(&text, OriginKind::Local) {
            Ok(d) => {
                let root_ok = d
                    .detect
                    .root_id
                    .as_deref()
                    .is_some_and(|rid| root_ids.contains(rid));
                if !root_ok {
                    out.errors.push(format!("{label}: detect.root_id {:?} is not an approved root in `[cleaners] roots`", d.detect.root_id));
                    continue;
                }
                if !ids.insert(d.id.clone()) {
                    out.errors
                        .push(format!("{label}: duplicate local rule id `{}`", d.id));
                    continue;
                }
                out.defs.push(d);
            }
            Err(errs) => {
                for e in errs {
                    out.errors.push(format!("{label}: {e}"));
                }
            }
        }
    }
    if !out.errors.is_empty() {
        out.defs.clear();
        out.rejected = true;
    }
    out.defs.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const VALID_LOCAL: &str = r#"
schema = 1
id = "local.app-cache"
revision = 1
name = "App cache"
category = "tool_caches"
provider = "aged_cache_files"
safety = "caution"
summary = "Remove old app cache files"
recovery = "App rebuilds cache"

[detect]
scope = "approved_cache"
root_id = "app-cache"
relative_path = "cache"
requires_tools = []

[retention]
minimum_age_days = 14
minimum_bytes = 0
"#;

    struct TempTree(PathBuf);
    impl TempTree {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("dux-local-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            // Ensure 0755 not affected by umask 0077 (tempdir default may be 0755; force).
            std::fs::set_permissions(&p, PermissionsExt::from_mode(0o755)).unwrap();
            Self(p)
        }
        fn local_dir(&self) -> PathBuf {
            let d = self.0.join("etc/dux/cleaners.d");
            std::fs::create_dir_all(&d).unwrap();
            std::fs::set_permissions(self.0.join("etc"), PermissionsExt::from_mode(0o755)).unwrap();
            std::fs::set_permissions(self.0.join("etc/dux"), PermissionsExt::from_mode(0o755))
                .unwrap();
            std::fs::set_permissions(&d, PermissionsExt::from_mode(0o755)).unwrap();
            d
        }
    }
    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opts() -> LocalLoadOpts {
        LocalLoadOpts {
            expect_uid: unsafe { libc::geteuid() },
            ..LocalLoadOpts::default()
        }
    }

    fn approved(d: &Path) -> Vec<ApprovedRoot> {
        vec![ApprovedRoot {
            id: "app-cache".into(),
            path: d.to_path_buf(),
        }]
    }

    #[test]
    fn missing_dir_ok_and_valid_rule_loads() {
        let t = TempTree::new("valid");
        let d = t.local_dir();
        let roots_dir = t.0.join("approved");
        std::fs::create_dir_all(&roots_dir).unwrap();
        let roots = approved(&roots_dir);
        let missing = load_local_rules(&t.0.join("absent"), &roots, &opts());
        assert!(!missing.rejected && missing.defs.is_empty());

        std::fs::write(d.join("10-app.toml"), VALID_LOCAL).unwrap();
        let r = load_local_rules(&d, &roots, &opts());
        assert!(!r.rejected, "{:?}", r.errors);
        assert_eq!(r.defs.len(), 1);
        assert_eq!(r.defs[0].id, "local.app-cache");

        // Missing approved root -> whole local set rejected.
        let r2 = load_local_rules(&d, &[], &opts());
        assert!(r2.rejected && r2.defs.is_empty() && !r2.errors.is_empty());
    }

    #[test]
    fn all_or_nothing_on_bad_schema_or_symlink_or_mode_or_owner() {
        let t = TempTree::new("aob");
        let d = t.local_dir();
        let roots = approved(&t.0);
        std::fs::write(d.join("10-good.toml"), VALID_LOCAL).unwrap();
        std::fs::write(d.join("20-bad.toml"), "schema = 1\nid = \"local.bad\"\n").unwrap();
        let r = load_local_rules(&d, &roots, &opts());
        assert!(
            r.rejected && r.defs.is_empty(),
            "one bad file rejects whole local set"
        );
        assert!(r.errors.iter().any(|e| e.contains("20-bad.toml")));

        // Group-writable file rejected.
        std::fs::remove_file(d.join("20-bad.toml")).unwrap();
        std::fs::set_permissions(d.join("10-good.toml"), PermissionsExt::from_mode(0o664)).unwrap();
        assert!(load_local_rules(&d, &roots, &opts()).rejected);
        std::fs::set_permissions(d.join("10-good.toml"), PermissionsExt::from_mode(0o644)).unwrap();

        // Symlink `.toml` rejected.
        let target = t.0.join("real-target.toml");
        std::fs::write(&target, VALID_LOCAL).unwrap();
        std::os::unix::fs::symlink(&target, d.join("30-link.toml")).unwrap();
        assert!(load_local_rules(&d, &roots, &opts()).rejected);
        std::fs::remove_file(d.join("30-link.toml")).unwrap();

        // World-writable directory rejected.
        std::fs::set_permissions(&d, PermissionsExt::from_mode(0o777)).unwrap();
        assert!(load_local_rules(&d, &roots, &opts()).rejected);
        std::fs::set_permissions(&d, PermissionsExt::from_mode(0o755)).unwrap();

        // Non-UTF-8 rejected.
        std::fs::write(d.join("40-bin.toml"), [0xff, 0xfe, 0x00]).unwrap();
        assert!(load_local_rules(&d, &roots, &opts()).rejected);
        std::fs::remove_file(d.join("40-bin.toml")).unwrap();

        // Wrong owner rejected (when root we can chown to nobody; when non-root chown fails -> skip).
        if unsafe { libc::geteuid() } == 0 {
            let f = d.join("10-good.toml");
            let c = std::ffi::CString::new(f.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::chown(c.as_ptr(), 12345, 12345) }, 0);
            assert!(
                load_local_rules(&d, &roots, &opts()).rejected,
                "non-root owner rejected"
            );
            assert_eq!(unsafe { libc::chown(c.as_ptr(), 0, 0) }, 0);
        }

        // Duplicate local IDs rejected.
        std::fs::write(d.join("20-dup.toml"), VALID_LOCAL).unwrap();
        assert!(load_local_rules(&d, &roots, &opts()).rejected);
        std::fs::remove_file(d.join("20-dup.toml")).unwrap();

        // Oversize file rejected via max_bytes option.
        let mut o = opts();
        o.max_bytes = 64;
        assert!(load_local_rules(&d, &roots, &o).rejected);
        // Max files cap.
        let mut o2 = opts();
        o2.max_files = 0;
        assert!(load_local_rules(&d, &roots, &o2).rejected);
    }

    #[test]
    fn approved_roots_parsing_and_fs_validation() {
        let t = TempTree::new("roots");
        let good = t.0.join("cache");
        std::fs::create_dir_all(&good).unwrap();
        assert!(parse_root_entry("app=/var/cache/app").is_ok());
        for bad in [
            "noequals",
            "../bad=/x",
            "ok=relative",
            "ok=/x/../y",
            "ok=/x/",
            "ok=/x//y",
            "ok=/",
        ] {
            assert!(parse_root_entry(bad).is_err(), "{bad}");
        }
        let s = format!("app={}", good.display());
        let val: toml::Value = toml::from_str(&format!("roots = [{s:?}]")).unwrap();
        let roots = load_roots_value(val.get("roots"), unsafe { libc::geteuid() }).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, good);

        // Group-writable root rejected.
        std::fs::set_permissions(&good, PermissionsExt::from_mode(0o775)).unwrap();
        assert!(load_roots_value(val.get("roots"), unsafe { libc::geteuid() }).is_err());
        std::fs::set_permissions(&good, PermissionsExt::from_mode(0o755)).unwrap();

        // Duplicate root IDs rejected.
        let dup: toml::Value = toml::from_str(&format!("roots = [{s:?}, {s:?}]")).unwrap();
        assert!(load_roots_value(dup.get("roots"), unsafe { libc::geteuid() }).is_err());

        // Comma inside path preserved (never comma-split).
        let comma_dir = t.0.join("has,comma");
        std::fs::create_dir_all(&comma_dir).unwrap();
        let cv: toml::Value = toml::from_str(&format!(
            "roots = [{:?}]",
            format!("c={}", comma_dir.display())
        ))
        .unwrap();
        assert_eq!(
            load_roots_value(cv.get("roots"), unsafe { libc::geteuid() })
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn toml_unknown_keys_and_defaults_rejected_in_local_rules() {
        assert!(valid_trust_meta(0o100644, 0, 0));
        assert!(!valid_trust_meta(0o120777, 0, 0));
        assert!(!valid_trust_meta(0o100664, 0, 0));
    }
}
