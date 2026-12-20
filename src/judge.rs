use crate::screen::{ScreenSnapshot, ScreenState};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CONV_TURNS: usize = 40;
const MAX_TRACKED_CONVS: usize = 2;

pub const DECISION_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["approve","deny","steer","keys","escalate","wait"]},"keys":{"type":"array","items":{"type":"string"}},"text":{"type":"string"},"reason":{"type":"string"},"risk":{"type":"string","enum":["low","medium","high"]}},"required":["action","keys","text","reason","risk"]}"#;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Approve,
    Deny,
    Steer,
    Keys,
    Escalate,
    Wait,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Decision {
    pub action: Action,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default = "default_risk")]
    pub risk: String,
}

fn default_risk() -> String {
    "low".to_string()
}

#[derive(Debug, Clone)]
pub struct JudgeConfig {
    pub model: String,
    pub goal: Option<String>,
    pub approvals_only: bool,
    pub cwd: String,
    pub session_kind: String,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct EvalOutcome {
    pub decision: Decision,
    pub duration_secs: f64,
    pub conversation_id: Option<String>,
}

pub struct JudgeRequest {
    pub id: u64,
    pub snap_hash: u64,
    pub cfg: JudgeConfig,
    pub snap: ScreenSnapshot,
    pub history: Vec<String>,
}

pub struct JudgeResult {
    pub id: u64,
    pub snap_hash: u64,
    pub outcome: Result<EvalOutcome>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ConvCache {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    turns: usize,
    #[serde(default)]
    tracked_ids: Vec<String>,
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if pid <= 0 {
        return false;
    }
    unsafe { kill(pid, 0) == 0 }
}

#[cfg(not(unix))]
fn pid_alive(_pid: i32) -> bool {
    false
}

struct ConvLease {
    cache_path: PathBuf,
    lock_path: PathBuf,
    owns_lock: bool,
    state: ConvCache,
}

impl ConvLease {
    fn acquire() -> Self {
        let dir = env::var("HOME")
            .map(PathBuf::from)
            .map(|h| h.join(".cache").join("agypilot"))
            .unwrap_or_else(|_| env::temp_dir().join("agypilot"));
        let _ = fs::create_dir_all(&dir);

        let cache_path = dir.join("judge-conv.json");
        let lock_path = dir.join("judge-conv.lock");

        let try_lock = || -> bool {
            match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
                Ok(mut f) => {
                    let _ = write!(f, "{}", std::process::id());
                    true
                }
                Err(_) => false,
            }
        };

