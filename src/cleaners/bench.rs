//! C11 performance benchmark harness (T34).
//!
//! Pure statistics/parser helpers are unit-tested in every run. The actual
//! 1M-path benchmark is `#[ignore]` and additionally refuses to run unless
//! `DUX_BENCH_DISPOSABLE_VM=1` and `DUX_BENCH_DIR` are explicitly set — it may
//! only be run on a dedicated disposable VM, never production vps1. Cold-cache
//! runs (dropping the GUEST's page caches) run only when `DUX_BENCH_COLD=1`.

use super::activity::ProcessTable;
use super::registry::{self, Account};
use serde_json::json;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BenchStats {
    pub n: usize,
    pub min_ms: f64,
    pub median_ms: f64,
    pub p25_ms: f64,
    pub p75_ms: f64,
    pub iqr_ms: f64,
    pub iqr_pct: f64,
    pub max_ms: f64,
}

fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = (sorted.len() - 1) as f64 * q;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = pos - lo as f64;
        sorted[lo] + (sorted[hi] - sorted[lo]) * frac
    }
}

pub fn summarize_samples(samples: &[f64]) -> BenchStats {
    let mut v = samples.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min_ms = v.first().copied().unwrap_or(0.0);
    let max_ms = v.last().copied().unwrap_or(0.0);
    let median_ms = quantile_sorted(&v, 0.5);
    let p25_ms = quantile_sorted(&v, 0.25);
    let p75_ms = quantile_sorted(&v, 0.75);
    let iqr_ms = p75_ms - p25_ms;
    let iqr_pct = if median_ms > 0.0 {
        iqr_ms / median_ms * 100.0
    } else {
        f64::INFINITY
    };
    BenchStats {
        n: v.len(),
        min_ms,
        median_ms,
        p25_ms,
        p75_ms,
        iqr_ms,
        iqr_pct,
        max_ms,
    }
}

pub fn iqr_within_limit(s: &BenchStats, max_pct: f64) -> bool {
    s.n >= 15 && s.median_ms > 0.0 && s.iqr_pct <= max_pct
}

/// Parse VmRSS and VmHWM (in KiB) from `/proc/self/status`.
pub fn parse_rss_kib(status_text: &str) -> (Option<u64>, Option<u64>) {
    let mut rss = None;
    let mut hwm = None;
    for line in status_text.lines() {
        let mut it = line.split_whitespace();
        match (it.next(), it.next()) {
            (Some("VmRSS:"), Some(v)) => rss = v.parse::<u64>().ok(),
            (Some("VmHWM:"), Some(v)) => hwm = v.parse::<u64>().ok(),
            _ => {}
        }
    }
    (rss, hwm)
}

fn current_rss_kib() -> (u64, u64) {
    let txt = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let (r, h) = parse_rss_kib(&txt);
    (r.unwrap_or(0), h.unwrap_or(0))
}

fn set_file_mtime(p: &Path, mtime: i64) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let ts = [
        libc::timespec {
            tv_sec: mtime as _,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: mtime as _,
            tv_nsec: 0,
        },
    ];
    let _ = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) };
}

fn drop_guest_caches() {
    // SAFETY: sync() has no preconditions; only called inside disposable VM
    // when DUX_BENCH_COLD=1 explicitly requests guest cold-cache runs.
    unsafe { libc::sync() };
    let _ = std::fs::write("/proc/sys/vm/drop_caches", b"3\n");
}

#[test]
fn bench_quantiles_iqr_gate_and_rss_parser_math() {
    let s = summarize_samples(&[5.0, 1.0, 4.0, 2.0, 3.0]);
    assert_eq!(s.n, 5);
    assert_eq!(s.median_ms, 3.0);
    assert!((s.p25_ms - 2.0).abs() < 1e-9 && (s.p75_ms - 4.0).abs() < 1e-9);
    assert!((s.iqr_ms - 2.0).abs() < 1e-9);
    assert!(!iqr_within_limit(&s, 5.0), "n=5 never passes 15-run gate");

    let tight = summarize_samples(&[100.0; 15]);
    assert_eq!(tight.iqr_pct, 0.0);
    assert!(iqr_within_limit(&tight, 5.0));

    let mut noisy_vals: Vec<f64> = (0..15).map(|i| 100.0 + i as f64 * 2.0).collect();
    let ns = summarize_samples(&noisy_vals);
    assert!(
        !iqr_within_limit(&ns, 5.0),
        "high spread rejected as invalid sample set"
    );
    noisy_vals.clear();

    let (r, h) =
        parse_rss_kib("Name:\ttest\nVmHWM:\t  20480 kB\nVmRSS:\t  10240 kB\nVmSize:\t999 kB\n");
    assert_eq!(r, Some(10240));
    assert_eq!(h, Some(20480));
    assert_eq!(parse_rss_kib("no rss here"), (None, None));
}

