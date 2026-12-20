use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Kitty,
    Tmux,
}

#[derive(Debug, Clone)]
pub struct KittySession {
    pub backend: Backend,
    pub socket: String, // Kitty socket (empty = TTY) or empty for tmux
    pub target_id: String, // Kitty numeric window id or tmux pane id (%0)
    pub tab_id: u64,
    pub tab_title: String,
    pub window_id: u64,
    pub window_title: String,
    pub cwd: String,
    pub is_focused: bool,
    pub fg_cmdline: String,
    pub kind: SessionKind,
    pub created_at: u64,
    pub last_focused_at: f64,
    pub has_activity: bool,
    pub needs_attention: bool,
    pub tmux_activity: u64,
}

impl KittySession {
    pub fn session_key(&self) -> String {
        match self.backend {
            Backend::Kitty => format!("kitty:{}:{}", self.socket, self.target_id),
            Backend::Tmux => format!("tmux:{}", self.target_id),
        }
    }

    pub fn short_id(&self) -> String {
        match self.backend {
            Backend::Kitty => format!("win:{}", self.target_id),
            Backend::Tmux => format!("pane:{}", self.target_id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SessionKind {
    Agy = 0,
    Codex = 1,
    VmOrTmux = 2,
    OtherAgent = 3,
    Shell = 4,
}

impl SessionKind {
    pub fn tag(self) -> &'static str {
        match self {
            SessionKind::Agy => "agy",
            SessionKind::Codex => "codex",
            SessionKind::VmOrTmux => "vm/tmux",
            SessionKind::OtherAgent => "agent",
            SessionKind::Shell => "shell",
        }
    }
}

#[derive(Debug, Deserialize)]
struct OsWindowRaw {
    #[serde(default)]
    tabs: Vec<TabRaw>,
}

#[derive(Debug, Deserialize)]
struct TabRaw {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    windows: Vec<WindowRaw>,
}

#[derive(Debug, Deserialize)]
struct WindowRaw {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    last_focused_at: f64,
    #[serde(default)]
    has_activity_since_last_focus: bool,
    #[serde(default)]
    needs_attention: bool,
    #[serde(default)]
    foreground_processes: Vec<FgProcRaw>,
}

#[derive(Debug, Deserialize)]
struct FgProcRaw {
    #[serde(default)]
    cmdline: Vec<String>,
    #[serde(default)]
    cwd: String,
}

pub fn discover_sockets(explicit_to: Option<&str>) -> Vec<String> {
    if let Some(to) = explicit_to {
        return vec![to.to_string()];
    }
    let mut sockets: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if let Ok(listen) = env::var("KITTY_LISTEN_ON") {
        let trimmed = listen.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            sockets.push(trimmed.to_string());
        }
    }

    if let Ok(entries) = fs::read_dir("/tmp") {
        let mut found: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with("kitty-rc") || name.starts_with("mykitty") {
                    let full = format!("unix:/tmp/{name}");
                    Some(full)
                } else {
                    None
                }
            })
            .collect();
        found.sort();
        for s in found {
            if seen.insert(s.clone()) {
                sockets.push(s);
            }
        }
    }

    if sockets.is_empty() {
        // Fallback to TTY-based remote control (works when allow_remote_control yes)
        sockets.push(String::new());
    }
    sockets
}

fn kitty_cmd(socket: &str) -> Command {
    let mut cmd = Command::new("kitty");
    cmd.arg("@");
    if !socket.is_empty() {
        cmd.arg("--to").arg(socket);
    }
    cmd
}

fn is_wake_segment(seg: &str) -> bool {
    let mut parts = seg.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let first_base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    if first_base == "kitty-wake" {
        return true;
    }
    if matches!(
        first_base,
        "zsh" | "-zsh" | "bash" | "-bash" | "fish" | "-fish" | "sh" | "-sh" | "login"
    ) {
        if let Some(second) = parts.next() {
            let second_base = Path::new(second)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(second);
            return second_base == "kitty-wake";
        }
    }
    false
}

