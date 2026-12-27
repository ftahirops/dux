# dux: disk-full alerts that say where, who and what to do

dux watches every disk on a Linux server, alerts you when one is filling, and
tells you which folder grew, which process or service is writing it, and the
cleanup that frees the space, rated SAFE, CAUTION or RISKY.

```
dux                 terminal UI: Disk usage, Disk map, Activity, Usage by group, Cleanup, History
dux setup           guided setup: alerts (with a test), thresholds, never-touch, automatic cleanup
dux doctor /        health report: usage, top folders, known space users, what dux fix frees
dux where /var      where the space is under any folder, and what grew
dux biggest         biggest files and folders (-n 30, --files, --folders, -l)
dux logs            every log by owner, size, growth and writer
dux docker          Docker and Podman: stacks, images, containers, volumes, inside a container
dux projects        projects and apps: source, build output, caches, git
dux fix             every cleanup suggestion, rated; pick and apply (--dry-run, --details)
dux cleaners        cleaner registry: list, validate, apply (preview-first, typed local rules)
dux fix --explain   read-only cleaner explanation by ID (with --details, --offset, --limit, --json)
dux leaks           deleted files still held open: space you cannot see
dux dupes [PATH]    duplicate files (and Docker images under several tags); pick copies to remove
dux undo            the quarantine: list, restore (dux undo ID) or purge what dux removed
dux io              live disk I/O: who writes and reads which files
dux analyze --json  one versioned document (dux.analyze/1) for platforms and scripts
dux web             read-only web dashboard, JSON API and Prometheus metrics
dux sentinel        the watcher (installed as the dux-sentinel service)
dux auto            automatic cleanup: what is approved, announced and watched
dux actions off     emergency brake: dux refuses every change until `dux actions on`
dux never-touch     paths dux must never change: add, remove, list
```

Reports are short by default; switches show more. Every walk shows live
progress. Nothing changes on disk unless you ask (`--fix`, `dux fix`, the
Cleanup view) or approve automatic cleanup. Every read command takes `--json`.
Reports read the sentinel's last snapshot when it is under 75 minutes old;
`--fresh` walks the disk now.

`dux --version` shows the exact release and commit (for example
`dux 1.4.0 (<commit>)`).

> **Release 1.4.0**, built to the approved specification
> [docs/SPEC.md](docs/SPEC.md) and cleaner development spec
> [docs/CLEANER_SPEC.md](docs/CLEANER_SPEC.md). This release ships for x86_64 and arm64
> (`.deb`, `.rpm`, static musl binary). Platforms that embed dux: see
> [docs/INTEGRATION.md](docs/INTEGRATION.md).

## What is new in 1.4

- **Undo:** CAUTION and RISKY deletes, duplicates and files you pick by hand
  are moved to a quarantine on the same disk for 7 days (`[quarantine] days`).
  `dux undo` lists it, `dux undo ID` restores (never over an existing path),
  `dux undo --purge ID|--all|--older-than DAYS` deletes for good; History `u`
  restores. SAFE items (caches, rotated logs, the journal) are deleted at once.
  On a disk at 95 %+ dux warns that quarantine frees nothing until purged and
  offers delete-now (`--no-quarantine`, or `p`/`P` in a confirmation).
- **Log rotation check:** `dux logs` reports big or growing logs no logrotate
  rule covers, rules that fail `logrotate -d`, and rules without compress or a
  size limit. dux can write a checked rule (`/etc/logrotate.d/dux-NAME`, shown
  in full first); `dux logs --remove-rule NAME` removes it.
- **Compress rotated logs:** uncompressed rotated logs become `.gz` (SAFE),
  from `dux fix`, Cleanup or `z` in the Logs view; also an automatic cleanup
  action you approve separately (`compress_logs`).
- **Duplicate files:** `dux dupes [PATH]` and Usage by group `f`: same-content
  files of 1 MiB+, Docker volumes and container layers included (always
  kept), and Docker images under several tags. You pick the copies to remove
  (RISKY, quarantined); the copy that stays is read again first, so the last
  copy is never removed.
- **Storage checks:** every tmpfs, ZFS pools, btrfs device errors, hardware
  RAID (storcli, perccli, ssacli), LVM thin pools and user/group/project quotas
  are alerted when those tools are installed; `dux doctor` and `dux where`
  name snapshots and reserved blocks behind a df/du gap; a full network share's
  alert names its biggest folders. Report-only: dux never deletes snapshots.
