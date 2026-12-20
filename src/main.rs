mod editor;
mod judge;
mod kitty;
mod safety;
mod screen;

use anyhow::{bail, Result};
use chrono::Local;
use editor::{EditorCommand, InputToken, PromptEditor};
use judge::{Action, JudgeConfig, JudgeDaemon, JudgeRequest};
use kitty::{KittySession, SessionKind};
use screen::ScreenState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::io::{self, IsTerminal, Read, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_MODEL: &str = "gemini-4-hydrogen-medium";

// Compressed flat-tonal palette (3 semantic accents + neutrals, zero allcaps)
const C_RESET: &str = "\x1b[0m";
const C_BOLD: &str = "\x1b[1m";
const C_INK: &str = "\x1b[38;5;255m";
const C_SUB: &str = "\x1b[38;5;247m";
const C_MUTED: &str = "\x1b[38;5;243m";
const C_FAINT: &str = "\x1b[38;5;239m";
const C_FIELD_BG: &str = "\x1b[48;5;235m";
const C_SEL_BG: &str = "\x1b[48;5;237m";
const C_BLUE: &str = "\x1b[38;5;75m";
const C_GREEN: &str = "\x1b[38;5;71m";
const C_AMBER: &str = "\x1b[38;5;179m";
const C_HELIUM_BG: &str = "\x1b[48;5;22m";
const C_HELIUM_ACTIVE_BG: &str = "\x1b[48;5;28m";
const C_HELIUM_FG: &str = "\x1b[38;5;194m";
const C_HELIUM_DOT: &str = "\x1b[38;5;120m";
const C_NEON_BG: &str = "\x1b[48;5;54m";
const C_NEON_ACTIVE_BG: &str = "\x1b[48;5;91m";
const C_NEON_FG: &str = "\x1b[38;5;225m";
const C_NEON_DOT: &str = "\x1b[38;5;183m";

struct TtyGuard {
    saved_stty: Option<String>,
    alt_screen: bool,
}

impl TtyGuard {
    fn enter(alt_screen: bool) -> Self {
        if !io::stdin().is_terminal() {
            return Self {
                saved_stty: None,
                alt_screen: false,
            };
        }
        let saved = Command::new("stty")
            .arg("-g")
            .stdin(std::process::Stdio::inherit())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

        if saved.is_some() {
            // min 0 time 1 -> kernel blocks up to 100ms on stdin::read, eliminating any extra stdin thread.
            // -ixon -ixoff disables XON/XOFF flow control so Ctrl+S reaches agypilot instead of freezing output.
            let _ = Command::new("stty")
                .args([
                    "-icanon", "-echo", "-isig", "-ixon", "-ixoff", "min", "0", "time", "1",
                ])
                .stdin(std::process::Stdio::inherit())
                .status();
        }
        if alt_screen {
            // Enter alt screen, hide hardware cursor, enable SGR mouse press/drag/release + bracketed paste
            let _ = io::stdout()
                .write_all(b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2004h");
            let _ = io::stdout().flush();
        }
        Self {
            saved_stty: saved,
            alt_screen,
        }
    }

    fn restore(&self) {
        if self.alt_screen {
            let _ = io::stdout()
                .write_all(b"\x1b[?2004l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?25h\x1b[?1049l");
            let _ = io::stdout().flush();
        }
        if let Some(state) = &self.saved_stty {
            let _ = Command::new("stty")
                .arg(state)
                .stdin(std::process::Stdio::inherit())
                .status();
        }
    }
}

impl Drop for TtyGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyEvent {
    None,
    Quit,
    Up,
    Down,
    Left,
    Right,
    NextTab,
    Enter,
    Escape,
    NewTab,
    CloseTab,
    ToggleMode,
    TogglePause,
    ForceEval,
    Refresh,
}

fn parse_key_bytes(slice: &[u8]) -> KeyEvent {
    if slice.is_empty() || slice.starts_with(b"\x1b[<") {
        return KeyEvent::None;
    }
    if slice.contains(&0x03) || slice == b"q" || slice == b"Q" {
        return KeyEvent::Quit;
    }
    // Option+t: ESC+t, Kitty CSI-u (alt=3 or super/alt=9), or macOS dead-key † (U+2020)
    if slice.starts_with(b"\x1bt")
        || slice.windows(8).any(|w| w == b"\x1b[116;3u" || w == b"\x1b[116;9u")
        || slice == "†".as_bytes()
    {
        return KeyEvent::NewTab;
    }
    // Option+w: ESC+w, Kitty CSI-u, or macOS dead-key ∑ (U+2211)
    if slice.starts_with(b"\x1bw")
        || slice.windows(8).any(|w| w == b"\x1b[119;3u" || w == b"\x1b[119;9u")
        || slice == "∑".as_bytes()
    {
        return KeyEvent::CloseTab;
    }
    // Shift+Tab
    if slice.windows(3).any(|w| w == b"\x1b[Z") || slice.windows(6).any(|w| w == b"\x1b[9;2u") {
        return KeyEvent::ToggleMode;
    }
    if slice.starts_with(b"\x1b[A") || slice.starts_with(b"\x1bOA") {
        return KeyEvent::Up;
    }
    if slice.starts_with(b"\x1b[B") || slice.starts_with(b"\x1bOB") {
        return KeyEvent::Down;
    }
    if slice.starts_with(b"\x1b[D") || slice.starts_with(b"\x1bOD") {
        return KeyEvent::Left;
    }
    if slice.starts_with(b"\x1b[C") || slice.starts_with(b"\x1bOC") {
        return KeyEvent::Right;
    }
    if slice == [0x1b] {
        return KeyEvent::Escape;
    }
    if slice == b"\t" {
        return KeyEvent::NextTab;
    }
    if slice.contains(&b'\r') || slice.contains(&b'\n') {
        return KeyEvent::Enter;
    }
    if slice.contains(&b' ') || slice.contains(&b'p') || slice.contains(&b'P') {
        return KeyEvent::TogglePause;
    }
    if slice.contains(&b'e') || slice.contains(&b'E') {
        return KeyEvent::ForceEval;
    }
    if slice.contains(&b'r') || slice.contains(&b'R') {
        return KeyEvent::Refresh;
    }
    KeyEvent::None
}

fn poll_stdin_bytes(is_tty: bool) -> Vec<u8> {
    if !is_tty {
        thread::sleep(Duration::from_millis(100));
        return Vec::new();
    }
    let mut stdin = io::stdin();
    let mut buf = [0u8; 4096];
    match stdin.read(&mut buf) {
        Ok(n) if n > 0 => buf[..n].to_vec(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
fn format_queue_field(input: &str, focused: bool, max_w: usize) -> String {
    let mut ed = PromptEditor::new();
    if !input.is_empty() {
        ed.insert_str(input);
    }
    ed.focused = focused;
    let hint = if input.is_empty() { "" } else { " enter ↵" };
    ed.render_rows(1, 2, max_w, 1, "prompt", hint)
        .into_iter()
        .next()
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PilotMode {
    Complete,
    Approve,
    All,
}

impl PilotMode {
    fn next(self) -> Self {
        match self {
            PilotMode::Complete => PilotMode::Approve,
            PilotMode::Approve => PilotMode::All,
            PilotMode::All => PilotMode::Complete,
        }
    }

    fn label(self) -> &'static str {
        match self {
            PilotMode::Complete => "complete",
            PilotMode::Approve => "approve",
            PilotMode::All => "all",
        }
    }

    fn color(self) -> &'static str {
        match self {
            PilotMode::Complete => C_BLUE,
            PilotMode::Approve => C_GREEN,
            PilotMode::All => C_AMBER,
        }
    }

    fn approvals_only(self) -> bool {
        !matches!(self, PilotMode::Complete)
    }
}

struct Cli {
    to: Option<String>,
    session: Option<String>,
    only: Option<String>,
    goal: Option<String>,
    model: String,
    poll_secs: f64,
    idle_secs: f64,
    cooldown_secs: f64,
    max_steers: usize,
    mode: PilotMode,
    tab_only: bool,
    global: bool,
    dry_run: bool,
    include_all: bool,
    list_only: bool,
    no_bell: bool,
}

fn print_help() {
    println!(
        "{C_BOLD}agypilot{C_RESET} — supervise open kitty/tmux agy & codex sessions

{C_MUTED}usage{C_RESET}
  agypilot [options]

{C_MUTED}options{C_RESET}
  -s, --session <id>      attach to session (win id, %pane, or title/cwd)
    -w, --window <id>     alias for kitty window id / tmux pane

  -g, --goal <text>       pin task goal for steering & relevance

  -o, --only <kind>       filter chooser (agy | codex)

  -t, --to <socket>       kitty rc socket (default: auto)

  -a, --all               include all panes in chooser

  -l, --list              list discovered sessions and exit
    -al                   list all panes

  -A, --approvals-only    approvals only; no idle steering
    -ao                   composite alias

  --mode <mode>           complete | approve | all (default: all)

  --tab                   sync only sessions in current Kitty tab
  -G, --global            sync all Kitty/tmux sessions globally

  -d, --dry-run           log decisions without sending keys
    -dr                   composite alias

  -m, --model <slug>      judge model (default: gemini-4-hydrogen-medium)

  -p, --poll <secs>       poll interval (default: 2.0)

  -i, --idle <secs>       idle threshold before steering (default: 8.0)

  -c, --cooldown <secs>   action cooldown (default: 4.0)

  -M, --max-steers <n>    max consecutive steers before pause (default: 12)
    -ms <n>               composite alias

  -B, --no-bell           disable bell on escalation
    -nb                   composite alias

  -h, --help              show help"
    );
}

fn parse_cli() -> Result<Option<Cli>> {
    let mut cli = Cli {
        to: None,
        session: None,
        only: None,
        goal: None,
        model: DEFAULT_MODEL.to_string(),
        poll_secs: 2.0,
        idle_secs: 8.0,
        cooldown_secs: 4.0,
        max_steers: 12,
        mode: PilotMode::All,
        tab_only: false,
        global: false,
        dry_run: false,
        include_all: false,
        list_only: false,
        no_bell: false,
    };

    let args: Vec<String> = env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next = |i: &mut usize, flag: &str| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing value for {flag}"))
        };
        match a {
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "--to" | "-t" => cli.to = Some(next(&mut i, a)?),
            "--session" | "-s" | "--window" | "-w" => cli.session = Some(next(&mut i, a)?),
            "--only" | "-o" => cli.only = Some(next(&mut i, a)?.to_lowercase()),
            "--goal" | "-g" => cli.goal = Some(next(&mut i, a)?),
            "--model" | "-m" => cli.model = next(&mut i, a)?,
            "--poll" | "-p" => cli.poll_secs = next(&mut i, a)?.parse()?,
            "--idle" | "-i" => cli.idle_secs = next(&mut i, a)?.parse()?,
            "--cooldown" | "-c" => cli.cooldown_secs = next(&mut i, a)?.parse()?,
            "--max-steers" | "-M" | "-ms" => cli.max_steers = next(&mut i, a)?.parse()?,
            "--approvals-only" | "-A" | "-ao" => cli.mode = PilotMode::Approve,
            "--mode" => {
                cli.mode = match next(&mut i, a)?.to_ascii_lowercase().as_str() {
                    "complete" => PilotMode::Complete,
                    "approve" => PilotMode::Approve,
                    "all" => PilotMode::All,
                    other => bail!("unknown mode `{other}` (use complete|approve|all)"),
                };
            }
            "--tab" => cli.tab_only = true,
            "--global" | "-G" => cli.global = true,
            "--dry-run" | "-d" | "-dr" => cli.dry_run = true,
            "--all" | "-a" => cli.include_all = true,
            "--list" | "-l" => cli.list_only = true,
            "--no-bell" | "-B" | "-nb" => cli.no_bell = true,
            other if other.starts_with('-') && !other.starts_with("--") && other.len() > 2 => {
                for ch in other[1..].chars() {
                    match ch {
                        'a' => cli.include_all = true,
                        'l' => cli.list_only = true,
                        'A' => cli.mode = PilotMode::Approve,
                        'd' => cli.dry_run = true,
                        'B' => cli.no_bell = true,
                        'h' => {
                            print_help();
                            return Ok(None);
                        }
                        _ => bail!("unknown argument: {other} (try --help)"),
                    }
                }
            }
            other => bail!("unknown argument: {other} (try --help)"),
        }
        i += 1;
    }

    Ok(Some(cli))
}

fn ts() -> String {
    Local::now().format("%H:%M:%S").to_string()
}

struct LogEntry {
    ts: String,
    tag: &'static str,
    color: &'static str,
    msg: String,
}

#[derive(Debug, Clone, Copy)]
struct ModelPreset {
    label: &'static str,
    slug: &'static str,
}

const MODEL_PRESET_ROWS: [[ModelPreset; 3]; 2] = [
    [
        ModelPreset {
            label: "Helium L",
            slug: "gemini-helium-low",
        },
        ModelPreset {
            label: "Helium M",
            slug: "gemini-helium-medium",
        },
        ModelPreset {
            label: "Helium H",
            slug: "gemini-helium-high",
        },
    ],
    [
        ModelPreset {
            label: "Neon M",
            slug: "gemini-4-neon-medium",
        },
        ModelPreset {
            label: "Neon H",
            slug: "gemini-4-neon-high",
        },
        ModelPreset {
            label: "Neon ExH",
            slug: "gemini-4-neon-xhigh",
        },
    ],
];

#[derive(Debug, Clone)]
struct ModelButtonHitbox {
    row: u16,
    col_start: u16, // 1-based inclusive
    col_end: u16,   // 1-based inclusive
    label: &'static str,
    slug: &'static str,
}

struct SessionTab {
    session: KittySession,
    mode: PilotMode,
    paused: bool,
    evaluating: bool,
    screen_state: ScreenState,
    is_question_prompt: bool,
    has_editor_draft: bool,
    has_image_attachment: bool,
    attachment_summary: Option<String>,
    active_model_slug: Option<String>,
    model_buttons: Vec<ModelButtonHitbox>,
    last_seen_hash: u64,
    last_acted_hash: u64,
    stable_since: Instant,
    last_action_at: Instant,
    last_poll_at: Instant,
    consecutive_steers: usize,
    history: VecDeque<String>,
    latest_prompt: Option<String>,
    sent_count: usize,
    substantial_prompts: Vec<String>,
    prompt_queue: VecDeque<String>,
    editor: PromptEditor,
    response_tail: Vec<String>,
    logs: VecDeque<LogEntry>,
    lost: Option<String>,
}

impl SessionTab {
    fn new(session: KittySession, cli: &Cli, cooldown_dur: Duration, poll_dur: Duration) -> Self {
        Self {
            session,
            mode: cli.mode,
            paused: false,
            evaluating: false,
            screen_state: ScreenState::Working,
            is_question_prompt: false,
            has_editor_draft: false,
            has_image_attachment: false,
            attachment_summary: None,
            active_model_slug: None,
            model_buttons: Vec::new(),
            last_seen_hash: 0,
            last_acted_hash: 0,
            stable_since: Instant::now(),
            last_action_at: Instant::now() - cooldown_dur,
            last_poll_at: Instant::now() - poll_dur,
            consecutive_steers: 0,
            history: VecDeque::with_capacity(8),
            latest_prompt: None,
            sent_count: 0,
            substantial_prompts: Vec::new(),
            prompt_queue: VecDeque::new(),
            editor: PromptEditor::new(),
            response_tail: Vec::new(),
            logs: VecDeque::with_capacity(64),
            lost: None,
        }
    }

    fn key(&self) -> String {
        self.session.session_key()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Chooser,
    Tab(usize),
}

struct CachedPreview {
    state: ScreenState,
    prompt: Option<String>,
    fetched_at: Instant,
}

struct ChooserState {
    sessions: Vec<KittySession>,
    selected: usize,
    scroll_offset: usize,
    previews: HashMap<String, CachedPreview>,
    last_list_refresh: Instant,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn term_size() -> (usize, usize) {
    #[repr(C)]
    struct WinSize {
        ws_row: u16,
        ws_col: u16,
        ws_xpixel: u16,
        ws_ypixel: u16,
    }
    extern "C" {
        fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
    }
    #[cfg(target_os = "macos")]
    const TIOCGWINSZ: std::ffi::c_ulong = 0x4008_7468;
    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: std::ffi::c_ulong = 0x5413;

    let mut ws = WinSize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { ioctl(1, TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        return ((ws.ws_row as usize).max(14), (ws.ws_col as usize).max(28));
    }
    (24, 96)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn term_size() -> (usize, usize) {
    (24, 96)
}

fn kind_color(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Agy => C_BLUE,
        SessionKind::Codex => C_GREEN,
        SessionKind::VmOrTmux | SessionKind::OtherAgent => C_AMBER,
        SessionKind::Shell => C_MUTED,
    }
}

fn state_style(state: ScreenState, paused: bool, evaluating: bool) -> (&'static str, &'static str) {
    if evaluating {
        return (C_BLUE, "judging");
    }
    if paused {
        return (C_AMBER, "paused");
    }
    match state {
        ScreenState::ApprovalPrompt => (C_AMBER, "approval"),
        ScreenState::Working => (C_BLUE, "working"),
        ScreenState::IdleOrPrompt => (C_GREEN, "idle"),
    }
}

fn render_tab_bar(
    frame: &mut String,
    view: ViewMode,
    tabs: &[SessionTab],
    max_w: usize,
) {
    frame.push_str(&format!(" {C_BOLD}{C_INK}agypilot{C_RESET}"));

    if view == ViewMode::Chooser {
        frame.push_str(&format!(" {C_SEL_BG}{C_INK} chooser {C_RESET}"));
    } else {
        frame.push_str(&format!(" {C_MUTED} chooser {C_RESET}"));
    }

    let mut budget = max_w.saturating_sub(18);
    for (idx, tab) in tabs.iter().enumerate() {
        let id = tab.session.short_id();
        let (st_col, st_lbl) = state_style(tab.screen_state, tab.paused, tab.evaluating);
        let entry_plain_len = id.chars().count() + st_lbl.chars().count() + 5;
        if entry_plain_len > budget {
            break;
        }
        budget -= entry_plain_len;
        let is_active = view == ViewMode::Tab(idx);
        if is_active {
            frame.push_str(&format!(
                " {C_SEL_BG}{C_INK} {id} {C_MUTED}· {st_col}{st_lbl}{C_SEL_BG} {C_RESET}"
            ));
        } else {
            frame.push_str(&format!(
                " {C_SUB} {id} {C_MUTED}· {st_col}{st_lbl} {C_RESET}"
            ));
        }
    }
    frame.push_str("\x1b[K\n");
}

fn render_chooser(chooser: &mut ChooserState, tabs: &[SessionTab], view: ViewMode) {
    let (rows, cols) = term_size();
    let max_w = cols.saturating_sub(2);

    let header_rows = 2usize; // tab bar + blank line
    let footer_rows = if cols >= 80 { 2 } else { 3 }; // blank line + 1 or 2 legend lines
    let avail_rows = rows.saturating_sub(header_rows + footer_rows);
    let cells_per_page = (avail_rows / 3).max(1);

    if chooser.sessions.is_empty() {
        chooser.selected = 0;
        chooser.scroll_offset = 0;
    } else {
        chooser.selected = chooser.selected.min(chooser.sessions.len() - 1);
        if chooser.selected < chooser.scroll_offset {
            chooser.scroll_offset = chooser.selected;
        } else if chooser.selected >= chooser.scroll_offset + cells_per_page {
            chooser.scroll_offset = chooser.selected + 1 - cells_per_page;
        }
    }

    let mut frame = String::with_capacity(4096);
    frame.push_str("\x1b[H");
    render_tab_bar(&mut frame, view, tabs, max_w);
    frame.push_str("\x1b[K\n");

    let mut rendered_rows = 0usize;
    if chooser.sessions.is_empty() {
        frame.push_str(&format!(
            " {C_MUTED}{}{C_RESET}\x1b[K\n",
            screen::truncate_clean("no open sessions found (r refresh)", max_w)
        ));
        rendered_rows += 1;
    } else {
        let end = (chooser.scroll_offset + cells_per_page).min(chooser.sessions.len());
        for idx in chooser.scroll_offset..end {
            let s = &chooser.sessions[idx];
            let key = s.session_key();
            let is_sel = idx == chooser.selected;
            let open_tab = tabs.iter().find(|t| t.key() == key);

            let (st_state, prompt_opt) = if let Some(tab) = open_tab {
                (tab.screen_state, tab.latest_prompt.clone())
            } else if let Some(cached) = chooser.previews.get(&key) {
                (cached.state, cached.prompt.clone())
            } else {
                (ScreenState::IdleOrPrompt, None)
            };

            let (st_col, st_lbl) = state_style(
                st_state,
                open_tab.is_some_and(|t| t.paused),
                open_tab.is_some_and(|t| t.evaluating),
            );
            let k_col = kind_color(s.kind);
            let kind_str = s.kind.tag();
            let id_disp = s.short_id();
            let open_badge = if open_tab.is_some() { " open" } else { "" };

            // Cell row 1: fits strictly within `cols` (zero wrapping)
            let prefix_len = 1 + kind_str.chars().count() + 1 + id_disp.chars().count();
            let suffix_len = 3 + st_lbl.chars().count() + open_badge.chars().count();
            let cmd_budget = cols.saturating_sub(prefix_len + suffix_len + 2);
            let cmd = kitty::summarize_cmd(&s.fg_cmdline, &s.window_title);
            let cmd_part = if cmd_budget >= 8 && cmd != kind_str {
                format!(" {}", screen::truncate_clean(&cmd, cmd_budget))
            } else {
                String::new()
            };

            let bg = if is_sel { C_SEL_BG } else { "" };
            let bar = if is_sel {
                format!("{C_BLUE}▌{C_RESET}{bg}")
            } else {
                " ".to_string()
            };
            let title_col = if is_sel { C_INK } else { C_SUB };
            let dir_val_col = if is_sel { C_INK } else { C_SUB };
            let prompt_val_col = if is_sel { C_INK } else { C_SUB };

            frame.push_str(&format!(
                "{bg}{bar}{k_col}{kind_str}{C_RESET}{bg} {C_MUTED}{id_disp}{C_RESET}{bg}{title_col}{cmd_part}{C_RESET}{bg} {C_MUTED}·{C_RESET}{bg} {st_col}{st_lbl}{C_RESET}{bg}{C_BLUE}{open_badge}{C_RESET}{bg}\x1b[K{C_RESET}\n"
            ));

            // Cell row 2: horizontal inline `dir: ...` + `prompt: ...` strictly within `cols`
            let max_dir_w = if cols >= 72 {
                (cols / 3).clamp(18, 30)
            } else {
                (cols / 3).clamp(8, 13)
            };
            let dir_val = screen::shorten_path_clean(&s.cwd, max_dir_w);
            let dir_disp = if cols >= 72 {
                format!("{:<width$}", dir_val, width = max_dir_w)
            } else {
                dir_val
            };
            let used_before_prompt = 1 + 5 + dir_disp.chars().count() + 2 + 8;
            let prompt_w = cols.saturating_sub(used_before_prompt + 1);
            let prompt_raw = prompt_opt
                .as_deref()
                .map(|p| screen::compact_attachment_display(&p.lines().collect::<Vec<_>>().join(" ")))
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    let cmd = kitty::summarize_cmd(&s.fg_cmdline, &s.window_title);
                    if cmd.trim().is_empty() {
                        "awaiting prompt".to_string()
                    } else {
                        cmd
                    }
                });
            let prompt_val = if prompt_w >= 4 {
                screen::truncate_clean(&prompt_raw, prompt_w)
            } else {
                String::new()
            };

            frame.push_str(&format!(
                "{bg} {C_MUTED}dir: {C_RESET}{bg}{dir_val_col}{dir_disp}{C_RESET}{bg}  {C_MUTED}prompt: {C_RESET}{bg}{prompt_val_col}{prompt_val}{C_RESET}{bg}\x1b[K{C_RESET}\n"
            ));

            // Cell row 3: spacer
            frame.push_str("\x1b[K\n");
            rendered_rows += 3;
        }
    }

    for _ in rendered_rows..avail_rows {
        frame.push_str("\x1b[K\n");
    }

    frame.push_str("\x1b[K\n");
    if cols >= 80 {
        frame.push_str(&format!(
            " {C_SUB}↑/↓{C_RESET} {C_MUTED}move{C_RESET}  {C_SUB}enter{C_RESET} {C_MUTED}open{C_RESET}  {C_SUB}option+t{C_RESET} {C_MUTED}new tab{C_RESET}  {C_SUB}option+w{C_RESET} {C_MUTED}close{C_RESET}  {C_SUB}r{C_RESET} {C_MUTED}refresh{C_RESET}  {C_SUB}q{C_RESET} {C_MUTED}quit{C_RESET}\x1b[K\x1b[J"
        ));
    } else {
        frame.push_str(&format!(
            " {C_SUB}↑/↓{C_RESET} {C_MUTED}move{C_RESET}  {C_SUB}enter{C_RESET} {C_MUTED}open{C_RESET}  {C_SUB}r{C_RESET} {C_MUTED}refresh{C_RESET}\x1b[K\n"
        ));
        frame.push_str(&format!(
            " {C_SUB}opt+t{C_RESET} {C_MUTED}new{C_RESET}  {C_SUB}opt+w{C_RESET} {C_MUTED}close{C_RESET}  {C_SUB}q{C_RESET} {C_MUTED}quit{C_RESET}\x1b[K\x1b[J"
        ));
    }

    let mut out = io::stdout();
    let _ = out.write_all(frame.as_bytes());
    let _ = out.flush();
}

fn format_time_entry(entry: &LogEntry, max_chars: usize, faded: bool) -> (String, usize) {
    let prefix = format!("{}  {}  ", entry.ts, entry.tag);
    let prefix_len = prefix.chars().count();
    let msg_budget = max_chars.saturating_sub(prefix_len);
    let msg = if msg_budget > 0 && !entry.msg.is_empty() {
        screen::truncate_clean(&entry.msg, msg_budget)
    } else {
        String::new()
    };
    let plain_len = prefix_len + msg.chars().count();
    let rendered = if faded {
        format!("{C_FAINT}{prefix}{msg}{C_RESET}")
    } else {
        format!(
            "{C_MUTED}{}{C_RESET}  {}{}{C_RESET}  {C_SUB}{msg}{C_RESET}",
            entry.ts, entry.color, entry.tag
        )
    };
    (rendered, plain_len)
}

fn render_tab(tabs: &mut [SessionTab], active_idx: usize, view: ViewMode, cli: &Cli) {
    let (rows, cols) = term_size();
    let max_w = cols.saturating_sub(2);
    let compact = cols < 72 || rows < 28;

    let mut frame = String::with_capacity(3072);
    frame.push_str("\x1b[H");
    let mut top_rows = 0usize;

    render_tab_bar(&mut frame, view, tabs, max_w);
    top_rows += 1;

    let tab = &mut tabs[active_idx];
    let (mode_col, mode_word) = (tab.mode.color(), tab.mode.label());
    let (st_col, st_lbl) = state_style(tab.screen_state, tab.paused, tab.evaluating);

    if !compact {
        let dir_disp = screen::shorten_path_clean(&tab.session.cwd, max_w.saturating_sub(54).max(16));
        let k_col = kind_color(tab.session.kind);
        let dry_str = if cli.dry_run {
            format!(" {C_MUTED}(dry){C_RESET}")
        } else {
            String::new()
        };
        let idle_suffix = if !tab.evaluating
            && !tab.paused
            && tab.mode == PilotMode::Complete
            && tab.screen_state == ScreenState::IdleOrPrompt
        {
            format!(
                " {C_MUTED}({:.0}/{:.0}s){C_RESET}",
                tab.stable_since.elapsed().as_secs_f64().min(cli.idle_secs),
                cli.idle_secs
            )
        } else if !tab.paused
            && tab.mode == PilotMode::All
            && tab.screen_state == ScreenState::ApprovalPrompt
            && tab.is_question_prompt
        {
            format!(
                " {C_AMBER}({:.0}/5s){C_RESET}",
                tab.stable_since.elapsed().as_secs_f64().min(5.0)
            )
        } else {
            String::new()
        };
        frame.push_str(&format!(
            " {k_col}{}{C_RESET} {C_MUTED}{}{C_RESET} {C_MUTED}dir:{C_RESET} {C_INK}{dir_disp}{C_RESET} {C_MUTED}·{C_RESET} {st_col}{st_lbl}{C_RESET}{idle_suffix}{dry_str} {C_MUTED}· steers {}/{} · {}{C_RESET}\x1b[K\n",
            tab.session.kind.tag(),
            tab.session.short_id(),
            tab.consecutive_steers,
            cli.max_steers,
            cli.model
        ));
        top_rows += 1;

        if let Some(goal) = &cli.goal {
            frame.push_str(&format!(
                " {C_MUTED}goal:{C_RESET} {C_SUB}{}{C_RESET}\x1b[K\n",
                screen::truncate_clean(goal, max_w.saturating_sub(7))
            ));
            top_rows += 1;
        }
    }

    frame.push_str("\x1b[K\n");
    top_rows += 1;

    // Reserve bottom area: 1 spacer + 2 model-preset rows + 2 time/mode rows + 1 or 2 legend rows
    let legend_rows = if cols >= 80 { 1 } else { 2 };
    let bottom_rows = 1 + 2 + 2 + legend_rows;
    let middle_rows = rows.saturating_sub(top_rows + bottom_rows);

    // Split middle area into prompt (top half / yellow zone) + 1 divider + response (bottom half / blue zone)
    let body_avail = middle_rows.saturating_sub(1);
    let prompt_block = body_avail / 2;
    let resp_block = body_avail.saturating_sub(prompt_block);
    let prompt_slots = prompt_block.saturating_sub(1).max(1);
    let resp_slots = resp_block.saturating_sub(1).max(1);

    let body_w = max_w.saturating_sub(1).max(16);

    // Yellow zone: prompt + right-aligned `# sent` + substantial multi-word prompts list
    let sent_lbl = format!("{} sent", tab.sent_count);
    let sent_w = sent_lbl.chars().count();
    let header_gap = max_w.saturating_sub(6 + sent_w).max(1);
    frame.push_str(&format!(
        " {C_MUTED}prompt{C_RESET}{}{C_MUTED}{sent_lbl}{C_RESET}\x1b[K\n",
        " ".repeat(header_gap)
    ));
    let prompt_inline = tab
        .latest_prompt
        .as_deref()
        .map(|p| screen::compact_attachment_display(&p.lines().collect::<Vec<_>>().join(" ")))
        .filter(|s| !s.trim().is_empty());
    let latest_norm = prompt_inline
        .as_deref()
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "));
    let prior_substantial: Vec<String> = tab
        .substantial_prompts
        .iter()
        .rev()
        .map(|p| screen::compact_attachment_display(p))
        .filter(|p| latest_norm.as_deref() != Some(p.as_str()))
        .collect();

    let mut prompt_lines = match prompt_inline {
        Some(p) => screen::wrap_clean(&p, body_w),
        None => {
            let fb = tab
                .response_tail
                .last()
                .cloned()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "awaiting prompt".to_string());
            screen::wrap_clean(&fb, body_w)
        }
    };
    // Allocate top rows of prompt zone for the editable prompt field (1..=4 wrapped lines) + queued items below it
    let editor_w = body_w.saturating_sub(2).max(16);
    let max_editor_rows = prompt_slots.saturating_sub(1).clamp(1, 4);
    let editor_rows_alloc = tab.editor.desired_rows(editor_w, max_editor_rows);
    let max_queue_list = prompt_slots.saturating_sub(editor_rows_alloc + 1).min(3);
    let queue_show = tab.prompt_queue.len().min(max_queue_list);
    let queue_reserve = editor_rows_alloc + queue_show;
    let history_slots = prompt_slots.saturating_sub(queue_reserve);

    if prompt_slots > 0 {
        let editor_top_row = (frame.bytes().filter(|&b| b == b'\n').count() + 1) as u16;
        let placeholder = if tab.editor.focused {
            "type or paste prompt…"
        } else {
            "edit agy prompt (click / enter)"
        };
        let suffix_hint = if tab.has_image_attachment {
            if tab.editor.dirty {
                " +img · edit in agy"
            } else {
                " +img · enter ↵"
            }
        } else if tab.editor.dirty {
            " syncing…"
        } else if tab.editor.synced_from_agy {
            " live · enter ↵"
        } else {
            " enter ↵"
        };
        let rows_rendered = tab.editor.render_rows(
            editor_top_row,
            4, // col 1: leading space, cols 2-3: "› ", col 4: first text char
            editor_w,
            editor_rows_alloc,
            placeholder,
            suffix_hint,
        );
        let row_bg = if tab.editor.focused {
            C_SEL_BG
        } else {
            C_FIELD_BG
        };
        let gutter_col = if tab.editor.focused { C_BLUE } else { C_MUTED };
        for (ri, r_line) in rows_rendered.into_iter().enumerate() {
            let gutter = if ri == 0 {
                format!("{gutter_col}› ")
            } else {
                "  ".to_string()
            };
            frame.push_str(&format!("{row_bg} {gutter}{r_line}{row_bg}\x1b[K{C_RESET}\n"));
        }
    }

    for i in 0..queue_show {
        if let Some(q_msg) = tab.prompt_queue.get(i) {
            let line = format!(
                "{C_AMBER}q{}{C_RESET} {C_SUB}{}{C_RESET}",
                i + 1,
                screen::truncate_clean(q_msg, body_w.saturating_sub(4))
            );
            frame.push_str(&format!(" {line}\x1b[K\n"));
        }
    }

    let latest_cap = if !prior_substantial.is_empty() && history_slots > 3 {
        (history_slots / 2).max(2)
    } else {
        history_slots
    };
    if prompt_lines.len() > latest_cap {
        prompt_lines.truncate(latest_cap);
    }
    let prompt_is_none = tab.latest_prompt.is_none();
    let mut rendered_prompt_rows = 0usize;
    if history_slots > 1 {
        frame.push_str("\x1b[K\n");
        rendered_prompt_rows += 1;
    }
    for line in &prompt_lines {
        if rendered_prompt_rows >= history_slots {
            break;
        }
        let col = if prompt_is_none { C_MUTED } else { C_INK };
        frame.push_str(&format!(" {col}{line}{C_RESET}\x1b[K\n"));
        rendered_prompt_rows += 1;
    }

    for p in &prior_substantial {
        if rendered_prompt_rows >= history_slots {
            break;
        }
        let item = format!("· {}", screen::truncate_clean(p, body_w.saturating_sub(2)));
        frame.push_str(&format!(" {C_SUB}{item}{C_RESET}\x1b[K\n"));
        rendered_prompt_rows += 1;
    }
    while rendered_prompt_rows < history_slots {
        frame.push_str("\x1b[K\n");
        rendered_prompt_rows += 1;
    }

    // Divider between prompt and response
    if middle_rows > body_avail {
        frame.push_str("\x1b[K\n");
    }

    // Blue zone: response (single all-lowercase word, anchored to bottom of latest response)
    frame.push_str(&format!(" {C_MUTED}response{C_RESET}\x1b[K\n"));
    let mut wrapped_resp: Vec<String> = Vec::new();
    for raw_line in &tab.response_tail {
        let pieces = screen::wrap_clean(raw_line, body_w);
        wrapped_resp.extend(pieces);
    }
    let resp_empty = wrapped_resp.is_empty();
    let resp_slice: Vec<String> = if resp_empty {
        vec!["empty".to_string()]
    } else {
        let start = wrapped_resp.len().saturating_sub(resp_slots);
        wrapped_resp[start..].to_vec()
    };
    for i in 0..resp_slots {
        if let Some(line) = resp_slice.get(i) {
            let col = if resp_empty { C_MUTED } else { C_SUB };
            frame.push_str(&format!(" {col}{line}{C_RESET}\x1b[K\n"));
        } else {
            frame.push_str("\x1b[K\n");
        }
    }

    // Spacer above the 2 static model-effort rows + 2 time rows
    frame.push_str("\x1b[K\n");

    // 2 clickable rows of 3 static model-effort presets (Helium L/M/H green, Neon M/H/ExH purple)
    tab.model_buttons.clear();
    let pill_w = (cols.saturating_sub(6) / 3).clamp(9, 16);
    for (row_idx, row_presets) in MODEL_PRESET_ROWS.iter().enumerate() {
        let (bg_idle, bg_active, fg_idle, dot_col) = if row_idx == 0 {
            (C_HELIUM_BG, C_HELIUM_ACTIVE_BG, C_HELIUM_FG, C_HELIUM_DOT)
        } else {
            (C_NEON_BG, C_NEON_ACTIVE_BG, C_NEON_FG, C_NEON_DOT)
        };
        let term_row = (frame.bytes().filter(|&b| b == b'\n').count() + 1) as u16;
        frame.push(' ');
        let mut cur_col: u16 = 2; // 1-based column after leading space
        for (i, preset) in row_presets.iter().enumerate() {
            if i > 0 {
                frame.push_str("  ");
                cur_col += 2;
            }
            let is_active = tab.active_model_slug.as_deref() == Some(preset.slug);
            let label_len = preset.label.chars().count();
            let (prefix_w, pad_r) = if pill_w >= label_len + 3 {
                (2usize, pill_w - label_len - 2)
            } else {
                (1usize, pill_w.saturating_sub(label_len + 1))
            };
            let actual_w = (prefix_w + label_len + pad_r) as u16;
            tab.model_buttons.push(ModelButtonHitbox {
                row: term_row,
                col_start: cur_col,
                col_end: cur_col + actual_w.saturating_sub(1),
                label: preset.label,
                slug: preset.slug,
            });
            if is_active {
                let lead = if prefix_w == 2 {
                    format!("{dot_col}• {C_BOLD}{C_INK}")
                } else {
                    format!("{dot_col}•{C_BOLD}{C_INK}")
                };
                frame.push_str(&format!(
                    "{bg_active}{lead}{}{}{C_RESET}",
                    preset.label,
                    " ".repeat(pad_r)
                ));
            } else {
                let lead = " ".repeat(prefix_w);
                frame.push_str(&format!(
                    "{bg_idle}{fg_idle}{lead}{}{}{C_RESET}",
                    preset.label,
                    " ".repeat(pad_r)
                ));
            }
            cur_col += actual_w;
        }
        frame.push_str("\x1b[K\n");
    }

    // Time row 1 (above): last time, faded, to the left
    if let Some(last_entry) = tab.logs.get(1) {
        let (rendered, _) = format_time_entry(last_entry, max_w, true);
        frame.push_str(&format!(" {rendered}\x1b[K\n"));
    } else {
        frame.push_str(&format!(" {C_FAINT}--:--:--{C_RESET}\x1b[K\n"));
    }

    // Time row 2 (in line with mode): this time on left + live single-word mode on right
    let mode_len = mode_word.chars().count();
    let left_budget = max_w.saturating_sub(mode_len + 2);
    let (this_rendered, this_len) = if let Some(cur_entry) = tab.logs.get(0) {
        format_time_entry(cur_entry, left_budget, false)
    } else {
        let now = ts();
        let fallback_msg = if tab.paused { "paused" } else { st_lbl };
        let plain = format!("{now}  {fallback_msg}");
        let clipped = screen::truncate_clean(&plain, left_budget);
        let len = clipped.chars().count();
        let rendered = format!("{C_MUTED}{now}{C_RESET}  {st_col}{fallback_msg}{C_RESET}");
        (rendered, len)
    };
    let gap = cols.saturating_sub(1 + this_len + mode_len + 1).max(1);
    let pad = " ".repeat(gap);
    frame.push_str(&format!(" {this_rendered}{pad}{mode_col}{mode_word}{C_RESET}\x1b[K\n"));

    // Legend row(s) at very bottom (strictly matches `legend_rows` so narrow panes never scroll)
    if tab.editor.focused {
        if cols >= 80 {
            frame.push_str(&format!(
                " {C_SUB}drag/shift+←→{C_RESET} {C_MUTED}select{C_RESET}  {C_SUB}bksp/del{C_RESET} {C_MUTED}delete{C_RESET}  {C_SUB}ctrl+s{C_RESET} {C_MUTED}sync{C_RESET}  {C_SUB}enter{C_RESET} {C_MUTED}send{C_RESET}  {C_SUB}esc{C_RESET} {C_MUTED}done{C_RESET}\x1b[K\x1b[J"
            ));
        } else {
            frame.push_str(&format!(
                " {C_SUB}drag/ctrl+a{C_RESET} {C_MUTED}sel{C_RESET}  {C_SUB}bksp{C_RESET} {C_MUTED}cut{C_RESET}  {C_SUB}ctrl+s{C_RESET} {C_MUTED}sync{C_RESET}\x1b[K\n"
            ));
            frame.push_str(&format!(
                " {C_SUB}enter{C_RESET} {C_MUTED}send{C_RESET}  {C_SUB}esc{C_RESET} {C_MUTED}done{C_RESET}  {C_MUTED}(live → agy){C_RESET}\x1b[K\x1b[J"
            ));
        }
    } else if cols >= 80 {
        frame.push_str(&format!(
            " {C_SUB}click/enter{C_RESET} {C_MUTED}edit prompt{C_RESET}  {C_SUB}shift+tab{C_RESET} {C_MUTED}mode{C_RESET}  {C_SUB}space{C_RESET} {C_MUTED}pause{C_RESET}  {C_SUB}e{C_RESET} {C_MUTED}eval{C_RESET}  {C_SUB}esc{C_RESET} {C_MUTED}chooser{C_RESET}  {C_SUB}q{C_RESET} {C_MUTED}quit{C_RESET}\x1b[K\x1b[J"
        ));
    } else {
        frame.push_str(&format!(
            " {C_SUB}enter{C_RESET} {C_MUTED}edit prompt{C_RESET}  {C_SUB}shift+tab{C_RESET} {C_MUTED}mode{C_RESET}  {C_SUB}space{C_RESET} {C_MUTED}pause{C_RESET}\x1b[K\n"
        ));
        frame.push_str(&format!(
            " {C_SUB}e{C_RESET} {C_MUTED}eval{C_RESET}  {C_SUB}esc{C_RESET} {C_MUTED}chooser{C_RESET}  {C_SUB}q{C_RESET} {C_MUTED}quit{C_RESET}\x1b[K\x1b[J"
        ));
    }

    let mut out = io::stdout();
    let _ = out.write_all(frame.as_bytes());
    let _ = out.flush();
}

fn push_log(
    tab: &mut SessionTab,
    is_tty: bool,
    tag: &'static str,
    color: &'static str,
    msg: String,
) {
    if is_tty {
        if tab.logs.len() >= 60 {
            tab.logs.pop_back();
        }
        tab.logs.push_front(LogEntry {
            ts: ts(),
            tag,
            color,
            msg,
        });
    } else {
        println!(" {C_MUTED}{}{C_RESET}  {color}{:<8}{C_RESET}  {msg}", ts(), tag);
    }
}

fn extract_response_tail(raw_screen: &str) -> Vec<String> {
    let cleaned = screen::strip_ansi(raw_screen);
    let non_empty: Vec<String> = cleaned
        .lines()
        .map(str::trim_end)
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !screen::is_rule_line(t) && !screen::is_volatile_footer(t)
        })
        .map(|l| l.trim_start().to_string())
        .collect();
    let start = non_empty.len().saturating_sub(24);
    non_empty[start..].to_vec()
}

