use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenState {
    ApprovalPrompt,
    Working,
    IdleOrPrompt,
}

#[derive(Debug, Clone)]
pub struct ScreenSnapshot {
    pub context_tail: String,
    pub hash: u64,
    pub state: ScreenState,
    pub is_question_prompt: bool,
    pub has_editor_draft: bool,
    pub editor_draft_text: Option<String>,
    pub editor_draft_lines: usize,
    pub has_image_attachment: bool,
    pub attachment_summary: Option<String>,
    pub active_model_slug: Option<String>,
    pub prompt_excerpt: String,
}

fn ansi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap()
    })
}

fn approval_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(always\s+allow|allow\s+once|allow\s+this|allow\s+for\s+this\s+session|bypass\s*sandbox|outside\s+the\s+sandbox|permission\s+required|wants\s+to\s+run|run\s+command\??:|confirm\s+tool|would\s+you\s+like\s+to\s+run|yes,\s+proceed|don't\s+ask\s+again|no,\s+and\s+tell\s+codex|press\s+enter\s+to\s+confirm|\[y/n\]|\[n/y\]|\(y/n\)|esc\s+to\s+(deny|reject)|ctrl\+k\s+to\s+approve|do\s+you\s+want\s+to\s+(proceed|allow|run)|(?:^|\s)[1-9]\.\s*(allow|approve|deny|reject|yes,\s+proceed)\b)",
        )
        .unwrap()
    })
}

fn question_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(question\s+\d+/\d+:|↑/↓\s*navigate|enter\s+submit(\s+all)?)").unwrap()
    })
}

fn working_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)([\u{2800}-\u{28ff}◐◓◑◒•○●]\s*(thinking|thought|working|running|searching|reading|editing|planning|compiling|fetching|loading)|running\s+command\.{0,3}|esc\s+to\s+interrupt)",
        )
        .unwrap()
    })
}

fn attachment_chip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(\[image(?:\s+#\d+)?\](?:\s*\d+x\d+)?|\[pasted\s+image[^\]]*\]|\[attachment(?::[^\]]*)?\]|\[video(?:\s+#\d+)?\]|\[audio(?:\s+#\d+)?\])",
        )
        .unwrap()
    })
}

fn image_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:file://)?(?:/[^\s]+(?:\s+[^\s]+)*?\.(?:png|jpe?g|webp|gif|heic|heif|tiff|bmp))",
        )
        .unwrap()
    })
}

pub fn has_attachment_chip(text: &str) -> bool {
    attachment_chip_re().is_match(text)
}

fn extract_attachment_summary(lines: &[&str], end: usize, composer_idx: Option<usize>) -> Option<String> {
    // Check composer line (and wrapped continuations) first, then up to 3 lines above composer.
    let scan_start = composer_idx
        .map(|i| i.saturating_sub(3))
        .unwrap_or_else(|| end.saturating_sub(8));
    for (idx, &line) in lines[scan_start..end].iter().enumerate().rev() {
        let abs_idx = scan_start + idx;
        let t = line
            .trim()
            .trim_start_matches('│')
            .trim_end_matches('│')
            .trim();
        if t.is_empty() || is_rule_line(t) || is_box_border(t) || is_volatile_footer(t) {
            continue;
        }
        if let Some(m) = attachment_chip_re().find(t) {
            return Some(m.as_str().to_string());
        }
        if composer_idx.is_some_and(|ci| abs_idx < ci && stops_prompt_continuation(line)) {
            break;
        }
    }
    None
}

/// Display-only compaction for dropped image paths in history lists & chooser previews.
/// Never alters the actual draft text sent to `agy`.
pub fn compact_attachment_display(text: &str) -> String {
    image_path_re()
        .replace_all(text, |caps: &regex::Captures| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let trimmed = full.strip_prefix("file://").unwrap_or(full);
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
            format!("[img] {name}")
        })
        .into_owned()
}

pub fn strip_ansi(input: &str) -> String {
    ansi_re().replace_all(input, "").replace('\r', "")
}

