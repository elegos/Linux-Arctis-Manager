#!/bin/sh
# Linux Arctis Manager - installer (install / upgrade / uninstall).
#
#   curl --proto '=https' --tlsv1.2 -fsSL \
#     https://github.com/elegos/Linux-Arctis-Manager/releases/latest/download/install.sh | sh
#
# "latest" skips pre-releases, so while every release is one, fetch the script
# from a tag instead:
#   .../releases/download/<tag>/install.sh | sh
#
# Two methods (the script picks one, or asks when in doubt):
#   package  the distro packages attached to the release (.deb, .rpm,
#            .pkg.tar.zst) or, on Fedora, the COPR repository; installed
#            system-wide with apt / dnf / pacman.
#   user     everything under ~/.local (and ~/.config for the systemd units and
#            the WirePlumber drop-in); the only step that needs root is giving
#            the HID helper its capability (setcap).
# A v2 installation found on the system is removed first (after asking).
#
# Usage: install.sh [install|upgrade|uninstall] [options]
#   (no command)        ask: install (or upgrade) or uninstall
#   install, upgrade    install, or upgrade an existing install
#   uninstall           remove the app: packages, COPR repository, user-level
#                       install and v2 leftovers
#   --pre-release       consider pre-releases too (default: ask)
#   --stable            stable releases only
#   --method M          "package", "user" or "auto" (default)
#   --version X.Y.Z     install that exact version
#   --reinstall         reinstall even if that version is already installed
#   --purge             with uninstall: also delete ~/.config/arctis_manager
#   --yes               non-interactive: accept the default of every question
#   --dry-run           download, verify and check prerequisites, change nothing
#   --diagnose          print an environment report for bug reports, then exit
#   --prefix DIR        install under DIR instead of ~/.local (implies user)
#   --local-assets DIR  use already-downloaded release assets (offline/testing)
#   -h, --help
#
# Trust model: the release's SHA256SUMS is signed with the maintainer's SSH
# key (public key embedded below); the signature is verified with the
# `ssh-keygen -Y verify` already present on virtually every system, and the
# tarball or packages must match the signed checksum before anything is
# extracted, installed or run. Packages coming from COPR are verified by dnf.
# This script itself is only protected by TLS - it is the root of that chain.
# Unquoted $(yes_flag ...) is meant to vanish when empty; $OS_RELEASE is data.
# shellcheck disable=SC2046,SC1090
set -eu

REPO='elegos/Linux-Arctis-Manager'
ISSUES_URL="https://github.com/$REPO/issues/new/choose"
SIGNING_NAMESPACE='lam-release'
# The release signing public key ("ssh-keygen -Y sign" key, type + base64).
# Fingerprint is also published in the README; compare out of band if paranoid.
SIGNING_PUBKEY='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGEJRaTQKrVoLHoNLxtYs4s5TXt6KILaEEElIi83LYfH'

CMD=
CHANNEL=
METHOD=auto
WANT_VERSION=
REINSTALL=0
PURGE=0
ASSUME_YES=0
DRY_RUN=0
DIAGNOSE=0
PREFIX=${HOME:-}/.local
LOCAL_ASSETS=

TMP=
MANIFEST=
TAG=
VER=
TARGET=
TARBALL=
OS_ID=unknown
OS_NAME=unknown
OS_FAMILY=unknown
ARCH=
USE_COLOR=0
RELEASES=
PM=
DE_PKGS=
AUTOSTART_WANTED=0
MIN_MAJOR=3
EXT_UUID='arctis-manager@giacomofurlan.name'
OS_RELEASE=${LAM_OS_RELEASE:-/etc/os-release} # override used by the tests

if [ -t 1 ]; then USE_COLOR=1; fi

# ── output helpers ─────────────────────────────────────────────────────────────
c() { # c <ansi-code> <text>
    if [ "$USE_COLOR" = 1 ]; then printf '\033[%sm%s\033[0m' "$1" "$2"; else printf '%s' "$2"; fi
}
say()  { printf '%s\n' "$*"; }
step() { printf '%s %s\n' "$(c '1;34' '==>')" "$*"; }
warn() { printf '%s %s\n' "$(c '1;33' 'warning:')" "$*" >&2; }
sec()  { printf '%s %s\n' "$(c '1;35' '[security]')" "$*"; }
die()  { printf '%s %s\n' "$(c '1;31' 'error:')" "$*" >&2; exit 1; }

cleanup() {
    if [ -n "$TMP" ] && [ -d "$TMP" ]; then rm -rf "$TMP"; fi
}
trap cleanup EXIT
trap 'printf "\nAborted.\n" >&2; exit 130' INT TERM HUP

# confirm <what is about to happen>: every step that touches security-relevant
# state waits for Enter (or Ctrl+C to abort) unless --yes was given.
confirm() {
    printf '\n%s\n' "$1"
    if [ "$ASSUME_YES" = 1 ]; then
        say "(--yes given: continuing)"
        return 0
    fi
    # Read from the terminal, not stdin: under `curl | sh` stdin is the script.
    if ! ( : </dev/tty ) 2>/dev/null; then
        die "no terminal available to ask for confirmation; re-run with --yes to accept the step above"
    fi
    printf '%s ' "If you do not agree press Ctrl+C, otherwise press Enter to continue..."
    IFS= read -r _ </dev/tty
}

has_tty() { ( : </dev/tty ) 2>/dev/null; }

# ask_yn <question> <default y|n>: --yes takes the default.
ask_yn() {
    if [ "$2" = y ]; then hint='[Y/n]'; else hint='[y/N]'; fi
    if [ "$ASSUME_YES" = 1 ]; then
        say "$1 $hint (--yes: $2)"
        [ "$2" = y ]; return
    fi
    has_tty || die "no terminal available to ask '$1'; re-run with --yes to accept the defaults"
    printf '%s %s ' "$1" "$hint"
    IFS= read -r reply </dev/tty || reply=
    case ${reply:-$2} in [Yy]*|[Ss]*) return 0 ;; *) return 1 ;; esac
}

# choose <question> <default number> <option>...: sets CHOICE to the number.
choose() {
    q=$1; def=$2; shift 2
    printf '\n%s\n' "$q"
    n=0
    for o in "$@"; do n=$((n + 1)); printf '  %s) %s\n' "$n" "$o"; done
    if [ "$ASSUME_YES" = 1 ]; then CHOICE=$def; say "(--yes: $def)"; return 0; fi
    has_tty || die "no terminal available to ask '$q'; re-run with --yes to accept the defaults"
    while :; do
        printf 'Choice [%s]: ' "$def"
        IFS= read -r reply </dev/tty || die "no answer"
        CHOICE=${reply:-$def}
        case $CHOICE in
            *[!0-9]*|'') ;;
            *) if [ "$CHOICE" -ge 1 ] && [ "$CHOICE" -le "$n" ]; then return 0; fi ;;
        esac
    done
}

usage() {
    cat <<'EOF'
Usage: install.sh [install|upgrade|uninstall] [options]
  (no command)        ask: install (or upgrade) or uninstall
  install, upgrade    install, or upgrade an existing install
  uninstall           remove the app: packages, COPR repository, user-level
                      install and v2 leftovers
  --pre-release       consider pre-releases too (default: ask)
  --stable            stable releases only
  --method M          package (distro packages / COPR), user (~/.local) or auto
  --version X.Y.Z     install that exact version
  --reinstall         reinstall even if that version is already installed
  --purge             with uninstall: also delete ~/.config/arctis_manager
  --yes               non-interactive: accept the default of every question
  --dry-run           download, verify and check prerequisites, change nothing
  --diagnose          print an environment report for bug reports, then exit
  --prefix DIR        install under DIR instead of ~/.local (implies user)
  --local-assets DIR  use already-downloaded release assets (offline/testing)
  -h, --help
EOF
}

# ── argument parsing ───────────────────────────────────────────────────────────
parse_args() {
    while [ $# -gt 0 ]; do
        case $1 in
            install|upgrade) CMD=install ;;
            uninstall)       CMD=uninstall ;;
            --pre-release)   CHANNEL=pre-release ;;
            --stable)        CHANNEL=stable ;;
            --method)        [ $# -ge 2 ] || die "--method needs a value"; METHOD=$2; shift
                             case $METHOD in auto|package|user) ;; *) die "--method must be auto, package or user" ;; esac ;;
            --version)       [ $# -ge 2 ] || die "--version needs a value"; WANT_VERSION=${2#v}; shift ;;
            --reinstall)     REINSTALL=1 ;;
            --purge)         PURGE=1 ;;
            --yes|-y)        ASSUME_YES=1 ;;
            --dry-run)       DRY_RUN=1 ;;
            --diagnose)      DIAGNOSE=1 ;;
            --prefix)        [ $# -ge 2 ] || die "--prefix needs a value"; PREFIX=$2; METHOD=user; shift ;;
            --local-assets)  [ $# -ge 2 ] || die "--local-assets needs a value"; LOCAL_ASSETS=$2; METHOD=user; shift ;;
            -h|--help)       usage; exit 0 ;;
            *)               die "unknown argument: $1 (try --help)" ;;
        esac
        shift
    done
}

# ── environment detection ──────────────────────────────────────────────────────
os_field() { ( . "$OS_RELEASE" 2>/dev/null || exit 0; eval "printf '%s' \"\${$1:-}\"" ); }