fn discover_filtered_sessions_scoped(
    cli: &Cli,
    include_all: bool,
    scope: kitty::DiscoveryScope,
) -> Result<(Vec<KittySession>, kitty::DiscoveryScope)> {
    let (mut sessions, resolved_scope) =
        kitty::list_sessions_scoped(cli.to.as_deref(), include_all, scope)?;
    if let Some(only) = cli.only.as_deref() {
        sessions.retain(|s| match only {
            "agy" => s.kind == SessionKind::Agy,
            "codex" => s.kind == SessionKind::Codex,
            other => s.kind.tag() == other,
        });
        if sessions.is_empty() && resolved_scope != kitty::DiscoveryScope::Tab {
            bail!("no open `{only}` sessions found");
        }
    }
    Ok((sessions, resolved_scope))
}

fn remove_tab_preserving_view(
    tabs: &mut Vec<SessionTab>,
    rem_idx: usize,
    view: &mut ViewMode,
) -> String {
    let removed = tabs.remove(rem_idx);
    if let ViewMode::Tab(cur) = *view {
        *view = if tabs.is_empty() {
            ViewMode::Chooser
        } else if cur == rem_idx {
            ViewMode::Tab(cur.min(tabs.len() - 1))
        } else if cur > rem_idx {
            ViewMode::Tab(cur - 1)
        } else {
            ViewMode::Tab(cur)
        };
    }
    removed.key()
}

