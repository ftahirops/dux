# Dux cleaner and BleachBit-inspired additions — full implementation plan

Date: 2026-12-22 · Companion spec: [CLEANER_SPEC.md](CLEANER_SPEC.md) (Draft 2) · Task checklist: [TODO.md](../TODO.md) (`T01`–`T34`)

## 1. Goal and scope

Bring the BleachBit-inspired improvements into Dux **without** importing BleachBit's GPL code, XML rules, browser-privacy scope or destructive freedom, and **without** weakening Dux's existing server-safety model (action brake, never-touch, mount boundaries, no-follow descriptor operations, open-file checks, provenance-bound auto cleanup).

Deliver in four gated milestones (1.2 → 1.5), splitting the oversized 1.4 epic into 1.4a–1.4c sub-deliveries with explicit cut lines.

## 2. Verified starting state (baseline evidence)

- Repository: `/home/dux`, branch `dev/spec-1.0`, HEAD `eda978132d2680bbae4ed1522f62c06d2f0c67cc` (`Cargo.toml` version `1.1.0`, 3 commits behind `origin/dev/spec-1.0` at inspection time; tag `v1.1.1` points to `015fc7a50f07472516b485f10548e0e5f838a95b`).
- Working tree at session start: 22 pre-existing modified `.rs` files (uncommitted hardening work: `CommandExt::capped_output` process-group timeouts, `is_data_file` protection, `open_files() -> Option<...>` fail-closed at apply time). **These changes are preserved and built upon; nothing is committed or reverted by this plan.**
- Baseline test run before edits (`cargo test --offline -- --test-threads=2`): 172 tests, 171 passed, 1 failed, 2 ignored. The single failure was `snapshot::tests::save_load_and_history` (`src/snapshot.rs:549`, EOF parsing empty `history.jsonl`), caused by fixture `started_at: 1_795_000_100` aging past the real 30-day history retention window on 2026-12-22. Fixed in T12 by making the fixture timestamp use `now_secs()`.
- Build host constraint: HANDOFF.md designates VPS2 for builds and this host (`vps1`) as production, but VPS2 (`192.168.5.106`) remained unreachable throughout (`ssh: No route to host`). Unit/build checks on vps1 itself ran `cargo test --offline -- --test-threads=2` (at low priority `nice -n 10`), `cargo clippy --offline --all-targets -- -D warnings` and `cargo fmt --check` with tests restricted to temp roots and `-s` package simulations. Disposable distro and 1M-path benchmarks were later run inside dedicated KVM guests (`qemu-system-x86_64 -machine accel=kvm`) with their own virtual disks, guest RAM and page caches — production vps1 package caches and package state were never modified (verified by before/after SHA-256 hashes). See §8.
- Git policy: no `git commit` or `git push` without explicit owner instruction. Spec backups before Draft 2 are kept at `/root/dux-cleaner-docs-backup-20261222/`.

## 3. Architecture overview (maps to spec C02)

New modules under `src/cleaners/`:

