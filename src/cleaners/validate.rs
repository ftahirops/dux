//! Strict `toml::Value` validator (C06, C07). Rejects unknown keys, implicit
//! defaults on required fields and out-of-domain values, collecting all field
//! errors so `cleaners validate` can report every file/field issue.

use super::schema::*;
use std::path::Path;

pub const MAX_NAME_CHARS: usize = 120;
pub const MAX_TEXT_CHARS: usize = 512;
pub const MAX_REL_BYTES: usize = 512;

pub fn validate_str(text: &str, origin: OriginKind) -> Result<CleanerDef, Vec<String>> {
    let table: toml::Table = toml::from_str(text).map_err(|e| {
        let line = e.span().map(|sp| line_of(text, sp.start)).unwrap_or(0);
        vec![format!(
            "TOML parse error at line {line}: {}",
            e.message().trim_end()
        )]
    })?;
    validate_table(&table, origin)
}

/// 1-based line of byte offset `at` (counted on bytes, so an offset inside
/// a multi-byte character can never panic).
fn line_of(text: &str, at: usize) -> usize {
    text.as_bytes()
        .get(..at.min(text.len()))
        .unwrap_or_default()
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

pub fn validate_table(t: &toml::Table, origin: OriginKind) -> Result<CleanerDef, Vec<String>> {
    let mut errs: Vec<String> = Vec::new();
    let top_allowed = [
        "schema",
        "id",
        "revision",
        "name",
        "category",
        "provider",
        "safety",
        "summary",
        "recovery",
        "auto",
        "detect",
        "retention",
        "activity",
    ];
    check_keys(t, &top_allowed, "", &mut errs);

    let schema_num = get_int(t, "schema", "", &mut errs).unwrap_or(0);
    if schema_num != 1 {
        errs.push(format!("schema must be 1, got {schema_num}"));
    }

    let id = get_string(t, "id", "", &mut errs).unwrap_or_default();
    if !valid_id(&id, origin) {
        errs.push(format!(
            "id `{id}` is invalid for {} rules (expected {}<1-64 [a-z0-9-] starting alphanumeric>)",
            origin.as_str(),
            origin.prefix()
        ));
    }

    let rev = get_int(t, "revision", "", &mut errs).unwrap_or(0);
    if !(1..=1_000_000).contains(&rev) {
        errs.push(format!("revision {rev} out of range 1..=1000000"));
    }

    let name = get_string(t, "name", "", &mut errs).unwrap_or_default();
    if !valid_label(&name, MAX_NAME_CHARS) {
        errs.push(format!(
            "name invalid (empty, >{MAX_NAME_CHARS} chars or control characters)"
        ));
    }
    let summary = get_string(t, "summary", "", &mut errs).unwrap_or_default();
    if !valid_label(&summary, MAX_TEXT_CHARS) {
        errs.push(format!(
            "summary invalid (empty, >{MAX_TEXT_CHARS} chars or control characters)"
        ));
    }
    let recovery = get_string(t, "recovery", "", &mut errs).unwrap_or_default();
    if !valid_label(&recovery, MAX_TEXT_CHARS) {
        errs.push(format!(
            "recovery invalid (empty, >{MAX_TEXT_CHARS} chars or control characters)"
        ));
    }

    let category = get_string(t, "category", "", &mut errs).unwrap_or_default();
    if !CATEGORIES.contains(&category.as_str()) {
        errs.push(format!(
            "category `{category}` not in closed category domain"
        ));
    }

    let provider = get_string(t, "provider", "", &mut errs).unwrap_or_default();
    match origin {
        OriginKind::Builtin => {
            if !BUILTIN_PROVIDERS.contains(&provider.as_str()) {
                errs.push(format!(
                    "provider `{provider}` is not a registered built-in provider"
                ));
            }
        }
        OriginKind::Local => {
            if provider != LOCAL_PROVIDER {
                errs.push(format!(
                    "local rules must use provider `{LOCAL_PROVIDER}`, got `{provider}`"
                ));
            }
        }
    }

    let safety_s = get_string(t, "safety", "", &mut errs).unwrap_or_default();
    let safety = RuleSafety::parse(&safety_s).unwrap_or_else(|| {
        errs.push(format!(
            "safety `{safety_s}` must be lowercase \"safe\", \"caution\" or \"risky\""
        ));
        RuleSafety::Caution
    });
    if origin == OriginKind::Local && safety == RuleSafety::Safe {
        errs.push("local rules may not be `safe` (must be caution or risky)".into());
    }

    let auto = match t.get("auto") {
        None => false,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                errs.push("auto must be a boolean".into());
                false
            }
        },
    };
    if auto && !AUTO_ALLOWLIST.contains(&id.as_str()) {
        errs.push(format!(
            "auto = true is not allowed for `{id}` (auto allowlist is empty)"
        ));
    }

    let detect = parse_detect(t.get("detect"), &mut errs);
    let retention = parse_retention(t.get("retention"), &mut errs);
    let activity = parse_activity(t.get("activity"), &mut errs);

    let (detect, retention, activity) = match (detect, retention, activity) {
        (Some(d), Some(r), Some(a)) => (d, r, a),
        _ => {
            errs.push("internal parse state incomplete".into());
            return Err(errs);
        }
    };

    for req in required_processes(&provider) {
        if !activity.processes.iter().any(|p| p == req) {
            errs.push(format!(
                "activity.processes for provider `{provider}` must include `{req}`"
            ));
        }
    }
    if origin == OriginKind::Local {
        if category != "tool_caches" {
            errs.push("local rules must use category `tool_caches`".into());
        }
        if detect.scope != DetectScope::ApprovedCache {
            errs.push("local rules must use detect.scope = \"approved_cache\"".into());
        }
    }

    if errs.is_empty() {
        Ok(CleanerDef {
            schema: 1,
            id,
            revision: rev as u64,
            name,
            category,
            provider,
            safety,
            summary,
            recovery,
            auto,
            detect,
            retention,
            activity,
            origin,
        })
    } else {
        Err(errs)
    }
}