fn classify_window(title: &str, tab_title: &str, fg_cmdline: &str) -> SessionKind {
    // Strip sleeping kitty-wake wrapper segments while keeping active child processes (e.g. awake agy)
    let active_cmd_owned: String = fg_cmdline
        .split(" | ")
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && !is_wake_segment(seg))
        .collect::<Vec<_>>()
        .join(" | ");
    let low_cmd = active_cmd_owned.to_lowercase();
    let low_title = format!("{title} {tab_title}").to_lowercase();

    let has_bin = |names: &[&str]| {
        low_cmd.split_whitespace().any(|tok| {
            let base = Path::new(tok)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(tok);
            names.contains(&base)
        })
    };

    // Never classify agypilot itself, agyl launcher, plain shells, or headless judge subprocesses as target sessions
    if has_bin(&["agypilot", "agyp", "agyl"])
        || (low_cmd.contains("--disable-slash-commands") && low_cmd.contains("you are agypilot"))
        || (low_title.contains("agypilot") && !has_bin(&["agy", "codex"]))
    {
        return SessionKind::Shell;
    }

    let first_bin = low_cmd
        .split_whitespace()
        .next()
        .and_then(|t| Path::new(t).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let is_plain_shell = !low_cmd.contains(" | ")
        && matches!(first_bin, "zsh" | "-zsh" | "bash" | "-bash" | "fish" | "-fish" | "sh");
    if is_plain_shell {
        return SessionKind::Shell;
    }

    let title_has_agy = low_cmd.trim().is_empty()
        && fg_cmdline.trim().is_empty()
        && title
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == "agy" || w == "antigravity");

    if has_bin(&["agy", "agym"])
        || low_cmd.contains("antigravity-cli")
        || title_has_agy
    {
        return SessionKind::Agy;
    }
    if has_bin(&["codex", "codex-cli"])
        || low_cmd.contains("/.codex/")
        || low_cmd.contains("codexcli")
        || low_title.contains("codex")
    {
        return SessionKind::Codex;
    }
    if low_cmd.contains("limactl") || low_cmd.contains("tmux") || low_cmd.contains("ssh ") {
        return SessionKind::VmOrTmux;
    }
    if has_bin(&["claude"]) || low_cmd.contains("/.claude/") {
        return SessionKind::OtherAgent;
    }
    SessionKind::Shell
}

fn query_os_windows(sock: &str) -> Result<Vec<OsWindowRaw>> {
    let mut cmd = kitty_cmd(sock);
    cmd.arg("ls");
    let output = cmd.output().context("failed to invoke kitty")?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if err.is_empty() {
            bail!("kitty @ ls exited with {}", output.status);
        }
        bail!("{err}");
    }
    serde_json::from_slice(&output.stdout).context("invalid kitty @ ls JSON")
}

