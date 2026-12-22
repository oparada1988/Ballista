#!/usr/bin/env bash
# ==============================================================================
# Ballista CLI Self-Updater (Standalone Fallback)
#
# Checks GitHub for a newer version, downloads pre-built binary (with source.zip
# fallback), verifies via SHA256, installs atomically, and restarts Ballista.
#
# Usage:
#   ./updater.sh           # normal automatic check
#   ./updater.sh -v 0.1.0  # force a fake local version (for testing)
# ==============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/ballista"
BUILD_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/ballista/updater-src"

find_file() {
    local name="$1"
    local candidates=(
        "$SCRIPT_DIR/$name"
        "$PWD/$name"
        "$DATA_DIR/$name"
    )
    for f in "${candidates[@]}"; do
        if [[ -f "$f" ]]; then
            echo "$f"
            return 0
        fi
    done
    return 1
}

REPO_PATH="$(find_file "repo" || true)"
VERSION_PATH="$(find_file "version" || true)"

REPO="$(cat "$REPO_PATH" 2>/dev/null | tr -d '[:space:]' || true)"
if [[ -z "$REPO" ]]; then
    REPO="oparada1988/Ballista"
fi

FAKE_VERSION=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        -v) FAKE_VERSION="$2"; shift 2 ;;
        *) shift ;;
    esac
done

info() { echo "[Ballista Updater] $*"; }
err()  { echo "[Ballista Updater] $*" >&2; }
warn() { echo "[Ballista Updater] WARNING: $*" >&2; }

REMOTE_VERSION_URL="https://raw.githubusercontent.com/${REPO}/refs/heads/main/version"
# Source fallback URLs
SOURCE_ZIP_URL="https://raw.githubusercontent.com/${REPO}/refs/heads/dist/source.zip"
SHA256_URL="https://raw.githubusercontent.com/${REPO}/refs/heads/dist/source.zip.sha256"

TMP_DIR=""
cleanup() {
    [[ -n "$TMP_DIR" ]] && rm -rf "$TMP_DIR" 2>/dev/null || true
}
trap cleanup EXIT

if [[ -n "$FAKE_VERSION" ]]; then
    LOCAL_VERSION="$FAKE_VERSION"
else
    LOCAL_VERSION="$(cat "$VERSION_PATH" 2>/dev/null | tr -d '[:space:]' || true)"
fi

info "Local version: ${LOCAL_VERSION:-<none>}"
REMOTE_VERSION="$(curl -sSL --fail --max-time 15 -H "User-Agent: Ballista-Updater" "$REMOTE_VERSION_URL" 2>/dev/null | tr -d '[:space:]' || true)"
if [[ -z "$REMOTE_VERSION" ]]; then
    info "Offline or cannot reach the update server. Skipping update check."
    exit 0
fi

is_remote_newer() {
    local r="${1#v}"
    local l="${2#v}"
    [[ -n "$r" && "$r" != "$l" ]] || return 1
    [[ "$(printf '%s\n%s\n' "$l" "$r" | sort -V | tail -n1)" == "$r" ]]
}

if [[ -n "$LOCAL_VERSION" ]] && ! is_remote_newer "$REMOTE_VERSION" "$LOCAL_VERSION"; then
    info "Already up to date (local=$LOCAL_VERSION, remote=$REMOTE_VERSION)."
    exit 0
fi

info "Update available: ${LOCAL_VERSION:-<none>} -> $REMOTE_VERSION"

# Detect architecture and libc to select appropriate pre-built binary
ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64)
        RUST_ARCH="x86_64"
        ;;
    aarch64|arm64)
        RUST_ARCH="aarch64"
        ;;
    *)
        warn "Unsupported architecture: $ARCH. Will build from source."
        RUST_ARCH=""
        ;;
esac

# Detect libc (glibc vs musl) - relevant for both x86_64 and aarch64
LIBC="gnu"
if [[ -n "$RUST_ARCH" ]]; then
    # Check if we're on a musl-based system (Alpine, etc.)
    if ldd --version 2>&1 | grep -q musl; then
        LIBC="musl"
    fi
fi

# Construct short target name for binary artifacts (e.g., x86_64-gnu, aarch64-gnu, x86_64-musl, aarch64-musl)
if [[ -n "$RUST_ARCH" ]]; then
    RUST_TARGET="${RUST_ARCH}-${LIBC}"
else
    RUST_TARGET=""
fi

info "Detected target: $RUST_TARGET"

TMP_DIR="$(mktemp -d)"
BINARY_PATH="$TMP_DIR/ballista-${RUST_TARGET}.tar.gz"
BINARY_EXTRACT_DIR="$TMP_DIR/binary-extract"
BINARY_URL="https://raw.githubusercontent.com/${REPO}/refs/heads/dist/ballista-${RUST_TARGET}.tar.gz"
BINARY_SHA256_URL="https://raw.githubusercontent.com/${REPO}/refs/heads/dist/ballista-${RUST_TARGET}.tar.gz.sha256"