fn parse_detect(v: Option<&toml::Value>, errs: &mut Vec<String>) -> Option<Detect> {
    let t = match v.and_then(|v| v.as_table()) {
        Some(t) => t,
        None => {
            errs.push("[detect] table is required".into());
            return None;
        }
    };
    check_keys(
        t,
        &[
            "scope",
            "relative_path",
            "requires_tools",
            "marker",
            "root_id",
        ],
        "detect",
        errs,
    );
    let scope_s = get_string(t, "scope", "detect", errs).unwrap_or_default();
    let scope = match scope_s.as_str() {
        "user_home" => DetectScope::UserHome,
        "approved_cache" => DetectScope::ApprovedCache,
        other => {
            errs.push(format!(
                "detect.scope `{other}` must be user_home or approved_cache"
            ));
            DetectScope::UserHome
        }
    };
    let rel = get_string(t, "relative_path", "detect", errs).unwrap_or_default();
    if let Err(e) = valid_rel_path(&rel) {
        errs.push(format!("detect.relative_path `{rel}` invalid: {e}"));
    }
    let requires_tools = match t.get("requires_tools") {
        Some(v) => match v.as_array() {
            Some(a) => {
                if a.len() > 16 {
                    errs.push("detect.requires_tools exceeds 16 entries".into());
                }
                a.iter()
                    .enumerate()
                    .filter_map(|(i, x)| match x.as_str() {
                        Some(s) if valid_tool_name(s) => Some(s.to_string()),
                        _ => {
                            errs.push(format!(
                                "detect.requires_tools[{i}] is not a valid bare tool name"
                            ));
                            None
                        }
                    })
                    .collect()
            }
            None => {
                errs.push("detect.requires_tools must be an array of strings".into());
                Vec::new()
            }
        },
        None => {
            errs.push("detect.requires_tools is required".into());
            Vec::new()
        }
    };
    let marker = match t.get("marker") {
        None => Vec::new(),
        Some(v) => match v.as_array() {
            Some(a) => {
                if a.len() > 32 {
                    errs.push("detect.marker exceeds 32 entries".into());
                }
                a.iter()
                    .enumerate()
                    .filter_map(|(i, x)| match x.as_str() {
                        Some(s) if valid_rel_path(s).is_ok() => Some(s.to_string()),
                        _ => {
                            errs.push(format!("detect.marker[{i}] is not a valid relative path"));
                            None
                        }
                    })
                    .collect()
            }
            None => {
                errs.push("detect.marker must be an array of strings".into());
                Vec::new()
            }
        },
    };
    let root_id = match t.get("root_id") {
        Some(v) => match v.as_str() {
            Some(s) if valid_root_id(s) => Some(s.to_string()),
            _ => {
                errs.push("detect.root_id invalid (must match [a-z0-9][a-z0-9_-]{0,31})".into());
                None
            }
        },
        None => None,
    };
    match (scope, &root_id) {
        (DetectScope::ApprovedCache, None) => {
            errs.push("detect.root_id is required when detect.scope is approved_cache".into())
        }
        (DetectScope::UserHome, Some(_)) => {
            errs.push("detect.root_id is forbidden when detect.scope is user_home".into())
        }
        _ => {}
    }
    Some(Detect {
        scope,
        relative_path: rel,
        requires_tools,
        marker,
        root_id,
    })
}

