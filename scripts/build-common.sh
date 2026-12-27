# Shared by build-deb.sh and build-rpm.sh (sourced, POSIX sh).
#
# release_build TRIPLE: build the release binary for TRIPLE reproducibly
# and refuse a binary built from a modified tree.
#   --locked always (the Cargo.lock that was reviewed is what ships);
#   CARGO_FLAGS adds flags (e.g. --offline).
#   Source and cargo-home paths are remapped so the binary does not carry
#   this machine's directories (panic messages, debug info).
#   ALLOW_DIRTY=1 builds anyway from uncommitted changes (the version then
#   says "+modified"; never publish such a package).

source_tree_dirty() {
    # The same check as build.rs (which adds "+modified" to the version).
    command -v git >/dev/null || return 1
    git rev-parse --git-dir >/dev/null 2>&1 || return 1
    [ -n "$(git status --porcelain=v1 --untracked-files=all -- . ':(exclude).claude/settings.local.json')" ]
}

release_build() {
    triple=$1
    if [ "${ALLOW_DIRTY:-0}" != 1 ] && source_tree_dirty; then
        echo "refusing a release build: the source tree has uncommitted changes (the version would say +modified). Commit them, or set ALLOW_DIRTY=1 for a local test build." >&2
        exit 3
    fi
    src=$(pwd -P)
    cargo_home=${CARGO_HOME:-$HOME/.cargo}
    RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$src=/build/dux --remap-path-prefix=$cargo_home=/cargo"
    export RUSTFLAGS
    # shellcheck disable=SC2086 # CARGO_FLAGS is a list of flags
    cargo build --release --locked --target "$triple" ${CARGO_FLAGS:-}
    bin="${CARGO_TARGET_DIR:-target}/$triple/release/dux"
    if [ "${ALLOW_DIRTY:-0}" != 1 ] && grep -aq '+modified)' "$bin"; then
        echo "refusing to package $bin: it was built from a modified tree (+modified in its version). Set ALLOW_DIRTY=1 for a local test build." >&2
        exit 3
    fi
}
