# agypilot

Makes AGY nice to interact with; not sucky. Grants bare minimum 2026 tui features. Yuh. Works with kitty terminal emulator

> **Disclaimer:** This is unapologetic **agent slop** — built iteratively with coding agents for personal daily use. The code is mostly one large `main.rs` plus pragmatic regexes, and it won't win any architecture awards. That said, **it works solid** and handles real daily work reliably.

A Rust TUI supervisor for open **Kitty** and **tmux** [`agy`](https://antigravity.google) & `codex` sessions.

---

## Table of Contents

1. [Session Discovery & Backends](#1-session-discovery--backends)
2. [Chooser & Tabbed TUI](#2-chooser--tabbed-tui)
3. [Screen Analysis & Prompt Extraction](#3-screen-analysis--prompt-extraction)
4. [Supervision Modes & Execution Loop](#4-supervision-modes--execution-loop)
5. [LLM Judge Daemon & Conversation Lease](#5-llm-judge-daemon--conversation-lease)
6. [Hard Safety Gate](#6-hard-safety-gate)
7. [Editable Prompt Bar & Queue](#7-editable-prompt-bar--queue)
8. [Model & Effort Switcher](#8-model--effort-switcher)
9. [Image Attachments & Shell-Mode Guards](#9-image-attachments--shell-mode-guards)
10. [Model Transmission Harness](#10-model-transmission-harness)
11. [CLI Options](#cli-options)
12. [Keybindings](#keybindings)
13. [Build, Install & Setup](#build-install--setup)
14. [File Map](#file-map)

---

## 1. Session Discovery & Backends

Implemented in [`src/kitty.rs`](src/kitty.rs).

- **Backends:**
  - **Kitty** — queries `kitty @ ls`, reads screens with `kitty @ get-text --extent screen|all`, and sends input via `kitty @ send-key` and `kitty @ send-text --stdin`. Auto-discovers sockets from `KITTY_LISTEN_ON`, `/tmp/kitty-rc*`, and `/tmp/mykitty*`, falling back to TTY-based remote control when no socket is set.
  - **tmux** — queries `tmux list-panes -a`, reads via `tmux capture-pane -p` (`-S -120` for `all`), and sends input via `tmux send-keys` (`-l` for literal text). Skips its own `TMUX_PANE`.
- **Scopes:**
  - `auto` (default) — scopes to the current Kitty tab if it contains any agent session, otherwise discovers globally across Kitty and tmux.
  - `--tab` — restricts discovery to the current Kitty tab and exits automatically when no agent sessions remain in that tab.
  - `--global` / `-G` — discovers across all Kitty OS windows/tabs and tmux panes.
- **Classification & filtering:** labels each pane as `agy`, `codex`, `vm/tmux` (`limactl`, `tmux`, `ssh`), `agent` (`claude`), or `shell`. Excludes `agypilot`/`agyp`/`agyl` itself, headless judge subprocesses (`--disable-slash-commands` with `you are agypilot`), plain shells (unless `--all`), and sleeping `kitty-wake` wrapper segments until their child agent process is running.
- **Prioritization:** sorts non-shell panes first, then same-tab Kitty panes, panes flagged `needs_attention` / `has_activity` / `is_focused`, most recently focused, tmux activity timestamp, creation time, and window/tab IDs.
- **Live lifecycle sync:** refreshes session lists every 1s, updates metadata for open tabs, opens newly spawned sessions in scope (unless manually closed during the run), removes tabs for exited/returned-to-shell sessions, and exits cleanly when a `--tab` host tab loses its other windows or a single `--session` target closes.

---

## 2. Chooser & Tabbed TUI

Implemented in [`src/main.rs`](src/main.rs).

- **Terminal handling (`TtyGuard`):** enters the alternate screen, hides the hardware cursor, sets raw-ish `stty -icanon -echo -isig -ixon -ixoff min 0 time 1` (disabling XON/XOFF so `Ctrl+S` reaches the app), enables SGR mouse reporting (`1000`/`1002`/`1006`) and bracketed paste (`2004`), and restores everything cleanly on drop.
- **Tab bar:** displays `agypilot`, `chooser`, and each open session tab (`win:<id>` or `pane:<id>`) paired with its live status (`judging`, `paused`, `approval`, `working`, `idle`).
- **Chooser view:** paginated list of 3-row session cells showing kind tag, ID, summarized foreground command, live state, `open` badge, shortened working directory, and latest prompt preview (refreshed incrementally every 2s in the background, compacted for dropped image paths).
- **Session tab view:**
  - **Header** (hidden in compact layouts `< 72 cols` or `< 28 rows`): session kind/ID, `dir`, state + idle/question countdown, `(dry)` marker, `steers X/Y`, judge model, and optional pinned `goal`.
  - **Prompt half:** header (`prompt` + right-aligned `N sent`), editable `› ` prompt bar (`1..=4` wrapped lines), up to 3 queued prompt rows (`q1..q3`), latest sent prompt, and prior substantial multi-word prompts (`· ...`).
  - **Response half:** bottom-anchored wrapped tail of the target session's output (up to 24 non-empty non-footer lines).
  - **Model/effort bar:** 2×3 row of clickable Helium and Neon presets (see [Model & Effort Switcher](#8-model--effort-switcher)).
  - **Status/time rows:** previous log line (faded) above the current timestamped action/tag line, right-aligned with the live mode word (`complete`, `approve`, or `all`).
  - **Legend:** switches dynamically between focused-editor hints and navigation hints, wrapping cleanly into 2 rows below 80 columns so mouse hitboxes stay aligned.
- **Non-interactive mode:** running with `--session <id>` without a TTY streams timestamped single-line logs directly to stdout.

---

## 3. Screen Analysis & Prompt Extraction

Implemented in [`src/screen.rs`](src/screen.rs).

- **Normalization:** strips ANSI CSI/OSC sequences and `\r`, trims trailing whitespace, drops horizontal rule lines (`---`, `───`, `===`, etc.), and filters volatile footers (`? for shortcuts`, `context left`, `esc to cancel`, and model status lines) from hashing and approval checks.
- **Stable hashing:** computes an FNV-1a hash over the normalized visible screen (excluding volatile footers) to detect real screen changes without thrashing on spinner/status redraws.
- **State classification (`ScreenState`):**
  - `ApprovalPrompt` — matches real permission/confirmation menus (`allow once`, `always allow`, `bypass sandbox`, `permission required`, `wants to run`, `run command?:`, `confirm tool`, `would you like to run`, `yes, proceed`, `don't ask again`, `no, and tell codex`, `press enter to confirm`, `[y/n]`, `esc to deny|reject`, `ctrl+k to approve`, `do you want to proceed|allow|run`, numbered `1. Allow/Approve/Deny/Reject/Yes, proceed`) and multi-choice question menus (`question N/N:`, `↑/↓ navigate`, `enter submit`), unless an editor draft or image attachment chip is active.
  - `Working` — matches Braille spinner glyphs (`U+2800`–`U+28FF`), clock/bullet activity lines (`thinking`, `thought`, `working`, `running`, `searching`, `reading`, `editing`, `planning`, `compiling`, `fetching`, `loading`), `running command...`, `esc to interrupt`, and `esc to cancel` in the bottom footer lines.
  - `IdleOrPrompt` — fallback when neither approval nor active work is detected.
- **Draft detection (`find_editor_draft`):** scans the bottom 24 lines for `› `, `❯ `, `> `, `You: `, `User: `, bare prompt glyphs, and `!`/`!!` bang shell lines (ignoring placeholders like `Write tests for @filename`, menu cursors like `> 1. Allow once`, and slash-command autocomplete rows below an active `/...` line), collecting up to 12 wrapped continuation lines.
- **Prompt history (`extract_prompt_stats`):** scans up to the last 4,000 scrollback lines while excluding any live unsent composer draft at the bottom, deduplicates consecutive identical entries, counts `total_sent`, tracks `latest`, and collects substantial prompts (3+ words, or 2+ words with 14+ chars).
- **Active model parsing (`extract_active_model_slug`):** inspects the bottom 6 lines for `helium`/`neon`/`hydrogen`/`carbon` combined with `low`/`medium`/`high`/`xhigh`/`extra` to highlight the live preset pill.
- **Text formatting helpers:** `truncate_clean` (word/token-boundary aware), `shorten_path_clean` (component-boundary aware with `~`), and `wrap_clean`.

---

## 4. Supervision Modes & Execution Loop

Implemented in [`src/main.rs`](src/main.rs).

- **Modes** (cycle per tab with `Shift+Tab`, set startup default with `--mode`, `-A`, or `-ao`):
  - `complete` — evaluates approval/question menus (after 900ms stability) and idle prompts (after `--idle` seconds, default 8s) with the judge daemon; can approve, deny, send keys, steer, escalate, or wait.
  - `approve` — evaluates only approval/question menus; never sends autonomous idle steers.
  - `all` (default) — bypasses the judge for approval/question prompts and sends `Return` after a 250ms settle (`5s` for `Question N/N:` menus) with an 800ms minimum spacing between `all`-mode sends.
- **Pre-send guards:**
  - Before executing an async judge action (`Approve`/`Deny`/`Steer`/`Keys`), discards the result if paused, mode changed, or screen hash drifted; re-captures the live screen and skips if a draft or image attachment appeared.
  - Before `all`-mode `Return`, requires `!editor.dirty`, `!has_image_attachment`, and re-captures the live screen to confirm `ApprovalPrompt` with no draft or attachment.
  - Before draining the prompt queue, requires `IdleOrPrompt` for 5s, cooldown elapsed, `!editor.dirty`, `!has_image_attachment`, and a live screen re-check.
- **Rate limits & recovery:**
  - Per-tab polling (`--poll`, default 2s; tightened to 50ms on `ApprovalPrompt` and 250ms otherwise in active `all` mode).
  - Action cooldown (`--cooldown`, default 4s, minimum 1s).
  - Consecutive steer cap (`--max-steers`, default 12); escalates and rings bell (`\x07`, disable with `--no-bell`/`-B`/`-nb`) when reached; resets on `Working` or `Approve`.
  - Pause/resume per tab (`Space` or `p`), manual re-evaluation (`e` or `r`), and `--dry-run` (`-d`/`-dr`) which logs every planned action (`dry-ok`, `dry-no`, `dry-str`, `dry-key`, `dry-all`, `dry-q`, `dry-ed`, `dry-snd`, `dry-mdl`) without sending keystrokes.

---

## 5. LLM Judge Daemon & Conversation Lease

Implemented in [`src/judge.rs`](src/judge.rs).

- **Single background worker:** spawns one `judge-daemon` thread communicating over `mpsc` channels so the UI loop never blocks while evaluating.
- **Invocation:** runs `agy` headless with `--model <slug>` (default `gemini-4-hydrogen-medium`, override with `--model`/`-m`) and enforces a strict JSON output schema (`DECISION_SCHEMA`):
  - `action`: `approve` | `deny` | `steer` | `keys` | `escalate` | `wait`
  - `keys`: array of key names (Kitty/tmux normalized in `src/kitty.rs`)
  - `text`: optional message (steer text or denial redirect)
  - `reason`: concise rationale (<= 12 words)
  - `risk`: `low` | `medium` | `high`
- **Prompt structure (`build_prompt`):** supplies session kind, `cwd`, active mode rule, optional pinned `--goal`, detected state, deduplicated preceding response context, active bottom excerpt (up to 18 lines), and up to 8 recent supervisor actions to prevent loops.
- **Cross-process conversation reuse (`ConvLease`):** stores the active conversation ID, model, turn count, and up to 2 tracked IDs in `~/.cache/agypilot/judge-conv.json`, guarded by a PID-liveness-checked lock file (`judge-conv.lock`, waiting up to 6s and cleaning stale locks from dead PIDs). Reuses one session across evaluations, rotating every 40 turns or when `--model` changes, and retiring older IDs with `agy conversations clean --yes`. If `agy` reports a missing/unknown conversation, automatically resets and retries fresh.

---

## 6. Hard Safety Gate

Implemented in [`src/safety.rs`](src/safety.rs).

Runs deterministically on the visible prompt excerpt **both before submitting an approval prompt to the judge and again before executing any judge `Approve` or `Keys` action**. Blocked commands are overridden to `escalate` (with terminal bell unless `--no-bell`) regardless of model decision.

| Rule | Examples blocked |
|---|---|
| `destructive-rm` | `rm -rf /`, `/*`, `~`, `$HOME`, `..`, `*` (allows narrow `/tmp/...` or repo paths) |
| `disk-wipe` | `mkfs`, `wipefs`, `shred`, `srm`, `diskutil erase/partition/zeroDisk/secureErase`, `dd if=` |
| `git-force-destroy` | `git push --force`/`-f`/`--delete`, `git reset --hard`, `git clean -fx`/`-fdx`, `git branch -D main\|master` |
| `cloud-infra-delete` | `gh repo/release delete`, `gcloud ... delete/destroy`, `gsutil rm`, `terraform destroy`, `wrangler ... delete`, `kubectl delete`, `limactl delete/factory-reset`, `DROP TABLE/DATABASE`, `TRUNCATE TABLE` |
| `privilege-or-os-mutation` | `sudo`, `su`, `csrutil`, `nvram`, `spctl`, `launchctl unload/remove/bootout/disable`, `defaults write`, `pmset`, `networksetup`, `scutil --set`, `chmod -R 777`/`chmod 777`, `chown -R` |
| `system-or-credential-path` | `/etc/`, `/System/`, `/Library/LaunchDaemons`, `~/.ssh/`, `~/.aws/`, `~/.gnupg/`, `security delete-/add-`, `antigravity-cli/settings.json`, `gemini/config/config.json` |
| `remote-pipe-exec` | `curl` / `wget` piped into `sh`, `bash`, `zsh`, or `python` |
| `package-uninstall` | `brew uninstall`, `apt remove/purge`, `apt-get remove/purge` |

---

## 7. Editable Prompt Bar & Queue

Implemented in [`src/editor.rs`](src/editor.rs) and [`src/main.rs`](src/main.rs).

- **Layout & focus:** sits at the top of the `prompt` section (`1..=4` wrapped lines, `› ` gutter, subtle background bar). Focus via clicking inside the field, pressing `Enter`, or pressing `i`/`I`. Unfocused tabs mirror the live `agy` draft automatically.
- **Mouse selection:** SGR press/drag highlights arbitrary ranges (clamped if pointer drifts slightly above/below), double-click selects a word, triple-click selects all, clicking outside blurs (and syncs dirty edits if not in an approval prompt).
- **Keyboard editing:** supports UTF-8 text entry, bracketed paste (`\x1b[200~...\x1b[201~`), `Shift+Enter` for literal newlines, `Backspace`/`Delete` (deletes active selection or char), `Opt+Backspace`/`Ctrl+W` (word back), `Ctrl+K` (deletes selection, truncates to end, or pops last queued item when empty), `Ctrl+U` (clear), `Ctrl+A` (select all), `Ctrl+E` (end), `Alt+B`/`Alt+F`, `Left`/`Right`/`Up`/`Down` with `Shift` selection and `Alt`/`Ctrl`/`Cmd` word/line jumps, `Home`/`End`, and Kitty CSI-u sequences.
- **Two-way live sync:** edits mark the editor dirty and auto-sync to the target composer after 250ms debounce (or immediately via `Ctrl+S` or blur), skipping during `ApprovalPrompt` or when a binary image chip is present. A 700ms grace window prevents stale polls from overwriting just-synced text.
- **Smart replacement (`kitty::replace_session_prompt`):** skips clearing if the target composer is empty or already matches; clears visually wrapped single-line drafts with `ctrl+e`/`ctrl+u`; falls back to multi-line `Down`/`ctrl+e`/`ctrl+u`/`Backspace` clearing when needed; wraps multi-line text in bracketed paste so embedded newlines never submit early.
- **Submit & queue (`Enter`):** submits immediately when replacing a live draft or when idle with an empty queue; otherwise appends to the FIFO prompt queue (`q1..q3` displayed below the editor). Queued items drain automatically once the target session is idle for 5s and cooldown has elapsed.

---

## 8. Model & Effort Switcher

Implemented in [`src/main.rs`](src/main.rs).

- **Static 2×3 clickable bar** positioned directly above the timestamp rows:
  - Row 1 (green background): `Helium L` (`gemini-helium-low`), `Helium M` (`gemini-helium-medium`), `Helium H` (`gemini-helium-high`).
  - Row 2 (purple background): `Neon M` (`gemini-4-neon-medium`), `Neon H` (`gemini-4-neon-high`), `Neon ExH` (`gemini-4-neon-xhigh`).
  - Highlights the active model-effort combo parsed from `agy`'s live footer with a brighter tonal background, bold white label, and `•` dot.
- **In-place switching with draft preservation (`switch_model_in_place`):**
  1. Checks live `agy` screen; refuses to run if `!` shell mode or a binary image attachment chip is active.
  2. Resolves the draft to preserve (`resolve_saved_draft`): prefers dirty local `agypilot` edits (honoring intentional local clears before debounce), preserves embedded newlines when normalized text matches the live screen, otherwise uses the live `agy` draft.
  3. Clears any live draft with `replace_session_prompt(..., "", clear_lines, false)` and verifies the composer is actually empty (one multi-line fallback retry; aborts without sending `/model` if clearing fails).
  4. Sends `/model <slug>` + `Return`.
  5. Polls up to 1s for `agy`'s footer to reflect the new slug, then restores the saved draft without submitting (preserving local cursor/selection and extending sync grace to 1.2s). If restoring fails, leaves the draft dirty inside `agypilot`'s editor so nothing is lost.
- Dropped **image file paths** (text paths, not binary chips) round-trip cleanly through in-place switching.

---

## 9. Image Attachments & Shell-Mode Guards

Implemented in [`src/screen.rs`](src/screen.rs) and [`src/main.rs`](src/main.rs).

- **Binary attachment chip detection:** recognizes `[image]`, `[image] WxH`, `[Image #N]`, `[attachment]`, `[attachment: ...]`, `[Pasted image ...]`, `[video]`, and `[audio]` both inside the composer line and up to 3 lines directly above it (bounded by rules/response markers).
- **Non-destructive protection:** when a binary attachment chip is detected:
  - Sets `has_editor_draft = true` even when the `>` line itself is empty, blocking autonomous approval, steering, `all`-mode `Return`, and queue draining.
  - Shows a `+img` indicator in the prompt bar suffix.
  - Refuses `ctrl+e`/`ctrl+u` clears in both `sync_editor_to_agy` and `switch_model_in_place` so the attached image blob in `agy` is never dropped.
  - On `Enter` inside `agypilot`, sends bare `Return` if there are no conflicting local edits (or refuses with a notice if local text diverged).
- **Dropped macOS screenshot paths:**
  - Never strips `\u{202f}` (narrow no-break space) inside `PromptEditor` or path text.
  - When a wrapped draft breaks between `Screenshot ...HH.MM.SS` and `AM.<ext>`/`PM.<ext>`, `join_draft_parts()` checks filesystem existence and rejoins with `\u{202f}` instead of corrupting it into an ASCII space.
  - `compact_attachment_display()` performs display-only shortening (e.g. `/var/folders/.../Screenshot 2026-12-20 at 12.01.08 AM.png` → `[img] Screenshot 2026-12-20 at 12.01.08 AM.png`) in history lists and chooser previews while keeping actual draft/sent text verbatim.
- **`!` shell-escape mode guard:** `is_bang_prompt_line()` detects `!`, `!!`, `! cmd`, and boxed `│ ! ... │` lines (ignoring `!=` and `![`), marks `has_editor_draft = true`, and blocks autonomous actions and `/model` switches so commands are never sent into a shell escape prompt.

---

## 10. Model Transmission Harness

Implemented in [`tools/transmission/transmission.py`](tools/transmission/transmission.py) (embedded directly into the binary via `include_str!` and executed with `python3`).

Invoked as `agypilot transmission <command>`:

- Commands: `plan`, `run`, `report`, `select`, `reconcile`, `explore`.
- Stores run telemetry in SQLite: campaign, model, effort, task, repeat index, status, elapsed seconds, action count, first-event latency, pass/fail, JSON token accounting (`input_tokens`, `cached_input_tokens`, `output_tokens`), artifact, and context.
- Generates comparison reports and provisional latency-based candidate selections (noting sample-size limitations). See [`tools/transmission/README.md`](tools/transmission/README.md).

---

## CLI Options

| Flag | Default | Description |
|---|---|---|
| `-s`, `--session <id>` / `-w`, `--window <id>` | — | Attach directly to a session (window id, `%pane`, or title/cwd substring) |
| `-g`, `--goal <text>` | infer | Pin task scope for the judge |
| `-o`, `--only <kind>` | all | Filter chooser (`agy` \| `codex` \| kind tag) |
| `-t`, `--to <socket>` | auto | Explicit Kitty remote control socket |
| `-a`, `--all` | off | Include plain shell panes in chooser |
| `-l`, `--list` (`-al`) | off | List discovered sessions and exit |
| `--mode <mode>` | `all` | Startup mode (`complete` \| `approve` \| `all`) |
| `-A`, `--approvals-only`, `-ao` | off | Shorthand for `--mode approve` |
| `--tab` | auto | Scope strictly to current Kitty tab |
| `-G`, `--global` | auto | Scope globally across Kitty and tmux |
| `-d`, `--dry-run`, `-dr` | off | Log planned decisions without sending keys |
| `-m`, `--model <slug>` | `gemini-4-hydrogen-medium` | Judge model slug |
| `-p`, `--poll <secs>` | `2.0` | Poll interval (min `0.5`) |
| `-i`, `--idle <secs>` | `8.0` | Idle threshold before steering (min `2.0`) |
| `-c`, `--cooldown <secs>` | `4.0` | Minimum action cooldown (min `1.0`) |
| `-M`, `--max-steers <n>`, `-ms <n>` | `12` | Max consecutive steers before escalation |
| `-B`, `--no-bell`, `-nb` | off | Disable terminal bell on escalation |
| `-h`, `--help` | — | Print help and exit |

---

## Keybindings

### Chooser
| Key | Action |
|---|---|
| `↑` / `↓` | Move selection |
| `Enter` / `Option+T` | Open selected session tab |
| `Option+W` | Close open tab for selected session (or last tab) |
| `←` / `→` / `Tab` | Switch between chooser and open tabs |
| `r` | Refresh session list and previews |
| `q` / `Ctrl+C` | Quit |

### Session Tab (editor unfocused)
| Key / Mouse | Action |
|---|---|
| Click prompt bar / `Enter` / `i` | Focus editable prompt bar (pulls live `agy` draft) |
| Click Helium / Neon pill | Switch `/model <slug>` (in-place draft preserve) |
| `Shift+Tab` | Cycle mode (`complete` → `approve` → `all`) |
| `Space` / `p` | Pause / resume supervision for this tab |
| `e` / `r` | Force immediate evaluation |
| `←` / `→` / `Tab` | Switch tabs / chooser |
| `Esc` / `Option+T` | Return to chooser |
| `Option+W` | Close current tab |
| `q` / `Ctrl+C` | Quit |

### Session Tab (editor focused)
| Key / Mouse | Action |
|---|---|
| Click / drag / double-click / triple-click | Place cursor / highlight range / word / all |
| `Shift+Arrows`, `Opt+Arrows`, `Ctrl+A` / `Ctrl+E` | Extend selection, word/line jump, select all, end |
| `Backspace` / `Delete` / `Opt+Backspace` / `Ctrl+W` | Delete selection, char, or previous word |
| `Ctrl+U` | Clear editor |
| `Ctrl+K` | Delete selection, truncate to end, or pop queued item when empty |
| `Shift+Enter` | Insert literal newline |
| `Ctrl+S` | Sync edits to `agy` immediately without submitting |
| `Enter` | Submit edited prompt (or queue when working/approval) |
| `Esc` | Clear active selection, or blur editor and sync dirty edits |
| `Ctrl+C` | Quit |

---

## Build, Install & Setup

Requires Rust (`cargo`), plus either **Kitty** with remote control enabled or **tmux**. See [`docs/KITTY.md`](docs/KITTY.md) for minimal `kitty.conf` excerpts, optional auto-spawn watcher/layout hooks, and agent gotchas.

```sh
cargo test
cargo build --release

# macOS Apple Silicon: remove old binary first so the kernel gets a fresh inode + signature
rm -f ~/.local/bin/agypilot
install -m 755 target/release/agypilot ~/.local/bin/agypilot
codesign --force --sign - ~/.local/bin/agypilot

# Optional alias in ~/.zshrc
alias agyp="agypilot"
```

---

## File Map

| Path | Responsibility |
|---|---|
| [`src/main.rs`](src/main.rs) | CLI parsing, TTY guard, chooser & tab TUI renderer, event loop, model switcher, live sync, queue |
| [`src/kitty.rs`](src/kitty.rs) | Kitty/tmux discovery, window classification, screen capture, key/text sending, `replace_session_prompt` |
| [`src/screen.rs`](src/screen.rs) | ANSI stripping, state detection, draft & attachment chip parsing, prompt stats, path compaction, wrapping |
| [`src/editor.rs`](src/editor.rs) | `PromptEditor` widget, SGR mouse & CSI-u/paste tokenizer, selection/wrap layout |
| [`src/judge.rs`](src/judge.rs) | Background judge thread, prompt builder, JSON envelope parser, cross-process conversation lease |
| [`src/safety.rs`](src/safety.rs) | Deterministic hard-gate regex rules blocking irreversible/system/credential mutations |
| [`tools/transmission/`](tools/transmission/) | Embedded Codex model/effort benchmark harness (`transmission.py`, tests, README) |
| [`docs/KITTY.md`](docs/KITTY.md) | Kitty remote-control config excerpts, watcher/layout hooks, and integration gotchas |