fn parse_retention(v: Option<&toml::Value>, errs: &mut Vec<String>) -> Option<Retention> {
    let t = match v.and_then(|v| v.as_table()) {
        Some(t) => t,
        None => {
            errs.push("[retention] table is required".into());
            return None;
        }
    };
    check_keys(t, &["minimum_age_days", "minimum_bytes"], "retention", errs);
    let age = get_int(t, "minimum_age_days", "retention", errs).unwrap_or(-1);
    if !(1..=3650).contains(&age) {
        errs.push(format!(
            "retention.minimum_age_days {age} out of range 1..=3650"
        ));
    }
    let bytes = get_int(t, "minimum_bytes", "retention", errs).unwrap_or(-1);
    if !(0..=i64::MAX).contains(&bytes) {
        errs.push(format!(
            "retention.minimum_bytes {bytes} out of range 0..=i64::MAX"
        ));
    }
    Some(Retention {
        minimum_age_days: age.max(0) as u64,
        minimum_bytes: bytes.max(0) as u64,
    })
}

fn parse_activity(v: Option<&toml::Value>, errs: &mut Vec<String>) -> Option<ActivityReq> {
    let default = || ActivityReq {
        processes: Vec::new(),
        lock_files: Vec::new(),
        scope: ActivityScope::Owner,
    };
    let Some(v) = v else {
        return Some(default());
    };
    let Some(t) = v.as_table() else {
        errs.push("[activity] must be a table".into());
        return Some(default());
    };
    check_keys(t, &["processes", "lock_files", "scope"], "activity", errs);
    let processes = str_array(
        t.get("processes"),
        32,
        "activity.processes",
        valid_proc_name,
        errs,
    );
    let lock_files = str_array(
        t.get("lock_files"),
        16,
        "activity.lock_files",
        |s| valid_rel_path(s).is_ok(),
        errs,
    );
    let scope = match t.get("scope") {
        None => ActivityScope::Owner,
        Some(v) => match v.as_str() {
            Some("owner") => ActivityScope::Owner,
            Some("system") => ActivityScope::System,
            _ => {
                errs.push("activity.scope must be \"owner\" or \"system\"".into());
                ActivityScope::Owner
            }
        },
    };
    Some(ActivityReq {
        processes,
        lock_files,
        scope,
    })
}

fn str_array(
    v: Option<&toml::Value>,
    max: usize,
    field: &str,
    ok: impl Fn(&str) -> bool,
    errs: &mut Vec<String>,
) -> Vec<String> {
    let Some(v) = v else {
        return Vec::new();
    };
    match v.as_array() {
        Some(a) => {
            if a.len() > max {
                errs.push(format!("{field} exceeds {max} entries"));
            }
            a.iter()
                .enumerate()
                .filter_map(|(i, x)| match x.as_str() {
                    Some(s) if ok(s) => Some(s.to_string()),
                    _ => {
                        errs.push(format!("{field}[{i}] invalid"));
                        None
                    }
                })
                .collect()
        }
        None => {
            errs.push(format!("{field} must be an array of strings"));
            Vec::new()
        }
    }
}