- **More cleaners (50 built-in):** Kubernetes nodes (`crictl rmi --prune`, dead
  pods' logs, orphaned emptyDir), APT autoremove, paccache, zypper, DNF
  obsolete, yum, unused Flatpak runtimes, old RPM kernels (running kernel
  kept), browser and VS Code/Cursor/JetBrains caches, `git gc` for bloated
  repos, and RISKY database actions: MySQL binlog purge (7 days, never the
  current log) and dropping an inactive PostgreSQL replication slot by name.
- **Old files:** `dux biggest --older-than 90d` (d/w/m/y); Disk usage `o` shows
  only what has not changed for 30, 90 or 365 days.
- **arm64:** packages and a static binary for 64-bit ARM.

## What is new in 1.3

**1.3.1** (fixes):
- `dux web --token` (or `DUX_WEB_TOKEN`) never prints the token or copies it
  to a file; only a random token is kept in `/run/dux/web-token` (0600).
- After a journal vacuum the UI shows the new size at once and measures it
  again in the background.
- Projects follow removals: cleaned build output comes off the project's
  size; a removed project leaves the list.
- Docker image picks are kept when a confirmation is cancelled.
- Never-touch checks every file of a cleaner batch, not just their folder.

**1.3.0:**
- **Disk map** (view 2): the disk as WinDirStat-style blocks; click a block
  to open it, see what it holds underneath.
- **Multi-select and bulk actions** on Disk usage, Disk map, Logs, Docker and
  Projects; delete picked files and folders (typed `delete`, checked again).
- **No waiting for scans:** numbers update at once after an action; only the
  changed folder is rescanned, in the background.
- **Projects that make sense:** a git repository is one project; fixtures and
  vendored code never count; projects grouped by folder.

## What is new in 1.2.3

- **Redesigned terminal UI:** dark on any terminal, every section in its own
  titled box, aligned columns, disk gauges and scan age in a header, layouts
  for wide, medium and narrow terminals. Usage by group is a grid of cards.
- **Free space now:** when a disk is 90 % full a banner shows what SAFE
  cleanups free; `F` opens Cleanup with them picked (applying still asks).
- **Safer cleanup:** a confirmed run does only what the preview showed;
  every change is audited before and after; cleaner scans never cross mounts;
  secrets and infrastructure files are never cleaner targets.
- **Sturdier sentinel:** clock steps never stop checks, slow probes run off
  the main loop, alerts survive restarts without repeats, journal alert
  floods are capped, email works inside the service sandbox.

## What is new in 1.2

- **Cleaner registry with built-in previews and manual rules** (35 in 1.2, 50 in 1.4), all
  `auto = false` and never auto-applied. Built-in TOML definitions are compiled
  into the binary and parsed by the same strict validator used for local files:
  unknown keys rejected at every level, closed enum domains, numeric and array
  limits, relative path rules (no `..`, globs, backslashes or absolute paths),
  `auto = true` rejected.
- **Preview and explain before anything changes:** `dux cleaners list`,
  `dux cleaners validate`, `dux fix --explain ID` (read-only; rejects apply
  flags with exit 2; bounded file details with `--offset`/`--limit` 1–1000 and
  `path_hex` for non-UTF-8 names) and `dux cleaners apply ID` preview mode.
  Plans use **mtime-only age** (never `atime`, safe on `noatime`/`relatime`),
  single-link files only (`nlink == 1`), `(dev, ino)` and overlap deduplication
  with deterministic precedence, newest-N series retention before age/size
  filters, and checked byte sums that fail closed on overflow.
- **Guarded execution with typed local rules:** built-ins apply with `--yes` or
  `--confirm <exact target>`; local (`local.`) rules never accept `--yes` or
  bulk flags and require exact target-path typed confirmation (`--confirm` or
  interactive `--interactive` on a TTY). Before mutating, a fresh snapshot must
  match the preview's SHA-256 policy fingerprint and revision (editing or
  deleting a rule revokes pending selections). Execution re-checks `/proc` and
  locks every ≤64 files and verifies `(dev, ino, mtime, size, nlink)` per file,
  serializes competing runs with an in-process mutex plus an `flock` on
  `/run/lock/dux-cleaner.lock` (never unlinked), and logs `cleaner_apply` audit
  records (including refusals/revocations) without file paths or contents.
  `cleanup::audit` now writes each line in one atomic `write_all` call.
- **Provenance-bound automatic cleanup:** every cleanup `Item` carries an
  explicit `Provenance` and `auto::kind_of` requires both matching provenance
  and matching action shape. Catalog, manual, package and cleaner items are
  `Unprovenanced`, so copied/forged action strings can never inherit automatic
  cleanup approvals. `Provenance::ProjectBuildOutput` 24-hour notice and all
  legacy approvals are unchanged.