pub fn fnv1a_hash(text: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

const MAX_CONTEXT_LINES: usize = 45;
const EXCERPT_LINES: usize = 18;
const STATE_TAIL_LINES: usize = 16;
const MIN_AFTER_TURN_BOUNDARY: usize = 10;

pub fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    let mut count = 0usize;
    for ch in t.chars() {
        if matches!(
            ch,
            '-' | '─' | '━' | '═' | '╌' | '╍' | '┄' | '┅' | '┈' | '┉'
        ) {
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn collect_clean_lines(cleaned: &str) -> Vec<&str> {
    cleaned
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !is_rule_line(l))
        .collect()
}

fn is_turn_boundary(line: &str) -> bool {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix("› ") {
        return !rest.trim().is_empty();
    }
    if let Some(rest) = t.strip_prefix("❯ ") {
        return !rest.trim().is_empty();
    }
    t.starts_with("You: ") || t.starts_with("User: ")
}

fn slice_last_non_empty<'a>(lines: &'a [&'a str], end: usize, count: usize) -> String {
    let start = end.saturating_sub(count);
    lines[start..end].join("\n")
}

pub fn is_volatile_footer(line: &str) -> bool {
    let low = line.trim().to_lowercase();
    low.contains("? for shortcuts")
        || low.contains("context left")
        || low.starts_with("esc to cancel")
        || (low.contains(" · ")
            && (low.contains("gemini")
                || low.contains("claude")
                || low.contains("codex")
                || low.contains("opus")
                || low.contains("sonnet")))
}

/// Parse the active model-effort slug (e.g. `gemini-helium-medium`, `gemini-4-neon-xhigh`)
/// from the bottom status line of an `agy` terminal screen.
pub fn extract_active_model_slug(lines: &[&str], end: usize) -> Option<String> {
    let start = end.saturating_sub(6);
    for &line in lines[start..end].iter().rev() {
        let low = line.to_lowercase();
        let effort = if low.contains("· xhigh") || low.contains("· extra") || low.contains("(xhigh)") || low.contains("(extra)") {
            "xhigh"
        } else if low.contains("· high") || low.contains("(high)") {
            "high"
        } else if low.contains("· medium") || low.contains("(medium)") {
            "medium"
        } else if low.contains("· low") || low.contains("(low)") {
            "low"
        } else {
            continue;
        };
        if low.contains("helium") {
            return Some(format!("gemini-helium-{effort}"));
        }
        if low.contains("neon") {
            return Some(format!("gemini-4-neon-{effort}"));
        }
        if low.contains("hydrogen") {
            return Some(format!("gemini-4-hydrogen-{effort}"));
        }
        if low.contains("carbon") {
            return Some(format!("gemini-4-carbon-{effort}"));
        }
    }
    None
}

fn join_draft_parts(parts: &[String]) -> String {
    let mut out = String::new();
    for part in parts {
        if !out.is_empty() {
            let is_ampm_wrap = (part.starts_with("AM") || part.starts_with("PM"))
                && out.contains("Screenshot ")
                && out.ends_with(|c: char| c.is_ascii_digit());
            if is_ampm_wrap {
                if let Some(slash_idx) = out.rfind("Screenshot ").and_then(|s| out[..s].rfind('/')) {
                    let tail_end = part.find(' ').unwrap_or(part.len());
                    let path_nnbsp = format!("{}\u{202f}{}", &out[slash_idx..], &part[..tail_end]);
                    let path_space = format!("{} {}", &out[slash_idx..], &part[..tail_end]);
                    let parent_prefix = if slash_idx > 0 {
                        out[..slash_idx].rfind(' ').map(|sp| &out[sp + 1..slash_idx]).unwrap_or(&out[..slash_idx])
                    } else {
                        ""
                    };
                    let full_nnbsp = format!("{parent_prefix}{path_nnbsp}");
                    let full_space = format!("{parent_prefix}{path_space}");
                    if std::path::Path::new(&full_nnbsp).exists()
                        && !std::path::Path::new(&full_space).exists()
                    {
                        out.push('\u{202f}');
                        out.push_str(part);
                        continue;
                    }
                }
            }
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

fn find_editor_draft(lines: &[&str], end: usize) -> Option<(usize, String, usize)> {
    let start = end.saturating_sub(24);
    let mut cont_lines: Vec<String> = Vec::new();
    let mut idx = end;
    while idx > start {
        idx -= 1;
        let line = lines[idx];
        let t = line.trim();
        if t.is_empty() || is_rule_line(t) || is_box_border(t) || is_volatile_footer(t) {
            continue;
        }
        let low = t.to_lowercase();
        if low.starts_with("esc to ")
            || low.contains("shift+tab")
            || low.contains("ctrl+o to expand")
            || low.contains("↑/↓ navigate")
        {
            continue;
        }
        // Active bang/shell-escape composer line (`!`, `! cmd`, `!! cmd`, or boxed `│ ! ... │`).
        if is_bang_prompt_line(line) {
            let stripped = line
                .trim()
                .trim_start_matches('│')
                .trim_end_matches('│')
                .trim()
                .to_string();
            let mut parts = vec![stripped];
            parts.extend(cont_lines.into_iter().rev());
            let count = parts.len();
            return Some((idx, join_draft_parts(&parts), count));
        }
        if let Some(prompt_text) = parse_prompt_line(line) {
            let trimmed = prompt_text.trim();
            if !trimmed.is_empty()
                && (!is_placeholder_prompt(prompt_text)
                    || trimmed.starts_with('/')
                    || trimmed.starts_with('!')
                    || has_attachment_chip(trimmed))
            {
                let mut parts = vec![trimmed.to_string()];
                parts.extend(cont_lines.into_iter().rev());
                let count = parts.len();
                return Some((idx, join_draft_parts(&parts), count));
            }
            return None;
        }
        // Allow slash-command autocomplete rows below an active `› /...` composer line.
        if t.starts_with('/') || t.starts_with("▸ /") {
            continue;
        }
        // Allow multi-line wrapped drafts inside an open composer box (up to 12 continuation lines);
        // bullet/response/menu markers mean the prompt above was already submitted.
        if stops_prompt_continuation(line) || cont_lines.len() >= 12 {
            return None;
        }
        let clean_cont = line
            .trim()
            .trim_start_matches('│')
            .trim_end_matches('│')
            .trim();
        if !clean_cont.is_empty() {
            cont_lines.push(clean_cont.to_string());
        }
    }
    None
}

pub fn is_bang_prompt_line(line: &str) -> bool {
    let raw_trimmed = line.trim_end();
    let leading_spaces = raw_trimmed.bytes().take_while(|b| *b == b' ').count();
    let stripped_box = raw_trimmed
        .trim()
        .trim_start_matches('│')
        .trim_end_matches('│')
        .trim();
    if !(leading_spaces <= 2 || raw_trimmed.trim_start().starts_with('│')) {
        return false;
    }
    matches!(stripped_box, "!" | "!!")
        || stripped_box.starts_with("! ")
        || stripped_box.starts_with("!! ")
        || (stripped_box.starts_with('!')
            && stripped_box.len() > 1
            && !stripped_box.starts_with("!=")
            && !stripped_box.starts_with("!["))
}

pub fn analyze_screen(raw_screen: &str, raw_scrollback: Option<&str>) -> ScreenSnapshot {
    let cleaned = strip_ansi(raw_screen);
    let trimmed_lines = collect_clean_lines(&cleaned);

    // Drop trailing blank lines and volatile status footers for stable hashing
    let last_non_empty = trimmed_lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
    let visible = trimmed_lines[..last_non_empty]
        .iter()
        .copied()
        .filter(|l| !is_volatile_footer(l))
        .collect::<Vec<_>>()
        .join("\n");

    let sb_clean = raw_scrollback.map(strip_ansi);
    let sb_lines: Vec<&str> = sb_clean
        .as_deref()
        .map(collect_clean_lines)
        .unwrap_or_default();
    let sb_end = sb_lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);

    let (active_lines, active_end): (&[&str], usize) = if sb_end > 0 {
        (&sb_lines, sb_end)
    } else {
        (&trimmed_lines, last_non_empty)
    };

    let draft_full = find_editor_draft(active_lines, active_end);
    let draft_idx = draft_full.as_ref().map(|(i, _, _)| *i);
    // Locate even an empty composer prompt line so we can spot image chips directly above it.
    let composer_idx = draft_idx.or_else(|| {
        let scan_start = active_end.saturating_sub(10);
        active_lines[scan_start..active_end]
            .iter()
            .rposition(|l| parse_prompt_line(l).is_some())
            .map(|rel| scan_start + rel)
    });
    let attachment_summary = extract_attachment_summary(active_lines, active_end, composer_idx);
    let has_image_attachment = attachment_summary.is_some();

    let has_editor_draft = draft_full.is_some() || has_image_attachment;
    let (editor_draft_text, editor_draft_lines) = match draft_full {
        Some((_, txt, cnt)) => (Some(txt), cnt),
        None => (None, 0),
    };

    let footer_start = active_end.saturating_sub(4);
    let footer_says_working = active_lines[footer_start..active_end].iter().any(|l| {
        let low = l.trim().to_lowercase();
        low.starts_with("esc to cancel") || low.starts_with("esc to interrupt")
    });

    let state_tail_start = active_end.saturating_sub(STATE_TAIL_LINES);
    let state_tail = active_lines[state_tail_start..active_end]
        .iter()
        .copied()
        .filter(|l| parse_prompt_line(l).is_none() && !is_volatile_footer(l))
        .collect::<Vec<_>>()
        .join("\n");
    let is_question_prompt = !has_editor_draft && question_re().is_match(&state_tail);
    let is_approval = !has_editor_draft && (approval_re().is_match(&state_tail) || is_question_prompt);
    let state = if is_approval {
        ScreenState::ApprovalPrompt
    } else if footer_says_working || working_re().is_match(&state_tail) {
        ScreenState::Working
    } else {
        ScreenState::IdleOrPrompt
    };

    let prompt_excerpt = slice_last_non_empty(active_lines, active_end, EXCERPT_LINES);

    // Focus context_tail on the bottom of the latest response (max 45 lines,
    // trimmed at the most recent turn boundary when one sits cleanly above the tail).
    let mut ctx_start = active_end.saturating_sub(MAX_CONTEXT_LINES);
    let boundary_limit = active_end.saturating_sub(MIN_AFTER_TURN_BOUNDARY);
    if ctx_start < boundary_limit {
        if let Some(rel) = active_lines[ctx_start..boundary_limit]
            .iter()
            .rposition(|l| is_turn_boundary(l))
        {
            ctx_start += rel;
        }
    }
    let context_tail = active_lines[ctx_start..active_end].join("\n");

    let active_model_slug = extract_active_model_slug(&trimmed_lines, last_non_empty)
        .or_else(|| extract_active_model_slug(active_lines, active_end));

    let hash = fnv1a_hash(&visible);
    ScreenSnapshot {
        context_tail,
        hash,
        state,
        is_question_prompt,
        has_editor_draft,
        editor_draft_text,
        editor_draft_lines,
        has_image_attachment,
        attachment_summary,
        active_model_slug,
        prompt_excerpt,
    }
}

fn is_box_border(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty()
        && t.chars().all(|c| {
            matches!(
                c,
                '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘' | '├' | '┤' | '┬' | '┴' | '┼'
                    | '─' | '━' | '═' | '-' | ' '
            )
        })
}

fn parse_prompt_line(line: &str) -> Option<&str> {
    let raw_trimmed = line.trim_end();
    let leading_spaces = raw_trimmed.bytes().take_while(|b| *b == b' ').count();
    let stripped_box = raw_trimmed
        .trim()
        .trim_start_matches('│')
        .trim_end_matches('│')
        .trim();

    for prefix in ["› ", "❯ ", "You: ", "User: "] {
        if let Some(rest) = stripped_box.strip_prefix(prefix) {
            return Some(rest.trim());
        }
    }
    if matches!(stripped_box, "›" | "❯" | ">") {
        return Some("");
    }
    if (leading_spaces <= 2 || raw_trimmed.trim_start().starts_with('│'))
        && stripped_box.starts_with("> ")
    {
        let rest = stripped_box[2..].trim();
        // Skip interactive menu selection cursors like "> 1. Allow once"
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 && rest[digits_len..].starts_with(". ") {
            return None;
        }
        return Some(rest);
    }
    None
}

fn is_placeholder_prompt(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    t.is_empty()
        || t == "/"
        || t.starts_with("type a message")
        || t.starts_with("ask anything")
        || t.starts_with("ask codex")
        || t.starts_with("enter a prompt")
        || t.starts_with("explain this codebase")
        || t.starts_with("write tests for ")
        || t.starts_with("summarize recent commits")
        || t.starts_with("find and fix a bug")
        || t.starts_with("improve documentation")
}

fn stops_prompt_continuation(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || is_rule_line(t) || is_box_border(t) || parse_prompt_line(line).is_some() {
        return true;
    }
    let lower = t.to_lowercase();
    t.starts_with('•')
        || t.starts_with('●')
        || t.starts_with('○')
        || t.starts_with('▸')
        || t.starts_with('◦')
        || t.chars()
            .next()
            .is_some_and(|c| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏◐◓◑◒".contains(c))
        || lower.starts_with("auto · ")
        || lower.starts_with("esc to cancel")
        || lower.contains("? for shortcuts")
        || lower.contains("context left")
        || lower.contains("esc to interrupt")
        || lower.contains("shift+tab")
        || lower.contains("↑/↓ navigate")
        || lower.contains("ctrl+o to expand")
        || (lower.contains(" · ") && (lower.contains("gemini") || lower.contains("codex") || lower.contains("opus") || lower.contains("sonnet")))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptStats {
    pub latest: Option<String>,
    pub total_sent: usize,
    pub substantial: Vec<String>,
}

pub fn is_substantial_prompt(text: &str) -> bool {
    let words = text.split_whitespace().count();
    words >= 3 || (words == 2 && text.chars().count() >= 14)
}

/// Extract latest prompt, total prompt/message count, and substantial multi-word prompts from scrollback.
pub fn extract_prompt_stats(raw: &str) -> PromptStats {
    let tail_raw: Vec<&str> = raw.lines().rev().take(4000).collect();
    let joined_tail = tail_raw.into_iter().rev().collect::<Vec<_>>().join("\n");
    let cleaned = strip_ansi(&joined_tail);
    let lines = collect_clean_lines(&cleaned);

    let last_non_empty = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
    // Exclude any live unsent composer draft at the bottom so it never counts as sent.
    let sent_end = find_editor_draft(&lines, last_non_empty)
        .map(|(draft_idx, _, _)| draft_idx)
        .unwrap_or(last_non_empty);

    let mut all_prompts: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < sent_end {
        if let Some(first) = parse_prompt_line(lines[i]) {
            if !is_placeholder_prompt(first) {
                let mut parts = vec![first.to_string()];
                let mut j = i + 1;
                while j < lines.len() && parts.len() < 15 {
                    if stops_prompt_continuation(lines[j]) {
                        break;
                    }
                    let clean = lines[j]
                        .trim()
                        .trim_start_matches('│')
                        .trim_end_matches('│')
                        .trim();
                    if clean.is_empty() {
                        break;
                    }
                    parts.push(clean.to_string());
                    j += 1;
                }
                let joined = parts.join("\n");
                let normalized: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
                if !normalized.is_empty() {
                    let is_dup_prev = all_prompts
                        .last()
                        .is_some_and(|prev| prev.split_whitespace().collect::<Vec<_>>().join(" ") == normalized);
                    if !is_dup_prev {
                        all_prompts.push(joined);
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }

    let total_sent = all_prompts.len();
    let latest = all_prompts.last().cloned();
    let substantial = all_prompts
        .into_iter()
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|p| is_substantial_prompt(p))
        .collect();

    PromptStats {
        latest,
        total_sent,
        substantial,
    }
}

pub fn extract_latest_prompt(raw: &str) -> Option<String> {
    extract_prompt_stats(raw).latest
}

pub fn fallback_summary_line(raw: &str) -> Option<String> {
    let tail_raw: Vec<&str> = raw.lines().rev().take(40).collect();
    let joined = tail_raw.into_iter().rev().collect::<Vec<_>>().join("\n");
    let cleaned = strip_ansi(&joined);
    cleaned
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && !is_rule_line(l)
                && !is_box_border(l)
                && !is_volatile_footer(l)
                && !stops_prompt_continuation(l)
                && parse_prompt_line(l).is_none()
        })
        .map(str::to_string)
}

fn is_token_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

/// Truncate `s` to at most `max_chars` without splitting individual words or numstrings.
pub fn truncate_clean(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    let budget = max_chars.saturating_sub(1);
    if budget == 0 {
        return "…".to_string();
    }

    let mut cut = budget;
    if is_token_char(chars[budget - 1]) && is_token_char(chars[budget]) {
        if let Some(ws) = (0..budget).rev().find(|&idx| chars[idx].is_whitespace()) {
            cut = ws;
        } else if let Some(sep) = (0..budget).rev().find(|&idx| !is_token_char(chars[idx])) {
            cut = sep;
        }
    }

    while cut > 0 && (chars[cut - 1].is_whitespace() || matches!(chars[cut - 1], '/' | ':' | '=' | ',' | '|')) {
        cut -= 1;
    }
    if cut == 0 {
        cut = budget;
    }

    let mut out: String = chars[..cut].iter().collect();
    out.push('…');
    out
}

/// Shorten a filesystem path cleanly on `/` component boundaries without cutting folder names.
pub fn shorten_path_clean(path: &str, max_chars: usize) -> String {
    let home_short = if let Ok(home) = std::env::var("HOME") {
        if let Some(rest) = path.strip_prefix(&home) {
            if rest.is_empty() {
                "~".to_string()
            } else {
                format!("~{rest}")
            }
        } else {
            path.to_string()
        }
    } else {
        path.to_string()
    };

    if home_short.chars().count() <= max_chars {
        return home_short;
    }

    let parts: Vec<&str> = home_short.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        return truncate_clean(&home_short, max_chars);
    }

    let prefix = if home_short.starts_with("~/") {
        "~/…/"
    } else if home_short.starts_with('/') {
        "/…/"
    } else {
        "…/"
    };

    let mut tail_parts: Vec<&str> = Vec::new();
    for seg in parts.iter().skip(1).rev() {
        let candidate = if tail_parts.is_empty() {
            format!("{prefix}{seg}")
        } else {
            format!("{prefix}{}/{}", seg, tail_parts.join("/"))
        };
        if candidate.chars().count() <= max_chars || tail_parts.is_empty() {
            tail_parts.insert(0, seg);
        } else {
            break;
        }
    }

    let result = format!("{prefix}{}", tail_parts.join("/"));
    if result.chars().count() <= max_chars {
        result
    } else {
        truncate_clean(&result, max_chars)
    }
}

/// Wrap `s` across lines of at most `max_chars` on whitespace boundaries without cutting words/numstrings.
pub fn wrap_clean(s: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return Vec::new();
    }
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in trimmed.split_whitespace() {
        let wlen = word.chars().count();
        if current.is_empty() {
            if wlen <= max_chars {
                current.push_str(word);
            } else {
                lines.push(truncate_clean(word, max_chars));
            }
        } else {
            let cur_len = current.chars().count();
            if cur_len + 1 + wlen <= max_chars {
                current.push(' ');
                current.push_str(word);
            } else {
                lines.push(current);
                current = if wlen <= max_chars {
                    word.to_string()
                } else {
                    lines.push(truncate_clean(word, max_chars));
                    String::new()
                };
            }
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_approval_prompt() {
        let s = "\nRun command: cargo test\n  1. Allow once\n  2. Always allow `cargo test`\n  3. Deny (Esc to cancel)\n";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::ApprovalPrompt);
    }

    #[test]
    fn detects_working_spinner() {
        let s = "\n⠋ Thinking...\n";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::Working);
    }

    #[test]
    fn detects_codex_approval_and_working() {
        let codex_prompt = "\nWould you like to run the following command?\n  $ cargo test\n  1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `cargo test` (p)\n  3. No, and tell Codex what to do differently (esc)\nPress enter to confirm or esc to cancel\n";
        assert_eq!(analyze_screen(codex_prompt, None).state, ScreenState::ApprovalPrompt);

        let codex_busy = "\n• Working (12s • esc to interrupt)\n";
        assert_eq!(analyze_screen(codex_busy, None).state, ScreenState::Working);
    }

    #[test]
    fn detects_idle_prompt() {
        let s = "\nDone. Would you like me to also run the integration suite?\n> \n";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::IdleOrPrompt);
    }

    #[test]
    fn focuses_on_bottom_of_latest_response() {
        let mut lines = Vec::new();
        lines.push("› old task from earlier".to_string());
        for i in 0..20 {
            lines.push(format!("old line {i}"));
        }
        lines.push("› latest user request".to_string());
        for i in 0..12 {
            lines.push(format!("latest response line {i}"));
        }
        lines.push("Done. Ready for next step?".to_string());
        lines.push("› ".to_string());
        let scrollback = lines.join("\n");
        let scrolled_up_screen = "old line 0\nold line 1\n";

        let snap = analyze_screen(scrolled_up_screen, Some(&scrollback));
        assert!(!snap.context_tail.contains("old line 0"));
        assert!(snap.context_tail.contains("› latest user request"));
        assert!(snap.context_tail.contains("Done. Ready for next step?"));
        assert!(snap.prompt_excerpt.contains("Done. Ready for next step?"));
    }

    #[test]
    fn filters_dash_and_rule_lines() {
        let s = "Done.\n--------------------\n  ────────────────────  \n- keep bullet\n--- a/foo.rs\n";
        let snap = analyze_screen(s, None);
        assert!(!snap.context_tail.contains("----"));
        assert!(!snap.context_tail.contains("────"));
        assert!(snap.context_tail.contains("- keep bullet"));
        assert!(snap.context_tail.contains("--- a/foo.rs"));
    }

    #[test]
    fn extracts_latest_non_placeholder_prompt() {
        let raw = "\
› old prompt
• Old answer
────────────────────────
› ok
• Got it.
────────────────────────
› actually make the right side view just show the working dir and most recent prompt
• Working on it...
Done!
────────────────────────
› Write tests for @filename
  ? for shortcuts          95% context left
";
        let stats = extract_prompt_stats(raw);
        assert_eq!(stats.total_sent, 3);
        assert_eq!(
            stats.latest.as_deref(),
            Some("actually make the right side view just show the working dir and most recent prompt")
        );
        assert_eq!(
            stats.substantial,
            vec!["actually make the right side view just show the working dir and most recent prompt"]
        );
    }

    #[test]
    fn detects_question_menu_as_approval() {
        let q = "Question 2/2: How should ordering work?\n> 1. (Recommended) Unified list\n  ↑/↓ Navigate · enter Submit All · esc Skip\n";
        let snap = analyze_screen(q, None);
        assert_eq!(snap.state, ScreenState::ApprovalPrompt);
        assert!(snap.is_question_prompt);
        assert!(!snap.has_editor_draft);
    }

    #[test]
    fn ignores_editor_draft_with_approval_words() {
        let s = "• Previous response finished.\n› remove delay for approve mode and allow once\n  ? for shortcuts\n";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::IdleOrPrompt);
        assert!(snap.has_editor_draft);
        assert!(!snap.is_question_prompt);
    }

    #[test]
    fn ignores_slash_command_in_editor() {
        let s = "• Previous response finished.\n› /approve\n/approve  Approve pending\n  ? for shortcuts\n";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::IdleOrPrompt);
        assert!(snap.has_editor_draft);

        let bare_slash = "• Previous response finished.\n› /\n  ? for shortcuts\n";
        let snap2 = analyze_screen(bare_slash, None);
        assert_eq!(snap2.state, ScreenState::IdleOrPrompt);
        assert!(snap2.has_editor_draft);
    }

    #[test]
    fn ignores_prose_with_bare_approve_or_deny() {
        let s = "• I will approve the plan and not deny or reject anything.\n› \n";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::IdleOrPrompt);
        assert!(!snap.has_editor_draft);
    }

    #[test]
    fn truncates_without_splitting_words_or_numstrings() {
        assert_eq!(
            truncate_clean("agy --resume 85ab4ee3-bc5b-4663", 20),
            "agy --resume…"
        );
        assert_eq!(
            truncate_clean("hello world 123456789", 16),
            "hello world…"
        );
        let wrapped = wrap_clean("update session 85ab4ee3-bc5b now", 18);
        assert_eq!(wrapped, vec!["update session", "85ab4ee3-bc5b now"]);
    }

    #[test]
    fn detects_bang_shell_mode_as_editor_draft() {
        for s in [
            "Done.\n! \n",
            "Done.\n!echo hi\n",
            "Done.\n│ ! echo hi │\n",
            "Done.\n› !ls -la\n",
            "Run command?\n1. Allow once\n! echo hi\n",
        ] {
            let snap = analyze_screen(s, None);
            assert!(snap.has_editor_draft, "expected draft for: {s:?}");
            assert_ne!(
                snap.state,
                ScreenState::ApprovalPrompt,
                "should not approve during bang draft: {s:?}"
            );
        }
    }

    #[test]
    fn detects_multiline_wrapped_editor_draft() {
        let s = "\
• Previous response done.
────────────────────────
› this is a long message that the user is still typing
  and it wrapped onto a second line
  and even a third line
  and a fourth line right now
  ? for shortcuts          90% context left
";
        let snap = analyze_screen(s, None);
        assert!(snap.has_editor_draft, "multi-line draft should be detected");
    }

    #[test]
    fn extracts_active_model_slug_from_agy_footer() {
        let h = ">\n? for shortcuts                auto · Gemini Helium · medium\n";
        assert_eq!(
            analyze_screen(h, None).active_model_slug.as_deref(),
            Some("gemini-helium-medium")
        );
        let n = ">\nesc to cancel                  auto · Gemini 4 Neon · xhigh\n";
        assert_eq!(
            analyze_screen(n, None).active_model_slug.as_deref(),
            Some("gemini-4-neon-xhigh")
        );
    }

    #[test]
    fn detects_editor_draft_above_varied_agy_footers() {
        for footer in [
            "? for shortcuts                         auto · Gemini Helium · high",
            "esc to cancel                           auto · Gemini 4 Neon · medium",
            "tab to queue                            accept-edits · Gemini Helium · low",
            "plan · Gemini 4 Neon · xhigh",
        ] {
            let s = format!("• Done.\n──────────\n> edit this prompt text\n──────────\n{footer}\n");
            let snap = analyze_screen(&s, None);
            assert!(snap.has_editor_draft, "draft missed for footer: {footer}");
            assert_eq!(
                snap.editor_draft_text.as_deref(),
                Some("edit this prompt text")
            );
        }
    }

    #[test]
    fn excludes_unsent_editor_draft_from_prompt_stats() {
        let raw = "\
> first sent prompt here
● Done.
────────────────────────
> enable clicking a model-effort button to switch
● Updated and installed.
────────────────────────
> uuguuggu unsent draft text
────────────────────────
? for shortcuts                         auto · Gemini Helium · high
";
        let stats = extract_prompt_stats(raw);
        assert_eq!(stats.total_sent, 2);
        assert_eq!(
            stats.latest.as_deref(),
            Some("enable clicking a model-effort button to switch")
        );
        assert!(
            !stats.substantial.iter().any(|p| p.contains("uuguuggu")),
            "unsent draft leaked into substantial prompts: {:?}",
            stats.substantial
        );
    }

    #[test]
    fn esc_to_cancel_working_screen_never_triggers_approval() {
        let s = "\
○ Thought for 11.8s (Examining image attachment handling...)
● Running (strings /Users/user/.local/bin/agy | grep foo)
⣷  Running command... 3s
└ Tip: Use /voice (or press f5) to record your prompt.
──────────────────────────────────────────────────────────────────
>
──────────────────────────────────────────────────────────────────
esc to cancel                           auto · Gemini Helium · high
";
        let snap = analyze_screen(s, None);
        assert_eq!(snap.state, ScreenState::Working);
        assert!(!snap.has_editor_draft);
        assert!(!snap.has_image_attachment);

        let with_draft = "\
● Running (cargo test)
⣷  Running command... 3s
──────────────────────────────────────────────────────────────────
> /Users/user/Desktop/Screenshot 2026-12-20 at 2.12.53\u{202f}AM.png ewee
──────────────────────────────────────────────────────────────────
esc to cancel                           auto · Gemini Helium · high
";
        let snap2 = analyze_screen(with_draft, None);
        assert_eq!(snap2.state, ScreenState::Working);
        assert!(snap2.has_editor_draft);
    }

    #[test]
    fn detects_image_attachment_chip_and_blocks_submission() {
        let s = "\
● Done.
──────────────────────────────────────────────────────────────────
[image] 1280x720
>
──────────────────────────────────────────────────────────────────
? for shortcuts                         auto · Gemini Helium · high
";
        let snap = analyze_screen(s, None);
        assert!(snap.has_image_attachment);
        assert!(snap.has_editor_draft);
        assert_eq!(snap.attachment_summary.as_deref(), Some("[image] 1280x720"));
        assert_ne!(snap.state, ScreenState::ApprovalPrompt);
    }

    #[test]
    fn compacts_dropped_image_paths_for_display() {
        let dropped = "/var/folders/7b/ksqsxz4s05/T/kitty-dropped-files-48EA/Screenshot 2026-12-20 at 12.01.08\u{202f}AM.png favicon";
        assert_eq!(
            compact_attachment_display(dropped),
            "[img] Screenshot 2026-12-20 at 12.01.08\u{202f}AM.png favicon"
        );
    }
}
