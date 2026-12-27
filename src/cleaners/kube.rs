//! Kubernetes and containerd nodes (kubelet, k3s, rke2): unused CRI images
//! through `crictl rmi --prune`, container logs of pods that no longer exist,
//! emptyDir volumes of deleted pods, and kubelet image GC thresholds as
//! advice. The CRI pod list (`crictl pods -o json`) is the only authority for
//! "this pod is gone"; when it cannot be read, nothing is offered. Live pods'
//! logs and kubelet state are never selected.

use super::activity::ProcessTable;
use super::preview::{Estimate, InstancePlan, Reason, Status};
use super::registry;
use super::schema::CleanerDef;
use serde_json::Value;
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const POD_LOG_ROOT: &str = "/var/log/pods";
pub const KUBELET_PODS: &str = "/var/lib/kubelet/pods";
pub const KUBELET_CONFIG: &str = "/var/lib/kubelet/config.yaml";
/// containerd socket of k3s and rke2 (they keep their own containerd).
pub const K3S_SOCK: &str = "/run/k3s/containerd/containerd.sock";

/// Global crictl flags: k3s/rke2 nodes without `/etc/crictl.yaml` need the
/// runtime endpoint of their embedded containerd.
pub fn crictl_prefix() -> Vec<String> {
    crictl_prefix_for(
        Path::new("/etc/crictl.yaml").exists(),
        Path::new(K3S_SOCK).exists(),
    )
}

pub fn crictl_prefix_for(config_present: bool, k3s_socket: bool) -> Vec<String> {
    if !config_present && k3s_socket {
        vec!["--runtime-endpoint".into(), format!("unix://{K3S_SOCK}")]
    } else {
        Vec::new()
    }
}

/// Run crictl read-only with fixed arguments (pinned environment, 30 s cap).
pub fn run_crictl(args: &[&str]) -> Result<String, String> {
    let prefix = crictl_prefix();
    let mut all: Vec<&str> = prefix.iter().map(String::as_str).collect();
    all.extend_from_slice(args);
    let out = super::pkg::run_pinned("crictl", &all, std::time::Duration::from_secs(30))?;
    if !out.status.success() {
        return Err(format!("crictl exited {}", out.status.code().unwrap_or(-1)));
    }
    String::from_utf8(out.stdout).map_err(|_| "crictl output not UTF-8".to_string())
}

fn valid_pod_uid(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Pod UIDs of every sandbox crictl knows (ready or not ready: a not-ready
/// sandbox still belongs to a pod the kubelet may restart).
pub fn parse_crictl_pod_uids(json: &str) -> Result<BTreeSet<String>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("crictl pods JSON: {e}"))?;
    let items = v
        .get("items")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "crictl pods missing `items` array".to_string())?;
    let mut out = BTreeSet::new();
    for it in items {
        let uid = it
            .get("metadata")
            .and_then(|m| m.get("uid"))
            .and_then(|u| u.as_str())
            .ok_or_else(|| "crictl pod without metadata.uid".to_string())?;
        if !valid_pod_uid(uid) {
            return Err("crictl pod uid is not a UID".into());
        }
        out.insert(uid.to_ascii_lowercase());
    }
    Ok(out)
}

/// UID of a `/var/log/pods/<namespace>_<name>_<uid>` folder.
pub fn pod_log_dir_uid(name: &str) -> Option<String> {
    let (_, uid) = name.rsplit_once('_')?;
    valid_pod_uid(uid).then(|| uid.to_ascii_lowercase())
}

/// Live pods as the runtime sees them, refusing an empty list while a
/// kubelet runs (wrong endpoint or a runtime still starting).
pub fn live_pods(
    listed: Result<BTreeSet<String>, String>,
    kubelet_running: bool,
) -> Result<BTreeSet<String>, String> {
    let set = listed?;
    if set.is_empty() && kubelet_running {
        return Err("crictl lists no pods while a kubelet runs; cannot tell dead pods".into());
    }
    Ok(set)
}

pub fn kubelet_running(table: &ProcessTable) -> bool {
    table.rows.iter().any(|r| {
        matches!(
            r.comm.as_str(),
            "kubelet" | "k3s-server" | "k3s-agent" | "k3s" | "rke2"
        )
    })
}

