#![allow(deprecated)]

use std::cell::{Cell, RefCell};
use std::os::fd::RawFd;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::time::{Duration, Instant};

use glib::prelude::*;
use glib::subclass::prelude::*;
use gtk::gdk;
mod commands;
mod hints;
mod history_picker;
mod scrollback;
mod shell_scripts;
pub(crate) mod text;
mod vi_copy;

pub use shell_scripts::{OSC133_FISH_SCRIPT, OSC133_SCRIPT};

#[allow(non_snake_case)]
mod K {
    pub use gdk::keys::constants::*;
}
use gtk::prelude::*;
use regex::Regex;
use serde_json::json;
use zoha_vte::traits::TerminalExt;
use zoha_vte::{CursorBlinkMode, CursorShape, Format, PtyFlags, Regex as VteRegex};

use crate::headless::osc133;
use crate::history::history;
use crate::logging::LOGGER;
use crate::persistence::validate_name;
use crate::session;
use crate::settings::{self, settings};
use crate::window::MainWindow;

/// Width of the OSC 133 gutter drawn left of the terminal. The space is
/// reserved from the first allocation so the grid never changes size when the
/// first prompt marker shows up.
const OSC133_GUTTER_WIDTH: i32 = 6;

/// Drag target offered by the connections panel. Keep in sync with the drag
/// source in `connections_panel.rs`.
const CONNECTION_DND_TARGET: &str = "oxterm-connection-id";
/// Fallback target used when the panel can only put the id in plain text.
const CONNECTION_DND_TEXT_TARGET: &str = "text/plain";
/// Info ids for our targets. Deliberately high so extending a target list
/// someone else owns cannot clash with their small ids.
const CONNECTION_DND_INFO: u32 = 0x4f58_0001;
const CONNECTION_DND_TEXT_INFO: u32 = 0x4f58_0002;

/// Trigger rules are read once per process. A malformed file is reported in
/// the log and ignored; it must never stop the terminal from starting.
fn active_triggers() -> &'static crate::headless::triggers::TriggerSet {
    static TRIGGERS: once_cell::sync::Lazy<crate::headless::triggers::TriggerSet> =
        once_cell::sync::Lazy::new(|| {
            let path = crate::headless::paths::config_dir().join("triggers.json");
            match crate::headless::triggers::TriggerSet::load(&path) {
                Ok(set) => {
                    if !set.is_empty() {
                        LOGGER.info(&format!("triggers_loaded count={}", set.len()));
                    }
                    set
                }
                Err(error) => {
                    LOGGER.warning(&format!("triggers_failed error={}", error));
                    crate::headless::triggers::TriggerSet::default()
                }
            }
        });
    &TRIGGERS
}

pub(crate) fn send_desktop_notification(title: &str, body: &str) {
    if crate::notes::which("notify-send").is_none() {
        return;
    }
    let title = if title.trim().is_empty() {
        "Oxterm"
    } else {
        title
    };
    crate::notes::spawn_detached(
        "notify-send",
        &["-a", "Oxterm", "-i", "terminal", title, body],
    );
}

/// Selection shape while VI copy mode is active.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ViVisualMode {
    #[default]
    None,
    Char,
    Line,
    Block,
}

/// One command as reported by the shell integration: the prompt it started
/// at, the command line, its exit status and how long it took. Used by the
/// sticky command header and the scrollbar marks.
#[derive(Clone, Debug, Default)]
pub struct CommandBlock {
    pub prompt_row: i64,
    pub command_row: i64,
    pub end_row: i64,
    pub command: String,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
    pub started_at: Option<Instant>,
    pub finished: bool,
}

pub const OXTERM_COMMANDS: &[&str] = &[
    "history", "wnotes", "onotes", "learn", "optimize", "session", "snippet", "ssh", "fix",
    "agent", "help", "clear", "cls",
];

/// A row in the command palette: a slash command or a direct action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteRow {
    Command(String),
    Action(String),
    /// A saved connection, by id.
    Connection(String),
    /// An entry from `extensions.json`, by id.
    External(String),
}

struct PaletteAction {
    id: &'static str,
    title: &'static str,
    detail: &'static str,
    keys: &'static str,
}

const PALETTE_ACTIONS: &[PaletteAction] = &[
    PaletteAction {
        id: "new-tab",
        title: "New tab",
        detail: "Open a new terminal tab",
        keys: "Ctrl+Shift+T",
    },
    PaletteAction {
        id: "new-window",
        title: "New window",
        detail: "Open a new Oxterm window",
        keys: "Ctrl+Shift+N",
    },
    PaletteAction {
        id: "close-tab",
        title: "Close tab",
        detail: "Close the active terminal tab",
        keys: "Ctrl+Shift+W",
    },
    PaletteAction {
        id: "close-window",
        title: "Close window",
        detail: "Close this Oxterm window",
        keys: "Ctrl+Shift+Q",
    },
    PaletteAction {
        id: "split-vertical",
        title: "Split vertical",
        detail: "Arrange two panes left and right",
        keys: "Ctrl+Shift+E",
    },
    PaletteAction {
        id: "split-horizontal",
        title: "Split horizontal",
        detail: "Arrange two panes top and bottom",
        keys: "Ctrl+Shift+D",
    },
    PaletteAction {
        id: "toggle-split-zoom",
        title: "Toggle split zoom",
        detail: "Zoom the active pane or restore both",
        keys: "Ctrl+B, z",
    },
    PaletteAction {
        id: "equalize-splits",
        title: "Equalize splits",
        detail: "Give both panes the same size",
        keys: "Ctrl+B, =",
    },
    PaletteAction {
        id: "focus-other-pane",
        title: "Switch split pane",
        detail: "Move focus to the other pane",
        keys: "Ctrl+B, o",
    },
    PaletteAction {
        id: "next-tab",
        title: "Next tab",
        detail: "Switch to the next terminal tab",
        keys: "Ctrl+PageDown",
    },
    PaletteAction {
        id: "prev-tab",
        title: "Previous tab",
        detail: "Switch to the previous terminal tab",
        keys: "Ctrl+PageUp",
    },
    PaletteAction {
        id: "rename-tab",
        title: "Rename tab",
        detail: "Give the active tab a custom name",
        keys: "Ctrl+Shift+S",
    },
    PaletteAction {
        id: "detach-tab",
        title: "Detach tab",
        detail: "Move the active tab into its own window",
        keys: "",
    },
    PaletteAction {
        id: "search-scrollback",
        title: "Search scrollback",
        detail: "Find text in the terminal buffer",
        keys: "Ctrl+Shift+F",
    },
    PaletteAction {
        id: "history-search",
        title: "Search command history",
        detail: "Open the interactive history picker",
        keys: "Ctrl+R",
    },
    PaletteAction {
        id: "hints",
        title: "Hint mode",
        detail: "Select URLs, paths, file:line locations and Git SHAs",
        keys: "Ctrl+Shift+H",
    },
    PaletteAction {
        id: "vi-copy",
        title: "VI copy mode",
        detail: "Navigate and yank text with VI motions",
        keys: "Ctrl+Shift+Y",
    },
    PaletteAction {
        id: "open-pager",
        title: "Open last output in pager",
        detail: "Show the last command's output in a new tab",
        keys: "Ctrl+Shift+G",
    },
    PaletteAction {
        id: "copy-output",
        title: "Copy last command output",
        detail: "Put the last command's output on the clipboard",
        keys: "",
    },
    PaletteAction {
        id: "ssh-tunnels",
        title: "SSH tunnels",
        detail: "Inspect the active session's -L, -R and -D forwards",
        keys: "",
    },
    PaletteAction {
        id: "toggle-broadcast",
        title: "Toggle broadcast input",
        detail: "Send keystrokes to every pane in this window",
        keys: "Ctrl+Shift+B",
    },
    PaletteAction {
        id: "zoom-in",
        title: "Zoom font in",
        detail: "Increase the terminal font size",
        keys: "Ctrl++",
    },
    PaletteAction {
        id: "zoom-out",
        title: "Zoom font out",
        detail: "Decrease the terminal font size",
        keys: "Ctrl+-",
    },
    PaletteAction {
        id: "zoom-reset",
        title: "Reset font zoom",
        detail: "Return to the configured font size",
        keys: "Ctrl+0",
    },
    PaletteAction {
        id: "reset-terminal",
        title: "Reset terminal",
        detail: "Reset the terminal state",
        keys: "Ctrl+Shift+R",
    },
    PaletteAction {
        id: "reset-clear",
        title: "Reset and clear",
        detail: "Reset the terminal and clear the scrollback",
        keys: "Ctrl+Shift+X",
    },
    PaletteAction {
        id: "open-file-manager",
        title: "Open file manager here",
        detail: "Open the current directory in the file manager",
        keys: "",
    },
    PaletteAction {
        id: "session-switcher",
        title: "Session switcher",
        detail: "Search local, foreign and detached sessions",
        keys: "Ctrl+Shift+O",
    },
    PaletteAction {
        id: "ssh-picker",
        title: "Connect to SSH host",
        detail: "Choose a saved connection or a host from ~/.ssh/config",
        keys: "Ctrl+Shift+K",
    },
    PaletteAction {
        id: "reattach-tab",
        title: "Return to main window",
        detail: "Put a detached terminal back as a tab",
        keys: "",
    },
    PaletteAction {
        id: "connections-panel",
        title: "Connections panel",
        detail: "Browse, edit and open saved SSH connections",
        keys: "Ctrl+Shift+J",
    },
    PaletteAction {
        id: "tunnel-manager",
        title: "Tunnel manager",
        detail: "Start, stop and edit the SSH tunnels of every connection",
        keys: "",
    },
    PaletteAction {
        id: "agent-settings",
        title: "Agent settings",
        detail: "Choose, test and enable an ACP agent for the agent pane",
        keys: "",
    },
];

const HINT_CHARS: &str = "asdfghjklqwertyuiopzxcvbnm";

static HINT_URL_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
static HINT_PATH_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
static HINT_FILE_LINE_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
static HINT_GIT_SHA_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
static HINT_IP_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
static URL_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();

fn hint_url_re() -> &'static Regex {
    HINT_URL_RE.get_or_init(|| {
        Regex::new(r"(?i)(https?://|ssh://|ftp://|git@|www\.)[\w.\-_~:/?#\[\]@!$&'()*+,;=%]+")
            .unwrap()
    })
}

fn hint_path_re() -> &'static Regex {
    HINT_PATH_RE.get_or_init(|| {
        Regex::new(r"(~?/[\w.\-~+#@!]{2,}(?:/[\w.\-~+#@!]+)*/?)|(\./[\w.\-~+#@!]{1,}(?:/[\w.\-~+#@!]+)*/?)").unwrap()
    })
}

/// Source locations such as `src/window.rs:1820:34` or `/tmp/a.c:12`.
///
/// The leading boundary keeps `C:\` and URL authorities out of the match; the
/// shape is validated again by [`parse_file_location`].
fn hint_file_line_re() -> &'static Regex {
    HINT_FILE_LINE_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s(\[\{'`<>])([A-Za-z0-9_./~+@\-]+:[0-9]{1,6}(?::[0-9]{1,4})?)").unwrap()
    })
}

fn hint_git_sha_re() -> &'static Regex {
    HINT_GIT_SHA_RE.get_or_init(|| Regex::new(r"(?i)\b([0-9a-f]{40}|[0-9a-f]{7,39})\b").unwrap())
}

fn hint_ip_re() -> &'static Regex {
    HINT_IP_RE.get_or_init(|| Regex::new(r"\b((?:\d{1,3}\.){3}\d{1,3})\b").unwrap())
}

fn url_re() -> &'static Regex {
    URL_RE.get_or_init(|| {
        Regex::new(r"(?i)(https?://|ssh://|ftp://|git@|www\.)[\w.\-_~:/?#\[\]@!$&'()*+,;=%]+")
            .unwrap()
    })
}

fn hex_to_rgba(hex: &str) -> gdk::RGBA {
    gdk::RGBA::parse(hex).unwrap_or_else(|_| gdk::RGBA::new(0.0, 0.0, 0.0, 1.0))
}

pub fn event_text(ev: &gdk::EventKey) -> String {
    match ev.keyval().to_unicode() {
        Some(c) => c.to_string(),
        None => String::new(),
    }
}

fn sanitize_terminal_text(text: &str) -> String {
    text.chars()
        .filter(|c| {
            *c == '\n'
                || *c == '\r'
                || *c == '\t'
                || (*c >= ' ' && *c != '\u{7f}' && !('\u{80}'..='\u{9f}').contains(c))
        })
        .collect()
}

/// Convert a byte offset within `line` into a terminal column (one per char).
fn char_column(line: &str, byte_offset: usize) -> usize {
    line.get(..byte_offset)
        .map(|prefix| prefix.chars().count())
        .unwrap_or(byte_offset)
}

fn safe_web_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let url = if raw.to_ascii_lowercase().starts_with("www.") {
        format!("https://{}", raw)
    } else {
        raw.to_string()
    };
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return None;
    }
    let authority = url.split_once("://")?.1.split('/').next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(url)
}

/// A source location of the form `path:line[:column]`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileLocation {
    path: String,
    line: u32,
    column: Option<u32>,
}

/// Parse compiler/log locations such as `src/window.rs:1820:34`.
///
/// This deliberately accepts only shapes that look like source files: a path
/// with a directory component, a known source extension, or a well-known
/// extensionless filename. That keeps `example.com:8080` and `12:30` out.
fn parse_file_location(raw: &str) -> Option<FileLocation> {
    let text = raw
        .trim()
        .trim_matches(|c| {
            matches!(
                c,
                '"' | '\''
                    | '`'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
            )
        })
        .trim_end_matches([',', ';', '.']);
    let mut parts = text.rsplitn(3, ':');
    let last = parts.next()?;
    let second = parts.next();
    let third = parts.next();
    let (path, line, column) = match (third, second) {
        (Some(path), Some(line)) => (
            path,
            line.parse::<u32>().ok()?,
            Some(last.parse::<u32>().ok()?),
        ),
        (None, Some(path)) => (path, last.parse::<u32>().ok()?, None),
        _ => return None,
    };
    if path.is_empty() || line == 0 || column == Some(0) || !looks_like_file_path(path) {
        return None;
    }
    Some(FileLocation {
        path: path.to_string(),
        line,
        column,
    })
}

fn looks_like_file_path(path: &str) -> bool {
    if path.contains("://") || path.starts_with("git@") {
        return false;
    }
    // host:port, not a file
    if path.contains('@') && !path.contains('/') {
        return false;
    }
    if path
        .split('.')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    if path.contains('/') {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if matches!(
        name,
        "Makefile"
            | "Dockerfile"
            | "Containerfile"
            | "Jenkinsfile"
            | "Vagrantfile"
            | "Rakefile"
            | "Gemfile"
            | "Procfile"
            | "Justfile"
            | "CMakeLists.txt"
    ) {
        return true;
    }
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "rs" | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hpp"
            | "hh"
            | "go"
            | "py"
            | "pyi"
            | "js"
            | "mjs"
            | "cjs"
            | "jsx"
            | "ts"
            | "tsx"
            | "java"
            | "kt"
            | "kts"
            | "rb"
            | "php"
            | "pl"
            | "pm"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "lua"
            | "swift"
            | "m"
            | "mm"
            | "cs"
            | "fs"
            | "fsx"
            | "hs"
            | "ml"
            | "mli"
            | "ex"
            | "exs"
            | "erl"
            | "hrl"
            | "clj"
            | "cljs"
            | "cljc"
            | "scala"
            | "sc"
            | "sql"
            | "md"
            | "markdown"
            | "rst"
            | "txt"
            | "log"
            | "json"
            | "jsonl"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "config"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "vue"
            | "svelte"
            | "dart"
            | "zig"
            | "nim"
            | "v"
            | "sv"
            | "vhd"
            | "vhdl"
            | "tex"
            | "bib"
            | "adoc"
            | "org"
            | "cmake"
            | "mk"
            | "gradle"
            | "properties"
            | "service"
            | "desktop"
            | "env"
            | "lock"
            | "diff"
            | "patch"
            | "csv"
            | "tsv"
    )
}

/// Whether `text` is a single filesystem path, as selected by the user.
///
/// The regex used for on-screen detection cannot express spaces, but a
/// selection can legitimately be `/home/ana/My Files`, so this only checks the
/// shape and leaves existence to the caller.
fn path_token(raw: &str) -> Option<String> {
    let text = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’'));
    if text.is_empty() || text.chars().any(|c| c.is_control()) {
        return None;
    }
    let looks_like_path = text == "~"
        || text.starts_with("~/")
        || text.starts_with('/')
        || text.starts_with("./")
        || text.starts_with("../");
    looks_like_path.then(|| text.to_string())
}

/// Trailing characters a path can pick up from the surrounding sentence, such
/// as the full stop in `see /tmp/notes.` or the closing bracket in `(/tmp/x)`.
fn is_path_punctuation(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | ':' | ';' | '!' | '?' | ')' | ']' | '}' | '\'' | '"' | '`'
    )
}

/// Append a menu item that runs `action` on this terminal. The item holds only
/// a weak reference, so a menu that outlives its terminal is harmless.
fn menu_action<F>(menu: &gtk::Menu, term: &TerminalBox, label: &str, action: F) -> gtk::MenuItem
where
    F: Fn(&TerminalBox) + 'static,
{
    let item = gtk::MenuItem::with_label(label);
    let weak = crate::SendWeak::new(term);
    item.connect_activate(move |_| {
        if let Some(t) = weak.upgrade() {
            action(&t);
        }
    });
    menu.append(&item);
    item
}

/// Same as [`menu_action`], but for window-level actions (tabs, split, …).
fn menu_window_action<F>(
    menu: &gtk::Menu,
    term: &TerminalBox,
    label: &str,
    action: F,
) -> gtk::MenuItem
where
    F: Fn(&dyn crate::window::TerminalWindow) + 'static,
{
    let item = gtk::MenuItem::with_label(label);
    let weak = crate::SendWeak::new(term);
    item.connect_activate(move |_| {
        if let Some(t) = weak.upgrade() {
            t.call_window(|w| action(w));
        }
    });
    menu.append(&item);
    item
}

/// Add a submenu and return the (empty) menu to fill.
fn menu_submenu(menu: &gtk::Menu, label: &str) -> gtk::Menu {
    let item = gtk::MenuItem::with_label(label);
    let submenu = gtk::Menu::new();
    item.set_submenu(Some(&submenu));
    menu.append(&item);
    submenu
}

/// Shorten long labels (URLs, commands) so the menu stays readable.
fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        format!("{}...", text.chars().take(max).collect::<String>())
    } else {
        text.to_string()
    }
}

fn open_pty_slave(master: RawFd) -> Result<RawFd, String> {
    // `ptsname` returns a pointer to a static buffer shared by all threads;
    // `ptsname_r` writes into our own buffer instead.
    let mut name = [0 as libc::c_char; 128];
    if unsafe { libc::ptsname_r(master, name.as_mut_ptr(), name.len()) } != 0 {
        return Err("ptsname failed".to_string());
    }
    // O_CLOEXEC: the fd is handed to the broker/child PTY explicitly (dup2 in
    // pre_exec, which clears the flag on the target), so it must not leak
    // into unrelated children spawned in between.
    let slave = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave < 0 {
        Err("cannot open slave pty".to_string())
    } else {
        Ok(slave)
    }
}

fn set_gui_slave_raw(fd: RawFd) -> Result<(), String> {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
        unsafe { libc::close(fd) };
        return Err("cannot configure GUI PTY".to_string());
    }
    let mut termios = unsafe { termios.assume_init() };
    unsafe { libc::cfmakeraw(&mut termios) };
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) } != 0 {
        unsafe { libc::close(fd) };
        return Err("cannot configure GUI PTY".to_string());
    }
    Ok(())
}

// Apply `font_rendering` and `font_hinting` to a terminal.
//
// VTE smooths text through `vte_terminal_set_font_options()`, which the safe
// `zoha-vte` wrapper does not bind (its generated method is still a TODO) and
// which `zoha-vte-sys` only declares behind a `v0_74` feature that does not
// compile against cairo-rs 0.18. The callable itself only exists since VTE
// 0.74, while long-term distributions still ship 0.70 (Debian 12), so resolve
// the symbol at run time instead of linking against it: a missing symbol must
// disable the tweak, not break the build. VTE copies the options, so the
// pointer only has to live for the call.
type SetFontOptions =
    unsafe extern "C" fn(*mut std::ffi::c_void, *const cairo::ffi::cairo_font_options_t);

fn font_options_setter() -> Option<SetFontOptions> {
    static SETTER: std::sync::OnceLock<Option<SetFontOptions>> = std::sync::OnceLock::new();
    *SETTER.get_or_init(|| {
        // SAFETY: `dlsym` may return NULL, which is handled below.
        let symbol = unsafe {
            libc::dlsym(
                libc::RTLD_DEFAULT,
                c"vte_terminal_set_font_options".as_ptr(),
            )
        };
        if symbol.is_null() {
            LOGGER.warning("font_options_unavailable error=vte_before_0_74");
            return None;
        }
        // SAFETY: the symbol is VTE's font options setter, declared in the
        // VTE headers with exactly this signature.
        Some(unsafe { std::mem::transmute::<*mut std::ffi::c_void, SetFontOptions>(symbol) })
    })
}

fn apply_font_rendering(vte: &zoha_vte::Terminal, s: &settings::Settings) {
    use glib::translate::ToGlibPtr;

    let antialias = s.get_str("font_rendering");
    let hinting = s.get_str("font_hinting");
    let mut options: Option<cairo::FontOptions> = None;
    if antialias != "system" || hinting != "system" {
        let Ok(mut built) = cairo::FontOptions::new() else {
            LOGGER.error("font_options_failed error=cairo");
            return;
        };
        match antialias.as_str() {
            "none" => built.set_antialias(cairo::Antialias::None),
            "grayscale" => built.set_antialias(cairo::Antialias::Gray),
            "subpixel" => built.set_antialias(cairo::Antialias::Subpixel),
            _ => {}
        }
        match hinting.as_str() {
            "none" => built.set_hint_style(cairo::HintStyle::None),
            "slight" => built.set_hint_style(cairo::HintStyle::Slight),
            "medium" => built.set_hint_style(cairo::HintStyle::Medium),
            "full" => built.set_hint_style(cairo::HintStyle::Full),
            _ => {}
        }
        options = Some(built);
    }
    let Some(set_font_options) = font_options_setter() else {
        return;
    };
    let raw = options
        .as_ref()
        .map(|options| options.to_raw_none())
        .unwrap_or(std::ptr::null_mut());
    // A NULL pointer asks VTE to fall back to the toolkit defaults.
    let terminal: *mut zoha_vte_sys::VteTerminal = vte.to_glib_none().0;
    unsafe {
        set_font_options(terminal.cast(), raw);
    }
}

fn format_duration_ms(duration_ms: i64) -> String {
    if duration_ms < 1_000 {
        format!("{}ms", duration_ms)
    } else if duration_ms < 60_000 {
        format!("{:.1}s", duration_ms as f64 / 1_000.0)
    } else {
        format!("{}m {}s", duration_ms / 60_000, (duration_ms / 1_000) % 60)
    }
}

/// Whether a prompt marker belongs at `row`, given the last marker recorded.
///
/// The integration reports the initial prompt when it loads and again from the
/// first `precmd`, and a shell that re-sources it reports the current prompt
/// again. Two markers on one row make prompt navigation stop twice on the same
/// line, so a prompt that repeats the last prompt row is dropped.
fn should_add_prompt_marker(last: Option<&(i64, String, Option<i64>)>, row: i64) -> bool {
    !matches!(last, Some((last_row, kind, _)) if kind == "prompt" && *last_row == row)
}

/// What the tab's failure marker should do with a reported exit status.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FailureMark {
    Set,
    Clear,
    /// The shell reported no status: neither claim success nor failure.
    Leave,
}

fn failure_mark(status: Option<i64>) -> FailureMark {
    match status {
        Some(0) => FailureMark::Clear,
        Some(_) => FailureMark::Set,
        None => FailureMark::Leave,
    }
}

fn child_status_message(status: i32) -> String {
    let signal = status & 0x7f;
    if signal != 0 && signal != 0x7f {
        format!("[Process terminated by signal {}]", signal)
    } else {
        format!("[Process exited with code {}]", (status >> 8) & 0xff)
    }
}

