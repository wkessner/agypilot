use std::time::{Duration, Instant};

const C_RESET: &str = "\x1b[0m";
const C_INK: &str = "\x1b[38;5;255m";
const C_FAINT: &str = "\x1b[38;5;239m";
const C_FIELD_BG: &str = "\x1b[48;5;235m";
const C_SEL_BG: &str = "\x1b[48;5;237m";
const C_HIGHLIGHT: &str = "\x1b[48;5;24m\x1b[38;5;255m";
const C_CURSOR: &str = "\x1b[7m";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Down,
    Drag,
    Up,
    ScrollUp,
    ScrollDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseKind,
    pub col: u16, // 1-based terminal column
    pub row: u16, // 1-based terminal row
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputToken {
    Mouse(MouseEvent),
    Paste(String),
    Text(String),
    Enter,
    ShiftEnter,
    Escape,
    Tab,
    ShiftTab,
    Backspace,
    AltBackspace,
    Delete,
    Left { shift: bool, word: bool, cmd: bool },
    Right { shift: bool, word: bool, cmd: bool },
    Up { shift: bool },
    Down { shift: bool },
    Home { shift: bool },
    End { shift: bool },
    Ctrl(char),
    Alt(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualLine {
    pub start_char: usize,
    pub end_char: usize,
}

#[derive(Debug, Clone, Default)]
pub struct EditorLayout {
    pub top_row: u16,  // 1-based terminal row of first rendered editor line
    pub left_col: u16, // 1-based terminal col where text starts
    pub width: usize,
    pub lines: Vec<VisualLine>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorCommand {
    None,
    Redraw,
    Blur,
    Quit,
    ApplyToAgy,      // Ctrl+S: replace agy composer draft without submitting
    SubmitOrQueue,   // Enter: submit edited agy draft or queue
    PopQueue,        // Ctrl+K when empty: pop last queued item
}

#[derive(Debug, Clone)]
pub struct PromptEditor {
    pub text: String,
    pub cursor: usize,         // char index 0..=char_len()
    pub anchor: Option<usize>, // selection anchor (char index)
    pub focused: bool,
    pub dirty: bool,           // user edited locally; pause auto-mirror from agy
    pub last_edit_at: Option<Instant>,
    pub sync_grace_until: Option<Instant>,
    pub synced_from_agy: bool, // populated from live agy composer draft
    pub agy_draft_lines: usize,
    pub layout: EditorLayout,
    dragging: bool,
    last_click_at: Option<Instant>,
    last_click_pos: usize,
    click_streak: u8,
    scroll_row: usize,
}

impl Default for PromptEditor {
    fn default() -> Self {
        Self::new()
    }
}

impl PromptEditor {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            cursor: 0,
            anchor: None,
            focused: false,
            dirty: false,
            last_edit_at: None,
            sync_grace_until: None,
            synced_from_agy: false,
            agy_draft_lines: 1,
            layout: EditorLayout::default(),
            dragging: false,
            last_click_at: None,
            last_click_pos: 0,
            click_streak: 0,
            scroll_row: 0,
        }
    }

    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let a = self.anchor?;
        if a == self.cursor {
            None
        } else if a < self.cursor {
            Some((a, self.cursor))
        } else {
            Some((self.cursor, a))
        }
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
        self.last_edit_at = Some(Instant::now());
        self.sync_grace_until = None;
    }

    pub fn mark_synced(&mut self, synced_non_empty: bool, lines: usize) {
        self.dirty = false;
        self.last_edit_at = None;
        self.synced_from_agy = synced_non_empty;
        self.agy_draft_lines = lines.max(1);
        self.sync_grace_until = Some(Instant::now() + Duration::from_millis(700));
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.scroll_row = 0;
        self.mark_dirty();
    }

    pub fn reset_after_send(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.scroll_row = 0;
        self.dirty = false;
        self.last_edit_at = None;
        self.sync_grace_until = Some(Instant::now() + Duration::from_millis(700));
        self.synced_from_agy = false;
        self.agy_draft_lines = 1;
    }

    pub fn sync_from_agy_draft(&mut self, draft: Option<&str>, draft_lines: usize) -> bool {
        if self.focused || self.dirty {
            if draft.is_some() {
                self.agy_draft_lines = draft_lines.max(1);
            }
            return false;
        }
        if self
            .sync_grace_until
            .is_some_and(|until| Instant::now() < until)
        {
            let incoming = draft.map(str::trim).unwrap_or("");
            if incoming != self.text.trim() {
                return false;
            }
            self.sync_grace_until = None;
        }
        match draft {
            Some(d) => {
                self.agy_draft_lines = draft_lines.max(1);
                if self.text != d || !self.synced_from_agy {
                    self.text = d.to_string();
                    self.cursor = self.char_len();
                    self.anchor = None;
                    self.synced_from_agy = true;
                    return true;
                }
                false
            }
            None => {
                if self.synced_from_agy && !self.text.is_empty() {
                    self.text.clear();
                    self.cursor = 0;
                    self.anchor = None;
                    self.synced_from_agy = false;
                    self.agy_draft_lines = 1;
                    return true;
                }
                self.synced_from_agy = false;
                self.agy_draft_lines = 1;
                false
            }
        }
    }

    fn byte_index_at_char(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(self.text.len())
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.selection_range() else {
            return false;
        };
        let b_lo = self.byte_index_at_char(lo);
        let b_hi = self.byte_index_at_char(hi);
        self.text.replace_range(b_lo..b_hi, "");
        self.cursor = lo;
        self.anchor = None;
        self.mark_dirty();
        true
    }

    pub fn insert_str(&mut self, s: &str) {
        let clean: String = s
            .chars()
            .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
            .map(|c| if c == '\t' { ' ' } else { c })
            .collect();
        if clean.is_empty() {
            return;
        }
        self.delete_selection();
        let b = self.byte_index_at_char(self.cursor);
        self.text.insert_str(b, &clean);
        self.cursor += clean.chars().count();
        self.mark_dirty();
    }

    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let b_prev = self.byte_index_at_char(self.cursor - 1);
        let b_cur = self.byte_index_at_char(self.cursor);
        self.text.replace_range(b_prev..b_cur, "");
        self.cursor -= 1;
        self.mark_dirty();
    }

    pub fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let len = self.char_len();
        if self.cursor >= len {
            return;
        }
        let b_cur = self.byte_index_at_char(self.cursor);
        let b_next = self.byte_index_at_char(self.cursor + 1);
        self.text.replace_range(b_cur..b_next, "");
        self.mark_dirty();
    }

    pub fn delete_word_back(&mut self) {
        if self.delete_selection() {
            return;
        }
        let target = self.prev_word_pos(self.cursor);
        if target < self.cursor {
            let b_lo = self.byte_index_at_char(target);
            let b_hi = self.byte_index_at_char(self.cursor);
            self.text.replace_range(b_lo..b_hi, "");
            self.cursor = target;
            self.mark_dirty();
        }
    }

    fn prev_word_pos(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = from.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        if i == 0 {
            return 0;
        }
        let is_word = is_word_char(chars[i - 1]);
        while i > 0 && !chars[i - 1].is_whitespace() && is_word_char(chars[i - 1]) == is_word {
            i -= 1;
        }
        i
    }

    fn next_word_pos(&self, from: usize) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let len = chars.len();
        let mut i = from.min(len);
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            return len;
        }
        let is_word = is_word_char(chars[i]);
        while i < len && !chars[i].is_whitespace() && is_word_char(chars[i]) == is_word {
            i += 1;
        }
        i
    }

    fn set_cursor(&mut self, next: usize, extend_sel: bool) {
        let clamped = next.min(self.char_len());
        if extend_sel {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
            self.cursor = clamped;
            if self.anchor == Some(self.cursor) {
                self.anchor = None;
            }
        } else {
            self.cursor = clamped;
            self.anchor = None;
        }
    }

    pub fn move_left(&mut self, extend_sel: bool, word: bool, cmd: bool) {
        if !extend_sel {
            if let Some((lo, _)) = self.selection_range() {
                if !word && !cmd {
                    self.cursor = lo;
                    self.anchor = None;
                    return;
                }
            }
        }
        let target = if cmd {
            0
        } else if word {
            self.prev_word_pos(self.cursor)
        } else {
            self.cursor.saturating_sub(1)
        };
        self.set_cursor(target, extend_sel);
    }

    pub fn move_right(&mut self, extend_sel: bool, word: bool, cmd: bool) {
        if !extend_sel {
            if let Some((_, hi)) = self.selection_range() {
                if !word && !cmd {
                    self.cursor = hi;
                    self.anchor = None;
                    return;
                }
            }
        }
        let len = self.char_len();
        let target = if cmd {
            len
        } else if word {
            self.next_word_pos(self.cursor)
        } else {
            (self.cursor + 1).min(len)
        };
        self.set_cursor(target, extend_sel);
    }

    pub fn move_vertical(&mut self, delta: isize, extend_sel: bool) {
        let width = self.layout.width.max(16);
        let all_lines = wrap_editor_lines(&self.text, width);
        if all_lines.len() <= 1 {
            let target = if delta < 0 { 0 } else { self.char_len() };
            self.set_cursor(target, extend_sel);
            return;
        }
        let (cur_row, cur_col) = locate_cursor_in_lines(&all_lines, self.cursor);
        let next_row = (cur_row as isize + delta).clamp(0, (all_lines.len() - 1) as isize) as usize;
        let line = all_lines[next_row];
        let line_len = line.end_char.saturating_sub(line.start_char);
        let target = line.start_char + cur_col.min(line_len);
        self.set_cursor(target, extend_sel);
    }

    pub fn select_all(&mut self) {
        let len = self.char_len();
        if len > 0 {
            self.anchor = Some(0);
            self.cursor = len;
        }
    }

    pub fn select_word_at(&mut self, pos: usize) {
        let chars: Vec<char> = self.text.chars().collect();
        let len = chars.len();
        if len == 0 {
            return;
        }
        let idx = pos.min(len.saturating_sub(1));
        let ws = chars[idx].is_whitespace();
        let word = is_word_char(chars[idx]);
        let mut lo = idx;
        while lo > 0
            && chars[lo - 1].is_whitespace() == ws
            && (ws || is_word_char(chars[lo - 1]) == word)
        {
            lo -= 1;
        }
        let mut hi = idx + 1;
        while hi < len
            && chars[hi].is_whitespace() == ws
            && (ws || is_word_char(chars[hi]) == word)
        {
            hi += 1;
        }
        self.anchor = Some(lo);
        self.cursor = hi;
    }

    pub fn hit_test(&self, col: u16, row: u16) -> Option<usize> {
        if self.layout.lines.is_empty() || row < self.layout.top_row {
            return None;
        }
        let rel_row = (row - self.layout.top_row) as usize;
        if rel_row >= self.layout.lines.len() {
            return None;
        }
        let line = self.layout.lines[rel_row];
        let rel_col = col.saturating_sub(self.layout.left_col) as usize;
        let line_len = line.end_char.saturating_sub(line.start_char);
        Some(line.start_char + rel_col.min(line_len))
    }

    /// Map a mouse event during an active drag even if pointer drifts slightly above/below editor.
    fn hit_test_clamped(&self, col: u16, row: u16) -> usize {
        if self.layout.lines.is_empty() {
            return self.cursor;
        }
        let rel_row = if row < self.layout.top_row {
            0
        } else {
            ((row - self.layout.top_row) as usize).min(self.layout.lines.len() - 1)
        };
        let line = self.layout.lines[rel_row];
        let rel_col = col.saturating_sub(self.layout.left_col) as usize;
        let line_len = line.end_char.saturating_sub(line.start_char);
        line.start_char + rel_col.min(line_len)
    }

    /// Returns `Some(true)` if handled inside editor (redraw), `Some(false)` if click outside blurred it, `None` if unrelated.
    pub fn handle_mouse(&mut self, ev: MouseEvent) -> Option<bool> {
        match ev.kind {
            MouseKind::Down => {
                if let Some(pos) = self.hit_test(ev.col, ev.row) {
                    let now = Instant::now();
                    let multi = self
                        .last_click_at
                        .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(450))
                        && self.last_click_pos.abs_diff(pos) <= 1;
                    self.click_streak = if multi {
                        (self.click_streak + 1).min(3)
                    } else {
                        1
                    };
                    self.last_click_at = Some(now);
                    self.last_click_pos = pos;
                    self.focused = true;

                    match self.click_streak {
                        2 => {
                            self.select_word_at(pos);
                            self.dragging = false;
                        }
                        3 => {
                            self.select_all();
                            self.dragging = false;
                        }
                        _ => {
                            self.cursor = pos;
                            self.anchor = Some(pos);
                            self.dragging = true;
                        }
                    }
                    Some(true)
                } else if self.focused {
                    self.focused = false;
                    self.dragging = false;
                    self.anchor = None;
                    Some(false)
                } else {
                    None
                }
            }
            MouseKind::Drag => {
                if !self.dragging {
                    return None;
                }
                let pos = self.hit_test_clamped(ev.col, ev.row);
                if self.anchor.is_none() {
                    self.anchor = Some(self.cursor);
                }
                self.cursor = pos;
                Some(true)
            }
            MouseKind::Up => {
                if !self.dragging {
                    return None;
                }
                self.dragging = false;
                if self.anchor == Some(self.cursor) {
                    self.anchor = None;
                }
                Some(true)
            }
            MouseKind::ScrollUp | MouseKind::ScrollDown => None,
        }
    }

    pub fn apply_token(&mut self, token: InputToken) -> EditorCommand {
        match token {
            InputToken::Mouse(ev) => match self.handle_mouse(ev) {
                Some(true) => EditorCommand::Redraw,
                Some(false) => EditorCommand::Blur,
                None => EditorCommand::None,
            },
            InputToken::Ctrl('c') => EditorCommand::Quit,
            InputToken::Escape => {
                if self.selection_range().is_some() {
                    self.clear_selection();
                    EditorCommand::Redraw
                } else {
                    self.focused = false;
                    self.dragging = false;
                    EditorCommand::Blur
                }
            }
            InputToken::Enter => EditorCommand::SubmitOrQueue,
            InputToken::ShiftEnter => {
                self.insert_str("\n");
                EditorCommand::Redraw
            }
            InputToken::Ctrl('s') => EditorCommand::ApplyToAgy,
            InputToken::Ctrl('a') => {
                self.select_all();
                EditorCommand::Redraw
            }
            InputToken::Ctrl('e') => {
                self.set_cursor(self.char_len(), false);
                EditorCommand::Redraw
            }
            InputToken::Ctrl('u') => {
                self.clear();
                EditorCommand::Redraw
            }
            InputToken::Ctrl('w') | InputToken::AltBackspace => {
                self.delete_word_back();
                EditorCommand::Redraw
            }
            InputToken::Ctrl('k') => {
                if self.is_empty() {
                    EditorCommand::PopQueue
                } else if self.delete_selection() {
                    EditorCommand::Redraw
                } else {
                    let b = self.byte_index_at_char(self.cursor);
                    self.text.truncate(b);
                    self.mark_dirty();
                    EditorCommand::Redraw
                }
            }
            InputToken::Backspace => {
                self.backspace();
                EditorCommand::Redraw
            }
            InputToken::Delete => {
                self.delete_forward();
                EditorCommand::Redraw
            }
            InputToken::Left { shift, word, cmd } => {
                self.move_left(shift, word, cmd);
                EditorCommand::Redraw
            }
            InputToken::Right { shift, word, cmd } => {
                self.move_right(shift, word, cmd);
                EditorCommand::Redraw
            }
            InputToken::Up { shift } => {
                self.move_vertical(-1, shift);
                EditorCommand::Redraw
            }
            InputToken::Down { shift } => {
                self.move_vertical(1, shift);
                EditorCommand::Redraw
            }
            InputToken::Home { shift } => {
                self.set_cursor(0, shift);
                EditorCommand::Redraw
            }
            InputToken::End { shift } => {
                self.set_cursor(self.char_len(), shift);
                EditorCommand::Redraw
            }
            InputToken::Alt('b') => {
                self.move_left(false, true, false);
                EditorCommand::Redraw
            }
            InputToken::Alt('f') => {
                self.move_right(false, true, false);
                EditorCommand::Redraw
            }
            InputToken::Paste(s) | InputToken::Text(s) => {
                self.insert_str(&s);
                EditorCommand::Redraw
            }
            InputToken::Tab | InputToken::ShiftTab | InputToken::Ctrl(_) | InputToken::Alt(_) => {
                EditorCommand::None
            }
        }
    }

    pub fn desired_rows(&self, width: usize, max_rows: usize) -> usize {
        let cap = max_rows.max(1);
        if self.text.is_empty() {
            return 1;
        }
        wrap_editor_lines(&self.text, width.max(16)).len().clamp(1, cap)
    }

    pub fn render_rows(
        &mut self,
        top_row: u16,
        left_col: u16,
        width: usize,
        max_rows: usize,
        placeholder: &str,
        suffix_hint: &str,
    ) -> Vec<String> {
        let w = width.max(16);
        let cap = max_rows.max(1);
        let bg = if self.focused { C_SEL_BG } else { C_FIELD_BG };

        if self.text.is_empty() {
            self.scroll_row = 0;
            self.layout = EditorLayout {
                top_row,
                left_col,
                width: w,
                lines: vec![VisualLine {
                    start_char: 0,
                    end_char: 0,
                }],
            };
            let line = if self.focused {
                let rest = if placeholder.chars().count() > 1 {
                    let mut it = placeholder.chars();
                    let first = it.next().unwrap_or(' ');
                    let tail: String = it.collect();
                    format!("{bg}{C_CURSOR}{first}{C_RESET}{bg}{C_FAINT}{tail}{C_RESET}")
                } else {
                    format!("{bg}{C_CURSOR} {C_RESET}")
                };
                rest
            } else {
                format!("{bg}{C_FAINT}{placeholder}{C_RESET}")
            };
            return vec![line];
        }

        let all_lines = wrap_editor_lines(&self.text, w);
        let (cur_row, _) = locate_cursor_in_lines(&all_lines, self.cursor);

        if cur_row < self.scroll_row {
            self.scroll_row = cur_row;
        } else if cur_row >= self.scroll_row + cap {
            self.scroll_row = cur_row + 1 - cap;
        }
        let max_scroll = all_lines.len().saturating_sub(cap);
        if self.scroll_row > max_scroll {
            self.scroll_row = max_scroll;
        }

        let visible_lines: Vec<VisualLine> = all_lines
            .iter()
            .skip(self.scroll_row)
            .take(cap)
            .copied()
            .collect();

        self.layout = EditorLayout {
            top_row,
            left_col,
            width: w,
            lines: visible_lines.clone(),
        };

        let chars: Vec<char> = self.text.chars().collect();
        let sel = self.selection_range();
        let mut rendered = Vec::with_capacity(visible_lines.len());

        for (v_idx, vl) in visible_lines.iter().enumerate() {
            let mut out = String::new();
            out.push_str(bg);

            for ci in vl.start_char..vl.end_char {
                let ch = chars[ci];
                let disp = if ch == '\n' { ' ' } else { ch };
                let in_sel = sel.is_some_and(|(lo, hi)| ci >= lo && ci < hi);
                let is_cur = self.focused && ci == self.cursor;
                if is_cur {
                    out.push_str(C_CURSOR);
                    out.push(disp);
                    out.push_str(C_RESET);
                    out.push_str(bg);
                } else if in_sel {
                    out.push_str(C_HIGHLIGHT);
                    out.push(disp);
                    out.push_str(C_RESET);
                    out.push_str(bg);
                } else {
                    out.push_str(C_INK);
                    out.push(disp);
                }
            }

            // Cursor sitting right at end of this visual line
            let is_end_cursor = self.focused
                && self.cursor == vl.end_char
                && (v_idx + 1 == visible_lines.len()
                    || visible_lines
                        .get(v_idx + 1)
                        .is_some_and(|next| next.start_char > self.cursor));
            if is_end_cursor {
                out.push_str(C_CURSOR);
                out.push(' ');
                out.push_str(C_RESET);
                out.push_str(bg);
            }

            // Append compact suffix hint on the final rendered row if space remains
            if v_idx + 1 == visible_lines.len() && !suffix_hint.is_empty() {
                let used = (vl.end_char - vl.start_char) + usize::from(is_end_cursor);
                let hint_w = suffix_hint.chars().count();
                if used + hint_w <= w {
                    out.push_str(C_FAINT);
                    out.push_str(suffix_hint);
                }
            }

            out.push_str(C_RESET);
            rendered.push(out);
        }
        rendered
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')
}