fn is_pod_log_name(name: &str) -> bool {
    // N.log, N.log.gz and N.log.<timestamp> (kubelet rotation).
    let Some((stem, rest)) = name.split_once(".log") else {
        return false;
    };
    !stem.is_empty()
        && stem.bytes().all(|b| b.is_ascii_digit())
        && (rest.is_empty()
            || rest == ".gz"
            || (rest.starts_with('.')
                && rest[1..]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')))
}

fn blocked_row(def: &CleanerDef, target: &Path, reason: Reason, hint: String) -> InstancePlan {
    let mut p =
        registry::base_instance_from_def(def, target.to_path_buf(), target.to_path_buf(), 0);
    p.status = if matches!(reason, Reason::MissingMarker | Reason::MissingTool) {
        Status::Unavailable
    } else {
        Status::Blocked
    };
    p.reason = Some(reason);
    p.manual_hint = hint;
    p.finalize_status();
    p
}

fn real_dir(p: &Path) -> Option<std::fs::Metadata> {
    std::fs::symlink_metadata(p)
        .ok()
        .filter(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// Container logs of pods the runtime no longer lists, one instance per pod
/// folder (so a live pod's open log never blocks a dead pod's cleanup and a
/// dead pod's folder is checked for open files on its own).
pub fn plan_dead_pod_logs_with(
    def: &CleanerDef,
    table: &ProcessTable,
    root: &Path,
    live: Result<BTreeSet<String>, String>,
    now: i64,
) -> Vec<InstancePlan> {
    if real_dir(root).is_none() {
        return vec![blocked_row(
            def,
            root,
            Reason::MissingMarker,
            "no /var/log/pods on this host".into(),
        )];
    }
    let live = match live {
        Ok(l) => l,
        Err(e) => {
            return vec![blocked_row(
                def,
                root,
                Reason::VisibilityUnknown,
                format!("pod list unavailable ({}); nothing offered", short(&e)),
            )]
        }
    };
    let mut out = Vec::new();
    let mut names: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    names.sort();
    for dir in names {
        let name = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let Some(uid) = pod_log_dir_uid(&name) else {
            continue;
        };
        if live.contains(&uid) || real_dir(&dir).is_none() {
            continue;
        }
        let mut p = registry::base_instance_from_def(def, dir.clone(), dir.clone(), 0);
        p.observed_at = now;
        p.estimate = Estimate::Allocated;
        p.manual_hint = format!("pod {uid} is not in `crictl pods`; its logs are history only");
        let walk = registry::enumerate_walk(
            &dir,
            def.retention.minimum_age_days,
            now,
            &[],
            2,
            &[],
            false,
            false,
            false,
            0,
            true,
        );
        if walk.overflow {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.finalize_status();
            out.push(p);
            continue;
        }
        p.files = walk
            .files
            .into_iter()
            .filter(|f| {
                f.path
                    .file_name()
                    .is_some_and(|n| is_pod_log_name(&n.to_string_lossy()))
            })
            .collect();
        registry::apply_activity_and_retention(&mut p, def, table);
        out.push(p);
    }
    if out.is_empty() {
        out.push(blocked_row(
            def,
            root,
            Reason::Retained,
            "every pod log folder belongs to a pod the runtime still lists".into(),
        ));
    }
    out
}

/// emptyDir volumes of pod UIDs the runtime no longer lists. A pod folder
/// changed in the last `minimum_age_days`, a volume on its own mount
/// (medium: Memory) and anything open or in use are never selected.
pub fn plan_orphan_emptydir_with(
    def: &CleanerDef,
    table: &ProcessTable,
    pods_root: &Path,
    live: Result<BTreeSet<String>, String>,
    now: i64,
) -> Vec<InstancePlan> {
    let Some(root_md) = real_dir(pods_root) else {
        return vec![blocked_row(
            def,
            pods_root,
            Reason::MissingMarker,
            "no kubelet pods folder on this host".into(),
        )];
    };
    let live = match live {
        Ok(l) => l,
        Err(e) => {
            return vec![blocked_row(
                def,
                pods_root,
                Reason::VisibilityUnknown,
                format!("pod list unavailable ({}); nothing offered", short(&e)),
            )]
        }
    };
    let mut out = Vec::new();
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(pods_root)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    dirs.sort();
    for pod in dirs {
        let uid = pod
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        if !valid_pod_uid(&uid) || live.contains(&uid) {
            continue;
        }
        let ed = pod.join("volumes/kubernetes.io~empty-dir");
        let Some(ed_md) = real_dir(&ed) else {
            continue;
        };
        let mut p = registry::base_instance_from_def(def, ed.clone(), ed.clone(), 0);
        p.observed_at = now;
        p.estimate = Estimate::Allocated;
        p.manual_hint =
            format!("pod {uid} is not in `crictl pods`; the kubelet normally removes this itself");
        if ed_md.dev() != root_md.dev() {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Protected);
            p.manual_hint = "emptyDir is on its own mount; never touched".into();
            p.finalize_status();
            out.push(p);
            continue;
        }
        let newest = super::retention::newest_mtime_in_tree(&pod, 8).unwrap_or(now);
        if super::preview::age_days(now, newest) < def.retention.minimum_age_days {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Retained);
            p.manual_hint = "the pod folder changed recently; waiting".into();
            p.finalize_status();
            out.push(p);
            continue;
        }
        let walk = registry::enumerate_walk(
            &ed,
            def.retention.minimum_age_days,
            now,
            &[],
            16,
            &[],
            false,
            false,
            false,
            0,
            true,
        );
        if walk.overflow {
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.finalize_status();
            out.push(p);
            continue;
        }
        p.files = walk.files;
        registry::apply_activity_and_retention(&mut p, def, table);
        out.push(p);
    }
    if out.is_empty() {
        out.push(blocked_row(
            def,
            pods_root,
            Reason::Retained,
            "no emptyDir volumes of deleted pods".into(),
        ));
    }
    out
}

/// Kubelet image garbage-collection settings (advice only).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcAdvice {
    pub high: Option<u64>,
    pub low: Option<u64>,
    pub min_age: Option<String>,
    pub max_age: Option<String>,
}

/// Top-level `key: value` lines of the kubelet config (a YAML subset; any
/// other structure is ignored).
pub fn parse_kubelet_gc(yaml: &str) -> GcAdvice {
    let mut a = GcAdvice::default();
    for line in yaml.lines() {
        if line.starts_with(' ') || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        let clean = |s: &str| -> Option<String> {
            (!s.is_empty()
                && s.len() <= 32
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.'))
            .then(|| s.to_string())
        };
        match k.trim() {
            "imageGCHighThresholdPercent" => a.high = v.parse().ok().filter(|n| *n <= 100),
            "imageGCLowThresholdPercent" => a.low = v.parse().ok().filter(|n| *n <= 100),
            "imageMinimumGCAge" => a.min_age = clean(v),
            "imageMaximumGCAge" => a.max_age = clean(v),
            _ => {}
        }
    }
    a
}

pub fn gc_advice_text(a: &GcAdvice) -> String {
    format!(
        "kubelet image GC starts at {}% disk use and frees down to {}% (imageGCHighThresholdPercent/imageGCLowThresholdPercent{}), minimum image age {}{}; lower them in {KUBELET_CONFIG} if images fill the disk before GC runs.",
        a.high.map(|n| n.to_string()).unwrap_or_else(|| "85 (default)".into()),
        a.low.map(|n| n.to_string()).unwrap_or_else(|| "80 (default)".into()),
        if a.high.is_none() && a.low.is_none() { ", not set" } else { "" },
        a.min_age.clone().unwrap_or_else(|| "2m (default)".into()),
        a.max_age
            .as_ref()
            .map(|m| format!(", maximum image age {m}"))
            .unwrap_or_default()
    )
}

/// Make an eligible CRI image preview actionable: `crictl rmi --prune`
/// removes exactly the images no container uses, which the preview listed
/// in `packages` (apply rechecks that the set did not grow).
pub fn promote_cri(p: &mut InstancePlan, prefix: &[String], gc: Option<&GcAdvice>) {
    let advice = gc.map(gc_advice_text).unwrap_or_default();
    if p.status == Status::Eligible && !p.packages.is_empty() {
        p.report_only = false;
        p.native_program = Some("crictl".into());
        let mut args = prefix.to_vec();
        args.extend(["rmi".to_string(), "--prune".to_string()]);
        p.native_args = args;
        p.manual_hint = format!(
            "crictl rmi --prune removes the {} listed images no running or stopped container uses; pulled again on demand. {advice}",
            p.packages.len()
        );
    } else if !advice.is_empty() {
        p.manual_hint = format!("{} {advice}", p.manual_hint);
    }
}

/// Apply-time recheck: the images crictl would prune now are a non-empty
/// subset of the previewed ones.
pub fn recheck_cri(shown: &[(String, Option<String>)]) -> bool {
    let (Ok(ij), Ok(pj)) = (
        run_crictl(&["images", "-o", "json"]),
        run_crictl(&["ps", "-a", "-o", "json"]),
    ) else {
        return false;
    };
    match super::runtime::unused_cri_image_ids(&ij, &pj) {
        Ok(ids) => subset_nonempty(ids.iter().map(|(i, _)| i.as_str()), shown),
        Err(_) => false,
    }
}

pub(crate) fn subset_nonempty<'a>(
    fresh: impl Iterator<Item = &'a str>,
    shown: &[(String, Option<String>)],
) -> bool {
    let shown: BTreeSet<&str> = shown.iter().map(|(n, _)| n.as_str()).collect();
    let mut any = false;
    for f in fresh {
        if !shown.contains(f) {
            return false;
        }
        any = true;
    }
    any
}

fn short(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(160)
        .collect()
}

/// Production collectors for the two kubelet providers.
pub fn collect(def: &CleanerDef, table: &ProcessTable, now: i64) -> Vec<InstancePlan> {
    let roots: &[&str] = match def.provider.as_str() {
        "kubelet_pod_logs" => &[POD_LOG_ROOT],
        _ => &[KUBELET_PODS],
    };
    let root = Path::new(roots[0]);
    if real_dir(root).is_none() {
        return vec![blocked_row(
            def,
            root,
            Reason::MissingMarker,
            "not a Kubernetes node".into(),
        )];
    }
    if super::pkg::trusted_tool("crictl").is_none() {
        return vec![blocked_row(
            def,
            root,
            Reason::MissingTool,
            "crictl is needed to tell live pods from dead ones".into(),
        )];
    }
    let listed = run_crictl(&["pods", "-o", "json"]).and_then(|t| parse_crictl_pod_uids(&t));
    let live = live_pods(listed, kubelet_running(table));
    match def.provider.as_str() {
        "kubelet_pod_logs" => plan_dead_pod_logs_with(def, table, root, live, now),
        _ => plan_orphan_emptydir_with(def, table, root, live, now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::activity::ProcessRow;

    pub(crate) fn def_for(provider: &str) -> CleanerDef {
        registry::builtin_defs()
            .unwrap()
            .into_iter()
            .find(|d| d.provider == provider)
            .unwrap()
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dux-kube-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_old(p: &Path, age_days: i64, len: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; len]).unwrap();
        let t = crate::util::now_secs() - age_days * 86_400;
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        let ts = [
            libc::timespec {
                tv_sec: t as _,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: t as _,
                tv_nsec: 0,
            },
        ];
        assert_eq!(
            unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    c.as_ptr(),
                    ts.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            },
            0
        );
    }

    const PODS_JSON: &str = r#"{"items":[
      {"id":"a1","metadata":{"name":"web-1","uid":"11111111-2222-3333-4444-555555555555","namespace":"default","attempt":0},"state":"SANDBOX_READY"},
      {"id":"b2","metadata":{"name":"job-x","uid":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","namespace":"batch","attempt":1},"state":"SANDBOX_NOTREADY"}
    ]}"#;

    #[test]
    fn crictl_pods_fixture_and_rejections() {
        let s = parse_crictl_pod_uids(PODS_JSON).unwrap();
        assert_eq!(s.len(), 2);
        assert!(s.contains("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(parse_crictl_pod_uids(r#"{"items":[{"metadata":{"uid":"../x"}}]}"#).is_err());
        assert!(parse_crictl_pod_uids(r#"{"pods":[]}"#).is_err());
        assert!(parse_crictl_pod_uids("not json").is_err());
        assert!(parse_crictl_pod_uids(r#"{"items":[]}"#).unwrap().is_empty());
        // An empty list while a kubelet runs proves nothing.
        assert!(live_pods(Ok(BTreeSet::new()), true).is_err());
        assert!(live_pods(Ok(BTreeSet::new()), false).is_ok());
        assert_eq!(
            pod_log_dir_uid(
                "kube-system_coredns-5d78c9869d-abcde_11111111-2222-3333-4444-555555555555"
            )
            .as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(pod_log_dir_uid("weird"), None);
        for ok in ["0.log", "3.log.gz", "1.log.20240101-120000", "12.log"] {
            assert!(is_pod_log_name(ok), "{ok}");
        }
        for no in ["x.log", "0.txt", "log", "0.log.lock;rm"] {
            assert!(!is_pod_log_name(no), "{no}");
        }
        assert_eq!(crictl_prefix_for(false, true).len(), 2);
        assert!(crictl_prefix_for(true, true).is_empty());
        assert!(crictl_prefix_for(false, false).is_empty());
    }

    #[test]
    fn dead_pod_logs_selected_live_pod_logs_never() {
        let root = tmp("logs");
        let live_uid = "11111111-2222-3333-4444-555555555555";
        let dead_uid = "99999999-8888-7777-6666-555555555555";
        let live_dir = root.join(format!("default_web-1_{live_uid}/app"));
        let dead_dir = root.join(format!("default_old-0_{dead_uid}/app"));
        write_old(&live_dir.join("0.log.20240101-000000"), 30, 4096);
        write_old(&live_dir.join("0.log"), 30, 4096);
        write_old(&dead_dir.join("0.log"), 3, 1 << 20);
        write_old(&dead_dir.join("1.log.gz"), 3, 1 << 20);
        write_old(&dead_dir.join("notes.txt"), 3, 4096);
        write_old(&dead_dir.join("2.log"), 0, 4096);
        let def = def_for("kubelet_pod_logs");
        let live = parse_crictl_pod_uids(PODS_JSON).unwrap();
        let now = crate::util::now_secs();
        let plans =
            plan_dead_pod_logs_with(&def, &ProcessTable::default(), &root, Ok(live.clone()), now);
        assert_eq!(plans.len(), 1, "one instance per dead pod only");
        let p = &plans[0];
        assert_eq!(p.status, Status::Eligible, "{:?}", p.reason);
        assert!(p.target.ends_with(format!("default_old-0_{dead_uid}")));
        let inc: Vec<String> = p
            .files
            .iter()
            .filter(|f| f.include)
            .map(|f| f.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(inc, vec!["0.log", "1.log.gz"]);
        assert!(p.files.iter().all(|f| !f
            .path
            .starts_with(root.join(format!("default_web-1_{live_uid}")))));

        // A process holding the dead pod's log open blocks that pod.
        let mut row = ProcessRow::test_row(5, 0, "tail");
        row.fd_targets.push(dead_dir.join("0.log"));
        let busy = ProcessTable {
            rows: vec![row],
            ..Default::default()
        };
        let b = plan_dead_pod_logs_with(&def, &busy, &root, Ok(live), now);
        assert_eq!(b[0].status, Status::Blocked);

        // No pod list: nothing offered.
        let u = plan_dead_pod_logs_with(
            &def,
            &ProcessTable::default(),
            &root,
            Err("crictl failed".into()),
            now,
        );
        assert_eq!(u.len(), 1);
        assert_eq!(u[0].reason, Some(Reason::VisibilityUnknown));
        assert_eq!(u[0].eligible_files(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn orphan_emptydir_only_for_deleted_idle_pods() {
        let root = tmp("ed");
        let live_uid = "11111111-2222-3333-4444-555555555555";
        let dead_uid = "99999999-8888-7777-6666-555555555555";
        let fresh_uid = "77777777-8888-7777-6666-555555555555";
        let ed = |u: &str| root.join(u).join("volumes/kubernetes.io~empty-dir/scratch");
        write_old(&ed(live_uid).join("data.bin"), 10, 1 << 20);
        write_old(&ed(dead_uid).join("data.bin"), 10, 2 << 20);
        write_old(&ed(fresh_uid).join("data.bin"), 10, 2 << 20);
        write_old(&root.join(fresh_uid).join("etc-hosts"), 0, 10);
        // Keep folder mtimes old too (the walk of the dead pod looks at files).
        let def = def_for("kubelet_emptydir_orphans");
        let live = parse_crictl_pod_uids(PODS_JSON).unwrap();
        let now = crate::util::now_secs();
        let plans = plan_orphan_emptydir_with(&def, &ProcessTable::default(), &root, Ok(live), now);
        let dead = plans
            .iter()
            .find(|p| p.target.starts_with(root.join(dead_uid)))
            .unwrap();
        assert_eq!(dead.status, Status::Eligible, "{:?}", dead.reason);
        assert_eq!(dead.eligible_files(), 1);
        let fresh = plans
            .iter()
            .find(|p| p.target.starts_with(root.join(fresh_uid)))
            .unwrap();
        assert_eq!(
            fresh.status,
            Status::Blocked,
            "recently changed pod folder waits"
        );
        assert!(
            plans
                .iter()
                .all(|p| !p.target.starts_with(root.join(live_uid))),
            "running pod never planned"
        );
        let none =
            plan_orphan_emptydir_with(&def, &ProcessTable::default(), &root, Err("x".into()), now);
        assert_eq!(none[0].eligible_files(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn gc_advice_and_cri_promotion() {
        let y = "apiVersion: kubelet.config.k8s.io/v1beta1\nkind: KubeletConfiguration\nimageGCHighThresholdPercent: 90\nimageGCLowThresholdPercent: 70\nimageMinimumGCAge: 5m\nevictionHard:\n  imagefs.available: 15%\n";
        let a = parse_kubelet_gc(y);
        assert_eq!(a.high, Some(90));
        assert_eq!(a.low, Some(70));
        assert_eq!(a.min_age.as_deref(), Some("5m"));
        let t = gc_advice_text(&a);
        assert!(t.contains("90%") && t.contains("70%"));
        assert!(gc_advice_text(&parse_kubelet_gc("")).contains("85 (default)"));

        let images = r#"{"images":[
          {"id":"sha256:aaa","repoTags":["nginx:1.25"],"repoDigests":[],"size":"1000","pinned":false},
          {"id":"sha256:bbb","repoTags":["redis:7"],"repoDigests":[],"size":"2000"},
          {"id":"sha256:ccc","repoTags":["registry.k8s.io/pause:3.9"],"repoDigests":[],"size":"300","pinned":true}
        ]}"#;
        let ps = r#"{"containers":[{"id":"c1","image":{"image":"sha256:aaa"},"imageRef":"sha256:aaa","state":"CONTAINER_EXITED"}]}"#;
        let ids = crate::cleaners::runtime::unused_cri_image_ids(images, ps).unwrap();
        assert_eq!(
            ids,
            vec![("sha256:bbb".to_string(), 2000)],
            "stopped-container and pinned images kept"
        );
        let def = def_for("containerd_runtime_preview");
        let mut p = crate::cleaners::runtime::plan_cri_images(&def, images, ps);
        assert_eq!(p.status, Status::Eligible);
        promote_cri(&mut p, &crictl_prefix_for(false, true), Some(&a));
        assert!(!p.report_only);
        assert_eq!(p.native_program.as_deref(), Some("crictl"));
        assert_eq!(
            p.native_args[2..],
            ["rmi".to_string(), "--prune".to_string()]
        );
        assert_eq!(p.eligible_bytes(), Some(2000));
        assert!(p.manual_hint.contains("90%"));
        assert!(subset_nonempty(["sha256:bbb"].into_iter(), &p.packages));
        assert!(!subset_nonempty(
            ["sha256:bbb", "sha256:new"].into_iter(),
            &p.packages
        ));
        assert!(!subset_nonempty(std::iter::empty(), &p.packages));
        let bad = r#"{"images":[{"id":"x;rm -rf /","repoTags":[],"size":"1"}]}"#;
        assert!(crate::cleaners::runtime::unused_cri_image_ids(bad, ps).is_err());
    }

    #[test]
    fn kubelet_processes_and_host_without_a_runtime() {
        assert!(!kubelet_running(&ProcessTable::default()));
        for comm in ["kubelet", "k3s-server", "rke2"] {
            let t = ProcessTable {
                rows: vec![ProcessRow::test_row(7, 0, comm)],
                ..Default::default()
            };
            assert!(kubelet_running(&t), "{comm}");
        }
        let t = ProcessTable {
            rows: vec![ProcessRow::test_row(7, 0, "kubectl")],
            ..Default::default()
        };
        assert!(!kubelet_running(&t));
        // The real prefix only depends on two paths existing.
        assert!(matches!(crictl_prefix().len(), 0 | 2));
        if crate::cleaners::pkg::trusted_tool("crictl").is_none() {
            assert!(run_crictl(&["pods", "-o", "json"]).is_err());
            assert!(!recheck_cri(&[("sha256:x".into(), None)]));
        }
        // Not a node: both collectors say so without asking crictl.
        for provider in ["kubelet_pod_logs", "kubelet_emptydir_orphans"] {
            let root = if provider == "kubelet_pod_logs" {
                POD_LOG_ROOT
            } else {
                KUBELET_PODS
            };
            if real_dir(Path::new(root)).is_none() {
                let plans = collect(&def_for(provider), &ProcessTable::default(), 0);
                assert_eq!(plans.len(), 1);
                assert_eq!(plans[0].status, Status::Unavailable);
                assert_eq!(plans[0].reason, Some(Reason::MissingMarker));
            }
        }
    }

    #[test]
    fn missing_roots_and_only_live_pods_are_retained_rows() {
        let def = def_for("kubelet_pod_logs");
        let t = ProcessTable::default();
        let gone = Path::new("/nonexistent-dux-kube");
        let m = plan_dead_pod_logs_with(&def, &t, gone, Ok(BTreeSet::new()), 0);
        assert_eq!(m[0].reason, Some(Reason::MissingMarker));
        assert_eq!(m[0].status, Status::Unavailable);

        let root = tmp("onlylive");
        let live_uid = "11111111-2222-3333-4444-555555555555";
        write_old(&root.join(format!("ns_p_{live_uid}/c/0.log")), 3, 10);
        write_old(&root.join("not-a-pod-folder/0.log"), 3, 10);
        let live: BTreeSet<String> = [live_uid.to_string()].into();
        let now = crate::util::now_secs();
        let r = plan_dead_pod_logs_with(&def, &t, &root, Ok(live.clone()), now);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].reason, Some(Reason::Retained));
        std::fs::remove_dir_all(&root).unwrap();

        let def = def_for("kubelet_emptydir_orphans");
        let m = plan_orphan_emptydir_with(&def, &t, gone, Ok(BTreeSet::new()), 0);
        assert_eq!(m[0].reason, Some(Reason::MissingMarker));
        let pods = tmp("noed");
        let dead_uid = "99999999-8888-7777-6666-555555555555";
        // A dead pod without emptyDir volumes and a live one: nothing.
        std::fs::create_dir_all(pods.join(dead_uid).join("volumes")).unwrap();
        std::fs::create_dir_all(pods.join(live_uid).join("volumes/kubernetes.io~empty-dir"))
            .unwrap();
        std::fs::create_dir_all(pods.join("plugins")).unwrap();
        let r = plan_orphan_emptydir_with(&def, &t, &pods, Ok(live), now);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].reason, Some(Reason::Retained));
        assert!(r[0].manual_hint.contains("no emptyDir"));
        std::fs::remove_dir_all(&pods).unwrap();
    }

    #[test]
    fn gc_advice_edge_cases_and_blocked_cri_previews() {
        let a = parse_kubelet_gc(
            "# comment\nno colon here\n  imageGCHighThresholdPercent: 10\nimageGCHighThresholdPercent: 150\nimageMaximumGCAge: \"168h\"\nimageMinimumGCAge: 'bad value;'\n",
        );
        assert_eq!(a.high, None, "indented and >100 ignored");
        assert_eq!(a.max_age.as_deref(), Some("168h"));
        assert_eq!(a.min_age, None);
        let t = gc_advice_text(&a);
        assert!(
            t.contains("not set") && t.contains("maximum image age 168h"),
            "{t}"
        );
        let def = def_for("containerd_runtime_preview");
        let mut p = registry::base_instance_from_def(&def, "/x".into(), "/x".into(), 0);
        p.status = Status::Blocked;
        p.manual_hint = "busy".into();
        promote_cri(&mut p, &[], Some(&a));
        assert!(p.native_program.is_none());
        assert!(p.manual_hint.starts_with("busy ") && p.manual_hint.contains("168h"));
        let before = p.manual_hint.clone();
        promote_cri(&mut p, &[], None);
        assert_eq!(p.manual_hint, before, "no advice: hint unchanged");
        assert_eq!(short("a\nb"), "a b");
    }
}