- **Package previews grounded in real distro tools:** APT autoclean manual
  native apply (`apt-get -o Debug::NoLocking=0 -y autoclean` after fresh
  simulation parity) and APT autoremove report-only (refuses Essential,
  `Priority: required`, protected and all kernel packages). Pacman uses exact
  `paccache -d -k 2 -vv --nocolor` grammar with footer-count verification and
  keeps ≥2 versions per package. DNF package-cache preview measures `.rpm`
  files directly (`dnf clean` has no dry-run) and DNF obsolete preview runs
  `dnf -q --cacheonly list --obsoletes` (`LC_ALL=C`, never refreshes metadata on
  preview; refuses core and kernel RPMs). Zypper preview is strictly archive-only
  inside `/var/cache/zypp/packages`; APT lists preview explains offline impact
  and `apt-get update` recovery. All of these stay report-only except autoclean.
- **Server and ecosystem coverage:** Cargo/npm/pip plus Yarn, pnpm store
  (report-only), Bun, Next.js SWC user cache (project `.next/cache` untouched),
  Poetry (virtualenvs excluded), uv, Conda archives, Cargo sources (report-only),
  Go build cache preview, Gradle (daemon/lock checks), Maven (preserves locally
  installed artifacts, CAUTION), Composer (no VCS clones), CI workspaces (job
  lease, 7-day idle and credential preservation), Nginx/Apache configured proxy
  caches (never web content), Docker/Podman/BuildKit/containerd runtime API
  summaries (internal stores never traversed), Terraform/Ansible/Pulumi caches
  (state/secrets/inventories preserved; A6.26 Pulumi warning separate), and
  Hugging Face unreferenced blobs and stale `.incomplete` downloads (snapshot
  symlink references retained; open transfers block).
- **Administrator rules and rollback switches:** local TOML rules in
  `/etc/dux/cleaners.d/*.toml` load with dirfd-relative `openat(O_NOFOLLOW)`
  root-owned trust checks and **all-or-nothing set rejection**. `[cleaners]` in
  `dux.toml` adds `roots`, `enabled` (rollback switch) and `migrate` (reviewed
  opt-in switch — only `builtin.cargo-downloads` reviewed so far; it replaces
  the legacy rule via selective file actions and never emits both).
- **Integrations and TUI:** read-only token-protected `GET /api/v1/cleaners`
  (`dux.cleaners/1` summary rows with exact 13 normative fields — no file
  paths, target paths, usernames or process arguments, cached up to 30 s),
  bounded-label Prometheus gauges on `/metrics`, a read-only TUI cleaner
  explanation sub-view (`e` in Cleanup), OpenAPI entry for `/api/v1/cleaners`,
  and expanded `fix --explain` fields (`fingerprint`, `observed_at`, `coverage`).
- **Legacy safety fixes:** legacy CI suggestions no longer include `/_work/_temp`
  (a contradictory OR clause re-included it) and skip folders holding job lease
  locks or credential files; `command_scope` skips `-o` option values for apt;
  fixed `gpg-pubkey.(none)` in RPM size parsing (missing size evidence now fails
  closed instead of reporting 0 bytes); fixed pre-existing `snapshot` test time
  bomb. Legacy `dux fix`, UI totals, `dux.analyze/1` and `/api/v1/fixes` are
  protected by golden tests.
- **UI-7 and 1.1.1 included in this release line:** Usage by group opens on an
  Overview (`o d p s l` group letters, folded rows, "+N small" aggregation),
  letter-only keys everywhere (no F-keys), and tmpfs memory alerts with top
  entries and open-file holders (from 1.1.1).
- **Qualification status:** merged build passes `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings` (gnu and musl) and **249 passed, 0
  failed, 4 ignored** in `cargo test`. Unit suites also passed inside disposable
  Fedora 43, openSUSE 15.6 and Debian 12 KVM VMs, alongside live Arch `paccache`
  and live Docker daemon checks and end-to-end `.deb` apply tests. The 1M-path
  performance harness is included, but its 15-warm-run IQR ≤5% stability gate
  failed on this shared hypervisor (roadmap item T34 intentionally left open
  pending rerun on an uncontended benchmark host — details in
  [docs/CLEANER_IMPLEMENTATION_PLAN.md](docs/CLEANER_IMPLEMENTATION_PLAN.md) §8.3).

## What is new in 1.1

- **Faster alerts:** free space is sampled every 2 seconds; a disk that would
  be full within 10 minutes is judged at once (a test fill alerted within 1
  second), and a level reached and left between checks is alerted as a spike.
- **The journal is watched** for "No space left on device", quota and
  filesystem errors, each named by its service.
- **Who wrote it, even after it exited:** writers per service are remembered
  for 10 minutes; deleted files still held open are named in alerts.