pub fn wrap_editor_lines(text: &str, width: usize) -> Vec<VisualLine> {
    let w = width.max(1);
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![VisualLine {
            start_char: 0,
            end_char: 0,
        }];
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut col = 0usize;
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '\n' {
            lines.push(VisualLine {
                start_char: start,
                end_char: i,
            });
            start = i + 1;
            col = 0;
        } else {
            if col >= w {
                lines.push(VisualLine {
                    start_char: start,
                    end_char: i,
                });
                start = i;
                col = 0;
            }
            col += 1;
        }
    }
    lines.push(VisualLine {
        start_char: start,
        end_char: chars.len(),
    });
    lines
}

fn locate_cursor_in_lines(lines: &[VisualLine], cursor: usize) -> (usize, usize) {
    for (idx, line) in lines.iter().enumerate() {
        let is_last = idx + 1 == lines.len();
        if cursor >= line.start_char
            && (cursor < line.end_char
                || (cursor == line.end_char
                    && (is_last || lines[idx + 1].start_char > cursor)))
        {
            return (idx, cursor - line.start_char);
        }
    }
    let last = lines.len().saturating_sub(1);
    (last, cursor.saturating_sub(lines[last].start_char))
}

/// Tokenize raw terminal stdin bytes into structured keyboard, mouse (SGR), and paste tokens.
pub fn parse_input_tokens(bytes: &[u8]) -> Vec<InputToken> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        // Bracketed paste: \x1b[200~ ... \x1b[201~
        if bytes[i..].starts_with(b"\x1b[200~") {
            let start = i + 6;
            if let Some(rel_end) = bytes[start..].windows(6).position(|w| w == b"\x1b[201~") {
                let s = String::from_utf8_lossy(&bytes[start..start + rel_end])
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                out.push(InputToken::Paste(s));
                i = start + rel_end + 6;
                continue;
            } else {
                let s = String::from_utf8_lossy(&bytes[start..])
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                out.push(InputToken::Paste(s));
                break;
            }
        }

        // SGR Mouse: \x1b[<btn;col;rowM or \x1b[<btn;col;rowm
        if bytes[i..].starts_with(b"\x1b[<") {
            if let Some((ev, consumed)) = parse_sgr_mouse(&bytes[i..]) {
                out.push(InputToken::Mouse(ev));
                i += consumed;
                continue;
            }
        }

        if bytes[i] == 0x1b {
            if i + 1 == bytes.len() {
                out.push(InputToken::Escape);
                i += 1;
                continue;
            }
            if bytes[i + 1] == b'[' {
                if let Some((tok, consumed)) = parse_csi(&bytes[i..]) {
                    if let Some(t) = tok {
                        out.push(t);
                    }
                    i += consumed;
                    continue;
                }
            }
            if bytes[i + 1] == b'O' && i + 2 < bytes.len() {
                let tok = match bytes[i + 2] {
                    b'A' => Some(InputToken::Up { shift: false }),
                    b'B' => Some(InputToken::Down { shift: false }),
                    b'C' => Some(InputToken::Right {
                        shift: false,
                        word: false,
                        cmd: false,
                    }),
                    b'D' => Some(InputToken::Left {
                        shift: false,
                        word: false,
                        cmd: false,
                    }),
                    b'H' => Some(InputToken::Home { shift: false }),
                    b'F' => Some(InputToken::End { shift: false }),
                    _ => None,
                };
                if let Some(t) = tok {
                    out.push(t);
                }
                i += 3;
                continue;
            }
            // Alt+Backspace (\x1b\x7f or \x1b\x08)
            if matches!(bytes[i + 1], 0x7f | 0x08) {
                out.push(InputToken::AltBackspace);
                i += 2;
                continue;
            }
            // Alt+char (e.g. \x1bb, \x1bf, \x1bt, \x1bw)
            if bytes[i + 1].is_ascii_graphic() {
                out.push(InputToken::Alt((bytes[i + 1] as char).to_ascii_lowercase()));
                i += 2;
                continue;
            }
            out.push(InputToken::Escape);
            i += 1;
            continue;
        }

        match bytes[i] {
            b'\r' | b'\n' => {
                out.push(InputToken::Enter);
                i += 1;
            }
            b'\t' => {
                out.push(InputToken::Tab);
                i += 1;
            }
            0x7f | 0x08 => {
                out.push(InputToken::Backspace);
                i += 1;
            }
            b @ 0x01..=0x1a => {
                let ch = (b'a' + (b - 1)) as char;
                out.push(InputToken::Ctrl(ch));
                i += 1;
            }
            b if b < 0x20 => {
                i += 1;
            }
            _ => {
                // Collect contiguous UTF-8 non-control text until next control/ESC byte
                let start = i;
                while i < bytes.len() && bytes[i] >= 0x20 && bytes[i] != 0x7f {
                    i += 1;
                }
                let s = String::from_utf8_lossy(&bytes[start..i]).to_string();
                if !s.is_empty() {
                    out.push(InputToken::Text(s));
                }
            }
        }
    }
    out
}