fn check_keys(t: &toml::Table, allowed: &[&str], prefix: &str, errs: &mut Vec<String>) {
    for k in t.keys() {
        if !allowed.contains(&k.as_str()) {
            let full = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            errs.push(format!("unknown key `{full}`"));
        }
    }
}

fn get_int(t: &toml::Table, k: &str, prefix: &str, errs: &mut Vec<String>) -> Option<i64> {
    let full = if prefix.is_empty() {
        k.to_string()
    } else {
        format!("{prefix}.{k}")
    };
    match t.get(k) {
        Some(v) => match v.as_integer() {
            Some(i) => Some(i),
            None => {
                errs.push(format!("{full} must be an integer"));
                None
            }
        },
        None => {
            errs.push(format!("{full} is required"));
            None
        }
    }
}

fn get_string(t: &toml::Table, k: &str, prefix: &str, errs: &mut Vec<String>) -> Option<String> {
    let full = if prefix.is_empty() {
        k.to_string()
    } else {
        format!("{prefix}.{k}")
    };
    match t.get(k) {
        Some(v) => match v.as_str() {
            Some(s) => Some(s.to_string()),
            None => {
                errs.push(format!("{full} must be a string"));
                None
            }
        },
        None => {
            errs.push(format!("{full} is required"));
            None
        }
    }
}

pub fn valid_label(s: &str, max_chars: usize) -> bool {
    let t = s.trim();
    !t.is_empty() && s.chars().count() <= max_chars && !s.chars().any(char::is_control)
}

pub fn valid_suffix(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn valid_id(id: &str, origin: OriginKind) -> bool {
    id.strip_prefix(origin.prefix()).is_some_and(valid_suffix)
}

pub fn valid_root_id(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn valid_tool_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn valid_proc_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub fn valid_rel_path(s: &str) -> Result<(), &'static str> {
    if s.is_empty() || s.len() > MAX_REL_BYTES {
        return Err("empty or longer than 512 bytes");
    }
    if !s.is_ascii() {
        return Err("must be ASCII relative path");
    }
    if !s.is_ascii() || s.starts_with('/') || s.ends_with('/') || s.contains("//") {
        return Err("absolute path, trailing slash or empty component");
    }
    for c in s.chars() {
        if c.is_control() || matches!(c, '\\' | '*' | '?' | '[' | ']') {
            return Err("contains backslash, glob character or control character");
        }
    }
    for comp in s.split('/') {
        if comp == "." || comp == ".." || comp.is_empty() {
            return Err("dot or dot-dot component");
        }
    }
    Ok(())
}

/// Join a validated relative path onto `base` and confirm component containment.
pub fn join_rel(base: &Path, rel: &str) -> std::io::Result<std::path::PathBuf> {
    if let Err(e) = valid_rel_path(rel) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, e));
    }
    Ok(base.join(rel))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const CARGO_TOML: &str = r#"
schema = 1
id = "builtin.cargo-downloads"
revision = 1
name = "Cargo download cache"
category = "tool_caches"
provider = "cargo_downloads"
safety = "safe"
summary = "Remove old downloaded crate archives"
recovery = "Cargo downloads missing crates again when online"
auto = false

[detect]
scope = "user_home"
relative_path = ".cargo/registry/cache"
requires_tools = ["cargo"]
marker = [".cargo/registry/cache"]

[retention]
minimum_age_days = 30
minimum_bytes = 104857600