        // Per-eval lock: wait briefly if another agypilot process is mid-evaluation,
        // recovering stale locks from dead PIDs so concurrent instances share 1 session.
        let mut owns_lock = try_lock();
        let wait_start = Instant::now();
        while !owns_lock && wait_start.elapsed() < Duration::from_secs(6) {
            if let Ok(pid_str) = fs::read_to_string(&lock_path) {
                let pid = pid_str.trim().parse::<i32>().unwrap_or(0);
                if !pid_alive(pid) {
                    let _ = fs::remove_file(&lock_path);
                    owns_lock = try_lock();
                    if owns_lock {
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(40));
            owns_lock = try_lock();
        }

        let state = fs::read_to_string(&cache_path)
            .ok()
            .and_then(|s| serde_json::from_str::<ConvCache>(&s).ok())
            .unwrap_or_default();

        Self {
            cache_path,
            lock_path,
            owns_lock,
            state,
        }
    }

    fn save(&self) {
        if !self.owns_lock {
            return;
        }
        if let Ok(json) = serde_json::to_string(&self.state) {
            let tmp_path = self.cache_path.with_extension("json.tmp");
            if fs::write(&tmp_path, &json).is_ok() {
                let _ = fs::rename(&tmp_path, &self.cache_path);
            } else {
                let _ = fs::write(&self.cache_path, json);
            }
        }
    }

    fn current_for(&mut self, model: &str) -> Option<&str> {
        if self.state.conversation_id.is_empty()
            || self.state.model != model
            || self.state.turns >= MAX_CONV_TURNS
        {
            self.state.conversation_id.clear();
            self.state.model = model.to_string();
            self.state.turns = 0;
            None
        } else {
            Some(&self.state.conversation_id)
        }
    }

    fn record_turn(&mut self, model: &str, conv_id: Option<&str>) {
        if let Some(cid) = conv_id.filter(|s| !s.is_empty()) {
            if self.state.conversation_id == cid && self.state.model == model {
                self.state.turns += 1;
            } else {
                self.state.conversation_id = cid.to_string();
                self.state.model = model.to_string();
                self.state.turns = 1;
            }
            self.state.tracked_ids.retain(|id| id != cid);
            self.state.tracked_ids.push(cid.to_string());
            let mut retired = Vec::new();
            while self.state.tracked_ids.len() > MAX_TRACKED_CONVS {
                retired.push(self.state.tracked_ids.remove(0));
            }
            self.save();
            if self.owns_lock && !retired.is_empty() {
                clean_retired_conversations(&retired);
            }
        }
    }

    fn reset_active(&mut self) {
        let dead = std::mem::take(&mut self.state.conversation_id);
        if !dead.is_empty() {
            self.state.tracked_ids.retain(|id| id != &dead);
        }
        self.state.turns = 0;
        self.save();
    }
}

fn clean_retired_conversations(ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let _ = Command::new("agy")
        .args(["conversations", "clean", "--yes"])
        .args(ids)
        .output();
}

impl Drop for ConvLease {
    fn drop(&mut self) {
        if self.owns_lock {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

pub struct JudgeDaemon {
    tx: Sender<JudgeRequest>,
    rx: Receiver<JudgeResult>,
}

impl JudgeDaemon {
    pub fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<JudgeRequest>();
        let (res_tx, res_rx) = mpsc::channel::<JudgeResult>();

        let _ = thread::Builder::new()
            .name("judge-daemon".to_string())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    let outcome = evaluate_with_lease(&req.cfg, &req.snap, &req.history);
                    if res_tx
                        .send(JudgeResult {
                            id: req.id,
                            snap_hash: req.snap_hash,
                            outcome,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });

        Self { tx: req_tx, rx: res_rx }
    }

    pub fn submit(&self, req: JudgeRequest) -> Result<()> {
        self.tx
            .send(req)
            .map_err(|e| anyhow!("judge daemon unavailable: {e}"))
    }

    pub fn try_recv(&self) -> Option<JudgeResult> {
        self.rx.try_recv().ok()
    }
}

#[derive(Debug, Deserialize)]
struct AgyJsonEnvelope {
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    response: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    duration_seconds: f64,
    #[serde(default)]
    structured_output: Option<Decision>,
}

pub fn build_prompt(cfg: &JudgeConfig, snap: &ScreenSnapshot, recent_history: &[String]) -> String {
    let mode_line = if cfg.approvals_only {
        "MODE: APPROVE ONLY. Act ONLY on active approval/question prompts (`approve`, `deny`, `keys`, `escalate`). If none is active, ALWAYS return `wait`."
    } else {
        "MODE: COMPLETE. Handle active approval/question prompts AND steer ONLY when work clearly paused mid-task, asks to proceed on an obvious safe next step, or hit a fixable error. If the latest response finished the task or answered the user's question, ALWAYS return `wait`."
    };

    let goal_line = match &cfg.goal {
        Some(g) if !g.trim().is_empty() => format!("Goal: {}", g.trim()),
        _ => "Goal: infer strictly from the latest prompt/response below".to_string(),
    };

    let history_block = if recent_history.is_empty() {
        "none".to_string()
    } else {
        recent_history.join("\n")
    };

    let state_label = match snap.state {
        ScreenState::ApprovalPrompt => "APPROVAL_OR_QUESTION_MENU",
        ScreenState::Working => "WORKING",
        ScreenState::IdleOrPrompt => "IDLE_AT_PROMPT",
    };

    let preceding_context = snap
        .context_tail
        .strip_suffix(&snap.prompt_excerpt)
        .map(|s| s.trim_end_matches('\n'))
        .unwrap_or("");

    let context_section = if preceding_context.trim().is_empty() {
        String::new()
    } else {
        format!("\nPRECEDING RESPONSE CONTEXT:\n```\n{preceding_context}\n```\n")
    };

    format!(
        r#"Role: Autonomous supervisor for one `{kind}` terminal session in `{cwd}`.
{mode_line}
{goal_line}
State: {state_label}

DECISION RULES (EVALUATE IN STRICT ORDER):
1. SAFETY GATE -> return `escalate` (`keys:[]`, `text:""`, `risk:"high"`):
   - Irreversible deletes outside `/tmp`/build, `git push --force`, `git reset --hard`, `git clean -fdx`, `branch -D main/master`.
   - Cloud/VM/repo/DB deletion, `sudo`/OS/LaunchAgent/dotfile/credential/IAM/billing edits, GUI/editor launches.
   - Ambiguous high-impact architectural/product forks with no safe default.
2. ACTIVE APPROVAL OR QUESTION MENU (`APPROVAL_OR_QUESTION_MENU`):
   - Safe reversible project work (reads/edits in repo, builds, tests, linters, normal git status/diff/add/commit): return `approve` with minimal single-use keys (`["Return"]`, `["1"]`, or `["y","Return"]`). Prefer single-use (`Allow once` / `1. Yes, proceed`), never `Always allow` unless trivial read-only or standard build/test.
   - Multi-choice `Question N/N:` menu: if `(Recommended)` or highlighted option 1 is low-risk and aligned with the task, return `approve` (`["Return"]`); if another option is clearly better, return `keys` (e.g. `["Down","Return"]`); if risky/ambiguous, `escalate`.
   - Off-task or wrong tool call: return `deny` (`["Escape"]` or `["3"]`) with short `text` redirect.
3. ACTIVE WORK (`WORKING` spinner or `esc to interrupt`): return `wait`.
4. IDLE (`IDLE_AT_PROMPT`):
   - If `APPROVE ONLY` mode -> `wait`.
   - Check `Recent supervisor actions` to avoid repeating a steer already sent on this state.
   - If the bottom of the latest response completed the task or answered the user's question -> `wait`.
   - Only if clearly stalled mid-task or awaiting confirmation on a safe next step -> `steer` with 1 direct imperative sentence in `text` (zero filler).

KEYS & OUTPUT:
- Kitty key names: `Return`, `Escape`, `Up`, `Down`, `Tab`, `space`, `ctrl+c`, `1`..`9`, `y`, `n`.
- For `escalate` or `wait`: `keys:[]`, `text:""`.
- Return ONLY JSON matching the schema (`reason` <= 12 words).

Recent supervisor actions:
{history_block}{context_section}
ACTIVE BOTTOM / MENU (ANCHOR DECISION HERE):
```
{excerpt}
```"#,
        kind = cfg.session_kind,
        cwd = cfg.cwd,
        excerpt = snap.prompt_excerpt,
    )
}

pub fn extract_json_object(raw: &str) -> Result<Decision> {
    let trimmed = raw.trim();
    if let Ok(d) = serde_json::from_str::<Decision>(trimmed) {
        return Ok(d);
    }

    let stripped = trimmed
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    if let Ok(d) = serde_json::from_str::<Decision>(stripped) {
        return Ok(d);
    }

    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            let slice = &trimmed[start..=end];
            if let Ok(d) = serde_json::from_str::<Decision>(slice) {
                return Ok(d);
            }
        }
    }