pub fn self_tab_other_window_count(explicit_to: Option<&str>) -> Option<usize> {
    let self_wid: u64 = env::var("KITTY_WINDOW_ID").ok()?.parse().ok()?;
    for sock in discover_sockets(explicit_to) {
        let Ok(os_wins) = query_os_windows(&sock) else {
            continue;
        };
        for os_win in os_wins {
            for tab in os_win.tabs {
                if tab.windows.iter().any(|w| w.id == self_wid) {
                    return Some(tab.windows.iter().filter(|w| w.id != self_wid).count());
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryScope {
    Auto,
    Tab,
    Global,
}

pub fn list_sessions_scoped(
    explicit_to: Option<&str>,
    include_all: bool,
    scope: DiscoveryScope,
) -> Result<(Vec<KittySession>, DiscoveryScope)> {
    let self_wid: Option<u64> = env::var("KITTY_WINDOW_ID")
        .ok()
        .and_then(|s| s.parse().ok());

    let sockets = discover_sockets(explicit_to);
    let mut sessions = Vec::new();
    let mut seen_win: HashSet<(String, u64)> = HashSet::new();
    let mut last_err: Option<String> = None;
    let mut self_tab: Option<(String, u64)> = None;
    let mut queried_any_kitty = false;

    for sock in &sockets {
        let os_wins = match query_os_windows(sock) {
            Ok(v) => {
                queried_any_kitty = true;
                v
            }
            Err(e) => {
                last_err = Some(format!("{e}"));
                continue;
            }
        };

        for os_win in os_wins {
            for tab in os_win.tabs {
                if self_tab.is_none()
                    && self_wid.is_some_and(|sid| tab.windows.iter().any(|w| w.id == sid))
                {
                    self_tab = Some((sock.clone(), tab.id));
                }
                for win in tab.windows {
                    if self_wid == Some(win.id) && sock.is_empty() {
                        continue;
                    }
                    if self_wid == Some(win.id) && !include_all {
                        continue;
                    }
                    if !seen_win.insert((sock.clone(), win.id)) {
                        continue;
                    }
                    let fg_cmdline = win
                        .foreground_processes
                        .iter()
                        .map(|p| p.cmdline.join(" "))
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" | ");
                    let cwd = win
                        .foreground_processes
                        .first()
                        .filter(|p| !p.cwd.is_empty())
                        .map(|p| p.cwd.clone())
                        .unwrap_or(win.cwd);
                    let kind = classify_window(&win.title, &tab.title, &fg_cmdline);
                    sessions.push(KittySession {
                        backend: Backend::Kitty,
                        socket: sock.clone(),
                        target_id: win.id.to_string(),
                        tab_id: tab.id,
                        tab_title: tab.title.clone(),
                        window_id: win.id,
                        window_title: win.title,
                        cwd,
                        is_focused: win.is_focused,
                        fg_cmdline,
                        kind,
                        created_at: win.created_at,
                        last_focused_at: win.last_focused_at,
                        has_activity: win.has_activity_since_last_focus,
                        needs_attention: win.needs_attention,
                        tmux_activity: 0,
                    });
                }
            }
        }
    }

    let is_agent_session = |s: &KittySession| {
        matches!(
            s.kind,
            SessionKind::Agy
                | SessionKind::Codex
                | SessionKind::VmOrTmux
                | SessionKind::OtherAgent
        )
    };

    let same_tab_sessions: Vec<KittySession> = if let Some((ref self_sock, self_tid)) = self_tab {
        sessions
            .iter()
            .filter(|s| s.backend == Backend::Kitty && s.socket == *self_sock && s.tab_id == self_tid)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    let effective_scope = match scope {
        DiscoveryScope::Tab => DiscoveryScope::Tab,
        DiscoveryScope::Global => DiscoveryScope::Global,
        DiscoveryScope::Auto => {
            if self_tab.is_some() && same_tab_sessions.iter().any(is_agent_session) {
                DiscoveryScope::Tab
            } else {
                DiscoveryScope::Global
            }
        }
    };

    if effective_scope == DiscoveryScope::Tab {
        if !queried_any_kitty {
            let hint = "Kitty only reads `allow_remote_control` + `listen_on` at process startup (Cmd+Shift+R cannot enable it).\n  1) Quit Kitty (Cmd+Q) and reopen it once — ~/.config/kitty/kitty.conf is already configured.\n  2) Or test immediately in a second Kitty instance:\n     open -na kitty --args -o allow_remote_control=yes --listen-on unix:/tmp/kitty-rc";
            if let Some(err) = last_err {
                bail!("Could not list Kitty windows ({err}).\n{hint}");
            }
            bail!("Could not query Kitty tabs.\n{hint}");
        }
        let mut tab_sessions = same_tab_sessions;
        sort_sessions_prioritized(&mut tab_sessions, self_tab.as_ref().map(|(_, tid)| *tid));
        if !include_all {
            tab_sessions.retain(is_agent_session);
        }
        return Ok((tab_sessions, DiscoveryScope::Tab));
    }

    // Also discover live tmux panes (works even if Kitty wasn't restarted for remote control yet)
    if explicit_to.is_none() {
        sessions.extend(list_tmux_sessions());
    }

    if sessions.is_empty() {
        let hint = "Kitty only reads `allow_remote_control` + `listen_on` at process startup (Cmd+Shift+R cannot enable it).\n  1) Quit Kitty (Cmd+Q) and reopen it once — ~/.config/kitty/kitty.conf is already configured.\n  2) Or test immediately in a second Kitty instance:\n     open -na kitty --args -o allow_remote_control=yes --listen-on unix:/tmp/kitty-rc";
        if let Some(err) = last_err {
            bail!("Could not list Kitty windows ({err}).\n{hint}");
        }
        bail!("No open Kitty or tmux sessions found.\n{hint}");
    }

    sort_sessions_prioritized(&mut sessions, self_tab.as_ref().map(|(_, tid)| *tid));

    if !include_all {
        let filtered: Vec<KittySession> = sessions
            .iter()
            .filter(|s| is_agent_session(s))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            return Ok((filtered, DiscoveryScope::Global));
        }
    }
    Ok((sessions, DiscoveryScope::Global))
}

#[cfg_attr(not(test), allow(dead_code))]
fn sort_sessions_recent_first(sessions: &mut [KittySession]) {
    sort_sessions_prioritized(sessions, None);
}

fn sort_sessions_prioritized(sessions: &mut [KittySession], self_tab_id: Option<u64>) {
    sessions.sort_by(|a, b| {
        let a_shell = a.kind == SessionKind::Shell;
        let b_shell = b.kind == SessionKind::Shell;
        let a_same_tab =
            self_tab_id.is_some_and(|tid| a.backend == Backend::Kitty && a.tab_id == tid);
        let b_same_tab =
            self_tab_id.is_some_and(|tid| b.backend == Backend::Kitty && b.tab_id == tid);
        let a_hot = a.needs_attention || a.has_activity || a.is_focused;
        let b_hot = b.needs_attention || b.has_activity || b.is_focused;

        a_shell
            .cmp(&b_shell)
            .then_with(|| b_same_tab.cmp(&a_same_tab))
            .then_with(|| b_hot.cmp(&a_hot))
            .then_with(|| {
                b.last_focused_at
                    .partial_cmp(&a.last_focused_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.tmux_activity.cmp(&a.tmux_activity))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| b.window_id.cmp(&a.window_id))
            .then_with(|| b.tab_id.cmp(&a.tab_id))
    });
}

fn list_tmux_sessions() -> Vec<KittySession> {
    let self_pane = env::var("TMUX_PANE").ok();
    let Ok(out) = Command::new("tmux")
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\t#{session_name}:#{window_name}\t#{pane_current_path}\t#{pane_current_command}\t#{pane_title}\t#{pane_active}\t#{window_activity}",
        ])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let mut results = Vec::new();
    for (idx, line) in String::from_utf8_lossy(&out.stdout).lines().enumerate() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 6 {
            continue;
        }
        let pane_id = parts[0].to_string();
        if self_pane.as_deref() == Some(pane_id.as_str()) {
            continue;
        }
        let tab_title = parts[1].to_string();
        let cwd = parts[2].to_string();
        let fg_cmd = parts[3].to_string();
        let title = parts[4].to_string();
        let is_focused = parts[5] == "1";
        let tmux_activity = parts.get(6).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let kind = classify_window(&title, &tab_title, &fg_cmd);
        let numeric_id = pane_id
            .trim_start_matches('%')
            .parse::<u64>()
            .unwrap_or(10_000 + idx as u64);
        results.push(KittySession {
            backend: Backend::Tmux,
            socket: String::new(),
            target_id: pane_id,
            tab_id: 9999,
            tab_title,
            window_id: numeric_id,
            window_title: title,
            cwd,
            is_focused,
            fg_cmdline: fg_cmd,
            kind,
            created_at: 0,
            last_focused_at: 0.0,
            has_activity: false,
            needs_attention: false,
            tmux_activity,
        });
    }
    results
}

pub fn summarize_cmd(fg_cmdline: &str, window_title: &str) -> String {
    let segments: Vec<&str> = fg_cmdline
        .split(" | ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let chosen = segments
        .iter()
        .rev()
        .find(|seg| {
            let low = seg.to_lowercase();
            let first = low.split_whitespace().next().unwrap_or("");
            let bin = Path::new(first)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(first);
            matches!(bin, "agy" | "agym" | "agyl" | "codex" | "codex-cli" | "claude")
        })
        .copied()
        .or_else(|| {
            segments
                .iter()
                .rev()
                .find(|seg| !seg.contains("gcloud-mcp") && !seg.starts_with("npm exec "))
                .copied()
        })
        .or_else(|| segments.last().copied())
        .unwrap_or("");

    if chosen.is_empty() {
        return crate::screen::truncate_clean(window_title, 42);
    }

    let mut parts = chosen.split_whitespace();
    let first = parts.next().unwrap_or("");
    let base = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    let rest: Vec<&str> = parts.collect();
    let compact = if rest.is_empty() {
        base.to_string()
    } else {
        format!("{base} {}", rest.join(" "))
    };
    crate::screen::truncate_clean(&compact, 48)
}

pub fn fetch_session_summary(session: &KittySession) -> (crate::screen::ScreenState, Option<String>) {
    let text = get_session_text(session, "all")
        .or_else(|_| get_session_text(session, "screen"))
        .unwrap_or_default();
    let snap = crate::screen::analyze_screen(&text, None);
    let prompt = crate::screen::extract_latest_prompt(&text)
        .or_else(|| crate::screen::fallback_summary_line(&text));
    (snap.state, prompt)
}

pub fn get_session_text(session: &KittySession, extent: &str) -> Result<String> {
    match session.backend {
        Backend::Kitty => {
            let out = kitty_cmd(&session.socket)
                .args([
                    "get-text",
                    "--match",
                    &format!("id:{}", session.target_id),
                    "--extent",
                    extent,
                ])
                .output()
                .context("failed to run kitty @ get-text")?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!("kitty @ get-text failed for window {}: {err}", session.target_id);
            }
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        }
        Backend::Tmux => {
            let mut cmd = Command::new("tmux");
            cmd.args(["capture-pane", "-p", "-t", &session.target_id]);
            if extent == "all" {
                cmd.args(["-S", "-120"]);
            }
            let out = cmd.output().context("failed to run tmux capture-pane")?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!("tmux capture-pane failed for {}: {err}", session.target_id);
            }
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        }
    }
}

pub fn send_session_keys(session: &KittySession, keys: &[String]) -> Result<()> {
    send_session_keys_with_delay(session, keys, 80)
}

fn send_session_keys_with_delay(
    session: &KittySession,
    keys: &[String],
    delay_ms: u64,
) -> Result<()> {
    match session.backend {
        Backend::Kitty => {
            for key in keys {
                let mapped = normalize_kitty_key(key);
                let out = kitty_cmd(&session.socket)
                    .args([
                        "send-key",
                        "--match",
                        &format!("id:{}", session.target_id),
                        &mapped,
                    ])
                    .output()
                    .with_context(|| format!("failed to send key `{mapped}`"))?;
                if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    bail!("kitty @ send-key `{mapped}` failed ({}): {err}", out.status);
                }
                if delay_ms > 0 {
                    thread::sleep(Duration::from_millis(delay_ms));
                }
            }
            Ok(())
        }
        Backend::Tmux => {
            for key in keys {
                let mapped = normalize_tmux_key(key);
                let out = Command::new("tmux")
                    .args(["send-keys", "-t", &session.target_id, &mapped])
                    .output()
                    .with_context(|| format!("failed to send tmux key `{mapped}`"))?;
                if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    bail!("tmux send-keys `{mapped}` failed ({}): {err}", out.status);
                }
                if delay_ms > 0 {
                    thread::sleep(Duration::from_millis(delay_ms));
                }
            }
            Ok(())
        }
    }
}

