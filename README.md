# dux: disk-full alerts that say where, who and what to do

dux watches every disk on a Linux server and alerts you before one fills. Each
alert names the folder that grew, the process writing it and the cleanup that
frees the space, rated SAFE, CAUTION or RISKY. If you approve it, dux also
cleans up on its own while nobody is watching.

## Install

Latest release: **[v1.4.1](https://github.com/ftahirops/dux/releases/latest)** (Linux x86_64).

**Option 1: install script** (any distro; picks `.deb`, `.rpm` or the static binary and checks its SHA-256):

```
curl -fsSL https://github.com/ftahirops/dux/releases/latest/download/install.sh | sudo sh
```

**Option 2: `.deb` package** (Ubuntu 24.04+, Debian 12+):

```
curl -fsSLO https://github.com/ftahirops/dux/releases/latest/download/dux-latest.deb
sudo apt install ./dux-latest.deb
```

RHEL, Rocky, Alma 9+ and Fedora: run Option 1, or `sudo dnf install` the
`.rpm` from the [release page](https://github.com/ftahirops/dux/releases/latest).
Older or other distros: Option 1 installs the static binary.

Then set up alerts (it sends a test):

```
sudo dux setup
```

Upgrade by running the same install command again. Remove with
`sudo apt purge dux` (or `sudo rpm -e dux`); nothing is left in `/etc/dux` or
`/var/lib/dux`.

## What it does

![Disks fill up when nobody is watching. dux is.](docs/images/v5-while-away.png)

- **Alerts that explain themselves:** which folder grew, who writes it, how to
  free it. Slack, ntfy, webhook, email (TLS), system log, `wall`.
- **Checks every minute, every 5 seconds past 85 %**: every disk, inodes,
  tmpfs, RAID, ZFS, btrfs, LVM thin pools, quotas and SMART.
- **Rated cleanup:** 50 built-in cleaners for package managers, journals, logs,
  Docker, Kubernetes, language caches and project build output.
- **Undo:** risky deletes go to a quarantine for 7 days; `dux undo` restores.
- **Automatic cleanup (opt-in):** only approved folders and actions, safest
  first, from 90 %; it alerts what it freed.
- **Logs:** finds logs with no logrotate rule, offers one, compresses rotated logs.
- **Duplicates:** same-content files, Docker volumes and images under several tags.
- **Terminal UI:** disk browser, WinDirStat-style Disk map, live I/O, groups,
  cleanup and history; mouse and multi-select.
- **Safe by design:** never-touch list, audit log, emergency brake
  (`dux actions off`); never crosses filesystems or follows symlinks.
- **One static binary**, no runtime dependencies; web dashboard, JSON API and
  Prometheus metrics.

| | |
|---|---|
| ![Before and after dux](docs/images/v2-before-after.png) | ![What makes dux different](docs/images/v3-why-different.png) |
| ![A 3 a.m. disk alert with dux](docs/images/v4-3am.png) | ![dux feature map](docs/images/v1-feature-map.png) |

All five as slides: [docs/images/dux-overview.pdf](docs/images/dux-overview.pdf).

## Quick start

```
dux                 terminal UI (1-6 views, ? help, q quit)
dux doctor /        health report: usage, top folders, what can be freed
dux where /var      where the space is under a folder, and what grew
dux biggest         biggest files and folders
dux fix --dry-run   every cleanup suggestion, rated; nothing changes
dux fix             pick and apply cleanups
dux undo            list and restore what dux removed
dux logs            logs by owner, size, growth and writer; rotation check
dux docker          Docker and Podman usage
dux dupes /srv      duplicate files
dux auto            automatic cleanup status
dux actions off     emergency brake: refuse every change
```

Reports are short by default; switches show more, and every read command takes
`--json`. Nothing changes on disk unless you ask or approve automatic cleanup.

## More

- Full reference (every command, setting, cleaner, UI key, web API, release
  notes): [docs/GUIDE.md](docs/GUIDE.md)
- What changed in each release: [CHANGELOG.md](CHANGELOG.md)
- Specifications: [docs/SPEC.md](docs/SPEC.md), [docs/CLEANER_SPEC.md](docs/CLEANER_SPEC.md)
- Embedding dux in a platform: [docs/INTEGRATION.md](docs/INTEGRATION.md)

## License

dux 1.0 and later: [PolyForm Noncommercial 1.0.0](LICENSE). Free for any
noncommercial use; commercial use needs a license from the author. v0.8.4 and
earlier remain under the MIT license.