fn resolve_session(sessions: Vec<KittySession>, query: &str) -> Result<KittySession> {
    let q = query.trim();
    if let Some(pos) = sessions.iter().position(|s| {
        s.target_id == q
            || matches!(s.backend, kitty::Backend::Kitty if format!("kitty:{}", s.target_id) == q)
            || matches!(s.backend, kitty::Backend::Tmux if format!("tmux:{}", s.target_id) == q)
    }) {
        return Ok(sessions.into_iter().nth(pos).unwrap());
    }

    let q_lower = q.to_lowercase();
    let matches: Vec<usize> = sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            s.window_title.to_lowercase().contains(&q_lower)
                || s.tab_title.to_lowercase().contains(&q_lower)
                || s.cwd.to_lowercase().contains(&q_lower)
        })
        .map(|(idx, _)| idx)
        .collect();

    match matches.len() {
        1 => Ok(sessions.into_iter().nth(matches[0]).unwrap()),
        0 => bail!("session `{query}` not found"),
        n => {
            let list: Vec<String> = matches
                .iter()
                .take(5)
                .map(|&idx| format!("{} ({})", sessions[idx].target_id, sessions[idx].window_title))
                .collect();
            bail!("session `{query}` matched {n} sessions: {}", list.join(", "))
        }
    }
}