- **Rescan where it grows:** while a disk grows fast, the folder being written
  is walked on its own and patched into the snapshot; 1 GiB of growth since
  the last full walk alerts with the folder and the writer.
- **Reports in seconds:** `doctor`, `fix`, `biggest`, `logs`, `projects`,
  `analyze`, the UI and `dux web` read the sentinel's snapshot instead of
  walking (`dux fix` 58 s -> 7 s on 3.6 M files). Each says how old its data
  is; `--fresh` walks now; vanished targets are dropped before they are shown.
- **`dux analyze --json`:** one versioned document for platforms; `--json` now
  also works for `where`, `doctor`, `actions`, `auto` and `never-touch list`.
- **Lighter:** less memory for the folder tree; the sentinel no longer reads
  every process's open files while a disk grows.
- **Fixed:** the sentinel's sandbox hid `/tmp`, `/var/tmp` and
  `/usr/lib/modules` from its walks.
- **1.1.1:** `/dev/shm`, `/run` and other tmpfs are named as memory in
  alerts ("/dev/shm (shared memory, tmpfs in RAM) is 97% full"), with the 5
  biggest entries and the processes holding deleted files there.

## What is new in 1.0

- **Instant start:** `dux` opens at once from the last scan (marked read-only
  with its age) while a fresh scan runs; disk usage, Activity, Docker and
  History work straight away.
- **Live progress** on every command that walks the disk (`doctor`,
  `biggest`, `logs`, `projects`, `fix`, `docker`, `auto`).
- **A clear doctor:** a usage bar, the 5 biggest folders, the 10 biggest known
  space users, and for each one what `dux fix` can free there. Inodes, deleted
  files still open, and writers appear only when there is a problem.
- **One Cleanup list** shared by the UI, the web dashboard, `dux fix`,
  `dux doctor` and `/api/v1/fixes`, grouped by category (tool caches, project
  build output, logs, leftover files, Docker...).
- **Every suggestion is checked:** `dux fix --dry-run` runs all safety checks
  and the tool's own dry run where it has one (`go clean -n`), and says what
  would run or be refused, with the size counted like `du`. Advice printed by
  `doctor`, alerts and `where` only names commands that do what they say.
- **Short fix list:** one line per fix; `--details` adds why and undo for each
  item, plus items under 1 MiB.
- **Safer detection:** generic build names (`dist`, `build`, `bin`, `out`...)
  count only next to their project file and only when git does not track
  them; home folders, tool caches and app folders in a home (`~/.opencode`...)
  are never projects; old Playwright/Puppeteer browser builds are offered, the
  newest kept.
- **Docker:** unused images are judged by when they arrived on this host;
  only anonymous volumes 30+ days old are offered; images and volumes are
  grouped in use / unused.
- **Full warnings:** RISKY items (such as a `.pulumi` state folder) print the
  full warning and need a typed confirmation; removing the package warns
  first.

## Install

```
curl -fsSL https://github.com/ftahirops/dux/releases/latest/download/install.sh | sudo sh
```

The script picks the package for your system and CPU (x86_64 or arm64),
checks its SHA-256 against the release's `SHA256SUMS`, and installs it:

| System | Package |
| --- | --- |
| Ubuntu 24.04+, Debian 12+ | `.deb` |
| RHEL, Rocky, Alma 9+, Fedora | `.rpm` |
| anything else (older releases, other distros, any libc) | static binary in `/usr/local/bin` |

Packages need nothing beyond the base system; `curl` is recommended for
network alerts. Install, upgrade, downgrade and remove all work; `apt purge`
(or `rpm -e`) leaves nothing in `/etc/dux` or `/var/lib/dux`.

## Set up

```
sudo dux setup
```

It asks for alert channels and sends a test, then thresholds, never-touch
folders and automatic cleanup. It writes `/etc/dux/dux.toml` (mode 600).
Re-run it any time: every answer defaults to the current value.

Or edit `/etc/dux/dux.toml` yourself (Ansible and the like): every setting is
documented in `/usr/share/dux/dux.toml.example` (`dux setup --print-example`).
Changes apply within seconds, with no restart. A mistake is reported in the
system log with its line and reason, and dux keeps the last good settings. An
old `/etc/dux/notify.conf` is still read; `dux.toml` wins.

The `[cleaners]` section controls the cleaner registry:

