# Contributing

Before a commit that changes Rust source or build configuration, the project
must pass the same formatting, lint and build checks as CI. The repository hook
`.githooks/pre-commit` runs `cargo fmt --check`,
`cargo clippy --all-targets --locked -- -D warnings`,
`cargo run --locked --bin oxterm-docgen -- --check` and
`cargo build --release --locked` automatically and rejects the commit if any of
them fails. (It deliberately does not run the full test suite; CI does.)

Run `./setup.sh` once after cloning to configure Git to use the repository
hooks. The `post-commit` hook then rebuilds the release executables, refreshes
`oxterm-linux-x86-64`, `oxterm-broker-linux-x86-64` and
`oxterm-askpass-linux-x86-64`, and updates the copies that `oxterm` in `PATH`
resolves to, so the next launch runs this build instead of an older installed
binary. `post-merge`/`post-rewrite` do the same after a `git pull`. The refresh never
prompts: an existing `~/.local/bin/oxterm` is updated first, and when
`/usr/bin/oxterm` needs a password and `~/.local/bin` is in `PATH`, a user copy
is installed there so it shadows the system one. `scripts/refresh-installed.sh`
does the work; when no copy can be written it prints the `./update.sh` reminder.

Screenshots used by the README live in `docs/screenshots/`. After a change that
affects the UI, refresh them with `scripts/capture-screenshots.sh` (it needs
Xvnc, xdotool, ImageMagick and xfwm4) and commit the updated PNGs.

`scripts/smoke-gui.sh` is the run-time check of a release build: it starts the
window with a throwaway `HOME`, opens a tab through the control API, types a
command, reads the output back and shuts the window down. Run it under
`xvfb-run` when there is no display:

```bash
cargo build --release --locked
xvfb-run -a ./scripts/smoke-gui.sh
```

The `vte-0-70` CI job runs it on Debian 12, so anything that breaks only on the
oldest supported VTE fails the build instead of a release.

The end-to-end stored-password login (`scripts/e2e/password-login.sh`) is not
run in CI; run it manually before a release that touches connection/password
handling, and note the result in the release checklist.

## Source layout

`src/headless/` is the display-free core: command line parsing, control-command
parsing, the settings schema and validation, JSON framing, diagnostics and the
pure VI copy-mode helpers. It must not import `gtk`, `gdk`, `glib` or VTE;
`tests/headless.rs` enforces the boundary. New pure logic belongs there so it can
be tested without X11, and `cargo test --lib` stays fast.

The GUI lives in the remaining modules and in `src/main.rs`. The binary
re-exports the core as `crate::headless` for those modules.

## Generated documentation

`--help`, the command line block in `README.md`, the OPTIONS section of
`packaging/oxterm.1`, the bash/fish/zsh completions, `docs/settings.md` and the
shortcut table in `manual.md` are generated from `src/headless/spec.rs`.
After changing a command line option, a control command, a key binding, a
setting or a description, run:

```bash
cargo run --bin oxterm-docgen
```

and commit the result. CI runs `cargo run --bin oxterm-docgen -- --check` and
fails when a generated file is stale.

## Terminal behaviour

`docs/compatibility.md` records what Oxterm promises about terminal behaviour,
what it delegates to VTE, and what is out of scope. A change that alters how a
sequence or the OSC 133 protocol behaves needs an entry there and a test: unit
tests live next to the code in `src/headless/`, and recorded sessions are
replayed by `tests/osc133_conformance.rs` from `tests/fixtures/osc133/`.

## Themes

`assets/themes.json` is generated from the MIT-licensed
[iTerm2-Color-Schemes](https://github.com/mbadolato/iTerm2-Color-Schemes)
collection by `scripts/update-themes.py`, which bundles only themes whose
licence permits redistribution and refreshes `themes/licenses.md`. Oxterm's own
palettes stay in `src/headless/themes.rs` and win over a bundled theme with the
same name. To update the pack:

```bash
python3 scripts/update-themes.py /path/to/iTerm2-Color-Schemes
```

## Packaging

`packaging/appimage/` holds a portable AppImage recipe. The AppImage is not
built by CI; create one by hand when needed:

```bash
./packaging/appimage/build-appimage.sh [version]
```

It needs `appimagetool` in `PATH`, builds the three release binaries and writes
`target/oxterm-<version>-<arch>.AppImage`.
