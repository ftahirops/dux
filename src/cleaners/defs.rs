//! Embedded built-in cleaner TOML definitions (C06). Every entry is parsed by
//! `validate::validate_str` in production `builtin_defs()` and in tests.

pub const BUILTIN_TOMLS: &[&str] = &[
    r#"
schema = 1
id = "builtin.cargo-downloads"
revision = 1
name = "Cargo download cache"
category = "tool_caches"
provider = "cargo_downloads"
safety = "safe"
summary = "Remove old downloaded crate archives (.crate files, 30+ days)"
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
"#,
    r#"
schema = 1
id = "builtin.npm-cache"
revision = 1
name = "npm cache content"
category = "tool_caches"
provider = "npm_cache"
safety = "safe"
summary = "Remove old npm cache files (30+ days)"
recovery = "npm re-downloads packages from the registry on demand"
auto = false

[detect]
scope = "user_home"
relative_path = ".npm/_cacache"
requires_tools = []
marker = [".npm/_cacache"]

[retention]
minimum_age_days = 30
minimum_bytes = 52428800

[activity]
processes = ["npm", "node"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.pip-cache"
revision = 1
name = "pip download cache"
category = "tool_caches"
provider = "pip_cache"
safety = "safe"
summary = "Remove old pip cache files (30+ days)"
recovery = "pip re-downloads packages from PyPI when online"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/pip"
requires_tools = []
marker = [".cache/pip"]

[retention]
minimum_age_days = 30
minimum_bytes = 52428800

[activity]
processes = ["pip", "pip3", "uv"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.apt-autoclean"
revision = 1
name = "APT obsolete package archives"
category = "package_caches"
provider = "apt_autoclean"
safety = "safe"
summary = "Remove obsolete apt package archives via native autoclean (manual)"
recovery = "apt downloads newer packages again on upgrade/install"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-apt"
relative_path = "archives"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 16777216

[activity]
processes = ["apt", "apt-get", "dpkg"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.apt-autoremove-preview"
revision = 2
name = "APT unused dependencies (autoremove --purge)"
category = "package_obsolete"
provider = "apt_autoremove_preview"
safety = "caution"
summary = "Remove packages apt-get -s autoremove lists, after screening; kernels, essential and protected packages refuse the plan"
recovery = "Reinstall explicitly if a listed dependency is still needed"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-apt"
relative_path = "dpkg"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = ["apt", "apt-get", "dpkg"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.pacman-cache-preview"
revision = 2
name = "Pacman old package cache (paccache -rk2)"
category = "package_caches"
provider = "pacman_cache_preview"
safety = "caution"
summary = "Remove the paccache -d -k 2 candidates with paccache -r -k 2, keeping at least 2 versions per package"
recovery = "Arch packages can be re-downloaded from pacman mirrors when online"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-pacman"
relative_path = "pkg"
requires_tools = ["paccache"]

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = ["pacman"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.yarn-cache"
revision = 1
name = "Yarn global cache"
category = "tool_caches"
provider = "yarn_cache"
safety = "caution"
summary = "Remove old Yarn global cache files (30+ days, single-link only)"
recovery = "Yarn re-downloads packages from the registry on next install"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/yarn"
requires_tools = []
marker = [".cache/yarn"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["yarn", "node"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.pnpm-store"
revision = 1
name = "pnpm content-addressable store (report only)"
category = "tool_caches"
provider = "pnpm_store"
safety = "caution"
summary = "Report old unlinked pnpm store files; store pruning stays manual (report-only)"
recovery = "pnpm re-downloads store packages from the registry on install"
auto = false

[detect]
scope = "user_home"
relative_path = ".local/share/pnpm/store"
requires_tools = []
marker = [".local/share/pnpm/store"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["pnpm", "node"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.bun-cache"
revision = 1
name = "Bun install cache"
category = "tool_caches"
provider = "bun_cache"
safety = "caution"
summary = "Remove old Bun package cache files (30+ days, single-link only)"
recovery = "bun install downloads missing packages again"
auto = false

[detect]
scope = "user_home"
relative_path = ".bun/install/cache"
requires_tools = []
marker = [".bun/install/cache"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["bun"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.nextjs-cache"
revision = 1
name = "Next.js user SWC cache"
category = "build_output"
provider = "nextjs_cache"
safety = "caution"
summary = "Remove old user-level Next.js SWC cache files; project .next/cache is never targeted"
recovery = "Next.js recompiles SWC cache entries automatically on next build"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/next-swc"
requires_tools = []
marker = [".cache/next-swc"]

[retention]
minimum_age_days = 14
minimum_bytes = 16777216

[activity]
processes = ["node", "next"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.poetry-cache"
revision = 1
name = "Poetry package cache (no virtualenvs)"
category = "tool_caches"
provider = "poetry_cache"
safety = "caution"
summary = "Remove old Poetry download/artifact cache files, never virtualenvs or installed packages"
recovery = "Poetry downloads packages from PyPI again when needed"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/pypoetry"
requires_tools = []
marker = [".cache/pypoetry"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["poetry"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.uv-cache"
revision = 1
name = "uv package cache"
category = "tool_caches"
provider = "uv_cache"
safety = "caution"
summary = "Remove old unlinked uv cache files (14+ days, hard-linked venv files kept)"
recovery = "uv re-downloads and rebuilds cached wheels on demand"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/uv"
requires_tools = []
marker = [".cache/uv"]

[retention]
minimum_age_days = 14
minimum_bytes = 16777216

[activity]
processes = ["uv"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.conda-cache"
revision = 1
name = "Conda package archives"
category = "tool_caches"
provider = "conda_cache"
safety = "caution"
summary = "Remove old Conda package archives (.conda and .tar.bz2), never extracted envs"
recovery = "Conda re-downloads package archives on the next environment solve"
auto = false

[detect]
scope = "user_home"
relative_path = ".conda/pkgs"
requires_tools = []
marker = [".conda/pkgs"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["conda", "mamba"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.cargo-sources"
revision = 1
name = "Cargo unpacked sources (report only)"
category = "tool_caches"
provider = "cargo_sources"
safety = "caution"
summary = "Report old unpacked Cargo sources; removal stays manual (report-only)"
recovery = "Cargo re-unpacks sources from cached .crate archives or re-downloads them"
auto = false

[detect]
scope = "user_home"
relative_path = ".cargo/registry/src"
requires_tools = []
marker = [".cargo/registry/src"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["cargo", "rustc"]
lock_files = [".cargo/.package-cache"]
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.go-build-cache"
revision = 1
name = "Go build cache native preview"
category = "build_output"
provider = "go_clean_cache"
safety = "caution"
summary = "Preview Go build cache measured on disk with `go clean -n -cache` check (manual apply)"
recovery = "go build regenerates build cache entries on next compile"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/go-build"
requires_tools = ["go"]
marker = [".cache/go-build"]

[retention]
minimum_age_days = 14
minimum_bytes = 16777216

[activity]
processes = ["go", "compile", "link"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.gradle-cache"
revision = 1
name = "Gradle dependency and transform cache"
category = "tool_caches"
provider = "gradle_cache"
safety = "caution"
summary = "Remove old Gradle cache files while daemon locks and java/gradle processes are idle"
recovery = "Gradle re-downloads dependencies and re-runs transforms on next build"
auto = false

[detect]
scope = "user_home"
relative_path = ".gradle/caches"
requires_tools = []
marker = [".gradle/caches"]

[retention]
minimum_age_days = 30
minimum_bytes = 33554432

[activity]
processes = ["java", "gradle"]
lock_files = [".gradle/caches/journal-1/journal-1.lock", ".gradle/caches/modules-2/modules-2.lock"]
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.maven-cache"
revision = 1
name = "Maven downloaded repository cache (local installs kept)"
category = "tool_caches"
provider = "maven_cache"
safety = "caution"
summary = "Remove old downloaded Maven artifacts; locally installed artifacts (maven-metadata-local.xml) are preserved"
recovery = "Maven re-downloads remote dependencies on next build; local-only artifacts are never selected"
auto = false

[detect]
scope = "user_home"
relative_path = ".m2/repository"
requires_tools = []
marker = [".m2/repository"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["mvn"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.dnf-cache-preview"
revision = 1
name = "DNF package archives (report only)"
category = "package_caches"
provider = "dnf_cache_preview"
safety = "safe"
summary = "Preview cached DNF .rpm package archives (16 MiB minimum); dnf clean has no dry-run so execution stays manual"
recovery = "dnf re-downloads package archives on next install or update"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-dnf5"
relative_path = "libdnf5"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 16777216

[activity]
processes = ["dnf", "dnf5", "rpm"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.dnf-obsolete-preview"
revision = 2
name = "DNF obsoleted packages"
category = "package_obsolete"
provider = "dnf_obsolete_preview"
safety = "caution"
summary = "Remove installed obsoleted RPM packages nothing depends on (rpm -e --test); never kernels or core RPMs"
recovery = "Reinstall explicitly with dnf if an obsoleted package is still needed"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-dnf5"
relative_path = "libdnf5"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = ["dnf", "dnf5", "rpm"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.zypper-cache-preview"
revision = 2
name = "Zypper caches (zypper clean --all)"
category = "package_caches"
provider = "zypper_cache_preview"
safety = "caution"
summary = "Clear package archives and repository metadata under /var/cache/zypp with zypper clean --all"
recovery = "zypper re-downloads archives on install and metadata on the next refresh (needs repository access)"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-zypp"
relative_path = "packages"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 16777216

[activity]
processes = ["zypper", "rpm"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.apt-lists-preview"
revision = 1
name = "APT package index lists (report only)"
category = "package_caches"
provider = "apt_lists_preview"
safety = "caution"
summary = "Preview APT package index lists; removing them breaks offline package installs until `apt-get update` runs"
recovery = "Run `sudo apt-get update` while online to download package indexes again"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-apt-lists"
relative_path = "lists"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 0

[activity]
processes = ["apt", "apt-get"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.composer-cache"
revision = 1
name = "Composer package cache (no VCS clones)"
category = "tool_caches"
provider = "composer_cache"
safety = "safe"
summary = "Remove old Composer package cache files, excluding git/VCS clone directories"
recovery = "Composer re-downloads package archives from Packagist on next install"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/composer"
requires_tools = []
marker = [".cache/composer"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["composer"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.ci-github-actions"
revision = 1
name = "GitHub Actions idle work folders"
category = "ci_workspaces"
provider = "ci_github_actions"
safety = "caution"
summary = "Selective cleanup in registered GitHub Actions _work job folders idle 7+ days; credentials, .git and artifacts preserved"
recovery = "The next CI job re-checks-out the repository; local build scratch is rebuilt"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-ci-github"
relative_path = "_work"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = ["Runner.Worker", "Runner.Listener"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.ci-gitlab-runner"
revision = 1
name = "GitLab Runner idle build workspaces"
category = "ci_workspaces"
provider = "ci_gitlab_runner"
safety = "caution"
summary = "Selective cleanup in GitLab Runner build workspaces idle 7+ days with no job lease; credentials, .git and artifacts preserved"
recovery = "The next pipeline job re-fetches the repository"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-ci-gitlab"
relative_path = "builds"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = ["gitlab-runner"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.ci-jenkins"
revision = 1
name = "Jenkins idle workspaces"
category = "ci_workspaces"
provider = "ci_jenkins"
safety = "caution"
summary = "Selective cleanup in Jenkins job workspaces idle 7+ days with no git lock or open files; credentials, .git and artifacts preserved"
recovery = "The next Jenkins build checks out the job workspace again"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-ci-jenkins"
relative_path = "workspace"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = ["jenkins"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.nginx-proxy-cache"
revision = 1
name = "Nginx proxy cache (configured roots only)"
category = "proxy_caches"
provider = "nginx_proxy_cache"
safety = "caution"
summary = "Remove old files strictly inside proxy_cache_path roots configured in nginx.conf, never web content roots"
recovery = "Nginx re-fetches proxied responses from the upstream application on next request"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-nginx-proxy"
relative_path = "proxy_cache"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.apache-proxy-cache"
revision = 1
name = "Apache mod_cache proxy cache (configured roots only)"
category = "proxy_caches"
provider = "apache_proxy_cache"
safety = "caution"
summary = "Remove old files strictly inside CacheRoot directories configured in Apache config, never DocumentRoot web content"
recovery = "Apache re-fetches proxied responses from the upstream origin on next request"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-apache-proxy"
relative_path = "mod_cache_disk"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.docker-runtime-preview"
revision = 1
name = "Docker runtime reclaimable summary (report only)"
category = "containers"
provider = "docker_runtime_preview"
safety = "caution"
summary = "Report Docker daemon-reported reclaimable images, containers and build cache via `docker system df` API (never traverses /var/lib/docker)"
recovery = "Use legacy `dux docker` or `docker` CLI with its own A6 confirmations; images re-pull and cache rebuilds"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-docker-api"
relative_path = "docker"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.podman-runtime-preview"
revision = 1
name = "Podman runtime reclaimable summary (report only)"
category = "containers"
provider = "podman_runtime_preview"
safety = "caution"
summary = "Report Podman daemon-reported reclaimable objects via `podman system df --format json` (never traverses /var/lib/containers)"
recovery = "Use podman CLI or legacy `dux` container rules with A6 confirmations; images re-pull"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-podman-api"
relative_path = "containers"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.buildkit-runtime-preview"
revision = 1
name = "BuildKit build cache via runtime API (report only)"
category = "containers"
provider = "buildkit_runtime_preview"
safety = "caution"
summary = "Report BuildKit build-cache usage via Docker Buildx/runtime `system df` API (never traverses internal snapshot stores)"
recovery = "Use `docker builder prune` manually with its own filter choices; build cache rebuilds on next build"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-buildkit-api"
relative_path = "buildkit"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.containerd-runtime-preview"
revision = 2
name = "Containerd/Kubernetes unused CRI images (crictl rmi --prune)"
category = "containers"
provider = "containerd_runtime_preview"
safety = "caution"
summary = "Remove CRI images no running or stopped container uses with crictl rmi --prune (pinned images kept; containerd store never walked)"
recovery = "Images can be pulled again from their registry by containerd when needed"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-containerd-api"
relative_path = "containerd"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.terraform-cache"
revision = 1
name = "Terraform plugin cache (report only)"
category = "tool_caches"
provider = "terraform_cache"
safety = "caution"
summary = "Report files in user Terraform plugin cache dir only; .tfstate, tfvars, secrets and .terraform/ backend metadata never targeted"
recovery = "terraform init re-downloads provider plugins into the cache directory"
auto = false

[detect]
scope = "user_home"
relative_path = ".terraform.d/plugin-cache"
requires_tools = []
marker = [".terraform.d/plugin-cache"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["terraform"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.ansible-cache"
revision = 1
name = "Ansible temporary module cache"
category = "tool_caches"
provider = "ansible_cache"
safety = "caution"
summary = "Remove old regular files in ~/.ansible/tmp only (7+ days); inventories, vault secrets, collections and playbooks untouched"
recovery = "Ansible re-copies modules and re-gathers facts on the next playbook run"
auto = false

[detect]
scope = "user_home"
relative_path = ".ansible/tmp"
requires_tools = []
marker = [".ansible/tmp"]

[retention]
minimum_age_days = 7
minimum_bytes = 0

[activity]
processes = ["ansible", "ansible-playbook"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.pulumi-plugins"
revision = 1
name = "Pulumi downloaded plugins (state excluded)"
category = "tool_caches"
provider = "pulumi_plugins"
safety = "caution"
summary = "Remove old files in ~/.pulumi/plugins only; ~/.pulumi/stacks state and secrets are never touched. A6.26 project .pulumi state stays separate."
recovery = "Pulumi re-downloads plugins from its registry on next up/preview"
auto = false

[detect]
scope = "user_home"
relative_path = ".pulumi/plugins"
requires_tools = []
marker = [".pulumi/plugins"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = ["pulumi"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.huggingface-cache"
revision = 1
name = "Hugging Face unreferenced blobs and stale incomplete downloads"
category = "models"
provider = "hf_cache"
safety = "caution"
summary = "Remove unreferenced HF hub blobs and stale .incomplete downloads only; snapshot-referenced blobs, refs and metadata preserved"
recovery = "Hugging Face re-downloads model blobs from the Hub on next download when online"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/huggingface/hub"
requires_tools = []
marker = [".cache/huggingface/hub"]

[retention]
minimum_age_days = 14
minimum_bytes = 104857600

[activity]
processes = []
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.kubelet-dead-pod-logs"
revision = 1
name = "Kubernetes logs of pods that no longer exist"
category = "logs"
provider = "kubelet_pod_logs"
safety = "safe"
summary = "Remove container logs under /var/log/pods of pods crictl no longer lists (1+ day old); live pods' logs are never touched"
recovery = "Not needed: the pod is gone; its logs are history only"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-pod-logs"
relative_path = "pods"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 1048576

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.kubelet-orphan-emptydir"
revision = 1
name = "Kubernetes emptyDir volumes of deleted pods"
category = "containers"
provider = "kubelet_emptydir_orphans"
safety = "caution"
summary = "Remove files in emptyDir volumes of pod UIDs crictl no longer lists, idle 1+ day, never on a mount and never of a running pod"
recovery = "emptyDir data lives only as long as its pod; a recreated pod starts with an empty volume"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-kubelet-pods"
relative_path = "pods"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 1048576

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.yum-clean"
revision = 1
name = "YUM caches (yum clean all)"
category = "package_caches"
provider = "yum_clean"
safety = "safe"
summary = "Clear /var/cache/yum with yum clean all on yum-only systems (RHEL/CentOS 7)"
recovery = "yum downloads metadata and packages again when needed (needs repository access)"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-yum"
relative_path = "yum"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 16777216

[activity]
processes = ["yum"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.flatpak-unused"
revision = 1
name = "Unused Flatpak runtimes (flatpak uninstall --unused)"
category = "package_obsolete"
provider = "flatpak_unused"
safety = "caution"
summary = "Remove system Flatpak runtimes and extensions no installed app uses with flatpak uninstall --unused"
recovery = "flatpak install brings a runtime back if an app needs it again (needs remote access)"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-flatpak"
relative_path = "flatpak"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 16777216

[activity]
processes = ["flatpak"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.rpm-old-kernels"
revision = 1
name = "Old RPM kernels (dnf remove --oldinstallonly)"
category = "package_obsolete"
provider = "rpm_old_kernels"
safety = "caution"
summary = "Remove kernels older than the newest N (installonly_limit, at least 2); the running kernel is always kept"
recovery = "Reinstall an older kernel with dnf install kernel-<version> if it is needed for a fallback boot"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-boot"
relative_path = "boot"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = ["dnf", "rpm"]
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.chrome-cache"
revision = 1
name = "Google Chrome disk cache"
category = "tool_caches"
provider = "browser_cache"
safety = "safe"
summary = "Remove Chrome cache files under ~/.cache/google-chrome (7+ days); profiles, cookies and history in ~/.config are never touched"
recovery = "Chrome downloads cached web content again on demand"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/google-chrome"
requires_tools = []
marker = [".cache/google-chrome"]

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = ["chrome", "chromium"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.chromium-cache"
revision = 1
name = "Chromium disk cache"
category = "tool_caches"
provider = "browser_cache"
safety = "safe"
summary = "Remove Chromium cache files under ~/.cache/chromium (7+ days); profiles, cookies and history in ~/.config are never touched"
recovery = "Chromium downloads cached web content again on demand"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/chromium"
requires_tools = []
marker = [".cache/chromium"]

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = ["chrome", "chromium"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.firefox-cache"
revision = 1
name = "Firefox disk cache (cache2 only)"
category = "tool_caches"
provider = "firefox_cache2"
safety = "safe"
summary = "Remove Firefox cache2 files under ~/.cache/mozilla/firefox/<profile>/cache2 (7+ days); profiles in ~/.mozilla are never touched"
recovery = "Firefox downloads cached web content again on demand"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/mozilla/firefox"
requires_tools = []
marker = [".cache/mozilla/firefox"]

[retention]
minimum_age_days = 7
minimum_bytes = 16777216

[activity]
processes = ["firefox"]
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.vscode-server-old"
revision = 1
name = "Old VS Code Server versions"
category = "tool_caches"
provider = "ide_server_old"
safety = "caution"
summary = "Remove files of ~/.vscode-server/bin/<commit> and cli/servers versions except the newest; a version any process uses is kept"
recovery = "VS Code downloads its server again on the next remote connection (needs internet access)"
auto = false

[detect]
scope = "user_home"
relative_path = ".vscode-server"
requires_tools = []
marker = [".vscode-server"]

[retention]
minimum_age_days = 7
minimum_bytes = 1048576

[activity]
processes = []
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.cursor-server-old"
revision = 1
name = "Old Cursor server versions"
category = "tool_caches"
provider = "ide_server_old"
safety = "caution"
summary = "Remove files of ~/.cursor-server/bin/<commit> and cli/servers versions except the newest; a version any process uses is kept"
recovery = "Cursor downloads its server again on the next remote connection (needs internet access)"
auto = false

[detect]
scope = "user_home"
relative_path = ".cursor-server"
requires_tools = []
marker = [".cursor-server"]

[retention]
minimum_age_days = 7
minimum_bytes = 1048576

[activity]
processes = []
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.vscode-server-cache"
revision = 1
name = "VS Code Server cached VSIX files and logs"
category = "tool_caches"
provider = "vscode_server_data"
safety = "safe"
summary = "Remove ~/.vscode-server/data/CachedExtensionVSIXs and old logs (7+ days); settings, extensions and state stay"
recovery = "Not needed: VSIX downloads are re-fetched when an extension is installed again; logs are history only"
auto = false

[detect]
scope = "user_home"
relative_path = ".vscode-server/data"
requires_tools = []
marker = [".vscode-server/data"]

[retention]
minimum_age_days = 7
minimum_bytes = 1048576

[activity]
processes = []
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.jetbrains-cache"
revision = 1
name = "JetBrains IDE and remote-dev caches"
category = "tool_caches"
provider = "jetbrains_cache"
safety = "caution"
summary = "Remove files under ~/.cache/JetBrains/<product> unused for 30+ days (old versions, indexes, remote-dev backends)"
recovery = "The IDE rebuilds indexes and downloads its remote backend again (slower first start)"
auto = false

[detect]
scope = "user_home"
relative_path = ".cache/JetBrains"
requires_tools = []
marker = [".cache/JetBrains"]

[retention]
minimum_age_days = 30
minimum_bytes = 16777216

[activity]
processes = []
lock_files = []
scope = "owner"
"#,
    r#"
schema = 1
id = "builtin.mysql-binlogs"
revision = 1
name = "MySQL/MariaDB binary logs older than 7 days"
category = "logs"
provider = "mysql_binlogs"
safety = "risky"
summary = "PURGE BINARY LOGS BEFORE NOW() - INTERVAL 7 DAY through the local mysql client; the current log is kept and lagging replicas refuse the plan"
recovery = "Purged binary logs are gone: point-in-time recovery and new replicas need a fresh full backup"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-mysql"
relative_path = "binlog"
requires_tools = []

[retention]
minimum_age_days = 7
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.pg-inactive-slot"
revision = 1
name = "PostgreSQL inactive replication slot"
category = "logs"
provider = "pg_replication_slot"
safety = "risky"
summary = "Drop one inactive replication slot that holds WAL; typed confirmation of the slot name; pg_wal files are never deleted directly"
recovery = "The replica or consumer that used the slot must be re-synchronized (new base backup or re-subscribe)"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-postgresql"
relative_path = "pg_replslot"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
    r#"
schema = 1
id = "builtin.pg-wal-report"
revision = 1
name = "PostgreSQL WAL size, slots and archiver (report only)"
category = "logs"
provider = "pg_wal_report"
safety = "caution"
summary = "Report pg_wal size, inactive replication slots holding WAL and archive_command failures; never deletes WAL"
recovery = "Nothing is changed; fix archive_command or drop a stale slot and PostgreSQL recycles WAL itself"
auto = false

[detect]
scope = "approved_cache"
root_id = "system-postgresql"
relative_path = "pg_wal"
requires_tools = []

[retention]
minimum_age_days = 1
minimum_bytes = 0

[activity]
processes = []
lock_files = []
scope = "system"
"#,
];
