#!/usr/bin/env bash

set -euo pipefail

PLUGIN_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$PLUGIN_DIR/bin"
BINARY="$BIN_DIR/agents-tmux"
REPO="ahmad9059/AgentsTmux"
action="${1:-}"

STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/agentstmux"
LOG_FILE="$STATE_DIR/install.log"
LOCK_DIR="$STATE_DIR/install.lock"
FAIL_MARK="$STATE_DIR/install-failed"
RETRY_AFTER=600

function say() {
    # Short status line in the tmux status bar; harmless outside tmux.
    tmux display-message -d 6000 "agents-tmux: $*" 2>/dev/null || true
}

function detect_platform() {
    local os arch
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    arch="$(uname -m)"

    case "$os" in
        darwin|linux) ;;
        *)
            echo "Unsupported OS: $os"
            exit 1
            ;;
    esac

    case "$arch" in
        x86_64|amd64)  arch="x86_64" ;;
        arm64|aarch64) arch="aarch64" ;;
        *)
            echo "Unsupported architecture: $arch"
            exit 1
            ;;
    esac

    echo "${os}-${arch}"
}

function stop_running_instances() {
    # Kill any running instances so the next launch picks up the new binary.
    # Match the full binary path to avoid touching unrelated processes.
    pkill -f "$BINARY" 2>/dev/null || true
}

function post_install_fixups() {
    # macOS: strip provenance/quarantine xattrs and re-sign the binary so
    # Gatekeeper on Sequoia+ doesn't SIGKILL downloaded adhoc-signed binaries.
    if [[ "$(uname -s)" == "Darwin" ]]; then
        xattr -d com.apple.provenance "$BINARY" 2>/dev/null || true
        xattr -d com.apple.quarantine "$BINARY" 2>/dev/null || true
        codesign --force --sign - "$BINARY" >/dev/null 2>&1 || true
    fi

    stop_running_instances
}

function download_binary() {
    mkdir -p "$BIN_DIR" || return 1
    local platform
    platform="$(detect_platform)" || return 1
    local asset_name="agents-tmux-${platform}"
    local url="https://github.com/$REPO/releases/latest/download/$asset_name"

    echo "Downloading binary from $url"
    local tmp="$BINARY.download"
    if ! curl -fSL "$url" -o "$tmp"; then
        rm -f "$tmp"
        echo ""
        echo "Download failed. No release found or network error."
        return 1
    fi
    chmod +x "$tmp"

    # The latest release can lag behind this checkout. A mismatched binary
    # would make agents-tmux.tmux re-run this wizard on every load.
    local expected got
    expected="$(expected_version)"
    got="$("$tmp" version 2>/dev/null || true)"
    if [[ -n "$expected" && "$got" != "$expected" ]]; then
        rm -f "$tmp"
        echo ""
        echo "Release binary version '${got:-unknown}' does not match source version '$expected'."
        return 1
    fi
    mv -f "$tmp" "$BINARY" || return 1

    post_install_fixups

    echo "Download complete!"
}

function install_auto() {
    # Prefer the prebuilt release; build from source only when it is unusable.
    if download_binary; then
        return 0
    fi
    echo ""
    echo "Falling back to building from source..."
    build_from_source
}

function build_from_source() {
    echo "Building from source..."

    if ! command -v cargo &>/dev/null; then
        echo "Rust is not installed. Please install it first."
        echo ""
        echo "  https://rustup.rs/"
        echo ""
        return 1
    fi

    # set -e is inactive when called from `if`, so check each step.
    cargo build --release --manifest-path "$PLUGIN_DIR/Cargo.toml" \
        --target-dir "$PLUGIN_DIR/target" || return 1

    mkdir -p "$BIN_DIR" || return 1
    cp "$PLUGIN_DIR/target/release/agents-tmux" "$BINARY.new" || return 1
    mv -f "$BINARY.new" "$BINARY" || return 1

    post_install_fixups

    echo "Build complete!"
}

function expected_version() {
    sed -n 's/^version *= *"\(.*\)"/\1/p' "$PLUGIN_DIR/Cargo.toml" | head -n1
}

function acquire_lock() {
    mkdir -p "$STATE_DIR"
    if mkdir "$LOCK_DIR" 2>/dev/null; then
        echo $$ >"$LOCK_DIR/pid"
        return 0
    fi
    local pid
    pid="$(cat "$LOCK_DIR/pid" 2>/dev/null || true)"
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
        return 1
    fi
    # Stale lock from a crashed run.
    rm -rf "$LOCK_DIR"
    mkdir "$LOCK_DIR" 2>/dev/null || return 1
    echo $$ >"$LOCK_DIR/pid"
}

function release_lock() {
    rm -rf "$LOCK_DIR"
}

# Runs when tmux loads the plugin and no usable binary is present. No menu:
# download the release binary, build from source if that fails, then load the
# plugin again.
function run_background() {
    acquire_lock || exit 0
    trap release_lock EXIT

    # After a failed attempt, wait before retrying so a missing toolchain does
    # not trigger a build on every tmux reload.
    if [[ -f "$FAIL_MARK" ]]; then
        local now mtime
        now="$(date +%s)"
        mtime="$(stat -c %Y "$FAIL_MARK" 2>/dev/null || stat -f %m "$FAIL_MARK" 2>/dev/null || echo 0)"
        if (( now - mtime < RETRY_AFTER )); then
            exit 0
        fi
    fi

    exec >>"$LOG_FILE" 2>&1
    echo "=== $(date) install start (v$(expected_version)) ==="
    say "installing v$(expected_version)..."

    if install_auto; then
        rm -f "$FAIL_MARK"
        release_lock
        trap - EXIT
        say "installed v$(expected_version)"
        # Load the plugin now that the binary exists.
        bash "$PLUGIN_DIR/agents-tmux.tmux"
        exit 0
    fi

    touch "$FAIL_MARK"
    say "install failed, see $LOG_FILE"
    exit 1
}

case "$action" in
    download-binary)
        download_binary
        ;;
    build-from-source)
        build_from_source
        ;;
    auto|"")
        run_background
        ;;
    *)
        echo "Usage: install-wizard.sh [auto|download-binary|build-from-source]" >&2
        exit 2
        ;;
esac
