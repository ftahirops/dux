# Dux server cleanup development specification

Draft 2 · 2026-12-22 · Integrated into Dux 1.2.0 (baseline Dux 1.1.0 + v1.1.1 and UI-7 merge `b18ef59`) · [Implementation checklist](../TODO.md) · [Full implementation plan](CLEANER_IMPLEMENTATION_PLAN.md)

Baseline code commit: `eda978132d2680bbae4ed1522f62c06d2f0c67cc` on `dev/spec-1.0` (`Cargo.toml` version `1.1.0`). Note: tag `v1.1.1` (`015fc7a50f07472516b485f10548e0e5f838a95b`) already exists separately from this branch HEAD, and the baseline working tree carries pre-existing uncommitted changes in 22 source files (including bounded command output, data-file truncation guards and fail-closed `open_files`). Integrated onto `v1.1.1` + `b18ef59` via merge into `dev/spec-1.0` and released as `v1.2.0` on `main` (letter-only UI-2 convention: cleaner view opened with `e`).

This proposal extends [the approved specification](SPEC.md), especially A6.1–A6.27. Existing decisions remain binding until explicitly amended. Version numbers below are planning milestones. No new cleaner, command, safety rating or automatic permission ships by virtue of this document. Keep [integration contracts](INTEGRATION.md) and [daemon architecture](ARCHITECTURE_EVOLUTION.md) compatible.

Draft 2 changes (closing review findings): exact base commit pinning; normative enum domains and status/reason matrix; `[detect].marker` and `[activity]` lock/scope fields matching C03 prose; `dux.toml`-compatible `[cleaners] roots` list instead of an unknown `[cleaner_roots]` table (`config::parse_toml` rejects unknown sections); mtime-only age definition (never `atime`); deterministic overlap precedence for non-nested overlaps; pinned `LC_ALL=C` simulation argv and strict grammar for C08; spread and cold-cache bounds for C11 performance gates; independent-task IDs `T01`–`T34` in `TODO.md`; valid GitHub link slugs without commas.

## C01 Scope and release sequence

Help a Linux operator answer three questions before changing a server. What can be reclaimed now? What is busy or protected? How can the application recover? All surfaces must agree for the same observation and policy.

| Milestone | Depends on | Exit condition | Size and cut line |
| --- | --- | --- | --- |
| 1.2 | Baseline fixtures | Shared eligibility, provenance fix, activity checks, accurate preview, APT obsolete-only/autoclean preview | ~4–6 engineer-weeks. Cut line: APT autoremove execution stays report-only/manual-only; browser/desktop rules never enter. |
| 1.3 | 1.2 | Typed registry, compiled built-in TOML, strict validator, Cargo provider shadow parity, discovery and `list`/`validate` | ~3–4 engineer-weeks. Cut line: migrate simple aged-cache rules only; native-tool rules keep bespoke Rust providers. |
| 1.4 | 1.3 | Ecosystem coverage, package retention and disposable-distro fixtures | ~12–20 engineer-weeks (60+ tools × 5 fixtures). **This is an epic, not a single milestone.** Split into 1.4a JS/Python/Rust/Go caches, 1.4b package managers, 1.4c CMS/CI/web/containers/AI. Cut from 1.4 any family lacking disposable-distro coverage. |
| 1.5 | 1.4 | Local administrator rules, read-only integrations and rollout qualification | ~3–5 engineer-weeks. Cut line: HTTP stays summary-only; no write endpoints. |

Start by recording existing rules, target scopes, commands, thresholds, recovery text, ratings, auto eligibility and test coverage. Classify each catalog entry as retain, extend, new or report-only. Preserve A6 exceptions such as intentional active-log truncation. No second cleanup engine or extra sentinel disk walk.

## C02 Ownership and data flow

| Component | Responsibility |
| --- | --- |
| `src/cleaners/schema.rs` and `validate.rs` | Types plus strict `toml::Value` parser/validator: reject unknown keys, enforce limits, closed enum domains and compiled policy. Parsing TOML manually through `toml::Value` avoids implicit defaults hiding typos. |
| `src/cleaners/registry.rs` | Merge compiled built-in definitions and validated local definitions, resolve duplicate IDs (a local ID colliding with any built-in or other local ID is rejected; local rules use the `local.` namespace and cannot shadow `builtin.`), resolve users, tools and markers. |
| `src/cleaners/activity.rs` | One shared `/proc` observation per planning pass plus non-blocking lock probes, producing `Idle`, `Busy` or `Unknown` with reasons. |
| `src/cleaners/preview.rs` | Deterministic instance plans, overlap resolution, inode allocation deduplication, choice groups, exclusion reasons and bounded file details. |
| `src/cleaners/local.rs` | Trusted loading of `/etc/dux/cleaners.d/*.toml` and `[cleaners] roots` approved roots. |
| `src/cleaners/pkg.rs` | APT cache/obsolete simulations under pinned locale and grammar, native lock checks, forbidden-package screening. |
| Existing `catalog.rs`, `insight.rs` and `probes.rs` | Keep specialized project, CMS, package, container and service knowledge during transition; shadow-compare before migrating any ID. |
| `fix.rs` and `gather.rs` | Adapt the shared plan to suggestions, selection and reports. New cleaner plans never enter `auto::candidates`. |
| `protect.rs` and `cleanup.rs` | Enforce never-touch, kill switch, mount and no-follow checks; execute typed per-file or fixed native actions. |
| `auto.rs` and `sentinel.rs` | Authorize only explicitly provenanced legacy built-ins; new/local/package plans are never auto-eligible until separately reviewed and enabled. |
| `main.rs`, `ui`, `api.rs` and `web.rs` | Render the same model with existing access restrictions. |

A definition has a stable namespaced ID, revision, origin, provider, detection criteria, retention, minimum rating, explanation and recovery. An instance adds owner UID, mount ID (`st_dev`) and exact target path. A plan records observation time, policy and definition fingerprints (SHA-256 of canonical definition TOML + provider version), target identity `(dev, ino)` and `(dev, mtime, size)` per selected file, selected operation, evidence, estimate quality, counts, status and reason codes. Use native path bytes internally. Escaped display text must never become an execution path.

Discovery → detection → candidate enumeration → protection → activity and retention → overlap resolution → preview → selection → fresh validation → execution → verification. Keep selection bound to the instance (`id`, `revision`, owner UID and exact canonical-free target path). A changed target, broader scope, changed rule/revision, increased rating or changed package list requires a new preview. Newly discovered files wait for the next plan. Never replay a cached command or accept a client-supplied path as authority.

## C03 Activity and eligibility

1. Reuse **one** process observation per planning pass. Index cwd, executable, open descriptors (both `(dev, ino)` identity and link target path) and mapped files by path components (`Path::starts_with` component semantics, never string prefix `/a/b` matching `/a/bc`). Include project references from systemd, PM2, Docker/Podman binds and web roots for project rules. Resolve aliases conservatively.
2. Providers declare applicable evidence in `[activity]`:
   - `processes`: executable/comm names to match, scoped by `[activity].scope`:
     - `"owner"` (default): match only processes whose real UID equals the target's owner UID, plus UID 0 (root daemons can write user caches). Process visibility gaps for those UIDs yield `Unknown`.
     - `"system"`: match any UID; any process-table partial visibility yields `Unknown`.
   - `lock_files`: relative paths **resolved against the instance base directory** (`user_home` scope: the account home directory; `approved_cache` scope: the target cache directory). Each lock probe opens with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, verifies `S_ISREG` via `fstat`, and takes `flock(LOCK_EX | LOCK_NB)` then immediately unlocks on success. Missing lock file → free for that lock. Held lock (`EWOULDBLOCK`) → `Busy` with `lock_held`. Symlink, non-regular file, permission error or timeout → `Unknown`. Never unlink a lock or stop a process.