fn open_or_focus_tab(
    tabs: &mut Vec<SessionTab>,
    session: KittySession,
    previews: &HashMap<String, CachedPreview>,
    cli: &Cli,
    cooldown_dur: Duration,
    poll_dur: Duration,
) -> usize {
    let key = session.session_key();
    if let Some(idx) = tabs.iter().position(|t| t.key() == key) {
        return idx;
    }
    let mut tab = SessionTab::new(session, cli, cooldown_dur, poll_dur);
    if let Some(cached) = previews.get(&key) {
        tab.screen_state = cached.state;
        tab.latest_prompt = cached.prompt.clone();
    }
    tabs.push(tab);
    tabs.len() - 1
}

fn refresh_chooser_one_stale(chooser: &mut ChooserState) -> bool {
    let stale_after = Duration::from_secs(2);
    let candidate = chooser.sessions.iter().find(|s| {
        chooser
            .previews
            .get(&s.session_key())
            .is_none_or(|c| c.fetched_at.elapsed() >= stale_after)
    });
    if let Some(s) = candidate.cloned() {
        let key = s.session_key();
        let (state, fetched_prompt) = kitty::fetch_session_summary(&s);
        let prev = chooser.previews.get(&key);
        let prompt = fetched_prompt.or_else(|| prev.and_then(|p| p.prompt.clone()));
        let changed = prev.is_none_or(|p| p.state != state || p.prompt != prompt);
        chooser.previews.insert(
            key,
            CachedPreview {
                state,
                prompt,
                fetched_at: Instant::now(),
            },
        );
        return changed;
    }
    false
}

fn enter_chooser(chooser: &mut ChooserState, cli: &Cli, scope: kitty::DiscoveryScope) {
    if let Ok((fresh, _)) = discover_filtered_sessions_scoped(cli, cli.include_all, scope) {
        chooser.sessions = fresh;
    }
    for cached in chooser.previews.values_mut() {
        cached.fetched_at = Instant::now() - Duration::from_secs(10);
    }
    refresh_chooser_all_initial(chooser);
    chooser.last_list_refresh = Instant::now();
}

fn refresh_chooser_all_initial(chooser: &mut ChooserState) {
    let stale_after = Duration::from_secs(2);
    for s in chooser.sessions.iter().take(12) {
        let key = s.session_key();
        let needs_fetch = chooser
            .previews
            .get(&key)
            .is_none_or(|c| c.fetched_at.elapsed() >= stale_after);
        if needs_fetch {
            let (state, fetched_prompt) = kitty::fetch_session_summary(s);
            let prompt = fetched_prompt
                .or_else(|| chooser.previews.get(&key).and_then(|p| p.prompt.clone()));
            chooser.previews.insert(
                key,
                CachedPreview {
                    state,
                    prompt,
                    fetched_at: Instant::now(),
                },
            );
        }
    }
}

fn record_history(history: &mut VecDeque<String>, entry: String) {
    if history.len() >= 8 {
        history.pop_front();
    }
    history.push_back(entry);
}

fn pull_live_draft_into_editor(tab: &mut SessionTab) {
    if !tab.editor.is_empty() || tab.editor.dirty {
        return;
    }
    if let Ok(raw) = kitty::get_session_text(&tab.session, "screen") {
        let snap = screen::analyze_screen(&raw, None);
        tab.has_editor_draft = snap.has_editor_draft;
        let was_focused = tab.editor.focused;
        tab.editor.focused = false;
        tab.editor
            .sync_from_agy_draft(snap.editor_draft_text.as_deref(), snap.editor_draft_lines);
        tab.editor.focused = was_focused;
    }
}

fn resolve_saved_draft(
    live_draft: Option<&str>,
    editor_text: &str,
    editor_dirty: bool,
) -> Option<String> {
    if editor_dirty {
        let trimmed = editor_text.trim();
        return if trimmed.is_empty() {
            None
        } else {
            Some(editor_text.to_string())
        };
    }
    let live_trimmed = live_draft.map(str::trim).filter(|s| !s.is_empty());
    let ed_trimmed = editor_text.trim();
    match (live_trimmed, ed_trimmed) {
        (Some(live), ed) if !ed.is_empty() => {
            let ed_norm: String = ed.split_whitespace().collect::<Vec<_>>().join(" ");
            let live_norm: String = live.split_whitespace().collect::<Vec<_>>().join(" ");
            if ed_norm == live_norm {
                Some(editor_text.to_string())
            } else {
                Some(live.to_string())
            }
        }
        (Some(live), _) => Some(live.to_string()),
        (None, ed) if !ed.is_empty() => Some(editor_text.to_string()),
        (None, _) => None,
    }
}

