# Kitty Integration Guide (for humans & agents)

`agypilot` talks to Kitty through `kitty @` remote control (`get-text`, `send-key`, `send-text`, `ls`). It works standalone with just the 2 remote-control lines below, or paired with a lightweight Kitty watcher/kitten setup that auto-spawns and tiles one `agypilot --tab` pane beside your agent panes.

## 1. Minimum `kitty.conf` (required for `agypilot`)

```conf
allow_remote_control yes
listen_on unix:/tmp/kitty-rc-{kitty_pid}
enabled_layouts splits,stack,grid,fat,tall,horizontal,vertical
tab_bar_min_tabs 1

# Keep plain clicks from launching external editors/browsers on file:// links;
# reserve hyperlinks for Cmd+Click.
mouse_map left click ungrabbed mouse_handle_click selection prompt
mouse_map super+left click ungrabbed mouse_handle_click link
```

### Why each line matters
- `allow_remote_control yes` + `listen_on unix:/tmp/kitty-rc-{kitty_pid}`: creates a per-instance Unix socket in `/tmp/kitty-rc-*` (which `agypilot`'s `src/kitty.rs` auto-discovers alongside `KITTY_LISTEN_ON`). **Gotcha:** Kitty only reads these two directives at process startup — reloading config (`Cmd+Shift+R`) will **not** enable them; quit (`Cmd+Q`) and reopen Kitty once.
- `enabled_layouts splits,...`: lets side-by-side splits work cleanly (`agypilot` expects ~38–50 cols beside the main `agy`/`codex` pane).
- `mouse_map left click ...` / `super+left`: prevents accidental GUI launches when clicking inside panes that aren't mouse-grabbing; when `agypilot` is running, it enables SGR mouse mode (`\x1b[?1000h\x1b[?1002h\x1b[?1006h`) so clicks/drags go straight to its prompt editor and model buttons.

## 2. Optional auto-spawn & auto-layout hooks

Add these to `kitty.conf` if you want Kitty to automatically attach/close `agypilot --tab` panes per tab and keep them sized nicely:

```conf
watcher agy_layout_watcher.py

# Re-apply layout rules (up to 3/col, left-first, even grids, auto agyp)
map super+shift+g kitten auto_layout.py apply
# Reconcile all open tabs' agyp windows (open missing, close empty)
map super+shift+p kitten auto_layout.py sync_agyp
```

### How the watcher works (`~/.config/kitty/agy_layout_watcher.py`)
Triggers a debounced layout/session reconcile whenever windows load, resize, close, or start/stop foreground commands, plus a 1s poll timer so newly launched `agy`/`codex` sessions get paired automatically:

```python
POLL_INTERVAL_SECS = 1.0
DEBOUNCE_SECS = 0.04

def on_load(boss, data):
    _start_poll_timer(boss)
    _schedule_reconcile(boss, delay=0.08)

def on_cmd_startstop(boss, window, data):
    _schedule_reconcile(boss, delay=0.05)

def on_close(boss, window, data):
    _schedule_reconcile(boss, delay=0.04)

def on_resize(boss, window, data):
    _schedule_reconcile(boss, delay=0.04)
```

Guard timers with a monotonic generation counter (`_agy_layout_poll_gen`) and a busy flag (`_agy_reconcile_busy`) so reloading the watcher never leaks duplicate timers or recurses during `tab.new_window(...)`.

### How spawning `agypilot` works (`~/.config/kitty/layout_rules.py`)
Key details when spawning `agypilot` directly from Kitty (`use_shell=False`):

```python
DEFAULT_BESIDE_BIAS_SINGLE = 0.78  # ~78% agent pane, ~22% agypilot sidebar
DEFAULT_BESIDE_BIAS_CELL = 0.75

AGYP_BINARY = os.path.expanduser('~/.local/bin/agypilot')
AGYP_BINS = {'agypilot', 'agyp'}
SESSION_BINS = {'agy', 'agym', 'codex', 'codex-cli', 'claude'}

def _spawn_agyp_window(tab, agy_win):
    args = [AGYP_BINARY, '--tab', '-w', str(agy_win.id)]
    sock = _kitty_socket_arg()  # e.g. 'unix:/tmp/kitty-rc-<pid>'
    if sock:
        args.extend(['--to', sock])

    # use_shell=False skips ~/.zshrc, so inject PATH and KITTY_LISTEN_ON explicitly.
    extra_bins = [
        os.path.expanduser('~/.local/bin'),
        '/opt/homebrew/bin',
        '/opt/homebrew/sbin',
        '/usr/local/bin',
        '/Applications/kitty.app/Contents/MacOS',
    ]
    env = {'PATH': ':'.join(dict.fromkeys(extra_bins + os.environ.get('PATH', '').split(':')))}
    if sock:
        env['KITTY_LISTEN_ON'] = sock

    return tab.new_window(
        use_shell=False,
        cmd=args,
        override_title='agyp',
        cwd=agy_win.cwd_of_child or os.path.expanduser('~'),
        env=env,
    )
```

### Classification rules to keep in sync with `src/kitty.rs`
When deciding which windows to supervise (both in Kitty's `layout_rules.py` and in `agypilot`'s `src/kitty.rs`):
1. **Never supervise `agypilot` itself** (`agypilot`, `agyp`, `agyl`).
2. **Never supervise `agypilot`'s headless judge subprocesses** — they are spawned with `--disable-slash-commands` and a prompt starting with `You are agypilot`.
3. **Skip sleeping wrapper processes** (e.g. `kitty-wake -- agy ...`) until the wrapped agent process is actually running.
4. **Track per-tab ownership:** spawn `agypilot` with `--tab -w <win_id> --to <socket>` so each sidebar only watches its own Kitty tab and exits cleanly once no agent windows remain in that tab.

### Common agent gotchas
- **`SIGKILL` on launch (macOS ARM64):** never overwrite `~/.local/bin/agypilot` in-place with `cp` — the kernel caches the ad-hoc code signature per inode. Always `rm -f` first, then `install -m 755`, then `codesign --force --sign -`.
- **Missing `KITTY_LISTEN_ON` / `PATH`:** Kitty GUI launches on macOS don't inherit interactive shell PATH or rc aliases. Pass `KITTY_LISTEN_ON` and `PATH` explicitly when launching with `use_shell=False`.
- **Testing remote control without restarting Kitty:**
  ```sh
  open -na kitty --args -o allow_remote_control=yes --listen-on unix:/tmp/kitty-rc
  ```
- **Inspecting live panes from an agent:**
  ```sh
  kitty @ --to unix:/tmp/kitty-rc-<pid> ls
  kitty @ --to unix:/tmp/kitty-rc-<pid> get-text --match id:<win_id> --extent screen
  ```