3. For each required probe distinguish `idle`, `busy` and `unknown`. Permission denial, missing required visibility, partial enumeration of in-scope UIDs, or timeout yields `unknown`. A PID whose directory or `fd` entry returns `ENOENT` disappeared (process exit); drop it and do not mark the observation partial. Permission-denied or other I/O errors on a PID's `fd` directory mark that process's real UID in `partial_uids`; `Busy`/`Unknown` for an `owner`-scoped target when `partial_uids` contains its UID or `0`, and for a `system`-scoped target when `partial_uids` is non-empty. Both `busy` and `unknown` block the affected action; an unrelated idle target with full visibility remains eligible.
4. For a recursive removal, any protected, open, mounted, changed or unverifiable descendant blocks the whole tree. Selective providers enumerate exact regular files and pass only those files to execution; any excluded or conflicting file is simply not selected. Prefer selective file lists over whole-tree removal wherever possible. Preserve the A6.19 ten-day project idle rule and all its reference checks.
5. Immediately before mutation (and again at least once per bounded batch of ≤64 files) repeat applicable probes with a **fresh** process observation and fresh lock checks, verify `(dev, ino, mtime, size)` and `nlink == 1` per file against the plan, and verify the action brake and never-touch rules. If an active tool can race a broad deletion and safe coordination is unavailable, limit that operation to reporting. Process snapshots alone cannot guarantee exclusion. Preserve intentional A6.3 log handling as a separate guarded action.

Acceptance requires fixtures for an open child, cwd, executable, mapped file, busy package manager, unrelated user (owner-scoped idle), inaccessible `fd` directory of same UID and of unrelated non-root UID (`owner` scope: latter stays eligible), active job, stale lock file without held `flock` (idle), held `flock` (busy), symlink lock file (unknown), bind mount and a build starting after preview. Every blocked fixture must leave its target intact.

## C04 Execution and automatic cleanup

All paths use the existing action brake, never-touch rules, catalog exclusions, mount checks and descriptor-relative no-follow operations. Check every affected path, including descendants and tool-managed scopes. Reject an opaque tool action if it might touch a protected path. Preserve A6.18 and explicit approved exceptions. Never lower a rating through configuration.

Route new plans through one checked executor. Serialize competing Dux cleaner executions with an in-process mutex (plus cross-process advisory lock file in `/run/lock/dux-cleaner.lock` when running as root, never deleted). Recheck the brake before each mutation or bounded batch of ≤64 files. Validate file identity (`dev`, `ino`, `mtime`, `size`) and link count (`nlink == 1` for cache file rules) before unlinking. Stop on replacement, mount crossing, unexpected entries or failed checks. Keep separate outcomes for `completed`, `partially_completed`, `skipped` and `failed`. Re-measure after partial failure and do not retry destructive operations blindly. Never promise rollback of deleted data.

**Provenance model (implemented in baseline slice).** `cleanup::Item` carries `provenance: Provenance` with closed domain:

| `Provenance` value | Meaning | `auto::kind_of` mapping (action shape must ALSO match) |
| --- | --- | --- |
| `JournalVacuum` | Legacy journal shrink rule | `Run` program basename `journalctl` with `--vacuum` in args → `Kind::Journal` |
| `RotatedLog` | Legacy rotated-log rule | `Remove` with `rotated_base(name)` → `Kind::RotatedLogs` |
| `LogTail` | Legacy active-log tail rule | `TailAndTruncate` → `Kind::TruncateLogs` |
| `ProjectBuildOutput` | Legacy project build-output rule (`insight::pp_plan` only) | `RemoveTree` → `Kind::BuildCaches` |
| `DockerImages` | Explicit auto Docker image prune rule (`auto::candidates` only) | `Run` `docker`/`podman` with args starting `image prune ` → `Kind::DockerImages` |
| `DockerVolumes` | Explicit auto Docker volume removal rule (`auto::candidates` only) | `Run` `docker`/`podman` with args starting `volume rm ` → `Kind::DockerVolumes` |
| `Unprovenanced` | Default for catalog, manual, package, registry and local rules | `None` — never auto-eligible |

`Action::RemoveFiles { paths }` carries an explicit selective file list (used by T17 opt-in migration adapters) and always runs with `Provenance::Unprovenanced`; `targets`/`allowed` check every path and `apply` re-checks the brake before every file and calls `remove_file_beneath` per file. `protect::command_scope` skips `-o <value>` tokens so `apt-get -o Debug::NoLocking=0 -y autoclean` resolves scope to `/var/cache/apt`.

`auto::kind_of` requires **both** matching provenance and matching action shape. Any mismatch or `Unprovenanced` returns `None`. Thus a copied `RemoveTree` or forged command string without the explicit built-in provenance is rejected by `permitted` even inside approved folders. Existing per-kind and path approvals, thresholds, notice periods including 24 hours for project output, vetoes, regrowth alerts, audit records and service sandbox limits remain unchanged. Never expand systemd write permissions implicitly. New built-in registry rules, local rules and package previews default to `auto = false` and are never emitted by `auto::candidates` in milestones 1.2–1.5.

SAFE retains existing explicit selection behavior. CAUTION requires deliberate manual selection for new rules. RISKY retains full warning, recovery text and typed confirmation (`delete` or explicit path confirmation per existing `fix` convention). Custom (`local.`) actions additionally require explicit per-instance selection and are excluded from all bulk flags (`--apply-safe`, `--apply-all`, selection ranges). Read-only reports, `cleaners list`, `cleaners validate`, `fix --explain` and dry runs must not mutate targets, acquire write locks (lock probes release immediately and open read-only), update package lists or invoke cleanup commands.

## C05 Preview, accounting and interaction

CLI surface (existing commands and flags unchanged when new flags are absent):

```text
dux cleaners list [--json]
dux cleaners validate [--json]
dux cleaners apply ID [--owner-uid U] [--path P] [--yes | --confirm TARGET | --interactive] [--json]
dux fix --explain builtin.cargo-downloads [--details] [--json] [--offset N] [--limit M]
```

`cleaners apply` previews without `--yes`/`--confirm`/`--interactive` (nothing mutated, exit 0 for any existing built-in or local instance, including unavailable/blocked previews). `--yes` is non-interactive and applies only built-in non-report-only eligible plans (refused for local rules). Local rules require **typed confirmation** of the exact target path via `--confirm <exact-target-path>` or `--interactive` on a TTY [decided by the owner 2026-12-27: `--confirm <exact-target-path>` without a terminal is allowed, for scripts and automation; RISKY still needs its warning and typed confirmation] (which prints summary, recovery and warning and reads a typed line; `--interactive` on non-TTY is refused). Clap enforces mutual exclusion of `--yes`, `--confirm` and `--interactive` (exit 2). Before any mutation a **fresh snapshot** is collected: the matching `(id, owner_uid, target)` must be unique, its SHA-256 policy `fingerprint` and `revision` must equal the preview's (editing/removing a rule revokes pending selections with `scope_changed`), choice-group exclusivity is checked, and local rules always run with `bulk = false`. Execution additionally serializes across processes via an `flock` advisory lock on `/run/lock/dux-cleaner.lock` (created when root and `/run/lock` exists, never unlinked) plus the in-process mutex. `validate --json` emits `{"ok": bool, "builtins_count": int, "local_count": int, "errors": [...]}` and exits 1 on errors; `--explain` exits 1 on unknown ID and clap exits 2 on mutation-flag conflicts (`--fix`, `--select`, `--apply-safe`, `--apply-all`, `--dry-run`). T32 (interactive and `--confirm` typed apply for local rules) is implemented; legacy `--select`, `--apply-safe` and `--apply-all` flags never include any cleaner-registry plan.