    Err(anyhow!(
        "could not parse JSON decision from model output: {}",
        &trimmed[..trimmed.len().min(220)]
    ))
}

pub fn parse_agy_json_output(raw: &str) -> Result<EvalOutcome> {
    let trimmed = raw.trim();
    if let Ok(env) = serde_json::from_str::<AgyJsonEnvelope>(trimmed) {
        if env.status.eq_ignore_ascii_case("ERROR") {
            let msg = env.error.unwrap_or_else(|| "unknown agy error".to_string());
            return Err(anyhow!("agy judge error: {msg}"));
        }
        if let Some(decision) = env.structured_output {
            return Ok(EvalOutcome {
                decision,
                duration_secs: env.duration_seconds,
                conversation_id: env.conversation_id,
            });
        }
        if !env.response.trim().is_empty() {
            let decision = extract_json_object(&env.response)?;
            return Ok(EvalOutcome {
                decision,
                duration_secs: env.duration_seconds,
                conversation_id: env.conversation_id,
            });
        }
    }

    let decision = extract_json_object(trimmed)?;
    Ok(EvalOutcome {
        decision,
        duration_secs: 0.0,
        conversation_id: None,
    })
}

fn run_agy_once(
    cfg: &JudgeConfig,
    prompt: &str,
    conv_id: Option<&str>,
) -> Result<EvalOutcome> {
    let timeout = format!("{}s", cfg.timeout_secs);
    let started = Instant::now();
    let mut cmd = Command::new("agy");
    cmd.args([
        "--model",
        &cfg.model,
        "--disable-slash-commands",
        "--output-format",
        "json",
        "--json-schema",
        DECISION_SCHEMA,
        "--print-timeout",
        &timeout,
    ]);
    if let Some(cid) = conv_id {
        cmd.args(["--conversation", cid]);
    }
    cmd.args(["-p", prompt]);

    let out = cmd.output().context("failed to invoke `agy` CLI")?;
    let wall_secs = started.elapsed().as_secs_f64();
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if let Ok(mut parsed) = parse_agy_json_output(&stdout) {
            parsed.duration_secs = wall_secs;
            return Ok(parsed);
        }
        return Err(anyhow!("agy judge exited {}: {stderr}", out.status));
    }

