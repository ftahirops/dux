#!/bin/sh
# dux installer (spec PKG-5): picks the package for this distro and CPU,
# verifies its SHA-256 against the release's SHA256SUMS, then installs it.
#
#   curl -fsSL https://github.com/ftahirops/dux/releases/latest/download/install.sh | sudo sh
#
# DUX_VERSION=1.0.0 picks a release (default: the latest).
# DUX_STATIC=1 installs the static binary instead of a package.
# DUX_BASE_URL=https://mirror/dux/1.0.0 installs from a mirror.
# DUX_VERIFY_ONLY=1 downloads and verifies, then stops (installs nothing).
#
# Signatures: when the release publishes SHA256SUMS.minisig (minisign) or
# SHA256SUMS.asc (OpenPGP), SHA256SUMS is verified against a pinned key
# before any checksum is trusted:
#   DUX_MINISIGN_PUBKEY  minisign public key: the key itself ("RW...") or
#                        a file (default /etc/dux/minisign.pub)
#   DUX_GPG_KEYRING      keyring for gpgv (default /etc/dux/release-keyring.gpg)
#   DUX_REQUIRE_SIGNATURE=1  refuse to install without a verified signature.
# Without a published signature (or without minisign/gpgv or a pinned key)
# the installer warns and relies on HTTPS and SHA256SUMS alone.
set -eu
REPO="ftahirops/dux"
say() { printf 'dux install: %s\n' "$*"; }
warn() { printf 'dux install: WARNING %s\n' "$*" >&2; }
die() { printf 'dux install: %s\n' "$*" >&2; exit 1; }

[ "${DUX_VERIFY_ONLY:-0}" = 1 ] || [ "$(id -u)" -eq 0 ] || die "run as root (sudo sh)"
command -v sha256sum >/dev/null || die "sha256sum is needed"
if command -v curl >/dev/null; then
    get() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null; then
    get() { wget -q -O "$2" "$1"; }
else
    die "curl or wget is needed"
fi

case "$(uname -m)" in
    x86_64|amd64) DEB_ARCH=amd64; RPM_ARCH=x86_64; TRIPLE=x86_64-linux-musl ;;
    aarch64|arm64) DEB_ARCH=arm64; RPM_ARCH=aarch64; TRIPLE=aarch64-linux-musl ;;
    *) die "unsupported CPU $(uname -m): dux is built for x86_64 and arm64" ;;
esac

if [ -n "${DUX_BASE_URL:-}" ]; then
    # A mirror (or a test server) with the release assets and SHA256SUMS.
    BASE="$DUX_BASE_URL"
    VER="${DUX_VERSION:-}"
elif [ -n "${DUX_VERSION:-}" ]; then
    BASE="https://github.com/$REPO/releases/download/v$DUX_VERSION"
    VER="$DUX_VERSION"
else
    BASE="https://github.com/$REPO/releases/latest/download"
    VER=""
fi

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
get "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" || die "cannot download SHA256SUMS from $BASE"

# A signature over SHA256SUMS, checked with a pinned key (see above).
unsigned() {
    [ "${DUX_REQUIRE_SIGNATURE:-0}" != 1 ] || die "$* (DUX_REQUIRE_SIGNATURE=1): not installed"
    warn "$*; trusting HTTPS and SHA256SUMS only"
}
MINISIGN_KEY=${DUX_MINISIGN_PUBKEY:-/etc/dux/minisign.pub}
GPG_KEYRING=${DUX_GPG_KEYRING:-/etc/dux/release-keyring.gpg}
if get "$BASE/SHA256SUMS.minisig" "$TMP/SHA256SUMS.minisig" 2>/dev/null; then
    if ! command -v minisign >/dev/null; then
        unsigned "SHA256SUMS is signed (minisign) but minisign is not installed"
    elif [ -f "$MINISIGN_KEY" ]; then
        minisign -Vqm "$TMP/SHA256SUMS" -x "$TMP/SHA256SUMS.minisig" -p "$MINISIGN_KEY" \
            || die "SHA256SUMS signature does not verify with $MINISIGN_KEY: not installed"
        say "SHA256SUMS signature verified (minisign)"
    elif [ -n "${DUX_MINISIGN_PUBKEY:-}" ]; then
        minisign -Vqm "$TMP/SHA256SUMS" -x "$TMP/SHA256SUMS.minisig" -P "$MINISIGN_KEY" \
            || die "SHA256SUMS signature does not verify with the given key: not installed"
        say "SHA256SUMS signature verified (minisign)"
    else
        unsigned "SHA256SUMS is signed (minisign) but no key is pinned (DUX_MINISIGN_PUBKEY or $MINISIGN_KEY)"
    fi