detect_env() {
    [ -n "${HOME:-}" ] || die "\$HOME is not set"
    [ "$(id -u)" != 0 ] || die "do not run this as root: it installs into your own home directory (it asks for privileges only for the one step that needs them)"
    [ "$(uname -s)" = Linux ] || die "Linux only (found $(uname -s))"
    ARCH=$(uname -m)
    case $ARCH in
        x86_64|aarch64) ;;
        *) die "unsupported architecture: $ARCH (builds exist for x86_64 and aarch64)" ;;
    esac
    OS_ID=$(os_field ID | tr 'A-Z' 'a-z' | tr -c 'a-z0-9_\n-' '_')
    [ -n "$OS_ID" ] || OS_ID=unknown
    OS_NAME=$(os_field PRETTY_NAME)
    [ -n "$OS_NAME" ] || OS_NAME=$OS_ID
    ID_LIKE=$(os_field ID_LIKE | tr 'A-Z' 'a-z')
    case " $OS_ID $ID_LIKE " in
        *" arch "*|*" steamos "*)                       OS_FAMILY=arch ;;
        *" debian "*|*" ubuntu "*)                      OS_FAMILY=debian ;;
        *" fedora "*|*" rhel "*|*" centos "*|*" suse "*) OS_FAMILY=rpm ;;
    esac

    XDG_CONFIG=${XDG_CONFIG_HOME:-$HOME/.config}
    BINDIR=$PREFIX/bin
    LIBEXECDIR=$PREFIX/libexec
    DATADIR=$PREFIX/share
    LAMDATA=$DATADIR/linux-arctis-manager
    LIBDIR=$PREFIX/lib/linux-arctis-manager
    UNITDIR=$XDG_CONFIG/systemd/user
    RECEIPT=$LIBDIR/install-receipt
    HELPER=$LIBEXECDIR/lam-hidraw-helper
    UNIT_MARK='# Installed by Linux Arctis Manager install.sh'
}

have() { command -v "$1" >/dev/null 2>&1; }

# ver_ge A B: is version A >= B (dotted numbers)?
ver_ge() { [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n1)" = "$2" ]; }

fetch() { # fetch <url> <dest>
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 15 -o "$2" "$1"
}

# ── receipt ────────────────────────────────────────────────────────────────────
receipt_get() { [ -f "$RECEIPT" ] && sed -n "s/^$1=//p" "$RECEIPT" | head -n1 || true; }

# ── conflict detection (distro packages / v2 / foreign units) ──────────────────
pkg_owner() { # pkg_owner <path> -> package name or empty
    # By distro family: e.g. a Fedora system can have dpkg installed too.
    case $OS_FAMILY in
        debian) dpkg -S "$1" 2>/dev/null | head -n1 | sed 's/:.*//' ;;
        rpm)    if o=$(LC_ALL=C rpm -qf --qf '%{NAME}\n' "$1" 2>/dev/null); then echo "$o" | head -n1; fi ;;
        arch)   pacman -Qoq "$1" 2>/dev/null | head -n1 ;;
    esac
    return 0
}

check_conflicts() {
    found=
    for f in /usr/bin/lam-daemon /usr/local/bin/lam-daemon /usr/bin/lam-gui /usr/local/bin/lam-gui \
             /usr/libexec/lam-hidraw-helper /usr/local/libexec/lam-hidraw-helper \
             /usr/lib/systemd/user/lam-daemon.service /usr/local/lib/systemd/user/lam-daemon.service; do
        [ -e "$f" ] && found="$found $f"
    done
    if [ -e "$UNITDIR/lam-daemon.service" ] && ! grep -qF "$UNIT_MARK" "$UNITDIR/lam-daemon.service" 2>/dev/null; then
        found="$found $UNITDIR/lam-daemon.service"
    fi
    [ -n "$found" ] || return 0

    warn "an existing Linux Arctis Manager installation not managed by this script was found:"
    pkgs=
    manual=
    for f in $found; do
        p=$(pkg_owner "$f" || true)
        if [ -n "$p" ]; then
            case " $pkgs " in *" $p "*) ;; *) pkgs="$pkgs $p" ;; esac
        else
            manual="$manual $f"
        fi
    done
    for p in $pkgs; do
        case $OS_FAMILY in
            debian) say "  - installed as package '$p'  ->  sudo apt remove $p" ;;
            rpm)    say "  - installed as package '$p'  ->  sudo dnf remove $p" ;;
            arch)   say "  - installed as package '$p'  ->  sudo pacman -R $p" ;;
            *)      say "  - installed as package '$p' (remove it with your package manager)" ;;
        esac
    done
    for f in $manual; do
        say "  - not owned by any package (remove it by hand, e.g. an old v2 install): $f"
    done
    die "remove the above first, then run this installer again (two copies would fight over the same services)"
}

# ── release resolution ─────────────────────────────────────────────────────────
# Prints "tag|prerelease|asset,asset,..." per release, newest first. Relies on
# GitHub's pretty-printed JSON layout (release keys at 4 spaces, asset keys at
# 8), which avoids needing jq/python on the target.
list_releases() {
    if [ -n "$RELEASES" ] && [ -s "$RELEASES" ]; then cat "$RELEASES"; return 0; fi
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 15 \
        -H 'Accept: application/vnd.github+json' \
        "https://api.github.com/repos/$REPO/releases?per_page=100" | awk '
        function val(s) { sub(/^[^:]*: *"/, "", s); sub(/".*$/, "", s); return s }
        /^  \{/                 { tag = ""; pre = "false"; assets = "" }
        /^    "tag_name":/      { tag = val($0) }
        /^    "prerelease":/    { pre = ($0 ~ /true/) ? "true" : "false" }
        /^        "name":/      { assets = assets (assets == "" ? "" : ",") val($0) }
        /^  \},?$/              { if (tag != "") print tag "|" pre "|" assets }'
}

# The generic tarball links libssl.so.3; a host that ships OpenSSL 4
# (libssl.so.4, e.g. Fedora 45) gets the generic-ossl4 build instead.
host_generic_target() {
    case " $(openssl_installed) " in
        *" libssl.so.4 "*) echo generic-ossl4 ;;
        *)                 echo generic ;;
    esac
}

# Sets TAG, VER, TARBALL (asset name), BASE_URL. Prefers an OS-specific build,
# falls back to "generic"; skips releases lacking the tarball or its signature.
resolve_release() {
    TARGETS="$OS_ID $(host_generic_target) generic"
    [ "$OS_ID" = generic ] && TARGETS="$(host_generic_target) generic"
    listing=$(list_releases) || die "could not query GitHub releases (network down or API rate limit hit?)"
    TAG=
    set -f
    for line in $listing; do
        rtag=${line%%|*}; rest=${line#*|}; rpre=${rest%%|*}; assets=${rest#*|}
        release_wanted "$rtag" "$rpre" || continue
        rver=${rtag#v}
        case ",$assets," in *,SHA256SUMS,*) ;; *) continue ;; esac
        case ",$assets," in *,SHA256SUMS.sig,*) ;; *) continue ;; esac
        for t in $TARGETS; do
            name="lam-${rver}-${ARCH}-${t}.tar.gz"
            case ",$assets," in
                *",$name,"*) TAG=$rtag; VER=$rver; TARBALL=$name; TARGET=$t; break ;;
            esac
        done
        [ -n "$TAG" ] && break
    done
    set +f
    if [ -z "$TAG" ]; then
        if [ -n "$WANT_VERSION" ]; then
            die "no release $WANT_VERSION with a user-level $ARCH build was found"
        fi
        die "no $CHANNEL release with a user-level $ARCH build was found (try --pre-release, or check $ISSUES_URL)"
    fi
    BASE_URL="https://github.com/$REPO/releases/download/$TAG"
    if [ "$TARGET" = generic ] && [ "$OS_ID" != generic ] && [ "$OS_ID" != unknown ]; then
        say "Using the generic build (there is none specific to '$OS_ID')."
        say "If something turns out not to work, please report it: $ISSUES_URL"
    fi
}

# ── download + verify ──────────────────────────────────────────────────────────
download_and_verify() {
    case $SIGNING_PUBKEY in *PLACEHOLDER*) die "this copy of the installer has no release signing key embedded; refusing to install unverified binaries" ;; esac
    have ssh-keygen || die "ssh-keygen (OpenSSH client) is required to verify the release signature"
    have sha256sum  || die "sha256sum is required"
    have tar        || die "tar is required"

    DL=$TMP/dl; mkdir -p "$DL"
    if [ -n "$LOCAL_ASSETS" ]; then
        step "Using local release assets from $LOCAL_ASSETS"
        for f in "$TARBALL" SHA256SUMS SHA256SUMS.sig; do
            [ -f "$LOCAL_ASSETS/$f" ] || die "missing $LOCAL_ASSETS/$f"
            cp "$LOCAL_ASSETS/$f" "$DL/$f"
        done
    else
        step "Downloading $TARBALL ($TAG)"
        for f in "$TARBALL" SHA256SUMS SHA256SUMS.sig; do
            fetch "$BASE_URL/$f" "$DL/$f" || die "download failed: $BASE_URL/$f"
        done
    fi

    verify_signature
    verify_checksum "$TARBALL"

    step "Extracting"
    mkdir -p "$TMP/x"
    tar -xzf "$DL/$TARBALL" -C "$TMP/x"
    SRC=$TMP/x/$(find "$TMP/x" -mindepth 1 -maxdepth 1 -printf '%f\n' | head -n1)
    MANIFEST=$SRC/manifest.txt
    [ -f "$MANIFEST" ] || die "manifest.txt missing from the tarball"
}

verify_signature() { # verifies $DL/SHA256SUMS
    step "Verifying the release signature"
    printf '%s namespaces="%s" %s\n' "$SIGNING_NAMESPACE" "$SIGNING_NAMESPACE" "$SIGNING_PUBKEY" > "$DL/allowed_signers"
    if ! sigout=$(ssh-keygen -Y verify -f "$DL/allowed_signers" -I "$SIGNING_NAMESPACE" \
            -n "$SIGNING_NAMESPACE" -s "$DL/SHA256SUMS.sig" < "$DL/SHA256SUMS" 2>&1); then
        die "signature verification FAILED - nothing was installed or run. ($sigout)"
    fi
    sec "SHA256SUMS signature OK: $(echo "$sigout" | sed -n 's/.*key \(.*\)$/\1/p')"
}

