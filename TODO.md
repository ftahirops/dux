# Dux cleanup roadmap

Implementation checklist for the [development specification](docs/CLEANER_SPEC.md) (Draft 2), sequenced and sized in the [full implementation plan](docs/CLEANER_IMPLEMENTATION_PLAN.md). Task IDs `T01`–`T34` are globally unique; section IDs `C01`–`C12` refer to specification sections.

Check an item only when its code and tests pass and the stated scope for that task is complete. Host/VM-dependent tasks stay unchecked when only locally tested on vps1. Baseline commit: `eda978132d2680bbae4ed1522f62c06d2f0c67cc`.

## 1.2 Safety and previews

- [x] [T01 · C01](docs/CLEANER_SPEC.md#c01-scope-and-release-sequence) Inventory baseline rules and pin exact base commit SHA, size milestones and cut lines in spec and implementation plan.
- [x] [T02 · C04](docs/CLEANER_SPEC.md#c04-execution-and-automatic-cleanup) Replace action-shape auto classification in `auto::kind_of` with explicit `Item` provenance cross-checked against action shape; test forged/copied actions.
- [x] [T03 · C03](docs/CLEANER_SPEC.md#c03-activity-and-eligibility) Implement one shared `/proc` process observation per pass with owner UID scoping, boundary matching, mapped files and `partial_uids` handling for `Idle`/`Busy`/`Unknown`.
- [x] [T04 · C03](docs/CLEANER_SPEC.md#c03-activity-and-eligibility) Implement non-blocking `O_NOFOLLOW` `flock` lock probes (missing = free, held = `Busy`, symlink/non-regular/permission error = `Unknown`, never unlink locks).
- [x] [T05 · C06](docs/CLEANER_SPEC.md#c06-registry-and-definition-format) Implement strict `toml::Value` schema and validator with closed enum domains, limits, `[detect].marker`, conditional `root_id` and `[activity]` lock/scope fields.
- [x] [T06 · C05](docs/CLEANER_SPEC.md#c05-preview-accounting-and-interaction) Implement shared plans with mtime-only age, single-link rule, `(dev, ino)` dedup, overlap precedence, choice groups and exclusion reasons.
- [x] [T07 · C10](docs/CLEANER_SPEC.md#c10-integrations-and-diagnostics) Implement exact `dux.cleaners/1` JSON and normative status/reason matrix checks plus bounded details pagination (`--offset`, `--limit` 1–1000).
- [x] [T08 · C05](docs/CLEANER_SPEC.md#c05-preview-accounting-and-interaction) Wire `dux cleaners list`, `dux cleaners validate` and `dux fix --explain ID` rejecting all mutation flags and returning non-zero on invalid/unknown input.
- [x] [T09 · C08](docs/CLEANER_SPEC.md#c08-package-providers) Implement trusted/locale-pinned APT simulation runner, strict `Remv`/`Del` parser, native lock checks and essential/kernel/protected package screening.
- [x] [T10 · C08](docs/CLEANER_SPEC.md#c08-package-providers) Add APT autoclean manual-preview provider (choice group with full clean) and APT autoremove report-only preview emitting no executable `Action`.
- [x] [T11 · C04](docs/CLEANER_SPEC.md#c04-execution-and-automatic-cleanup) Implement guarded cleaner executor with pre-mutation revalidation, `(dev, ino, mtime, size)` checks, ≤64-file batches, serialized runs and partial-outcome reporting.
- [x] [T12 · C11](docs/CLEANER_SPEC.md#c11-verification-and-rollout) Fix baseline snapshot fixture time bomb, record baseline failures separately and pass local `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`.

## 1.3 Built-in registry

- [x] [T13 · C06](docs/CLEANER_SPEC.md#c06-registry-and-definition-format) Compile built-in TOML definitions parsed by the production validator; enforce provider availability reasons and duplicate-ID rejection.
- [x] [T14 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) Implement `cargo_downloads` provider with `.crate` selection, marker checks, lock probing and positive/near-match/active-use fixtures.
- [x] [T15 · C06](docs/CLEANER_SPEC.md#c06-registry-and-definition-format) Implement Cargo shadow parity comparison against legacy catalog rules with golden fixture tests and no duplicate emission in legacy `dux fix`.
- [x] [T16 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) Implement selective `npm_cache` and `pip_cache` built-in providers with hard-link/symlink exclusions and active-use tests.
- [x] [T17 · C11](docs/CLEANER_SPEC.md#c11-verification-and-rollout) Gate legacy catalog ID migration on reviewed shadow parity so new and legacy versions never emit together for one ID.
- [x] [T18 · C10](docs/CLEANER_SPEC.md#c10-integrations-and-diagnostics) Ship read-only `GET /api/v1/cleaners` summary endpoint under existing token auth with no paths, usernames or process arguments.

## 1.4 Coverage and retention

- [x] [T19 · C08](docs/CLEANER_SPEC.md#c08-package-providers) Add Pacman `paccache -d -k 2` dry-run preview (keep ≥2 versions per package, `missing_tool` when absent, report-only).
- [x] [T20 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4a) Add Yarn, pnpm (report-only store), Bun, Next.js, Poetry, uv and Conda cache providers with coverage audits and fixtures.
- [x] [T21 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4a) Add Cargo sources (report-only), Go build cache (native preview) and Gradle/Maven cache providers with daemon/lock checks.
- [x] [T22 · C08](docs/CLEANER_SPEC.md#c08-package-providers) (1.4b) Qualify DNF obsolete/clean preview, Zypper archive-only scope and APT package-lists report-only on disposable Fedora/openSUSE/Debian VMs.
- [x] [T23 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) Test age boundaries, newest-N retention with mtime ties, size gates and integer overflow across all retained-series providers.
- [x] [T24 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4c) Audit and extend Composer and CMS (WordPress, Laravel, Symfony, Magento, Drupal) rules preserving sessions, uploads and backups.
- [x] [T25 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4c) Verify CI (GitHub Actions, GitLab Runner, Jenkins) workspace/job lease/seven-day idle checks and credential preservation.
- [x] [T26 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4c) Qualify Nginx and Apache proxy cache providers against configured roots without touching web content.
- [x] [T27 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4c) Review container runtime providers (Docker, Podman, BuildKit, containerd) using runtime APIs only and A6 exclusions.
- [x] [T28 · C09](docs/CLEANER_SPEC.md#c09-server-catalog-and-retention) (1.4c) Audit Terraform/Ansible/Pulumi (preserve state/secrets, keep A6.26 warning) and Hugging Face/incomplete model downloads (respect snapshot refs).
- [x] [T29 · C11](docs/CLEANER_SPEC.md#c11-verification-and-rollout) Run positive, negative and busy fixtures plus disposable distribution tests for 1.4a–1.4c (VM-dependent, cannot be claimed from unit tests).

## 1.5 Local rules and integrations

- [x] [T30 · C07](docs/CLEANER_SPEC.md#c07-administrator-definitions) Implement `local.rs` dirfd-relative `O_NOFOLLOW` root-owned loader with file/size/array limits and all-or-nothing local set rejection with field errors.
- [x] [T31 · C07](docs/CLEANER_SPEC.md#c07-administrator-definitions) Register `[cleaners] roots` in `config::SETTINGS` and `dux.toml.example` and implement approved-root validation plus `aged_cache_files` local provider.
- [x] [T32 · C07](docs/CLEANER_SPEC.md#c07-administrator-definitions) Implement explicit per-instance cleaner apply CLI with typed confirmation, manual-only local rules and full audit logging (no bulk flags).
- [x] [T33 · C10](docs/CLEANER_SPEC.md#c10-integrations-and-diagnostics) Add TUI cleaner explanation view and golden tests proving legacy `dux fix`, UI totals, `dux.analyze/1` and `/api/v1/fixes` compatibility.
- [ ] [T34 · C11](docs/CLEANER_SPEC.md#c11-verification-and-rollout) Complete 1M-path benchmark (15 warm runs with IQR ≤5%, 5 cold runs on disposable VM), redaction/label audit, downgrade test and shadow→manual promotion evidence.

  - Status of T34 sub-parts (2026-12-22): redaction/label audit, downgrade/rollback test, 1M benchmark harness and shadow→manual promotion review are implemented and tested. The 1M benchmark ran twice inside a dedicated KVM guest VM with its own ext4 disk (2 warm-ups + 15 warm runs, RSS, `/proc` observation count = 1 per pass, separate live-revalidation timings, 5 guest cache-dropped cold runs). **IQR ≤5% gate failed both times** (run 1: IQR 9.11%; run 2 pinned 8 GiB run: IQR 40.59%) — per C11 both sample sets are invalid, not passes, on this shared hypervisor. Left unchecked until re-run on an uncontended benchmark host (e.g. VPS2 once reachable). Full numbers in `docs/CLEANER_IMPLEMENTATION_PLAN.md` §8.3.