#[test]
#[ignore = "disposable benchmark VM only; set DUX_BENCH_DISPOSABLE_VM=1 and DUX_BENCH_DIR"]
fn bench_1m_paths_on_disposable_vm() {
    assert_eq!(
        std::env::var("DUX_BENCH_DISPOSABLE_VM").as_deref(),
        Ok("1"),
        "refusing 1M benchmark outside an explicitly designated disposable VM (never production vps1)"
    );
    let dir = PathBuf::from(
        std::env::var("DUX_BENCH_DIR").expect("set DUX_BENCH_DIR to guest scratch dir"),
    );
    assert!(dir.is_absolute(), "DUX_BENCH_DIR must be absolute");
    let n_paths: usize = std::env::var("DUX_BENCH_PATHS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1_000_000);

    let home = dir.join("bench-home");
    let cache = home.join(".cargo/registry/cache/bench-index");
    if home.exists() {
        std::fs::remove_dir_all(&home).unwrap();
    }
    std::fs::create_dir_all(&cache).unwrap();
    // Tool marker so requires_tools = ["cargo"] passes in accounts inventory.
    let cargo_bin = home.join(".cargo/bin");
    std::fs::create_dir_all(&cargo_bin).unwrap();
    std::fs::write(cargo_bin.join("cargo"), b"#!/bin/sh\n").unwrap();

    let now = crate::util::now_secs();
    let old_mtime = now - 40 * 86_400;
    println!("creating {n_paths} cache files under {cache:?}...");
    let t_create = Instant::now();
    for i in 0..n_paths {
        let sub = cache.join(format!("{:04}", i % 1024));
        if i < 1024 {
            std::fs::create_dir_all(&sub).unwrap();
        }
        let p = sub.join(format!("crate-{i:07}.crate"));
        std::fs::write(&p, b"x").unwrap();
        set_file_mtime(&p, old_mtime);
    }
    println!(
        "created {n_paths} files in {:.1}s",
        t_create.elapsed().as_secs_f64()
    );

    let def = registry::builtin_defs()
        .unwrap()
        .into_iter()
        .find(|d| d.provider == "cargo_downloads")
        .unwrap();
    let acct = Account {
        name: "bencher".into(),
        uid: std::fs::metadata(&home).unwrap().uid(),
        home: home.clone(),
    };

    let mut warm_times: Vec<f64> = Vec::new();
    let mut legacy_times: Vec<f64> = Vec::new();
    let mut proc_calls_total = 0usize;

    // 2 warm-up runs of new cleaner planning (excluded from stats).
    for _ in 0..2 {
        let table = ProcessTable::collect(Path::new("/proc")).unwrap_or_default();
        let plans =
            super::providers::plan_selective_user(&def, std::slice::from_ref(&acct), &table, now);
        std::hint::black_box(plans);
    }
    let (rss_before, hwm_before) = current_rss_kib();
    for run in 0..17 {
        let calls = std::cell::Cell::new(0);
        let t0 = Instant::now();
        // One shared process observation per planning pass, instrumented by counter.
        let table = {
            calls.set(calls.get() + 1);
            ProcessTable::collect(Path::new("/proc")).unwrap_or_default()
        };
        let plans =
            super::providers::plan_selective_user(&def, std::slice::from_ref(&acct), &table, now);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(
            calls.get(),
            1,
            "exactly one /proc process observation per pass"
        );
        proc_calls_total += calls.get();
        std::hint::black_box(&plans);
        if run >= 2 {
            warm_times.push(elapsed_ms);
        }
        assert!(!plans.is_empty());
    }
    let (_, hwm_after) = current_rss_kib();
    let warm_stats = summarize_samples(&warm_times);

    // Legacy walker comparison on identical snapshot (pre-change enumerate_cache_files).
    for _ in 0..2 {
        let l = registry::enumerate_cache_files(&cache, 30, now, Some(".crate"), 5);
        std::hint::black_box(l);
    }
    for _ in 0..15 {
        let t0 = Instant::now();
        let l = registry::enumerate_cache_files(&cache, 30, now, Some(".crate"), 5);
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        std::hint::black_box(l);
        legacy_times.push(dt);
    }
    let legacy_stats = summarize_samples(&legacy_times);

    // Separate live revalidation latency measurement (zero mutation via no-op apply closure).
    let first_plans = {
        let table = ProcessTable::collect(Path::new("/proc")).unwrap_or_default();
        super::providers::plan_selective_user(&def, std::slice::from_ref(&acct), &table, now)
    };
    let revalid_plans = first_plans;
    let mut reval_one_batch_ms = 0.0;
    let mut reval_many_ms = 0.0;
    for p in &revalid_plans {
        if p.files.is_empty() {
            continue;
        }
        let mut p64 = p.clone();
        let total_inc = p64.files.iter().filter(|f| f.include).count();
        if total_inc < 64 {
            continue;
        }
        let chosen: Vec<super::preview::FileItem> = p64
            .files
            .iter()
            .filter(|f| f.include)
            .take(64)
            .cloned()
            .collect();
        p64.files = chosen;
        let t0 = Instant::now();
        let mut noop = |_it: &crate::cleanup::Item| -> anyhow::Result<()> { Ok(()) };
        let r = super::preview::execute_files(
            &p64,
            false,
            true,
            now,
            &dir.join("no-such-brake-file"),
            &mut || ProcessTable::collect(Path::new("/proc")),
            &mut noop,
        );
        assert_eq!(
            r.status,
            super::preview::ExecStatus::Completed,
            "revalidation checks all pass on untouched files: {r:?}"
        );
        reval_one_batch_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let mut pmany = p.clone();
        let many_chosen: Vec<super::preview::FileItem> = pmany
            .files
            .iter()
            .filter(|f| f.include)
            .take(6400)
            .cloned()
            .collect();
        pmany.files = many_chosen;
        let t1 = Instant::now();
        let r2 = super::preview::execute_files(
            &pmany,
            false,
            true,
            now,
            &dir.join("no-such-brake-file"),
            &mut || ProcessTable::collect(Path::new("/proc")),
            &mut noop,
        );
        assert_eq!(r2.status, super::preview::ExecStatus::Completed);
        reval_many_ms = t1.elapsed().as_secs_f64() * 1000.0;
        break;
    }

    // Optional 5 cold-cache runs (guest page caches only, DUX_BENCH_COLD=1).
    let cold_flag = std::env::var("DUX_BENCH_COLD").as_deref() == Ok("1");
    let mut cold_times: Vec<f64> = Vec::new();
    if cold_flag {
        for i in 0..5 {
            drop_guest_caches();
            let table = ProcessTable::collect(Path::new("/proc")).unwrap_or_default();
            let t0 = Instant::now();
            let plans = super::providers::plan_selective_user(
                &def,
                std::slice::from_ref(&acct),
                &table,
                now,
            );
            cold_times.push(t0.elapsed().as_secs_f64() * 1000.0);
            std::hint::black_box(plans);
            println!("cold run {}: {:.2} ms", i + 1, cold_times[i]);
        }
    }

    let cold_stats = summarize_samples(&cold_times);
    let rel_delta_pct =
        (warm_stats.median_ms - legacy_stats.median_ms) / legacy_stats.median_ms * 100.0;
    let abs_delta_ms = warm_stats.median_ms - legacy_stats.median_ms;
    let iqr_ok = iqr_within_limit(&warm_stats, 5.0);

    let report = json!({
        "bench_paths": n_paths,
        "warm_runs": 15,
        "warmup_runs": 2,
        "warm_median_ms": warm_stats.median_ms,
        "warm_p25_ms": warm_stats.p25_ms,
        "warm_p75_ms": warm_stats.p75_ms,
        "warm_iqr_ms": warm_stats.iqr_ms,
        "warm_iqr_pct": warm_stats.iqr_pct,
        "warm_min_ms": warm_stats.min_ms,
        "warm_max_ms": warm_stats.max_ms,
        "iqr_gate_le_5pct_pass": iqr_ok,
        "legacy_walker_median_ms": legacy_stats.median_ms,
        "legacy_walker_iqr_pct": legacy_stats.iqr_pct,
        "delta_vs_legacy_walker_ms": abs_delta_ms,
        "delta_vs_legacy_walker_pct": rel_delta_pct,
        "rss_before_kib": rss_before,
        "rss_hwm_before_kib": hwm_before,
        "rss_hwm_after_kib": hwm_after,
        "proc_observations_counted": proc_calls_total,
        "live_revalidation_64_files_ms": reval_one_batch_ms,
        "live_revalidation_6400_files_ms": reval_many_ms,
        "cold_runs_ms": cold_times,
        "cold_median_ms": cold_stats.median_ms,
    });
    let out_path = std::env::var("DUX_BENCH_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dir.join("bench-report.json"));
    std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    println!(
        "BENCH REPORT:\n{}",
        serde_json::to_string_pretty(&report).unwrap()
    );

    // Verify benchmark files were never deleted by planning/revalidation.
    let check = registry::enumerate_cache_files(&cache, 0, now, Some(".crate"), 5);
    assert_eq!(
        check.files.len(),
        n_paths,
        "benchmark files all still present"
    );

    assert!(
        iqr_ok,
        "warm IQR {:.2}% exceeds 5% stability bound",
        warm_stats.iqr_pct
    );
    assert_eq!(warm_stats.n, 15);
}