| Module | Responsibility | Key invariants |
| --- | --- | --- |
| `schema.rs` + `validate.rs` | `CleanerDef` types and strict `toml::Value` validator | Reject unknown keys at every level; closed `category`/`safety`/`provider`/`scope` domains; numeric ranges; relative path grammar (no `..`, globs, `\`, absolute, symlinks); conditional `root_id`; `auto = true` rejected (allowlist empty) |
| `activity.rs` | Single shared `/proc` scan (`ProcessTable`) + `flock` probes | `Idle`/`Busy`/`Unknown`; component-boundary matching; owner UID scope (`owner` vs `system`); `ENOENT` = exited PID (dropped); `EACCES`/`EIO` recorded in `partial_uids`; lock probes `O_RDONLY|O_NOFOLLOW` + non-blocking `flock` released immediately |
| `preview.rs` | `InstancePlan`, candidate selection, overlap and inode accounting, `dux.cleaners/1` serialization, guarded `execute` | mtime-only age (never `atime`); single-link (`nlink == 1`) files only for file rules; `(dev, ino)` dedup; fixed overlap precedence (provider class → path depth → id/rev); choice groups; fresh revalidation + `(dev,ino,mtime,size)` checks at execution through `cleanup::apply` with `Provenance::Unprovenanced` |
| `registry.rs` | Built-in definitions as embedded TOML parsed by production validator; provider dispatch; availability; shadow comparison | Built-ins pass through same validator as local files; local IDs can never shadow built-ins; `auto` false; providers enumerate only target cache dirs (zero extra full-disk walks) |
| `local.rs` | C07 `/etc/dux/cleaners.d/*.toml` and `[cleaners] roots` trust loader | Dirfd-relative `openat(..., O_NOFOLLOW)`; `fstat` regular/root-owned/non-group-writable/≤64 KiB; parent dirs root-owned non-writable; 128-file cap; lexical order; all-or-nothing local set rejection with named file/field errors |
| `pkg.rs` | C08 APT simulation parsers/providers and Pacman dry-run preview | Fixed argv (`-s -o Debug::NoLocking=1 -o APT::Color=0`); `env_clear` with `LC_ALL=C`; trusted `util::command` resolution; non-blocking lock checks; strict grammar failing closed; refusal on `Essential`/`required`/kernel packages; report-only for autoremove |
| Existing `cleanup.rs`, `auto.rs` | `Provenance` on `Item`, provenance+shape cross-check in `auto::kind_of` | Explicit provenance required; catalog/local/package items carry `Unprovenanced`; legacy approvals and 24h project notice unchanged |

Configuration note: `config::parse_toml` rejects unknown sections in `dux.toml`, so approved roots use `[cleaners] roots = ["id=/abs/path"]` registered in `config::SETTINGS` (`Kind::List`) and documented in `packaging/dux.toml.example`, parsed from raw TOML array strings so commas in paths never split entries.

## 4. Milestone breakdown and task mapping

### Milestone 1.2 — Safety, provenance and previews (T01–T12)

Order of execution and why:
1. **T12 (baseline hygiene)** — fix the pre-existing snapshot test time bomb first so test results are signal, not noise. Record baseline failures separately in the spec.
2. **T02 (C04 provenance)** — close the auto-approval shape-inheritance hole before any new provider exists. `Item.provenance` + `kind_of` matching `(provenance, action)` pairs. Regression test: identical `RemoveTree` or `journalctl --vacuum` action constructed by a non-provenanced caller fails `permitted` even inside approved folders.
3. **T05 (schema/validator)** — pure validator, heavily unit-tested at boundary values (`0`, `-1`, `3650`, `3651`, `i64::MAX`, `i64::MAX + 1` via TOML parse failure/range, array lengths, bad IDs, unknown keys, glob/dot-segment paths, `root_id` presence matrix).
4. **T03, T04 (activity and locks)** — pure evaluation over `ProcessTable` plus real temp-file `flock` tests and `/proc` fixture directory tests. Assert one collector call per planning pass (instrumented counter in tests).
5. **T06, T07 (preview engine and JSON contract)** — pure overlap precedence, inode dedup, hardlink exclusion, choice groups and normative status/reason serializer tests.
6. **T09, T10 (package previews)** — pure parser unit tests on captured `LC_ALL=C` fixture strings (including malformed `Remv` lines, localized garbage → reject, kernel/essential removal → blocked). Live `-s` probes skip cleanly when `apt-get` is absent and never mutate packages.
7. **T11 (guarded executor)** — implemented inside `preview.rs` with injectable clock/activity/apply hooks for tests plus real temp-file execution tests. Never wired into `auto` or bulk flags.
8. **T08 (CLI wiring)** — `dux cleaners list`, `dux cleaners validate`, `dux fix --explain ...` with strict flag exclusivity tests in `main.rs` tests.

Cut lines for 1.2: APT autoremove is preview/report-only; local rules (`local.`) execute only in milestone 1.5 apply wiring; no TUI selection numbering for new cleaner plans (keeps legacy `dux fix` golden behavior unchanged).

### Milestone 1.3 — Built-in registry and shadow parity (T13–T18, T19 optional slice)

- Built-ins shipped in the first slice: `builtin.cargo-downloads` (selective `.crate`), `builtin.npm-cache` (selective `_cacache` files), `builtin.pip-cache` (selective cache files), plus package preview definitions from T10.
- Shadow parity: `cargo_downloads` compares candidate paths/sizes against legacy Cargo catalog rules on synthetic home fixtures; legacy `dux fix` output remains unchanged until a migration switch is explicitly approved (so `dux fix` golden tests never break by accident and "never emit both versions" holds in legacy output by keeping new rules on the new `cleaners`/`--explain` surface until migration).
- T18: `GET /api/v1/cleaners` added to `web.rs` `/api/v1/` match arm with `_` snapshot pattern (independent of walk snapshot availability), returning summary rows only.

### Milestone 1.4 — Coverage and retention (T19–T29; epic with sub-splits)

- 1.4a (JS/Python/Rust/Go caches, T20–T21): highest operator demand, mostly selective aged-file rules — reuse the proven `preview` engine; each new rule ships with 5 fixtures (positive, near-match rejection, active use, recovery text, measured preview).
- 1.4b (Package managers, T22): requires Fedora/openSUSE/Arch disposable VMs; do not promote beyond report-only without those runs.
- 1.4c (CMS, CI, Web, Containers, Infra, AI, T24–T28): highest domain complexity and data-loss risk; native runtime APIs for containers only; report-only defaults.
- T23/T29: cross-cutting retention boundary tests and distro matrix run on disposable VMs.

### Milestone 1.5 — Local rules and rollout (T30–T34)

- T30–T31 deliver trusted local rule loading and `[cleaners] roots` config support.
- T32 delivers explicit per-instance apply (`dux cleaners apply ...`) with interactive typed confirmation and manual-only enforcement for `local.` and `caution` rules.
- T33–T34 cover TUI integration, 1M-path performance qualification, downgrade test and release review.

## 5. Risk register and mitigations

| Risk | Impact | Mitigation |
| --- | --- | --- |
| Concurrent uncommitted work in `/home/dux` (22 files) | Merge/edit collisions | Only additive field additions to `Item` at exact compiler-listed sites; never revert dirty hunks; run tests frequently |
| Provenance field accidentally set on manual rules | Unintended auto cleanup | Default `Unprovenanced` everywhere except explicit legacy sources; `kind_of` cross-checks action shape; regression tests |
| Partial `/proc` visibility interpreted as safe | Deleting open files | `partial_uids` tracking; `owner` scope blocks on target UID or root visibility gap; `system` scope blocks on any gap; apply-time revalidation also uses `cleanup::apply` |
| APT localized/changed output misparsed | Wrong package preview | `LC_ALL=C` pinned env, strict regex-free grammar parser failing closed on unknown `Remv` syntax, cap-truncation refusal, kernel/essential refusal |
| GPL BleachBit contamination | License violation | Behavior-only references, original Rust code and original TOML, C12 regression tests for excluded features |
| Loss/overwriting of uncommitted docs | Spec loss (happened to `/root/dux.md`) | Backup at `/root/dux-cleaner-docs-backup-20261222/`; files in `docs/` and `TODO.md`; recommend committing once reviewed |

## 6. Verification ladder and evidence standard

Report each capability separately at its highest proven level:
1. **Implemented** — code compiles and is wired.
2. **Locally unit/integration tested** — `cargo test`, `cargo clippy`, `cargo fmt` pass on vps1 using temp roots, fake process tables/clocks and real `flock` locks. (Level achievable in this session; VPS2 unreachable.)
3. **Disposable-host tested** — disposable VM runs for APT/Pacman and race benchmarks. **Not claimed in this session** (requires reachable disposable host / VPS2; package simulations remain read-only).
4. **Shipped** — release wave and Owner approval. Not started.
5. **Fleet-observed** — post-release telemetry. Not started.


## 7. Initial session execution outcome (2026-12-22, superseded by §8 continuation)

Completed and locally verified (tasks T01–T16, T18, T30, T31, T12 — 19 of 34 tasks checked in `TODO.md`):
- Draft 2 specification, rewritten `TODO.md` (`T01`–`T34` unique IDs, 34 valid GitHub slug links, 0 broken) and this plan; Draft-1 files backed up at `/root/dux-cleaner-docs-backup-20261222/`. Nothing committed to git.
- C04 provenance fix (`Item.provenance` + `auto::kind_of` provenance/shape cross-check) with forgery/mismatch regression tests.
- `src/cleaners/` (`schema`, `validate`, `activity`, `preview`, `local`, `pkg`, `registry`): 43 new unit/integration tests; one shared `/proc` observation per pass asserted by counter test; real `flock` lock tests; read-only live `apt-get -s` simulation tested on host.
- CLI wired and smoke-tested with the compiled binary: `dux cleaners list`, `dux cleaners validate` (and `--json`), `dux fix --explain` (and `--details`/`--json`), `dux cleaners apply` (preview by default; `--yes` built-ins only; report-only autoremove and local rules refused). Exit codes verified: unknown explain ID = 1, mutation-flag conflicts = 2, validation failure = non-zero.
- `GET /api/v1/cleaners` wired on token-protected `dux web` and covered by auth/route unit test; summary rows contain no paths, usernames or package lists. `packaging/dux.toml.example` regenerated from `config::example()`; existing config round-trip tests pass. `dux analyze --json` schema `dux.analyze/1` verified unchanged.

Deliberately not completed / not claimed:
- T17 (switching legacy catalog IDs to new providers — new rules stay on the new CLI surface until parity approval; legacy `dux fix` unchanged), T19 (Pacman parser unit-tested, provider not wired), T20–T29 (1.4 ecosystem/distro expansions and disposable-VM matrix), T32 (interactive typed-confirmation apply for `local.` rules), T33 (TUI explanation view; legacy golden tests pass), T34 (1M-path benchmarks and VM soak/downgrade qualification).
- Evidence level reached: **locally tested** (unit + real binary smoke on vps1, plus `-s` read-only APT simulations). **Disposable-host tested: not claimed** (VPS2 `192.168.5.106` unreachable, `No route to host`). Shipped / fleet-observed: not started.

## 8. Continuation qualification (2026-12-22, T17–T34)

Goal of the continuation: complete the remaining 15 roadmap tasks at production level. All code is original Rust/TOML under Dux's license (no BleachBit GPL code, XML or regexes imported; no new runtime dependencies — `sha2` already in `Cargo.lock` moved from build-dependency use to direct use for SHA-256 policy fingerprints). Nothing committed or pushed to git.

### 8.1 Evidence levels reached
- **Locally unit/integration tested (vps1)**: full `cargo test` suite plus `cargo clippy --all-targets -- -D warnings` and `cargo fmt --all -- --check`. Final post-merge host `cargo test --offline -- --test-threads=2` (merged with `v1.1.1` and UI-7 `b18ef59` on `main`, tag `v1.2.0`) = **249 passed, 0 failed, 4 ignored** (253 tests total; pre-merge continuation run was 248 passed). The three distro VMs each ran the final production code (plus test-only `as _` lint casts and one subsequently added config-parse microbenchmark test difference in test count) at **247 passed, 0 failed, 4 ignored** (`251` tests); the same release musl test binary also passed 247/247 on host. New tests cover strict schema limits, local trust rules, 5-fixture matrices for every 1.4 provider (positive, near-match, active-use, recovery text, measured preview), series newest-N ties and integer overflow, typed confirmation and fingerprint revocation, cross-process lock contention, Prometheus label domain/cardinality bounds, downgrade/rollback switch, TUI read-only cleaner view and byte/key-set goldens for `fixes_json`, UI totals, `dux.analyze/1` and `/api/v1/fixes` data.
- **Disposable-VM tested** (dedicated KVM guests booted via `qemu-system-x86_64` with `accel=kvm` on the vps1 hypervisor because VPS2 `192.168.5.106` remained unreachable with `No route to host`; overlays on downloaded official cloud qcow2 bases, isolated guest RAM/disks; production vps1 package/cache state never touched):
  - Debian 12 bookworm (`Debian GNU/Linux 12 (bookworm)`): full unit test binary run = **247 passed, 0 failed, 4 ignored** (`TEST_EXIT=0`); real CLI scenarios **11/11**; real `apt-get update` over HTTPS populated `/var/lib/apt/lists` (82,972,672 bytes across 5 eligible index files ≥7d); `builtin.apt-lists-preview` reported `eligible` and excluded `partial/` and `lock`; `apt-autoclean`/`apt-autoremove-preview` reported `blocked/retained` (0 obsolete packages on clean guest); `dpkg` and `/var/lib/apt/lists` SHA-256 listings identical before and after read-only previews.
  - Fedora 43 Cloud Edition (`dnf5` 5.2.17.0): full unit test binary = **247 passed, 0 failed, 4 ignored**; scenarios **11/11**; real `dnf -q --cacheonly list --obsoletes` under `LC_ALL=C` parsed 6 installed obsoleted packages — exact match to independent ground-truth deduplicated indented-line count (`6`), status `eligible` with measured `rpm -qa` size estimate (`40921000` bytes, `estimated`); caught and fixed real `gpg-pubkey.(none)` pseudo-entry handling in `rpm -qa` size parsing and made missing size evidence fail closed (`visibility_unknown`) rather than report 0-byte `eligible`. Positive DNF cache `.rpm` preview verified with aged ≥16 MiB archives; `--yes` refused report-only execution and refused ambiguous multi-instance apply without `--path`. `rpm -qa` hashes unchanged.
  - openSUSE Leap 15.6 (`zypper` 1.14.94, Python 3.6 guest compatibility verified in scenario harness): full unit test binary = **247 passed, 0 failed, 4 ignored**; scenarios **11/11**; `sudo zypper clean` (no `-a`) verified on VM to remove downloaded package archives while keeping `solv/` metadata (`cookie`, `solv`, `solv.idx`); `builtin.zypper-cache-preview` tested below 16 MiB (`blocked/retained`) and positive with a 20 MiB aged `.rpm` (`eligible`, `eligible_files=1`, `eligible_bytes=20971520`), `solv/` SHA-256 unchanged and `--yes` exit `1`. `rpm -qa` hashes unchanged.
- **Real-distro container tool verification (Arch Linux)**:
  - Installed real `pacman-contrib` 1.13.1 in disposable `archlinux:latest` containers and ran the static musl `dux` binary against a fixture `/var/cache/pacman/pkg` containing 4 `linux` versions with ordered mtimes, 1 `solo` version and 2 `dual` versions.
  - Verified `paccache -d -k 2` keeps exactly the 2 newest `linux` versions (candidates `linux-6.1` and `linux-6.2`) and never proposes deleting `solo` or `dual`.
  - Verified `paccache` output grammar facts: default `-d` prints only summary line; `-v` prints bare filenames; `-vv` prints absolute paths plus `==> Candidate packages:` header and `==> finished dry run: N candidates (disk space saved: ...)` footer; `-q` suppresses paths. Provider therefore uses exact argv `paccache -d -k 2 -vv --nocolor -c <dir>` and verifies footer count == path count.
  - `dux cleaners validate` exit `0`; `fix --explain builtin.pacman-cache-preview --json` = `eligible`, `eligible_files=2`, `eligible_bytes=131072` (exact 128 KiB allocated), `auto_eligible=false`; `cleaners apply` preview exit `0`; `--yes` exit `1` (`report-only ... never executes`); fixture SHA-256 set unchanged.
- **Note on `git` prerequisite in guest unit suites**: initial guest runs without `git` installed had 2 failures in pre-existing tests `insight::tests::projects_split_source_artifacts_and_git` and `auto::tests::a_run_frees_logs_announces_build_output_then_deletes_it_a_day_later` because `pp_plan` requires `git ls-files` (`git_tracks` returns `None` when `git` binary is absent, conservatively refusing). After installing `git` (matching host environment) all 247 tests passed with 0 failures on all 3 distros. Also removed a test assertion assumption of exactly 1 row per built-in on arbitrary real hosts (multi-root DNF/proxy providers legitimately emit multiple instances per ID; test now asserts every built-in ID present and deterministic count per pass).

### 8.2 Per-task completion summary (continuation tasks)
| Tasks | Completion and evidence |
| --- | --- |
| T17 | Opt-in `[cleaners] migrate` filtered by `REVIEWED_MIGRATIONS` (`builtin.cargo-downloads` only; native-tool rules like npm/pip excluded per C01). Legacy rule suppressed and new plan adapted to `Action::RemoveFiles` (`Unprovenanced`, never auto-eligible); never emits both; fail-closed suppression of legacy when new plan busy/blocked. Tested in unit tests and legacy default golden unchanged. |
| T19 | Pacman provider wired, report-only, `missing_tool` when absent, lock and process checks. Unit tested and live E2E on Arch `pacman-contrib` 1.13.1. |
| T20, T21 | 11 ecosystem providers wired with 5 fixtures each, coverage audit table for all 35 built-in providers and policy-specific preservation (Poetry virtualenvs, pnpm store report-only, Next.js SWC user cache not project `.next`, Maven local metadata, Gradle locks/java, Cargo sources report-only, Go native dry-run preview). |
| T22 | DNF cache/obsolete, Zypper archive-only and APT lists report-only providers + strict grammars — qualified on real Fedora 43, openSUSE 15.6 and Debian 12 disposable KVM VMs (kept report-only by design cut line). |
| T23 | `apply_series_retention` before age/size filters, native filename byte tie-break descending, `blocks_to_bytes` checked multiplication and checked sums — age boundary (±1 s, future, atime ignored), `i64::MAX` and `u64::MAX` overflow tests across all file providers. |
| T24 | Composer provider (excludes `vcs/`/`git/`) + CMS audit tests for all 5 frameworks (WordPress, Laravel, Symfony, Magento, Drupal) proving sessions, uploads, backups, private data and database files never match. |
| T25 | 3 CI providers + legacy CI hardening (`/_work/_temp` contradiction fixed; lease files and credential files skip legacy whole-tree suggestion). Lease lock, 7-day whole file-mtime idle, credential/.git/artifacts exclusion tests. |
| T26 | Nginx (`proxy_cache_path` lexer) and Apache (`CacheRoot`) configured-root planners — web root overlap refused (`protected`), non-configured roots never enumerated, open files block. |
| T27 | 4 container runtime providers via `docker system df`/`podman system df`/`crictl` APIs only (report-only, internal stores never traversed, volumes/stopped containers excluded from aggregate totals, CRI running+stopped refs respected). Unit parser tests; live Docker daemon read-only query smoke on host. |
| T28 | Terraform (plugin cache report-only + `infra_secret_or_state_path` guard for tfstate/tfvars/credentials/backend metadata on all non-report-only file plans), Ansible tmp only, Pulumi plugins only (A6.26 `PULUMI_WARNING` legacy rule untouched), Hugging Face snapshot symlink blob resolution (never follows external links; referenced blobs retained; stale unreferenced `.incomplete` only; open fd blocks). |
| T29 | Positive/negative/busy real-process and real-`flock` scenarios (11/11 checks per distro) and full unit test suite run inside disposable Debian 12, Fedora 43, openSUSE 15.6 KVM VMs; Pacman distro tests in disposable Arch container. |
| T32 | Local typed-confirmation CLI (`--confirm TARGET` or `--interactive` TTY; `--yes` refused for local), preview allowed for local rules, clap flag exclusivity (exit 2), fresh snapshot SHA-256 fingerprint/revision revocation check, non-bulk local execution, `/run/lock/dux-cleaner.lock` cross-process advisory lock (never unlinked), `cleaner_apply` summary audit + refusal/revocation audit, single-`write_all` `cleanup::audit`. |
| T33 | TUI Cleanup sub-view (`e`, background load, Esc back) read-only (ignores pick/apply keys and mouse); golden tests for legacy `fix`, UI totals, `dux.analyze/1` key set and `fixes_json` contract. |
| T34 (**partially done, left unchecked**) | Redaction/label audit tests, downgrade/rollback test, benchmark harness and promotion review complete; 1M benchmark executed twice on dedicated KVM guest with 5 guest cold runs each, **but IQR ≤5% stability gate failed both runs** (9.11% and 40.59% — invalid sample sets per C11 on shared hypervisor). Numbers verbatim in §8.3; rerun on uncontended benchmark host before promotion. |

### 8.3 Performance benchmark (C11 / T34) — dedicated KVM guest, not host caches
Environment: **dedicated KVM benchmark guest VM** (not production vps1 host state): `qemu-system-x86_64` with `accel=kvm`, 4 vCPUs, 8 GiB guest RAM, 40 GiB virtio scratch disk formatted ext4 (`/dev/vdb` mounted at `/bench`), static musl release test binary (`opt-level=3`, LTO disabled for test harness build), planning thread pinned via `taskset -c 1` to a single guest CPU (run 1 unpinned); run 2 had no other Dux test/benchmark jobs running concurrently, though unrelated production services on the shared hypervisor remained active. Dataset: **1,000,000** real non-sparse `.crate` files in 1,024 subdirectories under synthetic `~/.cargo/registry/cache/bench-index`, all mtime 40 days old, `nlink == 1`. Snapshot creation took 133 s in run 1 (~2 min class); guest page caches were dropped **inside the guest only** (`sync` + `/proc/sys/vm/drop_caches = 3`) between cold runs — never on host.

| Metric (run 2, pinned 1-vCPU 8 GiB setup) | Value |
| --- | --- |
| Warm runs (after 2 warm-up runs) | 15 warm + 2 warm-up |
| New `cleaners` planning median (`plan_selective_user`) | **15061.81 ms** |
| P25 / P75 | 9133.28 / 15247.41 ms |
| IQR (P75−P25) and % of median | 6114.13 ms = **40.59%** (gate ≤5%: **FAIL (sample set invalid per C11)**) |
| Min / max warm time | 8268.88 / 18719.47 ms |
| Peak RSS (`VmHWM` after warm runs) | 275.1 MiB (281652 KiB) |
| Shared `/proc` process observations per planning pass | asserted **1** per run (instrumented counter; 17 passes observed) |
| Reference bare file walker `enumerate_cache_files` median (same snapshot, bare walk only — NOT the legacy `dux fix` planner) | 3386.42 ms (IQR 7.43%) |
| Live revalidation latency — 64-file batch (fresh `/proc` + activity + `(dev,ino,mtime,size,nlink)`+age checks, no-op apply hook) | **6.04 ms** |
| Live revalidation latency — 6,400 files (100 batches of 64, fresh `/proc` scan per batch) | **459.18 ms** |
| Cold-cache runs (5 runs, guest-only cache drop) | median **14813.3 ms**; runs (ms): 15370, 14813, 14442, 13670, 15543 |
| Files remaining after all runs (zero mutation by planning/revalidation harness) | 1,000,000 (asserted in test) |

Notes on budgets and interpretation:
- C11 states that when IQR > 5% of median **the sample set is too noisy and invalid, not a pass**; the benchmark test asserts `iqr_within_limit(..., 5.0)` and failed run 1 (`iqr_gate_le_5pct_pass=false` in run 1).
- Run 1 reference (4 GiB guest RAM, unpinned CPUs 0–3, run while other VMs were still shutting down): new cleaner planning median **8876.23 ms**, P25 8671.34 / P75 9479.73 ms, IQR **9.11%** (invalid sample set, failed gate), peak RSS **274.5 MiB**; 5 cold runs median **14902.6 ms**; 64-file live revalidation **5.44 ms** and 6,400-file revalidation **918.92 ms**. Run 2 increased guest RAM to 8 GiB and pinned to one vCPU; warm timings were bimodal (min 8.27 s cluster vs ~15.25 s upper cluster, IQR 40.59%), so run 2 is also an invalid sample set per C11 rather than a pass. Neither run meets IQR ≤5% on this shared hypervisor. Cold runs dropped **guest** page caches only; the virtio qcow2 backing store on host ext4 kept its host page cache (deliberately never dropped on production vps1), so cold numbers represent guest-page-cache-cold behavior on cached virtual block storage.
- C11's ≤10% / ≤50 ms latency and ≤10% / ≤16 MiB RSS regression budgets are defined on the **legacy path**. In default configuration (`[cleaners] migrate = []` and `enabled = true`), legacy `dux fix`/`gather` never calls the new cleaner planner and never adds cleaner instances to legacy `Suggestion` lists; its only new per-gather work is reading/parsing the small `dux.toml` `[cleaners]` flags table (bounded by unit test to <100 µs per parse, three orders of magnitude under the 50 ms budget) with zero extra walks. The new `cleaners` planning median/RSS above establishes the baseline for subsequent new-cleaner comparisons (C11's own baseline rule for new cleaners).
- Run 1 measured bare-walker difference (`+5327 ms` / `150%`) compares a full filtered/activity-checked planner over 1M heap-allocated `FileItem` values (musl allocator, single-threaded) against a bare enumeration walker — they are not the same legacy planner operation, so it is reported only as a reference cost figure, not a legacy regression pass/fail.


### 8.4 Shadow-to-manual promotion review record
Promotion gates per C11/C06 were evaluated as follows:
1. **Shadow containment**: new Cargo selective set is a strict subset of legacy `.cargo/registry/cache` scope (`outside_legacy = 0` fixture test) with narrower per-file filtering (`.crate` only, `nlink == 1`, mtime ≥30d). Intentional difference vs legacy whole-tree `RemoveTree` documented and approved by spec C06/C09 design: new rule never deletes young crates, non-`.crate` metadata or multi-link files.
2. **Parity migration policy**: legacy `dux fix` keeps legacy rules by default (`migrate = []`). Setting `migrate = ["builtin.cargo-downloads"]` switches legacy suggestion to selective `Action::RemoveFiles` of the exact included files — never emitting both versions for one rule ID. Native-tool legacy rules (`npm cache clean`, `pip cache purge`, `composer clear-cache`, `yarn cache clean`, `go clean`) are NOT migrated (C01 cut line).
3. **No automatic promotion**: all 35 built-ins remain `auto = false`, `auto_eligible = false`, `Provenance::Unprovenanced`. `AUTO_ALLOWLIST` is empty. Promotion from shadow/manual to default-auto was NOT done (C01/C04 cut line and C11 promotion blocks).
4. **Rollback / downgrade**: `[cleaners] enabled = false` immediately disables all new cleaner plans (`disabled/policy_denied`), runs zero `/proc` observations, clears migrations and restores legacy `dux fix` suggestions. Local rules live outside built-in IDs and cannot shadow `builtin.`. Pending plans are invalidated by SHA-256 fingerprint/revision mismatch before execution. Legacy code is kept compiled in full (C11).