fn parse_sgr_mouse(slice: &[u8]) -> Option<(MouseEvent, usize)> {
    // Format: \x1b[<btn;col;rowM  (or 'm' for release)
    if !slice.starts_with(b"\x1b[<") {
        return None;
    }
    let mut end = 3usize;
    while end < slice.len() {
        let b = slice[end];
        if b == b'M' || b == b'm' {
            let body = std::str::from_utf8(&slice[3..end]).ok()?;
            let mut parts = body.split(';');
            let btn: u16 = parts.next()?.parse().ok()?;
            let col: u16 = parts.next()?.parse().ok()?;
            let row: u16 = parts.next()?.parse().ok()?;
            let kind = if b == b'm' {
                MouseKind::Up
            } else if btn == 64 {
                MouseKind::ScrollUp
            } else if btn == 65 {
                MouseKind::ScrollDown
            } else if (btn & 32) != 0 {
                MouseKind::Drag
            } else if (btn & 3) == 0 {
                MouseKind::Down
            } else {
                return Some((
                    MouseEvent {
                        kind: MouseKind::Up,
                        col,
                        row,
                    },
                    end + 1,
                ));
            };
            return Some((MouseEvent { kind, col, row }, end + 1));
        }
        if !b.is_ascii_digit() && b != b';' {
            return None;
        }
        end += 1;
    }
    None
}