fn switch_model_in_place(
    tab: &mut SessionTab,
    label: &'static str,
    slug: &'static str,
    is_tty: bool,
    dry_run: bool,
) {
    let live_snap = kitty::get_session_text(&tab.session, "screen")
        .ok()
        .map(|raw| screen::analyze_screen(&raw, None));

    // Never send /model while agy is in `!` shell-escape mode (it would run as a shell command).
    if live_snap
        .as_ref()
        .and_then(|s| s.editor_draft_text.as_deref())
        .is_some_and(screen::is_bang_prompt_line)
    {
        push_log(
            tab,
            is_tty,
            "model",
            C_AMBER,
            format!("exit ! shell mode before switching to {label}"),
        );
        return;
    }

    // Never send /model while agy holds a binary image attachment chip (clearing would drop it).
    if live_snap.as_ref().is_some_and(|s| s.has_image_attachment) {
        let chip = live_snap
            .as_ref()
            .and_then(|s| s.attachment_summary.as_deref())
            .unwrap_or("image");
        push_log(
            tab,
            is_tty,
            "model",
            C_AMBER,
            format!("{chip} attached in agy — send/remove before switching to {label}"),
        );
        return;
    }

    let had_live_draft = live_snap.as_ref().is_some_and(|s| s.has_editor_draft);
    let saved_draft = resolve_saved_draft(
        live_snap
            .as_ref()
            .and_then(|s| s.editor_draft_text.as_deref()),
        &tab.editor.text,
        tab.editor.dirty,
    );

    if dry_run {
        let note = if saved_draft.is_some() {
            format!("/model {slug} (clear + restore draft)")
        } else {
            format!("/model {slug}")
        };
        push_log(tab, is_tty, "dry-mdl", C_BLUE, note);
        tab.active_model_slug = Some(slug.to_string());
        return;
    }

    let clear_lines = live_snap
        .as_ref()
        .map(|s| s.editor_draft_lines)
        .unwrap_or(0)
        .max(tab.editor.agy_draft_lines)
        .max(1);

    // 1. Clear live agy composer draft before sending /model.
    if had_live_draft {
        if let Err(e) = kitty::replace_session_prompt(&tab.session, "", clear_lines, false) {
            push_log(tab, is_tty, "mdl-err", C_AMBER, format!("clear failed: {e}"));
            return;
        }
        thread::sleep(Duration::from_millis(45));
        let mut still_has_draft = kitty::get_session_text(&tab.session, "screen")
            .ok()
            .is_some_and(|raw| screen::analyze_screen(&raw, None).has_editor_draft);
        if still_has_draft {
            let _ = kitty::replace_session_prompt(&tab.session, "", clear_lines.max(4), false);
            thread::sleep(Duration::from_millis(60));
            still_has_draft = kitty::get_session_text(&tab.session, "screen")
                .ok()
                .is_some_and(|raw| screen::analyze_screen(&raw, None).has_editor_draft);
        }
        if still_has_draft {
            push_log(
                tab,
                is_tty,
                "mdl-err",
                C_AMBER,
                format!("could not clear draft; kept prompt without switching to {label}"),
            );
            return;
        }
    }

    // 2. Send `/model <slug>`.
    let switch_res = kitty::send_session_text_line(&tab.session, &format!("/model {slug}"));
    if switch_res.is_ok() {
        tab.active_model_slug = Some(slug.to_string());
    }

    // 3. Restore saved draft (even if /model failed, try to put the user's draft back).
    let mut restored = false;
    if let Some(ref draft) = saved_draft {
        // Wait briefly for agy to finish processing /model so the restored draft isn't swallowed.
        if switch_res.is_ok() {
            let deadline = Instant::now() + Duration::from_millis(1000);
            thread::sleep(Duration::from_millis(150));
            while Instant::now() < deadline {
                let ready = kitty::get_session_text(&tab.session, "screen")
                    .ok()
                    .is_some_and(|raw| {
                        let snap = screen::analyze_screen(&raw, None);
                        snap.active_model_slug.as_deref() == Some(slug)
                    });
                if ready {
                    break;
                }
                thread::sleep(Duration::from_millis(80));
            }
        }
        match kitty::replace_session_prompt(&tab.session, draft, 1, false) {
            Ok(()) => {
                restored = true;
                if tab.editor.text.trim() != draft.trim() {
                    tab.editor.text = draft.clone();
                    tab.editor.cursor = tab.editor.char_len();
                    tab.editor.clear_selection();
                }
                tab.editor.mark_synced(true, draft.lines().count().max(1));
                tab.editor.sync_grace_until = Some(Instant::now() + Duration::from_millis(1200));
                tab.has_editor_draft = true;
            }
            Err(e) => {
                // Keep the draft safely in agypilot's editor so the user never loses it.
                if tab.editor.text.trim() != draft.trim() {
                    tab.editor.text = draft.clone();
                    tab.editor.cursor = tab.editor.char_len();
                    tab.editor.clear_selection();
                }
                tab.editor.dirty = true;
                tab.editor.last_edit_at = None;
                push_log(
                    tab,
                    is_tty,
                    "mdl-err",
                    C_AMBER,
                    format!("switched but restore failed (kept in editor): {e}"),
                );
            }
        }
    } else if had_live_draft {
        tab.editor.reset_after_send();
        tab.has_editor_draft = false;
    }

    match switch_res {
        Err(e) => {
            push_log(tab, is_tty, "mdl-err", C_AMBER, format!("{e}"));
        }
        Ok(()) => {
            let msg = if restored {
                format!("{label} (/model {slug}) · draft restored")
            } else {
                format!("{label} (/model {slug})")
            };
            push_log(tab, is_tty, "model", C_BLUE, msg);
        }
    }
}