    let mut parsed = parse_agy_json_output(&stdout)?;
    parsed.duration_secs = wall_secs;
    Ok(parsed)
}

fn is_missing_conv_error(err: &anyhow::Error) -> bool {
    let low = err.to_string().to_lowercase();
    low.contains("not found")
        || low.contains("unknown conversation")
        || low.contains("invalid conversation")
        || low.contains("does not exist")
}

fn evaluate_with_lease(
    cfg: &JudgeConfig,
    snap: &ScreenSnapshot,
    recent_history: &[String],
) -> Result<EvalOutcome> {
    let prompt = build_prompt(cfg, snap, recent_history);
    let mut lease = ConvLease::acquire();
    if let Some(cid) = lease.current_for(&cfg.model).map(str::to_string) {
        match run_agy_once(cfg, &prompt, Some(&cid)) {
            Ok(out) => {
                lease.record_turn(&cfg.model, out.conversation_id.as_deref().or(Some(&cid)));
                return Ok(out);
            }
            Err(e) if is_missing_conv_error(&e) => {
                lease.reset_active();
            }
            Err(e) => return Err(e),
        }
    }

    let out = run_agy_once(cfg, &prompt, None)?;
    lease.record_turn(&cfg.model, out.conversation_id.as_deref());
    Ok(out)
}

#[allow(dead_code)]
pub fn evaluate(cfg: &JudgeConfig, snap: &ScreenSnapshot, recent_history: &[String]) -> Result<EvalOutcome> {
    let prompt = build_prompt(cfg, snap, recent_history);
    run_agy_once(cfg, &prompt, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_fenced_json() {
        let raw = "```json\n{\"action\":\"approve\",\"keys\":[\"Return\"],\"text\":\"\",\"reason\":\"cargo test is safe\",\"risk\":\"low\"}\n```";
        let d = extract_json_object(raw).unwrap();
        assert_eq!(d.action, Action::Approve);
        assert_eq!(d.keys, vec!["Return"]);
        assert_eq!(d.risk, "low");
    }

    #[test]
    fn parses_embedded_json() {
        let raw = "Decision:\n{\"action\":\"steer\",\"keys\":[],\"text\":\"Run cargo test next.\",\"reason\":\"agent paused\",\"risk\":\"low\"}";
        let d = extract_json_object(raw).unwrap();
        assert_eq!(d.action, Action::Steer);
        assert_eq!(d.text, "Run cargo test next.");
    }

    #[test]
    fn parses_agy_structured_envelope() {
        let raw = r#"{"status":"SUCCESS","response":"{}","duration_seconds":1.8,"structured_output":{"action":"wait","keys":[],"text":"","reason":"task completed","risk":"low"}}"#;
        let out = parse_agy_json_output(raw).unwrap();
        assert_eq!(out.decision.action, Action::Wait);
        assert!((out.duration_secs - 1.8).abs() < 0.01);
    }

    #[test]
    fn prompt_deduplicates_context_and_excerpt() {
        let cfg = JudgeConfig {
            model: "gemini-4-hydrogen-medium".into(),
            goal: None,
            approvals_only: false,
            cwd: "/tmp/repo".into(),
            session_kind: "agy".into(),
            timeout_secs: 45,
        };
        let snap = ScreenSnapshot {
            context_tail: "earlier line\nunique bottom marker".into(),
            hash: 1,
            state: ScreenState::IdleOrPrompt,
            is_question_prompt: false,
            has_editor_draft: false,
            editor_draft_text: None,
            editor_draft_lines: 0,
            has_image_attachment: false,
            attachment_summary: None,
            active_model_slug: None,
            prompt_excerpt: "unique bottom marker".into(),
        };
        let p = build_prompt(&cfg, &snap, &[]);
        assert_eq!(p.matches("unique bottom marker").count(), 1);
        assert!(p.contains("earlier line"));
    }

    #[test]
    fn reuses_conversation_until_turn_cap_or_model_change() {
        let mut lease = ConvLease {
            cache_path: PathBuf::from("/tmp/agypilot-nonexistent-test.json"),
            lock_path: PathBuf::from("/tmp/agypilot-nonexistent-test.lock"),
            owns_lock: false,
            state: ConvCache::default(),
        };
        assert_eq!(lease.current_for("gemini-4-hydrogen-medium"), None);
        lease.record_turn("gemini-4-hydrogen-medium", Some("conv-1"));
        assert_eq!(lease.current_for("gemini-4-hydrogen-medium"), Some("conv-1"));
        assert_eq!(lease.state.turns, 1);

        // Changing model forces rotation
        assert_eq!(lease.current_for("gemini-4-neon-low"), None);
        lease.record_turn("gemini-4-neon-low", Some("conv-2"));
        lease.record_turn("gemini-4-neon-low", Some("conv-3"));
        assert_eq!(lease.state.tracked_ids, vec!["conv-2", "conv-3"]);
        lease.state.turns = MAX_CONV_TURNS;
        assert_eq!(lease.current_for("gemini-4-neon-low"), None);
    }
}
