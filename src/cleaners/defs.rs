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
revision = 1
name = "APT unused dependency preview (report only)"
category = "package_obsolete"
provider = "apt_autoremove_preview"
safety = "caution"
summary = "Preview apt autoremove packages (report-only; never auto-applied)"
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
revision = 1
name = "Pacman old package cache (report only)"
category = "package_caches"
provider = "pacman_cache_preview"
safety = "caution"
summary = "Preview paccache -d -k 2 candidates keeping at least 2 versions per package"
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
revision = 1
name = "DNF obsoleted packages (report only)"
category = "package_obsolete"
provider = "dnf_obsolete_preview"
safety = "caution"
summary = "Preview installed obsoleted RPM packages from cache-only DNF5 simulation; never removes kernels or core RPMs"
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
revision = 1
name = "Zypper package archive cache (report only)"
category = "package_caches"
provider = "zypper_cache_preview"
safety = "caution"
summary = "Preview *.rpm archives strictly inside /var/cache/zypp/packages (metadata and web roots excluded)"
recovery = "zypper re-downloads package archives on next install; run `sudo zypper clean` yourself to clear package cache"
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
revision = 1
name = "Containerd unused CRI images (report only)"
category = "containers"
provider = "containerd_runtime_preview"
safety = "caution"
summary = "Report CRI images not referenced by any container via `crictl` API (respects snapshot refs; never traverses containerd store)"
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
];
