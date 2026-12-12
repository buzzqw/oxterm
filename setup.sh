#!/usr/bin/env bash
#
# setup.sh - Build and install Oxterm under a user-writable prefix.
#
# Usage:
#   ./setup.sh              # build the release binary, then install it
#   ./setup.sh --no-build   # install the binary already in target/release
#   PREFIX="${HOME}/.local/opt" ./setup.sh
#
# The default prefix is ~/.local. The installer writes the executable, desktop
# launcher, manual page, shell completions, documentation and icon.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PREFIX="${PREFIX:-${HOME}/.local}"

# PREFIX is interpolated into sed replacements below; reject characters that
# would alter the substitution (delimiter |, replacement & and \, newlines),
# and characters that corrupt the desktop Exec field (" quoting, % field codes).
case "$PREFIX" in
    *'|'* | *'&'* | *'\'* | *$'\n'* | *$'\r'* | *'"'* | *'%'*)
        printf '%s\n' "Oxterm: invalid PREFIX (must not contain |, &, \\, \" or % or newline): ${PREFIX}" >&2
        exit 1
        ;;
esac

BUILD=true
for arg in "$@"; do
    case "$arg" in
        --no-build) BUILD=false ;;
        -h | --help)
            sed -n '3,11p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            printf 'Oxterm: unknown option: %s\n' "$arg" >&2
            exit 1
            ;;
    esac
done

if git -C "${ROOT_DIR}" rev-parse --git-dir >/dev/null 2>&1; then
    git -C "${ROOT_DIR}" config core.hooksPath .githooks 2>/dev/null || true
fi

if [[ "$BUILD" == true ]]; then
    if ! command -v cargo >/dev/null 2>&1; then
        printf '%s\n' "Oxterm: cargo is required (install Rust from https://rustup.rs/)" >&2
        exit 1
    fi

    # shellcheck source=packaging/install-deps.sh
    . "${ROOT_DIR}/packaging/install-deps.sh"
    oxterm_install_build_deps

    printf '%s\n' "Building Oxterm..."
    cargo build --release --locked --bins --manifest-path "${ROOT_DIR}/Cargo.toml"
fi

SOURCE_BIN="${ROOT_DIR}/target/release/oxterm"
SOURCE_BROKER="${ROOT_DIR}/target/release/oxterm-broker"
SOURCE_ASKPASS="${ROOT_DIR}/target/release/oxterm-askpass"
if [[ ! -x "${SOURCE_BIN}" || ! -x "${SOURCE_BROKER}" || ! -x "${SOURCE_ASKPASS}" ]]; then
    if [[ "$BUILD" == true ]]; then
        printf '%s\n' "Oxterm: release binaries were not produced" >&2
    else
        printf '%s\n' "Oxterm: ${SOURCE_BIN}, ${SOURCE_BROKER} or ${SOURCE_ASKPASS} is missing; run ./setup.sh without --no-build" >&2
    fi
    exit 1
fi

install -Dm755 "${SOURCE_BIN}" "${PREFIX}/bin/oxterm"
install -Dm755 "${SOURCE_BROKER}" "${PREFIX}/bin/oxterm-broker"
install -Dm755 "${SOURCE_ASKPASS}" "${PREFIX}/bin/oxterm-askpass"

install -Dm644 "${ROOT_DIR}/packaging/oxterm.svg" \
    "${PREFIX}/share/icons/hicolor/scalable/apps/oxterm.svg"

# Keep the launcher in sync with the packaged one, but point it at PREFIX.
desktop_dir="${PREFIX}/share/applications"
install -d "${desktop_dir}"
sed "s|^Exec=oxterm|Exec=${PREFIX}/bin/oxterm|" \
    "${ROOT_DIR}/packaging/oxterm.desktop" > "${desktop_dir}/oxterm.desktop"
chmod 0644 "${desktop_dir}/oxterm.desktop"

# XFCE "Preferred Applications > Terminal Emulator" entry (needs the -e flag,
# otherwise the command is taken as a start directory). Under a non-default
# PREFIX XFCE only finds it if XDG_DATA_DIRS includes ${PREFIX}/share.
helper_dir="${PREFIX}/share/xfce4/helpers"
install -d "${helper_dir}"
sed "s|oxterm|${PREFIX}/bin/oxterm|g; s|^Icon=.*|Icon=oxterm|; s|^Name=.*|Name=Oxterm|" \
    "${ROOT_DIR}/packaging/oxterm-xfce-helper.desktop" > "${helper_dir}/oxterm.desktop"
chmod 0644 "${helper_dir}/oxterm.desktop"

install -Dm644 "${ROOT_DIR}/manual.md" "${PREFIX}/share/doc/oxterm/manual.md"
install -Dm644 "${ROOT_DIR}/docs/settings.md" "${PREFIX}/share/doc/oxterm/settings.md"
install -Dm644 "${ROOT_DIR}/docs/compatibility.md" "${PREFIX}/share/doc/oxterm/compatibility.md"
install -Dm644 "${ROOT_DIR}/themes/licenses.md" "${PREFIX}/share/doc/oxterm/themes-licenses.md"

install -Dm644 "${ROOT_DIR}/packaging/oxterm.1" "${PREFIX}/share/man/man1/oxterm.1"
gzip -nf "${PREFIX}/share/man/man1/oxterm.1"

install -Dm644 "${ROOT_DIR}/packaging/completions/oxterm.bash" \
    "${PREFIX}/share/bash-completion/completions/oxterm"
install -Dm644 "${ROOT_DIR}/packaging/completions/_oxterm" \
    "${PREFIX}/share/zsh/site-functions/_oxterm"
install -Dm644 "${ROOT_DIR}/packaging/completions/oxterm.fish" \
    "${PREFIX}/share/fish/vendor_completions.d/oxterm.fish"

printf '%s\n' "Installed Oxterm to ${PREFIX}/bin/oxterm"
case ":${PATH}:" in
    *":${PREFIX}/bin:"*) ;;
    *) printf '%s\n' "Add ${PREFIX}/bin to PATH to run 'oxterm' from any shell." ;;
esac
