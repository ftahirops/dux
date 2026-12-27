//! Container runtime API providers (C09 Containers, A6.8–13 and A6.24).
//! Runtime APIs only — internal stores (/var/lib/docker, /var/lib/containerd,
//! /var/lib/containers) are NEVER traversed. All four cleaner definitions are
//! report-only; destructive container cleanup stays on legacy surfaces with
//! their A6 confirmations.

use super::activity::ProcessTable;
use super::pkg;
use super::preview::{Estimate, InstancePlan, Reason, Status};
use super::registry;
use super::schema::CleanerDef;
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DfRow {
    pub kind: String,
    pub total_count: u64,
    pub active: u64,
    pub reclaimable_bytes: u64,
}

/// Parse SI (kB, MB, GB, TB) or binary (KiB, MiB...) size strings strictly.
pub fn parse_strict_bytes(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty size string".into());
    }
    let split = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let (num_s, unit_s) = s.split_at(split);
    let unit = unit_s.trim();
    let mult: f64 = match unit {
        "B" | "" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "KiB" => 1024.0,
        "MiB" => 1_048_576.0,
        "GiB" => 1_073_741_824.0,
        "TiB" => 1_099_511_627_776.0,
        _ => return Err(format!("unknown size unit `{unit}`")),
    };
    let n: f64 = num_s
        .trim()
        .parse()
        .map_err(|_| format!("invalid size number `{num_s}`"))?;
    let bytes = n * mult;
    if !bytes.is_finite() || bytes < 0.0 || bytes > u64::MAX as f64 {
        return Err("size out of range".into());
    }
    Ok(bytes.round() as u64)
}

fn field_u64(v: &Value, key: &str) -> Result<u64, String> {
    match v.get(key) {
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| format!("field {key} is not a non-negative integer")),
        Some(Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("field {key} is not an integer string: {s}")),
        _ => Err(format!("missing field {key}")),
    }
}

fn reclaimable_size(v: &Value) -> Result<u64, String> {
    match v.get("Reclaimable") {
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| "Reclaimable not a non-negative integer".to_string()),
        Some(Value::String(s)) => {
            // Docker prints e.g. "6.211GB (59%)" or "0B".
            let token = s.split_whitespace().next().unwrap_or("");
            parse_strict_bytes(token)
        }
        _ => Err("missing Reclaimable field".into()),
    }
}

fn df_rows_from_value(v: &Value) -> Result<Vec<DfRow>, String> {
    let arr: Vec<&Value> = match v {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![v],
        _ => return Err("runtime df JSON must be an object or array".into()),
    };
    let mut out = Vec::new();
    for row in arr {
        let kind = row
            .get("Type")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "df row missing Type".to_string())?
            .to_string();
        out.push(DfRow {
            kind,
            total_count: field_u64(row, "TotalCount")?,
            active: field_u64(row, "Active")?,
            reclaimable_bytes: reclaimable_size(row)?,
        });
    }
    Ok(out)
}

/// Accepts `docker system df --format '{{json .}}'` JSONL (one JSON object per
/// line) or a JSON array (podman `--format json`).
pub fn parse_docker_df(text: &str) -> Result<Vec<DfRow>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty docker system df output".into());
    }
    if trimmed.starts_with('[') {
        let v: Value =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid JSON array: {e}"))?;
        return df_rows_from_value(&v);
    }
    let mut out = Vec::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(l).map_err(|e| format!("invalid df JSON line: {e}"))?;
        out.extend(df_rows_from_value(&v)?);
    }
    if out.is_empty() {
        return Err("docker system df had no rows".into());
    }
    Ok(out)
}

/// Unreferenced CRI images (not referenced by any running OR stopped container)
/// and their sum of reported sizes (bytes) from `crictl` JSON APIs.
pub fn unused_cri_images(images_json: &str, ps_json: &str) -> Result<(u64, u64), String> {
    let ids = unused_cri_image_ids(images_json, ps_json)?;
    let mut bytes = 0u64;
    for (_, sz) in &ids {
        bytes = bytes
            .checked_add(*sz)
            .ok_or_else(|| "CRI image size sum overflow".to_string())?;
    }
    Ok((ids.len() as u64, bytes))
}