`list` reports `enabled`, `unavailable`, `invalid` and `disabled` definitions with reasons (`missing_tool`, `validation_failed`, `policy_denied`, etc.). `validate` checks the built-in registry and local definitions (reporting every local file/field error without executing anything) and exits non-zero on any built-in error or rejected local set. `fix --explain ID` is read-only, rejects `--fix`, `--select`, `--apply-safe`, `--apply-all` and `--dry-run` (exit non-zero before gathering), shows all instances for `ID`, and emits a diagnostic and non-zero exit for unknown IDs. `--details` shows escaped file paths (debug-escaped via Rust `{:?}` for terminal text, native byte-preserving display rule: JSON carries lossy display string in `path` and base64 or hex of raw bytes in `path_b64` when non-UTF-8), allocated bytes, age in completed days, decision (`include` or `exclude`) and exclusion reason.

Details are sorted by allocated bytes descending, then native path bytes ascending (`Ord` on `PathBuf` / byte slice). Default `limit` is 100 per instance with total and omitted counts. `--offset` defaults to 0; `--limit` must be in `1..=1000` (clap enforces range). Never silently truncate totals. `files_total` is the total evaluated file rows in the plan's `files` collection (both included and excluded when `--details` is on), and `files_omitted` is `files_total` minus the number of rows returned in this response page (`offset` + `limit` window). `eligible_files` and `blocked_files` give the include/exclude decision counts across the whole plan.

Show owner UID, location, source age, matching rule ID/revision, retention, safety, recovery, auto eligibility, eligible files and bytes, busy, protected and unknown counts. Keep A6.25 folded categories and small-item aggregation in legacy surfaces. Display blocked items separately without a selectable action in interactive pickers (in this draft, new cleaner plans are not added to legacy `--select` numbering; application is only via explicit cleaner apply with per-instance confirmation). The TUI Cleanup view adds a **read-only** cleaner explanation sub-view opened with `e` (Esc back): loads plans in a background thread (no UI blocking), renders status/safety/bytes rows and full explanation/recovery text, and ignores all pick/apply keys (Space, `s`, `a`, `A`, Enter, `y`, `D`) and mouse clicks. Legacy `dux fix`, UI totals, `dux.analyze/1` and `/api/v1/fixes` JSON contracts are protected by byte/key-set golden tests. Refresh after apply.

Count allocated blocks (`st_blocks * 512`) once per `(dev, ino)` within a plan. Exclude files with `st_nlink > 1` from selective cache plans entirely (a single-link-only rule makes surviving-link ownership unambiguous; never link-count 2+ files into reclaimable totals). Resolve nested paths and overlapping providers before summing, using this exact **total precedence order** for claiming shared `(dev, ino)` or nested target paths:
1. Provider class rank, highest first: native package/runtime provider (`apt_*`, container runtime) = 4; native vendor tool provider = 3; built-in file rule provider (`cargo_downloads`, `npm_cache`, `pip_cache`) = 2; local `aged_cache_files` rule = 1.
2. Target path component count descending (more specific directory first).
3. `id` string ascending (bytewise), then `revision` ascending.

A lower-precedence instance never sums bytes or executes files already claimed by a higher-precedence selected instance: claimed files are moved to `exclude` with reason `conflict`, and if an instance loses all candidate files to conflicts its status becomes `blocked` with reason `conflict`. Choice groups (mutually exclusive alternatives, e.g. APT full `clean` vs `autoclean`) have exactly one default (`autoclean` default for cache group when offered) and reject conflicting selections. APT clean covering 100 MiB and autoclean covering 30 MiB contributes at most 100 MiB together, or 30 MiB when only autoclean is selected. Unknown estimates are `null` in JSON. Mark shared extents, compression and opaque provider results as `estimated`. Report measured free-space change separately because concurrent writers affect it.

Use existing snapshots for legacy discovery with visible age; new selective cache providers enumerate only their exact small cache subdirectories on demand (never a full-disk walk, honoring C01). Stale, partial or missing evidence cannot authorize deletion. A preview is advisory and never a durable authorization.

## C06 Registry and definition format

Compile reviewed built-in definitions into the binary as TOML constants parsed and checked by **the same strict validator** at startup/registration (so built-in tests exercise the production parser). Keep complex behaviors in Rust providers. Start with `builtin.cargo-downloads` in shadow mode comparing against legacy catalog results on identical fixtures; switch one ID at a time, never emit both versions for one rule ID. Existing installations require no new configuration.

Strict schema 1 field and type table (all fields required unless marked optional; unknown keys rejected at every table level):