| Key | Default | Meaning |
| --- | --- | --- |
| `roots` (`DUX_CLEANER_ROOTS`) | `[]` | Approved exact cache roots for `local.` rules, `"id=/absolute/path"` strings (parsed as TOML strings, never comma-split); must exist, be symlink-free, root-owned and not group/world writable |
| `enabled` (`DUX_CLEANERS_ENABLED`) | `true` | Master switch for new cleaner planning, local execution and migrations; `false` rolls back immediately to legacy rules (`disabled`/`policy_denied` rows, zero `/proc` observations) |
| `migrate` (`DUX_CLEANER_MIGRATE`) | `[]` | Reviewed legacy IDs to migrate into legacy `dux fix` (`builtin.cargo-downloads` only on reviewed allowlist; ignored for anything else; never emits old and new together) |

## Alerts

The sentinel checks each disk every minute, and every 5 seconds once a disk is
past its warning level (85 % by default; critical at 95 %; inodes too). It
alerts:

- when a disk crosses a level,
- when it is clearly worse (5 more points, at most hourly),
- when it recovers, everywhere the alert went.

There are no reminders unless you set them. Channels: system log, ntfy, Slack,
a webhook (JSON) and email (TLS). At 97 % a broadcast to every logged-in
terminal (`wall`) can be turned on. Alerts include where the space is, what
grew and who writes it. Health checks cover filesystem errors, RAID, disk
latency and SMART.

## Cleanup

`dux fix`, `--fix` on any report, and view 4 of the UI list what can be
cleaned:

| Rating | Meaning | Examples |
| --- | --- | --- |
| SAFE | nothing of value is lost | journal over 1 GiB, rotated logs (newest 3 kept), package caches, old crash dumps, Docker build cache |
| CAUTION | recoverable | big active logs emptied in place (last 10 MiB kept aside), unused images, idle projects' build output |
| RISKY | can lose data; needs a typed confirmation | unused volumes, stopped containers, a biggest file |

Check before changing anything:

```
sudo dux fix --dry-run         # every check runs, nothing changes
dux fix --details              # why and undo for each item
dux fix --level 2              # only journal and logs
dux fix --stale-days 30        # only projects idle 30+ days
```

Security, database, mail and kernel logs are protected. dux never touches a
never-touch path, never crosses into another filesystem, and never follows a
symlink while deleting.

### Cleaner registry, explanations and local rules (preview-first)

```
dux cleaners list [--all] [--json]                 # grouped color output; --all also shows missing-tool/cache rules; JSON unchanged
dux cleaners validate [--json]                    # strict schema and trust checks, non-zero on error
dux fix --explain builtin.cargo-downloads [--details] [--offset N] [--limit M] [--json]
dux cleaners apply ID                             # preview only; never mutates
dux cleaners apply builtin.cargo-downloads --yes  # built-ins only: fresh /proc + lock + identity checks
dux cleaners apply local.app-cache --confirm "/var/cache/myapp/sub"   # local: typed exact target path
```

All new cleaner rules have `auto = false` and `auto_eligible = false` and are
never picked up by automatic cleanup. Local administrator rules live in
`/etc/dux/cleaners.d/*.toml` (root-owned, non-group/world-writable; any trust
or schema error rejects the whole local set closed). Their cache roots come
from `[cleaners] roots = ["id=/abs/path"]` in `dux.toml` and must be root-owned
non-writable directories. Local rules never run with `--yes` or bulk flags:
they require the exact target path typed via `--confirm` or `--interactive`
on a terminal, a fresh definition fingerprint match and fresh `/proc` and
lock probes. Set `[cleaners] enabled = false` to roll back to legacy rules
immediately, or `[cleaners] migrate = ["builtin.cargo-downloads"]` to opt that
single reviewed rule into legacy `dux fix` (it replaces, never duplicates, the
legacy cargo download rule). Report-only package/container previews (APT
autoremove, Pacman, DNF obsolete/archives, Zypper archives, APT lists,
container runtime summaries) never execute commands and print operator hints.