/// Image IDs `crictl rmi --prune` may remove (no running or stopped container
/// references them by id, tag or digest, and the runtime has not pinned them)
/// with their reported sizes, sorted by id.
pub fn unused_cri_image_ids(
    images_json: &str,
    ps_json: &str,
) -> Result<Vec<(String, u64)>, String> {
    let imgs: Value =
        serde_json::from_str(images_json).map_err(|e| format!("crictl images JSON: {e}"))?;
    let ps: Value = serde_json::from_str(ps_json).map_err(|e| format!("crictl ps JSON: {e}"))?;
    let img_arr = imgs
        .get("images")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "crictl images missing `images` array".to_string())?;
    let cont_arr = ps
        .get("containers")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "crictl ps missing `containers` array".to_string())?;

    let mut used_refs: HashSet<String> = HashSet::new();
    for c in cont_arr {
        if let Some(s) = c
            .get("image")
            .and_then(|i| i.get("image"))
            .and_then(|x| x.as_str())
        {
            used_refs.insert(s.to_string());
        }
        if let Some(s) = c.get("imageRef").and_then(|x| x.as_str()) {
            used_refs.insert(s.to_string());
        }
        if let Some(s) = c.get("image").and_then(|x| x.as_str()) {
            used_refs.insert(s.to_string());
        }
    }

    let mut out = Vec::new();
    for im in img_arr {
        let id = im.get("id").and_then(|x| x.as_str()).unwrap_or("");
        let tags: Vec<String> = im
            .get("repoTags")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let digests: Vec<String> = im
            .get("repoDigests")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let referenced = used_refs.contains(id)
            || tags.iter().any(|t| used_refs.contains(t))
            || digests.iter().any(|d| used_refs.contains(d));
        // The runtime never removes a pinned image (the pod sandbox image).
        let pinned = im.get("pinned").and_then(|x| x.as_bool()).unwrap_or(false);
        if referenced || pinned {
            continue;
        }
        if id.is_empty()
            || id.len() > 160
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b':' || b == b'.' || b == b'-')
        {
            return Err("crictl image id is not a plain identifier".into());
        }
        let sz: u64 = match im.get("size") {
            Some(Value::Number(n)) => n
                .as_u64()
                .ok_or_else(|| "image size negative".to_string())?,
            Some(Value::String(s)) => s
                .trim()
                .parse()
                .map_err(|_| "image size string invalid".to_string())?,
            _ => return Err("image entry missing size".into()),
        };
        out.push((id.to_string(), sz));
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn summary_row(def: &CleanerDef, target: PathBuf) -> InstancePlan {
    let mut p = registry::base_instance_from_def(def, target.clone(), target, 0);
    p.report_only = true;
    p.native_program = None;
    p.native_args.clear();
    p.estimate = Estimate::Estimated;
    p
}

fn finalize_runtime(mut p: InstancePlan, result: Result<(u64, u64), String>) -> InstancePlan {
    p.observed_at = crate::util::now_secs();
    match result {
        Err(e) => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.native_items = 0;
            p.native_bytes = Some(0);
            p.manual_hint = format!(
                "Runtime API query failed ({}); no estimate shown.",
                short(&e)
            );
        }
        Ok((0, _)) => {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
            p.native_items = 0;
            p.native_bytes = Some(0);
            p.manual_hint = "Runtime API reports nothing reclaimable in this group.".into();
        }
        Ok((count, bytes)) => {
            p.status = Status::Eligible;
            p.reason = None;
            p.native_items = count;
            p.native_bytes = Some(bytes);
        }
    }
    // `uses_native_counts` requires empty files for report-only native counts.
    p.files.clear();
    debug_assert!(preview_status_ok(p.status, p.reason));
    p
}

fn preview_status_ok(s: Status, r: Option<Reason>) -> bool {
    super::preview::status_reason_valid(s, r)
}

fn short(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect()
}

/// Pure Docker/podman system-df summary planner: images + build cache only
/// (volumes and stopped containers are NOT summed into cleaner reclaimable
/// totals, preserving A6.11/A6.12/A6.24 boundaries).
pub fn plan_docker_like_df(def: &CleanerDef, text: &str) -> InstancePlan {
    let p = summary_row(def, PathBuf::from("/var/lib/docker"));
    let parsed = parse_docker_df(text).map(|rows| {
        let mut count = 0u64;
        let mut bytes = 0u64;
        for r in rows {
            if r.kind.eq_ignore_ascii_case("images") || r.kind.eq_ignore_ascii_case("build cache") {
                count = count.saturating_add(r.total_count.saturating_sub(r.active));
                bytes = bytes.saturating_add(r.reclaimable_bytes);
            }
        }
        (count, bytes)
    });
    let mut out = finalize_runtime(p, parsed);
    out.manual_hint = format!(
        "Report-only runtime summary (images + build cache; named volumes and stopped containers excluded). {}",
        def.recovery
    );
    out
}