verify_checksum() { # verify_checksum <file in $DL>
    # GitHub renames "~" to "." in asset names; older SHA256SUMS list the former.
    ( cd "$DL" && awk -v f="$1" '{ n = $2; sub(/^\*/, "", n); gsub(/~/, ".", n); if (n == f) print $1 "  " f }' SHA256SUMS \
        | sha256sum -c - >/dev/null 2>&1 ) \
        || die "checksum mismatch for $1 - nothing was installed or run"
    sec "$1 matches the signed checksum"
}

mf() { [ -f "$MANIFEST" ] && sed -n "s/^$1=//p" "$MANIFEST"; }

# ── preflight (read-only; runs before anything is modified) ────────────────────
pkg_hint() { # pkg_hint <lib-or-command> -> package name for this distro family
    case "$OS_FAMILY:$1" in
        debian:libpulse.so.0)  echo libpulse0 ;;        rpm:libpulse.so.0) echo pulseaudio-libs ;;   arch:libpulse.so.0) echo libpulse ;;
        debian:libudev.so.1)   echo libudev1 ;;         rpm:libudev.so.1)  echo systemd-libs ;;      arch:libudev.so.1)  echo systemd-libs ;;
        debian:libssl.so.*|debian:libcrypto.so.*) echo libssl3 ;;
        rpm:libssl.so.*|rpm:libcrypto.so.*)       echo "openssl-libs, or openssl3-libs on Fedora 45+ where openssl-libs is OpenSSL 4" ;;
        arch:libssl.so.*|arch:libcrypto.so.*)     echo openssl ;;
        debian:libgcc_s.so.1)  echo libgcc-s1 ;;        rpm:libgcc_s.so.1) echo libgcc ;;            arch:libgcc_s.so.1) echo gcc-libs ;;
        debian:setcap|debian:getcap) echo libcap2-bin ;; rpm:setcap|rpm:getcap) echo libcap ;;       arch:setcap|arch:getcap) echo libcap ;;
        debian:pkexec) echo policykit-1 ;;              rpm:pkexec) echo polkit ;;                   arch:pkexec) echo polkit ;;
        *) echo "" ;;
    esac
}

# Informational only (never a problem on its own): which libssl sonames the
# host has, and what its package manager can install. Distros ship OpenSSL 3
# or 4 (libssl.so.3 vs libssl.so.4, not interchangeable), so this is what
# decides which tarball variant fits the host.
openssl_installed() {
    ldc=$(command -v ldconfig 2>/dev/null || echo /sbin/ldconfig)
    { "$ldc" -p 2>/dev/null | sed -n 's/^[[:space:]]*\(libssl\.so\.[0-9][0-9.]*\).*/\1/p'; } | sort -u | tr '\n' ' '
}
openssl_installable() {
    case $OS_FAMILY in
        rpm)    have dnf && timeout 60 dnf repoquery --qf '%{name}-%{version}\n' openssl-libs 'openssl*-libs' 2>/dev/null | sort -u | tr '\n' ' ' ;;
        debian) have apt-cache && apt-cache search --names-only '^libssl[0-9]' 2>/dev/null | cut -d' ' -f1 | sort -u | tr '\n' ' ' ;;
        arch)   have pacman && pacman -Si openssl 2>/dev/null | sed -n 's/^Version *: *//p' | tr '\n' ' ' ;;
    esac
}
report_openssl() {
    say "OpenSSL (installed): $(openssl_installed || true)"
    say "OpenSSL (installable): $(openssl_installable || true)"
}

