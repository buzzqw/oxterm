#!/bin/bash
# Oxterm launcher — always runs a binary built from the current source.
# If the sources are newer than the available binary, it rebuilds before launching,
# so every new instance picks up the latest source and configuration changes.
set -uo pipefail

SCRIPT_DIR="$(dirname "$(readlink -f "$0")")"
BIN="$SCRIPT_DIR/target/release/oxterm"
if [ ! -x "$BIN" ]; then
    BIN="$SCRIPT_DIR/target/debug/oxterm"
fi

needs_rebuild() {
    if [ ! -x "$BIN" ]; then
        return 0
    fi
    if ! command -v cargo >/dev/null 2>&1; then
        return 1
    fi
    # Capture instead of piping to grep -q: under pipefail, grep exiting on
    # the first match could SIGPIPE find and mask the successful match.
    local_newer="$(find "$SCRIPT_DIR/src" "$SCRIPT_DIR/build.rs" \
        "$SCRIPT_DIR/Cargo.toml" "$SCRIPT_DIR/Cargo.lock" \
        -newer "$BIN" -print -quit 2>/dev/null || true)"
    [ -n "$local_newer" ]
}

if needs_rebuild; then
    echo "Oxterm: rebuilding from source..." >&2
    if ! cargo build --release --locked --bins --manifest-path "$SCRIPT_DIR/Cargo.toml" 2>&1; then
        echo "Oxterm: WARNING: rebuild from current source failed; falling back to the existing (stale) binary at $BIN -- recent source changes will NOT be reflected" >&2
    fi
    BIN="$SCRIPT_DIR/target/release/oxterm"
    if [ ! -x "$BIN" ]; then
        BIN="$SCRIPT_DIR/target/debug/oxterm"
    fi
fi

if [ ! -x "$BIN" ]; then
    echo "Oxterm: binary not found, run 'cargo build --release' first" >&2
    exit 1
fi

if [ "$#" -gt 0 ] && [ -d "$1" ]; then
    cd "$1" || cd "$HOME"
    shift
fi
exec "$BIN" "$@"