pub fn plan_buildkit_df(def: &CleanerDef, text: &str) -> InstancePlan {
    let p = summary_row(def, PathBuf::from("/var/lib/docker"));
    let parsed = parse_docker_df(text).map(|rows| {
        let mut count = 0u64;
        let mut bytes = 0u64;
        for r in rows {
            if r.kind.eq_ignore_ascii_case("build cache") {
                count = count.saturating_add(r.total_count.saturating_sub(r.active));
                bytes = bytes.saturating_add(r.reclaimable_bytes);
            }
        }
        (count, bytes)
    });
    let mut out = finalize_runtime(p, parsed);
    out.manual_hint = "Report-only BuildKit cache summary via runtime API. Manual hint: `docker builder prune` (choose your own filter) or legacy `dux fix`.".into();
    out
}

pub fn plan_cri_images(def: &CleanerDef, images_json: &str, ps_json: &str) -> InstancePlan {
    let p = summary_row(def, PathBuf::from("/run/containerd"));
    let mut out = finalize_runtime(p, unused_cri_images(images_json, ps_json));
    if out.status == Status::Eligible {
        if let Ok(ids) = unused_cri_image_ids(images_json, ps_json) {
            out.packages = ids.into_iter().map(|(id, _)| (id, None)).collect();
        }
    }
    out.manual_hint = "Report-only unreferenced CRI image list via crictl API; images used by running or stopped containers are kept. Manage with `crictl`/`k8s` tooling manually.".into();
    out
}

fn run_json_cmd(tool: &str, args: &[&str]) -> Result<String, String> {
    let out = pkg::run_pinned(tool, args, std::time::Duration::from_secs(30))?;
    if !out.status.success() {
        return Err(format!("{tool} exited {}", out.status.code().unwrap_or(-1)));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("{tool} output not UTF-8"))
}