PRE_PROBLEMS=
add_problem() { PRE_PROBLEMS="$PRE_PROBLEMS
  - $1"; }

preflight() {
    step "Checking prerequisites"
    m_arch=$(mf arch)
    [ "$m_arch" = "$ARCH" ] || add_problem "build is for $m_arch but this machine is $ARCH"

    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')
    gmin=$(mf glibc_min)
    if [ -z "$glibc" ]; then
        add_problem "glibc not detected (musl-based systems such as Alpine are not supported)"
    elif ! ver_ge "$glibc" "$gmin"; then
        add_problem "glibc $glibc is older than the required $gmin (this OS is too old for the prebuilt binaries)"
    fi

    for cmd in $(mf cmd); do
        have "$cmd" || add_problem "missing command: $cmd$(h=$(pkg_hint "$cmd"); [ -n "$h" ] && echo " (package: $h)")"
    done
    for alt in $(mf cmd_any); do
        ok=0; for cmd in $(echo "$alt" | tr '|' ' '); do have "$cmd" && ok=1; done
        [ "$ok" = 1 ] || add_problem "need one of: $(echo "$alt" | sed 's/|/, /g')"
    done
    have setcap || add_problem "missing command: setcap$(h=$(pkg_hint setcap); [ -n "$h" ] && echo " (package: $h)")"

    if have systemctl; then
        systemctl --user show-environment >/dev/null 2>&1 \
            || add_problem "no systemd user session reachable (systemctl --user failed); log in graphically or enable lingering"
    fi

    report_openssl

    if have ldd; then
        for lib in $(ldd "$SRC/ladspa/librnnoise_ladspa.so" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found.*/\1/p'); do
            warn "noise cancellation needs a missing library: $lib"
        done
        for bin in "$SRC/bin/lam-daemon" "$SRC/libexec/lam-hidraw-helper"; do
            for lib in $(ldd "$bin" 2>&1 | sed -n 's/^[[:space:]]*\(.*\) => not found.*/\1/p'); do
                h=$(pkg_hint "$lib")
                add_problem "missing shared library for $(basename "$bin"): $lib${h:+ (package: $h)}"
            done
        done
    else
        warn "ldd not found: skipping the shared-library check"
    fi

    if have pactl; then
        pactl info >/dev/null 2>&1 || warn "no PipeWire/PulseAudio server answered (pactl info); the daemon needs one at run time"
    else
        warn "pactl not found: cannot verify that a PipeWire/PulseAudio server is running"
    fi
}

report() { # environment block for bug reports
    cat <<EOF
\`\`\`
Installer:     install.sh ($CMD, channel=$CHANNEL${WANT_VERSION:+, version=$WANT_VERSION})
OS:            $OS_NAME (ID=$OS_ID, family=$OS_FAMILY, VARIANT_ID=$(os_field VARIANT_ID))
Kernel/arch:   $(uname -sr) / $ARCH
glibc:         $(getconf GNU_LIBC_VERSION 2>/dev/null || echo none)
Release:       ${TAG:-unresolved} / ${TARBALL:-n/a}
Build floor:   glibc >= $(mf glibc_min 2>/dev/null || echo '?')
systemd:       $(systemctl --version 2>/dev/null | head -n1 || echo none)
Audio server:  $(pactl info 2>/dev/null | sed -n 's/^Server Name: //p' || echo unknown)
Problems:${PRE_PROBLEMS:- none}
\`\`\`
EOF
}

preflight_or_exit() {
    if [ -n "$PRE_PROBLEMS" ]; then
        printf '\n%s Prerequisites are not met - nothing was changed:%s\n' "$(c '1;31' 'error:')" "$PRE_PROBLEMS" >&2
        if [ "$OS_ID" = steamos ]; then
            say "" >&2
            say "On SteamOS the root filesystem is read-only and system updates erase manual package installs;" >&2
            say "if a library is missing here, that is a bug in our build - please report it." >&2
        else
            say "" >&2
            say "Install the missing pieces with your package manager and run the installer again." >&2
        fi
        say "If you think this is a bug, open an issue and paste this report: $ISSUES_URL" >&2
        report >&2
        exit 1
    fi
    sec "all prerequisites satisfied"
}

# release_wanted <tag> <prerelease>: does it match the version / channel asked?
release_wanted() {
    v=${1#v}
    major=${v%%.*}
    case $major in ''|*[!0-9]*) return 1 ;; esac
    [ "$major" -ge "$MIN_MAJOR" ] || return 1
    if [ -n "$WANT_VERSION" ]; then [ "$v" = "$WANT_VERSION" ]; return; fi
    if [ "$2" = true ] && [ "$CHANNEL" = stable ]; then return 1; fi
    return 0
}

fetch_release_list() {
    list_releases > "$TMP/releases" || die "could not query GitHub releases (network down or API rate limit hit?)"
    [ -s "$TMP/releases" ] || die "GitHub returned no releases (API rate limit hit?)"
    RELEASES=$TMP/releases
}

has_stable_release() {
    awk -F'|' -v min="$MIN_MAJOR" '$2 == "false" { v = $1; sub(/^v/, "", v); if (v + 0 >= min) found = 1 }
        END { exit !found }' "$RELEASES"
}

choose_channel() {
    if [ "$CHANNEL" = stable ] && [ -z "$WANT_VERSION" ] && ! has_stable_release; then
        die "there is no stable v$MIN_MAJOR release yet: use --pre-release"
    fi
    if [ -n "$CHANNEL" ] || [ -n "$WANT_VERSION" ]; then CHANNEL=${CHANNEL:-pre-release}; return 0; fi
    if has_stable_release; then
        choose "Which version do you want?" 1 \
            "stable" "unstable (newest pre-release: new features, more bugs)"
        if [ "$CHOICE" = 1 ]; then CHANNEL=stable; else CHANNEL=pre-release; fi
        return 0
    fi
    say "There is no stable v$MIN_MAJOR release yet; the unstable (pre-release) version is the one to install for now."
    ask_yn "Install the unstable version?" y || die "nothing to install until the first stable v$MIN_MAJOR release"
    CHANNEL=pre-release
}

# ── v2 (and older) detection and removal ───────────────────────────────────────
# v2 was a Python daemon run by arctis-manager.service, installed with pipx or
# pip in the user's home, or on Arch with an AUR package.
V2_UNIT=arctis-manager.service
V2_UDEV_RULES='/etc/udev/rules.d/91-steelseries-arctis.rules /usr/lib/udev/rules.d/91-steelseries-arctis.rules'

pipx_venv_v2() {
    for h in "${PIPX_HOME:-}" "${XDG_DATA_HOME:-$HOME/.local/share}/pipx" "$HOME/.local/pipx"; do
        [ -n "$h" ] || continue
        for d in "$h"/venvs/linux-arctis-manager/lib/python*/site-packages/linux_arctis_manager-[012].*; do
            if [ -e "$d" ]; then echo "$h"; return 0; fi
        done
    done
    return 1
}

pip_user_v2() { # prints the python versions (e.g. 3.13) holding a v2 --user install
    for d in "$HOME"/.local/lib/python*/site-packages/linux_arctis_manager-[012].*.dist-info; do
        [ -e "$d" ] || continue
        echo "$d" | sed -n 's|.*/lib/python\([0-9.]*\)/site-packages/.*|\1|p'
    done | sort -u
}

installed_version() { # installed_version <package> -> version or empty
    case $PM in
        pacman) pacman -Q "$1" 2>/dev/null | awk -v p="$1" '$1 == p { print $2 }' ;;
        apt)    dpkg-query -W -f='${db:Status-Abbrev} ${Version}\n' "$1" 2>/dev/null | awk '$1 == "ii" { print $2 }' ;;
        dnf)    LC_ALL=C rpm -q --qf '%{VERSION}\n' "$1" 2>/dev/null | grep -v 'not installed' ;;
    esac
}

distro_v2_packages() {
    {
        for p in linux-arctis-manager linux-arctis-manager-git; do
            v=$(installed_version "$p" || true)
            case ${v#*:} in [012].*) echo "$p" ;; esac
        done
        # Older packages go by other names: whoever ships the old service.
        if [ -e /usr/lib/systemd/user/$V2_UNIT ]; then pkg_owner /usr/lib/systemd/user/$V2_UNIT; fi
    } | sort -u
}

# PIDs of v2's processes: Python running the lam-daemon / lam-gui entry points
# (v3's daemon is a native binary and its GUI is started with "python -m").
v2_pids() { # v2_pids <daemon|gui>
    have pgrep || return 0
    pgrep -u "$(id -u)" -f "python[0-9.]* ([^ ]+ )*[^ ]*/lam-$1( |\$)" 2>/dev/null || true
}

handle_v2() { # handle_v2 [uninstall]
    v2_pipx=$(pipx_venv_v2 || true)
    v2_pip=$(pip_user_v2)
    v2_pkgs=$(distro_v2_packages | tr '\n' ' ')
    v2_unit=
    if [ -e "$UNITDIR/$V2_UNIT" ]; then v2_unit=$UNITDIR/$V2_UNIT; fi
    v2_running=$(v2_pids daemon)
    [ -n "$v2_pipx$v2_pip$v2_pkgs$v2_unit$v2_running" ] || return 0

    warn "an older (v2) Linux Arctis Manager was found:"
    [ -z "$v2_pipx" ]    || say "  - pipx install in $v2_pipx/venvs/linux-arctis-manager"
    for pv in $v2_pip; do say "  - pip --user install for Python $pv"; done
    [ -z "$v2_pkgs" ]    || say "  - distro package(s): $v2_pkgs"
    [ -z "$v2_unit" ]    || say "  - service file $v2_unit"
    [ -z "$v2_running" ] || say "  - daemon running (PID $(echo $v2_running))"
    if [ "$DRY_RUN" = 1 ] || [ "$DIAGNOSE" = 1 ]; then say "(nothing is removed in this mode)"; return 0; fi
    if ! ask_yn "Uninstall v2 now? Your settings are kept." y; then
        [ "${1:-}" != uninstall ] || return 0
        die "v2 cannot run next to v3 and has to be removed first; nothing was changed"
    fi

    if [ -e "$HOME/.config/autostart/ArctisManagerSystray.desktop" ] \
            || [ -L "$HOME/.config/autostart/ArctisManagerSystray.desktop" ]; then
        AUTOSTART_WANTED=1
    fi

    step "Stopping v2"
    if have systemctl; then systemctl --user disable --now $V2_UNIT >/dev/null 2>&1 || true; fi
    pids="$(v2_pids daemon) $(v2_pids gui)"
    for pid in $pids; do kill "$pid" 2>/dev/null || true; done
    sleep 1
    for pid in $(v2_pids daemon) $(v2_pids gui); do kill -9 "$pid" 2>/dev/null || true; done

    step "Removing v2"
    if [ -n "$v2_pkgs" ]; then
        case $PM in
            pacman) as_root pacman -R $(yes_flag --noconfirm) $v2_pkgs ;;
            apt)    as_root apt-get remove $(yes_flag -y) $v2_pkgs ;;
            dnf)    as_root dnf remove $(yes_flag -y) $v2_pkgs ;;
        esac || die "could not remove: $v2_pkgs"
    fi
    if [ -n "$v2_pipx" ]; then
        if have pipx; then
            PIPX_HOME=$v2_pipx pipx uninstall linux-arctis-manager || die "pipx uninstall failed"
        else
            rm -rf "$v2_pipx/venvs/linux-arctis-manager"
            for b in lam-cli lam-daemon lam-gui; do
                if [ -L "$HOME/.local/bin/$b" ] && [ ! -e "$HOME/.local/bin/$b" ]; then rm -f "$HOME/.local/bin/$b"; fi
            done
        fi
    fi
    for pv in $v2_pip; do
        if ! { have "python$pv" && PIP_BREAK_SYSTEM_PACKAGES=1 "python$pv" -m pip uninstall -y linux-arctis-manager; }; then
            # That Python (or its pip) is gone, typically after a distro upgrade.
            sp=$HOME/.local/lib/python$pv/site-packages
            rm -rf "$sp/linux_arctis_manager" "$sp"/linux_arctis_manager-[012].*.dist-info
            rm -f "$HOME/.local/bin/lam-cli" "$HOME/.local/bin/lam-daemon" "$HOME/.local/bin/lam-gui"
        fi
    done

    rm -f "$UNITDIR/$V2_UNIT"
    # The same file names belong to v3 when this script installed it.
    if [ ! -f "$RECEIPT" ]; then
        rm -f "$DATADIR/applications/ArctisManager.desktop" "$DATADIR/applications/ArctisManagerSystray.desktop" \
              "$HOME/.config/autostart/ArctisManagerSystray.desktop" "$DATADIR/icons/arctis-manager.svg"
    fi
    if have systemctl; then systemctl --user daemon-reload || true; fi

    for rule in $V2_UDEV_RULES; do
        [ -e "$rule" ] || continue
        [ -z "$(pkg_owner "$rule" || true)" ] || continue
        if ask_yn "Remove the v2 udev rule $rule (needs root; v3 does not use it)?" y; then
            as_root rm -f "$rule" || warn "could not remove $rule"
        fi
    done
    devices=${XDG_CONFIG_HOME:-$HOME/.config}/arctis_manager/devices
    if [ -d "$devices" ]; then
        backup=$devices.v2-backup
        [ ! -e "$backup" ] || backup=$backup.$$
        mv "$devices" "$backup"
        say "v2 device definitions are not compatible with v3: moved to $backup"
    fi
    sec "v2 removed"
}

# ── platform and desktop ───────────────────────────────────────────────────────
detect_pm() {
    case $OS_FAMILY in
        arch)   if have pacman; then PM=pacman; fi ;;
        debian) if have apt-get && have dpkg; then PM=apt; fi ;;
        rpm)    if have dnf; then PM=dnf; fi ;;
    esac
}

# Read-only / image-based systems, where installing packages is not the way.
immutable_os() { [ "$OS_ID" = steamos ] || [ -e /run/ostree-booted ]; }

ubuntu_version() { # ubuntu_version <codename>
    case $1 in
        noble) echo 24.04 ;; oracular) echo 24.10 ;; plucky) echo 25.04 ;;
        questing) echo 25.10 ;; resolute) echo 26.04 ;; stonking) echo 26.10 ;;
    esac
}

# Sets PKG_FAMILY + PKG_VERSION (what to look for in the release) and EXACT
# (1 when packages are built for precisely this distro).
pkg_platform() {
    ver=$(os_field VERSION_ID)
    code=$(os_field VERSION_CODENAME)
    PKG_FAMILY=; PKG_VERSION=; EXACT=0
    case $PM in
        pacman)
            PKG_FAMILY=arch
            if [ "$OS_ID" = arch ]; then EXACT=1; fi ;;
        dnf)
            PKG_FAMILY=fedora
            if [ "$OS_ID" = fedora ]; then PKG_VERSION=$ver; EXACT=1
            else
                case " $OS_ID $ID_LIKE " in
                    *" rhel "*|*" centos "*) PKG_FAMILY= ;;
                    *) PKG_VERSION=$(rpm -E '%{?fedora}' 2>/dev/null || true) ;;
                esac
            fi ;;
        apt)
            ubase=$(ubuntu_version "$(os_field UBUNTU_CODENAME)")
            case $OS_ID in
                debian)
                    PKG_FAMILY=debian; PKG_VERSION=$ver
                    case $code in
                        bookworm) PKG_VERSION=12 ;; trixie) PKG_VERSION=13 ;; forky) PKG_VERSION=14 ;; sid) PKG_VERSION=99 ;;
                    esac
                    EXACT=1 ;;
                ubuntu)    PKG_FAMILY=ubuntu; PKG_VERSION=$ver; EXACT=1 ;;
                linuxmint)
                    if [ -n "$ubase" ]; then PKG_FAMILY=linux-mint; PKG_VERSION=$ver; EXACT=1
                    else PKG_FAMILY=debian; fi ;; # LMDE: resolved below
                *)
                    if [ -n "$ubase" ]; then PKG_FAMILY=ubuntu; PKG_VERSION=$ubase
                    else PKG_FAMILY=debian; fi ;;
            esac
            if [ "$PKG_FAMILY" = debian ] && [ "$OS_ID" != debian ]; then
                case $(os_field DEBIAN_CODENAME) in
                    bookworm) PKG_VERSION=12 ;; trixie) PKG_VERSION=13 ;;
                    *) case $(cat /etc/debian_version 2>/dev/null) in 12*) PKG_VERSION=12 ;; 13*) PKG_VERSION=13 ;; esac ;;
                esac
            fi ;;
    esac
}

# deb_slug <asset names, comma separated>: the slug to use for PKG_FAMILY /
# PKG_VERSION - the same version, else the newest older one (for Linux Mint,
# else any of the same major). Prints "slug exact|closest".
deb_slug() {
    echo "$1" | tr ',' '\n' \
        | sed -n "s/^linux-arctis-manager_.*+$PKG_FAMILY-\([a-z0-9-]*\)-[0-9]*_amd64\.deb\$/\1/p" \
        | awk -v want="$PKG_VERSION" -v fam="$PKG_FAMILY" '
            function num(v,   a) { split(v, a, /[.-]/); return a[1] * 100 + a[2] }
            BEGIN { dn["bookworm"] = 12; dn["trixie"] = 13; dn["forky"] = 14 }
            {
                v = (fam == "debian") ? dn[$1] : $1
                if (v == "" || want == "") next
                n = num(v); w = num(want)
                if (n == w) { exact = $1 }
                else if (n < w && n > best) { best = n; slug = $1 }
                if (fam == "linux-mint" && int(n / 100) == int(w / 100)) mint = $1
            }
            END {
                if (exact != "") print exact " exact"
                else if (mint != "") print mint " closest"
                else if (slug != "") print slug " closest"
            }'
}

asset_like() { # asset_like <assets> <glob>: first matching asset name
    for a in $(echo "$1" | tr ',' ' '); do
        # shellcheck disable=SC2254 # the glob is meant to expand as a pattern
        case $a in $2) echo "$a"; return 0 ;; esac
    done
    return 1
}

pkg_glob() { # pkg_glob <package name>
    case $PM in
        pacman) case $1 in
                    linux-arctis-manager) echo "$1-[0-9]*-$ARCH.pkg.tar.zst" ;;
                    *)                    echo "$1-[0-9]*-any.pkg.tar.zst" ;;
                esac ;;
        dnf)    case $1 in
                    linux-arctis-manager) echo "$1-[0-9]*.fc$PKG_VERSION.$ARCH.rpm" ;;
                    *)                    echo "$1-[0-9]*.fc$PKG_VERSION.noarch.rpm" ;;
                esac ;;
        apt)    case $1 in
                    linux-arctis-manager) echo "${1}_*+$PKG_FAMILY-$SLUG-*_amd64.deb" ;;
                    *)                    echo "${1}_*+$PKG_FAMILY-$SLUG-*_all.deb" ;;
                esac ;;
    esac
}

# Newest release of the channel carrying a signed package usable here. Sets
# TAG, VER, ASSETS, BASE_URL, SLUG, and clears EXACT for a "closest" match.
resolve_pkg_release() {
    TAG=
    [ -n "$PKG_FAMILY" ] || return 1
    [ "$ARCH" = x86_64 ] || return 1
    set -f
    for line in $(cat "$RELEASES"); do
        rtag=${line%%|*}; rest=${line#*|}; rpre=${rest%%|*}; assets=${rest#*|}
        release_wanted "$rtag" "$rpre" || continue
        case ",$assets," in *,SHA256SUMS,*) ;; *) continue ;; esac
        case ",$assets," in *,SHA256SUMS.sig,*) ;; *) continue ;; esac
        SLUG=; match=
        if [ "$PM" = apt ]; then
            found=$(deb_slug "$assets")
            [ -n "$found" ] || continue
            SLUG=${found% *}; match=${found#* }
        fi
        asset_like "$assets" "$(pkg_glob linux-arctis-manager)" >/dev/null || continue
        if [ "$match" = closest ]; then EXACT=0; fi
        TAG=$rtag; VER=${rtag#v}; ASSETS=$assets
        break
    done
    set +f
    [ -n "$TAG" ] || return 1
    BASE_URL="https://github.com/$REPO/releases/download/$TAG"
}

# Sets METHOD to "package" or "user".
choose_method() {
    if [ "$METHOD" = user ]; then return 0; fi
    if [ "$DIAGNOSE" = 1 ]; then METHOD=user; return 0; fi
    reason=
    if immutable_os; then reason="this system is image-based / read-only"
    elif [ -z "$PM" ]; then reason="no supported package manager (pacman, apt, dnf)"
    else
        pkg_platform
        resolve_pkg_release || reason="the releases carry no package for $OS_NAME ($ARCH)"
    fi
    if [ -n "$reason" ]; then
        [ "$METHOD" != package ] || die "cannot install packages: $reason"
        say "Installing into your home directory: $reason."
        METHOD=user
        return 0
    fi
    if [ "$METHOD" = package ] || [ "$EXACT" = 1 ]; then METHOD=package; return 0; fi

    what=$(asset_like "$ASSETS" "$(pkg_glob linux-arctis-manager)")
    # Debian packages built for another release may not install; Arch and
    # Fedora derivatives normally take their parent's packages as they are.
    def=1; [ "$PM" != apt ] || def=2
    choose "There is no package made specifically for $OS_NAME. How do you want to install?" "$def" \
        "system package $what" \
        "user-level install into ~/.local (works on any distro)"
    if [ "$CHOICE" = 1 ]; then METHOD=package; else METHOD=user; fi
}

# ── package installation ───────────────────────────────────────────────────────
as_root() {
    if [ "$(id -u)" = 0 ]; then "$@"; return; fi
    if have sudo; then elevate=sudo
    elif have doas; then elevate=doas
    elif have pkexec; then elevate=pkexec
    else die "need sudo, doas or pkexec to run: $*"; fi
    # Under `curl | sh` stdin is this script: give the command the terminal.
    if has_tty; then "$elevate" "$@" </dev/tty; else "$elevate" "$@" </dev/null; fi
}

yes_flag() { if [ "$ASSUME_YES" = 1 ]; then echo "$1"; fi; }

# Which optional packages go along: what the desktop calls for, plus whatever is
# already installed (it has to be upgraded together with the main package).
select_extras() {
    DE_PKGS=
    desktop=$(echo "${XDG_CURRENT_DESKTOP:-}:${XDG_SESSION_DESKTOP:-}" | tr 'a-z' 'A-Z')
    if [ "$desktop" = : ]; then
        if have plasmashell; then desktop=KDE; elif have gnome-shell; then desktop=GNOME; fi
    fi
    want_lang=n
    case ${LC_ALL:-${LC_MESSAGES:-${LANG:-en}}} in en*|C|C.*|POSIX) ;; *) want_lang=y ;; esac

    case $desktop in
        *KDE*|*PLASMA*)
            if ask_yn "KDE Plasma detected: install the Plasma widget?" y; then
                DE_PKGS="linux-arctis-manager-plasma-widget"
            fi ;;
        *GNOME*)
            if ask_yn "GNOME detected: install the GNOME Shell extension?" y; then
                DE_PKGS="linux-arctis-manager-gnome-extension"
            fi ;;
    esac
    for p in linux-arctis-manager-plasma-widget linux-arctis-manager-gnome-extension; do
        case " $DE_PKGS " in *" $p "*) continue ;; esac
        [ -z "$(installed_version "$p" || true)" ] || DE_PKGS="$DE_PKGS $p"
    done
    # The widget and the extension depend on the translations.
    if [ -n "$DE_PKGS" ] || [ -n "$(installed_version linux-arctis-manager-lang || true)" ]; then
        DE_PKGS="linux-arctis-manager-lang $DE_PKGS"
    elif [ "$want_lang" = y ] && ask_yn "Install the translations package?" y; then
        DE_PKGS=linux-arctis-manager-lang
    fi
}

# A user-level install or a hand-built one would shadow the packaged units.
check_package_conflicts() {
    if [ -f "$RECEIPT" ]; then
        warn "a user-level install ($(receipt_get version)) exists; it would take precedence over the package."
        if [ "$DRY_RUN" = 1 ]; then say "(dry run: not removed)"; return 0; fi
        ask_yn "Remove it? Your settings are kept." y || die "keep one of the two: re-run with --method user to upgrade it"
        remove_user_install
    fi
    found=
    for f in /usr/local/bin/lam-daemon /usr/local/libexec/lam-hidraw-helper \
             /usr/local/lib/systemd/user/lam-daemon.service "$UNITDIR/lam-daemon.service"; do
        [ -e "$f" ] && found="$found $f"
    done
    [ -z "$found" ] || die "remove this hand-made install first (e.g. 'sudo make uninstall' in its source tree):$found"
}

download_packages() { # download_packages <package name>...
    have ssh-keygen || die "ssh-keygen (OpenSSH client) is required to verify the release signature"
    have sha256sum  || die "sha256sum is required"
    DL=$TMP/dl; mkdir -p "$DL"
    # apt reads local packages as the unprivileged _apt user.
    chmod 755 "$TMP" "$DL"
    for f in SHA256SUMS SHA256SUMS.sig; do
        fetch "$BASE_URL/$f" "$DL/$f" || die "download failed: $BASE_URL/$f"
    done
    verify_signature
    PKG_FILES=
    for p in "$@"; do
        if ! f=$(asset_like "$ASSETS" "$(pkg_glob "$p")"); then
            [ "$p" != linux-arctis-manager ] || die "no $p package in $TAG"
            warn "release $TAG has no $p package for this system: skipping it"
            continue
        fi
        step "Downloading $f"
        fetch "$BASE_URL/$f" "$DL/$f" || die "download failed: $BASE_URL/$f"
        verify_checksum "$f"
        PKG_FILES="$PKG_FILES $DL/$f"
    done
}

install_from_copr() { # install_from_copr <package name>...
    project=elegos/linux-arctis-manager; other=$project-testing
    if [ "$CHANNEL" != stable ]; then other=$project; project=$project-testing; fi
    if [ "$DRY_RUN" = 1 ]; then
        say "Dry run, would run: sudo dnf copr enable $project && sudo dnf install $*"
        exit 0
    fi
    confirm "$(sec 'Installation plan')
  Enable the COPR repository $project and install: $*
  (needs root; you will be asked for your password)."
    as_root dnf copr disable "$other" >/dev/null 2>&1 || true
    as_root dnf copr enable $(yes_flag -y) "$project" || die "could not enable the COPR repository $project"
    as_root dnf install $(yes_flag -y) --refresh "$@" || die "dnf install failed"
    # "install" leaves an already installed package at its old version.
    as_root dnf upgrade $(yes_flag -y) "$@" || die "dnf upgrade failed"
}

do_package_install() {
    check_package_conflicts
    select_extras
    pkgs="linux-arctis-manager $DE_PKGS"

    if [ "$PM" = dnf ] && [ -z "$WANT_VERSION" ] \
            && ask_yn "Add the COPR repository, so that dnf keeps the app up to date?" y; then
        install_from_copr $pkgs
    else
        step "Selected release $TAG"
        download_packages $pkgs
        if [ "$DRY_RUN" = 1 ]; then
            say ""; say "Dry run: the packages were verified, nothing was installed."
            exit 0
        fi
        confirm "$(sec 'Installation plan')
  Install with $PM (needs root; you will be asked for your password):
$(for f in $PKG_FILES; do echo "    $(basename "$f")"; done)"
        case $PM in
            pacman) if [ "$REINSTALL" = 1 ]; then needed=; else needed=--needed; fi
                    as_root pacman -U $needed $(yes_flag --noconfirm) $PKG_FILES ;;
            apt)    if [ "$REINSTALL" = 1 ]; then re=--reinstall; else re=; fi
                    as_root apt-get install $re $(yes_flag -y) $PKG_FILES ;;
            dnf)    if [ "$REINSTALL" = 1 ] && [ -n "$(installed_version linux-arctis-manager || true)" ]; then verb=reinstall; else verb=install; fi
                    as_root dnf $verb $(yes_flag -y) $PKG_FILES ;;
        esac || die "package installation failed. Report it: $ISSUES_URL (or try --method user)"
    fi
    finish_package_install
}

finish_package_install() {
    step "Enabling and (re)starting the services"
    if ! start_services; then
        journalctl --user -u lam-daemon.service -u lam-hidraw-helper.service -n 25 --no-pager 2>/dev/null || true
        die "the packages are installed but the services did not start. Report it: $ISSUES_URL"
    fi
    refresh_desktop_caches
    enable_desktop_integration /usr/share/applications
    say ""
    step "Linux Arctis Manager installed. Launch it from your application menu, or run: lam-gui"
    say "Issues and device support requests: $ISSUES_URL"
}

enable_desktop_integration() { # enable_desktop_integration <applications dir>
    if [ "$AUTOSTART_WANTED" = 1 ] && [ -e "$1/ArctisManagerSystray.desktop" ]; then
        mkdir -p "$HOME/.config/autostart"
        ln -sf "$1/ArctisManagerSystray.desktop" "$HOME/.config/autostart/ArctisManagerSystray.desktop"
        say "Tray autostart at login restored."
    fi
    case " $DE_PKGS " in
        *" linux-arctis-manager-gnome-extension "*)
            gnome-extensions enable "$EXT_UUID" >/dev/null 2>&1 \
                || say "Log out and back in, then run: gnome-extensions enable $EXT_UUID" ;;
        *" linux-arctis-manager-plasma-widget "*)
            say "To show the widget: right-click the panel, 'Add Widgets...', 'Arctis Manager'." ;;
    esac
}

do_install() {
    detect_pm
    handle_v2
    if [ -z "$LOCAL_ASSETS" ]; then
        fetch_release_list
        choose_channel
    else
        CHANNEL=${CHANNEL:-pre-release}
    fi
    choose_method
    if [ "$METHOD" = package ]; then do_package_install; else do_user_install; fi
}

# ── user-level installation ────────────────────────────────────────────────────
NEWRECEIPT=
track() { printf '%s=%s\n' "$1" "$2" >> "$NEWRECEIPT"; }

install_file() { # install_file <mode> <src> <dst>   (rename over: no ETXTBSY)
    mkdir -p "$(dirname "$3")"
    cp "$2" "$3.new.$$"; chmod "$1" "$3.new.$$"; mv -f "$3.new.$$" "$3"
    track file "$3"
}

replace_dir() { # replace_dir <src> <dst>
    rm -rf "$2"; mkdir -p "$(dirname "$2")"; cp -a "$1" "$2"
    track dir "$2"
}

ROLLBACK=
rollback_stash() { # move an existing path aside (rename keeps xattrs/owner)
    [ -e "$1" ] || return 0
    mkdir -p "$ROLLBACK"
    mv "$1" "$ROLLBACK/$(echo "$1" | tr '/' '%')"
}
rollback_copy() { # hardlinked backup copy of a directory tree
    [ -e "$1" ] || return 0
    mkdir -p "$ROLLBACK"
    cp -al "$1" "$ROLLBACK/$(echo "$1" | tr '/' '%')"
}
rollback_restore() {
    [ -d "$ROLLBACK" ] || return 0
    for f in "$ROLLBACK"/*; do
        [ -e "$f" ] || continue
        orig=$(basename "$f" | tr '%' '/')
        rm -rf "$orig"; mv "$f" "$orig"
    done
}

setup_python() {
    uvdir=$LIBDIR/uv
    mkdir -p "$uvdir"
    uv_asset=$(mf uv_asset); uv_sha=$(mf uv_sha256); uv_ver=$(mf uv_version)
    if [ ! -x "$uvdir/uv" ] || [ "$("$uvdir/uv" --version 2>/dev/null | awk '{print $2}')" != "$uv_ver" ]; then
        step "Downloading uv $uv_ver"
        fetch "https://github.com/astral-sh/uv/releases/download/$uv_ver/$uv_asset" "$TMP/$uv_asset" \
            || die "uv download failed"
        echo "$uv_sha  $TMP/$uv_asset" | sha256sum -c - >/dev/null 2>&1 \
            || die "uv checksum mismatch (expected $uv_sha, pinned in the signed manifest)"
        sec "uv archive matches the checksum pinned in the signed manifest"
        mkdir -p "$TMP/uvx"; tar -xzf "$TMP/$uv_asset" -C "$TMP/uvx"
        cp "$(find "$TMP/uvx" -name uv -type f | head -n1)" "$uvdir/uv.new"; chmod 755 "$uvdir/uv.new"; mv -f "$uvdir/uv.new" "$uvdir/uv"
    fi
    export UV_NO_CONFIG=1 UV_PYTHON_INSTALL_DIR="$LIBDIR/python" UV_PYTHON_PREFERENCE=only-managed \
           UV_LINK_MODE=copy
    py=$(mf python)
    step "Preparing Python $py (standalone build, verified by uv)"
    "$uvdir/uv" python install --no-bin "$py" >/dev/null 2>&1 || die "could not install the standalone Python $py"
    venv=$LIBDIR/venv
    lock=$SRC/python/requirements.lock.txt
    uvpy="$venv/bin/python"
    cur=
    if [ -x "$uvpy" ]; then cur=$("$uvpy" -c 'import sys; print("%d.%d" % sys.version_info[:2])' 2>/dev/null || true); fi
    if [ -n "$cur" ] && [ "$cur" = "$py" ]; then
        # Upgrade in place: only the packages that differ are fetched. The
        # rollback copy is hardlinked (same filesystem), so it costs ~nothing.
        rollback_copy "$venv"
        if cmp -s "$lock" "$LIBDIR/python.lock" 2>/dev/null; then
            step "Python dependencies unchanged, updating the application only"
        else
            step "Updating the Python dependencies (only what changed is downloaded)"
            "$uvdir/uv" pip sync --quiet --python "$uvpy" --require-hashes "$lock"
        fi
        "$uvdir/uv" pip install --quiet --python "$uvpy" --reinstall --no-deps "$SRC"/python/*.whl
    else
        rollback_stash "$venv"
        step "Creating the virtual environment and installing locked dependencies"
        "$uvdir/uv" venv --quiet --python "$py" "$venv"
        "$uvdir/uv" pip install --quiet --python "$uvpy" --require-hashes --no-deps -r "$lock"
        "$uvdir/uv" pip install --quiet --python "$uvpy" --no-deps "$SRC"/python/*.whl
    fi
    rollback_stash "$LIBDIR/python.lock"
    cp "$lock" "$LIBDIR/python.lock"
    track dir "$LIBDIR/venv"
}

write_gui_wrapper() {
    mkdir -p "$BINDIR"
    cat > "$BINDIR/lam-gui.new.$$" <<EOF
#!/bin/sh
# The venv ships its own Qt, which system plugins are not built for (#103).
unset QT_PLUGIN_PATH
exec "$LIBDIR/venv/bin/python3" \\
     -m linux_arctis_manager.scripts.gui "\$@"
EOF
    chmod 755 "$BINDIR/lam-gui.new.$$"; mv -f "$BINDIR/lam-gui.new.$$" "$BINDIR/lam-gui"
    track file "$BINDIR/lam-gui"
}

install_units() {
    mkdir -p "$UNITDIR/lam-daemon.service.d"
    for u in lam-hidraw-helper lam-daemon; do
        { echo "$UNIT_MARK"
          sed -e "s|@BINDIR@|$BINDIR|g" -e "s|@LIBEXECDIR@|$LIBEXECDIR|g" "$SRC/systemd/user/$u.service.in"; } \
            > "$UNITDIR/$u.service"
        track file "$UNITDIR/$u.service"
    done
    # The binaries bake in the packaged data dir; point them at this prefix.
    { echo "$UNIT_MARK"; echo '[Service]'; echo "Environment=LAM_DATADIR=$LAMDATA"; } \
        > "$UNITDIR/lam-daemon.service.d/10-lam-datadir.conf"
    track file "$UNITDIR/lam-daemon.service.d/10-lam-datadir.conf"
    track dir_if_empty "$UNITDIR/lam-daemon.service.d"
}

install_files() {
    install_file 755 "$SRC/bin/lam-daemon" "$BINDIR/lam-daemon"
    install_file 755 "$SRC/libexec/lam-hidraw-helper" "$HELPER"
    replace_dir "$SRC/share/linux-arctis-manager" "$LAMDATA"
    # Used by the daemon when the system has no RNNoise plugin of its own.
    [ ! -d "$SRC/ladspa" ] || replace_dir "$SRC/ladspa" "$LIBDIR/ladspa"
    replace_dir "$SRC/share/plasma/plasmoids/name.giacomofurlan.arctismanager" "$DATADIR/plasma/plasmoids/name.giacomofurlan.arctismanager"
    replace_dir "$SRC/share/gnome-shell/extensions/arctis-manager@giacomofurlan.name" "$DATADIR/gnome-shell/extensions/arctis-manager@giacomofurlan.name"
    replace_dir "$SRC/share/wireplumber/scripts/lam" "$DATADIR/wireplumber/scripts/lam"
    install_file 644 "$SRC/share/wireplumber/wireplumber.conf.d/51-lam-sink-visibility.conf" \
        "$XDG_CONFIG/wireplumber/wireplumber.conf.d/51-lam-sink-visibility.conf"
    for ic in arctis-manager arctis-manager-symbolic; do
        install_file 644 "$SRC/share/icons/hicolor/scalable/apps/$ic.svg" "$DATADIR/icons/hicolor/scalable/apps/$ic.svg"
    done
    for d in "$SRC"/share/applications/*.desktop; do
        out=$DATADIR/applications/$(basename "$d")
        mkdir -p "$DATADIR/applications"
        sed "s|^Exec=lam-gui|Exec=$BINDIR/lam-gui|" "$d" > "$out"; chmod 644 "$out"
        track file "$out"
    done
    write_gui_wrapper
    install_units
}

apply_capability() {
    # Idempotent: skip when the helper already carries the capability and is
    # unchanged since the last install (a replaced file loses its xattrs).
    if have getcap && getcap "$HELPER" 2>/dev/null | grep -q cap_dac_override \
            && [ "$(stat -c %U "$HELPER")" = root ]; then
        return 0
    fi
    confirm "$(sec 'Privileged step (the only one)')
  What:  run  chown root:root  and  setcap cap_dac_override+eip  on
           $HELPER
  Why:   the helper hands the daemon an open handle to your SteelSeries HID
         device nodes (/dev/hidraw*) without any udev rules. It checks that
         the device is a SteelSeries one and that the caller is your own user.
         Owned by root, nothing running as you can modify the binary.
  How:   via $(have pkexec && echo pkexec || echo sudo) (you will be asked for your password)."
    sh_path=$(command -v sh)
    if have pkexec && { [ -n "${DISPLAY:-}" ] || [ -n "${WAYLAND_DISPLAY:-}" ]; }; then
        pkexec "$sh_path" -c 'chown root:root "$1" && setcap cap_dac_override+eip "$1"' sh "$HELPER" \
            || die "the privileged step failed or was cancelled"
    elif have sudo; then
        sudo "$sh_path" -c 'chown root:root "$1" && setcap cap_dac_override+eip "$1"' sh "$HELPER" \
            || die "the privileged step failed or was cancelled"
    else
        die "need pkexec (with a graphical session) or sudo; run manually: sudo sh -c 'chown root:root \"$HELPER\" && setcap cap_dac_override+eip \"$HELPER\"'"
    fi
    if have getcap && ! getcap "$HELPER" | grep -q cap_dac_override; then
        die "the capability is not set on $HELPER (filesystem without xattr support?)"
    fi
    if have findmnt && findmnt -no OPTIONS --target "$LIBEXECDIR" 2>/dev/null | grep -qw nosuid; then
        warn "$LIBEXECDIR is on a 'nosuid' mount: the kernel ignores file capabilities there, the helper will not work"
    fi
    sec "capability set on $HELPER"
}

refresh_desktop_caches() {
    if have update-desktop-database; then update-desktop-database "$DATADIR/applications" >/dev/null 2>&1 || true; fi
    if have kbuildsycoca6; then kbuildsycoca6 >/dev/null 2>&1 || true; fi
}

gui_libs_check() {
    have ldd || return 0
    missing=$(for so in $(find "$LIBDIR/venv" -name 'QtWidgets*.so' -o -name 'libQt6Widgets.so*' 2>/dev/null | head -n2); do
        ldd "$so" 2>/dev/null | sed -n 's/^[[:space:]]*\(.*\) => not found.*/\1/p'; done | sort -u)
    if [ -n "$missing" ]; then
        warn "the GUI may not start: missing system libraries: $(echo $missing)"
        warn "the daemon is unaffected. If installing them does not help, report it: $ISSUES_URL"
    fi
}

start_services() {
    systemctl --user daemon-reload
    systemctl --user enable lam-hidraw-helper.service lam-daemon.service >/dev/null 2>&1
    if systemctl --user is-active --quiet lam-daemon.service; then
        systemctl --user restart lam-hidraw-helper.service lam-daemon.service
    else
        systemctl --user start lam-hidraw-helper.service lam-daemon.service
    fi
    i=0
    while [ $i -lt 15 ]; do
        if systemctl --user is-active --quiet lam-daemon.service \
                && systemctl --user is-active --quiet lam-hidraw-helper.service; then return 0; fi
        i=$((i + 1)); sleep 1
    done
    return 1
}

# remove_entries <receipt-like file>: delete the files/dirs it lists.
remove_entries() {
    sed -n 's/^file=//p' "$1" | while IFS= read -r f; do rm -f "$f"; done
    sed -n 's/^dir=//p' "$1" | while IFS= read -r d; do rm -rf "$d"; done
    sed -n 's/^dir_if_empty=//p' "$1" | while IFS= read -r d; do rmdir "$d" 2>/dev/null || true; done
}

do_user_install() {
    # A report is wanted even (especially) with another copy installed.
    [ "$DIAGNOSE" = 1 ] || check_conflicts

    old_ver=$(receipt_get version || true)
    resolve_release_or_local
    if [ -n "$old_ver" ] && [ "$old_ver" = "$VER" ] && [ "$REINSTALL" = 0 ] && [ "$DIAGNOSE" = 0 ]; then
        say "Version $VER is already installed (use --reinstall to redo it)."
        exit 0
    fi
    download_and_verify
    preflight
    if [ "$DIAGNOSE" = 1 ]; then report; exit 0; fi
    preflight_or_exit

    action=Installing; [ -n "$old_ver" ] && action="Upgrading $old_ver ->"
    if [ "$DRY_RUN" = 1 ]; then
        say ""; say "$action $VER ($TARGET build) - dry run, nothing was changed."
        exit 0
    fi

    confirm "$(sec 'Installation plan')
  $action $VER ($TARGET build, glibc >= $(mf glibc_min))
  Files:    $BINDIR, $LIBEXECDIR, $DATADIR (apps, icons, widgets), $LIBDIR (Python)
  Config:   $UNITDIR (systemd user units), $XDG_CONFIG/wireplumber (audio policy drop-in)
  Network:  downloads uv $(mf uv_version) and a standalone Python $(mf python) (checksums pinned
            in the signed manifest), then the locked Python dependencies from PyPI (hash-pinned).
  Nothing outside your home directory is touched, except the single privileged step announced later."

    ROLLBACK=$LIBDIR/.rollback
    rm -rf "$ROLLBACK"; mkdir -p "$LIBDIR"
    NEWRECEIPT=$TMP/receipt; : > "$NEWRECEIPT"
    if [ -f "$RECEIPT" ]; then cp "$RECEIPT" "$TMP/receipt.old"; fi

    if systemctl --user is-active --quiet lam-daemon.service 2>/dev/null; then
        step "Stopping the running services"
        systemctl --user stop lam-daemon.service lam-hidraw-helper.service || true
    fi
    rollback_stash "$BINDIR/lam-daemon"; rollback_stash "$HELPER"; rollback_stash "$BINDIR/lam-gui"; rollback_stash "$LIBDIR/ladspa"

    # errexit is ignored inside a subshell used as an `if` condition, so
    # capture the status explicitly.
    set +e
    ( set -e; setup_python; install_files )
    rc=$?
    set -e
    if [ "$rc" != 0 ]; then
        warn "installation failed; restoring the previous state"
        rm -rf "$LIBDIR/venv"
        remove_entries "$NEWRECEIPT"
        rollback_restore
        rm -rf "$ROLLBACK"
        if [ -n "$old_ver" ]; then systemctl --user start lam-hidraw-helper.service lam-daemon.service 2>/dev/null || true; fi
        die "installation failed (nothing from the new version is active). Report it: $ISSUES_URL"
    fi
    apply_capability

    confirm "$(sec 'Services')
  Enable and start  lam-hidraw-helper.service  and  lam-daemon.service  in your user session
  (systemctl --user enable --now). They start at login and are removed by 'uninstall'."
    if ! start_services; then
        warn "the daemon did not become active; recent log:"
        journalctl --user -u lam-daemon.service -u lam-hidraw-helper.service -n 25 --no-pager 2>/dev/null || true
        if [ -n "$old_ver" ]; then
            warn "rolling back to $old_ver"
            systemctl --user stop lam-daemon.service lam-hidraw-helper.service 2>/dev/null || true
            rm -rf "$LIBDIR/venv"; rollback_restore; rm -rf "$ROLLBACK"
            systemctl --user start lam-hidraw-helper.service lam-daemon.service 2>/dev/null || true
        fi
        die "the services failed to start. Report it with 'install.sh --diagnose': $ISSUES_URL"
    fi

    # Receipt: version/channel + every file/dir, so uninstall removes exactly this.
    { echo "version=$VER"; echo "target=$TARGET"; echo "channel=$CHANNEL"; echo "prefix=$PREFIX"; echo "unitdir=$UNITDIR"
      echo "config_home=$XDG_CONFIG"; echo "libdir=$LIBDIR"; echo "dir=$LIBDIR/uv"; echo "dir=$LIBDIR/python"
      cat "$NEWRECEIPT"; } > "$RECEIPT.new" && mv -f "$RECEIPT.new" "$RECEIPT"
    # Drop files the previous version shipped that this one no longer does.
    if [ -f "$TMP/receipt.old" ]; then
        sed -n 's/^file=//p' "$TMP/receipt.old" | while IFS= read -r f; do
            grep -qxF "file=$f" "$RECEIPT" || rm -f "$f"
        done
    fi
    rm -rf "$ROLLBACK"
    refresh_desktop_caches
    enable_desktop_integration "$DATADIR/applications"
    gui_libs_check

    if have systemctl && systemctl --user is-active --quiet wireplumber.service 2>/dev/null; then
        if [ "$ASSUME_YES" = 0 ] && ( : </dev/tty ) 2>/dev/null; then
            confirm "$(sec 'WirePlumber')
  The optional \"hide physical sink\" policy script is loaded by WirePlumber at start-up.
  Restarting it now activates it but briefly interrupts audio; otherwise it loads at next login."
            systemctl --user restart wireplumber.service || true
        else
            say "Note: restart WirePlumber (or log out/in) to activate the optional sink-hiding script."
        fi
    fi

    case ":$PATH:" in *":$BINDIR:"*) ;; *) warn "$BINDIR is not in your PATH (the desktop entries use absolute paths and work anyway)" ;; esac
    say ""
    step "Linux Arctis Manager $VER installed. Launch it from your application menu, or run: $BINDIR/lam-gui"
    say "Issues and device support requests: $ISSUES_URL"
}

resolve_release_or_local() {
    if [ -z "$LOCAL_ASSETS" ]; then resolve_release; return 0; fi
    TARBALL=
    for t in "$OS_ID" "$(host_generic_target)" generic; do
        f=$(find "$LOCAL_ASSETS" -maxdepth 1 -name "lam-*-$ARCH-$t.tar.gz" | head -n1)
        [ -n "$f" ] && { TARBALL=$(basename "$f"); break; }
    done
    [ -n "$TARBALL" ] || TARBALL=$(basename "$(find "$LOCAL_ASSETS" -maxdepth 1 -name "lam-*-$ARCH-*.tar.gz" | head -n1)")
    step "Selected build: $TARBALL"
    [ "$TARBALL" != . ] && [ -n "$TARBALL" ] || die "no lam-*-$ARCH-*.tar.gz in $LOCAL_ASSETS"
    VER=$(echo "$TARBALL" | sed -n "s/^lam-\(.*\)-$ARCH-.*\.tar\.gz$/\1/p")
    TARGET=$(echo "$TARBALL" | sed -n "s/^lam-.*-$ARCH-\(.*\)\.tar\.gz$/\1/p")
    TAG=v$VER
}

remove_user_install() { # everything listed in the receipt of a user-level install
    if have systemctl; then
        systemctl --user disable --now lam-daemon.service lam-hidraw-helper.service >/dev/null 2>&1 || true
    fi
    remove_entries "$RECEIPT"
    rm -rf "$LIBDIR"
    if have systemctl; then systemctl --user daemon-reload || true; fi
    refresh_desktop_caches
}

installed_packages() {
    for p in linux-arctis-manager-gnome-extension linux-arctis-manager-plasma-widget \
             linux-arctis-manager-lang linux-arctis-manager linux-arctis-manager-git; do
        v=$(installed_version "$p" || true)
        [ -z "$v" ] || echo "$p"
    done
}

enabled_copr_repos() {
    [ "$PM" = dnf ] || return 0
    for f in /etc/yum.repos.d/_copr*elegos*linux-arctis-manager*.repo; do
        [ -e "$f" ] || continue
        case $f in
            *linux-arctis-manager-testing.repo) echo elegos/linux-arctis-manager-testing ;;
            *)                                  echo elegos/linux-arctis-manager ;;
        esac
    done
}

do_uninstall() {
    detect_pm
    handle_v2 uninstall

    pkgs=$(installed_packages | tr '\n' ' ')
    repos=$(enabled_copr_repos | tr '\n' ' ')
    user_ver=
    [ ! -f "$RECEIPT" ] || user_ver=$(receipt_get version)
    manual=
    for f in /usr/local/bin/lam-daemon /usr/local/libexec/lam-hidraw-helper; do
        [ -e "$f" ] && manual="$manual $f"
    done
    settings=${XDG_CONFIG_HOME:-$HOME/.config}/arctis_manager

    if [ -n "$manual" ]; then
        warn "installed by hand, not touched (run 'sudo make uninstall' in its source tree):$manual"
    fi
    if [ -z "$pkgs$repos$user_ver" ] && { [ "$PURGE" = 0 ] || [ ! -d "$settings" ]; }; then
        say "Nothing else to uninstall."
        [ ! -d "$settings" ] || say "Your settings are still in $settings (uninstall --purge deletes them)."
        return 0
    fi

    say ""
    say "Found:"
    [ -z "$pkgs" ]     || say "  - package(s): $pkgs"
    [ -z "$repos" ]    || say "  - COPR repository: $repos"
    [ -z "$user_ver" ] || say "  - user-level install of version $user_ver (listed in $RECEIPT)"
    if [ -d "$settings" ] && [ "$PURGE" = 0 ]; then
        if ask_yn "Also delete your settings in $settings? This cannot be undone." n; then PURGE=1; fi
    fi
    if [ "$DRY_RUN" = 1 ]; then say "Dry run: nothing was removed."; return 0; fi
    confirm "$(sec 'Uninstall')
  Stop the services and remove the items above.$( [ "$PURGE" = 1 ] && echo "
  ALSO delete your settings in $settings.")$( [ -n "$pkgs$repos" ] && echo "
  Removing packages needs root; you will be asked for your password.")"

    if have systemctl; then
        systemctl --user disable --now lam-daemon.service lam-hidraw-helper.service >/dev/null 2>&1 || true
    fi
    if have pgrep; then pkill -u "$(id -u)" -f 'linux_arctis_manager\.scripts\.gui' 2>/dev/null || true; fi
    if [ -n "$pkgs" ]; then
        if [ -e /run/ostree-booted ]; then
            warn "layered packages: remove them with 'rpm-ostree uninstall $pkgs' and reboot"
        else
            case $PM in
                pacman) as_root pacman -R $(yes_flag --noconfirm) $pkgs ;;
                apt)    as_root apt-get remove $(yes_flag -y) $pkgs ;;
                dnf)    as_root dnf remove $(yes_flag -y) $pkgs ;;
            esac || die "could not remove: $pkgs"
        fi
    fi
    for r in $repos; do
        as_root dnf copr remove "$r" || warn "could not remove the COPR repository $r"
    done
    [ -z "$user_ver" ] || remove_user_install
    autostart=$HOME/.config/autostart/ArctisManagerSystray.desktop
    # A link to a desktop file that is gone now.
    if [ -L "$autostart" ] && [ ! -e "$autostart" ]; then rm -f "$autostart"; fi
    if [ "$PURGE" = 1 ]; then rm -rf "$settings"; fi
    if have systemctl; then systemctl --user daemon-reload || true; fi
    step "Uninstalled. (Restart WirePlumber or log out/in to unload the sink-hiding script.)"
}

main() {
    parse_args "$@"
    detect_env
    have curl || [ -n "$LOCAL_ASSETS" ] || die "curl is required"
    TMP=$(mktemp -d "${TMPDIR:-/tmp}/lam-install.XXXXXX")
    if [ -z "$CMD" ]; then
        CMD=install
        if [ "$ASSUME_YES$DRY_RUN$DIAGNOSE" = 000 ] && [ -z "$LOCAL_ASSETS" ] && has_tty; then
            choose "What do you want to do?" 1 \
                "Install (or upgrade) Linux Arctis Manager" "Uninstall Linux Arctis Manager"
            [ "$CHOICE" = 1 ] || CMD=uninstall
        fi
    fi
    case $CMD in
        install)   do_install ;;
        uninstall) do_uninstall ;;
    esac
}

main "$@"