pub fn send_session_text_raw(session: &KittySession, text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    match session.backend {
        Backend::Kitty => {
            let mut child = kitty_cmd(&session.socket)
                .args([
                    "send-text",
                    "--match",
                    &format!("id:{}", session.target_id),
                    "--stdin",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .context("failed to spawn kitty @ send-text")?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(text.as_bytes())?;
            }
            let out = child.wait_with_output()?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!("kitty @ send-text failed ({}): {err}", out.status);
            }
        }
        Backend::Tmux => {
            let out = Command::new("tmux")
                .args(["send-keys", "-t", &session.target_id, "-l", text])
                .output()
                .context("failed to run tmux send-keys -l")?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!("tmux send-keys -l failed ({}): {err}", out.status);
            }
        }
    }
    Ok(())
}

/// Safely clear the target CLI's composer draft (without sending Ctrl+C) and replace it with `text`.
/// When `submit` is true, sends Return afterwards.
pub fn replace_session_prompt(
    session: &KittySession,
    text: &str,
    clear_lines: usize,
    submit: bool,
) -> Result<()> {
    let clean = text.trim();
    let live_snap = get_session_text(session, "screen")
        .ok()
        .map(|raw| crate::screen::analyze_screen(&raw, None));

    // Fast path: if the target composer already matches `clean`, only submit if requested.
    if let Some(ref snap) = live_snap {
        let live_text = snap.editor_draft_text.as_deref().unwrap_or("").trim();
        if live_text == clean {
            if submit && !clean.is_empty() {
                send_session_keys_with_delay(session, &["Return".to_string()], 0)?;
            }
            return Ok(());
        }
    }

    let had_live_draft = live_snap.as_ref().is_none_or(|s| s.has_editor_draft);
    if had_live_draft {
        let live_lines = live_snap
            .as_ref()
            .map(|s| s.editor_draft_lines)
            .unwrap_or(clear_lines)
            .max(clear_lines)
            .clamp(1, 16);

        // First clear current logical line (clears even multi-row visually-wrapped single-line drafts in 2 keys).
        send_session_keys_with_delay(
            session,
            &["ctrl+e".to_string(), "ctrl+u".to_string()],
            25,
        )?;

        if live_lines > 1 {
            thread::sleep(Duration::from_millis(35));
            let still_has_draft = get_session_text(session, "screen")
                .ok()
                .is_some_and(|raw| crate::screen::analyze_screen(&raw, None).has_editor_draft);
            if still_has_draft {
                let mut keys = Vec::new();
                for _ in 0..live_lines {
                    keys.push("Down".to_string());
                }
                for i in 0..live_lines {
                    keys.push("ctrl+e".to_string());
                    keys.push("ctrl+u".to_string());
                    if i + 1 < live_lines {
                        keys.push("Backspace".to_string());
                    }
                }
                send_session_keys_with_delay(session, &keys, 25)?;
            }
        }
    }

    if !clean.is_empty() {
        if had_live_draft {
            thread::sleep(Duration::from_millis(35));
        }
        // Wrap multi-line text in bracketed paste so embedded newlines never accidentally submit.
        if clean.contains('\n') {
            let bracketed = format!("\x1b[200~{clean}\x1b[201~");
            send_session_text_raw(session, &bracketed)?;
        } else {
            send_session_text_raw(session, clean)?;
        }
    }
    if submit && !clean.is_empty() {
        thread::sleep(Duration::from_millis(90));
        send_session_keys_with_delay(session, &["Return".to_string()], 0)?;
    }
    Ok(())
}