/// Production container runtime summary for one definition. `tool_present`
/// is checked by callers or via `trusted_tool`; `missing_tool` is reported as
/// `unavailable` when runtime CLI is absent.
pub fn collect_runtime_plan(def: &CleanerDef) -> InstancePlan {
    let (target, tool) = match def.provider.as_str() {
        "docker_runtime_preview" | "buildkit_runtime_preview" => ("/var/lib/docker", "docker"),
        "podman_runtime_preview" => ("/var/lib/containers", "podman"),
        "containerd_runtime_preview" => ("/run/containerd", "crictl"),
        _ => ("/", "docker"),
    };
    if pkg::trusted_tool(tool).is_none() && crate::util::which(tool).is_none() {
        let mut p = summary_row(def, PathBuf::from(target));
        p.status = Status::Unavailable;
        p.reason = Some(Reason::MissingTool);
        p.manual_hint = format!("Runtime CLI `{tool}` is not installed");
        return p;
    }
    // Keep _table reference unused; runtime API plans do not scan process paths.
    let _ = std::mem::size_of::<ProcessTable>();
    match def.provider.as_str() {
        "docker_runtime_preview" => {
            match run_json_cmd("docker", &["system", "df", "--format", "{{json .}}"]) {
                Ok(t) => plan_docker_like_df(def, &t),
                Err(_) => finalize_runtime(
                    summary_row(def, PathBuf::from(target)),
                    Err("docker system df failed".into()),
                ),
            }
        }
        "buildkit_runtime_preview" => {
            match run_json_cmd("docker", &["system", "df", "--format", "{{json .}}"]) {
                Ok(t) => plan_buildkit_df(def, &t),
                Err(_) => finalize_runtime(
                    summary_row(def, PathBuf::from(target)),
                    Err("docker system df failed".into()),
                ),
            }
        }
        "podman_runtime_preview" => {
            match run_json_cmd("podman", &["system", "df", "--format", "json"]) {
                Ok(t) => plan_docker_like_df(def, &t),
                Err(_) => finalize_runtime(
                    summary_row(def, PathBuf::from(target)),
                    Err("podman system df failed".into()),
                ),
            }
        }
        "containerd_runtime_preview" => {
            let a = super::kube::run_crictl(&["images", "-o", "json"]);
            let b = super::kube::run_crictl(&["ps", "-a", "-o", "json"]);
            match (a, b) {
                (Ok(ij), Ok(pj)) => {
                    let mut p = plan_cri_images(def, &ij, &pj);
                    let gc = std::fs::read_to_string(super::kube::KUBELET_CONFIG)
                        .ok()
                        .map(|t| super::kube::parse_kubelet_gc(&t));
                    super::kube::promote_cri(&mut p, &super::kube::crictl_prefix(), gc.as_ref());
                    p
                }
                _ => finalize_runtime(
                    summary_row(def, PathBuf::from(target)),
                    Err("crictl API query failed".into()),
                ),
            }
        }
        _ => finalize_runtime(
            summary_row(def, PathBuf::from(target)),
            Err("unknown runtime provider".into()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::validate;
    use std::path::Path;

    fn def_for(provider: &str) -> CleanerDef {
        let defs = crate::cleaners::registry::builtin_defs().unwrap();
        defs.into_iter().find(|d| d.provider == provider).unwrap()
    }

    #[test]
    fn real_docker_df_format_and_volume_exclusion() {
        let real = concat!(
            "{\"Active\":\"8\",\"Reclaimable\":\"6.211GB (59%)\",\"Size\":\"10.48GB\",\"TotalCount\":\"19\",\"Type\":\"Images\"}\n",
            "{\"Active\":\"11\",\"Reclaimable\":\"0B (0%)\",\"Size\":\"249.9kB\",\"TotalCount\":\"11\",\"Type\":\"Containers\"}\n",
            "{\"Active\":\"7\",\"Reclaimable\":\"0B (0%)\",\"Size\":\"1.245GB\",\"TotalCount\":\"7\",\"Type\":\"Local Volumes\"}\n",
            "{\"Active\":\"0\",\"Reclaimable\":\"0B\",\"Size\":\"0B\",\"TotalCount\":\"0\",\"Type\":\"Build Cache\"}\n",
        );
        let rows = parse_docker_df(real).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].reclaimable_bytes, 6_211_000_000);
        let d = def_for("docker_runtime_preview");
        let p = plan_docker_like_df(&d, real);
        assert_eq!(p.status, Status::Eligible);
        assert!(p.report_only && p.native_program.is_none());
        assert_eq!(
            p.native_bytes,
            Some(6_211_000_000),
            "volumes/containers excluded from total"
        );
        assert_eq!(p.native_items, 11);
        assert_eq!(p.to_summary_json()["auto_eligible"], false);

        let bk = plan_buildkit_df(&def_for("buildkit_runtime_preview"), real);
        assert_eq!(
            bk.status,
            Status::Blocked,
            "zero build cache -> retained/blocked"
        );
        assert_eq!(bk.reason, Some(Reason::Retained));

        assert!(parse_strict_bytes("garbage").is_err());
        assert!(parse_docker_df("{\"Type\":\"Images\"}").is_err());
        assert!(validate::valid_label("ok", 120));
    }

    #[test]
    fn podman_json_array_and_cri_unused_images() {
        let arr = r#"[{"Type":"images","TotalCount":4,"Active":1,"Reclaimable":"2GB"},{"Type":"volumes","TotalCount":5,"Active":0,"Reclaimable":"9GB"}]"#;
        let p = plan_docker_like_df(&def_for("podman_runtime_preview"), arr);
        assert_eq!(p.status, Status::Eligible);
        assert_eq!(p.native_bytes, Some(2_000_000_000));

        let imgs = r#"{"images":[
            {"id":"sha256:aaa","repoTags":["nginx:1.27"],"size":"100000000"},
            {"id":"sha256:bbb","repoTags":["unused:1"],"size":"200000000"},
            {"id":"sha256:ccc","repoTags":["oldstopped:1"],"size":"300000000"}
        ]}"#;
        let ps = r#"{"containers":[
            {"image":{"image":"sha256:aaa","user_specified_image":"nginx:1.27"}},
            {"image":{"image":"oldstopped:1"}}
        ]}"#;
        let (n, b) = unused_cri_images(imgs, ps).unwrap();
        assert_eq!(n, 1, "only image not used by running or stopped containers");
        assert_eq!(b, 200_000_000);
        assert!(unused_cri_images("{bad", ps).is_err());
        let cp = plan_cri_images(&def_for("containerd_runtime_preview"), imgs, ps);
        assert_eq!(cp.status, Status::Eligible);
        assert_eq!(cp.native_bytes, Some(200_000_000));
        assert!(cp.native_program.is_none());
    }

    #[test]
    fn container_internal_stores_never_touched() {
        for p in [
            "/var/lib/docker",
            "/var/lib/containerd",
            "/var/lib/containers",
        ] {
            assert!(crate::catalog::never(p), "{p} must be never-listed");
            assert!(!crate::catalog::known_dir(Path::new(p)));
        }
    }

    #[test]
    fn strict_sizes_cover_every_unit_and_reject_the_rest() {
        for (t, want) in [
            ("0B", 0u64),
            ("12", 12),
            ("1kB", 1_000),
            ("1KB", 1_000),
            ("2MB", 2_000_000),
            ("1.5GB", 1_500_000_000),
            ("1TB", 1_000_000_000_000),
            ("1KiB", 1024),
            ("1MiB", 1 << 20),
            ("1GiB", 1 << 30),
            ("1TiB", 1 << 40),
            (" 3 MB ", 3_000_000),
        ] {
            assert_eq!(parse_strict_bytes(t), Ok(want), "{t}");
        }
        for bad in ["", "  ", "5PB", "x5MB", "-1B", "1e400B", "NaNB"] {
            assert!(parse_strict_bytes(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn df_rows_accept_numbers_or_strings_and_reject_malformed_rows() {
        let num = r#"[{"Type":"Images","TotalCount":3,"Active":1,"Reclaimable":5}]"#;
        let rows = parse_docker_df(num).unwrap();
        assert_eq!((rows[0].total_count, rows[0].active), (3, 1));
        assert_eq!(rows[0].reclaimable_bytes, 5);
        for bad in [
            "",
            "   \n  ",
            "[1, 2",
            "{not json}",
            "\"text\"",
            r#"[{"TotalCount":1,"Active":0,"Reclaimable":"1B"}]"#,
            r#"[{"Type":"Images","TotalCount":-1,"Active":0,"Reclaimable":"1B"}]"#,
            r#"[{"Type":"Images","TotalCount":"x","Active":0,"Reclaimable":"1B"}]"#,
            r#"[{"Type":"Images","TotalCount":1,"Active":0,"Reclaimable":-5}]"#,
            r#"[{"Type":"Images","TotalCount":1,"Active":0,"Reclaimable":true}]"#,
            r#"[{"Type":"Images","TotalCount":1,"Active":0}]"#,
            "7",
        ] {
            assert!(parse_docker_df(bad).is_err(), "{bad}");
        }
        // Blank lines inside JSONL are skipped.
        let jl = "{\"Type\":\"Build Cache\",\"TotalCount\":\"2\",\"Active\":\"0\",\"Reclaimable\":\"1kB\"}\n\n";
        assert_eq!(parse_docker_df(jl).unwrap().len(), 1);
        // A runtime error never shows an estimate.
        let p = plan_docker_like_df(&def_for("docker_runtime_preview"), "garbage");
        assert_eq!(p.status, Status::Blocked);
        assert_eq!(p.reason, Some(Reason::VisibilityUnknown));
        assert_eq!(p.native_bytes, Some(0));
        let bk = plan_buildkit_df(&def_for("buildkit_runtime_preview"), jl);
        assert_eq!(bk.status, Status::Eligible);
        assert_eq!((bk.native_items, bk.native_bytes), (2, Some(1000)));
    }

    #[test]
    fn cri_image_screening_covers_refs_digests_and_bad_sizes() {
        let ps = r#"{"containers":[{"imageRef":"sha256:ref"},{"image":"by-string"}]}"#;
        let imgs = r#"{"images":[
            {"id":"sha256:ref","size":1},
            {"id":"x","repoTags":["by-string"],"size":2},
            {"id":"y","repoDigests":["by-string"],"size":3},
            {"id":"z","size":4}
        ]}"#;
        assert_eq!(unused_cri_images(imgs, ps), Ok((1, 4)));
        let ok_ps = r#"{"containers":[]}"#;
        for bad in [
            r#"{"nope":[]}"#,
            r#"{"images":[{"id":"a","size":-1}]}"#,
            r#"{"images":[{"id":"a","size":"big"}]}"#,
            r#"{"images":[{"id":"a"}]}"#,
            r#"{"images":[{"id":"a","size":18446744073709551615},{"id":"b","size":1}]}"#,
        ] {
            assert!(unused_cri_images(bad, ok_ps).is_err(), "{bad}");
        }
        assert!(unused_cri_images(imgs, "{").is_err());
        assert!(unused_cri_images(imgs, r#"{"x":1}"#).is_err());
        let none = plan_cri_images(
            &def_for("containerd_runtime_preview"),
            r#"{"images":[]}"#,
            ok_ps,
        );
        assert_eq!(none.status, Status::Blocked);
        assert_eq!(none.reason, Some(Reason::Retained));
        assert!(short("a\u{7}b").contains("a b"));
    }
}