fn parse_csi(slice: &[u8]) -> Option<(Option<InputToken>, usize)> {
    if !slice.starts_with(b"\x1b[") {
        return None;
    }
    let mut end = 2usize;
    while end < slice.len() {
        let b = slice[end];
        if (0x40..=0x7e).contains(&b) {
            let params = std::str::from_utf8(&slice[2..end]).unwrap_or("");
            let final_ch = b as char;
            let consumed = end + 1;
            let tok = decode_csi(params, final_ch);
            return Some((tok, consumed));
        }
        end += 1;
    }
    None
}

fn decode_csi(params: &str, final_ch: char) -> Option<InputToken> {
    let mut nums = params.split(';').filter_map(|p| p.parse::<u32>().ok());
    let first = nums.next();
    let second = nums.next();

    // Kitty CSI-u: \x1b[<codepoint>;<mod>u
    if final_ch == 'u' {
        let code = first?;
        let mods = second.unwrap_or(1).saturating_sub(1);
        let shift = (mods & 1) != 0;
        let alt = (mods & 2) != 0;
        let ctrl = (mods & 4) != 0;
        let super_key = (mods & 8) != 0;
        return match code {
            13 => Some(if shift {
                InputToken::ShiftEnter
            } else {
                InputToken::Enter
            }),
            9 => Some(if shift {
                InputToken::ShiftTab
            } else {
                InputToken::Tab
            }),
            27 => Some(InputToken::Escape),
            127 => Some(if alt || super_key {
                InputToken::AltBackspace
            } else {
                InputToken::Backspace
            }),
            c if (ctrl || super_key) && (97..=122).contains(&c) => {
                Some(InputToken::Ctrl((c as u8) as char))
            }
            c if alt && (97..=122).contains(&c) => Some(InputToken::Alt((c as u8) as char)),
            _ => None,
        };
    }

    let mods = second.unwrap_or(1).saturating_sub(1);
    let shift = (mods & 1) != 0;
    let alt = (mods & 2) != 0;
    let ctrl = (mods & 4) != 0;
    let super_key = (mods & 8) != 0;

    match final_ch {
        'A' => Some(InputToken::Up { shift }),
        'B' => Some(InputToken::Down { shift }),
        'C' => Some(InputToken::Right {
            shift,
            word: alt || ctrl,
            cmd: super_key,
        }),
        'D' => Some(InputToken::Left {
            shift,
            word: alt || ctrl,
            cmd: super_key,
        }),
        'H' => Some(InputToken::Home { shift }),
        'F' => Some(InputToken::End { shift }),
        'Z' => Some(InputToken::ShiftTab),
        '~' => match first {
            Some(1) | Some(7) => Some(InputToken::Home { shift }),
            Some(3) => Some(InputToken::Delete),
            Some(4) | Some(8) => Some(InputToken::End { shift }),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_drag_highlight_and_delete_selection() {
        let mut ed = PromptEditor::new();
        ed.insert_str("fix the broken auth bug");
        ed.focused = true;
        let _ = ed.render_rows(10, 2, 40, 3, "prompt", "");

        // Click at col 6 ("fix t|he..." -> index 4) and drag to col 16 (index 14: "the broken")
        ed.handle_mouse(MouseEvent {
            kind: MouseKind::Down,
            col: 6,
            row: 10,
        });
        ed.handle_mouse(MouseEvent {
            kind: MouseKind::Drag,
            col: 16,
            row: 10,
        });
        ed.handle_mouse(MouseEvent {
            kind: MouseKind::Up,
            col: 16,
            row: 10,
        });
        assert_eq!(ed.selection_range(), Some((4, 14)));

        // Backspace deletes the highlighted range
        ed.backspace();
        assert_eq!(ed.text, "fix  auth bug");
        assert_eq!(ed.selection_range(), None);
        assert_eq!(ed.cursor, 4);
    }

    #[test]
    fn typing_replaces_highlighted_selection() {
        let mut ed = PromptEditor::new();
        ed.insert_str("hello world");
        ed.anchor = Some(6);
        ed.cursor = 11;
        ed.insert_str("agyp");
        assert_eq!(ed.text, "hello agyp");
        assert_eq!(ed.selection_range(), None);
    }

    #[test]
    fn shift_arrows_and_ctrl_a_select_and_delete() {
        let mut ed = PromptEditor::new();
        ed.insert_str("alpha beta gamma");
        ed.move_left(true, true, false); // select "gamma"
        assert_eq!(ed.selection_range(), Some((11, 16)));
        ed.delete_forward();
        assert_eq!(ed.text, "alpha beta ");

        ed.select_all();
        assert_eq!(ed.selection_range(), Some((0, 11)));
        ed.backspace();
        assert_eq!(ed.text, "");
    }

    #[test]
    fn parses_sgr_mouse_and_modified_arrows_and_paste() {
        let toks = parse_input_tokens(b"\x1b[<0;12;5M\x1b[<32;18;5M\x1b[<0;18;5m\x1b[1;2D");
        assert_eq!(
            toks,
            vec![
                InputToken::Mouse(MouseEvent {
                    kind: MouseKind::Down,
                    col: 12,
                    row: 5,
                }),
                InputToken::Mouse(MouseEvent {
                    kind: MouseKind::Drag,
                    col: 18,
                    row: 5,
                }),
                InputToken::Mouse(MouseEvent {
                    kind: MouseKind::Up,
                    col: 18,
                    row: 5,
                }),
                InputToken::Left {
                    shift: true,
                    word: false,
                    cmd: false,
                },
            ]
        );

        let pasted = parse_input_tokens(b"\x1b[200~hello world\x1b[201~");
        assert_eq!(pasted, vec![InputToken::Paste("hello world".to_string())]);
    }

    #[test]
    fn double_click_selects_word() {
        let mut ed = PromptEditor::new();
        ed.insert_str("edit foo_bar baz");
        ed.focused = true;
        let _ = ed.render_rows(5, 2, 40, 2, "prompt", "");

        // Click twice inside "foo_bar" (char idx 7 -> col 9)
        ed.handle_mouse(MouseEvent {
            kind: MouseKind::Down,
            col: 9,
            row: 5,
        });
        ed.handle_mouse(MouseEvent {
            kind: MouseKind::Up,
            col: 9,
            row: 5,
        });
        ed.handle_mouse(MouseEvent {
            kind: MouseKind::Down,
            col: 9,
            row: 5,
        });
        assert_eq!(ed.selection_range(), Some((5, 12)));
        ed.backspace();
        assert_eq!(ed.text, "edit  baz");
    }
}