| Path | Type | Domain / limits |
| --- | --- | --- |
| `schema` | integer | exactly `1` |
| `id` | string | `builtin.<suffix>` for built-in origin or `local.<suffix>` for local origin; `<suffix>` is 1–64 chars of `[a-z0-9-]` starting with `[a-z0-9]` |
| `revision` | integer | `1..=1_000_000` |
| `name` | string | trimmed non-empty, 1–120 chars, no control characters |
| `category` | string | one of `tool_caches`, `package_caches`, `package_obsolete`, `logs`, `temp_files`, `crash_dumps`, `containers`, `build_output`, `proxy_caches`, `ci_workspaces`, `models`, `system_caches` |
| `provider` | string | closed `schema::BUILTIN_PROVIDERS` set (35 built-ins): `cargo_downloads`, `npm_cache`, `pip_cache`, `apt_autoclean`, `apt_autoremove_preview`, `pacman_cache_preview`, `yarn_cache`, `pnpm_store`, `bun_cache`, `nextjs_cache`, `poetry_cache`, `uv_cache`, `conda_cache`, `cargo_sources`, `go_clean_cache`, `gradle_cache`, `maven_cache`, `dnf_cache_preview`, `dnf_obsolete_preview`, `zypper_cache_preview`, `apt_lists_preview`, `composer_cache`, `ci_github_actions`, `ci_gitlab_runner`, `ci_jenkins`, `nginx_proxy_cache`, `apache_proxy_cache`, `docker_runtime_preview`, `podman_runtime_preview`, `buildkit_runtime_preview`, `containerd_runtime_preview`, `terraform_cache`, `ansible_cache`, `pulumi_plugins`, `hf_cache`; local origin: exactly `aged_cache_files` |
| `safety` | string | lowercase exact `"safe"`, `"caution"` or `"risky"` (TOML is case-sensitive; legacy `fix::Safety` mapping: `safe`→`Safe`, `caution`→`Caution`, `risky`→`Risky`) |
| `summary` | string | trimmed non-empty, ≤512 chars, no control characters |
| `recovery` | string | trimmed non-empty, ≤512 chars, no control characters |
| `auto` (optional) | boolean | default `false`. Must be `false` for local rules and for all rules in milestones 1.2–1.3 (validator rejects `auto = true` outside an explicit compile-time reviewed allowlist, which is empty initially). |
| `detect.scope` | string | `"user_home"` or `"approved_cache"` |
| `detect.relative_path` | string | relative path, ASCII, 1–512 bytes: no leading/trailing/double `/`, no `.` or `..` components, no `\`, no control chars, no glob characters `*`, `?`, `[`, `]` |
| `detect.requires_tools` | array of strings (max 16, default `[]` only when optional — required in built-in schema; optional in local) | each a bare tool name `[a-z0-9][a-z0-9_-]{0,31}` (no `/` or absolute paths) |
| `detect.marker` (optional) | array of strings (max 32) | relative marker paths (files or directories that must exist inside target or home base, resolved by provider) using the same relative path rules |
| `detect.root_id` | string, conditional | **required** iff `detect.scope == "approved_cache"`, **forbidden** iff `detect.scope == "user_home"`. Value matches `[a-z0-9][a-z0-9_-]{0,31}` and must resolve in approved roots for local rules. |
| `retention.minimum_age_days` | integer | `1..=3650` |
| `retention.minimum_bytes` | integer | `0..=i64::MAX` (checked arithmetic, reject negatives and `> i64::MAX`) |
| `activity` (optional table) | table | defaults to empty `processes`, empty `lock_files`, `scope = "owner"` |
| `activity.processes` (optional in `activity`) | array of strings, max 32 | each 1–64 chars of `[A-Za-z0-9_.-]`, non-empty |
| `activity.lock_files` (optional in `activity`) | array of strings, max 16 | relative paths using `detect.relative_path` rules; resolved against instance base dir (see C03.2) |
| `activity.scope` (optional in `activity`) | string | `"owner"` (default) or `"system"` |

Checked arithmetic for all byte sums and block conversions (`st_blocks * 512` via `checked_mul` or saturating-to-error on anomaly). Additional process checks or `activity.scope = "system"` can only tighten (never loosen) built-in provider minimum defaults; validator enforces that a definition cannot drop a provider's required built-in processes. No executable paths, shell, interpolation, environment expansion, includes, remote sources or action scripts. Age is computed strictly from file **mtime** (`st_mtime` compared against a single plan UTC reference time `now`, in completed `floor((now - mtime) / 86400)` periods; future mtimes yield age 0 and are retained). `atime` is **never** consulted (`noatime`/`relatime` safe). "Provider activity" in C09 means mtime or an explicit native tool timestamp returned by that tool's machine interface — never `atime`.

Resolve homes through the existing account inventory (`catalog::homes`, plus owner UID lookup). Accept only exact relative components below a provider-approved root; reject symlinks in any enumerated path component below base (enumerate with `symlink_metadata`, never follow symlinks to files; root base itself must be opened without following symlinks). Verify expected owner UID (target dir owned by account UID or root for system caches), required marker presence and on-disk layout. Hide absent applications from ordinary `fix` suggestions; `cleaners list` still shows `unavailable` with `missing_tool` or missing marker reason. An installed executable alone does not establish a cleanup target.

Root binding for `root_id`: local rules must reference an approved root configured in `[cleaners] roots` in `dux.toml`. All built-in `approved_cache` providers bind their roots internally and never read `[cleaners] roots` (which only binds `local.` rules): fixed system paths (APT `/var/cache/apt/archives` and `/var/lib/apt/lists`, Pacman `/var/cache/pacman/pkg`, DNF `/var/cache/libdnf5` and `/var/cache/dnf`, Zypper `/var/cache/zypp/packages`), marker-discovered CI runner roots, server-configured proxy cache roots, or runtime API identities. For those multi-root/configured built-ins `detect.relative_path` is a schema-valid namespace anchor while the planner verifies real targets from their authoritative source. `requires_tools` entries are looked up in safe system paths and the account's `~/.cargo/bin` and `~/.local/bin` (covers rustup user installs). `activity.lock_files` resolve against the instance base directory: the account home for `user_home` scope, and the target cache directory for `approved_cache` scope. File selectors never select `.lock`, `.pid`, `.sock`, `*.sqlite`, `*.sqlite3` or `*.db` files.

Example built-in definition (validated by tests in `src/cleaners/validate.rs`):

```toml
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
```

## C07 Administrator definitions

Load optional `/etc/dux/cleaners.d/*.toml` in lexical byte order on explicit invocation or a new planning cycle. Approved roots are configured in `dux.toml` under the **existing `[cleaners]` section** (registered in `config::SETTINGS` as `Kind::List` so `config::parse_toml` accepts the section and `dux.toml.example` documents it):

```toml
[cleaners]
# Approved exact cache roots usable by local rules, as "root_id=/absolute/path".
roots = ["app-cache=/var/cache/myapp"]
```

`cleaners/local.rs` parses `roots` directly as a TOML string array (never splitting on commas) from `/etc/dux/dux.toml`. Validate each entry: `root_id` matches `[a-z0-9][a-z0-9_-]{0,31}` with no duplicates; path is absolute, normalized (no `.`, `..`, duplicate slashes, trailing slash except `/`), contains no symlinks (verify `canonicalize(path) == path` or lexical equivalence via symlink-free component walk), exists and is a directory, and is not group- or world-writable (`mode & 0o022 == 0` — so root-owned mode `0755` is valid; group-writable roots are refused). A malformed `roots` entry makes local rules unavailable (report error in `cleaners list`/`validate`), never silently ignored.

Rule file trust requirements:
- Parent directory `/etc/dux/cleaners.d` (and `/etc/dux`) must be root-owned (`st_uid == 0`) real directories (opened dirfd-relative with `O_DIRECTORY | O_NOFOLLOW`) and not group- or world-writable (`st_mode & 0o022 == 0`).
- Each `*.toml` entry must open via `openat(parent_fd, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` and pass `fstat`: regular file (`S_ISREG`), `st_uid == 0`, `st_mode & 0o022 == 0`, size `0 < size <= 65536` bytes. Non-UTF-8 content is a validation failure for the set. Read exact bytes from that fd (never re-open by path after checks).
- Limits: at most 128 matching files, 64 KiB each, 32 entries per string array (also enforced per-field limits in C06, all stricter or equal). A missing `/etc/dux/cleaners.d` directory means zero local rules (not an error). Non-`.toml` entries are ignored; symlinks ending in `.toml` are rejected (fail the local set closed, since an operator placed a `.toml` rule that fails trust checks).
- Failure policy: **any** file, trust or schema failure rejects the **entire local set** (returns zero local definitions and the full error list naming file and field), while built-ins continue to work and any previously built local plans are invalidated by their local-definition fingerprint mismatch. A local rule cannot replace or duplicate a built-in ID, and duplicate `local.` IDs within the set reject the set.

Schema 1 local rules additionally require: `id` with `local.` prefix, `provider = "aged_cache_files"`, `category = "tool_caches"`, `safety` = `"caution"` or `"risky"` (local rules can never be `safe` or `auto`), `auto` omitted or `false`, `detect.scope = "approved_cache"`, `detect.root_id` resolving to an approved root above. `category` must be `"tool_caches"` and `detect.scope` must be `approved_cache` (both enforced in `validate_str` for `OriginKind::Local`). `detect.relative_path` must resolve beneath the approved root with `canonicalize` containment and no symlink components; when the cache subdirectory does not exist or escapes via symlink the loader validates the rule and planning reports `unavailable`/`missing_marker` (fail closed, never selecting anything) rather than rejecting other administrators' valid rules for a cache that may not be created yet.

Execution policy for `aged_cache_files` local rules: select only regular files (`symlink_metadata` `file_type().is_file()`), `st_nlink == 1`, owned by expected UID or any UID inside a root-owned cache root (record file owner in plan), age ≥ `minimum_age_days` by mtime, not open/mapped by an in-scope process, and inside the exact target directory. Instance eligibility sum ≥ `minimum_bytes` for the instance to be `eligible`. Prohibit whole-tree removal, `RemoveTree`, package actions, arbitrary commands and automatic execution. Custom actions require explicit per-instance selection and typed confirmation (not bulk `--yes`). Removing or editing a definition changes its fingerprint/revision match and revokes pending selections immediately on revalidation.

## C08 Package providers

Use fixed argument vectors, trusted executable resolution (via `util::command`, which resolves root commands only from safe system directories and sets `SAFE_PATH`; additionally verify the resolved binary is a root-owned regular file not group/world-writable before invoking as root), minimal pinned environment (`env_clear()` then only `PATH` = `util::SAFE_PATH`, `LC_ALL=C`, `LANG=C`, plus `HOME=/root` when root for tools that refuse missing HOME), bounded output (≤16 MiB via `capped_output`) and timeouts (30 s for probes/simulations). Never parse output produced under a different locale into an executable plan.

Respect native transaction locks: before simulation or execution probe `flock(LOCK_EX | LOCK_NB)` on `/var/lib/dpkg/lock-frontend` and `/var/cache/apt/archives/lock` (and `/var/lib/dpkg/lock` for autoremove), releasing immediately; a held lock yields `blocked`/`lock_held` and never attempts to acquire or remove a package database lock. Note `apt-get -s` with `Debug::NoLocking=1` itself takes no write lock and writes no package state. Never force-kill a package manager or invoke cleanup commands from a timeout signal handler. If a real transaction has started (`locked` → free transition with partial state), leave recovery to the package manager's supported process and report `lock_held`/`policy_denied`.

Simulation argv (exact, no user interpolation):
- APT autoclean preview: `apt-get -s -o Debug::NoLocking=1 -o APT::Color=0 autoclean`
- APT autoremove preview: `apt-get -s -o Debug::NoLocking=1 -o APT::Color=0 autoremove`
- APT full clean preview size: measured directly from `*.deb` regular files in `/var/cache/apt/archives` (not parsed from localized text).

Output parser contract (pure, unit-tested):
- Only parse stdout when exit status is 0, not timed out and output was not truncated by the cap (treat `capped_output` truncation flag/byte-limit overflow as `Unknown`/unavailable, never partial-plan).
- Grammar under `LC_ALL=C`: lines beginning `Remv ` must match `^Remv ([a-z0-9][a-z0-9.+-]*)(?: \[([^\s\[\]]+)\])?(?: \(.*\))?$` — any `Remv` line failing this strict grammar fails the whole simulation closed (`visibility_unknown`). Ignore `NOTE: This is only a simulation!` and `Conf `/`Inst ` lines; reject any line starting with an unknown capitalized action token followed by space (whitelist `Inst`, `Conf`, `Remv`, `Del` for `autoclean` archive lines: `Del <path-or-pkg> <ver> [<size>]` only when documented for that verb — for `autoclean` use `Del ` lines with exact path/grammar match, never guess).
- Extracted package names must satisfy Debian name grammar `^[a-z0-9][a-z0-9.+-]{1,}$` (reject uppercase, whitespace, shell metacharacters); versions must contain no whitespace or control characters. Cap package count (≤100 000; above that, fail closed).

| Operation | Proposed policy | Required evidence and execution boundary |
| --- | --- | --- |
| APT clean and DNF cache | Retain A6.5 SAFE and 16 MiB threshold | Actual downloaded archives, existing command scope and idle manager (legacy path unchanged) |
| APT autoclean | SAFE candidate, **manual initially** (`auto = false`) | Successful un-truncated simulation under `LC_ALL=C`, free native locks, `apt_autoclean` provider. Selected operation for explicit manual apply: native `apt-get -o Debug::NoLocking=0 -y autoclean` after fresh re-simulation confirming non-empty target set and unchanged package-set fingerprint within the same instance selection. Choice group `apt-archives` with full `apt clean` (mutually exclusive). |
| APT autoremove | **CAUTION minimum, manual preview only (report-only execution in 1.2–1.3)** | Simulate with fixed argv, show exact package names and versions, compute native command bytes. Reject (`blocked`, `policy_denied`) if removal set contains: any `Essential: yes` package or `Priority: required` package (from `dpkg-query -W -f=${Package}\t${Essential}\t${Priority}\n` with fixed argv), any package on a protected keep-list (`/etc/dux/cleaner-protect-packages` optional one-name-per-line root-owned file, missing = empty), the running kernel package (`linux-image-<uname -r>` plus its exact package if installed), or any `linux-image-` / `linux-modules-` / `linux-headers-` package unless explicitly allowed — in this draft all kernel packages are refused for autoremove to protect the running kernel and fallback kernel. Never emit an auto-apply `Action` in 1.2–1.3; print native command `sudo apt-get autoremove` as manual operator hint after showing exact list. |
| APT package lists | CAUTION candidate, report-only | Explain index refresh and offline impact; no execution |
| Pacman | CAUTION, report-only preview | Fixed argv `paccache -d -k 2 -vv --nocolor -c /var/cache/pacman/pkg` (verified on Arch `pacman-contrib` 1.13.1: `-v` alone prints bare filenames, `-vv` prints absolute paths, `-q` suppresses paths). Parser requires exact `==> Candidate packages:` header when present, absolute single-link package paths under cache dir, and exact footer `==> finished dry run: N candidates (disk space saved: ...)` with N equal to parsed path count. Pure `verify_pacman_keep_two` additionally verifies on the real cache listing that each package keeps ≥ `min(2, total)` versions. `paccache` absent → `unavailable`/`missing_tool`; `/var/lib/pacman/db.lck` flock probe + `pacman` process check; never executes (`report_only`). |
| DNF cache | SAFE rating, report-only preview (16 MiB threshold retained) | Fedora 43 DNF5 verified: root `cachedir = /var/cache/libdnf5`, archives at `<cachedir>/<repo>/packages/*.rpm`; `dnf clean` has **no `--dry-run` option** (`Unknown argument "--dry-run"`). Measured directly from single-link `*.rpm` files under `/var/cache/libdnf5` and `/var/cache/dnf` with mtime age ≥ `minimum_age_days` (1 day default) only (`.solv`, `repodata`, metadata never selected); `blocked/retained` below 16 MiB, busy `dnf`/`dnf5`/`rpm` blocks; manual hint `sudo dnf clean packages`; `report_only` so cleaner apply never executes. |
| DNF obsolete | CAUTION, report-only preview | Fixed argv `dnf -q --cacheonly list --obsoletes` (`--cacheonly` prevents metadata refresh on read-only preview; verified on Fedora 43 DNF5 5.2.17 under `LC_ALL=C`). Grammar: exact header `Obsoleting packages`, unindented `<name.arch> <evr> <repo>` obsoleting lines (validated grammar, NOT treated as removals), indented `<name.arch> <evr> <repo-id>` installed obsoleted lines (deduplicated by `name.arch` + `evr`; malformed lines fail closed). Sizes from fixed `rpm -qa --qf '%{NAME}.%{ARCH}\t%{SIZE}\n'` (package names never interpolated into argv; `estimated` bytes). Refuses core RPM set (`glibc`, `bash`, `systemd`, `rpm`, `libdnf5`...), `kernel`/`kernel-*` and admin-protected packages → `blocked/policy_denied`. `report_only`. |
| Zypper | CAUTION, report-only preview | Archive-only scope: only `*.rpm` regular files strictly inside `/var/cache/zypp/packages` with mtime age ≥ `minimum_age_days` (1 day default) (verified on openSUSE Leap 15.6 zypper 1.14.94). `solv/` and `raw/` metadata trees are never enumerated or selected (`verify_archive_only_scope`). Verified on 15.6 that `sudo zypper clean` (without `-a`/`-m`) clears package archives while preserving `solv/` metadata — shown as operator hint only; `report_only`. |
| APT package lists | CAUTION, report-only | Files ≥7d in `/var/lib/apt/lists` excluding `partial/` and `lock`, measured allocated bytes. Explains offline impact (package installs fail offline until indexes are re-downloaded) and gives `sudo apt-get update` recovery text. `report_only`, never executes |
| Snap and old kernels | Preserve A6.23 | Disabled revisions only, keep running kernel and newest fallback |

Never unlink package locks or manipulate package databases directly. Verify supported versions in disposable Debian/Ubuntu, Fedora-family, Arch and openSUSE VMs before any future promotion beyond report/manual-preview.

## C09 Server catalog and retention

Each row requires a coverage audit, a positive fixture, a near-match rejection, an active-use test, recovery text and measured preview. New targets start report-only until their provider passes C03–C05 and receives an explicit rating. Existing approved rules retain their current constraints. Prefer supported native cleanup when it satisfies the same limits.

| Family | Coverage | Exclusions and evidence | Sub-milestone |
| --- | --- | --- | --- |
| JavaScript | npm (`_cacache` selective files), Yarn cache, pnpm store (report-only until shared-link rules audited), Bun, Next.js | Separate downloads, shared stores and build output. Preserve dependencies, linked stores and live production builds. pnpm content-addressable store files are hard-linked into projects → selective `nlink == 1` rule naturally excludes linked files, but report-only until audited. | 1.4a |
| Python | pip wheel/http cache (selective aged files), Poetry, uv, Conda | Distinguish archives from environments, installed packages and shared links; never remove `.venv`/`site-packages` as cache. | 1.4a |
| Rust and Go | Cargo `.crate` archives (`cargo_downloads`, slice implemented), sources and checkouts (report-only later), Go build cache via native `go clean -cache` manual, modules CAUTION | Separate regenerable downloads from local changes, active builds and offline dependencies. Go modules remain CAUTION. | 1.4a |
| PHP and CMS | Composer cache, WordPress, Laravel, Symfony, Magento, Drupal | Confirm site markers. Preserve sessions, uploads, configuration and A6.22 backup retention. | 1.4c |
| JVM | Gradle and Maven | Check daemon and lock state. Preserve locally published artifacts. Maven remains CAUTION. | 1.4c |
| CI | GitHub Actions, GitLab Runner, Jenkins | Require registered workspace, completed job, no active lease and at least seven idle days. Preserve credentials and artifacts. | 1.4c |
| Web | Nginx and Apache proxy caches | Confirm configured cache roots and supported invalidation. Exclude web content and live unmanaged caches. | 1.4c |
| Containers | Docker, Podman, BuildKit, containerd | Runtime APIs only. Preserve A6.8–13 and A6.24. Never traverse internal stores for deletion. | 1.4c |
| Infrastructure | Terraform provider caches, Ansible caches, Pulumi | Preserve state, secrets, inventories and lockfiles. Keep A6.26 separate with full typed warning. | 1.4c |
| AI | Hugging Face, incomplete model downloads | CAUTION minimum. Respect snapshot references, shared blobs, active transfers and local-only weights. | 1.4c |
| System | Package downloads, failed update remnants, temporary files, logs, journals and crash dumps | Verify completed transactions and A6 thresholds. Preserve recovery data, sockets and protected logs. | 1.4b |

Use a single UTC reference time `now` per plan. Age in completed days is `max(0, now - mtime) / 86400` (integer floor) of the file's mtime; future timestamps (`mtime > now`) yield age 0 and fail a minimum-age filter; missing mtime fails closed (exclude file with `visibility_unknown`). Apply newest-N retention within a verified series (`retention::apply_series_retention` + `enumerate_walk` `series_keep`, grouping by verified series key; ties in mtime broken deterministically by native filename bytes descending, keeping the lexically larger filename on tie, and never retaining fewer than N on disk) **before** minimum-age and minimum-bytes filters. Never use size alone for file eligibility (size only gates whether the *instance* is offered via `minimum_bytes`). For projects require matching markers, A6.19 idle evidence and the existing 24-hour notice period. Do not silently impose example retention settings on migrated cleaners.

### C09 implemented 1.4–1.5 mapping (all `auto = false`, never in `auto::candidates`)

- Selective `user_home` file plans (`nlink == 1`, symlinks and `.git` skipped, `never_selected_cache_file` + optional credential filter + `infra_secret_or_state_path` guard on non-report-only plans): `builtin.yarn-cache`, `builtin.bun-cache`, `builtin.uv-cache`, `builtin.poetry-cache` (excludes `virtualenvs/` and `envs/`), `builtin.conda-cache` (`.conda`/`.tar.bz2` archives only, never extracted trees), `builtin.composer-cache` (excludes `vcs/`), `builtin.gradle-cache` (excludes `daemon/`, `notifications/`, probes journal/module lock files and `java`/`gradle` processes), `builtin.maven-cache` (CAUTION, `.jar/.pom/.aar/.war` only, skips any directory containing `maven-metadata-local.xml` so locally installed artifacts survive), `builtin.ansible-cache` (`~/.ansible/tmp` only), `builtin.pulumi-plugins` (`~/.pulumi/plugins` only; A6.26 `.pulumi` stack state warning/rule remains separate and unchanged). `builtin.nextjs-cache` targets user-level `~/.cache/next-swc` only — project `.next/cache` production/ISR output is deliberately **not** targeted by a cache rule.
- Report-only user-home file plans: `builtin.pnpm-store` (shared-link store audit not complete → never executable; `nlink > 1` also excluded), `builtin.cargo-sources` (unpacked sources; offline-dependency risk documented), `builtin.terraform-cache` (`~/.terraform.d/plugin-cache` only; state/tfvars/secrets guarded by `infra_secret_or_state_path`).
- Native/dry-run package and build previews: Pacman (above), `builtin.go-build-cache` (checks `go clean -n -cache` dry-run exit and measures cache files; `report_only` in cleaner apply so root never cleans a user cache with root HOME; manual hint gives owner-scoped `go clean -cache`), DNF cache/obsolete, Zypper, APT lists, APT autoclean/autoremove (above).
- CI (`ci_github_actions`, `ci_gitlab_runner`, `ci_jenkins`): registered markers (`<runner>/.runner` + non-reserved `_work/<job>` excluding `_temp`/`_tool`/`_actions`/`_diag`/`_PipelineMapping`/`_common`; GitLab `<builds>/<token>/<numeric concurrency>/<group...>/<project>` with `.git` and bounded depth 4..8; Jenkins `workspace/<job>` excluding `@tmp`/`@libs`), `.git/index.lock`/shallow/hg lock lease probe → `blocked/lock_held` (checked before idle reason), file-only newest mtime ≥7 days whole-tree idle → `blocked/retained`, `credentials*`/`.env`/keys/`.npmrc` and `.git`/`.docker`/`artifacts` excluded from selection, `scope = "system"` CI process + open-fd checks. Legacy `catalog` CI rules were also tightened: `/_work/_temp` is no longer offered (removed contradictory OR clause that re-included it after its exclusion), and legacy CI `RemoveTree` skips any workspace with lease locks or credential files.
- Proxy caches (`nginx_proxy_cache`, `apache_proxy_cache`): roots parsed only from `proxy_cache_path` (quote/comment-aware lexer) and `CacheRoot` directives; each root must be an existing real non-symlink directory with canonical path equal to itself, ≥3 path components, disjoint from every web content root (`root`/`alias`/`DocumentRoot`), otherwise `blocked/protected`; only configured roots are ever enumerated. Open cache files block via inode/fd checks.
- Containers (`docker_runtime_preview`, `podman_runtime_preview`, `buildkit_runtime_preview`, `containerd_runtime_preview`): runtime APIs only (`docker system df --format '{{json .}}'`, `podman system df --format json`, `crictl images -o json` + `crictl ps -a -o json`), never traverse `/var/lib/docker`, `/var/lib/containerd`, `/var/lib/containers`. Docker/Podman aggregate Images + Build Cache reclaimable bytes from daemon summary, excluding volumes and stopped containers (A6.11/A6.12/A6.24); BuildKit summarizes Build Cache row; containerd/CRI lists only images unreferenced by any running OR stopped container. All four are CAUTION `report_only` (`estimated` bytes due to shared layers); actual destructive operations stay on legacy `dux docker`/`dux fix` with A6.8–13 and A6.24 confirmations.
- Hugging Face (`hf_cache`): enumerates only flat files inside `<repo>/blobs/` of `models--*`/`datasets--*` repos whose name is 40–64 hex or ends `.incomplete`, `nlink == 1`; resolves every symlink under `<repo>/snapshots/` lexically (never following link targets) and retains (`include=false, retained`) every blob referenced by any snapshot; also excludes `refs/`, locks and non-blob metadata; selects only unreferenced blobs and `.incomplete` files ≥ `minimum_age_days` (14d default), and any open/mmap'd file under the hub cache blocks via activity probe. `safety = "caution"`.

## C10 Integrations and diagnostics

Preserve existing `dux analyze --json`, `dux.analyze/1` and `/api/v1/fixes` contracts byte-for-byte. Add:
1. `dux cleaners list --json` and `dux cleaners validate --json` using `dux.cleaners/1`.
2. `dux fix --explain ID --json` (summary rows plus additive explain fields `summary`, `recovery`, `category`, `minimum_age_days`, `target`, `manual_hint`, `fingerprint`, `observed_at` and `coverage`; with `--details` includes a bounded `files` array with `uid` and `path_hex` for non-UTF-8 paths plus `offset`, `limit`, `files_total` and `files_omitted`). Summary rows remain the exact 13 normative fields above.
3. Proposed read-only `GET /api/v1/cleaners` on the existing token-protected web server, returning summary rows only (`dux.cleaners/1`) under existing access controls (`X-Dux-Token` or existing auth mechanism). Return `503` with a small JSON error object only on internal failure — never panic. Summary rows contain **no** file paths, target paths, process arguments or usernames (`owner` shown only as numeric `owner_uid`).

Normative `dux.cleaners/1` JSON fields (summary `items` element):

| Field | Type | Rule |
| --- | --- | --- |
| `id` | string | definition ID |
| `revision` | integer | definition revision |
| `origin` | string | `"builtin"` or `"local"` |
| `owner_uid` | integer | numeric UID of instance owner (0 for system rules) |
| `status` | string | one of `eligible`, `blocked`, `unavailable`, `invalid`, `disabled` |
| `reason` | string or null | must be `null` iff `status` is `eligible`; non-null from the exact domain in the matrix below otherwise |
| `safety` | string | `"safe"`, `"caution"` or `"risky"` |
| `eligible_bytes` | integer or null | nonnegative integer bytes, or null for unknown estimate |
| `blocked_bytes` | integer | nonnegative integer bytes |
| `eligible_files` | integer | nonnegative count |
| `blocked_files` | integer | nonnegative count |
| `estimate` | string | `"allocated"`, `"estimated"` or `"unknown"` |
| `auto_eligible` | boolean | false for every rule in this draft |

Status and `reason` matrix (normative — any pair outside this table is rejected by serializer tests). Total `reason` domain has exactly 11 strings: `busy`, `lock_held`, `visibility_unknown`, `protected`, `retained`, `missing_tool`, `missing_marker`, `scope_changed`, `conflict`, `policy_denied`, `invalid_rule`.

| `status` | Allowed `reason` values | `eligible_bytes` / `eligible_files` |
| --- | --- | --- |
| `eligible` | `null` only | non-null sum of included files and their count |
| `blocked` | `busy`, `lock_held`, `visibility_unknown`, `protected`, `retained`, `scope_changed`, `conflict`, `policy_denied` | `0` and `0` (`blocked_bytes`/`blocked_files` carry the withheld amounts; `retained` here means blocked by minimum-bytes or minimum-age/series retention policy) |
| `unavailable` | `missing_tool` (required executable absent) or `missing_marker` (cache directory or marker absent) | `0` and `0` |
| `invalid` | `invalid_rule` (definition failed validation or local set rejected) | `0` and `0` |
| `disabled` | `policy_denied` (action brake `/etc/dux/disable-actions` exists or rule disabled by config) | `0` and `0` |

Report-only rules (such as APT autoremove preview in milestones 1.2–1.3) report `status = "eligible"` with `auto_eligible = false` when their evidence is valid and unblocked, because they are eligible for preview; their `selected_action` is `null` (no executable `Action` is emitted), and any apply attempt refuses with `policy_denied`.

Sizes are integer bytes or null; never floats. Array ordering deterministic: `id` asc, then `owner_uid` asc, then target native path bytes asc (serialization sorts by `(id, owner_uid, internal target order)`). Escape control characters in terminal output (`{:?}` or explicit escape helper for untrusted path/rule text). Audit execution outcomes (rule ID, revision, owner UID, decision, time, estimate and outcome counts — never file contents) through existing local reporting (`cleanup::audit` style, without adding secrets). Exclude secrets and file contents from audit. Bound metric labels to known categories and reasons (never raw rule IDs or paths as Prometheus label values — rule IDs are low-cardinality bounded set, still prefer `category` and `reason` labels only). Implemented on `/metrics` via `prometheus_cleaner_metrics`: `dux_cleaner_plans`, `dux_cleaner_eligible_bytes` and `dux_cleaner_blocked_files` with **only** `category` (closed 12 categories, non-domain mapped to `other`) and `reason` (closed 11 reasons plus `none`) labels, aggregated over bounded label pairs and sharing the 30 s cleaner summary cache. Audit records for cleaner apply are emitted under `cleanup::audit` (`event = "cleaner_apply"` with rule ID, revision, origin, owner UID, category, decision, outcome, estimate, byte/file counts and fingerprint — never file paths, file contents, usernames or tool stderr, and refusals/revocations are audited too); `cleanup::audit` now writes each JSON line in one `write_all` syscall on an `O_APPEND` file so concurrent lines cannot interleave.

## C11 Verification and rollout

- Unit tests cover parser bounds (every numeric/string/array limit ±1), strict unknown-key rejection at every nesting level, trust checks (uid, mode, symlink, `O_NOFOLLOW`, size cap, 128-file cap, all-or-nothing set rejection), duplicate IDs, target identity, age boundaries (1 day minus 1 s, exact day, future mtime, `atime` ignored), newest-N ties, integer overflow (`i64::MAX` boundary), non-UTF-8 file paths, hard links (`nlink > 1` excluded), overlap precedence (all three tie-breakers) and choice-group exclusivity.
- Integration tests use disposable temp roots, fake clocks (`now` injected) and fake process tables (`ProcessTable` constructed from fixtures, plus optional `proc_root` fixture directory). Exercise every entry point with actions off (`/etc/dux/disable-actions` simulated via injected brake predicate), protected parent and nested child, changed approvals, missing provenance (`Unprovenanced`), busy and partial probes. Assert zero mutation for `list`, `validate`, `--explain` and rejected plans.
- Isolated Linux tests (on disposable VMs before shipping) race directory replacement, bind mounts, new descendants, competing cleanup and interrupted batches. Verify unrelated sentinel files survive. Use disposable VMs for real package and container operations. Never point destructive tests at host caches. Tests that run `apt-get` simulations on a build host use `-s` with `Debug::NoLocking=1` (read-only simulation, no package changes) and skip cleanly when `apt-get` is absent.
- Golden tests compare old and new suggestions, ratings, undo messages, existing JSON and all UI totals on identical fixtures. Document and approve every intentional difference. Test partial failure, cancellation, stale snapshots and disabled rules.
- Run `cargo fmt --check`, `cargo test` and `cargo clippy --all-targets -- -D warnings` on the implementation. Record pre-existing baseline failures separately (baseline recorded at session start: `snapshot::tests::save_load_and_history` failed due to hardcoded fixture timestamp `1795000100` crossing 30-day retention; fixed in this work; all other 171 tests passed). Final verified local gate after the 1.2–1.5 continuation (33/34 tasks checked): `cargo fmt --all -- --check` clean, `cargo clippy --offline --all-targets -- -D warnings` clean on both gnu and `x86_64-unknown-linux-musl` targets (0 warnings), `cargo test --offline -- --test-threads=2` after merging `v1.1.1` + UI-7 = **249 passed, 0 failed, 4 ignored** (253 total: 3 pre-existing ignored live tests plus 1 `#[ignore]`d, env-guarded 1M benchmark test; pre-merge continuation gate was 248 passed). Initial slice gate before expansion was 215 passed / 3 ignored.
- Performance gates on the same host and snapshot with at least one million paths (run on VPS2 or a dedicated benchmark VM, not production vps1):
  - Measure **15 warm runs** after 2 warm-up runs: report median and IQR (P75−P25); require IQR ≤ 5% of median (otherwise the sample set is too noisy and the benchmark is invalid, not a pass). Also measure 5 cold-cache runs on a disposable VM (only there may page caches be dropped between runs).
  - Budgets: median planning latency regression **≤10% relative AND ≤50 ms absolute** over the pre-change baseline on the legacy path, peak RSS regression **≤10% relative AND ≤16 MiB absolute**; for new `cleaners` planning itself, record absolute latency and RSS and budget ≤10% median regression after its own baseline is established. Exactly one shared `/proc` process observation per planning pass (assert call count via instrumented collector in test = 1 regardless of candidate count) and **zero extra full-disk walks** (new file providers enumerate only their target cache subdirectories).
  - Measure live revalidation latency separately from preview planning.
- Continuation qualification evidence (2026-12-22; full tables in `CLEANER_IMPLEMENTATION_PLAN.md` §8):
  - **Disposable KVM VMs** (dedicated guests with own RAM/ext4 virtual disks on vps1 hypervisor since VPS2 unreachable; host package/cache state untouched): Debian 12 bookworm, Fedora 43 (DNF5 5.2.17.0), openSUSE Leap 15.6 (Zypper 1.14.94) each ran the full unit test binary at **247 passed, 0 failed, 4 ignored** (`TEST_EXIT=0`) and **11/11** positive/near-match/negative/real-`flock`/open-fd busy read-only scenarios. `rpm -qa` hashes unchanged before/after on Fedora and openSUSE; `dpkg` and `/var/lib/apt/lists` hashes unchanged before/after read-only previews on Debian. Real package preview results on VMs: DNF obsolete `eligible` with 6 packages matching ground truth and 40,921,000-byte `estimated` size; DNF cache `.rpm` preview positive (2 files, 20 MiB) with ambiguous/report-only apply refused; Zypper archive-only `.rpm` preview positive (1 file, 20 MiB) with `solv/` hashes unchanged and verified `zypper clean` package-cache behavior; APT lists preview `eligible` on real indexes (5 files, 82,972,672 bytes) excluding `partial/`/`lock`.
  - **Arch Linux** disposable container with real `pacman-contrib` 1.13.1: exact `-d -k 2 -vv --nocolor` grammar verified; provider returned `eligible` 2 candidates (oldest 2 of 4 versions, 128 KiB exact), kept 1- and 2-version packages untouched, `apply --yes` refused exit 1 and cache hashes unchanged.
  - **Live Docker daemon API** on host (read-only `docker system df`): `docker-runtime-preview` reported `eligible` 11 reclaimable items / 6,211,000,000 bytes (`estimated`), `buildkit-runtime-preview` `blocked/retained` at 0 B — matching raw daemon output. Host smoke: 17/17 checks passed across all 35 `--explain` IDs, summary field set, clap conflicts, preview-only and refusals, with host package/apt/cargo cache hashes unchanged.
  - **1M benchmark gate status (T34 NOT complete)**: ran twice inside dedicated KVM guests (1,000,000 real `.crate` files; 2 warm-ups + 15 warm runs, separate live revalidation, 5 guest cache-dropped cold runs each). Warm IQR was **9.11%** (run 1) and **40.59%** (run 2, pinned 8 GiB guest) — both **fail** the ≤5% C11 stability bound, so both sample sets are **invalid, not passes**. Live revalidation measured 5.44–6.04 ms per 64-file batch and 459–919 ms per 6,400-file revalidation; new cleaner peak RSS ~275 MiB. Benchmark harness (`cleaners::bench::bench_1m_paths_on_disposable_vm`) is ready for rerun on an uncontended benchmark host (VPS2) before T34 can be checked.
- Release in shadow mode, then manual opt-in, then reviewed defaults. Block promotion on any protected mutation, unexplained parity difference, inherited auto approval, broken `dux.analyze/1`/`/api/v1/fixes` contract or missed budget. Document results, distro support, CLI examples, recovery limits and changes in README, integration guide and changelog before promotion.
- Roll back by disabling new providers and local loading, invalidating pending plans and restoring reviewed legacy providers with activity checks intact. Keep legacy providers compiled until the last migration has completed one full release cycle of parity (budget this binary-size/code cost explicitly; do not delete legacy code in 1.3). Keep automatic actions disabled if provenance cannot be verified. Test downgrade with existing configuration. Deleted data requires the documented application recovery procedure.

## C12 Scope and provenance

Use independent Rust implementations and original definitions. Reference [BleachBit cleaner detection](https://github.com/bleachbit/bleachbit/blob/master/bleachbit/Cleaner.py), [action providers](https://github.com/bleachbit/bleachbit/blob/master/bleachbit/Action.py) and [APT options](https://github.com/bleachbit/bleachbit/blob/master/cleaners/apt.xml) for behavior concepts only. Do not port or mechanically translate BleachBit XML rule trees, regexes or Python expressions: define detection from Linux/server semantics and verify with our own fixtures. Record authorship and source references in review. Do not import GPL code or XML into the current [Dux license](../LICENSE) (PolyForm Noncommercial 1.0.0, itself non-OSI/noncommercial — compatibility reviewed separately if ever changed) without a separate licensing review.

Excluded from this roadmap are browser history, cookies, passwords, session removal, privacy wiping, file shredding, free-space filling, SQLite vacuum or modification, forced process termination and unrestricted extension-based recursion. Keep existing narrowly approved leftover rules. These exclusions are regression-test requirements (e.g., validator and provider unit tests assert cache rules never match browser profile paths such as `~/.config/chromium`/`mozilla`, cookie databases or `*.sqlite` files, and never emit `shred` or database vacuum commands).

### Task IDs

All checklist tasks carry unique stable IDs `T01`–`T34` in [TODO.md](../TODO.md), separate from section IDs `C01`–`C12`. Link anchors use GitHub slugs without punctuation (commas removed).