pub fn send_session_text_line(session: &KittySession, text: &str) -> Result<()> {
    let clean = text.trim();
    if !clean.is_empty() {
        send_session_text_raw(session, clean)?;
        thread::sleep(Duration::from_millis(160));
    }
    send_session_keys(session, &["Return".to_string()])
}

pub fn normalize_tmux_key(key: &str) -> String {
    let k = key.trim();
    match k.to_lowercase().as_str() {
        "enter" | "return" | "cr" | "\\r" | "\\n" => "Enter".to_string(),
        "esc" | "escape" => "Escape".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "tab" => "Tab".to_string(),
        "space" | " " => "Space".to_string(),
        "backspace" | "bs" => "BSpace".to_string(),
        "delete" | "del" => "DC".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "ctrl+a" | "c-a" | "^a" => "C-a".to_string(),
        "ctrl+c" | "c-c" | "^c" => "C-c".to_string(),
        "ctrl+d" | "c-d" | "^d" => "C-d".to_string(),
        "ctrl+e" | "c-e" | "^e" => "C-e".to_string(),
        "ctrl+k" | "c-k" | "^k" => "C-k".to_string(),
        "ctrl+u" | "c-u" | "^u" => "C-u".to_string(),
        "ctrl+w" | "c-w" | "^w" => "C-w".to_string(),
        _ => k.to_string(),
    }
}