Disambiguate multi-instance IDs (several users' caches) with `--owner-uid U`
and/or `--path P`. `cleaners apply` exits `1` on report-only rules with
`--yes`, on local rules with `--yes`, on typed-path mismatch and on a changed
rule fingerprint; on success it prints completed/failed/skipped counts.

Built-in definitions (every one `auto = false`; summary rows expose the exact
13 `dux.cleaners/1` fields including `status`, `reason` and `auto_eligible`):

| Built-in ID | Scope / target | Rating · execution mode |
| --- | --- | --- |
| `builtin.cargo-downloads` | `~/.cargo/registry/cache` `.crate` files | SAFE · manual files |
| `builtin.npm-cache` | `~/.npm/_cacache` content blobs (30d+) | SAFE · manual files |
| `builtin.pip-cache` | `~/.cache/pip` files (30d+) | SAFE · manual files |
| `builtin.apt-autoclean` | APT obsolete package archives (`apt-get` simulation) | SAFE · manual native |
| `builtin.apt-autoremove-preview` | APT `autoremove --purge` packages (simulated, screened; exact set re-checked) | CAUTION · manual native |
| `builtin.pacman-cache-preview` | Pacman cache (`paccache -r -k 2`, keeps ≥2 versions) | CAUTION · manual native |
| `builtin.yarn-cache` | `~/.cache/yarn` files (30d+; project `.yarn/cache` never targeted) | CAUTION · manual files |
| `builtin.pnpm-store` | `~/.local/share/pnpm/store` unlinked files (reported) | CAUTION · report-only |
| `builtin.bun-cache` | `~/.bun/install/cache` files (30d+) | CAUTION · manual files |
| `builtin.nextjs-cache` | `~/.cache/next-swc` SWC cache (project `.next/cache` never targeted) | CAUTION · manual files |
| `builtin.poetry-cache` | `~/.cache/pypoetry` files (virtualenvs excluded) | CAUTION · manual files |
| `builtin.uv-cache` | `~/.cache/uv` unlinked files (14d+) | CAUTION · manual files |
| `builtin.conda-cache` | `~/.conda/pkgs` `.conda`/`.tar.bz2` archives only | CAUTION · manual files |
| `builtin.cargo-sources` | `~/.cargo/registry/src` unpacked sources (reported) | CAUTION · report-only |
| `builtin.go-build-cache` | `~/.cache/go-build` (`go clean -n -cache` checked preview) | CAUTION · report-only |
| `builtin.gradle-cache` | `~/.gradle/caches` (daemon/lock files checked) | CAUTION · manual files |
| `builtin.maven-cache` | `~/.m2/repository` (local `mvn install` artifacts kept, CAUTION) | CAUTION · manual files |
| `builtin.dnf-cache-preview` | Cached `*.rpm` in `/var/cache/libdnf5` & `/var/cache/dnf` (≥16 MiB) | SAFE · report-only |
| `builtin.dnf-obsolete-preview` | Installed obsoleted RPMs (`dnf remove` of the exact previewed set, `rpm -e --test` first; core/kernel refused) | CAUTION · manual native |
| `builtin.zypper-cache-preview` | `zypper clean --all` (packages and metadata under `/var/cache/zypp`) | CAUTION · manual native |
| `builtin.apt-lists-preview` | `/var/lib/apt/lists` indexes (offline impact explained) | CAUTION · report-only |
| `builtin.composer-cache` | `~/.cache/composer` (VCS/git clone dirs excluded) | SAFE · manual files |
| `builtin.ci-github-actions` | Registered GHA `_work/<job>` (7d idle, credentials/.git/artifacts kept) | CAUTION · manual files |
| `builtin.ci-gitlab-runner` | GitLab `builds/<token>/<n>/.../<proj>` (7d idle, credentials kept) | CAUTION · manual files |
| `builtin.ci-jenkins` | Jenkins `workspace/<job>` (7d idle, credentials kept, no `@tmp`) | CAUTION · manual files |
| `builtin.nginx-proxy-cache` | Only `proxy_cache_path` roots in nginx config (never web roots) | CAUTION · manual files |
| `builtin.apache-proxy-cache` | Only `CacheRoot` roots in Apache config (never DocumentRoot) | CAUTION · manual files |
| `builtin.docker-runtime-preview` | Docker daemon `system df` summary (Images + Build Cache) | CAUTION · report-only |
| `builtin.podman-runtime-preview` | Podman `system df` summary (images/build cache) | CAUTION · report-only |
| `builtin.buildkit-runtime-preview` | BuildKit cache via `system df` Build Cache row | CAUTION · report-only |
| `builtin.containerd-runtime-preview` | Unreferenced CRI images, `crictl rmi --prune` (running, stopped and pinned images kept) | CAUTION · manual native |
| `builtin.terraform-cache` | `~/.terraform.d/plugin-cache` (state/tfvars/secrets guarded) | CAUTION · report-only |
| `builtin.ansible-cache` | `~/.ansible/tmp` only (inventories/vault/collections untouched) | CAUTION · manual files |
| `builtin.pulumi-plugins` | `~/.pulumi/plugins` only (`stacks` state never touched) | CAUTION · manual files |
| `builtin.huggingface-cache` | HF hub `blobs/`: unreferenced blobs + stale `.incomplete` (snapshot refs kept) | CAUTION · manual files |
| `builtin.yum-clean` | `yum clean all` (hosts with yum and no dnf) | SAFE · manual native |
| `builtin.flatpak-unused` | `flatpak uninstall --system --unused` | CAUTION · manual native |
| `builtin.rpm-old-kernels` | Old RPM kernels beyond `installonly_limit` (≥2); running kernel refused | CAUTION · manual native |
| `builtin.kubelet-dead-pod-logs` | `/var/log/pods` logs of pods `crictl pods` no longer lists | SAFE · manual files |
| `builtin.kubelet-orphan-emptydir` | emptyDir volumes of deleted pods | CAUTION · manual files |
| `builtin.chrome-cache` / `builtin.chromium-cache` | `~/.cache/google-chrome`, `~/.cache/chromium` | SAFE · manual files |
| `builtin.firefox-cache` | `~/.cache/mozilla/firefox/*/cache2` only (profiles in `~/.mozilla` never) | SAFE · manual files |
| `builtin.vscode-server-cache` | VS Code Server VSIX cache and logs | SAFE · manual files |
| `builtin.vscode-server-old` / `builtin.cursor-server-old` | Old server versions (newest kept) | CAUTION · manual files |
| `builtin.jetbrains-cache` | `~/.cache/JetBrains` | CAUTION · manual files |
| `builtin.mysql-binlogs` | `PURGE BINARY LOGS` older than 7 days (current log kept; refused with lagging replicas) | RISKY · typed confirmation |
| `builtin.pg-inactive-slot` | Drop an inactive PostgreSQL replication slot holding WAL | RISKY · typed slot name |
| `builtin.pg-wal-report` | PostgreSQL WAL size, inactive slots, archiver failures | report-only |

"manual files" built-ins apply through `dux cleaners apply ID --yes` (or
`--confirm <exact target path>`; typed confirmation is recommended for CAUTION
rules such as CI, proxy and Maven caches; RISKY rules refuse `--yes` and need `--confirm <text>`
or `--interactive`); "manual native" runs only its fixed native tool
command after fresh simulation parity; **report-only** rules never execute from
dux and instead print exact review data and operator command hints.

Local rule example — approved root in `/etc/dux/dux.toml` (root-owned, mode
0755 or stricter):

```toml
[cleaners]
roots = ["app-cache=/var/cache/myapp"]
```

Rule `/etc/dux/cleaners.d/10-app-cache.toml` (root-owned regular file, mode
0644 or stricter, ≤64 KiB; parent directories root-owned and not group/world
writable; at most 128 `*.toml` files):

```toml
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
```

A target must be a subdirectory inside the approved root; the whole local set
is rejected if any rule fails trust, schema, root or ID checks (built-ins keep
working, `cleaners validate` exits `1` with every file/field error, and summary
lists show `invalid`/`invalid_rule`). Local rules must use `category =
"tool_caches"`, `provider = "aged_cache_files"`, `safety` `"caution"` or
`"risky"` (never `"safe"`), `auto` omitted or `false`, and `approved_cache`
scope. Selection is strictly regular single-link files by mtime age inside that
exact subdirectory (plus size and activity probes). Apply with:

```
dux cleaners apply local.app-cache                          # preview
dux cleaners apply local.app-cache --confirm /var/cache/myapp/cache
```

### Cleaner status, reason and JSON contract (`dux.cleaners/1`)

Summary rows (`cleaners list --json`, `fix --explain` base fields,
`GET /api/v1/cleaners` items) carry exactly: `id`, `revision`, `origin`,
`owner_uid` (numeric UID, never username), `status`, `reason`, `safety`,
`eligible_bytes`, `blocked_bytes`, `eligible_files`, `blocked_files`,
`estimate` (`allocated`, `estimated` or `unknown`), `auto_eligible` (`false`).
`reason` is `null` iff `status` is `eligible`, and otherwise from the 11 reason
codes (`busy`, `lock_held`, `visibility_unknown`, `protected`, `retained`,
`missing_tool`, `missing_marker`, `scope_changed`, `conflict`, `policy_denied`,
`invalid_rule`) paired only with allowed statuses per spec C10.

### Automatic cleanup

Automatic cleanup is off by default and never turned on by an install or
upgrade.
Every automatic action must carry the matching built-in provenance AND action
shape (`auto::kind_of` checks both), so catalog, local or new cleaner items
cannot inherit an existing automatic approval even if their command text
looks identical. New cleaner and local rules are never in `auto`. If you turn it on, you approve:

- the folders it may touch,
- each action: journal, rotated logs, big active logs, project build output,
  unused Docker images, unused Docker volumes,
- the start level (90 % by default) and an optional stop level.

It runs only on a disk past its start level, does the safest actions first,
and alerts what it did and how much it freed. Project build output is
announced 24 hours before deletion: `dux auto keep PATH` keeps it. Logs it
emptied stay watched; if one grows back fast, dux alerts and names the writer.

## Terminal UI

`dux` opens six views, instantly from the last scan while a new one runs in
the background (nothing ever waits for a scan):

1. **Disk usage**: folder browser, biggest first, with a disk selector (`d`);
   `o` shows only what has not changed for 30, 90 or 365 days.
2. **Disk map**: the same folder as a block map (WinDirStat style): each
   block's area is its share; click or Enter opens it, Esc goes up; what the
   selected block holds is listed underneath.
3. **Activity**: disk I/O now and who writes (`f` freezes it).
4. **Usage by group**: an Overview of every group's size and what is biggest
   in it, then each group in detail: `o` Overview, `d` Docker, `p` Projects,
   `s` Services, `l` Logs, `f` Duplicates. A git repository is one project;
   projects are grouped by folder. In Logs, `z` compresses picked rotated logs.
5. **Cleanup**: everything cleanable, folded by category (Enter opens one,
   Space picks, `A` applies after a confirmation that shows every warning).
   Press `e` for read-only cleaner explanations (Esc back; never applies).
6. **History**: every action dux took; `u` restores one that is in quarantine.

Multi-select works on Disk usage, Disk map, Logs, Docker and Projects: Space
picks, `a` picks all, `c` clears, then one key acts on all picked (`x` deletes
picked files and folders after typing `delete`; Logs `r` picks every rotated
log; `A` cleans or removes picked). Every bulk action lists what it will do
and asks first.

Keys are letters and numbers only, never F-keys (terminals and tmux take
many of those): `1`-`6` views, `?` help, `R` rescan (the only rescan key),
`q` quit, `Esc` back, `n` never-touch on and off wherever a path is shown,
`F` Free space now when a disk is 90 % full. Logs: `x` removes rotated logs.
The screen is dark on any terminal (`NO_COLOR` gives monochrome); below
60x15 it asks for a bigger terminal. The key bar at the bottom
lists the keys of each screen and is clickable. Mouse works, and lists turn
pages. In Docker → Images, bulk actions sit right above the list: `u` removes
all unused images (one confirmation), `Space` picks/unpicks an image, `a` picks
all unused, `c` clears picks and `A` applies picked images (in-use images are
never removed).

## Web dashboard, API and metrics

```
dux web --listen 127.0.0.1:8099        # prints the URL with its access token
dux web --listen 127.0.0.1:8099 --token "$TOKEN"   # your token; never printed or stored
```

- **Dashboard:** the main views, read-only, refreshed every 5 minutes.
- **API:** `/api/v1/disks`, `folders`, `biggest`, `logs`, `docker`,
  `projects`, `fixes`, `cleaners` (summary only), `activity`, `history`, `history/folders` and `health`.
  Each returns the same JSON as the matching CLI `--json`; see
  `/usr/share/doc/dux/openapi.yaml`.
- **Metrics:** `/metrics` in Prometheus format: per-mount size, used, free,
  inodes and growth, active alerts, sentinel health, folder sizes and growth,
  plus `dux_cleaner_plans`, `dux_cleaner_eligible_bytes` and
  `dux_cleaner_blocked_files` gauges labeled **only** by bounded `category` and
  `reason` values (never rule IDs, paths or usernames).
- **Cleaner API:** `/api/v1/cleaners` works independently of the walk snapshot
  and returns summary rows only (`dux.cleaners/1`), cached up to 30 seconds so
  dashboard polls never spawn repeated package simulations. Like all `/api/v1`
  routes, `/api/v1/fixes` and `/api/v1/cleaners` stay read-only — there are no
  write endpoints.
- **Access:** every request needs the token, as `X-Dux-Token` or
  `Authorization: Bearer`.

## Platforms

Linux on x86_64 and arm64 (aarch64). Tested on ext4, xfs, btrfs, vfat, tmpfs,
overlayfs, NFS and bind mounts. A dead network mount never hangs dux. The
sentinel runs at the lowest CPU and I/O priority.
Package previews and unit tests were additionally verified on Debian 12,
Fedora 43 (DNF5 5.2.17), openSUSE Leap 15.6 (Zypper 1.14.94) and Arch Linux
(`pacman-contrib` 1.13.1); the static musl binary runs across all of them.

## License

dux 1.0 and later: [PolyForm Noncommercial 1.0.0](LICENSE). Free for any
noncommercial use; commercial use needs a license from the author. v0.8.4 and
earlier remain under the MIT license.

History: [CHANGELOG.md](CHANGELOG.md). Specifications: [docs/SPEC.md](docs/SPEC.md), [docs/CLEANER_SPEC.md](docs/CLEANER_SPEC.md). Roadmap and evidence: [TODO.md](TODO.md), [docs/CLEANER_IMPLEMENTATION_PLAN.md](docs/CLEANER_IMPLEMENTATION_PLAN.md).