fn sync_editor_to_agy(tab: &mut SessionTab, is_tty: bool, dry_run: bool, log_success: bool) {
    let text = tab.editor.text.clone();
    let clear_lines = tab.editor.agy_draft_lines.max(1);
    if !dry_run {
        let has_live_img = kitty::get_session_text(&tab.session, "screen")
            .ok()
            .is_some_and(|raw| screen::analyze_screen(&raw, None).has_image_attachment);
        if has_live_img {
            tab.has_image_attachment = true;
            tab.editor.last_edit_at = None;
            if log_success {
                push_log(
                    tab,
                    is_tty,
                    "img",
                    C_AMBER,
                    "image attached in agy — edit text in agy (enter submits)".to_string(),
                );
            }
            return;
        }
    }
    if dry_run {
        if log_success {
            push_log(tab, is_tty, "dry-ed", C_BLUE, format!("{:?}", text.trim()));
        }
        tab.editor
            .mark_synced(!text.trim().is_empty(), text.lines().count().max(1));
        tab.has_editor_draft = !text.trim().is_empty();
        return;
    }
    match kitty::replace_session_prompt(&tab.session, &text, clear_lines, false) {
        Err(e) => {
            push_log(tab, is_tty, "ed-err", C_AMBER, format!("{e}"));
            tab.editor.last_edit_at = None;
        }
        Ok(()) => {
            let non_empty = !text.trim().is_empty();
            tab.editor
                .mark_synced(non_empty, text.lines().count().max(1));
            tab.has_editor_draft = non_empty;
            if log_success {
                push_log(
                    tab,
                    is_tty,
                    "edit",
                    C_BLUE,
                    format!("synced to agy ({} chars)", text.trim().chars().count()),
                );
            }
        }
    }
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("transmission") {
        let status = std::process::Command::new("python3")
            .arg("-c")
            .arg(include_str!("../tools/transmission/transmission.py"))
            .args(std::env::args().skip(2))
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }

    let Some(cli) = parse_cli()? else {
        return Ok(());
    };

    let requested_scope = if cli.tab_only {
        kitty::DiscoveryScope::Tab
    } else if cli.global || cli.session.is_some() {
        kitty::DiscoveryScope::Global
    } else {
        kitty::DiscoveryScope::Auto
    };

    let (sessions, active_scope) = discover_filtered_sessions_scoped(
        &cli,
        cli.include_all || (cli.session.is_some() && !cli.tab_only),
        requested_scope,
    )?;

    if cli.list_only {
        for s in &sessions {
            let loc = match s.backend {
                kitty::Backend::Kitty => format!(
                    "kitty:{} ({})",
                    s.target_id,
                    if s.socket.is_empty() { "tty" } else { &s.socket }
                ),
                kitty::Backend::Tmux => format!("tmux:{}", s.target_id),
            };
            println!(
                "{:<28} [{:<7}] dir: {}  cmd: {}",
                loc,
                s.kind.tag(),
                screen::shorten_path_clean(&s.cwd, 44),
                kitty::summarize_cmd(&s.fg_cmdline, &s.window_title)
            );
        }
        return Ok(());
    }

    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let poll_dur = Duration::from_secs_f64(cli.poll_secs.max(0.5));
    let idle_dur = Duration::from_secs_f64(cli.idle_secs.max(2.0));
    let cooldown_dur = Duration::from_secs_f64(cli.cooldown_secs.max(1.0));

    let mut tabs: Vec<SessionTab> = Vec::new();
    let mut view = ViewMode::Chooser;
    let mut chooser = ChooserState {
        sessions,
        selected: 0,
        scroll_offset: 0,
        previews: HashMap::new(),
        last_list_refresh: Instant::now(),
    };

    if let Some(query) = &cli.session {
        if cli.tab_only {
            refresh_chooser_all_initial(&mut chooser);
            for s in chooser.sessions.clone() {
                open_or_focus_tab(
                    &mut tabs,
                    s,
                    &chooser.previews,
                    &cli,
                    cooldown_dur,
                    poll_dur,
                );
            }
            if let Ok(target) = resolve_session(chooser.sessions.clone(), query) {
                let idx = open_or_focus_tab(
                    &mut tabs,
                    target,
                    &chooser.previews,
                    &cli,
                    cooldown_dur,
                    poll_dur,
                );
                view = ViewMode::Tab(idx);
            } else if !tabs.is_empty() {
                view = ViewMode::Tab(0);
            } else {
                return Ok(());
            }
        } else {
            let target = resolve_session(chooser.sessions.clone(), query)?;
            let idx = open_or_focus_tab(
                &mut tabs,
                target,
                &chooser.previews,
                &cli,
                cooldown_dur,
                poll_dur,
            );
            view = ViewMode::Tab(idx);
        }
    } else if !is_tty {
        bail!("--session <id> is required when running non-interactively");
    } else {
        if active_scope == kitty::DiscoveryScope::Tab && chooser.sessions.is_empty() {
            return Ok(());
        }
        refresh_chooser_all_initial(&mut chooser);
        for s in chooser.sessions.clone() {
            open_or_focus_tab(
                &mut tabs,
                s,
                &chooser.previews,
                &cli,
                cooldown_dur,
                poll_dur,
            );
        }
        if !tabs.is_empty() {
            view = ViewMode::Tab(0);
        }
    }

    if !is_tty {
        if let Some(tab) = tabs.first() {
            let mode = cli.mode.label();
            println!(
                "agypilot  {} [{}]  {}  {}  dir: {}",
                tab.session.short_id(),
                tab.session.kind.tag(),
                cli.model,
                mode,
                tab.session.cwd
            );
        }
    }

    let tty_guard = TtyGuard::enter(is_tty);
    // Single background daemon thread dedicated to serial judge model calls
    let daemon = JudgeDaemon::spawn();

    struct InFlight {
        req_id: u64,
        tab_key: String,
        snap: screen::ScreenSnapshot,
        mode: PilotMode,
    }

    let mut next_req_id: u64 = 1;
    let mut in_flight: Option<InFlight> = None;
    let mut force_eval_tab: Option<usize> = None;
    let mut last_idle_sec_rendered: u64 = u64::MAX;
    let mut dirty = true;
    let mut manually_closed: HashSet<String> = HashSet::new();
    let mut saw_other_window_in_tab = is_tty
        && kitty::self_tab_other_window_count(cli.to.as_deref()).is_some_and(|n| n > 0);
    let mut last_tab_check = Instant::now();

    loop {
        // 1. Drain completed decision from the single judge-daemon thread
        if let Some(res) = daemon.try_recv() {
            if let Some(flight) = in_flight.take() {
                if let Some(tab) = tabs.iter_mut().find(|t| t.key() == flight.tab_key) {
                    tab.evaluating = false;
                    if res.id == flight.req_id {
                        if tab.paused
                            || res.snap_hash != tab.last_seen_hash
                            || flight.mode != tab.mode
                        {
                            push_log(
                                tab,
                                is_tty,
                                "stale",
                                C_MUTED,
                                "state changed during eval; discarded".to_string(),
                            );
                        } else {
                            match res.outcome {
                                Err(e) => {
                                    push_log(tab, is_tty, "err", C_AMBER, format!("judge error: {e}"));
                                    tab.last_action_at = Instant::now();
                                }
                                Ok(eval_out) => {
                                    let decision = eval_out.decision;
                                    let dur_note = if eval_out.duration_secs > 0.0 {
                                        format!(" ({:.1}s)", eval_out.duration_secs)
                                    } else {
                                        String::new()
                                    };

                                    let blocked_reason =
                                        if matches!(decision.action, Action::Approve | Action::Keys) {
                                            let recheck = safety::check_approval_safety(
                                                &flight.snap.prompt_excerpt,
                                            );
                                            if recheck.blocked {
                                                Some(recheck.detail.unwrap_or_default())
                                            } else {
                                                None
                                            }
                                        } else {
                                            None
                                        };

                                    // Re-capture live screen right before executing any input action
                                    // so we never submit a half-written draft or interrupt `!` mode
                                    // that the user started typing while the judge was evaluating.
                                    let stale_or_typing = if !matches!(
                                        decision.action,
                                        Action::Wait | Action::Escalate
                                    ) {
                                        match kitty::get_session_text(&tab.session, "screen") {
                                            Ok(live_raw) => {
                                                let live_snap = screen::analyze_screen(&live_raw, None);
                                                if live_snap.has_editor_draft {
                                                    Some("user typing / ! mode active — skipped action")
                                                } else if live_snap.hash != flight.snap.hash {
                                                    Some("screen changed during eval — skipped stale action")
                                                } else {
                                                    None
                                                }
                                            }
                                            Err(_) => None,
                                        }
                                    } else {
                                        None
                                    };

                                    if let Some(reason) = stale_or_typing {
                                        push_log(
                                            tab,
                                            is_tty,
                                            "wait",
                                            C_MUTED,
                                            format!("{reason}{dur_note}"),
                                        );
                                    } else if let Some(detail) = blocked_reason {
                                        push_log(
                                            tab,
                                            is_tty,
                                            "escalate",
                                            C_AMBER,
                                            format!(
                                                "overrode {:?} via hard-gate ({detail}) — waiting for human",
                                                decision.action
                                            ),
                                        );
                                        if !cli.no_bell {
                                            print!("\x07");
                                            let _ = io::stdout().flush();
                                        }
                                        tab.last_acted_hash = flight.snap.hash;
                                    } else {
                                        match decision.action {
                                            Action::Wait => {
                                                push_log(
                                                    tab,
                                                    is_tty,
                                                    "wait",
                                                    C_MUTED,
                                                    format!("{}{dur_note}", decision.reason),
                                                );
                                                tab.last_acted_hash = flight.snap.hash;
                                            }
                                            Action::Escalate => {
                                                push_log(
                                                    tab,
                                                    is_tty,
                                                    "escalate",
                                                    C_AMBER,
                                                    format!(
                                                        "[risk={}] {} — human needed in {}{dur_note}",
                                                        decision.risk,
                                                        decision.reason,
                                                        tab.session.short_id()
                                                    ),
                                                );
                                                if !cli.no_bell {
                                                    print!("\x07");
                                                    let _ = io::stdout().flush();
                                                }
                                                tab.last_acted_hash = flight.snap.hash;
                                            }
                                            Action::Approve => {
                                                let keys = if decision.keys.is_empty() {
                                                    vec!["Return".to_string()]
                                                } else {
                                                    decision.keys.clone()
                                                };
                                                let summary = format!(
                                                    "keys={keys:?} · {}{dur_note}",
                                                    decision.reason
                                                );
                                                if cli.dry_run {
                                                    push_log(tab, is_tty, "dry-ok", C_GREEN, summary);
                                                } else {
                                                    kitty::send_session_keys(&tab.session, &keys)?;
                                                    push_log(tab, is_tty, "approve", C_GREEN, summary);
                                                }
                                                tab.consecutive_steers = 0;
                                                tab.last_acted_hash = flight.snap.hash;
                                                tab.last_action_at = Instant::now();
                                                record_history(
                                                    &mut tab.history,
                                                    format!("[{}] approve: {}", ts(), decision.reason),
                                                );
                                            }
                                            Action::Deny => {
                                                let keys = if decision.keys.is_empty() {
                                                    vec!["Escape".to_string()]
                                                } else {
                                                    decision.keys.clone()
                                                };
                                                let summary = if decision.text.trim().is_empty() {
                                                    format!("keys={keys:?} · {}{dur_note}", decision.reason)
                                                } else {
                                                    format!(
                                                        "keys={keys:?} + redirect {:?} · {}{dur_note}",
                                                        decision.text, decision.reason
                                                    )
                                                };
                                                if cli.dry_run {
                                                    push_log(tab, is_tty, "dry-no", C_AMBER, summary);
                                                } else {
                                                    kitty::send_session_keys(&tab.session, &keys)?;
                                                    if !decision.text.trim().is_empty() {
                                                        thread::sleep(Duration::from_millis(600));
                                                        kitty::send_session_text_line(
                                                            &tab.session,
                                                            &decision.text,
                                                        )?;
                                                    }
                                                    push_log(tab, is_tty, "deny", C_AMBER, summary);
                                                }
                                                tab.last_acted_hash = flight.snap.hash;
                                                tab.last_action_at = Instant::now();
                                                record_history(
                                                    &mut tab.history,
                                                    format!("[{}] deny: {}", ts(), decision.reason),
                                                );
                                            }
                                            Action::Steer => {
                                                if decision.text.trim().is_empty() {
                                                    push_log(
                                                        tab,
                                                        is_tty,
                                                        "wait",
                                                        C_MUTED,
                                                        "empty steer text ignored".to_string(),
                                                    );
                                                    tab.last_acted_hash = flight.snap.hash;
                                                } else if tab.consecutive_steers >= cli.max_steers {
                                                    push_log(
                                                        tab,
                                                        is_tty,
                                                        "escalate",
                                                        C_AMBER,
                                                        format!(
                                                            "reached max steers ({}) — paused",
                                                            cli.max_steers
                                                        ),
                                                    );
                                                    if !cli.no_bell {
                                                        print!("\x07");
                                                        let _ = io::stdout().flush();
                                                    }
                                                    tab.last_acted_hash = flight.snap.hash;
                                                } else {
                                                    let summary = format!(
                                                        "{:?} · {}{dur_note}",
                                                        decision.text.trim(),
                                                        decision.reason
                                                    );
                                                    if cli.dry_run {
                                                        push_log(tab, is_tty, "dry-str", C_BLUE, summary);
                                                    } else {
                                                        kitty::send_session_text_line(
                                                            &tab.session,
                                                            &decision.text,
                                                        )?;
                                                        push_log(tab, is_tty, "steer", C_BLUE, summary);
                                                    }
                                                    tab.consecutive_steers += 1;
                                                    tab.last_acted_hash = flight.snap.hash;
                                                    tab.last_action_at = Instant::now();
                                                    record_history(
                                                        &mut tab.history,
                                                        format!(
                                                            "[{}] steer: {}",
                                                            ts(),
                                                            decision.text.trim()
                                                        ),
                                                    );
                                                }
                                            }
                                            Action::Keys => {
                                                if decision.keys.is_empty() {
                                                    tab.last_acted_hash = flight.snap.hash;
                                                } else {
                                                    let summary = format!(
                                                        "keys={:?} · {}{dur_note}",
                                                        decision.keys, decision.reason
                                                    );
                                                    if cli.dry_run {
                                                        push_log(tab, is_tty, "dry-key", C_BLUE, summary);
                                                    } else {
                                                        kitty::send_session_keys(&tab.session, &decision.keys)?;
                                                        push_log(tab, is_tty, "keys", C_BLUE, summary);
                                                    }
                                                    tab.last_acted_hash = flight.snap.hash;
                                                    tab.last_action_at = Instant::now();
                                                    record_history(
                                                        &mut tab.history,
                                                        format!(
                                                            "[{}] keys {:?}: {}",
                                                            ts(),
                                                            decision.keys,
                                                            decision.reason
                                                        ),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    dirty = true;
                }
            }
        }

        // 2. Refresh discovered sessions periodically & keep Kitty tab <-> agyp synced
        if is_tty {
            if chooser.last_list_refresh.elapsed() >= Duration::from_secs(1) {
                chooser.last_list_refresh = Instant::now();
                let sync_include_all = cli.include_all || (cli.session.is_some() && !cli.tab_only);
                if let Ok((fresh, _)) =
                    discover_filtered_sessions_scoped(&cli, sync_include_all, active_scope)
                {
                    let fresh_by_key: HashMap<String, KittySession> = fresh
                        .iter()
                        .map(|s| (s.session_key(), s.clone()))
                        .collect();

                    // Remove tabs whose session closed, exited back to shell, or left this Kitty tab
                    let mut stale_indices: Vec<usize> = Vec::new();
                    for (idx, t) in tabs.iter_mut().enumerate() {
                        if let Some(updated) = fresh_by_key.get(&t.key()) {
                            t.session = updated.clone();
                        } else {
                            stale_indices.push(idx);
                        }
                    }
                    for &rem_idx in stale_indices.iter().rev() {
                        let removed_key = remove_tab_preserving_view(&mut tabs, rem_idx, &mut view);
                        manually_closed.remove(&removed_key);
                        if in_flight.as_ref().is_some_and(|f| f.tab_key == removed_key) {
                            in_flight = None;
                        }
                        dirty = true;
                    }

                    // Drop stale manually_closed keys for sessions no longer running
                    manually_closed.retain(|k| fresh_by_key.contains_key(k));

                    // Open newly discovered sessions in scope
                    if cli.session.is_none() || cli.tab_only {
                        for s in &fresh {
                            let key = s.session_key();
                            if !manually_closed.contains(&key)
                                && tabs.iter().all(|t| t.key() != key)
                            {
                                let new_idx = open_or_focus_tab(
                                    &mut tabs,
                                    s.clone(),
                                    &chooser.previews,
                                    &cli,
                                    cooldown_dur,
                                    poll_dur,
                                );
                                if tabs.len() == 1 && view == ViewMode::Chooser {
                                    view = ViewMode::Tab(new_idx);
                                }
                                dirty = true;
                            }
                        }
                    }

                    let no_sessions_left = fresh.is_empty();
                    chooser.sessions = fresh;
                    if view == ViewMode::Chooser {
                        dirty = true;
                    }

                    if active_scope == kitty::DiscoveryScope::Tab && no_sessions_left {
                        break;
                    }
                    if cli.session.is_some() && !cli.tab_only && tabs.is_empty() {
                        break;
                    }
                }
            }
            if view == ViewMode::Chooser && refresh_chooser_one_stale(&mut chooser) {
                dirty = true;
            }
            if last_tab_check.elapsed() >= Duration::from_millis(750) {
                last_tab_check = Instant::now();
                if let Some(other_count) = kitty::self_tab_other_window_count(cli.to.as_deref()) {
                    if other_count > 0 {
                        saw_other_window_in_tab = true;
                    } else if saw_other_window_in_tab {
                        break;
                    }
                }
            }
        }

        // 3. Poll all open session tabs & enqueue at most 1 evaluation to the single daemon thread
        let forced_idx = force_eval_tab.take();
        let mut lost_indices: Vec<usize> = Vec::new();
        for idx in 0..tabs.len() {
            let is_forced = forced_idx == Some(idx);
            if tabs[idx].lost.is_some() {
                continue;
            }
            let effective_poll = if tabs[idx].mode == PilotMode::All && !tabs[idx].paused {
                if tabs[idx].screen_state == ScreenState::ApprovalPrompt {
                    poll_dur.min(Duration::from_millis(50))
                } else {
                    poll_dur.min(Duration::from_millis(250))
                }
            } else {
                poll_dur
            };
            if tabs[idx].last_poll_at.elapsed() < effective_poll && !is_forced {
                continue;
            }
            tabs[idx].last_poll_at = Instant::now();

            let raw_screen = match kitty::get_session_text(&tabs[idx].session, "screen") {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("session lost: {e}");
                    tabs[idx].lost = Some(msg.clone());
                    push_log(&mut tabs[idx], is_tty, "lost", C_AMBER, msg);
                    dirty = true;
                    if !is_tty {
                        return Ok(());
                    }
                    lost_indices.push(idx);
                    continue;
                }
            };

            let quick_snap = screen::analyze_screen(&raw_screen, None);
            let screen_changed = quick_snap.hash != tabs[idx].last_seen_hash;
            if screen_changed {
                tabs[idx].last_seen_hash = quick_snap.hash;
                tabs[idx].stable_since = Instant::now();
                if quick_snap.state == ScreenState::Working {
                    tabs[idx].consecutive_steers = 0;
                }
            }

            tabs[idx].screen_state = quick_snap.state;
            tabs[idx].is_question_prompt = quick_snap.is_question_prompt;
            tabs[idx].has_editor_draft = quick_snap.has_editor_draft;
            tabs[idx].has_image_attachment = quick_snap.has_image_attachment;
            tabs[idx].attachment_summary = quick_snap.attachment_summary.clone();
            if quick_snap.active_model_slug.is_some() {
                tabs[idx].active_model_slug = quick_snap.active_model_slug.clone();
            }
            tabs[idx].editor.sync_from_agy_draft(
                quick_snap.editor_draft_text.as_deref(),
                quick_snap.editor_draft_lines,
            );
            tabs[idx].response_tail = extract_response_tail(&raw_screen);
            if screen_changed || tabs[idx].latest_prompt.is_none() || tabs[idx].sent_count == 0 {
                if let Ok(raw_all) = kitty::get_session_text(&tabs[idx].session, "all") {
                    let stats = screen::extract_prompt_stats(&raw_all);
                    if stats.latest.is_some() {
                        tabs[idx].latest_prompt = stats.latest;
                    }
                    if stats.total_sent > 0 {
                        tabs[idx].sent_count = stats.total_sent;
                    }
                    if !stats.substantial.is_empty() {
                        tabs[idx].substantial_prompts = stats.substantial;
                    }
                    let tail = extract_response_tail(&raw_all);
                    if !tail.is_empty() {
                        tabs[idx].response_tail = tail;
                    }
                } else if let Some(p) = screen::extract_latest_prompt(&raw_screen) {
                    tabs[idx].latest_prompt = Some(p);
                }
            }
            dirty = true;

            // Drain user-queued prompts before autonomous idle evaluation
            if in_flight.is_none()
                && !tabs[idx].paused
                && !tabs[idx].editor.dirty
                && !tabs[idx].has_image_attachment
                && quick_snap.state == ScreenState::IdleOrPrompt
                && !quick_snap.has_editor_draft
                && !tabs[idx].prompt_queue.is_empty()
                && tabs[idx].stable_since.elapsed() >= Duration::from_secs(5)
                && tabs[idx].last_action_at.elapsed() >= cooldown_dur
            {
                // Re-check live screen right before draining queue so we never race a draft or image.
                let live_ok = kitty::get_session_text(&tabs[idx].session, "screen")
                    .ok()
                    .map(|raw| screen::analyze_screen(&raw, None))
                    .is_none_or(|s| {
                        !s.has_editor_draft
                            && !s.has_image_attachment
                            && s.state == ScreenState::IdleOrPrompt
                    });
                if !live_ok {
                    continue;
                }
                if let Some(q_msg) = tabs[idx].prompt_queue.pop_front() {
                    let summary = format!("{:?}", q_msg);
                    if cli.dry_run {
                        push_log(&mut tabs[idx], is_tty, "dry-q", C_BLUE, summary);
                    } else if let Err(e) = kitty::send_session_text_line(&tabs[idx].session, &q_msg) {
                        push_log(&mut tabs[idx], is_tty, "q-err", C_AMBER, format!("{e}"));
                        tabs[idx].prompt_queue.push_front(q_msg);
                    } else {
                        push_log(&mut tabs[idx], is_tty, "queue", C_BLUE, summary);
                        tabs[idx].sent_count += 1;
                        tabs[idx].last_action_at = Instant::now();
                        tabs[idx].last_acted_hash = quick_snap.hash;
                        let norm: String = q_msg.split_whitespace().collect::<Vec<_>>().join(" ");
                        if screen::is_substantial_prompt(&norm) {
                            tabs[idx].substantial_prompts.push(norm);
                        }
                        tabs[idx].latest_prompt = Some(q_msg.clone());
                        record_history(&mut tabs[idx].history, format!("[{}] queue: {}", ts(), q_msg));
                    }
                    dirty = true;
                    continue;
                }
            }

            let all_delay = if quick_snap.is_question_prompt {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(250)
            };
            if tabs[idx].mode == PilotMode::All
                && !tabs[idx].paused
                && !tabs[idx].editor.dirty
                && !tabs[idx].has_image_attachment
                && quick_snap.state == ScreenState::ApprovalPrompt
                && !quick_snap.has_editor_draft
                && (quick_snap.hash != tabs[idx].last_acted_hash || is_forced)
                && (is_forced
                    || (tabs[idx].stable_since.elapsed() >= all_delay
                        && tabs[idx].last_action_at.elapsed() >= Duration::from_millis(800)))
            {
                // Re-verify live screen immediately before sending Return in `all` mode
                // so we never submit or queue a prompt the user just started typing.
                if !is_forced {
                    let live_ok = kitty::get_session_text(&tabs[idx].session, "screen")
                        .ok()
                        .map(|raw| screen::analyze_screen(&raw, None))
                        .is_some_and(|s| {
                            !s.has_editor_draft
                                && !s.has_image_attachment
                                && s.state == ScreenState::ApprovalPrompt
                        });
                    if !live_ok {
                        tabs[idx].last_acted_hash = quick_snap.hash;
                        continue;
                    }
                }
                let keys = vec!["Return".to_string()];
                let note = if quick_snap.is_question_prompt {
                    "keys=[\"Return\"] · all mode (5s prompt)"
                } else {
                    "keys=[\"Return\"] · all mode"
                };
                if cli.dry_run {
                    push_log(&mut tabs[idx], is_tty, "dry-all", C_AMBER, note.into());
                } else if let Err(e) = kitty::send_session_keys(&tabs[idx].session, &keys) {
                    push_log(&mut tabs[idx], is_tty, "err", C_AMBER, format!("all approve failed: {e}"));
                } else {
                    push_log(&mut tabs[idx], is_tty, "all-ok", C_AMBER, note.into());
                    tabs[idx].consecutive_steers = 0;
                    tabs[idx].last_action_at = Instant::now();
                    record_history(
                        &mut tabs[idx].history,
                        format!(
                            "[{}] {}",
                            ts(),
                            if quick_snap.is_question_prompt {
                                "all-prompt (5s)"
                            } else {
                                "all-approve"
                            }
                        ),
                    );
                }
                tabs[idx].last_acted_hash = quick_snap.hash;
                dirty = true;
                continue;
            }

            if in_flight.is_none()
                && tabs[idx].mode != PilotMode::All
                && (!tabs[idx].paused || is_forced)
                && (quick_snap.hash != tabs[idx].last_acted_hash || is_forced)
            {
                let stable_for = tabs[idx].stable_since.elapsed();
                let should_eval = if is_forced {
                    true
                } else {
                    match quick_snap.state {
                        ScreenState::ApprovalPrompt => stable_for >= Duration::from_millis(900),
                        ScreenState::IdleOrPrompt => {
                            !quick_snap.has_editor_draft
                                && tabs[idx].mode == PilotMode::Complete
                                && stable_for >= idle_dur
                        }
                        ScreenState::Working => false,
                    }
                };

                if should_eval && (is_forced || tabs[idx].last_action_at.elapsed() >= cooldown_dur) {
                    let raw_all = kitty::get_session_text(&tabs[idx].session, "all").ok();
                    let snap = screen::analyze_screen(&raw_screen, raw_all.as_deref());
                    if let Some(ref all) = raw_all {
                        let stats = screen::extract_prompt_stats(all);
                        if stats.latest.is_some() {
                            tabs[idx].latest_prompt = stats.latest;
                        }
                        if stats.total_sent > 0 {
                        tabs[idx].sent_count = stats.total_sent;
                    }
                        if !stats.substantial.is_empty() {
                            tabs[idx].substantial_prompts = stats.substantial;
                        }
                        tabs[idx].response_tail = extract_response_tail(all);
                    }

                    let safety_verdict = if snap.state == ScreenState::ApprovalPrompt {
                        safety::check_approval_safety(&snap.prompt_excerpt)
                    } else {
                        safety::SafetyVerdict {
                            blocked: false,
                            rule: None,
                            detail: None,
                        }
                    };

                    if safety_verdict.blocked {
                        let reason = safety_verdict
                            .detail
                            .unwrap_or_else(|| "blocked by hard safety gate".to_string());
                        let sid = tabs[idx].session.short_id();
                        push_log(
                            &mut tabs[idx],
                            is_tty,
                            "escalate",
                            C_AMBER,
                            format!(
                                "[hard-gate:{}] {reason} — waiting in {sid}",
                                safety_verdict.rule.unwrap_or("safety")
                            ),
                        );
                        if !cli.no_bell {
                            print!("\x07");
                            let _ = io::stdout().flush();
                        }
                        tabs[idx].last_acted_hash = snap.hash;
                    } else {
                        let req_id = next_req_id;
                        next_req_id += 1;
                        let cfg = JudgeConfig {
                            model: cli.model.clone(),
                            goal: cli.goal.clone(),
                            approvals_only: tabs[idx].mode.approvals_only(),
                            cwd: tabs[idx].session.cwd.clone(),
                            session_kind: tabs[idx].session.kind.tag().to_string(),
                            timeout_secs: 45,
                        };
                        let snap_hash = snap.hash;
                        let req_snap = snap.clone();
                        let tab_key = tabs[idx].key();
                        let req_mode = tabs[idx].mode;
                        let hist_vec: Vec<String> = tabs[idx].history.iter().cloned().collect();
                        if let Err(e) = daemon.submit(JudgeRequest {
                            id: req_id,
                            snap_hash,
                            cfg,
                            snap,
                            history: hist_vec,
                        }) {
                            push_log(&mut tabs[idx], is_tty, "err", C_AMBER, format!("{e}"));
                        } else {
                            in_flight = Some(InFlight {
                                req_id,
                                tab_key,
                                snap: req_snap,
                                mode: req_mode,
                            });
                            tabs[idx].evaluating = true;
                        }
                    }
                    dirty = true;
                }
            }
        }

        if !lost_indices.is_empty() {
            for &rem_idx in lost_indices.iter().rev() {
                let removed_key = remove_tab_preserving_view(&mut tabs, rem_idx, &mut view);
                if in_flight.as_ref().is_some_and(|f| f.tab_key == removed_key) {
                    in_flight = None;
                }
            }
            dirty = true;
            if tabs.is_empty() && manually_closed.is_empty() {
                break;
            }
        }

        // Debounced live sync from agypilot prompt editor -> target agy composer (250ms after edit)
        for tab in &mut tabs {
            if tab.lost.is_none()
                && tab.editor.dirty
                && tab.screen_state != ScreenState::ApprovalPrompt
                && tab
                    .editor
                    .last_edit_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
            {
                sync_editor_to_agy(tab, is_tty, cli.dry_run, false);
                dirty = true;
            }
        }

        // Smooth 1s countdown refresh when viewing an idle tab
        if is_tty {
            if let ViewMode::Tab(idx) = view {
                if let Some(tab) = tabs.get(idx) {
                    if !tab.paused
                        && !tab.evaluating
                        && tab.screen_state == ScreenState::IdleOrPrompt
                    {
                        let cur_sec = tab.stable_since.elapsed().as_secs();
                        if cur_sec != last_idle_sec_rendered {
                            last_idle_sec_rendered = cur_sec;
                            dirty = true;
                        }
                    }
                }
            }
        }

        if is_tty && dirty {
            dirty = false;
            match view {
                ViewMode::Chooser => render_chooser(&mut chooser, &tabs, view),
                ViewMode::Tab(idx) => {
                    if idx < tabs.len() {
                        render_tab(&mut tabs, idx, view, &cli);
                    } else {
                        view = ViewMode::Chooser;
                        render_chooser(&mut chooser, &tabs, view);
                    }
                }
            }
        }

        // 4. Non-blocking / 100ms-timed stdin key + SGR mouse read (single daemon thread total)
        let raw_bytes = poll_stdin_bytes(is_tty);
        let mut key_ev = KeyEvent::None;
        if !raw_bytes.is_empty() {
            if let ViewMode::Tab(idx) = view {
                if idx < tabs.len() {
                    let tokens = editor::parse_input_tokens(&raw_bytes);
                    let has_mouse = tokens.iter().any(|t| matches!(t, InputToken::Mouse(_)));
                    if tabs[idx].editor.focused || has_mouse {
                        for tok in tokens {
                            // Check clickable model-effort preset buttons first on MouseDown
                            if let InputToken::Mouse(mev) = tok {
                                if mev.kind == editor::MouseKind::Down {
                                    if let Some(hit) = tabs[idx]
                                        .model_buttons
                                        .iter()
                                        .find(|b| {
                                            mev.row == b.row
                                                && mev.col >= b.col_start
                                                && mev.col <= b.col_end
                                        })
                                        .cloned()
                                    {
                                        switch_model_in_place(
                                            &mut tabs[idx],
                                            hit.label,
                                            hit.slug,
                                            is_tty,
                                            cli.dry_run,
                                        );
                                        dirty = true;
                                        continue;
                                    }
                                }
                            }
                            // When unfocused, only consume mouse events (click/drag inside prompt field focuses it)
                            if !tabs[idx].editor.focused {
                                if let InputToken::Mouse(mev) = tok {
                                    if mev.kind == editor::MouseKind::Down
                                        && tabs[idx].editor.hit_test(mev.col, mev.row).is_some()
                                    {
                                        pull_live_draft_into_editor(&mut tabs[idx]);
                                    }
                                    if tabs[idx].editor.handle_mouse(mev).is_some() {
                                        dirty = true;
                                    }
                                }
                                continue;
                            }
                            match tabs[idx].editor.apply_token(tok) {
                                EditorCommand::None => {}
                                EditorCommand::Redraw => {
                                    dirty = true;
                                }
                                EditorCommand::Blur => {
                                    if tabs[idx].editor.dirty
                                        && tabs[idx].screen_state != ScreenState::ApprovalPrompt
                                    {
                                        sync_editor_to_agy(&mut tabs[idx], is_tty, cli.dry_run, false);
                                    }
                                    dirty = true;
                                }
                                EditorCommand::Quit => {
                                    key_ev = KeyEvent::Quit;
                                    break;
                                }
                                EditorCommand::PopQueue => {
                                    if let Some(popped) = tabs[idx].prompt_queue.pop_back() {
                                        tabs[idx].editor.insert_str(&popped);
                                    }
                                    dirty = true;
                                }
                                EditorCommand::ApplyToAgy => {
                                    sync_editor_to_agy(&mut tabs[idx], is_tty, cli.dry_run, true);
                                    dirty = true;
                                }
                                EditorCommand::SubmitOrQueue => {
                                    let msg = tabs[idx].editor.text.trim().to_string();
                                    let had_draft = tabs[idx].editor.synced_from_agy
                                        || tabs[idx].has_editor_draft;
                                    // Protect binary image attachment chips in agy from being cleared on submit.
                                    if tabs[idx].has_image_attachment {
                                        if tabs[idx].editor.dirty && !msg.is_empty() {
                                            push_log(
                                                &mut tabs[idx],
                                                is_tty,
                                                "img",
                                                C_AMBER,
                                                "image attached in agy — edit text there or clear local edits to submit".to_string(),
                                            );
                                        } else if cli.dry_run {
                                            push_log(
                                                &mut tabs[idx],
                                                is_tty,
                                                "dry-snd",
                                                C_BLUE,
                                                "Return (submit with image attachment)".to_string(),
                                            );
                                            tabs[idx].editor.reset_after_send();
                                            tabs[idx].editor.focused = false;
                                        } else if let Err(e) = kitty::send_session_keys(
                                            &tabs[idx].session,
                                            &["Return".to_string()],
                                        ) {
                                            push_log(
                                                &mut tabs[idx],
                                                is_tty,
                                                "ed-err",
                                                C_AMBER,
                                                format!("{e}"),
                                            );
                                        } else {
                                            let label = tabs[idx]
                                                .attachment_summary
                                                .clone()
                                                .unwrap_or_else(|| "[image]".to_string());
                                            push_log(
                                                &mut tabs[idx],
                                                is_tty,
                                                "send",
                                                C_BLUE,
                                                format!("{label} {msg}").trim().to_string(),
                                            );
                                            tabs[idx].sent_count += 1;
                                            tabs[idx].last_action_at = Instant::now();
                                            tabs[idx].has_editor_draft = false;
                                            tabs[idx].has_image_attachment = false;
                                            tabs[idx].attachment_summary = None;
                                            tabs[idx].editor.reset_after_send();
                                            tabs[idx].editor.focused = false;
                                        }
                                    } else if msg.is_empty() {
                                        if had_draft
                                            && tabs[idx].screen_state != ScreenState::ApprovalPrompt
                                        {
                                            sync_editor_to_agy(
                                                &mut tabs[idx],
                                                is_tty,
                                                cli.dry_run,
                                                false,
                                            );
                                        }
                                        tabs[idx].editor.focused = false;
                                    } else if tabs[idx].screen_state != ScreenState::ApprovalPrompt
                                        && (had_draft
                                            || tabs[idx].editor.dirty
                                            || (tabs[idx].screen_state == ScreenState::IdleOrPrompt
                                                && tabs[idx].prompt_queue.is_empty()))
                                    {
                                        let clear_lines = tabs[idx].editor.agy_draft_lines.max(1);
                                        if cli.dry_run {
                                            push_log(
                                                &mut tabs[idx],
                                                is_tty,
                                                "dry-snd",
                                                C_BLUE,
                                                format!("{:?}", msg),
                                            );
                                            tabs[idx].editor.reset_after_send();
                                            tabs[idx].editor.focused = false;
                                        } else {
                                            let res = kitty::replace_session_prompt(
                                                &tabs[idx].session,
                                                &msg,
                                                clear_lines,
                                                true,
                                            );
                                            match res {
                                                Err(e) => {
                                                    push_log(
                                                        &mut tabs[idx],
                                                        is_tty,
                                                        "ed-err",
                                                        C_AMBER,
                                                        format!("{e}"),
                                                    );
                                                }
                                                Ok(()) => {
                                                    push_log(
                                                        &mut tabs[idx],
                                                        is_tty,
                                                        "send",
                                                        C_BLUE,
                                                        format!("{:?}", msg),
                                                    );
                                                    tabs[idx].sent_count += 1;
                                                    tabs[idx].last_action_at = Instant::now();
                                                    tabs[idx].has_editor_draft = false;
                                                    let norm: String = msg
                                                        .split_whitespace()
                                                        .collect::<Vec<_>>()
                                                        .join(" ");
                                                    if screen::is_substantial_prompt(&norm) {
                                                        tabs[idx].substantial_prompts.push(norm);
                                                    }
                                                    tabs[idx].latest_prompt = Some(msg.clone());
                                                    record_history(
                                                        &mut tabs[idx].history,
                                                        format!("[{}] send: {}", ts(), msg),
                                                    );
                                                    tabs[idx].editor.reset_after_send();
                                                    tabs[idx].editor.focused = false;
                                                }
                                            }
                                        }
                                    } else {
                                        tabs[idx].prompt_queue.push_back(msg);
                                        tabs[idx].editor.reset_after_send();
                                    }
                                    dirty = true;
                                }
                            }
                        }
                    } else if raw_bytes == b"i" || raw_bytes == b"I" {
                        pull_live_draft_into_editor(&mut tabs[idx]);
                        tabs[idx].editor.focused = true;
                        tabs[idx].editor.cursor = tabs[idx].editor.char_len();
                        tabs[idx].editor.clear_selection();
                        dirty = true;
                    } else {
                        key_ev = parse_key_bytes(&raw_bytes);
                    }
                } else {
                    key_ev = parse_key_bytes(&raw_bytes);
                }
            } else {
                key_ev = parse_key_bytes(&raw_bytes);
            }
        }

        match key_ev {
            KeyEvent::None => {}
            KeyEvent::Quit => break,
            KeyEvent::Up => {
                if view == ViewMode::Chooser && chooser.selected > 0 {
                    chooser.selected -= 1;
                    dirty = true;
                }
            }
            KeyEvent::Down => {
                if view == ViewMode::Chooser && chooser.selected + 1 < chooser.sessions.len() {
                    chooser.selected += 1;
                    dirty = true;
                }
            }
            KeyEvent::Left => {
                view = match view {
                    ViewMode::Chooser => {
                        if tabs.is_empty() {
                            ViewMode::Chooser
                        } else {
                            ViewMode::Tab(tabs.len() - 1)
                        }
                    }
                    ViewMode::Tab(0) => ViewMode::Chooser,
                    ViewMode::Tab(i) => ViewMode::Tab(i - 1),
                };
                dirty = true;
            }
            KeyEvent::Right | KeyEvent::NextTab => {
                view = match view {
                    ViewMode::Chooser => {
                        if tabs.is_empty() {
                            ViewMode::Chooser
                        } else {
                            ViewMode::Tab(0)
                        }
                    }
                    ViewMode::Tab(i) if i + 1 < tabs.len() => ViewMode::Tab(i + 1),
                    ViewMode::Tab(_) => ViewMode::Chooser,
                };
                dirty = true;
            }
            KeyEvent::Enter => {
                if view == ViewMode::Chooser {
                    if let Some(s) = chooser.sessions.get(chooser.selected).cloned() {
                        manually_closed.remove(&s.session_key());
                        let idx = open_or_focus_tab(
                            &mut tabs,
                            s,
                            &chooser.previews,
                            &cli,
                            cooldown_dur,
                            poll_dur,
                        );
                        view = ViewMode::Tab(idx);
                        dirty = true;
                    }
                } else if let ViewMode::Tab(idx) = view {
                    if let Some(tab) = tabs.get_mut(idx) {
                        pull_live_draft_into_editor(tab);
                        tab.editor.focused = true;
                        tab.editor.cursor = tab.editor.char_len();
                        tab.editor.clear_selection();
                        dirty = true;
                    }
                }
            }
            KeyEvent::Escape => {
                if matches!(view, ViewMode::Tab(_)) {
                    view = ViewMode::Chooser;
                    enter_chooser(&mut chooser, &cli, active_scope);
                    dirty = true;
                }
            }
            KeyEvent::NewTab => {
                match view {
                    ViewMode::Tab(_) => {
                        view = ViewMode::Chooser;
                        enter_chooser(&mut chooser, &cli, active_scope);
                    }
                    ViewMode::Chooser => {
                        if let Some(s) = chooser.sessions.get(chooser.selected).cloned() {
                            manually_closed.remove(&s.session_key());
                            let idx = open_or_focus_tab(
                                &mut tabs,
                                s,
                                &chooser.previews,
                                &cli,
                                cooldown_dur,
                                poll_dur,
                            );
                            view = ViewMode::Tab(idx);
                        }
                    }
                }
                dirty = true;
            }
            KeyEvent::CloseTab => {
                match view {
                    ViewMode::Tab(idx) if idx < tabs.len() => {
                        let removed = tabs.remove(idx);
                        manually_closed.insert(removed.key());
                        view = if tabs.is_empty() {
                            ViewMode::Chooser
                        } else if idx >= tabs.len() {
                            ViewMode::Tab(tabs.len() - 1)
                        } else {
                            ViewMode::Tab(idx)
                        };
                        dirty = true;
                    }
                    ViewMode::Chooser => {
                        if let Some(s) = chooser.sessions.get(chooser.selected) {
                            let key = s.session_key();
                            if let Some(pos) = tabs.iter().position(|t| t.key() == key) {
                                let removed = tabs.remove(pos);
                                manually_closed.insert(removed.key());
                                dirty = true;
                            } else if let Some(removed) = tabs.pop() {
                                manually_closed.insert(removed.key());
                                dirty = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            KeyEvent::ToggleMode => {
                if let ViewMode::Tab(idx) = view {
                    if let Some(tab) = tabs.get_mut(idx) {
                        tab.mode = tab.mode.next();
                        tab.last_acted_hash = 0;
                        tab.consecutive_steers = 0;
                        let msg = match tab.mode {
                            PilotMode::Complete => "switched to complete (approvals + steering)".to_string(),
                            PilotMode::Approve => "switched to approve (approvals only)".to_string(),
                            PilotMode::All => "switched to all (instant approvals, 5s prompts)".to_string(),
                        };
                        push_log(tab, is_tty, "mode", tab.mode.color(), msg);
                        dirty = true;
                    }
                }
            }
            KeyEvent::TogglePause => {
                if let ViewMode::Tab(idx) = view {
                    if let Some(tab) = tabs.get_mut(idx) {
                        tab.paused = !tab.paused;
                        let msg = if tab.paused {
                            "paused by user".to_string()
                        } else {
                            "resumed".to_string()
                        };
                        push_log(tab, is_tty, "state", C_AMBER, msg);
                        dirty = true;
                    }
                }
            }
            KeyEvent::ForceEval => {
                if let ViewMode::Tab(idx) = view {
                    if let Some(tab) = tabs.get_mut(idx) {
                        tab.last_acted_hash = 0;
                        force_eval_tab = Some(idx);
                    }
                }
            }
            KeyEvent::Refresh => {
                if view == ViewMode::Chooser {
                    enter_chooser(&mut chooser, &cli, active_scope);
                    dirty = true;
                } else if let ViewMode::Tab(idx) = view {
                    if let Some(tab) = tabs.get_mut(idx) {
                        tab.last_acted_hash = 0;
                        force_eval_tab = Some(idx);
                    }
                }
            }
        }
    }

    drop(tty_guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_option_t_and_option_w_and_nav_keys() {
        assert_eq!(parse_key_bytes(b"\x1bt"), KeyEvent::NewTab);
        assert_eq!(parse_key_bytes("†".as_bytes()), KeyEvent::NewTab);
        assert_eq!(parse_key_bytes(b"\x1bw"), KeyEvent::CloseTab);
        assert_eq!(parse_key_bytes("∑".as_bytes()), KeyEvent::CloseTab);
        assert_eq!(parse_key_bytes(b"\x1b[A"), KeyEvent::Up);
        assert_eq!(parse_key_bytes(b"\x1b[B"), KeyEvent::Down);
        assert_eq!(parse_key_bytes(b"\r"), KeyEvent::Enter);
        assert_eq!(parse_key_bytes(b"\x1b"), KeyEvent::Escape);
    }

    #[test]
    fn time_entry_matches_exact_visible_width() {
        let e = LogEntry {
            ts: "19:00:13".into(),
            tag: "wait",
            color: C_MUTED,
            msg: "task completed cleanly".into(),
        };
        let (rendered, len) = format_time_entry(&e, 26, false);
        let visible = screen::strip_ansi(&rendered);
        assert_eq!(visible.chars().count(), len);
        assert!(len <= 26);
    }

    #[test]
    fn formats_queue_field_empty_and_typed() {
        let empty = screen::strip_ansi(&format_queue_field("", false, 40));
        assert_eq!(empty, "prompt");
        let typed = screen::strip_ansi(&format_queue_field("run tests", true, 40));
        assert_eq!(typed, "run tests  enter ↵");
    }

    #[test]
    fn cycles_pilot_modes_through_all() {
        assert_eq!(PilotMode::Complete.next(), PilotMode::Approve);
        assert_eq!(PilotMode::Approve.next(), PilotMode::All);
        assert_eq!(PilotMode::All.next(), PilotMode::Complete);
        assert_eq!(PilotMode::All.label(), "all");
    }

    #[test]
    fn resolves_saved_draft_for_in_place_model_switch() {
        // Prefers exact local text (preserving newlines) when normalized content matches live screen
        assert_eq!(
            resolve_saved_draft(Some("hello world"), "hello\nworld", false).as_deref(),
            Some("hello\nworld")
        );
        // Prefers dirty local editor edits over stale live screen
        assert_eq!(
            resolve_saved_draft(Some("old draft"), "new draft", true).as_deref(),
            Some("new draft")
        );
        // Honors intentional local clear before debounce sync
        assert_eq!(resolve_saved_draft(Some("stale"), "", true), None);
        // Falls back to live agy draft when local editor is empty/clean
        assert_eq!(
            resolve_saved_draft(Some("typed in agy"), "", false).as_deref(),
            Some("typed in agy")
        );
        // Prefers fresher live agy draft when local editor is clean and differs
        assert_eq!(
            resolve_saved_draft(Some("edited in agy"), "old mirror", false).as_deref(),
            Some("edited in agy")
        );
        assert_eq!(resolve_saved_draft(None, "", false), None);
    }
}