[activity]
processes = ["cargo", "rustc"]
lock_files = [".cargo/.package-cache"]
scope = "owner"
"#;

    pub const LOCAL_TOML: &str = r#"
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

    fn local_valid() -> String {
        LOCAL_TOML.to_string()
    }

    #[test]
    fn builtin_and_local_examples_validate() {
        let d = validate_str(CARGO_TOML, OriginKind::Builtin).unwrap();
        assert_eq!(d.id, "builtin.cargo-downloads");
        assert_eq!(d.safety, RuleSafety::Safe);
        assert!(!d.auto);
        let l = validate_str(&local_valid(), OriginKind::Local).unwrap();
        assert_eq!(l.origin, OriginKind::Local);
        assert_eq!(l.detect.root_id.as_deref(), Some("app-cache"));
    }

    #[test]
    fn unknown_keys_rejected_at_every_level() {
        for extra in [
            ("", "bogus_top = 1\n"),
            ("[detect]", "bogus_detect = 1\n"),
            ("[retention]", "bogus_ret = 1\n"),
            ("[activity]", "bogus_act = 1\n"),
        ] {
            let mut t = CARGO_TOML.to_string();
            if extra.0.is_empty() {
                t.push_str(extra.1);
            } else {
                t = t.replacen(extra.0, &format!("{}\n{}", extra.0, extra.1), 1);
            }
            let e = validate_str(&t, OriginKind::Builtin).unwrap_err();
            assert!(e.iter().any(|m| m.contains("unknown key")), "{:?}", e);
        }
    }

    #[test]
    fn enum_domains_and_safety_case_enforced() {
        let t = CARGO_TOML
            .replace(
                "category = \"tool_caches\"",
                "category = \"browser_history\"",
            )
            .replace("safety = \"safe\"", "safety = \"SAFE\"")
            .replace("scope = \"user_home\"", "scope = \"root_fs\"")
            .replace("scope = \"owner\"", "scope = \"global\"");
        let e = validate_str(&t, OriginKind::Builtin).unwrap_err();
        assert_eq!(e.len(), 4, "expected 4 domain errors: {e:?}");
        assert!(validate_str(
            &CARGO_TOML.replace("safety = \"safe\"", "safety = \"Caution\""),
            OriginKind::Builtin
        )
        .is_err());
    }

    #[test]
    fn numeric_and_array_bounds_enforced() {
        for bad in ["0", "-1", "3651"] {
            let t = CARGO_TOML.replace(
                "minimum_age_days = 30",
                &format!("minimum_age_days = {bad}"),
            );
            assert!(validate_str(&t, OriginKind::Builtin).is_err(), "age {bad}");
        }
        for ok in ["1", "3650"] {
            let t =
                CARGO_TOML.replace("minimum_age_days = 30", &format!("minimum_age_days = {ok}"));
            assert!(validate_str(&t, OriginKind::Builtin).is_ok(), "age {ok}");
        }
        let t = CARGO_TOML.replace("minimum_bytes = 104857600", "minimum_bytes = -1");
        assert!(validate_str(&t, OriginKind::Builtin).is_err());
        let t = CARGO_TOML.replace(
            "minimum_bytes = 104857600",
            "minimum_bytes = 9223372036854775807",
        );
        assert!(
            validate_str(&t, OriginKind::Builtin).is_ok(),
            "i64::MAX bytes allowed"
        );
        // Array limit 33 processes (>32) and 17 tools (>16).
        let procs: Vec<String> = (0..33).map(|i| format!("\"p{i}\"")).collect();
        let t = CARGO_TOML.replace("[\"cargo\", \"rustc\"]", &format!("[{}]", procs.join(", ")));
        assert!(validate_str(&t, OriginKind::Builtin).is_err());
    }

    #[test]
    fn relative_paths_and_tool_names_strict() {
        for bad in [
            "..",
            "../x",
            "a/../b",
            "/abs",
            "./a",
            "a/./b",
            "a//b",
            "a/",
            "*",
            "a/*.crate",
            "a\\b",
            "a?b",
        ] {
            let t = CARGO_TOML.replace(
                "relative_path = \".cargo/registry/cache\"",
                &format!("relative_path = {bad:?}"),
            );
            assert!(
                validate_str(&t, OriginKind::Builtin).is_err(),
                "rel path {bad:?} accepted"
            );
        }
        for bad_tool in ["/usr/bin/cargo", "../cargo", "cargo clean", "Cargo"] {
            let t = CARGO_TOML.replace(
                "requires_tools = [\"cargo\"]",
                &format!("requires_tools = [{bad_tool:?}]"),
            );
            assert!(
                validate_str(&t, OriginKind::Builtin).is_err(),
                "tool {bad_tool}"
            );
        }
    }

    #[test]
    fn root_id_condition_and_local_rules_policy() {
        let no_root = LOCAL_TOML.replace("root_id = \"app-cache\"\n", "");
        assert!(validate_str(&no_root, OriginKind::Local).is_err());
        let extra_root = CARGO_TOML.replace(
            "scope = \"user_home\"",
            "scope = \"user_home\"\nroot_id = \"x\"",
        );
        assert!(validate_str(&extra_root, OriginKind::Builtin).is_err());

        let unsafe_local = local_valid().replace("safety = \"caution\"", "safety = \"safe\"");
        assert!(validate_str(&unsafe_local, OriginKind::Local).is_err());
        let auto_local = local_valid() + "\nauto = true\n";
        assert!(validate_str(&auto_local, OriginKind::Local).is_err());
        let builtin_provider_local = local_valid().replace(
            "provider = \"aged_cache_files\"",
            "provider = \"cargo_downloads\"",
        );
        assert!(validate_str(&builtin_provider_local, OriginKind::Local).is_err());
        // Wrong namespace for origin.
        assert!(validate_str(
            &local_valid().replace("id = \"local.app-cache\"", "id = \"builtin.app-cache\""),
            OriginKind::Local
        )
        .is_err());
        // Local origin cannot use builtin provider (tested above), builtin cannot use local provider.
        assert!(validate_str(
            &CARGO_TOML.replace(
                "provider = \"cargo_downloads\"",
                "provider = \"aged_cache_files\""
            ),
            OriginKind::Builtin
        )
        .is_err());
    }

    #[test]
    fn provider_minimum_processes_and_id_syntax() {
        let missing_req = CARGO_TOML.replace(
            "processes = [\"cargo\", \"rustc\"]",
            "processes = [\"rustc\"]",
        );
        assert!(validate_str(&missing_req, OriginKind::Builtin).is_err());
        // Omitting [activity] entirely fails cargo's required `cargo` process check.
        let no_act = CARGO_TOML.split("[activity]").next().unwrap().to_string();
        assert!(validate_str(&no_act, OriginKind::Builtin).is_err());
        for bad_id in [
            "builtin.",
            "builtin.-bad",
            "builtin.Upper",
            "builtin.a b",
            &format!("builtin.{}", "a".repeat(65)),
        ] {
            let t = CARGO_TOML.replace("builtin.cargo-downloads", bad_id);
            assert!(
                validate_str(&t, OriginKind::Builtin).is_err(),
                "id {bad_id}"
            );
        }
        // Auto true rejected because allowlist is empty.
        assert!(validate_str(
            &CARGO_TOML.replace("auto = false", "auto = true"),
            OriginKind::Builtin
        )
        .is_err());
        // Control characters in labels rejected.
        assert!(validate_str(
            &CARGO_TOML.replace("Cargo download cache", "Bad\u{7}label"),
            OriginKind::Builtin
        )
        .is_err());
    }

    #[test]
    fn toml_syntax_error_reports_line_without_panic() {
        let t = CARGO_TOML.replace("revision = 1", "revision = [");
        let e = validate_str(&t, OriginKind::Builtin).unwrap_err();
        assert!(e[0].contains("line"), "{e:?}");
        assert!(join_rel(Path::new("/base"), "../x").is_err());
        assert_eq!(
            join_rel(Path::new("/base"), "a/b").unwrap(),
            Path::new("/base/a/b")
        );
    }

    #[test]
    fn error_lines_never_split_a_multibyte_character() {
        // Offset 1 is inside "é" (2 bytes): str slicing there would panic.
        assert_eq!(line_of("é\nb", 1), 1);
        assert_eq!(line_of("a\nb", 2), 2);
        assert_eq!(line_of("a\nb", 99), 2);
        assert_eq!(line_of("", 0), 1);
        // A real parse error after non-ASCII text reports its line.
        let errs = validate_str("name = \"ü\"\nid = = 1\n", OriginKind::Local).unwrap_err();
        assert!(errs[0].contains("line 2"), "{errs:?}");
    }
}