pub fn normalize_kitty_key(key: &str) -> String {
    let k = key.trim();
    match k.to_lowercase().as_str() {
        "enter" | "return" | "cr" | "\\r" | "\\n" => "Return".to_string(),
        "esc" | "escape" => "Escape".to_string(),
        "up" => "Up".to_string(),
        "down" => "Down".to_string(),
        "left" => "Left".to_string(),
        "right" => "Right".to_string(),
        "tab" => "Tab".to_string(),
        "space" | " " => "space".to_string(),
        "backspace" | "bs" => "Backspace".to_string(),
        "delete" | "del" => "Delete".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "ctrl+a" | "c-a" | "^a" => "ctrl+a".to_string(),
        "ctrl+c" | "c-c" | "^c" => "ctrl+c".to_string(),
        "ctrl+d" | "c-d" | "^d" => "ctrl+d".to_string(),
        "ctrl+e" | "c-e" | "^e" => "ctrl+e".to_string(),
        "ctrl+k" | "c-k" | "^k" => "ctrl+k".to_string(),
        "ctrl+u" | "c-u" | "^u" => "ctrl+u".to_string(),
        "ctrl+w" | "c-w" | "^w" => "ctrl+w".to_string(),
        _ => k.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_kitty_processes() {
        assert_eq!(
            classify_window("zsh", "tab", "/Users/user/.local/bin/agy --resume abc"),
            SessionKind::Agy
        );
        assert_eq!(
            classify_window("zsh", "tab", "/Users/user/.local/bin/codex"),
            SessionKind::Codex
        );
        assert_eq!(
            classify_window("codex", "tab", "node /Users/user/.codex/bin/codex"),
            SessionKind::Codex
        );
        assert_eq!(
            classify_window("dev-vm", "vm", "limactl shell dev-vm -- zsh -l"),
            SessionKind::VmOrTmux
        );
        assert_eq!(
            classify_window("zsh", "tab", "zsh"),
            SessionKind::Shell
        );
        assert_eq!(
            classify_window("agypilot", "agypilot", "agypilot"),
            SessionKind::Shell
        );
        assert_eq!(
            classify_window(
                "agy",
                "agy",
                "agy --model gemini-4-neon-low --disable-slash-commands -p You are agypilot"
            ),
            SessionKind::Shell
        );
        assert_eq!(
            classify_window(
                "kitty-wake",
                "agy",
                "/bin/zsh /Users/user/.local/bin/kitty-wake -- agy --conversation=abc"
            ),
            SessionKind::Shell
        );
        assert_eq!(
            classify_window(
                "zsh",
                "agy",
                "node /Users/user/.npm/gcloud-mcp | agy --conversation=abc | /bin/zsh /Users/user/.local/bin/kitty-wake -- agy --conversation=abc"
            ),
            SessionKind::Agy
        );
        assert_eq!(
            classify_window("cargo", "agy", "cargo test --offline"),
            SessionKind::Shell
        );
    }

    #[test]
    fn summarizes_pipeline_commands() {
        let cmd = "node /Users/user/.npm/_npx/123/gcloud-mcp | npm exec @google-cloud/gcloud-mcp | /Users/user/.local/bin/agy --resume 85ab4ee3";
        assert_eq!(summarize_cmd(cmd, "agy"), "agy --resume 85ab4ee3");
    }

    #[test]
    fn normalizes_keys() {
        assert_eq!(normalize_kitty_key("Enter"), "Return");
        assert_eq!(normalize_kitty_key("esc"), "Escape");
        assert_eq!(normalize_kitty_key("^C"), "ctrl+c");
        assert_eq!(normalize_kitty_key("1"), "1");
    }

    #[test]
    fn sorts_recentmost_session_top() {
        let mk = |id: u64, kind: SessionKind, focused_at: f64, hot: bool| KittySession {
            backend: Backend::Kitty,
            socket: String::new(),
            target_id: id.to_string(),
            tab_id: id,
            tab_title: String::new(),
            window_id: id,
            window_title: String::new(),
            cwd: "/tmp".to_string(),
            is_focused: false,
            fg_cmdline: String::new(),
            kind,
            created_at: id,
            last_focused_at: focused_at,
            has_activity: hot,
            needs_attention: false,
            tmux_activity: 0,
        };
        let mut sessions = vec![
            mk(1, SessionKind::Agy, 100.0, false),
            mk(2, SessionKind::Codex, 500.0, false),
            mk(3, SessionKind::Agy, 200.0, true),
            mk(4, SessionKind::Shell, 900.0, false),
        ];
        sort_sessions_recent_first(&mut sessions);
        let ids: Vec<u64> = sessions.iter().map(|s| s.window_id).collect();
        assert_eq!(ids, vec![3, 2, 1, 4]);

        sort_sessions_prioritized(&mut sessions, Some(1));
        let ids_same_tab: Vec<u64> = sessions.iter().map(|s| s.window_id).collect();
        assert_eq!(ids_same_tab, vec![1, 3, 2, 4]);
    }
}