# Try downloading pre-built binary first (if we have a supported target)
BINARY_SUCCESS=false
if [[ -n "$RUST_TARGET" ]]; then
    info "Attempting to download pre-built binary for $RUST_TARGET..."
    if curl -sSL --fail --max-time 120 -H "User-Agent: Ballista-Updater" -o "$BINARY_PATH" "$BINARY_URL" 2>/dev/null && [[ -s "$BINARY_PATH" ]]; then
        info "Pre-built binary downloaded. Verifying SHA256..."
        REMOTE_BIN_SHA="$(curl -sSL --fail --max-time 15 -H "User-Agent: Ballista-Updater" "$BINARY_SHA256_URL" 2>/dev/null | awk '{print $1}' | tr '[:upper:]' '[:lower:]' || true)"
        if [[ -n "$REMOTE_BIN_SHA" ]]; then
            LOCAL_BIN_SHA="$(sha256sum "$BINARY_PATH" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
            if [[ "$LOCAL_BIN_SHA" == "$REMOTE_BIN_SHA" ]]; then
                info "Pre-built binary SHA256 verified. Installing..."
                mkdir -p "$BINARY_EXTRACT_DIR"
                tar -xzf "$BINARY_PATH" -C "$BINARY_EXTRACT_DIR"
                if [[ -f "$BINARY_EXTRACT_DIR/ballista" ]]; then
                    chmod +x "$BINARY_EXTRACT_DIR/ballista"
                    chmod +x "$SCRIPT_DIR/install.sh"
                    # Use --skip-build since we have the pre-built binary
                    "$SCRIPT_DIR/install.sh" --skip-deps --skip-udev --skip-boot-splash --skip-build
                    info "Update complete (Ballista $REMOTE_VERSION) using pre-built binary for $RUST_TARGET."
                    exit 0
                else
                    warn "Pre-built binary archive missing ballista executable. Falling back to source build."
                fi
            else
                warn "Pre-built binary SHA256 mismatch (expected $REMOTE_BIN_SHA, got $LOCAL_BIN_SHA). Falling back to source build."
            fi
        else
            warn "Could not fetch pre-built binary SHA256 for $RUST_TARGET. Falling back to source build."
        fi
    else
        info "Pre-built binary for $RUST_TARGET not available on server. Falling back to source build."
    fi
else
    info "No pre-built binary available for this architecture ($ARCH). Falling back to source build."
fi

# --- Fallback: Source build (original behavior) ---
info "Falling back to source build..."

# --- Fallback: Source build (original behavior) ---
info "Falling back to source build..."

ZIP_PATH="$TMP_DIR/source.zip"
EXTRACT_DIR="$TMP_DIR/extract"

info "Downloading source package..."
curl -sSL --fail --max-time 300 -H "User-Agent: Ballista-Updater" -o "$ZIP_PATH" "$SOURCE_ZIP_URL"
if [[ ! -s "$ZIP_PATH" ]]; then
    err "Downloaded source.zip is empty. Aborting."
    exit 1
fi

info "Verifying SHA256 checksum..."
REMOTE_SHA="$(curl -sSL --fail --max-time 15 -H "User-Agent: Ballista-Updater" "$SHA256_URL" 2>/dev/null | awk '{print $1}' | tr '[:upper:]' '[:lower:]' || true)"
if [[ -z "$REMOTE_SHA" ]]; then
    err "SHA256 hash is empty — aborting to protect installation."
    exit 1
fi

LOCAL_SHA="$(sha256sum "$ZIP_PATH" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
if [[ "$LOCAL_SHA" != "$REMOTE_SHA" ]]; then
    err "SHA256 mismatch! Expected $REMOTE_SHA, got $LOCAL_SHA"
    exit 1
fi
info "SHA256 verified."

mkdir -p "$EXTRACT_DIR" "$BUILD_DIR"
unzip -o -q "$ZIP_PATH" -d "$EXTRACT_DIR"

CONTENT_ROOT="$EXTRACT_DIR"
TOP_ENTRIES=("$EXTRACT_DIR"/*)
if [[ ${#TOP_ENTRIES[@]} -eq 1 && -d "${TOP_ENTRIES[0]}" ]]; then
    CONTENT_ROOT="${TOP_ENTRIES[0]}"
fi

# Preserve incremental target cache across updates in ~/.cache/ballista/updater-src
if [[ ! -d "$BUILD_DIR/target" && -d "$DATA_DIR/target" ]]; then
    mv "$DATA_DIR/target" "$BUILD_DIR/target" 2>/dev/null || true
fi

info "Staging source into $BUILD_DIR..."
if command -v rsync >/dev/null 2>&1; then
    rsync -a --delete --exclude='target' --exclude='.git' "$CONTENT_ROOT/" "$BUILD_DIR/"
else
    find "$BUILD_DIR" -mindepth 1 -maxdepth 1 ! -name 'target' ! -name '.git' -exec rm -rf {} +
    cp -a "$CONTENT_ROOT"/. "$BUILD_DIR/"
fi

# Ensure cargo is discoverable even under minimal systemd/desktop PATH
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

info "Building and installing Ballista $REMOTE_VERSION from source..."
chmod +x "$BUILD_DIR/install.sh"
(cd "$BUILD_DIR" && ./install.sh --skip-deps --skip-udev --skip-boot-splash)

info "Update complete (Ballista $REMOTE_VERSION) from source."
exit 0