elif get "$BASE/SHA256SUMS.asc" "$TMP/SHA256SUMS.asc" 2>/dev/null; then
    if ! command -v gpgv >/dev/null; then
        unsigned "SHA256SUMS is signed (OpenPGP) but gpgv is not installed"
    elif [ -f "$GPG_KEYRING" ]; then
        gpgv --keyring "$GPG_KEYRING" "$TMP/SHA256SUMS.asc" "$TMP/SHA256SUMS" 2>/dev/null \
            || die "SHA256SUMS signature does not verify with $GPG_KEYRING: not installed"
        say "SHA256SUMS signature verified (OpenPGP)"
    else
        unsigned "SHA256SUMS is signed (OpenPGP) but no keyring is pinned (DUX_GPG_KEYRING or $GPG_KEYRING)"
    fi
else
    unsigned "this release publishes no signature for SHA256SUMS"
fi
[ -n "$VER" ] || VER=$(sed -n 's/.*dux_\([0-9][0-9.]*\)-[0-9]*_amd64\.deb$/\1/p' "$TMP/SHA256SUMS" | head -1)
[ -n "$VER" ] || die "cannot tell the version from SHA256SUMS"

# Which package: .deb on Debian 12+ / Ubuntu 24.04+, .rpm on RHEL-family 9+
# and Fedora, the static binary everywhere else (spec PKG-1..3).
KIND=static
if [ "${DUX_STATIC:-0}" != 1 ] && [ -r /etc/os-release ]; then
    . /etc/os-release
    MAJOR=$(echo "${VERSION_ID:-0}" | cut -d. -f1)
    case " ${ID:-} ${ID_LIKE:-} " in
        *" ubuntu "*) [ "${ID:-}" = ubuntu ] && [ "$MAJOR" -ge 24 ] && KIND=deb ;;
    esac
    case "${ID:-}" in
        debian) [ "$MAJOR" -ge 12 ] && KIND=deb ;;
        fedora) KIND=rpm ;;
        rhel|rocky|almalinux|centos|ol) [ "$MAJOR" -ge 9 ] && KIND=rpm ;;
    esac
    command -v dpkg >/dev/null || [ "$KIND" != deb ] || KIND=static
    command -v rpm >/dev/null || [ "$KIND" != rpm ] || KIND=static
fi

case "$KIND" in
    deb) FILE="dux_${VER}-1_${DEB_ARCH}.deb" ;;
    rpm) FILE="dux-${VER}-1.${RPM_ARCH}.rpm" ;;
    static) FILE="dux-${VER}-${TRIPLE}" ;;
esac
say "installing dux $VER ($FILE)"
get "$BASE/$FILE" "$TMP/$FILE" || die "cannot download $FILE"
# Exactly one line naming exactly this file ("dux_1.2.3-1_amd64.deb" must
# not match "dux_1x2x3-1_amd64.deb" or "evil-dux_1.2.3-1_amd64.deb").
FILE_RE=$(printf '%s' "$FILE" | sed 's/[][\.*^$+?(){}|/]/\\&/g')
grep -E "^[0-9a-fA-F]{64} [ *]$FILE_RE\$" "$TMP/SHA256SUMS" > "$TMP/SUM" || true
[ "$(wc -l < "$TMP/SUM")" -eq 1 ] || die "SHA256SUMS has no single entry for $FILE: not installed"
( cd "$TMP" && sha256sum -c --status SUM ) \
    || die "checksum of $FILE does not match SHA256SUMS: not installed"
if [ "${DUX_VERIFY_ONLY:-0}" = 1 ]; then
    say "verified $FILE (DUX_VERIFY_ONLY=1: nothing installed)"
    exit 0
fi

case "$KIND" in
    deb) dpkg -i "$TMP/$FILE" ;;
    rpm) rpm -Uvh --replacepkgs "$TMP/$FILE" ;;
    static)
        install -m 0755 "$TMP/$FILE" /usr/local/bin/dux
        say "installed /usr/local/bin/dux (static binary; no service installed)."
        say "run the watcher as a service with your init system: dux sentinel --config /etc/dux/dux.toml"
        ;;
esac
say "done. Next: dux setup"