fn expand_snippet(template: &str, args: &[&str]) -> String {
    let mut expanded = template.replace("{*}", &args.join(" "));
    for (index, arg) in args.iter().enumerate() {
        expanded = expanded.replace(&format!("{{{}}}", index + 1), arg);
    }
    expanded
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn only_web_urls_are_openable() {
        assert!(safe_web_url("https://example.test/path").is_some());
        assert!(safe_web_url("www.example.test").is_some());
        assert!(safe_web_url("file:///etc/passwd").is_none());
        assert!(safe_web_url("ssh://example.test").is_none());
    }

    #[test]
    fn snippets_expand_positional_and_rest_arguments() {
        assert_eq!(
            expand_snippet(
                "git commit -m '{1}' && git push {2} {*}",
                &["message", "origin", "main"]
            ),
            "git commit -m 'message' && git push origin message origin main"
        );
    }

    #[test]
    fn recognizes_a_selected_path() {
        assert_eq!(
            path_token("/home/andres/temp").as_deref(),
            Some("/home/andres/temp")
        );
        assert_eq!(
            path_token("  ~/src/oxterm\n").as_deref(),
            Some("~/src/oxterm")
        );
        assert_eq!(
            path_token("./target/debug").as_deref(),
            Some("./target/debug")
        );
        // A selection can contain spaces, which the on-screen regex cannot.
        assert_eq!(
            path_token("/home/andres/My Files").as_deref(),
            Some("/home/andres/My Files")
        );
        // Not every selected word is a path.
        assert_eq!(path_token("https://example.test/tmp"), None);
        assert_eq!(path_token("ls /tmp"), None);
        assert_eq!(path_token(""), None);
    }

    #[test]
    fn path_punctuation_is_recognised() {
        assert!(is_path_punctuation('.'));
        assert!(is_path_punctuation(')'));
        assert!(!is_path_punctuation('/'));
        assert!(!is_path_punctuation('x'));
    }

    #[test]
    fn char_column_counts_characters_not_bytes() {
        let line = "età → https://example.test";
        let start = line.find("https").unwrap();
        assert_eq!(char_column(line, start), 6);
        assert_eq!(char_column(line, 0), 0);
    }

    #[test]
    fn hint_regex_matches_source_locations() {
        let captures = hint_file_line_re()
            .captures("src/window.rs:1820:34")
            .unwrap();
        assert_eq!(captures.get(1).unwrap().as_str(), "src/window.rs:1820:34");
        let captures = hint_file_line_re().captures("--> /tmp/a.c:12").unwrap();
        assert_eq!(captures.get(1).unwrap().as_str(), "/tmp/a.c:12");
    }

    #[test]
    fn file_line_hints_do_not_duplicate_path_labels() {
        let matches = super::hints::hint_matches_for_line("src/window.rs:1820:34", 7);
        assert_eq!(
            matches,
            vec![(
                "file-line".to_string(),
                "src/window.rs:1820:34".to_string(),
                0,
                7
            )]
        );
        let matches = super::hints::hint_matches_for_line("see /tmp/a.rs:12:3", 0);
        assert!(matches
            .iter()
            .any(|(kind, text, ..)| kind == "file-line" && text == "/tmp/a.rs:12:3"));
    }

    #[test]
    fn parses_source_locations_and_rejects_lookalikes() {
        assert_eq!(
            parse_file_location("src/window.rs:1820:34"),
            Some(FileLocation {
                path: "src/window.rs".to_string(),
                line: 1820,
                column: Some(34),
            })
        );
        assert_eq!(
            parse_file_location("(main.c:7)"),
            Some(FileLocation {
                path: "main.c".to_string(),
                line: 7,
                column: None,
            })
        );
        assert_eq!(
            parse_file_location("./target/debug/log.txt:42:1"),
            Some(FileLocation {
                path: "./target/debug/log.txt".to_string(),
                line: 42,
                column: Some(1),
            })
        );
        assert_eq!(parse_file_location("example.com:8080"), None);
        assert_eq!(parse_file_location("1.2.3.4:80"), None);
        assert_eq!(parse_file_location("12:30"), None);
        assert_eq!(parse_file_location("https://example.test/x.rs:1"), None);
        assert_eq!(parse_file_location("file.rs:0"), None);
    }

    #[test]
    fn shell_quotes_editor_paths() {
        assert_eq!(
            shell_quote(std::path::Path::new("/tmp/plain")),
            "'/tmp/plain'"
        );
        assert_eq!(shell_quote(std::path::Path::new("/tmp/a b")), "'/tmp/a b'");
        assert_eq!(shell_quote(std::path::Path::new("a'b")), "'a'\\''b'");
    }

    #[test]
    fn control_socket_is_resolved_through_ssh_config() {
        if std::process::Command::new("ssh")
            .arg("-V")
            .output()
            .is_err()
        {
            return; // no OpenSSH client available
        }
        let dir = std::env::temp_dir().join(format!("oxterm-ssh-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("cm.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let args = |path: &str| {
            vec![
                "-o".to_string(),
                format!("ControlPath={}", path),
                "-p".to_string(),
                "2222".to_string(),
                "bob@example.test".to_string(),
                "uptime".to_string(),
            ]
        };
        assert_eq!(
            TerminalBox::ssh_control_socket(&args(&socket.to_string_lossy())),
            Some((
                socket.to_string_lossy().into_owned(),
                "example.test".to_string()
            ))
        );
        // A missing socket means no shared connection: never probe.
        assert_eq!(
            TerminalBox::ssh_control_socket(&args(&dir.join("absent").to_string_lossy())),
            None
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Manual check against a real server with a live shared connection:
    /// OXTERM_TEST_SSH_ARGS="-o ControlPath=... -p 2222 user@host" \
    ///     cargo test remote_stats_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn remote_stats_live() {
        let args: Vec<String> = std::env::var("OXTERM_TEST_SSH_ARGS")
            .expect("set OXTERM_TEST_SSH_ARGS")
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let stats = TerminalBox::collect_remote_stats(&args);
        println!("remote stats: {:?}", stats);
        assert!(stats.contains("CPU"));
    }

    #[test]
    fn remote_stats_show_gpu_only_when_the_host_has_one() {
        let without = TerminalBox::format_remote_stats(
            12.0,
            2 * 1024 * 1024 * 1024,
            8 * 1024 * 1024 * 1024,
            10 * 1024 * 1024 * 1024,
            100 * 1024 * 1024 * 1024,
            None,
        );
        assert!(without.contains("CPU") && !without.contains("GPU"));

        let with = TerminalBox::format_remote_stats(
            12.0,
            2 * 1024 * 1024 * 1024,
            8 * 1024 * 1024 * 1024,
            10 * 1024 * 1024 * 1024,
            100 * 1024 * 1024 * 1024,
            Some((42.0, 8192.0, 24576.0, Some(61.0))),
        );
        assert!(with.contains("GPU 42%"));
        assert!(with.contains("8.0G/24.0G"));
        assert!(with.contains("61°C"));
    }

    #[test]
    fn gpu_line_keeps_a_missing_temperature() {
        assert_eq!(
            TerminalBox::parse_gpu_line("42, 8192, 24576, [N/A]"),
            Some((42.0, 8192.0, 24576.0, None))
        );
        assert_eq!(
            TerminalBox::parse_gpu_line("0, 512, 15360, 45"),
            Some((0.0, 512.0, 15360.0, Some(45.0)))
        );
        assert_eq!(TerminalBox::parse_gpu_line(""), None);
        assert_eq!(TerminalBox::parse_gpu_line("42, 8192"), None);
        assert_eq!(TerminalBox::parse_gpu_line("42, 8192, 0"), None);
    }

    #[test]
    fn rebuilds_ssh_arguments_for_mosh_and_autossh() {
        let argv = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        // Exactly as observed in /proc for
        // `mosh --ssh='ssh -p 2223' andres@host -- sleep 9`.
        let mosh = vec![
            "mosh-client".to_string(),
            "-# --ssh=ssh -p 2223 andres@host -- sleep 9 |".to_string(),
            "10.0.0.1".to_string(),
            "60002".to_string(),
        ];
        assert_eq!(mosh_ssh_args(&mosh), Some(argv("-p 2223 andres@host")));
        let mosh_udp_port = vec![
            "mosh-client".to_string(),
            "-# -p 60010 host2 |".to_string(),
            "10.0.0.2".to_string(),
            "60010".to_string(),
        ];
        assert_eq!(mosh_ssh_args(&mosh_udp_port), Some(argv("host2")));
        assert_eq!(mosh_ssh_args(&argv("mosh-client 10.0.0.1 60001")), None);
        assert_eq!(
            autossh_ssh_args(&argv("autossh -M 0 -f -N -L 8080:localhost:80 host")),
            argv("-N -L 8080:localhost:80 host")
        );
        assert!(is_remote_client("mosh-client") && !is_remote_client("bash"));
    }

    #[test]
    fn recognises_terminal_multiplexers() {
        assert!(is_multiplexer_client("tmux"));
        assert!(is_multiplexer_client("screen"));
        assert!(!is_multiplexer_client("ssh"));
        assert!(!is_multiplexer_client("bash"));
    }

    /// Manual check: OXTERM_TEST_SHELL_PID=<pid of a shell running ssh,
    /// autossh or mosh> cargo test remote_session_live -- --ignored --nocapture
    #[test]
    #[ignore]
    fn remote_session_live() {
        let pid: i32 = std::env::var("OXTERM_TEST_SHELL_PID")
            .expect("set OXTERM_TEST_SHELL_PID")
            .parse()
            .unwrap();
        let args = remote_session_args(pid).expect("no remote session found");
        println!("ssh args: {:?}", args);
        let stats = TerminalBox::collect_remote_stats(&args);
        println!("remote stats: {:?}", stats);
        assert!(stats.contains("CPU"));
    }

    #[test]
    fn child_status_reports_signal_termination() {
        assert_eq!(child_status_message(0), "[Process exited with code 0]");
        assert_eq!(
            child_status_message(libc::SIGTERM),
            "[Process terminated by signal 15]"
        );
    }
}

mod imp {
    use super::*;
    use gtk::subclass::prelude::*;

    #[derive(Default)]
    pub struct TerminalBox {
        pub window: RefCell<Option<glib::WeakRef<gtk::Window>>>,
        pub settings_handler: RefCell<Option<glib::SignalHandlerId>>,
        pub vte: RefCell<Option<zoha_vte::Terminal>>,
        pub scroll: RefCell<Option<gtk::ScrolledWindow>>,
        pub overlay: RefCell<Option<gtk::Overlay>>,
        pub osc133_margin: RefCell<Option<gtk::DrawingArea>>,
        pub cmd_bar_revealer: RefCell<Option<gtk::Revealer>>,
        pub cmd_bar: RefCell<Option<gtk::Box>>,
        pub cmd_entry: RefCell<Option<gtk::Entry>>,
        pub cmd_list: RefCell<Option<gtk::ListBox>>,
        pub cmd_row_map: RefCell<std::collections::HashMap<usize, PaletteRow>>,
        pub search_revealer: RefCell<Option<gtk::Revealer>>,
        pub search_entry: RefCell<Option<gtk::SearchEntry>>,
        pub search_label: RefCell<Option<gtk::Label>>,
        pub search_case_btn: RefCell<Option<gtk::ToggleButton>>,
        pub search_regex_btn: RefCell<Option<gtk::ToggleButton>>,
        pub hints_fixed: RefCell<Option<gtk::Fixed>>,
        pub hover_label: RefCell<Option<gtk::Label>>,
        /// Shown when the terminal went silent after Ctrl+S.
        pub pause_label: RefCell<Option<gtk::Label>>,
        pub pause_watch: RefCell<crate::headless::flow_control::PauseWatch>,
        pub pause_check_pending: Cell<bool>,
        pub vi_overlay_area: RefCell<Option<gtk::DrawingArea>>,
        pub hover_cell: Cell<Option<(i64, i64)>>,
        /// Last row and text used by the hover decoder. Mouse motion usually
        /// stays on one line, so the expensive VTE text extraction is reused.
        pub hover_line: RefCell<Option<(i64, String)>>,
        pub undercurl_provider: RefCell<Option<gtk::CssProvider>>,

        pub pid: RefCell<i32>,
        pub pty_fd: RefCell<i32>,
        pub shell_integration_path: RefCell<Option<std::path::PathBuf>>,
        pub remote_id: RefCell<String>,
        pub remote_command: RefCell<String>,
        pub remote_command_running: RefCell<bool>,
        pub remote_handle: RefCell<Option<crate::remote::BrokerHandle>>,
        /// Last broker echo answer and when it was taken. `is_echo_on` runs
        /// per keystroke; without this cache a wedged broker would stall
        /// typing on every key (250ms query timeout each). See `is_echo_on`
        /// for the freshness/safety tradeoff.
        pub echo_cache: Cell<Option<(bool, Instant)>>,
        pub remote_pty: RefCell<Option<zoha_vte::Pty>>,
        pub tmux_prefix: RefCell<bool>,
        pub scroll_follow: RefCell<bool>,
        /// When true (`--hold`), keep this terminal open after its child exits
        /// instead of asking the window to close the tab.
        pub hold: RefCell<bool>,

        pub input_shadow: RefCell<String>,
        pub shadow_anchor: RefCell<Option<(i64, i64)>>,

        pub history_optimizing: RefCell<bool>,
        pub history_search_mode: RefCell<bool>,
        pub history_search_query: RefCell<String>,
        pub history_search_generation: RefCell<u64>,
        pub history_list_display: RefCell<bool>,
        pub history_list_loading: RefCell<bool>,
        pub history_list_results: RefCell<Vec<Vec<serde_json::Value>>>,
        pub history_list_index: RefCell<usize>,
        pub history_list_nlines: RefCell<usize>,
        pub history_sql_mode: RefCell<bool>,
        pub history_tab_mode: RefCell<bool>,
        pub history_tab_original: RefCell<String>,
        pub tab_fallback_pending_before: RefCell<Option<String>>,
        pub tab_fallback_pending_time: RefCell<i64>,
        /// While the history picker is closing, swallow extra Esc presses so a
        /// user tapping Esc to "get out" does not feed lone Esc characters to
        /// the shell (readline interprets them as a pending meta prefix).
        pub history_esc_deadline: RefCell<i64>,

        pub comando_corrente: RefCell<String>,

        pub remote_stats_cache: RefCell<String>,
        pub remote_stats_ts: RefCell<f64>,
        pub remote_stats_running: RefCell<bool>,
        pub ssh_target_cache: RefCell<Option<(Instant, Option<Vec<String>>)>>,
        /// The saved connection this terminal was opened from.
        pub connection_id: RefCell<Option<String>>,
        pub connection_name: RefCell<Option<String>>,
        /// Color scheme for this terminal alone, overriding the settings.
        pub color_override: RefCell<Option<String>>,
        pub font_override: RefCell<Option<String>>,
        pub scrollback_override: Cell<Option<i64>>,
        pub encoding_override: RefCell<Option<String>>,
        pub connection_macros: RefCell<Vec<crate::headless::connections::Macro>>,
        /// Reconnect when ssh loses the connection: delay, attempts so far, start.
        pub reconnect: RefCell<Option<(u32, u32, std::time::Instant)>>,
        pub expect_handler: RefCell<Option<glib::SignalHandlerId>>,
        /// Trigger scanner: last row inspected, the `(row, trigger id)` pairs
        /// already fired, and triggers disabled by `"once": true`.
        pub trigger_row: Cell<i64>,
        pub trigger_fired: RefCell<std::collections::HashSet<(i64, String)>>,
        pub trigger_disabled: RefCell<std::collections::HashSet<String>>,
        /// Last row emitted as `output_line`, so each row is published once.
        pub output_row: Cell<i64>,
        /// Lines collected by `capture` trigger actions.
        pub captured_lines: RefCell<Vec<String>>,
        /// Colour of this tab's label, set by `oxterm action set-tab-color`.
        pub tab_color_override: RefCell<Option<String>>,
        /// Saved connections offered by the palette, read once per opening.
        pub palette_connections: RefCell<Option<Vec<(String, String, String)>>>,

        /// `(row, kind, exit status)`; the status is `None` when the shell
        /// reported an event without one.
        pub osc133_markers: RefCell<Vec<(i64, String, Option<i64>)>>,
        pub osc133_rfd: RefCell<i32>,
        pub osc133_fifo_path: RefCell<String>,
        pub osc133_source_id: RefCell<Option<glib::SourceId>>,
        pub osc133_lines: RefCell<osc133::LineBuffer>,
        pub osc133_last_exit: RefCell<Option<i64>>,
        pub osc133_cmd_start_row: RefCell<i64>,
        pub osc133_integration_active: RefCell<bool>,
        pub osc133_last_history_id: RefCell<Option<u64>>,
        pub osc133_command_started_at: RefCell<Option<Instant>>,
        /// Command typed at Return while shell integration was active. If no
        /// OSC 133 `C` event reports it shortly afterwards, record it anyway:
        /// a stale integration script must never make history stop silently.
        pub osc133_pending_history: RefCell<Option<(String, String)>>,
        pub osc133_history_generation: Cell<u64>,
        pub bell_notify_cmd_running: RefCell<bool>,

        pub search_results: RefCell<Vec<serde_json::Value>>,
        pub search_index: RefCell<usize>,
        pub search_tags: RefCell<Vec<i32>>,
        pub quickmarks: RefCell<Vec<i64>>,
        pub quickmark_index: RefCell<i64>,

        pub hints_active: RefCell<bool>,
        pub hints_buffer: RefCell<String>,
        pub hints_map: RefCell<std::collections::BTreeMap<String, (String, String)>>,

        pub vi_copy_active: RefCell<bool>,
        pub vi_cursor_row: Cell<i64>,
        pub vi_cursor_col: Cell<i64>,
        pub vi_anchor_row: Cell<i64>,
        pub vi_anchor_col: Cell<i64>,
        pub vi_visual_mode: Cell<ViVisualMode>,
        pub vi_pending: RefCell<String>,
        pub vi_count: RefCell<String>,
        pub vi_user_marks: RefCell<Vec<i64>>,
        /// VI copy mode draws every visible row on every frame. Cache the line
        /// text and its character length until the terminal contents change.
        pub vi_line_cache: RefCell<std::collections::HashMap<i64, (String, i64)>>,
        pub vi_last_key: RefCell<Option<gdk::keys::Key>>,
        pub vi_last_key_time: RefCell<i64>,

        /// Command blocks seen through OSC 133, newest last.
        pub command_blocks: RefCell<Vec<CommandBlock>>,
        /// Row of the most recent prompt (OSC 133 ; A).
        pub last_prompt_row: Cell<i64>,
        /// Incremented every time a command finishes; `wait` watches it.
        pub command_generation: Cell<u64>,
        /// Row where the output of the command currently being submitted
        /// starts, captured on Enter. Negative when no command was submitted
        /// through a keystroke (for example a shell hook).
        pub pending_command_row: Cell<i64>,
        pub sticky_header: RefCell<Option<gtk::EventBox>>,
        pub sticky_label: RefCell<Option<gtk::Label>>,
        pub scrollbar_marks: RefCell<Option<gtk::DrawingArea>>,

        pub cached_backspace_binding: RefCell<String>,
        pub cached_delete_binding: RefCell<String>,
        pub cached_broadcast_input: RefCell<bool>,
        pub cached_scroll_on_output: RefCell<bool>,
        pub cmd_bar_visible: RefCell<bool>,

        pub interactive_shell: RefCell<bool>,
        /// Set while this terminal is being moved to another Oxterm window:
        /// the broker and the OSC 133 FIFO outlive this tab.
        pub handed_over: Cell<bool>,
        /// Set on the tab that adopted a session from another window: closing
        /// it ends the session, as closing any other tab does.
        pub adopted: Cell<bool>,
        /// Broker session this relay tab displays (`oxterm -a ID`), so menus
        /// do not offer the same session again as detached.
        pub attached_session: RefCell<Option<String>>,
        /// Set when the window was closed with "Keep Running": the broker owns
        /// the shell and its OSC 133 FIFO now, so both must outlive this tab.
        pub background_kept: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TerminalBox {
        const NAME: &'static str = "TpgkTerminalBox";
        type Type = super::TerminalBox;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for TerminalBox {}

    impl WidgetImpl for TerminalBox {}

    impl ContainerImpl for TerminalBox {}

    impl BoxImpl for TerminalBox {}
}

pub type ValueRow = serde_json::Value;

glib::wrapper! {
    pub struct TerminalBox(ObjectSubclass<imp::TerminalBox>)
        @extends gtk::Box, gtk::Container, gtk::Widget,
        @implements gtk::Orientable;
}

impl TerminalBox {
    pub fn new(window: &MainWindow) -> TerminalBox {
        let this: TerminalBox = glib::Object::new();
        // Not the derived default of 0: closing "the FIFO" of a terminal that
        // never opened one would close this process's standard input, and the
        // next PTY would land on that number and reach its child closed.
        *this.imp().osc133_rfd.borrow_mut() = -1;
        *this.imp().pty_fd.borrow_mut() = -1;
        // Negative means "the trigger scanner has not looked yet"; row 0 is a
        // valid position and must not be confused with the initial state.
        this.imp().trigger_row.set(-1);
        this.imp().output_row.set(-1);
        this.set_orientation(gtk::Orientation::Vertical);
        this.set_hexpand(true);
        this.set_vexpand(true);
        this.init(window);
        this
    }

    #[allow(dead_code)]
    fn imp_state(&self) -> &imp::TerminalBox {
        self.imp()
    }

    fn window(&self) -> Option<gtk::Window> {
        self.imp()
            .window
            .borrow()
            .as_ref()
            .and_then(|w| w.upgrade())
    }

    pub(crate) fn call_window<R>(
        &self,
        f: impl FnOnce(&dyn crate::window::TerminalWindow) -> R,
    ) -> Option<R> {
        let win = self.window()?;
        if let Ok(mw) = win.clone().downcast::<crate::window::MainWindow>() {
            return Some(f(&mw));
        }
        if let Ok(dw) = win.downcast::<crate::window::DetachedWindow>() {
            return Some(f(&dw));
        }
        None
    }

    /// Open a connection dropped on this terminal, the same way as choosing it
    /// in the command palette: in a new tab of the owning window.
    fn open_dropped_connection(&self, id: &str) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        if let Some(win) = self.window() {
            if let Ok(main) = win.downcast::<MainWindow>() {
                main.connect_id(id, crate::connections_ui::Placement::Tab);
                return;
            }
            // `connect_id` is a MainWindow method: a detached window has no tab
            // bar to host the connection. Explain that instead of failing hard.
            self.call_window(|w| {
                w.status_message("Connections can only be opened in the main window", true);
            });
            return;
        }
        LOGGER.warning("connection_drop ignored: terminal has no window");
    }

    /// Make the VTE widget a drop target for the connections panel. If the
    /// widget already has a target list, extend it instead of replacing it so
    /// other drag sources keep working.
    fn setup_connection_drop(&self, vte: &zoha_vte::Terminal) {
        let actions = gdk::DragAction::COPY | gdk::DragAction::MOVE;
        let entries = [
            gtk::TargetEntry::new(
                CONNECTION_DND_TARGET,
                gtk::TargetFlags::SAME_APP,
                CONNECTION_DND_INFO,
            ),
            gtk::TargetEntry::new(
                CONNECTION_DND_TEXT_TARGET,
                gtk::TargetFlags::SAME_APP,
                CONNECTION_DND_TEXT_INFO,
            ),
        ];
        match vte.drag_dest_get_target_list() {
            Some(list) => {
                for entry in &entries {
                    let atom = gdk::Atom::intern(entry.target());
                    if list.find(&atom).is_none() {
                        list.add(&atom, entry.flags().bits(), entry.info());
                    }
                }
                vte.drag_dest_set_target_list(Some(&list));
            }
            None => vte.drag_dest_set(gtk::DestDefaults::ALL, &entries, actions),
        }
        let weak = crate::SendWeak::new(self);
        vte.connect_drag_data_received(move |vte, context, _, _, data, info, time| {
            if info != CONNECTION_DND_INFO && info != CONNECTION_DND_TEXT_INFO {
                return;
            }
            // We finish the drag ourselves below; don't also let GTK's
            // `DestDefaults::DROP` handler do it (same pattern as the file
            // browser).
            vte.stop_signal_emission_by_name("drag-data-received");
            // The custom target carries raw utf-8 bytes, so read them directly
            // rather than going through `SelectionData::text()`.
            let id = String::from_utf8_lossy(&data.data()).trim().to_string();
            if let Some(term) = weak.upgrade() {
                term.open_dropped_connection(&id);
            }
            context.drag_finish(true, false, time);
        });
    }

    pub fn vte(&self) -> zoha_vte::Terminal {
        self.imp().vte.borrow().clone().unwrap()
    }

    /// Scroll adjustment of the terminal (absolute buffer rows).
    pub fn vadjustment(&self) -> gtk::Adjustment {
        self.imp().scroll.borrow().as_ref().unwrap().vadjustment()
    }

    pub fn set_window_ref(&self, win: &impl IsA<gtk::Window>) {
        let mut wref = self.imp().window.borrow_mut();
        *wref = Some(win.upcast_ref::<gtk::Window>().downgrade());
    }

    fn init(&self, window: &MainWindow) {
        let s = settings();
        let vte = zoha_vte::Terminal::new();
        vte.set_scrollback_lines(
            self.imp()
                .scrollback_override
                .get()
                .unwrap_or_else(|| s.get_i64("scrollback_lines")),
        );
        vte.set_mouse_autohide(true);
        vte.set_scroll_on_output(false);
        vte.set_scroll_on_keystroke(s.get_bool("scroll_on_keystroke"));
        vte.add_events(gdk::EventMask::POINTER_MOTION_MASK);
        let weak = crate::SendWeak::new(self);
        vte.connect_motion_notify_event(move |_, event| {
            let Some(term) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let (x, y) = event.position();
            let cell = term.pixel_to_cell(x, y);
            if term.imp().hover_cell.get() == Some(cell) {
                return glib::Propagation::Proceed;
            }
            term.imp().hover_cell.set(Some(cell));
            term.update_hover_label(x, y);
            glib::Propagation::Proceed
        });
        let weak = crate::SendWeak::new(self);
        vte.connect_leave_notify_event(move |_, _| {
            if let Some(term) = weak.upgrade() {
                term.hide_hover_label();
            }
            glib::Propagation::Proceed
        });

        *self.imp().vte.borrow_mut() = Some(vte.clone());
        // The PTY broker no longer polls the window size; wake it whenever
        // the grid changes. VTE applies the new winsize in its own
        // size-allocate handler, which runs before this one.
        let last_grid = std::cell::Cell::new((0i64, 0i64));
        let weak = crate::SendWeak::new(self);
        vte.connect_size_allocate(move |term, _| {
            let grid = (term.column_count(), term.row_count());
            if last_grid.replace(grid) == grid {
                return;
            }
            if let Some(this) = weak.upgrade() {
                if let Some(handle) = this.imp().remote_handle.borrow().as_ref() {
                    handle.notify_resize();
                }
            }
        });
        self.imp()
            .window
            .borrow_mut()
            .replace(window.upcast_ref::<gtk::Window>().downgrade());

        // Dropping a saved connection on the terminal opens it in a new tab.
        self.setup_connection_drop(&vte);

        self.apply_font();
        self.apply_colors();

        let remote_id = crate::remote::new_session_id();
        *self.imp().remote_id.borrow_mut() = remote_id;

        if s.get_bool("cursor_blink") {
            vte.set_cursor_blink_mode(CursorBlinkMode::On);
        } else {
            vte.set_cursor_blink_mode(CursorBlinkMode::Off);
        }
        self.apply_cursor_shape();
        self.apply_palette();
        vte.set_audible_bell(false);
        vte.set_allow_bold(s.get_bool("allow_bold_text"));
        // Enable OSC 8 hyperlinks so programs (ls --hyperlink, gcc, etc.) can
        // emit explicit clickable links, matching modern terminals. Regex-based
        // URL detection already works independently of this.
        vte.set_allow_hyperlink(true);

        let encoding = self
            .imp()
            .encoding_override
            .borrow()
            .clone()
            .unwrap_or_else(|| s.get_str("encoding"));
        let _ = vte.set_encoding(Some(&encoding));

        let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.add(&vte);
        // A terminal only scrolls vertically (through the scrollback). The
        // ScrolledWindow nevertheless installs a horizontal adjustment on the
        // VTE, which implements GtkScrollable; any leftover range there shifts
        // the whole grid sideways instead of reflowing it, hiding the first
        // columns of every line. Pin it at zero so a narrower window always
        // re-flows.
        if let Some(hadj) = vte.hadjustment() {
            hadj.connect_value_changed(|adj| {
                if adj.value() != 0.0 {
                    adj.set_value(0.0);
                }
            });
        }
        *self.imp().scroll.borrow_mut() = Some(scroll.clone());
        self.apply_padding();
        // New adjustments have not emitted a value-changed signal yet, so they
        // must start in follow mode for initial output to reach the bottom.
        *self.imp().scroll_follow.borrow_mut() = true;

        let osc133_margin = gtk::DrawingArea::new();
        osc133_margin.set_size_request(OSC133_GUTTER_WIDTH, -1);
        osc133_margin.set_no_show_all(true);
        // Reserve the gutter up front when the shell integration is enabled.
        // Showing it lazily on the first marker (the first prompt that is not
        // on row 0, i.e. after the first command) shrank the grid by up to a
        // column mid-session: VTE then re-wrapped every full-width line that
        // was already on screen, moving the last character of each one to the
        // next row.
        osc133_margin.set_visible(s.get_bool("osc133"));
        {
            let weak = crate::SendWeak::new(self);
            osc133_margin.connect_draw(move |area, cr| {
                if let Some(t) = weak.upgrade() {
                    t.draw_osc133_margin(area, cr);
                }
                glib::Propagation::Proceed
            });
        }
        *self.imp().osc133_margin.borrow_mut() = Some(osc133_margin.clone());

        let vadj = scroll.vadjustment();
        {
            let weak = crate::SendWeak::new(self);
            vadj.connect_value_changed(move |adj| {
                if let Some(t) = weak.upgrade() {
                    t.on_vadj_value_changed(adj);
                }
            });
            let weak = crate::SendWeak::new(self);
            vadj.connect_changed(move |adj| {
                if let Some(t) = weak.upgrade() {
                    t.on_vadj_changed(adj);
                }
            });
        }

        let term_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        term_box.set_hexpand(true);
        term_box.set_vexpand(true);
        term_box.pack_start(&osc133_margin, false, false, 0);
        term_box.pack_start(&scroll, true, true, 0);

        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.add(&term_box);
        self.pack_start(&overlay, true, true, 0);
        *self.imp().overlay.borrow_mut() = Some(overlay.clone());

        // The command bar and the scrollback search bar are only needed when
        // the user asks for them. Building them lazily keeps each new tab (and
        // session restore) much cheaper while saving a sizeable widget tree
        // when they are never used. See `ensure_command_bar`/`ensure_search_bar`.
        let hints_fixed = gtk::Fixed::new();
        hints_fixed.set_no_show_all(true);
        hints_fixed.hide();
        overlay.add_overlay(&hints_fixed);
        *self.imp().hints_fixed.borrow_mut() = Some(hints_fixed);

        let vi_overlay_area = gtk::DrawingArea::new();
        vi_overlay_area.set_no_show_all(true);
        vi_overlay_area.set_hexpand(true);
        vi_overlay_area.set_vexpand(true);
        vi_overlay_area.set_halign(gtk::Align::Fill);
        vi_overlay_area.set_valign(gtk::Align::Fill);
        vi_overlay_area.hide();
        let weak = crate::SendWeak::new(self);
        vi_overlay_area.connect_draw(move |area, cr| {
            if let Some(t) = weak.upgrade() {
                t.draw_vi_overlay(area, cr);
            }
            glib::Propagation::Proceed
        });
        overlay.add_overlay(&vi_overlay_area);
        *self.imp().vi_overlay_area.borrow_mut() = Some(vi_overlay_area);

        // Sticky header: pinned over the top of the page while the user is
        // scrolled back into a command's output. It is an EventBox so a click
        // can jump to the command that produced the visible lines.
        let sticky = gtk::EventBox::new();
        sticky.set_halign(gtk::Align::Fill);
        sticky.set_valign(gtk::Align::Start);
        sticky.set_hexpand(true);
        sticky.set_no_show_all(true);
        sticky.hide();
        sticky.style_context().add_class("oxterm-sticky-header");
        let sticky_label = gtk::Label::new(None);
        sticky_label.set_xalign(0.0);
        sticky_label.set_ellipsize(pango::EllipsizeMode::End);
        sticky_label.set_single_line_mode(true);
        sticky.add(&sticky_label);
        {
            let weak = crate::SendWeak::new(self);
            sticky.connect_button_press_event(move |_w, ev| {
                if ev.button() == 1 {
                    if let Some(t) = weak.upgrade() {
                        t.scroll_to_sticky_block();
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        overlay.add_overlay(&sticky);
        *self.imp().sticky_header.borrow_mut() = Some(sticky);
        *self.imp().sticky_label.borrow_mut() = Some(sticky_label);

        // Scrollbar marks: a thin strip over the scrollbar that shows where
        // commands (and their failures) are.
        let scrollbar_marks = gtk::DrawingArea::new();
        scrollbar_marks.set_size_request(10, 1);
        scrollbar_marks.set_hexpand(false);
        scrollbar_marks.set_vexpand(true);
        scrollbar_marks.set_halign(gtk::Align::End);
        scrollbar_marks.set_valign(gtk::Align::Fill);
        scrollbar_marks.set_no_show_all(true);
        scrollbar_marks.hide();
        // GTK 3 keeps delivering pointer events to an overlay child even when
        // it is marked as pass-through, so a plain strip covering the
        // scrollbar swallowed every click and drag aimed at it: the thumb
        // could not be grabbed. Give the strip its own window (transparent to
        // the scrollbar below) and an empty input shape, so the pointer
        // reaches the scrolled window underneath. The shape must be applied
        // after the window is mapped; setting it on realize is overwritten by
        // GTK's own mapping. On a backend without input shapes, leave the
        // marks out rather than making the scrollbar unusable.
        let input_shapes = gdk::Display::default()
            .map(|display| display.supports_input_shapes())
            .unwrap_or(false);
        if input_shapes {
            scrollbar_marks.set_has_window(true);
            scrollbar_marks.connect_map(|area| {
                if let Some(window) = area.window() {
                    window.input_shape_combine_region(&cairo::Region::create(), 0, 0);
                }
            });
        }
        {
            let weak = crate::SendWeak::new(self);
            scrollbar_marks.connect_draw(move |area, cr| {
                if let Some(t) = weak.upgrade() {
                    t.draw_scrollbar_marks(area, cr);
                }
                glib::Propagation::Proceed
            });
        }
        if input_shapes {
            overlay.add_overlay(&scrollbar_marks);
            overlay.set_overlay_pass_through(&scrollbar_marks, true);
        }
        *self.imp().scrollbar_marks.borrow_mut() = Some(scrollbar_marks);

        // Configure the scrollbar (and the marks strip drawn over it) now that
        // both exist. Doing this before the strip was created left it hidden.
        self.apply_scrollbar_position();

        // VTE signals. `child-exited` is not among them: VTE signals the child
        // it watched when its widget is disposed, which would kill a session
        // that `Tabs > Move Tab from Another Oxterm` just adopted. The child is
        // reaped by the watch installed in `launch`.
        {
            let weak = crate::SendWeak::new(self);
            vte.connect_selection_changed(move |t| {
                if let Some(t2) = weak.upgrade() {
                    t2.on_selection_changed(t);
                }
            });
        }
        {
            let weak = crate::SendWeak::new(self);
            vte.connect_button_press_event(move |_w, ev| {
                if let Some(t) = weak.upgrade() {
                    return t.on_button_press(ev);
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = crate::SendWeak::new(self);
            vte.connect_key_press_event(move |_w, ev| {
                if let Some(t) = weak.upgrade() {
                    return t.on_key_press(ev);
                }
                glib::Propagation::Proceed
            });
        }
        {
            // Looking at a terminal clears a failure marker left by a command
            // that finished while it was in the background.
            let weak = crate::SendWeak::new(self);
            vte.connect_focus_in_event(move |_w, _ev| {
                if let Some(t) = weak.upgrade() {
                    t.publish_event("pane_focused", json!({}));
                    let term = t.clone();
                    t.call_window(move |win| win.clear_tab_failure_signal(&term));
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = crate::SendWeak::new(self);
            vte.connect_window_title_changed(move |t| {
                if let Some(t2) = weak.upgrade() {
                    t2.publish_event(
                        "title_changed",
                        json!({"title": t.window_title().map(|title| title.to_string()).unwrap_or_default()}),
                    );
                    t2.on_title_changed(t);
                }
            });
        }
        {
            // OSC 7: the shell's own idea of the current directory. Display
            // only; `get_cwd()` stays authoritative for history and spawning.
            let weak = crate::SendWeak::new(self);
            vte.connect_current_directory_uri_changed(move |_t| {
                if let Some(t2) = weak.upgrade() {
                    t2.publish_event("cwd_changed", json!({"cwd": t2.display_cwd()}));
                    t2.refresh_cwd_display();
                }
            });
        }
        {
            let weak = crate::SendWeak::new(self);
            vte.connect_bell(move |_t| {
                if let Some(t2) = weak.upgrade() {
                    t2.publish_event("bell", json!({}));
                }
            });
        }
        {
            // Output arrives in bursts: look once it settles, not on every chunk.
            // The handler is installed even without triggers because an
            // `events --output` subscriber can connect later.
            let weak = crate::SendWeak::new(self);
            let pending = Rc::new(Cell::new(false));
            vte.connect_contents_changed(move |_| {
                if let Some(term) = weak.upgrade() {
                    term.note_output_for_pause();
                }
                // Any output can shift or rewrite rows, so cached VI copy
                // lines are no longer trustworthy.
                if let Some(term) = weak.upgrade() {
                    if *term.imp().vi_copy_active.borrow() {
                        term.clear_vi_line_cache();
                    }
                }
                // No trigger configured and no output subscriber: scheduling a
                // timeout for every chunk would only add main-loop churn.
                if active_triggers().is_empty() && !crate::headless::events::bus().wants_output() {
                    return;
                }
                if pending.replace(true) {
                    return;
                }
                let pending = pending.clone();
                let weak = weak.clone();
                glib::timeout_add_local_once(Duration::from_millis(80), move || {
                    pending.set(false);
                    if let Some(term) = weak.upgrade() {
                        term.check_triggers();
                    }
                });
            });
        }
        vte.add_events(gdk::EventMask::SCROLL_MASK);

        let url_regex = VteRegex::for_match(
            r"(https?://|ssh://|ftp://|git@|www\.)[\w\.\-_~:/?#\[\]@!$&'()*+,;=%]+",
            0x400,
        )
        .ok();
        if let Some(regex) = url_regex {
            let tag = vte.match_add_regex(&regex, 0x400);
            vte.match_set_cursor_type(tag, gdk::CursorType::Hand2);
        }
        vte.set_allow_hyperlink(true);

        // NOTE: the old "resize nudge" (set_size(rows-1) then set_size(rows) on
        // every size-allocate) has been removed. It forced the child to redraw
        // twice for every allocation change, which made full-screen apps like
        // top/htop look like they refreshed two or more times at once (stuttering).
        // VTE already sends the correct winsize/SIGWINCH to the child when the
        // widget is really resized, so the nudge was both redundant and harmful.

        let undercurl_provider = gtk::CssProvider::new();
        let ctx = vte.style_context();
        ctx.add_provider(
            &undercurl_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        *self.imp().undercurl_provider.borrow_mut() = Some(undercurl_provider);
        self.apply_undercurl();

        *self.imp().cached_backspace_binding.borrow_mut() = s.get_str("backspace_binding");
        *self.imp().cached_delete_binding.borrow_mut() = s.get_str("delete_binding");
        *self.imp().cached_broadcast_input.borrow_mut() = s.get_bool("broadcast_input");
        *self.imp().cached_scroll_on_output.borrow_mut() = s.get_bool("scroll_on_output");

        // Settings callback
        let weak = crate::SendWeak::new(self);
        let handler = s.connect_changed(move || {
            if let Some(t) = weak.upgrade() {
                t.apply_settings();
            }
        });
        *self.imp().settings_handler.borrow_mut() = Some(handler);

        *self.imp().cmd_bar_visible.borrow_mut() = false;
        self.imp().pending_command_row.set(-1);

        self.show_all();
    }

    // ── Settings / apply ─────────────────────────────────────

    pub fn apply_settings(&self) {
        self.apply_font();
        self.apply_colors();
        self.apply_cursor_shape();
        self.apply_palette();
        self.apply_scrollbar_position();
        self.apply_padding();
        self.apply_undercurl();
        let s = settings();
        let vte = self.vte();
        vte.set_scrollback_lines(s.get_i64("scrollback_lines"));
        vte.set_scroll_on_keystroke(s.get_bool("scroll_on_keystroke"));
        if s.get_bool("cursor_blink") {
            vte.set_cursor_blink_mode(CursorBlinkMode::On);
        } else {
            vte.set_cursor_blink_mode(CursorBlinkMode::Off);
        }
        vte.set_allow_bold(s.get_bool("allow_bold_text"));
        vte.set_bold_is_bright(s.get_bool("bold_is_bright"));
        vte.set_enable_sixel(s.get_bool("sixel"));
        vte.set_scroll_unit_is_pixels(s.get_bool("smooth_scroll"));
        // VTE expects printable ASCII here; ignore anything else instead of
        // passing a malformed list to the C library.
        let word_chars: String = s
            .get_str_default("word_char_exceptions", "-./?%&#:_=+@~")
            .chars()
            .filter(|c| c.is_ascii_graphic())
            .collect();
        vte.set_word_char_exceptions(&word_chars);
        let encoding = s.get_str("encoding");
        let _ = vte.set_encoding(Some(&encoding));
        *self.imp().cached_backspace_binding.borrow_mut() = s.get_str("backspace_binding");
        *self.imp().cached_delete_binding.borrow_mut() = s.get_str("delete_binding");
        *self.imp().cached_broadcast_input.borrow_mut() = s.get_bool("broadcast_input");
        *self.imp().cached_scroll_on_output.borrow_mut() = s.get_bool("scroll_on_output");
        // Toggling the shell integration in the settings dialog adds or
        // removes the gutter; keep the grid consistent with it.
        self.set_osc133_gutter_visible(
            *self.imp().interactive_shell.borrow() && s.get_bool("osc133"),
        );
    }

    fn apply_font(&self) {
        let s = settings();
        let family = s.get_str("font_name");
        let size = s.get_i64("font_size");
        let mut fd = pango::FontDescription::new();
        fd.set_family(&family);
        fd.set_size(size as i32 * pango::SCALE);
        if let Some(font) = self.imp().font_override.borrow().as_deref() {
            fd = pango::FontDescription::from_string(font);
        }
        let vte = self.vte();
        vte.set_font(Some(&fd));
        apply_font_rendering(&vte, &s);
        // VTE re-wraps the whole buffer when a cell metric changes, so only
        // touch the scales when the value actually differs.
        let height = s.get_f64("cell_height_scale");
        if (vte.cell_height_scale() - height).abs() > f64::EPSILON {
            vte.set_cell_height_scale(height);
        }
        let width = s.get_f64("cell_width_scale");
        if (vte.cell_width_scale() - width).abs() > f64::EPSILON {
            vte.set_cell_width_scale(width);
        }
        vte.set_enable_shaping(s.get_bool("text_shaping"));
    }

    fn apply_padding(&self) {
        let s = settings();
        let h = s.get_i64("window_padding_horizontal") as i32;
        let v = s.get_i64("window_padding_vertical") as i32;
        let vte = self.vte();
        vte.set_margin_start(h);
        vte.set_margin_end(h);
        vte.set_margin_top(v);
        vte.set_margin_bottom(v);
    }

    fn apply_undercurl(&self) {
        let style = settings().get_str("undercurl_style");
        let css_map = [
            (
                "single",
                "vte-terminal { text-decoration-line: underline; text-decoration-style: solid; }",
            ),
            (
                "double",
                "vte-terminal { text-decoration-line: underline; text-decoration-style: double; }",
            ),
            (
                "curly",
                "vte-terminal { text-decoration-line: underline; text-decoration-style: wavy; }",
            ),
            (
                "dashed",
                "vte-terminal { text-decoration-line: underline; text-decoration-style: dashed; }",
            ),
            (
                "dotted",
                "vte-terminal { text-decoration-line: underline; text-decoration-style: dotted; }",
            ),
        ];
        let css = css_map
            .iter()
            .find(|(k, _)| *k == style)
            .map(|(_, v)| *v)
            .unwrap_or(css_map[0].1);
        if let Some(provider) = self.imp().undercurl_provider.borrow().clone() {
            let _ = provider.load_from_data(css.as_bytes());
        }
    }

    fn bg_rgba(&self) -> gdk::RGBA {
        let s = settings();
        let mut bg = match self.override_theme() {
            Some(theme) => hex_to_rgba(&theme.background),
            None => hex_to_rgba(&s.get_bg_color()),
        };
        if s.get_bool("enable_transparency") {
            bg.set_alpha(s.get_f64("opacity"));
        }
        bg
    }

    fn apply_colors(&self) {
        let s = settings();
        let theme = self.override_theme();
        let fg = match theme {
            Some(theme) => hex_to_rgba(&theme.foreground),
            None => hex_to_rgba(&s.get_fg_color()),
        };
        let bg = self.bg_rgba();
        self.vte().set_colors(Some(&fg), Some(&bg), &[]);
        let cursor = match theme {
            Some(theme) => hex_to_rgba(&theme.cursor),
            None => hex_to_rgba(&s.get_str("cursor_color")),
        };
        self.vte().set_color_cursor(Some(&cursor));
    }

    fn apply_cursor_shape(&self) {
        let shape = settings().get_str("cursor_shape");
        let vte = self.vte();
        if shape == "underline" {
            vte.set_cursor_shape(CursorShape::Underline);
        } else if shape == "ibeam" {
            vte.set_cursor_shape(CursorShape::Ibeam);
        } else {
            vte.set_cursor_shape(CursorShape::Block);
        }
    }

    fn apply_palette(&self) {
        let s = settings();
        let bg = self.bg_rgba();
        if let Some(theme) = self.override_theme() {
            let fg = hex_to_rgba(&theme.foreground);
            let colors: Vec<_> = theme.ansi().iter().map(|hex| hex_to_rgba(hex)).collect();
            self.vte().set_colors(Some(&fg), Some(&bg), &colors);
            return;
        }
        let fg = hex_to_rgba(&s.get_fg_color());
        let palette = s.get_palette();
        let keys = [
            "black",
            "red",
            "green",
            "yellow",
            "blue",
            "magenta",
            "cyan",
            "white",
            "brightblack",
            "brightred",
            "brightgreen",
            "brightyellow",
            "brightblue",
            "brightmagenta",
            "brightcyan",
            "brightwhite",
        ];
        let mut colors = Vec::new();
        for key in keys {
            let hex = palette
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("#000000");
            colors.push(hex_to_rgba(hex));
        }
        self.vte().set_colors(Some(&fg), Some(&bg), &colors);
        let hl_fg = hex_to_rgba(&s.get_str("highlight_color"));
        self.vte().set_color_highlight_foreground(Some(&hl_fg));
        let hl_bg = hex_to_rgba(&s.get_str("highlight_bg_color"));
        self.vte().set_color_highlight(Some(&hl_bg));
    }

    fn apply_scrollbar_position(&self) {
        let pos = settings().get_str("scrollbar_position");
        let scroll = self.imp().scroll.borrow().clone().unwrap();
        if pos == "left" {
            scroll.set_placement(gtk::CornerType::TopRight);
        } else if pos == "disabled" {
            if let Some(vsb) = scroll.vscrollbar() {
                vsb.hide();
            }
        } else {
            scroll.set_placement(gtk::CornerType::TopLeft);
        }
        if pos != "disabled" {
            if let Some(vsb) = scroll.vscrollbar() {
                vsb.show();
            }
        }
        if let Some(marks) = self.imp().scrollbar_marks.borrow().clone() {
            if pos == "left" {
                marks.set_halign(gtk::Align::Start);
                marks.set_margin_start(OSC133_GUTTER_WIDTH);
            } else {
                marks.set_halign(gtk::Align::End);
                marks.set_margin_start(0);
            }
            if pos == "disabled" {
                marks.hide();
            } else {
                marks.set_visible(true);
            }
        }
    }

    pub fn update_font(&self) {
        self.apply_font();
    }

    pub fn update_colors(&self) {
        self.apply_colors();
        self.apply_cursor_shape();
        self.apply_palette();
    }

    pub fn set_scrollbar_visible(&self, visible: bool) {
        if let Some(vsb) = self.imp().scroll.borrow().clone().unwrap().vscrollbar() {
            vsb.set_visible(visible);
        }
    }

    // ── Launch / pty ─────────────────────────────────────────

    /// Enable/disable "hold" mode: when enabled, the terminal is kept open
    /// after its child exits instead of closing the tab (`--hold`).
    pub fn set_hold(&self, hold: bool) {
        *self.imp().hold.borrow_mut() = hold;
    }

    pub fn launch(&self, cwd: Option<&str>, command: Option<&Vec<String>>) {
        self.launch_with(cwd, command, &[]);
    }

    /// The same, with variables for this child only. A viewer's password can
    /// travel here instead of on a command line.
    pub fn launch_with(
        &self,
        cwd: Option<&str>,
        command: Option<&Vec<String>>,
        extra_env: &[(String, String)],
    ) {
        let s = settings();
        *self.imp().interactive_shell.borrow_mut() = command.is_none();
        // Shell integration (and therefore the gutter markers) only exists for
        // an interactive shell; a terminal started with an explicit command
        // keeps the full width for text.
        self.set_osc133_gutter_visible(command.is_none() && s.get_bool("osc133"));
        let mut argv: Vec<String> = if let Some(cmd) = command {
            cmd.clone()
        } else {
            let shell = s.get_str("shell_command");
            if s.get_bool("login_shell") {
                vec![shell, "-l".to_string()]
            } else {
                vec![shell]
            }
        };
        if argv.is_empty() {
            return;
        }

        let mut env: Vec<(String, String)> = std::env::vars().collect();
        if command.is_none() && s.get_bool("osc133") {
            self.write_shell_scripts_once();
            self.prepare_shell_integration(&mut argv, &mut env);
        }
        env.push(("TERM".to_string(), "xterm-256color".to_string()));
        env.push(("COLORTERM".to_string(), "truecolor".to_string()));
        // A tool running in this pane can address it without knowing the
        // session id, and can reach its GUI's control socket directly.
        env.push(("OXTERM_PANE".to_string(), self.remote_id()));
        env.push((
            "OXTERM_CONTROL".to_string(),
            crate::control::socket_path().to_string_lossy().into_owned(),
        ));
        // Read by the shell's ssh wrapper (see shell_scripts.rs), so tabs where
        // `ssh` is typed by hand share the same master sockets as saved entries.
        env.push((
            "OXTERM_SSH_SOCKET_DIR".to_string(),
            crate::headless::paths::ssh_socket_dir()
                .to_string_lossy()
                .into_owned(),
        ));
        if s.get_bool("osc133") {
            env.push(("OXTERM_SHELL_INTEGRATION".to_string(), "1".to_string()));
            let fifo_path = settings::config_dir().join(format!(
                "osc133_{}_{}.fifo",
                std::process::id(),
                self.as_ptr() as usize
            ));
            let _ = std::fs::remove_file(&fifo_path);
            unsafe {
                let cpath = std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes()).unwrap();
                libc::mkfifo(cpath.as_ptr(), 0o600);
            }
            let _ = std::fs::set_permissions(&fifo_path, std::fs::Permissions::from_mode(0o600));
            *self.imp().osc133_fifo_path.borrow_mut() = fifo_path.to_string_lossy().to_string();
            env.push((
                "OXTERM_OSC133_FIFO".to_string(),
                fifo_path.to_string_lossy().to_string(),
            ));
            // Read by the shell's ssh wrapper (see shell_scripts.rs).
            env.push((
                "OXTERM_SSH_SHARING".to_string(),
                if settings().get_bool("ssh_connection_sharing") {
                    "1"
                } else {
                    "0"
                }
                .to_string(),
            ));
            let fd = unsafe {
                let cpath = std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes()).unwrap();
                // O_RDWR keeps a writer on the FIFO for as long as we hold it,
                // so a shell that opens it per event (fish) or reopens it never
                // produces EOF/HUP and the watch stays alive until child exit.
                libc::open(
                    cpath.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            *self.imp().osc133_rfd.borrow_mut() = fd;
        }
        for (key, value) in extra_env {
            env.push((key.clone(), value.clone()));
        }

        let wd = if let Some(c) = cwd {
            if c.is_empty() {
                dirs::home_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default()
            } else {
                c.to_string()
            }
        } else {
            dirs::home_dir()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default()
        };

        match self.spawn_in_pty(&argv, &env, &wd, command.is_none()) {
            Ok(pid) => {
                *self.imp().pid.borrow_mut() = pid;
                let vte = self.vte();
                if let Some(pty) = vte.pty() {
                    *self.imp().pty_fd.borrow_mut() = pty.fd();
                }
                self.watch_osc133_fifo();
                // Reap the child ourselves instead of handing the pid to VTE.
                // VTE signals the child it watched when its terminal widget is
                // disposed, which would kill a session that a handover just
                // moved to another window.
                let weak = crate::SendWeak::new(self);
                glib::child_watch_add_local(glib::Pid(pid), move |_pid, status| {
                    if let Some(t) = weak.upgrade() {
                        t.on_child_exited(status);
                    }
                });
            }
            Err(e) => {
                self.cleanup_shell_integration();
                self.close_osc133_fifo();
                LOGGER.error(&format!("shell_spawn_failed error={}", e));
                self.vte().feed(
                    format!("\r\n\x1b[31m[Failed to start shell: {}]\x1b[0m\r\n", e).as_bytes(),
                );
            }
        }
    }

    fn watch_osc133_fifo(&self) {
        let fd = *self.imp().osc133_rfd.borrow();
        if fd < 0 || self.imp().osc133_source_id.borrow().is_some() {
            return;
        }
        let weak = crate::SendWeak::new(self);
        let source = glib::source::unix_fd_add_local(
            fd,
            glib::IOCondition::IN | glib::IOCondition::HUP | glib::IOCondition::ERR,
            move |_fd, condition| {
                let Some(t) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let keep_source = t.on_osc133_pipe_data()
                    && !(condition.contains(glib::IOCondition::HUP)
                        && !condition.contains(glib::IOCondition::IN));
                if !keep_source {
                    // Returning Break removes the source in GLib. Clear the
                    // handle without calling SourceId::remove(), which would
                    // panic because the source is already gone.
                    t.imp().osc133_source_id.borrow_mut().take();
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            },
        );
        *self.imp().osc133_source_id.borrow_mut() = Some(source);
    }

    fn prepare_shell_integration(&self, argv: &mut Vec<String>, env: &mut Vec<(String, String)>) {
        let Some(shell) = argv
            .first()
            .and_then(|path| std::path::Path::new(path).file_name())
            .and_then(|name| name.to_str())
        else {
            return;
        };
        let dir = settings::config_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let id = format!("{}-{}", std::process::id(), self.as_ptr() as usize);
        let osc_path = dir.join("osc133.sh");

        if shell == "bash" {
            let path = dir.join(format!("session-{}.bashrc", id));
            let login = argv.iter().any(|arg| arg == "-l" || arg == "--login");
            let startup = if login {
                "[ -r /etc/profile ] && . /etc/profile\nif [ -r \"$HOME/.bash_profile\" ]; then . \"$HOME/.bash_profile\"; elif [ -r \"$HOME/.bash_login\" ]; then . \"$HOME/.bash_login\"; elif [ -r \"$HOME/.profile\" ]; then . \"$HOME/.profile\"; fi\n[ -r \"$OXTERM_OSC133_SCRIPT\" ] && . \"$OXTERM_OSC133_SCRIPT\"\n".to_string()
            } else {
                "[ -r \"$HOME/.bashrc\" ] && . \"$HOME/.bashrc\"\n[ -r \"$OXTERM_OSC133_SCRIPT\" ] && . \"$OXTERM_OSC133_SCRIPT\"\n"
                    .to_string()
            };
            if std::fs::write(&path, startup).is_err() {
                return;
            }
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            let original = std::mem::take(argv);
            argv.push(original[0].clone());
            for arg in &original[1..] {
                if arg != "-l" && arg != "--login" {
                    argv.push(arg.clone());
                }
            }
            argv.push("--rcfile".to_string());
            argv.push(path.to_string_lossy().to_string());
            argv.push("-i".to_string());
            env.push((
                "OXTERM_OSC133_SCRIPT".to_string(),
                osc_path.to_string_lossy().to_string(),
            ));
            *self.imp().shell_integration_path.borrow_mut() = Some(path);
        } else if shell == "zsh" {
            let path = dir.join(format!("session-{}-zsh", id));
            if std::fs::create_dir_all(&path).is_err() {
                return;
            }
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700));
            let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("/"));
            let original_zdotdir = std::env::var_os("ZDOTDIR")
                .map(std::path::PathBuf::from)
                .unwrap_or(home);
            for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
                let original = original_zdotdir.join(name);
                let original = shell_quote(&original);
                let mut startup =
                    format!("if [[ -r {} ]]; then source {}; fi\n", original, original);
                if name == ".zshrc" {
                    startup.push_str(
                        "[[ -r \"$OXTERM_OSC133_SCRIPT\" ]] && source \"$OXTERM_OSC133_SCRIPT\"\n",
                    );
                }
                let _ = std::fs::write(path.join(name), startup);
                let _ = std::fs::set_permissions(
                    path.join(name),
                    std::fs::Permissions::from_mode(0o600),
                );
            }
            env.push(("ZDOTDIR".to_string(), path.to_string_lossy().to_string()));
            env.push((
                "OXTERM_OSC133_SCRIPT".to_string(),
                osc_path.to_string_lossy().to_string(),
            ));
            *self.imp().shell_integration_path.borrow_mut() = Some(path);
        } else if shell == "fish" {
            let path = dir.join(format!("session-{}-fish", id));
            let fish_path = dir.join("osc133.fish");
            let startup = format!("source {}\n", shell_quote(&fish_path));
            if std::fs::write(&path, startup).is_err() {
                return;
            }
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            argv.push("--init-command".to_string());
            argv.push(format!("source {}", shell_quote(&path)));
            env.push((
                "OXTERM_OSC133_SCRIPT".to_string(),
                fish_path.to_string_lossy().to_string(),
            ));
            *self.imp().shell_integration_path.borrow_mut() = Some(path);
        }
    }

    fn cleanup_shell_integration(&self) {
        let Some(path) = self.imp().shell_integration_path.borrow_mut().take() else {
            return;
        };
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Path of the FIFO the shell integration writes to, when this terminal
    /// still owns one.
    pub fn osc133_fifo(&self) -> Option<String> {
        let fifo = self.imp().osc133_fifo_path.borrow().clone();
        (!fifo.is_empty()).then_some(fifo)
    }

    /// Release this terminal so another Oxterm window can adopt its session.
    ///
    /// Turns off the local view so the broker keeps the shell alive, and stops
    /// reading the OSC 133 FIFO without closing it. The destination already
    /// holds the same FIFO open, so the shell never writes with no reader and
    /// does not die of SIGPIPE at its next prompt.
    pub fn prepare_handover(&self) {
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.local_off();
        }
        if let Some(source) = self.imp().osc133_source_id.borrow_mut().take() {
            source.remove();
        }
        self.imp().handed_over.set(true);
    }

    /// Leave this session running under its broker when the window closes.
    ///
    /// The broker takes over reading the shell integration FIFO, because the
    /// GUI is about to disappear and the shell would otherwise die of SIGPIPE
    /// at its next prompt. Switching the local view off also tells `terminate`
    /// to preserve the broker instead of killing the shell.
    pub fn keep_in_background(&self) {
        if self.imp().adopted.get() {
            // A relay tab is only a client; its session belongs to the broker.
            return;
        }
        let fifo = self.osc133_fifo();
        let handle = self.imp().remote_handle.borrow();
        let Some(handle) = handle.as_ref() else {
            return;
        };
        if let Some(path) = fifo {
            handle.drain_fifo(&path);
        }
        handle.local_off();
        self.imp().background_kept.set(true);
    }

    /// Open the OSC 133 FIFO of another window's session for reading, before
    /// asking it to hand over. Holding the fd on this side is what keeps the
    /// shell alive while the source closes its own reader.
    pub fn open_osc133_fifo(path: &str) -> Option<RawFd> {
        let cpath = std::ffi::CString::new(path).ok()?;
        let fd = unsafe {
            // O_RDWR keeps a writer on the FIFO too, so writes that land
            // between the handover steps do not see EPIPE.
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        (fd >= 0).then_some(fd)
    }

    /// Take over an fd from [`open_osc133_fifo`] for a session that was just
    /// moved from another Oxterm window.
    pub fn adopt_osc133_fifo(&self, path: &str, fd: RawFd) {
        if fd < 0 {
            return;
        }
        // Drop whatever this tab opened for itself first: removing the old
        // source is what lets `watch_osc133_fifo` below install a watch on
        // the adopted fd (it early-returns while a source exists, and such a
        // source still points at the old fd), and the old fd/FIFO must not
        // leak. Preserve the old path only in the handover/background cases
        // where someone else still reads it, like `close_osc133_fifo`.
        if let Some(source) = self.imp().osc133_source_id.borrow_mut().take() {
            source.remove();
        }
        let old_fd = *self.imp().osc133_rfd.borrow();
        if old_fd >= 0 && old_fd != fd {
            unsafe { libc::close(old_fd) };
        }
        let old_path = self.imp().osc133_fifo_path.borrow().clone();
        if !old_path.is_empty()
            && old_path != path
            && !self.imp().handed_over.get()
            && !self.imp().background_kept.get()
        {
            let _ = std::fs::remove_file(&old_path);
        }
        *self.imp().osc133_rfd.borrow_mut() = fd;
        *self.imp().osc133_fifo_path.borrow_mut() = path.to_string();
        // The adopted tab is a relay, but from the chrome's point of view it is
        // a shell with integration: keep the gutter and record history.
        self.imp().adopted.set(true);
        // The FIFO must be read even when the setting is off, or the shell
        // blocks on a full pipe; only the chrome respects the setting.
        let integrated = settings().get_bool("osc133");
        *self.imp().interactive_shell.borrow_mut() = integrated;
        *self.imp().osc133_integration_active.borrow_mut() = integrated;
        self.set_osc133_gutter_visible(integrated);
        self.watch_osc133_fifo();
    }

    fn close_osc133_fifo(&self) {
        if let Some(source) = self.imp().osc133_source_id.borrow_mut().take() {
            source.remove();
        }
        if *self.imp().osc133_rfd.borrow() >= 0 {
            unsafe { libc::close(*self.imp().osc133_rfd.borrow()) };
            *self.imp().osc133_rfd.borrow_mut() = -1;
        }
        let fifo = self.imp().osc133_fifo_path.borrow().clone();
        if !fifo.is_empty() {
            if self.imp().handed_over.get() {
                // Another window now reads this FIFO; deleting it would silent
                // the shell integration of the moved tab.
                LOGGER.warning("osc133_fifo_preserved_for_handover");
            } else if self.imp().background_kept.get() {
                // The broker drains it while the session has no window, so a
                // later attach can take it over instead of finding a dead
                // shell.
                LOGGER.warning("osc133_fifo_preserved_for_background_session");
            } else {
                let _ = std::fs::remove_file(&fifo);
            }
            *self.imp().osc133_fifo_path.borrow_mut() = String::new();
        }
    }

    fn spawn_in_pty(
        &self,
        argv: &[String],
        env: &[(String, String)],
        cwd: &str,
        interactive_shell: bool,
    ) -> Result<i32, String> {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let vte = self.vte();
        let child_pty = vte
            .pty_new_sync(PtyFlags::DEFAULT, None::<&gio::Cancellable>)
            .map_err(|e| e.to_string())?;
        let child_master = child_pty.fd();
        let child_slave = open_pty_slave(child_master)?;
        // Not fatal: the shell works either way, only Ctrl+S differs.
        if let Err(error) = crate::headless::flow_control::set_flow_control(
            child_slave,
            settings().get_bool("flow_control"),
        ) {
            LOGGER.warning(&format!("flow_control_failed error={}", error));
        }
        let gui_pty = match vte.pty_new_sync(PtyFlags::DEFAULT, None::<&gio::Cancellable>) {
            Ok(pty) => pty,
            Err(error) => {
                unsafe { libc::close(child_slave) };
                return Err(error.to_string());
            }
        };
        let gui_slave = match open_pty_slave(gui_pty.fd()) {
            Ok(fd) => fd,
            Err(error) => {
                unsafe { libc::close(child_slave) };
                return Err(error);
            }
        };
        if let Err(error) = set_gui_slave_raw(gui_slave) {
            unsafe { libc::close(child_slave) };
            return Err(error);
        }

        // VTE owns the GUI master. The broker owns the GUI slave and child
        // master, so closing the widget does not close the shell session.
        vte.set_pty(Some(&gui_pty));

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.current_dir(cwd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child_master_for_child = child_master;
        let gui_slave_for_child = gui_slave;
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                libc::ioctl(child_slave, libc::TIOCSCTTY as libc::c_ulong, 0);
                libc::dup2(child_slave, 0);
                libc::dup2(child_slave, 1);
                libc::dup2(child_slave, 2);
                if child_slave > 2 {
                    libc::close(child_slave);
                }
                libc::close(child_master_for_child);
                libc::close(gui_slave_for_child);
                Ok(())
            });
        }
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                unsafe {
                    libc::close(child_slave);
                    libc::close(gui_slave);
                }
                // Do not reset the PTY to NULL: libvte 0.84 dereferences the
                // null PTY here. Leaving the GUI PTY attached is harmless
                // because this terminal has no child and is about to show the
                // spawn error.
                return Err(error.to_string());
            }
        };
        unsafe { libc::close(child_slave) };
        let child_pid = child.id() as i32;
        let broker = match crate::remote::spawn_broker(
            &self.imp().remote_id.borrow(),
            child_master,
            gui_slave,
            child_pid,
            "Terminal",
            cwd,
            interactive_shell,
        ) {
            Ok(broker) => broker,
            Err(error) => {
                unsafe {
                    libc::killpg(child_pid, libc::SIGTERM);
                    libc::close(gui_slave);
                }
                // See the comment above: set_pty(NULL) crashes libvte 0.84.
                return Err(error);
            }
        };
        unsafe { libc::close(gui_slave) };
        *self.imp().remote_handle.borrow_mut() = Some(broker);
        self.imp().echo_cache.set(None);
        Ok(child_pid)
    }

    fn write_shell_scripts_once(&self) {
        // The scripts are identical for every tab and only depend on the
        // config directory, so write them once per process instead of once
        // per new terminal/restored tab.
        static WRITTEN: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if WRITTEN.get().is_some() {
            return;
        }
        self.write_osc133_script();
        self.write_osc133_fish_script();
        let _ = WRITTEN.set(());
    }

    fn write_osc133_script(&self) {
        let dir = settings::config_dir();
        let path = dir.join("osc133.sh");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            LOGGER.error(&format!("osc133_dir_failed error={}", e));
            return;
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        if let Err(e) = std::fs::write(&path, OSC133_SCRIPT) {
            LOGGER.error(&format!("osc133_write_failed error={}", e));
            return;
        }
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            LOGGER.error(&format!("osc133_permissions_failed error={}", e));
        }
    }

    fn write_osc133_fish_script(&self) {
        let dir = settings::config_dir();
        let path = dir.join("osc133.fish");
        if let Err(e) = std::fs::write(&path, OSC133_FISH_SCRIPT) {
            LOGGER.error(&format!("osc133_fish_write_failed error={}", e));
            return;
        }
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    pub fn terminate(&self) {
        self.cleanup_shell_integration();
        // A session whose local view is off was detached with `Ctrl+B`, `d`
        // or taken over elsewhere with `-M`, or kept with "Keep Running". Its
        // broker owns the shell now, so hand it the OSC 133 FIFO before this
        // reader disappears. (A handover already has another window reading.)
        let detached = self
            .imp()
            .remote_handle
            .borrow()
            .as_ref()
            .is_some_and(|handle| !handle.local_is_on());
        if detached && !self.imp().handed_over.get() && !self.imp().adopted.get() {
            self.keep_in_background();
        }
        self.close_osc133_fifo();
        if let Some(handler) = self.imp().settings_handler.borrow_mut().take() {
            settings().disconnect_changed(handler);
        }
        self.imp().remote_pty.borrow_mut().take();
        if let Some(handle) = self.imp().remote_handle.borrow_mut().take() {
            // A session whose local view is off was detached with `Ctrl+B`, `d`
            // or taken over elsewhere with `oxterm -M`. Its broker owns the
            // shell now, so closing this window must leave it running instead
            // of killing a session that is still in use in another terminal.
            // A handover is the same thing without the broker round trip, so it
            // does not depend on the query below succeeding. An adopted tab has
            // no other viewer, so closing it ends the session like any tab;
            // leaving it behind would strand it without a reader for its
            // OSC 133 FIFO.
            let preserve = self.imp().handed_over.get()
                || (!self.imp().adopted.get() && !handle.local_is_on());
            if preserve {
                LOGGER.warning("terminal_close_preserves_detached_session");
            } else {
                handle.kill();
            }
        } else {
            let pid = *self.imp().pid.borrow();
            if pid > 0 {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
        }
    }

    pub fn set_remote_info(&self, title: &str, cwd: &str) {
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.update_info("", title, cwd);
        }
    }

    pub fn set_remote_name(&self, name: &str) {
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.set_name(name);
        }
    }

    fn set_remote_command(&self, command: &str, running: bool) {
        let command = command.trim();
        if command.is_empty() || self.is_oxterm_command(command) {
            return;
        }
        *self.imp().remote_command.borrow_mut() = command.to_string();
        *self.imp().remote_command_running.borrow_mut() = running;
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.update_command(command, running);
        }
    }

    fn set_remote_command_state(&self, running: bool) {
        let command = self.imp().remote_command.borrow().clone();
        if !command.is_empty() {
            *self.imp().remote_command_running.borrow_mut() = running;
            if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
                handle.update_command(&command, running);
            }
        }
    }

    /// Record a command typed at Return after a short grace period, unless
    /// shell integration reports it first through an OSC 133 `C` event.
    ///
    /// `osc133_integration_active` only means *some* event arrived; the `A`/`D`
    /// markers keep it true even when the shell's preexec hook has stopped
    /// emitting `C`. Without this deferred fallback that state silently
    /// suppressed history for every subsequent command.
    fn queue_history_fallback(&self, command: String, cwd: String) {
        if command.is_empty() {
            return;
        }
        *self.imp().osc133_pending_history.borrow_mut() = Some((command, cwd));
        let generation = self.imp().osc133_history_generation.get().wrapping_add(1);
        self.imp().osc133_history_generation.set(generation);
        let weak = self.downgrade();
        glib::timeout_add_local_once(Duration::from_millis(400), move || {
            let Some(term) = weak.upgrade() else {
                return;
            };
            if term.imp().osc133_history_generation.get() != generation {
                return;
            }
            let pending = term.imp().osc133_pending_history.borrow_mut().take();
            if let Some((command, cwd)) = pending {
                history().add_async(&command, &cwd, -1);
            }
        });
    }

    /// An OSC 133 `C` event owns this command: cancel the deferred fallback so
    /// the entry is recorded once, with its real exit code and duration.
    fn cancel_history_fallback(&self) {
        *self.imp().osc133_pending_history.borrow_mut() = None;
        self.imp()
            .osc133_history_generation
            .set(self.imp().osc133_history_generation.get().wrapping_add(1));
    }

    pub fn connection_id(&self) -> Option<String> {
        self.imp().connection_id.borrow().clone()
    }

    /// The saved connection's display name, which can say what the address does
    /// not: `db-prod-1` may well be `10.0.0.1`.
    pub fn connection_name(&self) -> Option<String> {
        self.imp().connection_name.borrow().clone()
    }

    pub fn set_connection(&self, id: Option<String>, name: Option<String>) {
        *self.imp().connection_id.borrow_mut() = id;
        *self.imp().connection_name.borrow_mut() = name;
    }

    pub fn color_override(&self) -> Option<String> {
        self.imp().color_override.borrow().clone()
    }

    /// Use `scheme` for this terminal only. The override survives a change of the
    /// global theme because `apply_settings` goes through the same lookups.
    pub fn set_color_override(&self, scheme: Option<String>) {
        let scheme = scheme.filter(|name| !name.is_empty());
        let changed = *self.imp().color_override.borrow() != scheme;
        *self.imp().color_override.borrow_mut() = scheme;
        if changed {
            self.apply_colors();
            self.apply_palette();
        }
    }

    /// Font, scrollback and encoding for this terminal alone.
    pub fn set_session_overrides(
        &self,
        font: Option<String>,
        scrollback: Option<i64>,
        encoding: Option<String>,
    ) {
        let font = font.filter(|value| !value.is_empty());
        let encoding = encoding.filter(|value| !value.is_empty());
        if font.is_none() && scrollback.is_none() && encoding.is_none() {
            return;
        }
        *self.imp().font_override.borrow_mut() = font;
        self.imp().scrollback_override.set(scrollback);
        *self.imp().encoding_override.borrow_mut() = encoding;
        self.apply_settings();
    }

    pub fn connection_macros(&self) -> Vec<crate::headless::connections::Macro> {
        self.imp().connection_macros.borrow().clone()
    }

    pub fn set_connection_macros(&self, macros: Vec<crate::headless::connections::Macro>) {
        *self.imp().connection_macros.borrow_mut() = macros;
    }

    pub fn enable_reconnect(&self, delay: u32, attempts: u32) {
        *self.imp().reconnect.borrow_mut() = Some((delay, attempts, Instant::now()));
    }

    /// The attempts made so far, for the tab that replaces this one.
    pub fn reconnect_attempts(&self) -> u32 {
        self.imp()
            .reconnect
            .borrow()
            .map_or(0, |(_, attempts, _)| attempts)
    }

    /// Append this session's output to a new file in `dir`.
    pub fn start_session_log(&self, dir: &str, name: &str) -> Result<std::path::PathBuf, String> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = match dir.strip_prefix("~/") {
            Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
            None => std::path::PathBuf::from(dir),
        };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|error| format!("cannot create {}: {}", dir.display(), error))?;
        let safe: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let stamp: String = crate::logging::utc_iso_now()
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(14)
            .collect();
        let path = dir.join(format!("{}-{}.log", safe, stamp));
        match self.imp().remote_handle.borrow().as_ref() {
            Some(handle) => handle.start_log(&path)?,
            None => return Err("this terminal has no broker to log through".to_string()),
        }
        Ok(path)
    }

    /// Type commands when patterns appear (see `headless::expect`).
    pub fn set_expect_rules(&self, rules: &[crate::headless::connections::ExpectRule]) {
        use crate::headless::expect::Watcher;
        if rules.is_empty() {
            return;
        }
        /// Half-second looks: one minute.
        const EXPECT_RECHECKS: u32 = 120;
        let watcher = std::rc::Rc::new(RefCell::new(Watcher::new(rules)));
        let recheck = watcher.clone();
        let pending = std::rc::Rc::new(Cell::new(false));
        let weak = Rc::new(crate::SendWeak::new(self));
        let handler = self.vte().connect_contents_changed(move |_| {
            // Output arrives in bursts: look once it settles, not on every chunk.
            if pending.replace(true) {
                return;
            }
            let pending = pending.clone();
            let watcher = watcher.clone();
            let weak = weak.clone();
            glib::timeout_add_local_once(Duration::from_millis(80), move || {
                pending.set(false);
                if let Some(term) = weak.upgrade() {
                    term.check_expect(&watcher);
                }
            });
        });
        // Disconnect the previous handler before replacing it, or replaced
        // rules would keep firing alongside the new ones.
        if let Some(old) = self.imp().expect_handler.borrow_mut().replace(handler) {
            self.vte().disconnect(old);
        }
        // Output can arrive before the signal is connected, and a signal can be
        // coalesced away with nothing following it: a prompt then waits forever.
        // Look a few more times while a login is likely to be in progress.
        let weak = crate::SendWeak::new(self);
        let mut ticks = 0;
        glib::timeout_add_local(Duration::from_millis(500), move || {
            ticks += 1;
            let Some(term) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if ticks > EXPECT_RECHECKS || term.imp().expect_handler.borrow().is_none() {
                return glib::ControlFlow::Break;
            }
            term.check_expect(&recheck);
            glib::ControlFlow::Continue
        });
    }

    fn check_expect(&self, watcher: &RefCell<crate::headless::expect::Watcher>) {
        let vte = self.vte();
        if !vte.is_input_enabled() {
            return;
        }
        let (column, row) = vte.cursor_position();
        let tail = text::range(&vte, (row - 20).max(0), 0, row, column).unwrap_or_default();
        let sends = watcher.borrow_mut().check(&tail);
        for send in sends {
            let weak = crate::SendWeak::new(self);
            glib::timeout_add_local_once(Duration::from_millis(send.delay_ms), move || {
                if let Some(term) = weak.upgrade() {
                    term.control_send(&send.command, true);
                }
            });
        }
        if watcher.borrow().finished() {
            if let Some(handler) = self.imp().expect_handler.borrow_mut().take() {
                vte.disconnect(handler);
            }
        }
    }

    /// Publish one event on the process-wide bus. Only the GUI thread calls
    /// this; the bus itself is thread-safe and never blocks on a subscriber.
    pub(crate) fn publish_event(&self, name: &str, extra: serde_json::Value) {
        // Nobody listening: skip the map edits and the timestamp entirely.
        // `extra` was still built by the caller, so hot
        // callers (selection changes) gate on `subscriber_count()` too.
        if crate::headless::events::bus().subscriber_count() == 0 {
            return;
        }
        let mut event = match extra {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        event.insert("event".into(), serde_json::Value::String(name.to_string()));
        let pane = self.remote_id();
        if !pane.is_empty() {
            event.insert("pane".into(), serde_json::Value::String(pane));
        }
        event.insert(
            "time".into(),
            serde_json::Value::String(crate::logging::utc_iso_now()),
        );
        crate::headless::events::bus().publish(&serde_json::Value::Object(event));
    }

    fn check_triggers(&self) {
        use crate::headless::triggers::Context;
        let triggers = active_triggers();
        let want_output = crate::headless::events::bus().wants_output();
        let vte = self.vte();
        let (column, row) = vte.cursor_position();
        if triggers.is_empty() && !want_output {
            // Keep the marker current even while nobody is listening, so a
            // subscriber that connects later does not ask for the whole
            // scrollback.
            self.imp().trigger_row.set(row);
            return;
        }
        let last_row = self.imp().trigger_row.get();
        // The first look rewinds a little to catch output that arrived before
        // the first `contents_changed`. Later looks start where the previous
        // one ended, and a cursor that moved backwards (clear, reset, trimmed
        // scrollback) restarts from the current line. A long burst is capped so
        // one delayed look cannot scan the entire scrollback.
        const MAX_BURST_LOOKBACK: i64 = 2000;
        let start = if last_row < 0 {
            (row - 200).max(0)
        } else if row < last_row {
            self.imp().output_row.set(row - 1);
            row
        } else {
            last_row.max(row - MAX_BURST_LOOKBACK)
        };
        let Some(text) = text::range(&vte, start, 0, row, column) else {
            return;
        };
        let in_command_output = self.command_running();
        let profile = settings().get_str("active_profile");
        let profile = profile.trim();
        for (offset, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let line_row = start + offset as i64;
            if want_output && line_row > self.imp().output_row.get() {
                self.publish_event("output_line", json!({"line": line, "row": line_row}));
                self.imp().output_row.set(line_row);
            }
            if triggers.is_empty() {
                continue;
            }
            let hits = triggers.evaluate(
                line,
                Context {
                    profile: if profile.is_empty() {
                        None
                    } else {
                        Some(profile)
                    },
                    in_command_output,
                },
            );
            for hit in hits {
                if self
                    .imp()
                    .trigger_disabled
                    .borrow()
                    .contains(hit.id.as_str())
                {
                    continue;
                }
                let key = (line_row, hit.id.clone());
                if self.imp().trigger_fired.borrow().contains(&key) {
                    continue;
                }
                self.imp().trigger_fired.borrow_mut().insert(key);
                if hit.once {
                    self.imp().trigger_disabled.borrow_mut().insert(hit.id);
                }
                self.apply_trigger_effects(&hit.effects);
            }
        }
        self.imp().trigger_row.set(row);
        // Keep the dedupe table small on a long-running session.
        let cutoff = row - 200;
        self.imp()
            .trigger_fired
            .borrow_mut()
            .retain(|(fired_row, _)| *fired_row >= cutoff);
    }

    fn apply_trigger_effects(&self, effects: &[crate::headless::triggers::Effect]) {
        use crate::headless::triggers::Effect;
        static HIGHLIGHT_WARNED: std::sync::Once = std::sync::Once::new();
        static HYPERLINK_WARNED: std::sync::Once = std::sync::Once::new();
        for effect in effects {
            match effect {
                Effect::Notify { title, body } => {
                    send_desktop_notification(title, body);
                }
                Effect::Capture { label, .. } => {
                    self.imp().captured_lines.borrow_mut().push(label.clone());
                }
                Effect::SetTabColor { color } => {
                    self.set_tab_color_override(Some(color.clone()));
                }
                Effect::SetTabTitle { title } => {
                    let term = self.clone();
                    let title = title.clone();
                    self.call_window(move |win| win.pin_tab_title_signal(&term, &title));
                }
                Effect::MarkFailure => {
                    let term = self.clone();
                    self.call_window(move |win| win.set_tab_failure_signal(&term, true));
                }
                Effect::HighlightLine { .. } | Effect::HighlightText { .. } => {
                    HIGHLIGHT_WARNED.call_once(|| {
                        LOGGER.warning(
                            "trigger_highlight_unsupported: VTE 0.70 cannot restyle printed text",
                        );
                    });
                }
                Effect::Hyperlink { url } => {
                    // The match is already visible; opening it automatically
                    // would be surprising and unsafe. Keep the rule parsed for
                    // a later release that can register a VTE match.
                    HYPERLINK_WARNED.call_once(|| {
                        LOGGER.info(&format!("trigger_hyperlink_ignored url={}", url));
                    });
                }
            }
        }
    }

    /// Lines collected by `capture` trigger actions, newest last.
    pub fn captured_text(&self, clear: bool) -> String {
        let mut lines = self.imp().captured_lines.borrow_mut();
        let mut text = lines.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        if clear {
            lines.clear();
        }
        text
    }

    pub fn tab_color_override(&self) -> Option<String> {
        self.imp().tab_color_override.borrow().clone()
    }

    pub fn set_tab_color_override(&self, color: Option<String>) {
        let changed = *self.imp().tab_color_override.borrow() != color;
        *self.imp().tab_color_override.borrow_mut() = color;
        if changed {
            self.call_window(|win| win.refresh_tab_color_signal(self));
        }
    }

    fn override_theme(&self) -> Option<&'static crate::headless::themes::Theme> {
        let name = self.imp().color_override.borrow();
        crate::headless::themes::get(name.as_ref()?)
    }

    pub fn remote_id(&self) -> String {
        self.imp().remote_id.borrow().clone()
    }

    /// The broker session shown by a relay tab, when it adopted one.
    pub fn attached_session(&self) -> Option<String> {
        self.imp().attached_session.borrow().clone()
    }

    pub fn set_attached_session(&self, id: Option<&str>) {
        *self.imp().attached_session.borrow_mut() =
            id.filter(|id| !id.is_empty()).map(str::to_string);
    }

    pub fn remote_command(&self) -> String {
        self.imp().remote_command.borrow().clone()
    }

    pub fn remote_command_status(&self) -> &'static str {
        if self.imp().remote_command.borrow().is_empty() {
            "-"
        } else if *self.imp().remote_command_running.borrow() {
            "running"
        } else {
            "last"
        }
    }

    pub fn remote_status(&self) -> &'static str {
        if self.imp().remote_pty.borrow().is_some() {
            "detached"
        } else if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            // A terminal moved away with `oxterm --move` keeps its PTY in this
            // VTE but has local forwarding turned off in the broker, so the
            // tab shows no output until it is reattached.
            if handle.local_is_on() {
                "local"
            } else {
                "detached"
            }
        } else {
            "local"
        }
    }

    pub fn has_active_process(&self) -> bool {
        let pid = *self.imp().pid.borrow();
        if pid <= 0 {
            return false;
        }
        if *self.imp().osc133_integration_active.borrow()
            && *self.imp().remote_command_running.borrow()
            && self
                .imp()
                .osc133_command_started_at
                .borrow()
                .is_some_and(|started| started.elapsed() < Duration::from_secs(5))
        {
            return true;
        }
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            return handle.foreground_process_active();
        }

        let fd = *self.imp().pty_fd.borrow();
        if fd < 0 || !*self.imp().interactive_shell.borrow() {
            return true;
        }
        let foreground = unsafe { libc::tcgetpgrp(fd) };
        let shell_group = unsafe { libc::getpgid(pid) };
        if foreground <= 0 || shell_group <= 0 {
            return true;
        }
        foreground != shell_group
    }

    pub fn reattach_local(&self) {
        if let Some(pty) = self.imp().remote_pty.borrow_mut().take() {
            self.vte().set_pty(Some(&pty));
        }
        // A terminal moved away by `oxterm --move` keeps its PTY attached to
        // this VTE; re-enabling local forwarding brings its output back.
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.local_on();
        }
        self.vte().grab_focus();
    }

    pub(crate) fn detach_local_terminal(&self) {
        if self.imp().remote_pty.borrow().is_some() {
            return;
        }
        let vte = self.vte();
        let Some(pty) = vte.pty() else {
            return;
        };
        // libvte 0.84 crashes when the terminal's PTY is set to NULL, which is
        // what "detaching" the local view used to do. Park an idle PTY in the
        // widget instead and keep the real one for the broker/reattach.
        let idle = match vte.pty_new_sync(PtyFlags::DEFAULT, None::<&gio::Cancellable>) {
            Ok(pty) => pty,
            Err(error) => {
                LOGGER.error(&format!("remote_pty_replace_failed error={}", error));
                return;
            }
        };
        vte.set_pty(Some(&idle));
        *self.imp().remote_pty.borrow_mut() = Some(pty);
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.local_off();
        }
    }

    fn foreground_process_is_ssh(&self) -> bool {
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            return handle.foreground_is_ssh();
        }
        let fd = *self.imp().pty_fd.borrow();
        if fd < 0 {
            return false;
        }
        let foreground = unsafe { libc::tcgetpgrp(fd) };
        if foreground <= 0 {
            return false;
        }
        std::fs::read_to_string(format!("/proc/{foreground}/comm"))
            .map(|name| is_remote_client(name.trim()))
            .unwrap_or(false)
    }

    /// Whether the pane's foreground process is tmux or screen. The tmux-style
    /// prefix belongs to the multiplexer in that case, not to Oxterm.
    fn foreground_process_is_multiplexer(&self) -> bool {
        // A multiplexer running on a remote host is hidden behind ssh, so only
        // the local case can be detected here.
        if self.imp().remote_handle.borrow().is_some() {
            return false;
        }
        let fd = *self.imp().pty_fd.borrow();
        if fd < 0 {
            return false;
        }
        let foreground = unsafe { libc::tcgetpgrp(fd) };
        if foreground <= 0 {
            return false;
        }
        std::fs::read_to_string(format!("/proc/{foreground}/comm"))
            .map(|name| is_multiplexer_client(name.trim()))
            .unwrap_or(false)
    }

    pub fn kill(&self, sig: i32) {
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            handle.signal(sig);
        } else {
            let pid = *self.imp().pid.borrow();
            if pid > 0 {
                unsafe { libc::kill(pid, sig) };
            }
        }
    }

    pub fn set_encoding(&self, encoding: &str) {
        let _ = self.vte().set_encoding(Some(encoding));
    }

    pub fn copy(&self) {
        self.vte().copy_clipboard_format(Format::Text);
    }

    pub fn paste(&self) {
        // Request the text asynchronously (no nested main loop) and paste
        // exactly the text that was checked, so the clipboard owner cannot
        // swap in different content after the multi-line warning.
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        let weak = self.downgrade();
        clipboard.request_text(move |_, text| {
            let (Some(t), Some(text)) = (weak.upgrade(), text) else {
                return;
            };
            t.paste_checked_text(text);
        });
    }

    fn paste_checked_text(&self, text: &str) {
        if (text.contains('\n') || text.contains('\r'))
            && settings().get_bool("show_unsafe_paste_dialog")
        {
            let parent = self
                .toplevel()
                .and_then(|w| w.downcast::<gtk::Window>().ok());
            let dialog = gtk::MessageDialog::new(
                parent.as_ref(),
                gtk::DialogFlags::MODAL,
                gtk::MessageType::Warning,
                gtk::ButtonsType::YesNo,
                "The clipboard contains multiple lines.\nPasting could run commands unintentionally.\n\nPaste anyway?",
            );
            let resp = dialog.run();
            dialog.close();
            if resp != gtk::ResponseType::Yes {
                return;
            }
        }
        self.shadow_paste(text);
        self.vte().paste_text(text);
    }

    pub fn paste_selection(&self) {
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_PRIMARY);
        let weak = self.downgrade();
        clipboard.request_text(move |_, text| {
            let (Some(t), Some(text)) = (weak.upgrade(), text) else {
                return;
            };
            t.shadow_paste(text);
            t.vte().paste_text(text);
        });
    }

    pub fn select_all(&self) {
        self.vte().select_all();
    }

    pub fn reset(&self, clear: bool) {
        self.vte().reset(true, clear);
    }

    pub fn set_read_only(&self, ro: bool) {
        self.vte().set_input_enabled(!ro);
    }

    pub fn get_cwd(&self) -> String {
        let pid = *self.imp().pid.borrow();
        if pid > 0 {
            if let Ok(target) = std::fs::read_link(format!("/proc/{}/cwd", pid)) {
                return target.to_string_lossy().to_string();
            }
        }
        dirs::home_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// Directory the shell reports through OSC 7, for display only.
    ///
    /// A program can set this at any time, so it is never used to record
    /// history, to name a note or to choose where a tab starts. Those use
    /// `get_cwd()`, which reads `/proc` and cannot be steered through output.
    pub fn reported_cwd(&self) -> Option<String> {
        // Read the property directly: this is also called while a tab is being
        // built, before `vte()` can be unwrapped.
        self.imp()
            .vte
            .borrow()
            .as_ref()?
            .current_directory_uri()
            .and_then(|uri| crate::headless::file_uri::display_path(&uri))
    }

    /// Directory to show for this terminal: what the shell reports, falling
    /// back to the process working directory when it reports nothing.
    pub fn display_cwd(&self) -> String {
        self.reported_cwd().unwrap_or_else(|| self.get_cwd())
    }

    /// The reported directory when it disagrees with the process directory.
    /// That is the interesting case: an SSH tab or a shell that moved itself,
    /// where `/proc` shows the local `ssh` client instead of the remote path.
    pub fn cwd_badge(&self) -> Option<String> {
        let reported = self.reported_cwd()?;
        if reported == self.get_cwd() {
            None
        } else {
            Some(reported)
        }
    }

    fn refresh_cwd_display(&self) {
        self.call_window(|win| win.refresh_cwd_display(self));
    }

    /// Text of the last command reported through OSC 133, if any.
    pub fn last_command(&self) -> String {
        self.imp().remote_command.borrow().clone()
    }

    /// Exit status of the last command reported through OSC 133.
    ///
    /// `None` means the shell reported a command end without a status, which
    /// is not the same as success and must not be reported as zero.
    pub fn last_exit_code(&self) -> Option<i64> {
        *self.imp().osc133_last_exit.borrow()
    }

    /// ssh arguments (without the program name) of the remote session running
    /// under this terminal, when it is an ssh client. The agent pane uses them
    /// to start the agent on the same host instead of on the local machine.
    pub fn remote_session_args(&self) -> Option<Vec<String>> {
        self.get_ssh_target()
    }

    /// What the agent needs to diagnose the last command: the command line, the
    /// directory, the exit status and the recent output.
    ///
    /// Everything here comes from OSC 133 and the local process table, exactly
    /// like the sticky command header, so it stays available when the shell
    /// integration is on and is empty otherwise.
    pub fn last_command_context(&self) -> crate::headless::agent::FixContext {
        let block = {
            let blocks = self.imp().command_blocks.borrow();
            // Prefer the last failure: Ctrl+Alt+. and /fix mean "what just went
            // wrong", which is not the successful command that followed it.
            blocks
                .iter()
                .rev()
                .find(|block| block.finished && block.exit_code.is_some_and(|code| code != 0))
                .or_else(|| blocks.iter().rev().find(|block| block.finished))
                .or_else(|| blocks.last())
                .cloned()
        };
        let command = block
            .as_ref()
            .map(|block| block.command.clone())
            .unwrap_or_else(|| self.last_command());
        let exit_code = block
            .as_ref()
            .and_then(|block| block.exit_code)
            .or_else(|| self.last_exit_code());
        let duration_ms = block.as_ref().and_then(|block| block.duration_ms);
        let output = block
            .as_ref()
            .filter(|block| block.command_row >= 0)
            .map(|block| {
                let (_, cursor_row) = self.vte().cursor_position();
                let end = block.end_row.max(block.command_row);
                let end = if block.finished {
                    end
                } else {
                    cursor_row.max(end)
                };
                // Enough context for a compiler error, not the whole session.
                let start = (end - 500).max(block.command_row);
                text::range(&self.vte(), start, 0, end, -1).unwrap_or_default()
            })
            .unwrap_or_default();
        // The process directory is authoritative locally; on an SSH tab it is
        // the local ssh client's directory, so the shell's OSC 7 path is the
        // one the agent needs.
        let cwd = if self.remote_session_args().is_some() {
            self.reported_cwd()
                .filter(|cwd| cwd.starts_with('/'))
                .unwrap_or_else(|| self.get_cwd())
        } else {
            self.get_cwd()
        };
        crate::headless::agent::FixContext {
            command,
            cwd,
            exit_code,
            duration_ms,
            output,
            shell: std::env::var("SHELL")
                .ok()
                .filter(|shell| !shell.is_empty()),
        }
    }

    pub fn is_ssh(&self) -> bool {
        let pid = *self.imp().pid.borrow();
        if pid <= 0 {
            return false;
        }
        if let Ok(content) = std::fs::read(format!("/proc/{}/environ", pid)) {
            for needle in [
                b"SSH_CONNECTION".as_slice(),
                b"SSH_TTY".as_slice(),
                b"SSH_CLIENT".as_slice(),
            ] {
                if content.windows(needle.len()).any(|w| w == needle) {
                    return true;
                }
            }
        }
        self.get_ssh_target().is_some()
    }

    pub fn is_ssh_client(&self) -> bool {
        self.get_ssh_target().is_some()
    }

    /// Drop the short-lived ssh-target cache, so a delayed badge check sees a
    /// client that started just after the tab did.
    pub fn refresh_ssh_target(&self) {
        *self.imp().ssh_target_cache.borrow_mut() = None;
    }

    /// The `[user@]host` destination of the active ssh/mosh session.
    pub fn ssh_destination(&self) -> Option<String> {
        crate::headless::ssh_config::ssh_destination(&self.get_ssh_target()?)
    }

    /// Command-line `-L`, `-R` and `-D` forwards for the active session.
    pub fn ssh_forwardings(&self) -> Vec<String> {
        self.get_ssh_target()
            .map(|args| crate::headless::ssh_config::ssh_forwardings(&args))
            .unwrap_or_default()
    }

    /// Show the forwards of the active SSH session in a small dialog.
    fn show_ssh_tunnels(&self) {
        let forwards = self.ssh_forwardings();
        if forwards.is_empty() {
            return;
        }
        let parent = self
            .toplevel()
            .and_then(|widget| widget.downcast::<gtk::Window>().ok());
        let dialog = gtk::Dialog::with_buttons(
            Some("SSH Tunnels"),
            parent.as_ref(),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            &[("Close", gtk::ResponseType::Close)],
        );
        let mut text = String::new();
        if let Some(host) = self.ssh_destination() {
            text.push_str(&format!("Host: {}\n\n", host));
        }
        text.push_str(&forwards.join("\n"));
        let label = gtk::Label::new(Some(&text));
        label.set_xalign(0.0);
        label.set_selectable(true);
        label.set_margin_start(16);
        label.set_margin_end(16);
        label.set_margin_top(12);
        label.set_margin_bottom(12);
        dialog.content_area().pack_start(&label, true, true, 0);
        dialog.set_default_size(440, 180);
        dialog.show_all();
        dialog.run();
        dialog.close();
    }

    /// ssh arguments (without the program name) describing the remote
    /// session running as a direct child of this terminal's shell: a plain
    /// `ssh`, the `ssh` supervised by `autossh`, or the host of a `mosh`
    /// session (whose ssh bootstrap has already exited).
    fn get_ssh_target(&self) -> Option<Vec<String>> {
        if let Some((at, target)) = self.imp().ssh_target_cache.borrow().as_ref() {
            if at.elapsed() < Duration::from_secs(2) {
                return target.clone();
            }
        }
        let pid = *self.imp().pid.borrow();
        let result = (pid > 0).then(|| remote_session_args(pid)).flatten();
        *self.imp().ssh_target_cache.borrow_mut() = Some((Instant::now(), result.clone()));
        result
    }

    /// The running ssh client's arguments plus any still-fresh cached stats.
    /// A failed probe is remembered for a minute so an unreachable or
    /// unshared connection is not retried every few seconds.
    pub fn remote_stats_request(&self) -> Option<(Vec<String>, Option<String>)> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        let args = self.get_ssh_target()?;
        let cache = self.imp().remote_stats_cache.borrow().clone();
        let cached_at = *self.imp().remote_stats_ts.borrow();
        let age = now - cached_at;
        let cached = if cached_at <= 0.0 {
            None
        } else if !cache.is_empty() && age < 15.0 {
            Some(cache)
        } else if cache.is_empty() && age < 60.0 {
            Some(crate::system_stats::ssh_placeholder())
        } else {
            None
        };
        Some((args, cached))
    }

    pub fn cache_remote_stats(&self, stats: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0);
        *self.imp().remote_stats_cache.borrow_mut() = stats.to_string();
        *self.imp().remote_stats_ts.borrow_mut() = now;
    }

    /// Path of the live connection-sharing (ControlMaster) socket for the
    /// given ssh arguments, resolved by ssh itself (`ssh -G`), so the user's
    /// config, `-p`, `-l`, `-J` and our wrapper's options are all honoured.
    fn ssh_control_socket(args: &[String]) -> Option<(String, String)> {
        Self::ssh_control_socket_with(args, &[]).or_else(|| {
            // Sessions started outside the wrapper (mosh, a plain autossh)
            // can still use a connection another tab shares for this host.
            let shared = format!(
                "ControlPath={}/cm-%C",
                crate::headless::paths::ssh_socket_dir().to_string_lossy()
            );
            Self::ssh_control_socket_with(args, &["-o".to_string(), shared])
        })
    }

    /// Run a short ssh probe with a hard deadline. These probes run on a
    /// worker thread, but without a bound a hung ssh (dead master socket,
    /// stuck DNS) would keep `remote_stats_pending` set forever and no
    /// stats would ever be fetched again. Killing the direct child is
    /// enough here: ssh is the process itself, not a shell wrapping it.
    /// Stdout is drained on a side thread so a full pipe cannot stall the
    /// child before the deadline. `None` means spawn failed or timed out
    /// (the child is killed and reaped either way), so callers always get
    /// their completion callback and can clear their pending flag.
    fn probe_output(command: &mut std::process::Command) -> Option<std::process::Output> {
        const PROBE_DEADLINE: Duration = Duration::from_secs(10);
        command.stdout(std::process::Stdio::piped());
        let mut child = command.spawn().ok()?;
        let reader = child.stdout.take().map(|mut stdout| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf);
                buf
            })
        });
        let deadline = Instant::now() + PROBE_DEADLINE;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(reader) = reader {
                        let _ = reader.join();
                    }
                    return None;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(reader) = reader {
                        let _ = reader.join();
                    }
                    return None;
                }
            }
        };
        let stdout = reader
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default();
        Some(std::process::Output {
            status,
            stdout,
            stderr: Vec::new(),
        })
    }

    fn ssh_control_socket_with(args: &[String], extra: &[String]) -> Option<(String, String)> {
        let mut command = std::process::Command::new("ssh");
        command
            .arg("-G")
            .args(extra)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let output = Self::probe_output(&mut command)?;
        let config = String::from_utf8_lossy(&output.stdout);
        let value = |key: &str| {
            config.lines().find_map(|line| {
                line.strip_prefix(key)
                    .and_then(|rest| rest.strip_prefix(' '))
                    .map(str::to_string)
            })
        };
        let socket = value("controlpath").filter(|p| p != "none")?;
        let host = value("hostname").unwrap_or_else(|| "localhost".to_string());
        let socket_path = if let Some(rest) = socket.strip_prefix("~/") {
            dirs::home_dir()?.join(rest).to_string_lossy().into_owned()
        } else {
            socket
        };
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(&socket_path)
            .ok()
            .filter(|m| m.file_type().is_socket())?;
        Some((socket_path, host))
    }

    /// Collect CPU/RAM/disk of the remote host through the session's shared
    /// ssh connection. Never opens a new connection: without a live master
    /// socket it returns nothing (no extra logins, no fail2ban hits).
    pub fn collect_remote_stats(args: &[String]) -> String {
        let Some((socket, host)) = Self::ssh_control_socket(args) else {
            return String::new();
        };
        let mux_args = |extra: &[&str]| -> Vec<String> {
            let mut v: Vec<String> = [
                "-S",
                socket.as_str(),
                "-o",
                "ControlMaster=no",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=2",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            v.extend(extra.iter().map(|s| s.to_string()));
            v
        };
        // Make sure the master is alive first; otherwise ssh would fall back
        // to opening a brand-new connection.
        let mut check = std::process::Command::new("ssh");
        check
            .args(mux_args(&["-O", "check", &host]))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let alive = Self::probe_output(&mut check).is_some_and(|output| output.status.success());
        if !alive {
            return String::new();
        }
        // LC_ALL=C: ssh forwards LANG/LC_*, and in e.g. it_IT awk prints
        // "3,2" which would not parse as a number.
        let cmd = "export LC_ALL=C; cpu1=$(awk '/^cpu /{idle=$5+$6; total=$2+$3+$4+$5+$6+$7+$8+$9; printf \"%s %s\",idle,total; exit}' /proc/stat 2>/dev/null); \
sleep 0.2; \
cpu2=$(awk '/^cpu /{idle=$5+$6; total=$2+$3+$4+$5+$6+$7+$8+$9; printf \"%s %s\",idle,total; exit}' /proc/stat 2>/dev/null); \
awk -v first=\"$cpu1\" -v second=\"$cpu2\" 'BEGIN{split(first,a);split(second,b);d=b[2]-a[2];u=d>0?(1-(b[1]-a[1])/d)*100:0;if(u<0)u=0;if(u>100)u=100;printf \"%.1f\\n\",u}'; \
awk '/^MemTotal/{t=$2}/^MemAvailable/{a=$2}END{printf \"%d %d\\n\",(t-a)*1024,t*1024}' /proc/meminfo 2>/dev/null; \
df -B1 / 2>/dev/null | awk 'NR==2{printf \"%d %d\\n\",$3,$2}'; \
gpu=; if command -v nvidia-smi >/dev/null 2>&1; then \
if command -v timeout >/dev/null 2>&1; then \
gpu=$(timeout 2 nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits 2>/dev/null | head -n 1); \
else \
gpu=$(nvidia-smi --query-gpu=utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits 2>/dev/null | head -n 1); \
fi; fi; \
printf '%s\\n' \"$gpu\"";
        let ssh_args = mux_args(&[&host, cmd]);
        let mut probe = std::process::Command::new("ssh");
        probe
            .args(&ssh_args)
            .env("SSH_ASKPASS", "true")
            .env("DISPLAY", "");
        let Some(output) = Self::probe_output(&mut probe) else {
            return String::new();
        };
        if !output.status.success() {
            return String::new();
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        if lines.len() < 3 {
            return String::new();
        }
        let Ok(cpu) = lines[0].parse::<f64>() else {
            return String::new();
        };
        let mem: Vec<&str> = lines[1].split_whitespace().collect();
        if mem.len() < 2 {
            return String::new();
        }
        let mem_used = mem[0].parse::<i64>().unwrap_or(0);
        let mem_total = mem[1].parse::<i64>().unwrap_or(0);
        let disk: Vec<&str> = lines[2].split_whitespace().collect();
        if disk.len() < 2 {
            return String::new();
        }
        let disk_used = disk[0].parse::<i64>().unwrap_or(0);
        let disk_total = disk[1].parse::<i64>().unwrap_or(0);
        let gpu = lines.get(3).and_then(|line| Self::parse_gpu_line(line));
        Self::format_remote_stats(cpu, mem_used, mem_total, disk_used, disk_total, gpu)
    }

    /// One `nvidia-smi` CSV line: utilization, VRAM used, VRAM total, temperature.
    fn parse_gpu_line(line: &str) -> Option<(f64, f64, f64, Option<f64>)> {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        if fields.len() < 3 {
            return None;
        }
        let util = fields[0].parse::<f64>().ok()?;
        let used = fields[1].parse::<f64>().ok()?;
        let total = fields[2].parse::<f64>().ok()?;
        if total <= 0.0 {
            return None;
        }
        // Temperature can be [N/A] on virtual GPUs: the rest still shows.
        let temp = fields.get(3).and_then(|value| value.parse::<f64>().ok());
        Some((util, used, total, temp))
    }

    fn format_remote_stats(
        cpu: f64,
        mem_used: i64,
        mem_total: i64,
        disk_used: i64,
        disk_total: i64,
        gpu: Option<(f64, f64, f64, Option<f64>)>,
    ) -> String {
        let mem_pct = if mem_total > 0 {
            (mem_used as f64 / mem_total as f64 * 100.0) as i64
        } else {
            0
        };
        let disk_pct = if disk_total > 0 {
            (disk_used as f64 / disk_total as f64 * 100.0) as i64
        } else {
            0
        };
        let mut result = format!(
            "  [SSH] CPU {:5.1}%  RAM {}/{} ({}%)  Disk {}/{} ({}%)",
            cpu,
            Self::format_bytes(mem_used),
            Self::format_bytes(mem_total),
            mem_pct,
            Self::format_bytes(disk_used),
            Self::format_bytes(disk_total),
            disk_pct
        );
        if let Some((util, used, total, temp)) = gpu {
            let mib = 1024.0 * 1024.0;
            result.push_str(&format!(
                "  GPU {:.0}% {}/{}",
                util,
                Self::format_bytes((used * mib) as i64),
                Self::format_bytes((total * mib) as i64)
            ));
            if let Some(temp) = temp {
                result.push_str(&format!(" {:.0}°C", temp));
            }
        }
        result
    }

    fn is_echo_on(&self) -> bool {
        if let Some(handle) = self.imp().remote_handle.borrow().as_ref() {
            // Per-keystroke broker round-trip, cached with an asymmetric
            // TTL: a stale `false` is safe (shadow just cleared a moment
            // longer), so it may be served for 250ms — this is also the
            // wedged-broker case, turning a 250ms stall per key into one
            // per 250ms. A stale `true` could shadow password input for
            // the few milliseconds until the next refresh, so it is only
            // served for 100ms; a slow broker still reads as `false` on
            // refresh (safe), exactly as before.
            if let Some((cached, at)) = self.imp().echo_cache.get() {
                let ttl = if cached { 100 } else { 250 };
                if at.elapsed() < Duration::from_millis(ttl) {
                    return cached;
                }
            }
            let fresh = handle.child_echo_on();
            self.imp().echo_cache.set(Some((fresh, Instant::now())));
            return fresh;
        }
        let fd = *self.imp().pty_fd.borrow();
        if fd < 0 {
            return false;
        }
        unsafe {
            let mut attr = std::mem::MaybeUninit::<libc::termios>::uninit();
            if libc::tcgetattr(fd, attr.as_mut_ptr()) == 0 {
                let attr = attr.assume_init();
                return crate::remote::input_is_visible(attr.c_lflag, !self.has_active_process());
            }
        }
        false
    }

    fn format_bytes(val: i64) -> String {
        let gb = 1024 * 1024 * 1024;
        let mb = 1024 * 1024;
        if val >= gb {
            format!("{:.1}G", val as f64 / gb as f64)
        } else {
            format!("{}M", val / mb)
        }
    }

    pub fn zoom_in(&self) {
        let vte = self.vte();
        vte.set_font_scale(vte.font_scale() * 1.1);
    }

    pub fn zoom_out(&self) {
        let vte = self.vte();
        vte.set_font_scale((vte.font_scale() / 1.1).max(0.25));
    }

    pub fn zoom_reset(&self) {
        self.vte().set_font_scale(1.0);
    }

    pub fn feed_command(&self, text: &str) {
        self.vte().feed_child(text.as_bytes());
    }

    pub fn feed_command_bytes(&self, data: &[u8]) {
        self.vte().feed_child(data);
        // cached_broadcast_input is refreshed on every settings change.
        if *self.imp().cached_broadcast_input.borrow() {
            self.broadcast_to_others(data);
        }
    }

    /// Type into the pane from the control API. Unlike keystrokes this does
    /// not go through broadcast input: a script targets exactly one pane.
    pub fn control_send(&self, text: &str, enter: bool) {
        if enter && !text.contains(['\n', '\r']) {
            // The shell integration reports the command start without a row;
            // remember where the output will begin so the block is accurate
            // even when the command finishes before the GUI reads its output.
            let (_, row) = self.vte().cursor_position();
            self.imp().pending_command_row.set(row + 1);
        }
        let mut bytes = text.as_bytes().to_vec();
        if enter {
            bytes.push(b'\r');
        }
        self.vte().feed_child(&bytes);
    }

    /// Take a line that starts with `?` out of the shell and send it to the
    /// agent. Returns `false` when the line is an ordinary command, or when the
    /// agent features or the preference are off, so the caller can let it reach
    /// the shell untouched.
    pub fn try_agent_prompt(&self, line: &str) -> bool {
        if !settings().agent_question_prefix_enabled() {
            return false;
        }
        let Some(prompt) = crate::headless::agent::prompt_from_line(line) else {
            return false;
        };
        let prompt = prompt.to_string();
        *self.imp().input_shadow.borrow_mut() = String::new();
        *self.imp().shadow_anchor.borrow_mut() = None;
        self.feed_command_bytes(b"\x15");
        if prompt.is_empty() {
            let _ = self.call_window(|window| window.agent_focus_panel());
        } else {
            let term = self.clone();
            let _ = self.call_window(move |window| window.agent_prompt(&term, &prompt));
        }
        // Let the shell draw a fresh prompt under the pane's output.
        self.vte().feed_child(b"\r");
        true
    }

    /// Take a line that starts with `:` out of the shell and write it to a
    /// note. `::file.md text` targets that file; `:text` uses the default one.
    /// Returns `false` for ordinary commands so they reach the shell.
    pub fn try_note_prompt(&self, line: &str) -> bool {
        if !settings().notes_prefix_enabled() {
            return false;
        }
        let Some(note) = crate::headless::notes_prompt::parse(line) else {
            return false;
        };
        let (text, filename) = note.into_parts();
        let cwd = self.get_cwd();
        let _ = self.call_window(move |window| {
            window.note_write(
                text,
                filename,
                crate::notes::NoteContext::from_terminal("prompt", &cwd),
            );
        });
        *self.imp().input_shadow.borrow_mut() = String::new();
        *self.imp().shadow_anchor.borrow_mut() = None;
        self.feed_command_bytes(b"\x15");
        // Let the shell draw a fresh prompt under the feedback message.
        self.vte().feed_child(b"\r");
        true
    }

    /// Text for `oxterm capture`: visible screen, N lines of history, or all.
    pub fn capture_text(&self, scope: &str, lines: usize) -> String {
        let vte = self.vte();
        let vadj = self.vadjustment();
        let lower = vadj.lower() as i64;
        let rows = vte.row_count();
        // VTE updates the adjustment when it next draws, which can lag behind the
        // output or never happen for a window that is not being painted. The cursor
        // is always current, so the end of the text is at least there.
        let (_, cursor_row) = vte.cursor_position();
        let end = (vadj.upper() as i64).max(cursor_row + 1);
        let bottom_page = (end - rows).max(cursor_row + 1 - rows);
        let start = match scope {
            "all" => lower,
            // `lines` comes from an untrusted control/MCP request. An oversized
            // cast would wrap negative, overflow the subtraction, or invert the
            // range handed to VTE; treat it as "as much as there is" instead.
            "lines" => bottom_page
                .saturating_sub(i64::try_from(lines).unwrap_or(i64::MAX))
                .max(lower),
            _ => bottom_page.max(lower),
        };
        text::range(&vte, start, 0, end, 0).unwrap_or_default()
    }

    pub fn command_generation(&self) -> u64 {
        self.imp().command_generation.get()
    }

    pub fn command_running(&self) -> bool {
        *self.imp().remote_command_running.borrow()
    }

    pub fn is_alive(&self) -> bool {
        *self.imp().pid.borrow() > 0
    }

    fn broadcast_to_others(&self, data: &[u8]) {
        self.call_window(|win| win.broadcast_feed(self, data));
    }

    // ── Scroll / resize ──────────────────────────────────────

    fn on_vadj_value_changed(&self, adj: &gtk::Adjustment) {
        if let Some(margin) = self.imp().osc133_margin.borrow().clone() {
            margin.queue_draw();
        }
        if let Some(marks) = self.imp().scrollbar_marks.borrow().clone() {
            marks.queue_draw();
        }
        self.update_sticky_header();
        let bottom = (adj.upper() - adj.page_size()).max(0.0);
        *self.imp().scroll_follow.borrow_mut() = adj.value() >= bottom - 0.5;
    }

    fn on_vadj_changed(&self, adj: &gtk::Adjustment) {
        // Runs for every line of output: avoid redrawing a hidden margin and
        // use the cached setting instead of a settings lookup.
        if let Some(margin) = self.imp().osc133_margin.borrow().as_ref() {
            if margin.is_visible() {
                margin.queue_draw();
            }
        }
        if let Some(marks) = self.imp().scrollbar_marks.borrow().as_ref() {
            if marks.is_visible() {
                marks.queue_draw();
            }
        }
        self.update_sticky_header();
        if !*self.imp().cached_scroll_on_output.borrow() {
            return;
        }
        if !*self.imp().scroll_follow.borrow() {
            return;
        }
        let bottom = (adj.upper() - adj.page_size()).max(0.0);
        if adj.value() != bottom {
            adj.set_value(bottom);
        }
    }

    // ── OSC 133 ──────────────────────────────────────────────

    fn on_osc133_pipe_data(&self) -> bool {
        let mut data = vec![0u8; 4096];
        let n = unsafe {
            libc::read(
                *self.imp().osc133_rfd.borrow(),
                data.as_mut_ptr() as *mut _,
                4096,
            )
        };
        if n > 0 {
            data.truncate(n as usize);
            let lines = self.imp().osc133_lines.borrow_mut().push(&data);
            if self.imp().osc133_lines.borrow_mut().take_overflow() {
                LOGGER.warning("osc133_buffer_limit_reached");
            }
            for line in lines {
                self.process_osc133_line(&line);
            }
            true
        } else if n == 0 {
            // No writer remains. Keeping a GLib source on this FIFO would make
            // the main loop spin forever on repeated HUP/IN notifications.
            false
        } else {
            let error = std::io::Error::last_os_error();
            error.kind() == std::io::ErrorKind::WouldBlock
        }
    }

    fn process_osc133_line(&self, line: &str) {
        // Handle each event as soon as it arrives. Batching these for even a
        // few milliseconds moved prompt/command rows to where the cursor had
        // already scrolled by the time the batch ran, which made fast commands
        // report the wrong block range.
        // `LineBuffer` already dropped blank lines and unknown letters.
        self.osc133_handle_event(line);
    }

    fn osc133_handle_event(&self, line: &str) {
        let Some(event) = osc133::Event::parse(line) else {
            return;
        };
        if !event.is_deferred() {
            self.osc133_handle_event_now(line, None);
            return;
        }
        // Duration must be measured when the event arrives, not when the
        // deferred handler runs, or every fast command gains the delay.
        // `None` means the shell reported a prompt without having started
        // a command first, such as the marker emitted when the integration
        // script loads. Such an event must not complete an `oxterm wait`.
        let duration = match event {
            osc133::Event::CommandEnd(_) => self
                .imp()
                .osc133_command_started_at
                .borrow_mut()
                .take()
                .map(|started| started.elapsed().as_millis().min(i64::MAX as u128) as i64),
            _ => None,
        };
        let line = line.to_string();
        let weak = crate::SendWeak::new(self);
        // An idle callback can run before VTE has read the command's output
        // from the PTY, which would put the prompt on the command's first
        // row. A short timeout reliably covers the hand-off for local
        // output while staying far below human perception.
        glib::timeout_add_local_once(std::time::Duration::from_millis(30), move || {
            if let Some(term) = weak.upgrade() {
                term.osc133_handle_event_now(&line, duration);
            }
        });
    }

    fn osc133_handle_event_now(&self, line: &str, duration_ms: Option<i64>) {
        if *self.imp().pid.borrow() <= 0 {
            return;
        }
        let Some(event) = osc133::Event::parse(line) else {
            return;
        };
        *self.imp().osc133_integration_active.borrow_mut() = true;
        let (col, cursor_row) = self.vte().cursor_position();
        let _ = col;
        match event {
            osc133::Event::CommandStart(rest) => {
                let pending_row = self.imp().pending_command_row.replace(-1);
                let row = if pending_row >= 0 {
                    pending_row
                } else {
                    cursor_row
                };
                *self.imp().osc133_cmd_start_row.borrow_mut() = row;
                *self.imp().osc133_command_started_at.borrow_mut() = Some(Instant::now());
                self.imp()
                    .osc133_markers
                    .borrow_mut()
                    .push((row, "cmd_start".into(), None));
                *self.imp().bell_notify_cmd_running.borrow_mut() = true;
                let command_text = rest.to_string();
                self.set_remote_command(&command_text, true);
                *self.imp().osc133_last_history_id.borrow_mut() = None;
                {
                    let prompt_row = self.imp().last_prompt_row.get();
                    let mut blocks = self.imp().command_blocks.borrow_mut();
                    blocks.push(CommandBlock {
                        prompt_row: if prompt_row >= 0 { prompt_row } else { row },
                        command_row: row,
                        end_row: row,
                        command: command_text.clone(),
                        exit_code: None,
                        duration_ms: None,
                        started_at: Some(Instant::now()),
                        finished: false,
                    });
                    if blocks.len() > 1000 {
                        let drain = blocks.len() - 1000;
                        blocks.drain(0..drain);
                    }
                }
                self.refresh_command_marks();
                if !command_text.is_empty()
                    && !self.is_oxterm_command(&command_text)
                    && settings().get_bool("history_enabled")
                {
                    let ticket = history().add_command_start_async(&command_text, &self.get_cwd());
                    *self.imp().osc133_last_history_id.borrow_mut() = ticket;
                    *self.imp().input_shadow.borrow_mut() = String::new();
                    *self.imp().shadow_anchor.borrow_mut() = None;
                    self.cancel_history_fallback();
                }
                self.publish_event(
                    "command_started",
                    json!({"command": command_text, "cwd": self.get_cwd()}),
                );
            }
            osc133::Event::CommandEnd(status) => {
                self.imp().pending_command_row.set(-1);
                *self.imp().osc133_last_exit.borrow_mut() = status;
                self.set_remote_command_state(false);
                {
                    let (_, end_row) = self.vte().cursor_position();
                    if let Some(block) = self
                        .imp()
                        .command_blocks
                        .borrow_mut()
                        .iter_mut()
                        .rev()
                        .find(|block| !block.finished)
                    {
                        block.exit_code = status;
                        block.end_row = end_row;
                        block.duration_ms = duration_ms;
                        block.finished = true;
                    }
                }
                // Only a command that actually started (an OSC 133 `C`) completes
                // a `wait`. The prompt marker for the initial shell prompt has no
                // preceding command and must stay invisible to it.
                if duration_ms.is_some() {
                    self.imp()
                        .command_generation
                        .set(self.imp().command_generation.get() + 1);
                }
                self.refresh_command_marks();
                if let Some(id) = self.imp().osc133_last_history_id.borrow_mut().take() {
                    // `-1` is the history sentinel for "no status recorded",
                    // the same value used for commands entered before the shell
                    // integration was active.
                    history().set_command_result_async(id, status.unwrap_or(-1), duration_ms);
                }
                if *self.imp().bell_notify_cmd_running.borrow() {
                    *self.imp().bell_notify_cmd_running.borrow_mut() = false;
                    self.trigger_bell_notification(status, duration_ms);
                }
                match failure_mark(status) {
                    FailureMark::Clear => {
                        self.call_window(|win| win.clear_tab_failure_signal(self));
                    }
                    FailureMark::Set => {
                        let term = self.clone();
                        self.call_window(move |win| win.set_tab_failure_signal(&term, true));
                    }
                    FailureMark::Leave => {}
                }
                self.publish_event(
                    "command_finished",
                    json!({
                        "command": self.last_command(),
                        "exit": status,
                        "duration_ms": duration_ms,
                        "cwd": self.get_cwd(),
                    }),
                );
            }
            osc133::Event::PromptStart => {
                *self.imp().osc133_cmd_start_row.borrow_mut() = -1;
                self.imp().pending_command_row.set(-1);
                self.imp().last_prompt_row.set(cursor_row);
                self.set_remote_command_state(false);
                *self.imp().shadow_anchor.borrow_mut() = None;
                let last_exit = *self.imp().osc133_last_exit.borrow();
                if cursor_row > 0 {
                    let mut markers = self.imp().osc133_markers.borrow_mut();
                    if should_add_prompt_marker(markers.last(), cursor_row) {
                        markers.push((cursor_row, "prompt".into(), last_exit));
                    }
                    if markers.len() > 1000 {
                        let drain = markers.len() - 1000;
                        markers.drain(0..drain);
                    }
                    drop(markers);
                    self.update_margin_visibility();
                }
                self.refresh_command_marks();
                self.publish_event("prompt", json!({"cwd": self.get_cwd()}));
            }
        }
    }

    fn update_margin_visibility(&self) {
        if !self.imp().osc133_markers.borrow().is_empty() {
            if let Some(margin) = self.imp().osc133_margin.borrow().clone() {
                margin.set_visible(true);
                margin.queue_draw();
            }
        }
    }

    /// Show or hide the OSC 133 gutter. Hiding it after it has been reserved
    /// gives the width back to the terminal, so this is only used for
    /// terminals that never receive prompt markers (see `launch`).
    fn set_osc133_gutter_visible(&self, visible: bool) {
        if let Some(margin) = self.imp().osc133_margin.borrow().clone() {
            if margin.is_visible() != visible {
                margin.set_visible(visible);
            }
        }
    }

    fn draw_osc133_margin(&self, widget: &gtk::DrawingArea, cr: &cairo::Context) {
        let width = widget.allocated_width() as f64;
        let height = widget.allocated_height() as f64;
        if width < 2.0 {
            return;
        }
        // Match the terminal background so unmarked rows blend in.
        let bg = hex_to_rgba(&settings().get_bg_color());
        cr.set_source_rgba(bg.red(), bg.green(), bg.blue(), 1.0);
        cr.rectangle(0.0, 0.0, width, height);
        let _ = cr.fill();

        // Borrow rather than clone: this runs on every redraw and the list
        // holds up to 1000 markers.
        let markers = self.imp().osc133_markers.borrow();
        if markers.is_empty() {
            return;
        }
        let vadj = self.vadjustment();
        let top = vadj.value();
        let page = vadj.page_size();
        if page <= 0.0 {
            return;
        }
        let char_height = height / page;
        for (row, mtype, exit_code) in markers.iter() {
            if mtype != "prompt" {
                continue;
            }
            let rel_row = *row as f64 - top;
            if rel_row < -1.0 || rel_row > page {
                continue;
            }
            let y = rel_row * char_height;
            match exit_code {
                Some(0) => cr.set_source_rgba(0.2, 0.75, 0.2, 0.7),
                Some(_) => cr.set_source_rgba(0.85, 0.25, 0.25, 0.7),
                // Unknown is neither green nor red.
                None => cr.set_source_rgba(0.55, 0.6, 0.65, 0.7),
            }
            cr.rectangle(1.0, y, width - 2.0, char_height);
            let _ = cr.fill();
        }
        drop(markers);

        // User bookmarks set from VI copy mode (`mm`) are drawn as a small
        // diamond in the same gutter, so prompts and bookmarks can be told
        // apart at a glance.
        for row in self.imp().vi_user_marks.borrow().iter() {
            let rel_row = *row as f64 - top;
            if rel_row < -1.0 || rel_row > page {
                continue;
            }
            let y = rel_row * char_height + char_height / 2.0;
            let cx = width / 2.0;
            cr.set_source_rgba(0.30, 0.78, 0.95, 0.9);
            cr.move_to(cx, y - 3.0);
            cr.line_to(cx + 3.0, y);
            cr.line_to(cx, y + 3.0);
            cr.line_to(cx - 3.0, y);
            cr.close_path();
            let _ = cr.fill();
        }
    }

    /// Refresh the two chrome pieces driven by OSC 133 command blocks.
    fn refresh_command_marks(&self) {
        if let Some(margin) = self.imp().osc133_margin.borrow().clone() {
            margin.queue_draw();
        }
        if let Some(marks) = self.imp().scrollbar_marks.borrow().clone() {
            marks.queue_draw();
        }
        self.update_sticky_header();
    }

    /// Text for the pinned header, kept free of terminal control characters so
    /// a command line cannot smuggle markup into the label.
    fn sticky_header_text(block: &CommandBlock) -> String {
        let mut command: String = block
            .command
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        command = command.split_whitespace().collect::<Vec<_>>().join(" ");
        if command.is_empty() {
            command = "(shell)".to_string();
        }
        if command.chars().count() > 160 {
            command = command.chars().take(159).collect::<String>() + "…";
        }
        if !block.finished {
            let elapsed = block
                .started_at
                .map(|started| started.elapsed().as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(0);
            return format!("● {}  —  running {}", command, format_duration_ms(elapsed));
        }
        match block.exit_code {
            Some(0) => match block.duration_ms {
                Some(ms) => format!("✓ {}  —  {}", command, format_duration_ms(ms)),
                None => format!("✓ {}", command),
            },
            Some(exit) => match block.duration_ms {
                Some(ms) => format!(
                    "✗ {}  —  exit {} · {}",
                    command,
                    exit,
                    format_duration_ms(ms)
                ),
                None => format!("✗ {}  —  exit {}", command, exit),
            },
            // The shell closed the command without saying how it ended; say
            // that instead of showing a tick.
            None => match block.duration_ms {
                Some(ms) => format!(
                    "? {}  —  status unknown · {}",
                    command,
                    format_duration_ms(ms)
                ),
                None => format!("? {}  —  status unknown", command),
            },
        }
    }

    /// The command block whose output is at the top of the viewport. When the
    /// viewport is above the oldest block, the oldest one is used so the header
    /// still says where the visible output came from.
    fn sticky_block(&self) -> Option<CommandBlock> {
        let blocks = self.imp().command_blocks.borrow();
        if blocks.is_empty() {
            return None;
        }
        let top = self.vadjustment().value() as i64;
        blocks
            .iter()
            .rev()
            .find(|block| block.prompt_row <= top || block.command_row <= top)
            .or_else(|| blocks.first())
            .cloned()
    }

    fn update_sticky_header(&self) {
        let (Some(header), Some(label)) = (
            self.imp().sticky_header.borrow().clone(),
            self.imp().sticky_label.borrow().clone(),
        ) else {
            return;
        };
        let vadj = self.vadjustment();
        let page = vadj.page_size();
        let upper = vadj.upper();
        let top = vadj.value();
        let block = {
            let blocks = self.imp().command_blocks.borrow();
            if blocks.is_empty() {
                if header.is_visible() {
                    header.hide();
                }
                return;
            }
            // Show only while scrolled back from the live end of the buffer,
            // and never on the alternate screen (where there is no scrollback).
            let follow_start = (upper - page).max(0.0);
            if upper <= page + 0.5 || top + 0.5 >= follow_start {
                if header.is_visible() {
                    header.hide();
                }
                return;
            }
            let row = top as i64;
            blocks
                .iter()
                .rev()
                .find(|block| block.prompt_row <= row || block.command_row <= row)
                .or_else(|| blocks.first())
                .cloned()
        };
        let Some(block) = block else {
            header.hide();
            return;
        };
        for class in [
            "oxterm-sticky-ok",
            "oxterm-sticky-fail",
            "oxterm-sticky-run",
            "oxterm-sticky-unknown",
        ] {
            label.style_context().remove_class(class);
        }
        // A status the shell never reported is neither success nor failure;
        // give it its own colour instead of painting it green.
        label
            .style_context()
            .add_class(match (block.finished, block.exit_code) {
                (false, _) => "oxterm-sticky-run",
                (true, Some(0)) => "oxterm-sticky-ok",
                (true, Some(_)) => "oxterm-sticky-fail",
                (true, None) => "oxterm-sticky-unknown",
            });
        label.set_text(&Self::sticky_header_text(&block));
        if !header.is_visible() {
            header.show();
            label.show();
        }
        header.queue_draw();
    }

    fn scroll_to_sticky_block(&self) {
        if let Some(block) = self.sticky_block() {
            let vadj = self.vadjustment();
            let bottom = (vadj.upper() - vadj.page_size()).max(0.0);
            let target = block.command_row.max(block.prompt_row) as f64;
            vadj.set_value(target.clamp(0.0, bottom));
        }
    }

    fn draw_scrollbar_marks(&self, area: &gtk::DrawingArea, cr: &cairo::Context) {
        let width = area.allocated_width() as f64;
        let height = area.allocated_height() as f64;
        if width < 2.0 || height < 4.0 {
            return;
        }
        let vadj = self.vadjustment();
        let lower = vadj.lower();
        let upper = vadj.upper();
        let page = vadj.page_size();
        let total = upper - lower;
        if total <= page + 0.5 {
            return;
        }
        let y_of = |row: i64| {
            let rel = (row as f64 - lower) / total;
            (rel * height).clamp(0.0, (height - 2.0).max(0.0))
        };
        let x = if settings().get_str("scrollbar_position") == "left" {
            1.0
        } else {
            (width - 5.0).max(0.0)
        };
        let draw = |row: i64, color: (f64, f64, f64, f64)| {
            let y = y_of(row);
            cr.set_source_rgba(color.0, color.1, color.2, color.3);
            cr.rectangle(x, y, 4.0, 3.0);
            let _ = cr.fill();
        };
        for block in self.imp().command_blocks.borrow().iter() {
            match (block.finished, block.exit_code) {
                (false, _) => draw(block.prompt_row, (0.95, 0.78, 0.25, 0.95)),
                (true, Some(0)) => {}
                (true, Some(_)) => draw(block.prompt_row, (0.90, 0.30, 0.30, 0.95)),
                // Unknown status: no red mark, because failure was not
                // reported, and no mark means success either.
                (true, None) => {}
            }
        }
        for row in self.imp().vi_user_marks.borrow().iter() {
            draw(*row, (0.30, 0.78, 0.95, 0.95));
        }
    }

    fn on_child_exited(&self, status: i32) {
        LOGGER.info(&format!(
            "terminal_child_exited status={} ({})",
            status,
            child_status_message(status)
        ));
        *self.imp().pid.borrow_mut() = -1;
        self.close_osc133_fifo();
        self.cleanup_shell_integration();
        self.vte()
            .feed(format!("\r\n\x1b[33m{}\x1b[0m\r\n", child_status_message(status)).as_bytes());
        if self.schedule_reconnect(status) {
            return;
        }
        // With `--hold`, keep the terminal on screen after the command exits so
        // its final output stays visible (as in kitty/xterm --hold).
        if *self.imp().hold.borrow() {
            self.vte()
                .feed(b"\x1b[33m[Oxterm: --hold active, close this tab manually]\x1b[0m\r\n");
            return;
        }
        let weak = crate::SendWeak::new(self);
        glib::idle_add_local(move || {
            if let Some(t) = weak.upgrade() {
                t.call_window(|win| win.close_tab_signal(Some(&t)));
            }
            glib::ControlFlow::Break
        });
    }

    /// ssh exits with 255 when the connection fails or drops, and with the remote
    /// status otherwise, so `exit` and a failed last command do not reconnect.
    fn schedule_reconnect(&self, status: i32) -> bool {
        const MAX_ATTEMPTS: u32 = 20;
        /// A session that lasted this long worked: the count starts over.
        const STABLE: Duration = Duration::from_secs(60);
        if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 255 {
            return false;
        }
        let Some((delay, attempts, started)) = *self.imp().reconnect.borrow() else {
            return false;
        };
        let attempts = if started.elapsed() >= STABLE {
            1
        } else {
            attempts + 1
        };
        if attempts > MAX_ATTEMPTS {
            self.vte()
                .feed(b"\x1b[33m[Oxterm: giving up after 20 attempts]\x1b[0m\r\n");
            return true;
        }
        *self.imp().reconnect.borrow_mut() = Some((delay, attempts, started));
        self.vte().feed(
            format!(
                "\x1b[33m[Oxterm: reconnecting in {} s, attempt {}. Close this tab to stop.]\x1b[0m\r\n",
                delay, attempts
            )
            .as_bytes(),
        );
        let weak = crate::SendWeak::new(self);
        glib::timeout_add_seconds_local_once(delay.max(1), move || {
            if let Some(term) = weak.upgrade() {
                term.call_window(|window| window.reconnect_signal(&term));
            }
        });
        true
    }

    fn on_selection_changed(&self, term: &zoha_vte::Terminal) {
        if settings().get_bool("auto_copy_selection") && term.has_selection() {
            term.copy_clipboard_format(Format::Text);
        }
        // The length is only consumed by event subscribers, and counting
        // every character of a large selection on each pointer move is pure
        // waste when nobody is subscribed.
        if crate::headless::events::bus().subscriber_count() == 0 {
            return;
        }
        let length = term
            .text_selected(Format::Text)
            .map(|text| text.chars().count())
            .unwrap_or(0);
        self.publish_event("selection_changed", json!({"length": length}));
    }

    fn on_title_changed(&self, term: &zoha_vte::Terminal) {
        if let Some(title) = term.window_title() {
            let title = title.to_string();
            if !title.is_empty() {
                self.call_window(|win| win.set_tab_title_from_terminal(self, &title));
            }
        }
    }

    // ── Context menu & URL ───────────────────────────────────

    fn pixel_to_cell(&self, x: f64, y: f64) -> (i64, i64) {
        let vte = self.vte();
        let cw = vte.char_width();
        let ch = vte.char_height();
        if cw <= 0 || ch <= 0 {
            return (0, 0);
        }
        // Button events are relative to the VTE widget, so its GTK margin is
        // already excluded. Only the terminal's CSS content padding remains.
        let col = (((x - 8.0) / cw as f64).floor() as i64).max(0);
        let row = (y / ch as f64).floor() as i64;
        (col, row)
    }

    /// Decode an epoch/HTTP/errno token under the pointer for the hover
    /// tooltip. Only digit tokens are considered; the headless decoder
    /// decides whether the value and its line context are unambiguous.
    fn hover_tooltip_at(&self, x: f64, y: f64) -> Option<String> {
        let (col, row) = self.pixel_to_cell(x, y);
        let absolute_row = row + self.vadjustment().value() as i64;
        let mut cache = self.imp().hover_line.borrow_mut();
        if cache.as_ref().map(|(cached, _)| *cached) != Some(absolute_row) {
            let text = text::range(&self.vte(), absolute_row, 0, absolute_row, -1)?;
            *cache = Some((
                absolute_row,
                text.trim_end_matches(['\n', '\r']).to_string(),
            ));
        }
        let line = cache.as_ref()?.1.as_str();
        let mut start = None;
        for (char_index, (byte, character)) in line.char_indices().enumerate() {
            if char_index == col as usize {
                start = Some((byte, character));
                break;
            }
        }
        let (start_byte, character) = start?;
        if !character.is_ascii_digit() {
            return None;
        }
        let mut begin = start_byte;
        while begin > 0 {
            let previous = line[..begin].chars().next_back()?;
            if !previous.is_ascii_digit() {
                break;
            }
            begin -= previous.len_utf8();
        }
        let mut end = start_byte;
        while end < line.len() {
            let next = line[end..].chars().next()?;
            if !next.is_ascii_digit() {
                break;
            }
            end += next.len_utf8();
        }
        crate::headless::decode::hover_tooltip(&line[begin..end], line)
    }

    /// Follow the keys that reach the shell, to tell a terminal paused with
    /// Ctrl+S from a frozen one.
    fn watch_for_pause(&self, event: &gdk::EventKey) {
        let imp = self.imp();
        if event.is_modifier() || *imp.hints_active.borrow() || *imp.vi_copy_active.borrow() {
            return;
        }
        let state = event.state();
        let ctrl_only = state.contains(gdk::ModifierType::CONTROL_MASK)
            && !state.intersects(gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::MOD1_MASK);
        let key = event.keyval();
        if ctrl_only && (key == K::s || key == K::S) {
            imp.pause_watch.borrow_mut().stop(Instant::now());
            return;
        }
        if !imp.pause_watch.borrow().suspected() || imp.pause_check_pending.replace(true) {
            return;
        }
        // Typing normally echoes at once; leave slow links time to answer.
        let weak = crate::SendWeak::new(self);
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            let Some(term) = weak.upgrade() else {
                return;
            };
            term.imp().pause_check_pending.set(false);
            if term.imp().pause_watch.borrow().suspected() {
                term.show_pause_label();
            }
        });
    }

    /// Resume a terminal paused with Ctrl+S. Ctrl+Q is also the Quit shortcut
    /// and menu accelerators run before the terminal sees the key, so the window
    /// asks here first: resuming must never close it.
    pub fn resume_if_paused(&self, event: &gdk::EventKey) -> bool {
        let state = event.state();
        let key = event.keyval();
        if !state.contains(gdk::ModifierType::CONTROL_MASK)
            || state.intersects(gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::MOD1_MASK)
            || (key != K::q && key != K::Q)
            || !self.imp().pause_watch.borrow().suspected()
            || !self.vte().has_focus()
        {
            return false;
        }
        self.imp().pause_watch.borrow_mut().resume();
        self.hide_pause_label();
        self.vte().feed_child(b"\x11");
        true
    }

    fn note_output_for_pause(&self) {
        let imp = self.imp();
        if !imp.pause_watch.borrow().suspected() {
            return;
        }
        imp.pause_watch.borrow_mut().output(Instant::now());
        if !imp.pause_watch.borrow().suspected() {
            self.hide_pause_label();
        }
    }

    fn show_pause_label(&self) {
        if self.imp().pause_label.borrow().is_none() {
            let Some(overlay) = self.imp().overlay.borrow().clone() else {
                return;
            };
            let label = gtk::Label::new(Some(
                "No output since Ctrl+S: the terminal may be paused. Press Ctrl+Q to resume.",
            ));
            label.style_context().add_class("oxterm-hover-tooltip");
            label.set_no_show_all(true);
            label.set_halign(gtk::Align::Center);
            label.set_valign(gtk::Align::End);
            label.set_margin_bottom(12);
            label.set_line_wrap(true);
            overlay.add_overlay(&label);
            overlay.set_overlay_pass_through(&label, true);
            *self.imp().pause_label.borrow_mut() = Some(label);
        }
        if let Some(label) = self.imp().pause_label.borrow().as_ref() {
            label.show();
        }
    }

    fn hide_pause_label(&self) {
        if let Some(label) = self.imp().pause_label.borrow().as_ref() {
            label.hide();
        }
    }

    fn ensure_hover_label(&self) -> Option<gtk::Label> {
        if let Some(label) = self.imp().hover_label.borrow().clone() {
            return Some(label);
        }
        let overlay = self.imp().overlay.borrow().clone()?;
        let label = gtk::Label::new(None);
        label.style_context().add_class("oxterm-hover-tooltip");
        label.set_no_show_all(true);
        label.set_halign(gtk::Align::Start);
        label.set_valign(gtk::Align::Start);
        label.set_xalign(0.0);
        label.set_line_wrap(false);
        label.set_can_focus(false);
        label.set_hexpand(false);
        label.set_vexpand(false);
        label.hide();
        overlay.add_overlay(&label);
        *self.imp().hover_label.borrow_mut() = Some(label.clone());
        Some(label)
    }

    fn update_hover_label(&self, x: f64, y: f64) {
        let Some(text) = self.hover_tooltip_at(x, y) else {
            if let Some(label) = self.imp().hover_label.borrow().clone() {
                label.hide();
            }
            return;
        };
        let Some(label) = self.ensure_hover_label() else {
            return;
        };
        if label.text().as_str() != text {
            label.set_text(&text);
        }
        let max_x = (self.vte().allocated_width() - 280).max(0) as f64;
        let max_y = (self.vte().allocated_height() - 30).max(0) as f64;
        label.set_margin_start((x + 12.0).clamp(0.0, max_x) as i32);
        label.set_margin_top((y + 18.0).clamp(0.0, max_y) as i32);
        label.show();
    }

    fn hide_hover_label(&self) {
        if let Some(label) = self.imp().hover_label.borrow().clone() {
            label.hide();
        }
        self.imp().hover_cell.set(None);
        *self.imp().hover_line.borrow_mut() = None;
    }

    fn url_at_position(&self, x: f64, y: f64) -> Option<String> {
        let (col, row) = self.pixel_to_cell(x, y);
        let (matched, _tag) = self.vte().match_check(col, row);
        if let Some(text) = matched {
            return safe_web_url(text.as_str());
        }
        None
    }

    fn url_from_text_at(&self, x: f64, y: f64) -> Option<String> {
        let (col, row) = self.pixel_to_cell(x, y);
        // pixel_to_cell yields a viewport row; VTE text ranges use absolute
        // buffer rows, so offset by the current scroll position.
        let scroll_top = self.vadjustment().value() as i64;
        let row = row + scroll_top;
        let vte = self.vte();
        let text = text::range(&vte, row, 0, row, -1).unwrap_or_default();
        if text.is_empty() {
            return None;
        }
        let line = text.trim_end_matches('\n');
        let col = col as usize;
        for m in url_re().find_iter(line) {
            let start = char_column(line, m.start());
            let end = char_column(line, m.end());
            if start <= col && col <= end {
                return safe_web_url(m.as_str());
            }
        }
        None
    }

    fn path_from_text_at(&self, x: f64, y: f64) -> Option<String> {
        let (col, row) = self.pixel_to_cell(x, y);
        let scroll_top = self.vadjustment().value() as i64;
        let row = row + scroll_top;
        let vte = self.vte();
        let text = text::range(&vte, row, 0, row, -1).unwrap_or_default();
        if text.is_empty() {
            return None;
        }
        let line = text.trim_end_matches('\n');
        let col = col as usize;
        for m in hint_path_re().find_iter(line) {
            let start = char_column(line, m.start());
            let end = start + m.as_str().chars().count();
            if start <= col && col < end {
                return Some(m.as_str().to_string());
            }
        }
        None
    }

    fn file_location_from_text_at(&self, x: f64, y: f64) -> Option<FileLocation> {
        let (col, row) = self.pixel_to_cell(x, y);
        let scroll_top = self.vadjustment().value() as i64;
        let row = row + scroll_top;
        let vte = self.vte();
        let text = text::range(&vte, row, 0, row, -1).unwrap_or_default();
        if text.is_empty() {
            return None;
        }
        let line = text.trim_end_matches('\n');
        let col = col as usize;
        for captures in hint_file_line_re().captures_iter(line) {
            let Some(matched) = captures.get(1) else {
                continue;
            };
            let start = char_column(line, matched.start());
            let end = start + matched.as_str().chars().count();
            if start <= col && col < end {
                return parse_file_location(matched.as_str());
            }
        }
        None
    }

    /// The source location the user selected, if the whole selection is one.
    fn selected_file_location(&self) -> Option<FileLocation> {
        let vte = self.vte();
        if !vte.has_selection() {
            return None;
        }
        let text = vte.text_selected(Format::Text)?;
        parse_file_location(text.as_str())
    }

    /// The path the user selected, if the whole selection is a path.
    fn selected_path(&self) -> Option<String> {
        let vte = self.vte();
        if !vte.has_selection() {
            return None;
        }
        let text = vte.text_selected(Format::Text)?;
        path_token(text.as_str())
    }

    /// Turn a path from the terminal into an existing filesystem path.
    ///
    /// Relative `./` and `../` paths are resolved against the shell's working
    /// directory; `~` expands to the user's home. Trailing sentence
    /// punctuation is dropped until an existing path is found, so a path at
    /// the end of a sentence still works.
    fn existing_path(&self, raw: &str) -> Option<std::path::PathBuf> {
        let mut candidate = raw.trim().to_string();
        loop {
            let expanded = if candidate == "~" {
                dirs::home_dir()
            } else if let Some(rest) = candidate.strip_prefix("~/") {
                dirs::home_dir().map(|home| home.join(rest))
            } else if candidate.starts_with('/') {
                Some(std::path::PathBuf::from(&candidate))
            } else if candidate.starts_with("./") || candidate.starts_with("../") {
                Some(std::path::Path::new(&self.get_cwd()).join(&candidate))
            } else {
                None
            };
            if let Some(path) = expanded {
                if path.exists() {
                    return Some(path);
                }
            }
            match candidate.chars().last() {
                Some(last) if is_path_punctuation(last) => {
                    candidate.pop();
                    if candidate.is_empty() {
                        return None;
                    }
                }
                _ => return None,
            }
        }
    }

    /// Resolve a reported source location against the shell's working
    /// directory and open it in the configured editor in a new tab.
    fn open_file_location(&self, location: &FileLocation) {
        let raw = location.path.trim();
        let expanded = if raw == "~" {
            dirs::home_dir()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            dirs::home_dir().map(|home| home.join(rest))
        } else if raw.starts_with('/') {
            Some(std::path::PathBuf::from(raw))
        } else {
            Some(std::path::Path::new(&self.get_cwd()).join(raw))
        };
        let Some(path) = expanded else {
            self.vte()
                .feed(b"\r\n\x1b[31mCannot open file: the home directory is unknown.\x1b[0m\r\n");
            return;
        };
        if !path.is_file() {
            self.vte().feed(
                format!(
                    "\r\n\x1b[31mCannot open {}: no such file.\x1b[0m\r\n",
                    path.display()
                )
                .as_bytes(),
            );
            return;
        }
        // The integrated editor keeps session context (cwd, theme, control
        // API) that an external process cannot see. Fall back to the
        // configured command only when the user opted out of it.
        if settings().get_bool("editor_use_internal") {
            self.call_window(|win| win.open_internal_file(&path, location.line, location.column));
            return;
        }
        let configured = settings().get_str("editor_jump_command");
        let template = if configured.trim().is_empty() {
            "${EDITOR:-vi} +{line} {file}".to_string()
        } else {
            configured
        };
        let file = shell_quote(&path);
        let column = location.column.unwrap_or(1);
        let script = template
            .replace("{file}", &file)
            .replace("{line}", &location.line.to_string())
            .replace("{col}", &column.to_string());
        let command = vec!["/bin/sh".to_string(), "-c".to_string(), script];
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| location.path.clone());
        let title = format!("{}:{}", name, location.line);
        let cwd = self.get_cwd();
        self.call_window(|win| win.open_command_tab(&cwd, command, &title));
    }

    fn open_path_in_file_manager(&self, path: &std::path::Path) {
        let Some(fm) = crate::window::detect_file_manager() else {
            self.vte()
                .feed(b"\r\n\x1b[31mCannot open path: no file manager found.\x1b[0m\r\n");
            return;
        };
        // A file is shown through the directory that contains it; every file
        // manager can open a directory, while selecting a file needs
        // manager-specific arguments.
        let target = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| path.to_path_buf())
        };
        if !crate::notes::spawn_detached(&fm, &[&target.to_string_lossy()]) {
            self.vte().feed(
                format!(
                    "\r\n\x1b[31mCannot open path: {} failed to start.\x1b[0m\r\n",
                    fm
                )
                .as_bytes(),
            );
        }
    }

    pub(crate) fn open_url(&self, url: &str) {
        let Some(url) = safe_web_url(url) else {
            self.vte().feed(
                b"\r\n\x1b[31mCannot open URL: only HTTP and HTTPS links are allowed.\x1b[0m\r\n",
            );
            return;
        };
        if crate::notes::which("xdg-open").is_none() {
            self.vte()
                .feed(b"\r\n\x1b[31mCannot open URL: xdg-open is not installed.\x1b[0m\r\n");
            return;
        }
        crate::notes::spawn_detached("xdg-open", &[&url]);
    }

    fn copy_url(&self, url: &str) {
        if url.is_empty() {
            return;
        }
        let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
        clipboard.set_text(url);
    }

    fn show_context_menu(&self, px: f64, py: f64) {
        let menu = gtk::Menu::new();
        let vte = self.vte();
        let has_selection = vte.has_selection();
        let read_only = !vte.is_input_enabled();
        let last_command = self.last_command();
        let has_command_output = self.get_command_output_range().0.is_some();
        let url = self
            .url_at_position(px, py)
            .or_else(|| self.url_from_text_at(px, py));
        let path = self
            .selected_path()
            .or_else(|| self.path_from_text_at(px, py))
            .and_then(|candidate| self.existing_path(&candidate));
        let file_location = self
            .selected_file_location()
            .or_else(|| self.file_location_from_text_at(px, py));

        // ── Clipboard ────────────────────────────────────────
        // The few actions used all the time stay at the top level; the rest is
        // grouped into submenus so the menu never turns into a long list.
        let copy_item = menu_action(&menu, self, "Copy", |t| t.copy());
        copy_item.set_sensitive(has_selection);
        copy_item.set_tooltip_text(Some("Copy the selection (Ctrl+Shift+C)"));

        menu_action(&menu, self, "Paste", |t| t.paste())
            .set_tooltip_text(Some("Paste the clipboard contents (Ctrl+Shift+V)"));
        menu_action(&menu, self, "Paste Selection", |t| t.paste_selection())
            .set_tooltip_text(Some("Paste the primary selection (middle-click paste)"));
        menu_action(&menu, self, "Select All", |t| t.select_all())
            .set_tooltip_text(Some("Select the whole scrollback (Ctrl+Shift+A)"));

        // ── Clipboard variants ───────────────────────────────
        let copy_menu = menu_submenu(&menu, "Copy As");
        let copy_html_item = menu_action(&copy_menu, self, "HTML", |t| {
            t.vte().copy_clipboard_format(Format::Html)
        });
        copy_html_item.set_sensitive(has_selection);
        copy_html_item.set_tooltip_text(Some("Copy the selection with its colours and styles"));

        menu_action(&copy_menu, self, "Whole Scrollback", |t| {
            t.select_all();
            t.copy();
        })
        .set_tooltip_text(Some("Copy the whole scrollback to the clipboard"));

        if !last_command.is_empty() || has_command_output {
            copy_menu.append(&gtk::SeparatorMenuItem::new());
        }
        if !last_command.is_empty() {
            let last = last_command.clone();
            menu_action(&copy_menu, self, "Last Command", move |_t| {
                gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&last);
            })
            .set_tooltip_text(Some("Copy the last command line to the clipboard"));
        }
        if has_command_output {
            menu_action(&copy_menu, self, "Last Command Output", |t| {
                t.copy_command_output()
            })
            .set_tooltip_text(Some(
                "Copy the output of the last command (shell integration)",
            ));
            menu_action(&copy_menu, self, "Open Last Output in Pager", |t| {
                t.open_command_output_in_pager()
            })
            .set_tooltip_text(Some(
                "Open the last command's output in a new tab with the configured pager (Ctrl+Shift+G)",
            ));
        }

        // ── Links (contextual) ───────────────────────────────
        if let Some(url) = url {
            menu.append(&gtk::SeparatorMenuItem::new());
            let url_copy = url.clone();
            let copy_url_item =
                menu_action(&menu, self, "Copy Link", move |t| t.copy_url(&url_copy));
            copy_url_item.set_tooltip_text(Some(&format!("Copy this URL: {}", url)));

            menu_action(&menu, self, "Open Link in Browser", move |t| {
                t.open_url(&url)
            });
        }

        // ── Paths (contextual) ───────────────────────────────
        if let Some(path) = path {
            menu.append(&gtk::SeparatorMenuItem::new());
            let target = path.clone();
            let open_item = menu_action(&menu, self, "Open in File Manager", move |t| {
                t.open_path_in_file_manager(&target)
            });
            open_item.set_tooltip_text(Some(&format!(
                "Open {} in the system file manager",
                path.to_string_lossy()
            )));

            let copied = path.to_string_lossy().to_string();
            menu_action(&menu, self, "Copy Path", move |_t| {
                gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&copied);
            })
            .set_tooltip_text(Some("Copy this path to the clipboard"));
        }

        // ── Source locations (`file:line:col`) ───────────────
        if let Some(location) = file_location {
            menu.append(&gtk::SeparatorMenuItem::new());
            let location_for_open = location.clone();
            menu_action(&menu, self, "Open in Editor", move |t| {
                t.open_file_location(&location_for_open)
            })
            .set_tooltip_text(Some(&format!(
                "Open {}:{} in the integrated editor (or the configured editor when disabled)",
                location.path, location.line
            )));

            let text = match location.column {
                Some(column) => format!("{}:{}:{}", location.path, location.line, column),
                None => format!("{}:{}", location.path, location.line),
            };
            menu_action(&menu, self, "Copy Location", move |_t| {
                gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(&text);
            })
            .set_tooltip_text(Some("Copy this file:line location"));
        }

        // ── Workspace ────────────────────────────────────────
        // Notes and editor actions share one submenu. Opening the two tabs is
        // left to the menu-bar button and the shortcut, so the context menu
        // only keeps actions that act on the current selection or a file.
        let workspace_menu = menu_submenu(&menu, "Workspace");
        let add_note_item = menu_action(&workspace_menu, self, "Add Selection to Note...", |t| {
            t.add_selection_to_note()
        });
        add_note_item.set_sensitive(has_selection);
        add_note_item.set_tooltip_text(Some("Append the selected text to a notes file"));
        let output_item =
            menu_window_action(&workspace_menu, self, "Note Command Output...", |w| {
                w.note_add_command_output()
            });
        output_item.set_sensitive(has_command_output);
        menu_window_action(&workspace_menu, self, "Copy All to Note...", |w| {
            w.note_add_all()
        });
        workspace_menu.append(&gtk::SeparatorMenuItem::new());
        menu_window_action(&workspace_menu, self, "Open File in Editor...", |w| {
            w.choose_file_in_editor_signal()
        });

        // ── Tabs and panes ───────────────────────────────────
        let tab_menu = menu_submenu(&menu, "Tab");
        menu_window_action(&tab_menu, self, "New Tab", |w| w.new_tab_signal());

        let rename_tab_item = gtk::MenuItem::with_label("Rename Tab...");
        let weak = crate::SendWeak::new(self);
        rename_tab_item.connect_activate(move |_| {
            if let Some(t) = weak.upgrade() {
                t.call_window(|w| w.rename_tab_signal(&t));
            }
        });
        tab_menu.append(&rename_tab_item);

        let detached = self.call_window(|w| w.is_detached()).unwrap_or(false);
        let detach_tab_item = gtk::MenuItem::with_label(if detached {
            "Return to Main Window"
        } else {
            "Detach Tab"
        });
        detach_tab_item.set_tooltip_text(Some(if detached {
            "Put this terminal back as a tab of the main window"
        } else {
            "Move this tab into its own window"
        }));
        let weak = crate::SendWeak::new(self);
        detach_tab_item.connect_activate(move |_| {
            if let Some(t) = weak.upgrade() {
                t.call_window(|w| {
                    if w.is_detached() {
                        w.reattach_signal();
                    } else {
                        w.detach_tab_signal(&t);
                    }
                });
            }
        });
        tab_menu.append(&detach_tab_item);

        let close_tab_item = gtk::MenuItem::with_label("Close Tab");
        let weak = crate::SendWeak::new(self);
        close_tab_item.connect_activate(move |_| {
            if let Some(t) = weak.upgrade() {
                t.call_window(|w| w.close_tab_signal(Some(&t)));
            }
        });
        tab_menu.append(&close_tab_item);

        tab_menu.append(&gtk::SeparatorMenuItem::new());
        let split_menu = menu_submenu(&tab_menu, "Split");
        menu_window_action(&split_menu, self, "Vertically", |w| {
            w.split_signal("vertical")
        });
        menu_window_action(&split_menu, self, "Horizontally", |w| {
            w.split_signal("horizontal")
        });
        menu_window_action(&split_menu, self, "Unsplit", |w| w.split_signal("single"));

        let macros = self.connection_macros();
        if !macros.is_empty() {
            let macros_menu = menu_submenu(&menu, "Macros");
            for item in macros {
                let entry = gtk::MenuItem::with_label(&item.name);
                entry.set_tooltip_text(Some(&item.command));
                let weak = crate::SendWeak::new(self);
                entry.connect_activate(move |_| {
                    if let Some(t) = weak.upgrade() {
                        t.control_send(&item.command, true);
                    }
                });
                macros_menu.append(&entry);
            }
        }

        // ── Tools ────────────────────────────────────────────
        let tools_menu = menu_submenu(&menu, "Tools");
        menu_action(&tools_menu, self, "Search Scrollback...", |t| {
            t.show_search()
        })
        .set_tooltip_text(Some("Search in the scrollback buffer (Ctrl+Shift+F)"));
        menu_action(&tools_menu, self, "Command Bar...", |t| {
            t.show_command_bar()
        })
        .set_tooltip_text(Some("Run an Oxterm /command (Ctrl+Shift+P)"));
        menu_action(&tools_menu, self, "History Search...", |t| {
            t.start_history_search()
        })
        .set_tooltip_text(Some("Search command history (Ctrl+R)"));
        if settings().get_bool("agent_enabled") {
            menu_action(&tools_menu, self, "Agent Pane", |t| {
                t.call_window(|window| window.agent_toggle_panel());
            })
            .set_tooltip_text(Some("Ask an ACP agent about this terminal (Ctrl+Shift+.)"));
            let item = menu_action(&tools_menu, self, "Fix Last Failure with Agent", |t| {
                let term = t.clone();
                t.call_window(move |window| window.agent_fix(&term, None));
            });
            item.set_tooltip_text(Some(
                "Send the last failed command to the agent (Ctrl+Alt+.)",
            ));
        }

        let quickmarks = menu_submenu(&tools_menu, "Quickmarks");
        menu_action(&quickmarks, self, "Set Quickmark", |t| t.set_quickmark())
            .set_tooltip_text(Some("Bookmark this position (Ctrl+Shift+M)"));
        let mark_count = self.imp().quickmarks.borrow().len();
        if mark_count > 0 {
            menu_action(&quickmarks, self, "Jump to Next Quickmark", |t| {
                t.jump_next_quickmark()
            });
            let clear_label = format!("Clear All Quickmarks ({})", mark_count);
            menu_action(&quickmarks, self, &clear_label, |t| {
                t.remove_all_quickmarks()
            });
        }

        let snippets = crate::settings::json_to_str_map(&settings().get_obj("snippets"));
        if !snippets.is_empty() {
            let snippet_menu = menu_submenu(&tools_menu, "Insert Snippet");
            for (name, command) in snippets {
                let label = format!("{}  —  {}", name, ellipsize(&command, 42));
                let item = gtk::MenuItem::with_label(&label);
                item.set_tooltip_text(Some(&command));
                let weak = crate::SendWeak::new(self);
                item.connect_activate(move |_| {
                    if let Some(t) = weak.upgrade() {
                        // Replace whatever is on the prompt, like /snippet does.
                        t.feed_command_bytes(b"\x15");
                        *t.imp().input_shadow.borrow_mut() = command.clone();
                        t.vte().feed_child(command.as_bytes());
                        t.vte().grab_focus();
                    }
                });
                snippet_menu.append(&item);
            }
        }

        if !self.ssh_forwardings().is_empty() {
            menu_action(&tools_menu, self, "SSH Tunnels...", |t| {
                t.show_ssh_tunnels()
            });
        }
        tools_menu.append(&gtk::SeparatorMenuItem::new());
        menu_action(&tools_menu, self, "Open File Manager Here", |t| t.open_fm())
            .set_tooltip_text(Some("Open the working directory in the file manager"));
        menu_action(&tools_menu, self, "Reset Terminal", |t| t.reset(false))
            .set_tooltip_text(Some("Reset the terminal state (Ctrl+Shift+R)"));
        menu_action(&tools_menu, self, "Clear Scrollback", |t| t.reset(true)).set_tooltip_text(
            Some("Reset the terminal and clear the scrollback (Ctrl+Shift+X)"),
        );

        // ── View ─────────────────────────────────────────────
        let view_menu = menu_submenu(&menu, "View");
        menu_action(&view_menu, self, "Zoom In", |t| t.zoom_in())
            .set_tooltip_text(Some("Increase the font size (Ctrl++)"));
        menu_action(&view_menu, self, "Zoom Out", |t| t.zoom_out())
            .set_tooltip_text(Some("Decrease the font size (Ctrl+-)"));
        menu_action(&view_menu, self, "Reset Zoom", |t| t.zoom_reset())
            .set_tooltip_text(Some("Reset the font scale to 100% (Ctrl+0)"));
        view_menu.append(&gtk::SeparatorMenuItem::new());
        menu_action(&view_menu, self, "Full Screen", |t| {
            if let Some(win) = t.toplevel().and_then(|w| w.downcast::<gtk::Window>().ok()) {
                let fullscreen = win
                    .window()
                    .map(|gw| gw.state().contains(gdk::WindowState::FULLSCREEN))
                    .unwrap_or(false);
                if fullscreen {
                    win.unfullscreen();
                } else {
                    win.fullscreen();
                }
            }
        })
        .set_tooltip_text(Some("Toggle full-screen mode (F11)"));

        // ── Terminal modes ───────────────────────────────────
        menu.append(&gtk::SeparatorMenuItem::new());
        let cast_item = gtk::CheckMenuItem::with_label("Broadcast Input");
        cast_item.set_active(settings().get_bool("broadcast_input"));
        cast_item.set_tooltip_text(Some("Send typed input to every terminal in this window"));
        let weak = crate::SendWeak::new(self);
        cast_item.connect_activate(move |b| {
            if weak.upgrade().is_some() {
                let s = settings();
                let _ = s.set("broadcast_input", serde_json::Value::Bool(b.is_active()));
                // Refresh every terminal's cached broadcast flag.
                s.notify_changed();
            }
        });
        menu.append(&cast_item);

        let ro_item = gtk::CheckMenuItem::with_label("Read-Only");
        ro_item.set_active(read_only);
        ro_item.set_tooltip_text(Some("Block keyboard input to this terminal"));
        let weak = crate::SendWeak::new(self);
        ro_item.connect_activate(move |b| {
            if let Some(t) = weak.upgrade() {
                t.set_read_only(b.is_active());
            }
        });
        menu.append(&ro_item);

        menu.show_all();
        crate::popup_transient_menu(&menu);
    }

    fn add_selection_to_note(&self) {
        let vte = self.vte();
        vte.copy_clipboard_format(Format::Text);
        // Read the selection directly instead of round-tripping through the
        // clipboard, which would spin a nested main loop.
        self.call_window(|w| w.note_add_selection());
    }

    fn open_fm(&self) {
        if let Some(fm) = crate::window::detect_file_manager() {
            let cwd = self.get_cwd();
            crate::notes::spawn_detached(&fm, &[&cwd]);
        }
    }

    fn is_oxterm_command(&self, shadow: &str) -> bool {
        let value = shadow.trim();
        OXTERM_COMMANDS.iter().any(|cmd| {
            value == format!("/{}", cmd)
                || value.starts_with(&format!("/{} ", cmd))
                || value.starts_with(&format!("/{}\t", cmd))
        })
    }

    fn shadow_paste(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.is_echo_on() {
            *self.imp().input_shadow.borrow_mut() = String::new();
            *self.imp().shadow_anchor.borrow_mut() = None;
            return;
        }
        let input_empty = self.imp().input_shadow.borrow().is_empty()
            && self.imp().shadow_anchor.borrow().is_none();
        if input_empty {
            let pos = self.vte().cursor_position();
            *self.imp().shadow_anchor.borrow_mut() = Some(pos);
        }
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let lines: Vec<&str> = normalized.split('\n').collect();
        {
            let mut shadow = self.imp().input_shadow.borrow_mut();
            shadow.push_str(lines[0]);
        }
        if lines.len() > 1 {
            let mut shadow = self.imp().input_shadow.borrow_mut();
            let first = shadow.clone();
            shadow.clear();
            let mut to_add = vec![first];
            to_add.extend(lines[1..lines.len() - 1].iter().map(|l| l.to_string()));
            for cmd in to_add {
                let cmd = cmd.trim().to_string();
                if !cmd.is_empty()
                    && !self.is_oxterm_command(&cmd)
                    && settings().get_bool("history_enabled")
                {
                    history().add_async(&cmd, &self.get_cwd(), -1);
                }
            }
            *shadow = lines[lines.len() - 1].to_string();
        }
    }

    fn get_real_command_text(&self) -> String {
        let anchor = *self.imp().shadow_anchor.borrow();
        let fallback = self.imp().input_shadow.borrow().clone();
        let Some((start_col, start_row)) = anchor else {
            return fallback.trim().to_string();
        };
        let (end_col, end_row) = self.vte().cursor_position();
        if end_row < start_row
            || end_row - start_row > 4
            || (end_row == start_row && end_col < start_col)
        {
            return fallback.trim().to_string();
        }
        let text = text::range(&self.vte(), start_row, start_col, end_row, end_col);
        match text {
            Some(t) if !t.is_empty() => t.trim().to_string(),
            _ => fallback.trim().to_string(),
        }
    }

    // ── Callbacks: button / key ──────────────────────────────

    fn on_button_press(&self, event: &gdk::EventButton) -> glib::Propagation {
        if event.button() == 2 {
            self.paste_selection();
            return glib::Propagation::Stop;
        }
        if event.button() != 1 && event.button() != 3 {
            return glib::Propagation::Proceed;
        }
        if event.button() == 3 {
            let (px, py) = event.position();
            self.show_context_menu(px, py);
            return glib::Propagation::Stop;
        }
        let (px, py) = event.position();
        let url = self
            .url_at_position(px, py)
            .or_else(|| self.url_from_text_at(px, py));
        if let Some(url) = url {
            self.open_url(&url);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    fn on_key_press(&self, event: &gdk::EventKey) -> glib::Propagation {
        let state = event.state();
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let alt = state.contains(gdk::ModifierType::MOD1_MASK);
        let key = event.keyval();

        // A second Tab is meaningful only when it immediately follows the
        // first one. Any other key starts a new completion interaction.
        if key != K::Tab {
            *self.imp().tab_fallback_pending_before.borrow_mut() = None;
        }

        // Any key other than Esc cancels the short post-picker window during
        // which extra Esc presses are swallowed.
        if key != K::Escape {
            *self.imp().history_esc_deadline.borrow_mut() = 0;
        }

        // The picker owns every key while open. Letting global terminal
        // shortcuts through would send invisible control characters to the shell.
        if *self.imp().history_search_mode.borrow() {
            return self.handle_history_search_key(event);
        }

        // Just after the history picker was dismissed, absorb further Esc
        // presses instead of forwarding them to the shell (a lone Esc starts
        // a readline meta sequence and can leave the prompt in a weird state).
        if key == K::Escape && *self.imp().history_esc_deadline.borrow() > mono_us() {
            return glib::Propagation::Stop;
        }

        if *self.imp().tmux_prefix.borrow() {
            // Shift (for % and ") arrives as its own key event; keep waiting
            // for the actual command key.
            if event.is_modifier() {
                return glib::Propagation::Stop;
            }
            *self.imp().tmux_prefix.borrow_mut() = false;
            return self.handle_tmux_prefix_key(event);
        }
        let prefix_key = gdk::keys::Key::from_unicode(settings::tmux_prefix_char());
        if ctrl
            && !shift
            && (key == prefix_key || key == prefix_key.to_upper())
            && settings().get_bool("tmux_prefix_enabled")
        {
            // tmux and screen use Ctrl+B by default too. When one of them owns
            // the pane, the prefix must reach it: intercepting it here would
            // open Oxterm's terminal list instead of the multiplexer's windows.
            if self.foreground_process_is_multiplexer() {
                self.vte().feed_child(&[settings::tmux_prefix_byte()]);
                return glib::Propagation::Stop;
            }
            *self.imp().tmux_prefix.borrow_mut() = true;
            return glib::Propagation::Stop;
        }

        self.watch_for_pause(event);

        let idle_state = self.imp().input_shadow.borrow().is_empty()
            && self.imp().shadow_anchor.borrow().is_none()
            && !*self.imp().cmd_bar_visible.borrow()
            && !*self.imp().history_search_mode.borrow()
            && !*self.imp().hints_active.borrow()
            && !*self.imp().vi_copy_active.borrow();
        if idle_state {
            *self.imp().shadow_anchor.borrow_mut() = Some(self.vte().cursor_position());
        }

        if ctrl && shift {
            if *self.imp().hints_active.borrow() {
                if key == K::h || key == K::H {
                    self.deactivate_hints();
                }
                return glib::Propagation::Stop;
            }
            if *self.imp().vi_copy_active.borrow() {
                if key == K::y || key == K::Y {
                    self.deactivate_vi_copy();
                }
                return glib::Propagation::Stop;
            }
            if key == K::c || key == K::C {
                self.copy();
                return glib::Propagation::Stop;
            }
            if key == K::v || key == K::V {
                self.paste();
                return glib::Propagation::Stop;
            }
            if key == K::w || key == K::W {
                self.call_window(|win| win.close_tab_signal(None));
                return glib::Propagation::Stop;
            }
            if key == K::n || key == K::N {
                self.call_window(|win| win.new_window_signal());
                return glib::Propagation::Stop;
            }
            if key == K::t || key == K::T {
                self.call_window(|win| win.new_tab_signal());
                return glib::Propagation::Stop;
            }
            if key == K::q || key == K::Q {
                self.call_window(|win| win.close_window_signal());
                return glib::Propagation::Stop;
            }
            if key == K::s || key == K::S {
                self.call_window(|win| win.set_title_dialog());
                return glib::Propagation::Stop;
            }
            if key == K::r || key == K::R {
                self.call_window(|win| win.reset_terminal());
                return glib::Propagation::Stop;
            }
            if key == K::x || key == K::X {
                self.call_window(|win| win.reset_and_clear());
                return glib::Propagation::Stop;
            }
            if key == K::a || key == K::A {
                self.select_all();
                return glib::Propagation::Stop;
            }
            if key == K::e || key == K::E {
                self.call_window(|win| win.split_signal("vertical"));
                return glib::Propagation::Stop;
            }
            if key == K::d || key == K::D {
                self.call_window(|win| win.split_signal("horizontal"));
                return glib::Propagation::Stop;
            }
            if key == K::Up {
                self.scroll_to_osc133_prompt(true);
                return glib::Propagation::Stop;
            }
            if key == K::Down {
                self.scroll_to_osc133_prompt(false);
                return glib::Propagation::Stop;
            }
            if key == K::f || key == K::F {
                self.show_search();
                return glib::Propagation::Stop;
            }
            if key == K::m || key == K::M {
                self.set_quickmark();
                return glib::Propagation::Stop;
            }
            if key == K::g || key == K::G {
                self.open_command_output_in_pager();
                return glib::Propagation::Stop;
            }
            if key == K::b || key == K::B {
                self.toggle_broadcast_setting();
                return glib::Propagation::Stop;
            }
            if key == K::p || key == K::P {
                self.show_command_bar();
                return glib::Propagation::Stop;
            }
            if key == K::o || key == K::O {
                self.call_window(|win| win.session_palette_signal());
                return glib::Propagation::Stop;
            }
            if key == K::k || key == K::K {
                self.call_window(|win| win.ssh_picker_signal());
                return glib::Propagation::Stop;
            }
            if key == K::j || key == K::J {
                self.call_window(|win| win.connections_panel_signal());
                return glib::Propagation::Stop;
            }
            // Ctrl+Shift+. arrives as `>` on most layouts when Shift is held.
            if key == K::period || key == K::greater {
                self.call_window(|win| win.agent_toggle_panel());
                return glib::Propagation::Stop;
            }
            if key == K::i || key == K::I {
                self.call_window(|win| win.agent_focus_panel());
                return glib::Propagation::Stop;
            }
            if key == K::h || key == K::H {
                if settings().get_bool("hint_mode_enabled") {
                    self.activate_hints();
                }
                return glib::Propagation::Stop;
            }
            if key == K::y || key == K::Y {
                if settings().get_bool("vi_copy_mode_enabled") {
                    self.activate_vi_copy();
                }
                return glib::Propagation::Stop;
            }
        }

        if ctrl && alt && (key == K::period || key == K::greater) {
            let term = self.clone();
            self.call_window(move |win| win.agent_fix(&term, None));
            return glib::Propagation::Stop;
        }

        if *self.imp().hints_active.borrow() {
            self.handle_hint_key(event);
            return glib::Propagation::Stop;
        }

        if *self.imp().vi_copy_active.borrow() {
            self.handle_vi_copy_key(event);
            return glib::Propagation::Stop;
        }

        if ctrl && !shift {
            if key == K::r || key == K::R {
                // Do not steal application shortcuts from an interactive
                // foreground process (for example opencode's Ctrl+R reload).
                if self.has_active_process() {
                    return glib::Propagation::Proceed;
                }
                self.start_history_search();
                return glib::Propagation::Stop;
            }
            if key == K::d || key == K::D {
                if *self.imp().pid.borrow() == -1 {
                    self.call_window(|win| win.close_tab_signal(None));
                } else if *self.imp().pty_fd.borrow() >= 0 {
                    unsafe {
                        libc::write(*self.imp().pty_fd.borrow(), b"\x04".as_ptr() as *const _, 1)
                    };
                } else {
                    self.feed_command_bytes(b"\x04");
                }
                return glib::Propagation::Stop;
            }
            if key == K::l || key == K::L {
                self.feed_command_bytes(b"\x0c");
                return glib::Propagation::Stop;
            }
            if key == K::u || key == K::U {
                self.feed_command_bytes(b"\x15");
                *self.imp().input_shadow.borrow_mut() = String::new();
                self.exit_history_search_mode();
                return glib::Propagation::Stop;
            }
            if key == K::w || key == K::W {
                self.feed_command_bytes(b"\x17");
                {
                    let mut shadow = self.imp().input_shadow.borrow_mut();
                    if let Some(pos) = shadow.rfind(' ') {
                        shadow.truncate(pos);
                    } else {
                        shadow.clear();
                    }
                }
                return glib::Propagation::Stop;
            }
            if key == K::c || key == K::C {
                let real_text = self.get_real_command_text();
                if !real_text.is_empty()
                    && !self.is_oxterm_command(&real_text)
                    && settings().get_bool("history_enabled")
                {
                    history().add_async(&real_text, &self.get_cwd(), -1);
                }
                self.feed_command_bytes(b"\x03");
                *self.imp().input_shadow.borrow_mut() = String::new();
                *self.imp().shadow_anchor.borrow_mut() = None;
                self.exit_history_search_mode();
                return glib::Propagation::Stop;
            }
            if key == K::plus || key == K::equal {
                self.zoom_in();
                return glib::Propagation::Stop;
            }
            if key == K::minus {
                self.zoom_out();
                return glib::Propagation::Stop;
            }
            if key == K::_0 {
                self.zoom_reset();
                return glib::Propagation::Stop;
            }
            if key == K::m || key == K::M {
                self.jump_next_quickmark();
                return glib::Propagation::Stop;
            }
        }

        if ctrl && alt && (key == K::o || key == K::O) {
            self.call_window(|win| win.focus_other_pane_signal());
            return glib::Propagation::Stop;
        }

        if alt && !ctrl {
            let num = (*key as i64) - (*K::_0 as i64);
            // Only take Alt+digit at the shell prompt; readline, editors and
            // other programs use it themselves.
            if (1..=9).contains(&num) && !self.has_active_process() {
                self.replay_history_number(num);
                return glib::Propagation::Stop;
            }
        }

        // Password prompts disable terminal echo. Never mirror that input in
        // the command shadow, which is used by history and session metadata.
        let echo_on = self.is_echo_on();
        if !echo_on {
            *self.imp().input_shadow.borrow_mut() = String::new();
            *self.imp().shadow_anchor.borrow_mut() = None;
        }

        if key == K::Tab && self.imp().input_shadow.borrow().starts_with('/') {
            self.autocomplete_oxterm();
            return glib::Propagation::Stop;
        }

        if key == K::Tab {
            let shadow = self.imp().input_shadow.borrow().clone();
            if shadow.ends_with(' ') && shadow.trim_end() == "ssh" {
                self.start_history_tab_complete(true);
                return glib::Propagation::Stop;
            }
            if !shadow.trim().is_empty() {
                let now = mono_us();
                let double_tab = {
                    let pending = self.imp().tab_fallback_pending_before.borrow().clone();
                    let time = *self.imp().tab_fallback_pending_time.borrow();
                    pending.is_some()
                        && now - time < 600_000
                        && shadow.trim_end_matches('\t') == pending.as_deref().unwrap_or("")
                };
                if double_tab {
                    *self.imp().tab_fallback_pending_before.borrow_mut() = None;
                    self.start_history_tab_complete(true);
                    return glib::Propagation::Stop;
                } else {
                    *self.imp().tab_fallback_pending_before.borrow_mut() = Some(shadow.clone());
                    *self.imp().tab_fallback_pending_time.borrow_mut() = now;
                }
            }
            // Tab is a completion request, not text in the shell prompt. Keep
            // the shadow aligned with the line that is actually editable.
            return glib::Propagation::Proceed;
        }

        if key == K::Return || key == K::KP_Enter {
            let mut shadow = self.imp().input_shadow.borrow().trim().to_string();
            let real_text = self.get_real_command_text();
            if (shadow.is_empty() && !real_text.is_empty())
                || (!self.is_oxterm_command(&shadow) && self.is_oxterm_command(&real_text))
            {
                shadow = real_text.clone();
            }
            // `?prompt` asks the agent with this pane as context, and `:text`
            // saves a note (`::file.md text` names the file). Both prefixes
            // withdraw the line before the shell sees it, so bash does not
            // report it as a command it cannot find. Only at a shell prompt:
            // the same characters typed into `less`, `vim` or `ssh` belong to
            // that program and must reach it untouched.
            if !self.has_active_process() {
                let typed = if crate::headless::agent::prompt_from_line(&real_text).is_some()
                    || crate::headless::notes_prompt::parse(&real_text).is_some()
                {
                    real_text.as_str()
                } else {
                    shadow.as_str()
                };
                if self.try_agent_prompt(typed) || self.try_note_prompt(typed) {
                    return glib::Propagation::Stop;
                }
            }
            if !shadow.is_empty() {
                let is_oxterm_cmd = self.is_oxterm_command(&shadow);
                if !is_oxterm_cmd {
                    let command = if real_text.is_empty() {
                        shadow.as_str()
                    } else {
                        real_text.as_str()
                    };
                    self.set_remote_command(command, false);
                }
                if settings().get_bool("history_enabled") {
                    let cwd = self.get_cwd();
                    let command = if real_text.is_empty() {
                        shadow.as_str()
                    } else {
                        real_text.as_str()
                    };
                    if is_oxterm_cmd {
                        history().add_async(&shadow, &cwd, -1);
                    } else if !*self.imp().osc133_integration_active.borrow()
                        || self.foreground_process_is_ssh()
                    {
                        history().add_async(command, &cwd, -1);
                    } else {
                        // Shell integration claims this command. Record it
                        // anyway unless its OSC 133 `C` event arrives in time.
                        self.queue_history_fallback(command.to_string(), cwd);
                    }
                }
                *self.imp().shadow_anchor.borrow_mut() = None;
                if is_oxterm_cmd {
                    self.feed_command_bytes(b"\x15");
                }
                if is_oxterm_cmd {
                    if self.dispatch_oxterm_command(&shadow) {
                        // Let the shell redraw its prompt below the output.
                        self.vte().feed_child(b"\r");
                    }
                    *self.imp().input_shadow.borrow_mut() = String::new();
                    return glib::Propagation::Stop;
                }
            }
            *self.imp().input_shadow.borrow_mut() = String::new();
            *self.imp().shadow_anchor.borrow_mut() = None;
            let (_, row) = self.vte().cursor_position();
            self.imp().pending_command_row.set(row + 1);
        }

        if key == K::BackSpace {
            let bs = if self.imp().cached_backspace_binding.borrow().is_empty() {
                settings().get_str("backspace_binding")
            } else {
                self.imp().cached_backspace_binding.borrow().clone()
            };
            if bs == "control-h" {
                self.feed_command_bytes(b"\x08");
            } else if bs == "escape-sequence" {
                self.feed_command_bytes(b"\x1b\x7f");
            } else {
                self.feed_command_bytes(b"\x7f");
            }
            let mut shadow = self.imp().input_shadow.borrow_mut();
            if !shadow.is_empty() {
                shadow.pop();
            }
            return glib::Propagation::Stop;
        }

        if key == K::Delete {
            let dl = if self.imp().cached_delete_binding.borrow().is_empty() {
                settings().get_str("delete_binding")
            } else {
                self.imp().cached_delete_binding.borrow().clone()
            };
            if dl == "ascii-del" {
                self.feed_command_bytes(b"\x7f");
            } else if dl == "control-h" {
                self.feed_command_bytes(b"\x08");
            } else {
                self.feed_command_bytes(b"\x1b[3~");
            }
            return glib::Propagation::Stop;
        }

        let text = event_text(event);
        if echo_on && !text.is_empty() {
            let c = text.chars().next().unwrap();
            if c as u32 >= 0x20 {
                self.imp().input_shadow.borrow_mut().push(c);
            }
        }

        glib::Propagation::Proceed
    }

    fn handle_tmux_prefix_key(&self, event: &gdk::EventKey) -> glib::Propagation {
        let key = event.keyval();
        let text = event_text(event);
        let prefix = settings::tmux_prefix_char();
        let prefix_key = gdk::keys::Key::from_unicode(prefix);
        let prefix_byte = settings::tmux_prefix_byte();
        if key == K::Escape {
            return glib::Propagation::Stop;
        }
        if key == prefix_key || key == prefix_key.to_upper() {
            self.feed_command_bytes(&[prefix_byte]);
        } else if key == K::c || key == K::C {
            self.call_window(|win| win.new_tab_signal());
        } else if key == K::n || key == K::N {
            self.call_window(|win| win.next_tab_signal());
        } else if key == K::p || key == K::P {
            self.call_window(|win| win.prev_tab_signal());
        } else if key == K::o || key == K::O {
            self.call_window(|win| win.focus_other_pane_signal());
        } else if key == K::z || key == K::Z {
            self.call_window(|win| win.toggle_split_zoom_signal());
        } else if text == "=" {
            self.call_window(|win| win.equalize_splits_signal());
        } else if key == K::s || key == K::S || key == K::w || key == K::W {
            self.call_window(|win| win.session_list_signal());
        } else if key == K::x || key == K::X {
            self.call_window(|win| win.close_tab_signal(None));
        } else if text == "%" {
            self.call_window(|win| win.split_signal("vertical"));
        } else if text == "\"" {
            self.call_window(|win| win.split_signal("horizontal"));
        } else if (key == K::d || key == K::D) && self.foreground_process_is_ssh() {
            let seq = [prefix_byte, if key == K::D { b'D' } else { b'd' }];
            self.vte().feed_child(&seq);
        } else if key == K::d || key == K::D {
            self.detach_local_terminal();
        } else if key == K::question {
            self.vte().feed(
                format!(
                    "\r\n\x1b[36mCtrl+{} commands: c new tab, n/p next/previous tab, %/\" split, o other pane, z zoom pane, = equalize, s/w terminal list, d detach, x close, ? help\x1b[0m\r\n",
                    prefix.to_ascii_uppercase()
                )
                .as_bytes(),
            );
        } else {
            // Not one of ours: hand the prefix and this key to the program
            // (emacs, readline, a nested tmux) instead of silently eating both.
            self.feed_command_bytes(&[prefix_byte]);
            return glib::Propagation::Proceed;
        }
        glib::Propagation::Stop
    }

    // ── Lazily built overlays ────────────────────────────────

    /// Build the command bar on first use. It is hidden by default, so there
    /// is no reason to pay for its widgets (entry, list, scroller, frame) in
    /// every terminal tab at startup.
    fn ensure_command_bar(&self) -> bool {
        if self.imp().cmd_entry.borrow().is_some() {
            return true;
        }
        let Some(overlay) = self.imp().overlay.borrow().clone() else {
            return false;
        };

        let cmd_bar_revealer = gtk::Revealer::new();
        cmd_bar_revealer.set_transition_type(gtk::RevealerTransitionType::SlideUp);
        cmd_bar_revealer.set_transition_duration(150);
        cmd_bar_revealer.set_halign(gtk::Align::Fill);
        cmd_bar_revealer.set_valign(gtk::Align::End);
        cmd_bar_revealer.set_vexpand(false);
        cmd_bar_revealer.set_reveal_child(false);
        overlay.add_overlay(&cmd_bar_revealer);
        *self.imp().cmd_bar_revealer.borrow_mut() = Some(cmd_bar_revealer.clone());

        let cmd_bar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        cmd_bar.set_hexpand(true);
        cmd_bar.set_vexpand(false);
        cmd_bar_revealer.add(&cmd_bar);
        *self.imp().cmd_bar.borrow_mut() = Some(cmd_bar.clone());

        let outer_frame = gtk::Frame::new(None);
        outer_frame.set_shadow_type(gtk::ShadowType::EtchedOut);
        outer_frame.set_hexpand(true);
        outer_frame.set_vexpand(false);
        outer_frame.style_context().add_class("command-bar-frame");
        cmd_bar.pack_start(&outer_frame, true, true, 0);

        let inner = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer_frame.add(&inner);

        let cmd_entry = gtk::Entry::new();
        cmd_entry.set_has_frame(false);
        cmd_entry.set_hexpand(true);
        cmd_entry.set_size_request(-1, 36);
        cmd_entry.set_placeholder_text(Some("Type a command or search actions…"));
        let weak = crate::SendWeak::new(self);
        cmd_entry.connect_changed(move |_e| {
            if let Some(t) = weak.upgrade() {
                t.on_cmd_bar_changed();
            }
        });
        let weak = crate::SendWeak::new(self);
        cmd_entry.connect_activate(move |_e| {
            if let Some(t) = weak.upgrade() {
                t.execute_from_bar();
            }
        });
        let weak = crate::SendWeak::new(self);
        cmd_entry.connect_key_press_event(move |_w, ev| {
            if let Some(t) = weak.upgrade() {
                return t.on_cmd_bar_key(ev);
            }
            glib::Propagation::Proceed
        });
        inner.pack_start(&cmd_entry, false, false, 0);
        *self.imp().cmd_entry.borrow_mut() = Some(cmd_entry);

        let cmd_list = gtk::ListBox::new();
        cmd_list.set_selection_mode(gtk::SelectionMode::Single);
        cmd_list.set_vexpand(false);
        let weak = crate::SendWeak::new(self);
        cmd_list.connect_row_activated(move |_l, row| {
            if let Some(t) = weak.upgrade() {
                t.on_cmd_bar_row_activated(row);
            }
        });
        let cmd_scroll =
            gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        cmd_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        cmd_scroll.set_hexpand(true);
        cmd_scroll.set_vexpand(false);
        cmd_scroll.set_propagate_natural_height(true);
        cmd_scroll.set_max_content_height(200);
        cmd_scroll.add(&cmd_list);
        inner.pack_start(&cmd_scroll, true, true, 0);
        *self.imp().cmd_list.borrow_mut() = Some(cmd_list);

        cmd_bar_revealer.show_all();
        cmd_bar_revealer.set_reveal_child(false);
        true
    }

    /// Build the scrollback search bar on first use (Ctrl+Shift+F / menu).
    fn ensure_search_bar(&self) -> bool {
        if self.imp().search_entry.borrow().is_some() {
            return true;
        }
        let Some(overlay) = self.imp().overlay.borrow().clone() else {
            return false;
        };

        let search_revealer = gtk::Revealer::new();
        search_revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        search_revealer.set_transition_duration(150);
        search_revealer.set_halign(gtk::Align::Fill);
        search_revealer.set_valign(gtk::Align::Start);
        search_revealer.set_reveal_child(false);
        overlay.add_overlay(&search_revealer);
        *self.imp().search_revealer.borrow_mut() = Some(search_revealer.clone());

        let search_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        search_box.set_size_request(-1, 32);
        let search_frame = gtk::Frame::new(None);
        search_frame.set_shadow_type(gtk::ShadowType::EtchedOut);
        search_frame.style_context().add_class("command-bar-frame");
        search_frame.add(&search_box);
        search_revealer.add(&search_frame);

        let search_entry = gtk::SearchEntry::new();
        search_entry.set_placeholder_text(Some(
            "Search scrollback (Enter=next, Shift+Enter=prev, Esc=close)...",
        ));
        let weak = crate::SendWeak::new(self);
        search_entry.connect_search_changed(move |_e| {
            if let Some(t) = weak.upgrade() {
                t.do_search();
            }
        });
        let weak = crate::SendWeak::new(self);
        search_entry.connect_key_press_event(move |_w, ev| {
            if let Some(t) = weak.upgrade() {
                return t.on_search_key(ev);
            }
            glib::Propagation::Proceed
        });
        search_box.pack_start(&search_entry, true, true, 0);
        *self.imp().search_entry.borrow_mut() = Some(search_entry);

        let search_label = gtk::Label::new(Some(""));
        search_label.set_halign(gtk::Align::Start);
        search_box.pack_start(&search_label, false, false, 6);
        *self.imp().search_label.borrow_mut() = Some(search_label);

        let search_case_btn = gtk::ToggleButton::with_label("Aa");
        search_case_btn.set_tooltip_text(Some("Match case"));
        let weak = crate::SendWeak::new(self);
        search_case_btn.connect_clicked(move |_b| {
            if let Some(t) = weak.upgrade() {
                t.do_search();
            }
        });
        search_box.pack_start(&search_case_btn, false, false, 0);
        *self.imp().search_case_btn.borrow_mut() = Some(search_case_btn);

        let search_regex_btn = gtk::ToggleButton::with_label(".*");
        search_regex_btn.set_tooltip_text(Some("Regular expression"));
        let weak = crate::SendWeak::new(self);
        search_regex_btn.connect_clicked(move |_b| {
            if let Some(t) = weak.upgrade() {
                t.do_search();
            }
        });
        search_box.pack_start(&search_regex_btn, false, false, 0);
        *self.imp().search_regex_btn.borrow_mut() = Some(search_regex_btn);

        search_revealer.show_all();
        search_revealer.set_reveal_child(false);
        true
    }

    // ── Command bar ──────────────────────────────────────────

    pub fn show_command_bar(&self) {
        *self.imp().palette_connections.borrow_mut() = None;
        if *self.imp().cmd_bar_visible.borrow() {
            return;
        }
        if !self.ensure_command_bar() {
            return;
        }
        *self.imp().cmd_bar_visible.borrow_mut() = true;
        let revealer = self.imp().cmd_bar_revealer.borrow().clone().unwrap();
        revealer.set_reveal_child(true);
        let entry = self.imp().cmd_entry.borrow().clone().unwrap();
        entry.set_text("");
        self.build_cmd_list("");
        entry.grab_focus();
        entry.select_region(-1, -1);
    }

    fn hide_command_bar(&self) {
        *self.imp().cmd_bar_visible.borrow_mut() = false;
        if let Some(revealer) = self.imp().cmd_bar_revealer.borrow().clone() {
            revealer.set_reveal_child(false);
        }
        *self.imp().input_shadow.borrow_mut() = String::new();
        self.vte().grab_focus();
        // Rows are rebuilt on every open; release the widget tree after the
        // activation handler has returned. Reopening before the idle runs is
        // harmless because the visible check skips the clear.
        let weak = crate::SendWeak::new(self);
        glib::idle_add_local_once(move || {
            let Some(term) = weak.upgrade() else {
                return;
            };
            if *term.imp().cmd_bar_visible.borrow() {
                return;
            }
            if let Some(list) = term.imp().cmd_list.borrow().clone() {
                for child in list.children() {
                    list.remove(&child);
                }
            }
            term.imp().cmd_row_map.borrow_mut().clear();
        });
    }

    fn on_cmd_bar_changed(&self) {
        if !self.ensure_command_bar() {
            return;
        }
        let entry = self.imp().cmd_entry.borrow().clone().unwrap();
        self.build_cmd_list(&entry.text());
    }

    fn build_cmd_list(&self, query: &str) {
        if !self.ensure_command_bar() {
            return;
        }
        let list = self.imp().cmd_list.borrow().clone().unwrap();
        for child in list.children() {
            list.remove(&child);
        }
        self.imp().cmd_row_map.borrow_mut().clear();
        let slash_only = query.trim_start().starts_with('/');
        let q = query.trim().trim_start_matches('/').to_string();
        let commands: &[(&str, &str)] = &[
            ("/history [terms | :sql SQL]", "Search command history"),
            (
                "/session export NAME [FILE]",
                "Export a saved session as JSON",
            ),
            ("/session name NAME", "Name the live terminal session"),
            (
                "/snippet [NAME args...]",
                "Expand a saved parameterized snippet",
            ),
            ("/wnotes [-file.md] <text>", "Save timestamped note"),
            ("/onotes [-file.md]", "Open notes in editor"),
            ("/ssh NAME", "Open a saved connection or an SSH host"),
            (
                "/fix [hint]",
                "Ask the agent to diagnose the last failed command",
            ),
            ("/agent [prompt]", "Open the agent pane or ask it something"),
            ("/help", "Show all commands and shortcuts"),
            ("/clear", "Clear the terminal screen"),
            ("/cls", "Clear the terminal screen"),
        ];
        let mut entries: Vec<(i32, u8, usize, String, String, PaletteRow)> = Vec::new();
        let mut order = 0usize;
        for (command, description) in commands {
            let haystack = format!("{} {}", command, description);
            if let Some(score) = crate::headless::text::fuzzy_score(&q, &haystack) {
                entries.push((
                    score,
                    1,
                    order,
                    command.to_string(),
                    description.to_string(),
                    PaletteRow::Command(
                        command.split_whitespace().next().unwrap_or("").to_string(),
                    ),
                ));
                order += 1;
            }
        }
        for action in PALETTE_ACTIONS {
            if slash_only {
                continue;
            }
            let haystack = format!("{} {} {}", action.title, action.detail, action.keys);
            if let Some(score) = crate::headless::text::fuzzy_score(&q, &haystack) {
                let detail = if action.keys.is_empty() {
                    action.detail.to_string()
                } else {
                    format!("{}  ·  {}", action.detail, action.keys)
                };
                entries.push((
                    score,
                    0,
                    order,
                    action.title.to_string(),
                    detail,
                    PaletteRow::Action(action.id.to_string()),
                ));
                order += 1;
            }
        }
        for entry in &crate::extensions::config().palette {
            if slash_only {
                continue;
            }
            let haystack = format!("{} {}", entry.label, entry.detail);
            if let Some(score) = crate::headless::text::fuzzy_score(&q, &haystack) {
                entries.push((
                    score,
                    0,
                    order,
                    entry.label.clone(),
                    entry.detail.clone(),
                    PaletteRow::External(entry.id.clone()),
                ));
                order += 1;
            }
        }
        // Only once something is typed: an empty palette lists actions, and most
        // openings should not read the book and ~/.ssh/config at all.
        if !slash_only && !q.is_empty() {
            for (id, name, summary) in self.palette_connection_rows() {
                let haystack = format!("connect {} {}", name, summary);
                if let Some(score) = crate::headless::text::fuzzy_score(&q, &haystack) {
                    entries.push((
                        score,
                        0,
                        order,
                        format!("Connect to {}", name),
                        summary,
                        PaletteRow::Connection(id),
                    ));
                    order += 1;
                }
            }
        }
        entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let mut first: Option<gtk::ListBoxRow> = None;
        for (_, _, _, label_text, detail_text, row_target) in entries {
            let row = gtk::ListBoxRow::new();
            let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let lbl = gtk::Label::new(None);
            lbl.set_xalign(0.0);
            lbl.set_halign(gtk::Align::Start);
            lbl.set_markup(&format!("<b>{}</b>", glib::markup_escape_text(&label_text)));
            let desc_lbl = gtk::Label::new(None);
            desc_lbl.set_text(&detail_text);
            desc_lbl.set_xalign(0.0);
            desc_lbl.set_halign(gtk::Align::Start);
            desc_lbl.style_context().add_class("dim-label");
            hbox.pack_start(&lbl, false, false, 0);
            hbox.pack_start(&desc_lbl, true, true, 0);
            row.add(&hbox);
            row.show_all();
            self.imp()
                .cmd_row_map
                .borrow_mut()
                .insert(row.as_ptr() as usize, row_target);
            list.add(&row);
            if first.is_none() {
                first = Some(row);
            }
        }
        if let Some(row) = first {
            list.select_row(Some(&row));
        }
    }

    fn on_cmd_bar_row_activated(&self, row: &gtk::ListBoxRow) {
        let target = self
            .imp()
            .cmd_row_map
            .borrow()
            .get(&(row.as_ptr() as usize))
            .cloned();
        match target {
            Some(PaletteRow::Action(id)) => {
                self.hide_command_bar();
                self.run_palette_action(&id);
            }
            Some(PaletteRow::Connection(id)) => {
                self.hide_command_bar();
                self.call_window(|window| window.connect_saved_signal(&id));
            }
            Some(PaletteRow::External(id)) => {
                self.hide_command_bar();
                self.run_external_command(&id);
            }
            Some(PaletteRow::Command(command)) => {
                let entry = self.imp().cmd_entry.borrow().clone().unwrap();
                entry.set_text(&format!("{} ", command));
                entry.set_position(-1);
                entry.grab_focus();
            }
            None => {}
        }
    }

    /// Saved connections for the palette, read at most once per opening.
    fn palette_connection_rows(&self) -> Vec<(String, String, String)> {
        let mut supported = false;
        self.call_window(|window| supported = window.supports_connections());
        if !supported {
            return Vec::new();
        }
        self.imp()
            .palette_connections
            .borrow_mut()
            .get_or_insert_with(|| {
                crate::connections_ui::load_entries()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|entry| {
                        let connection = entry.connection;
                        let summary = connection.summary();
                        (connection.id, connection.name, summary)
                    })
                    .collect()
            })
            .clone()
    }

    fn execute_from_bar(&self) {
        let entry = self.imp().cmd_entry.borrow().clone().unwrap();
        let mut shadow = entry.text().trim().to_string();
        // `?prompt` asks the agent with the context of this pane, mirroring the
        // `/command` prefix for local actions.
        if shadow.starts_with('?') && settings().agent_question_prefix_enabled() {
            if let Some(prompt) = shadow.strip_prefix('?') {
                let prompt = prompt.trim().to_string();
                self.hide_command_bar();
                let term = self.clone();
                if prompt.is_empty() {
                    self.call_window(|win| win.agent_focus_panel());
                } else {
                    self.call_window(move |win| win.agent_prompt(&term, &prompt));
                }
                return;
            }
        }
        // `:text` saves a note and `::file.md text` names the target file,
        // mirroring the same prefixes at the shell prompt.
        if settings().notes_prefix_enabled() {
            if let Some(note) = crate::headless::notes_prompt::parse(&shadow) {
                let (text, filename) = note.into_parts();
                let cwd = self.get_cwd();
                self.hide_command_bar();
                let _ = self.call_window(move |window| {
                    window.note_write(
                        text,
                        filename,
                        crate::notes::NoteContext::from_terminal("command-bar", &cwd),
                    );
                });
                return;
            }
        }
        let selected = {
            let list = self.imp().cmd_list.borrow().clone();
            list.and_then(|list| {
                let row = list.selected_row()?;
                self.imp()
                    .cmd_row_map
                    .borrow()
                    .get(&(row.as_ptr() as usize))
                    .cloned()
            })
        };
        if !shadow.starts_with('/') {
            match selected {
                Some(PaletteRow::Action(id)) => {
                    self.hide_command_bar();
                    self.run_palette_action(&id);
                    return;
                }
                Some(PaletteRow::Connection(id)) => {
                    self.hide_command_bar();
                    self.call_window(|window| window.connect_saved_signal(&id));
                    return;
                }
                Some(PaletteRow::External(id)) => {
                    self.hide_command_bar();
                    self.run_external_command(&id);
                    return;
                }
                Some(PaletteRow::Command(command)) => {
                    shadow = if shadow.is_empty() {
                        command
                    } else {
                        format!("{} {}", command, shadow)
                    };
                }
                None => {}
            }
        }
        if shadow.is_empty() {
            self.hide_command_bar();
            return;
        }
        self.hide_command_bar();
        *self.imp().input_shadow.borrow_mut() = shadow.clone();
        self.execute_oxterm_command(&shadow);
        *self.imp().input_shadow.borrow_mut() = String::new();
    }

    fn run_palette_action(&self, id: &str) {
        match id {
            "new-tab" => {
                self.call_window(|window| window.new_tab_signal());
            }
            "new-window" => {
                self.call_window(|window| window.new_window_signal());
            }
            "close-tab" => {
                self.call_window(|window| window.close_tab_signal(None));
            }
            "close-window" => {
                self.call_window(|window| window.close_window_signal());
            }
            "split-vertical" => {
                self.call_window(|window| window.split_signal("vertical"));
            }
            "split-horizontal" => {
                self.call_window(|window| window.split_signal("horizontal"));
            }
            "toggle-split-zoom" => {
                self.call_window(|window| window.toggle_split_zoom_signal());
            }
            "equalize-splits" => {
                self.call_window(|window| window.equalize_splits_signal());
            }
            "focus-other-pane" => {
                self.call_window(|window| window.focus_other_pane_signal());
            }
            "next-tab" => {
                self.call_window(|window| window.next_tab_signal());
            }
            "prev-tab" => {
                self.call_window(|window| window.prev_tab_signal());
            }
            "rename-tab" => {
                self.call_window(|window| window.rename_tab_signal(self));
            }
            "detach-tab" => {
                self.call_window(|window| window.detach_tab_signal(self));
            }
            "search-scrollback" => self.show_search(),
            "history-search" => self.start_history_search(),
            "hints" => {
                if settings().get_bool("hint_mode_enabled") {
                    self.activate_hints();
                }
            }
            "vi-copy" => {
                if settings().get_bool("vi_copy_mode_enabled") {
                    self.activate_vi_copy();
                }
            }
            "open-pager" => self.open_command_output_in_pager(),
            "copy-output" => self.copy_command_output(),
            "ssh-tunnels" => self.show_ssh_tunnels(),
            "toggle-broadcast" => self.toggle_broadcast_setting(),
            "zoom-in" => self.zoom_in(),
            "zoom-out" => self.zoom_out(),
            "zoom-reset" => self.zoom_reset(),
            "reset-terminal" => {
                self.call_window(|window| window.reset_terminal());
            }
            "reset-clear" => {
                self.call_window(|window| window.reset_and_clear());
            }
            "open-file-manager" => self.open_fm(),
            "session-switcher" => {
                self.call_window(|window| window.session_palette_signal());
            }
            "ssh-picker" => {
                self.call_window(|window| window.ssh_picker_signal());
            }
            "reattach-tab" => {
                self.call_window(|window| window.reattach_signal());
            }
            "connections-panel" => {
                self.call_window(|window| window.connections_panel_signal());
            }
            "tunnel-manager" => {
                self.call_window(|window| window.tunnel_manager_signal());
            }
            "agent-settings" => {
                self.call_window(|window| window.agent_settings());
            }
            _ => {}
        }
    }

    fn run_external_command(&self, id: &str) {
        let config = crate::extensions::config();
        let Some(entry) = config.palette.iter().find(|entry| entry.id == id) else {
            return;
        };
        let label = entry.label.clone();
        let command = entry.command.clone();
        self.call_window(move |window| window.run_external_command_signal(&label, &command));
    }

    fn toggle_broadcast_setting(&self) {
        let current = settings().get_bool("broadcast_input");
        let s = settings();
        let _ = s.set("broadcast_input", serde_json::Value::Bool(!current));
        s.notify_changed();
        let status = if !current { "ON" } else { "OFF" };
        self.vte()
            .feed(format!("\r\n\x1b[33mBroadcast input: {}\x1b[0m\r\n", status).as_bytes());
    }

    fn on_cmd_bar_key(&self, event: &gdk::EventKey) -> glib::Propagation {
        let key = event.keyval();
        if key == K::Escape {
            self.hide_command_bar();
            return glib::Propagation::Stop;
        }
        if key == K::Return || key == K::KP_Enter {
            return glib::Propagation::Proceed;
        }
        let list = self.imp().cmd_list.borrow().clone().unwrap();
        if key == K::Down || key == K::Up {
            let children: Vec<gtk::ListBoxRow> = list
                .children()
                .into_iter()
                .filter_map(|c| c.downcast::<gtk::ListBoxRow>().ok())
                .collect();
            if !children.is_empty() {
                let sel = list.selected_row();
                let idx = sel.map(|r| r.index()).unwrap_or(if key == K::Down {
                    -1
                } else {
                    children.len() as i32
                });
                let n = children.len() as i32;
                let nxt = if key == K::Down {
                    (idx + 1).rem_euclid(n)
                } else {
                    (idx - 1).rem_euclid(n)
                };
                if let Some(row) = children.get(nxt as usize) {
                    list.select_row(Some(row));
                }
            }
            return glib::Propagation::Stop;
        }
        if key == K::Tab {
            let children: Vec<gtk::ListBoxRow> = list
                .children()
                .into_iter()
                .filter_map(|c| c.downcast::<gtk::ListBoxRow>().ok())
                .collect();
            if !children.is_empty() {
                let sel = list.selected_row().unwrap_or_else(|| children[0].clone());
                let target = self
                    .imp()
                    .cmd_row_map
                    .borrow()
                    .get(&(sel.as_ptr() as usize))
                    .cloned();
                match target {
                    Some(PaletteRow::Command(command)) => {
                        let entry = self.imp().cmd_entry.borrow().clone().unwrap();
                        entry.set_text(&format!("{} ", command));
                        entry.set_position(-1);
                    }
                    Some(PaletteRow::Connection(_)) => {}
                    Some(PaletteRow::External(id)) => {
                        if let Some(entry) = crate::extensions::config()
                            .palette
                            .iter()
                            .find(|entry| entry.id == id)
                        {
                            let field = self.imp().cmd_entry.borrow().clone().unwrap();
                            field.set_text(&entry.label);
                            field.set_position(-1);
                        }
                    }
                    Some(PaletteRow::Action(id)) => {
                        if let Some(action) = PALETTE_ACTIONS.iter().find(|action| action.id == id)
                        {
                            let entry = self.imp().cmd_entry.borrow().clone().unwrap();
                            entry.set_text(action.title);
                            entry.set_position(-1);
                        }
                    }
                    None => {}
                }
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    fn execute_oxterm_command(&self, shadow: &str) {
        if !self.is_oxterm_command(shadow) {
            self.vte()
                .feed(b"\r\n\x1b[33mUnknown Oxterm command. Use /help.\x1b[0m\r\n");
            return;
        }
        if settings().get_bool("history_enabled") {
            history().add_async(shadow, &self.get_cwd(), -1);
        }
        self.feed_command_bytes(b"\x15");
        self.dispatch_oxterm_command(shadow);
    }

    /// Run an Oxterm `/command` (shared by the prompt and the command bar).
    /// Returns true when the shell prompt should be redrawn afterwards, i.e.
    /// the command did not hand the terminal to the history picker.
    fn dispatch_oxterm_command(&self, shadow: &str) -> bool {
        let args = || {
            shadow
                .split_once(char::is_whitespace)
                .map_or("", |(_, a)| a)
                .to_string()
        };
        if shadow.starts_with("/history") {
            let args = args();
            if args.trim().eq_ignore_ascii_case("clear") {
                history().clear_async();
                self.vte().feed(b"\r\n\x1b[32mHistory cleared.\x1b[0m\r\n");
                true
            } else {
                self.cmd_history(&args, true);
                false
            }
        } else if shadow.starts_with("/wnotes") {
            self.cmd_wnotes(&args());
            true
        } else if shadow.starts_with("/onotes") {
            self.cmd_onotes(&args());
            true
        } else if shadow.starts_with("/learn") {
            self.cmd_learn(&args());
            true
        } else if shadow.starts_with("/optimize") {
            self.cmd_optimize(&args());
            true
        } else if shadow.starts_with("/session") {
            self.cmd_session(&args());
            true
        } else if shadow.starts_with("/snippet") {
            self.cmd_snippet(&args());
            true
        } else if shadow.starts_with("/ssh") {
            let target = args();
            let target = target.trim();
            if target.is_empty() {
                self.call_window(|window| window.ssh_picker_signal());
            } else {
                self.call_window(|window| window.connect_text_signal(target));
            }
            true
        } else if shadow.starts_with("/fix") {
            let hint = args().trim().to_string();
            let term = self.clone();
            self.call_window(move |window| {
                window.agent_fix(
                    &term,
                    if hint.is_empty() {
                        None
                    } else {
                        Some(hint.as_str())
                    },
                );
            });
            true
        } else if shadow == "/agent" {
            self.call_window(|window| window.agent_focus_panel());
            true
        } else if shadow == "/help" {
            self.cmd_help();
            true
        } else if shadow == "/clear" || shadow == "/cls" {
            self.vte().feed(b"\x1b[H\x1b[2J");
            true
        } else {
            true
        }
    }

    fn autocomplete_oxterm(&self) {
        let shadow = self.imp().input_shadow.borrow().clone();
        if !shadow.starts_with('/') {
            return;
        }
        let rest = &shadow[1..];
        let matches: Vec<&str> = OXTERM_COMMANDS
            .iter()
            .filter(|c| c.starts_with(rest))
            .copied()
            .collect();
        if matches.len() == 1 {
            self.feed_command_bytes(b"\x15");
            let completed = format!("/{} ", matches[0]);
            *self.imp().input_shadow.borrow_mut() = completed.clone();
            self.vte().feed_child(completed.as_bytes());
        } else if matches.len() > 1 {
            let common = common_prefix(&matches);
            if common.len() > rest.len() {
                self.feed_command_bytes(b"\x15");
                let completed = format!("/{}", common);
                *self.imp().input_shadow.borrow_mut() = completed.clone();
                self.vte().feed_child(completed.as_bytes());
            } else {
                self.feed_command_bytes(b"\x15");
                let list = matches
                    .iter()
                    .map(|m| format!("/{}", m))
                    .collect::<Vec<_>>()
                    .join("  ");
                self.vte()
                    .feed(format!("\r\n\x1b[90m{}\x1b[0m\r\n", list).as_bytes());
                let current = self.imp().input_shadow.borrow().clone();
                self.vte().feed_child(current.as_bytes());
            }
        }
    }
}

/// Process names that represent an interactive session on a remote host.
pub(crate) fn is_remote_client(comm: &str) -> bool {
    matches!(comm, "ssh" | "autossh" | "mosh-client")
}

/// Terminal multiplexer clients that use their own Ctrl+B prefix while they
/// hold the pane.
pub(crate) fn is_multiplexer_client(comm: &str) -> bool {
    matches!(comm, "tmux" | "screen")
}

fn proc_children(pid: impl std::fmt::Display) -> Vec<String> {
    std::fs::read_to_string(format!("/proc/{0}/task/{0}/children", pid))
        .map(|c| c.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

fn proc_comm(pid: &str) -> String {
    std::fs::read_to_string(format!("/proc/{}/comm", pid))
        .map(|c| c.trim().to_string())
        .unwrap_or_default()
}

fn proc_cmdline(pid: &str) -> Vec<String> {
    let raw = std::fs::read(format!("/proc/{}/cmdline", pid)).unwrap_or_default();
    let mut args: Vec<String> = raw
        .split(|&b| b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    if args.last().is_some_and(String::is_empty) {
        args.pop();
    }
    args
}

/// See `TerminalBox::get_ssh_target`.
fn remote_session_args(shell_pid: i32) -> Option<Vec<String>> {
    for child in proc_children(shell_pid) {
        match proc_comm(&child).as_str() {
            "ssh" => {
                let args = proc_cmdline(&child);
                if args.len() > 1 {
                    return Some(args[1..].to_vec());
                }
            }
            "autossh" => {
                // Prefer the live ssh child; while autossh is restarting it,
                // fall back to autossh's own arguments minus its options.
                if let Some(ssh) = proc_children(&child)
                    .into_iter()
                    .find(|c| proc_comm(c) == "ssh")
                {
                    let args = proc_cmdline(&ssh);
                    if args.len() > 1 {
                        return Some(args[1..].to_vec());
                    }
                }
                let args = autossh_ssh_args(&proc_cmdline(&child));
                if !args.is_empty() {
                    return Some(args);
                }
            }
            "mosh-client" => {
                if let Some(args) = mosh_ssh_args(&proc_cmdline(&child)) {
                    return Some(args);
                }
            }
            _ => {}
        }
    }
    None
}

/// Strip autossh's own leading options (-M port, -f, -V).
fn autossh_ssh_args(argv: &[String]) -> Vec<String> {
    let mut rest = argv.iter().skip(1).peekable();
    while let Some(arg) = rest.peek() {
        if arg.as_str() == "-M" {
            rest.next();
            rest.next();
        } else if arg.starts_with("-M") || arg.as_str() == "-f" || arg.as_str() == "-V" {
            rest.next();
        } else {
            break;
        }
    }
    rest.cloned().collect()
}

/// mosh execs `mosh-client "-# <original mosh arguments joined by spaces> |"
/// IP PORT`. Rebuild, best effort, the ssh arguments that reach that host:
/// the `--ssh=` command plus the ssh options that follow it, then the host.
fn mosh_ssh_args(argv: &[String]) -> Option<Vec<String>> {
    let joined = argv.iter().find_map(|a| a.strip_prefix("-# "))?;
    let joined = joined.strip_suffix(" |").unwrap_or(joined);
    // ssh options that take a separate value.
    const SSH_VALUE_OPTS: &[&str] = &["-p", "-l", "-i", "-J", "-o", "-F", "-b", "-c", "-m"];
    let mut ssh_args: Vec<String> = Vec::new();
    let mut in_ssh = false;
    let mut tokens = joined.split_whitespace();
    while let Some(token) = tokens.next() {
        if token.starts_with("--ssh=") {
            // The value's first word is the program ("ssh"); its options
            // follow as separate tokens.
            in_ssh = true;
        } else if token == "--" {
            return None;
        } else if token.starts_with('-') {
            let takes_value = SSH_VALUE_OPTS.contains(&token);
            if in_ssh {
                ssh_args.push(token.to_string());
                if takes_value {
                    ssh_args.push(tokens.next()?.to_string());
                }
            } else if token == "-p" || token == "--port" {
                tokens.next(); // mosh's own UDP port
            }
        } else {
            ssh_args.push(token.to_string());
            return Some(ssh_args);
        }
    }
    None
}

fn common_prefix(strings: &[&str]) -> String {
    if strings.is_empty() {
        return String::new();
    }
    let first = strings[0];
    let mut prefix = first.to_string();
    for s in &strings[1..] {
        while !s.starts_with(&prefix) {
            prefix.pop();
            if prefix.is_empty() {
                return prefix;
            }
        }
    }
    prefix
}

fn shell_quote(path: &std::path::Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn mono_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// Debug-only hooks for `tests/gui_lifecycle.rs`: exercise the real Ctrl+R
/// gate and inspect the picker without fabricating a GdkEventKey.
#[cfg(debug_assertions)]
impl TerminalBox {
    pub(crate) fn debug_ctrl_r(&self) -> bool {
        if self.has_active_process() {
            return false;
        }
        self.start_history_search();
        true
    }

    pub(crate) fn debug_history_picker_state(&self) -> (bool, bool, usize, String) {
        (
            *self.imp().history_search_mode.borrow(),
            *self.imp().history_list_display.borrow(),
            self.imp().history_list_results.borrow().len(),
            self.imp().history_search_query.borrow().clone(),
        )
    }
}

#[cfg(test)]
mod command_block_tests {
    use super::*;

    #[test]
    fn only_a_reported_status_moves_the_tab_failure_mark() {
        assert_eq!(failure_mark(Some(0)), FailureMark::Clear);
        assert_eq!(failure_mark(Some(1)), FailureMark::Set);
        assert_eq!(failure_mark(Some(130)), FailureMark::Set);
        assert_eq!(
            failure_mark(None),
            FailureMark::Leave,
            "an unknown status must not clear a failure left by an earlier command"
        );
    }

    fn block(command: &str, finished: bool, exit: i64, duration: i64) -> CommandBlock {
        CommandBlock {
            command: command.to_string(),
            finished,
            exit_code: Some(exit),
            duration_ms: Some(duration),
            ..CommandBlock::default()
        }
    }

    #[test]
    fn sticky_header_summarises_success_and_failure() {
        assert_eq!(
            TerminalBox::sticky_header_text(&block("make -j8", true, 0, 1234)),
            "✓ make -j8  —  1.2s"
        );
        assert_eq!(
            TerminalBox::sticky_header_text(&block("make -j8", true, 2, 65_000)),
            "✗ make -j8  —  exit 2 · 1m 5s"
        );
        assert_eq!(
            TerminalBox::sticky_header_text(&block("", true, 0, 0)),
            "✓ (shell)  —  0ms"
        );
    }

    #[test]
    fn sticky_header_flattens_control_characters() {
        assert_eq!(
            TerminalBox::sticky_header_text(&block("echo\u{1b}[31mred\nnow", true, 0, 10)),
            "✓ echo [31mred now  —  10ms"
        );
    }

    #[test]
    fn repeated_prompt_markers_on_one_row_are_collapsed() {
        let prompt = (3, "prompt".to_string(), Some(0));
        let start = (3, "cmd_start".to_string(), None);
        assert!(should_add_prompt_marker(None, 3), "the first prompt counts");
        assert!(
            !should_add_prompt_marker(Some(&prompt), 3),
            "the same prompt row twice is the startup duplicate"
        );
        assert!(
            should_add_prompt_marker(Some(&prompt), 4),
            "a new prompt on a later row counts"
        );
        assert!(
            should_add_prompt_marker(Some(&start), 3),
            "a prompt after a command on the same row still counts"
        );
    }

    #[test]
    fn sticky_header_admits_an_unknown_status() {
        let mut unknown = block("make -j8", true, 0, 1234);
        unknown.exit_code = None;
        assert_eq!(
            TerminalBox::sticky_header_text(&unknown),
            "? make -j8  —  status unknown · 1.2s"
        );
        assert_eq!(
            TerminalBox::sticky_header_text(&block("make -j8", true, 0, 1234)),
            "✓ make -j8  —  1.2s",
            "a reported success still shows a tick"
        );
    }

    #[test]
    fn sticky_header_marks_a_running_command() {
        let mut running = block("cargo build", false, 0, 0);
        running.started_at = Some(Instant::now());
        let text = TerminalBox::sticky_header_text(&running);
        assert!(text.starts_with("● cargo build  —  running"), "{text}");
    }
}
