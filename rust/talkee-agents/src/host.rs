//! Sessions on this device: start one, send it more, read what happened, stop it.
//!
//! Each turn is one run of the agent's headless mode in the session's folder; the next turn resumes
//! the agent's own conversation (`--resume`, `codex exec resume`). Everything is kept under
//! `<config>/agents/<session id>/`: `meta.json` and `events.jsonl` (one [`Logged`] per line).
//!
//! Mesh operations ([`Host::handle`]):
//!
//! ```text
//! agents.list                                 -> [{id, name, version}]   installed agents
//! agents.sessions                             -> [Meta]                  newest first
//! agents.start  {agent, cwd, prompt, mode?}   -> {id}
//! agents.send   {id, prompt, mode?}           -> {}   (mode changes it from this turn on)
//! agents.events {id, after}                   -> {events: [Logged], more, session: Meta}
//! agents.stop   {id}                          -> {}
//! agents.approve {id, rid, allow}             -> {}   answers a question from an `ask` session
//! agents.attention                            -> [{id, name, title, status, updated, last, from, pending}]
//!                                                sessions asking, working, or changed in 10 minutes
//! ```
//!
//! `agents.events` also answers `pending`: questions waiting for a person ([`approvals::Ask`]).

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::approvals;
use crate::events::{parse, Event, Logged, Parsed};
use crate::{detect, Agent, AgentInfo};
use talkee_mesh::Peer;

/// Longest prompt accepted.
pub const MAX_PROMPT: usize = 256 * 1024;
/// At most this much event JSON in one `agents.events` answer, so it fits a mesh frame.
const MAX_ANSWER: usize = 600 * 1024;

/// What the agent may do without asking. There is no one to ask in the middle of a headless turn,
/// so anything beyond the mode is refused and shows as [`Event::Denied`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Read and search; no edits, no commands that change anything.
    #[default]
    ReadOnly,
    /// Also edit files in the session's folder (and, for Codex, run commands sandboxed to it).
    Edit,
    /// Read freely; anything more is asked of the person, live, on any of their devices
    /// ([`crate::approvals`]); Codex through its app server ([`crate::codex_server`]).
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Working,
    Idle,
    Failed,
    Stopped,
}

/// A session as listed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub agent: Agent,
    pub cwd: String,
    /// The start of the first prompt.
    pub title: String,
    pub mode: Mode,
    pub status: Status,
    /// The agent's own conversation id, for the next turn.
    #[serde(default)]
    pub agent_session: Option<String>,
    pub created: u64,
    pub updated: u64,
    /// The start of the agent's latest words.
    #[serde(default)]
    pub last: String,
    /// The Talkee process running its turn, while one runs: a session marked working whose process
    /// has gone was cut off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,
}

type Finder = Box<dyn Fn(Agent) -> Option<(PathBuf, Vec<String>)> + Send + Sync>;

pub struct Host {
    root: PathBuf,
    /// Sessions with a turn running, and the process id once started.
    running: Mutex<HashMap<String, u32>>,
    stopping: Mutex<HashSet<String>>,
    /// Next event number per session.
    seq: Mutex<HashMap<String, u64>>,
    /// Serialises read-modify-write of meta.json.
    meta_lock: Mutex<()>,
    agents: Mutex<Option<(Instant, Vec<AgentInfo>)>>,
    /// How to run an agent: program and arguments before Talkee's own. Replaced in tests.
    finder: Finder,
    /// Told when a turn ends (finished, failed or stopped), with the session as it then stands.
    on_turn_end: Mutex<Option<OnTurnEnd>>,
    /// The command that serves [`crate::approvals`] (this program with a hidden argument), followed by
    /// the session folder. Without it, `Ask` is read-only.
    approver: Mutex<Option<(PathBuf, Vec<String>)>>,
}

type OnTurnEnd = Box<dyn Fn(&Meta) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn preview(s: &str, n: usize) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    match line.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

impl Host {
    /// Sessions are kept under `config_dir/agents`. A session left "working" by a Talkee that closed
    /// mid-turn is marked stopped.
    pub fn new(config_dir: &Path) -> Arc<Host> {
        Self::with_finder(config_dir, Box::new(|a| detect::find(a.command()).map(|p| (p, Vec::new()))))
    }

    fn with_finder(config_dir: &Path, finder: Finder) -> Arc<Host> {
        let host = Arc::new(Host {
            root: config_dir.join("agents"),
            running: Mutex::default(),
            stopping: Mutex::default(),
            seq: Mutex::default(),
            meta_lock: Mutex::default(),
            agents: Mutex::default(),
            finder,
            on_turn_end: Mutex::default(),
            approver: Mutex::default(),
        });
        for m in host.sessions() {
            if m.status == Status::Working && !m.host_pid.is_some_and(process_alive) {
                let _ = host.append(&m.id, Event::Note { text: "Talkee closed while this was working.".into() });
                let _ = host.update(&m.id, |m| m.status = Status::Stopped);
            }
        }
        host
    }

    /// What to do when a turn ends (a PC shows a notification).
    pub fn set_on_turn_end(&self, f: impl Fn(&Meta) + Send + Sync + 'static) {
        *lock(&self.on_turn_end) = Some(Box::new(f));
    }

    /// How to start the approval server: `program args… <session folder>`.
    pub fn set_approval_server(&self, program: PathBuf, args: Vec<String>) {
        *lock(&self.approver) = Some((program, args));
    }

    /// The agents installed here; asked again after ten minutes.
    pub fn agents(&self) -> Vec<AgentInfo> {
        let mut cache = lock(&self.agents);
        if let Some((at, list)) = cache.as_ref() {
            if at.elapsed() < Duration::from_secs(600) {
                return list.clone();
            }
        }
        let list = detect::detect();
        *cache = Some((Instant::now(), list.clone()));
        list
    }

    fn dir(&self, id: &str) -> Result<PathBuf> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("no such session");
        }
        Ok(self.root.join(id))
    }

    pub fn meta(&self, id: &str) -> Result<Meta> {
        let text = fs::read_to_string(self.dir(id)?.join("meta.json")).map_err(|_| anyhow!("no such session"))?;
        Ok(serde_json::from_str(&text)?)
    }

    fn save(&self, m: &Meta) -> Result<()> {
        let dir = self.dir(&m.id)?;
        fs::create_dir_all(&dir)?;
        let tmp = dir.join("meta.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(m)?)?;
        fs::rename(tmp, dir.join("meta.json"))?;
        Ok(())
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut Meta)) -> Result<Meta> {
        let _g = lock(&self.meta_lock);
        let mut m = self.meta(id)?;
        f(&mut m);
        m.updated = now();
        self.save(&m)?;
        Ok(m)
    }

    /// Every session, newest first.
    pub fn sessions(&self) -> Vec<Meta> {
        let mut all: Vec<Meta> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| self.meta(&e.file_name().to_string_lossy()).ok())
            .collect();
        all.sort_by_key(|m| std::cmp::Reverse(m.updated));
        all
    }

    fn append(&self, id: &str, event: Event) -> Result<Logged> {
        let path = self.dir(id)?.join("events.jsonl");
        let mut seqs = lock(&self.seq);
        let next = match seqs.get(id) {
            Some(n) => *n,
            None => fs::read_to_string(&path).map(|t| t.lines().count() as u64).unwrap_or(0) + 1,
        };
        let logged = Logged { seq: next, at: now(), event };
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&path)?;
        writeln!(f, "{}", serde_json::to_string(&logged)?)?;
        seqs.insert(id.to_owned(), next + 1);
        Ok(logged)
    }

    /// Events after number `after`, as many as fit one answer; `more` when there are others.
    pub fn events(&self, id: &str, after: u64) -> Result<(Vec<Logged>, bool)> {
        let text = fs::read_to_string(self.dir(id)?.join("events.jsonl")).unwrap_or_default();
        let mut out = Vec::new();
        let mut size = 0;
        for line in text.lines() {
            let Ok(l) = serde_json::from_str::<Logged>(line) else { continue };
            if l.seq <= after {
                continue;
            }
            size += line.len();
            if size > MAX_ANSWER && !out.is_empty() {
                return Ok((out, true));
            }
            out.push(l);
        }
        Ok((out, false))
    }

    /// Starts a session: `agent` works in `cwd` on `prompt`. Answers its id at once; the turn runs
    /// on its own thread.
    pub fn start(self: &Arc<Self>, agent: Agent, cwd: &Path, prompt: &str, mode: Mode, from: &str) -> Result<String> {
        if !cwd.is_absolute() || !cwd.is_dir() {
            bail!("{} is not a folder on this device", cwd.display());
        }
        let mut raw = [0u8; 8];
        getrandom::getrandom(&mut raw).map_err(|e| anyhow!("no randomness: {e}"))?;
        let id = hex::encode(raw);
        let t = now();
        self.save(&Meta {
            id: id.clone(),
            agent,
            cwd: cwd.to_string_lossy().into_owned(),
            title: preview(prompt, 60),
            mode,
            status: Status::Idle,
            agent_session: None,
            created: t,
            updated: t,
            last: String::new(),
            host_pid: None,
        })?;
        self.send(&id, prompt, from)?;
        Ok(id)
    }

    /// Sends `prompt` to the session as its next turn. Refused while a turn is running.
    pub fn send(self: &Arc<Self>, id: &str, prompt: &str, from: &str) -> Result<()> {
        if prompt.trim().is_empty() {
            bail!("there is nothing to send");
        }
        if prompt.len() > MAX_PROMPT {
            bail!("that prompt is too long (the most is {} KB)", MAX_PROMPT / 1024);
        }
        let meta = self.meta(id)?;
        {
            let mut running = lock(&self.running);
            if running.contains_key(id) {
                bail!("{} is still working on the last message; wait, or stop it", meta.agent.label());
            }
            running.insert(id.to_owned(), 0);
        }
        lock(&self.stopping).remove(id);
        let _ = self.append(id, Event::User { text: prompt.to_owned(), from: from.to_owned() });
        let _ = self.update(id, |m| {
            m.status = Status::Working;
            m.host_pid = Some(std::process::id());
        });
        let host = Arc::clone(self);
        let (id, prompt) = (id.to_owned(), prompt.to_owned());
        std::thread::Builder::new()
            .name("talkee-agent".into())
            .spawn(move || {
                let status = host.turn(&meta, &prompt);
                lock(&host.running).remove(&id);
                if let Ok(m) = host.update(&id, |m| {
                    m.status = status;
                    m.host_pid = None;
                }) {
                    if let Some(f) = lock(&host.on_turn_end).as_ref() {
                        f(&m);
                    }
                }
            })
            .context("could not start a thread")?;
        Ok(())
    }

    /// Sessions someone may want to hear about: those waiting on a question, working, or changed in
    /// the last ten minutes. Small, so a phone can ask often.
    pub fn attention(&self) -> Vec<Value> {
        let since = now().saturating_sub(600);
        self.sessions()
            .into_iter()
            .filter_map(|m| {
                let dir = self.dir(&m.id).ok()?;
                let pending = approvals::pending(&dir);
                if pending.is_empty() && m.status != Status::Working && m.updated < since {
                    return None;
                }
                Some(json!({
                    "id": m.id,
                    "agent": m.agent,
                    "name": m.agent.label(),
                    "title": m.title,
                    "status": m.status,
                    "updated": m.updated,
                    "last": m.last,
                    "from": self.last_from(&m.id),
                    "pending": pending,
                }))
            })
            .collect()
    }

    /// Who sent the session's latest message.
    fn last_from(&self, id: &str) -> String {
        let text = self.dir(id).ok().and_then(|d| fs::read_to_string(d.join("events.jsonl")).ok()).unwrap_or_default();
        text.lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<Logged>(l).ok())
            .find_map(|l| match l.event {
                Event::User { from, .. } => Some(from),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Changes what the session's agent may do from its next turn on.
    pub fn set_mode(&self, id: &str, mode: Mode) -> Result<()> {
        if lock(&self.running).contains_key(id) {
            bail!("wait for the turn to end before changing what it may do");
        }
        self.update(id, |m| m.mode = mode).map(|_| ())
    }

    /// Stops the running turn, if any.
    pub fn stop(&self, id: &str) -> Result<()> {
        self.dir(id)?;
        let pid = lock(&self.running).get(id).copied();
        if let Some(pid) = pid.filter(|p| *p != 0) {
            lock(&self.stopping).insert(id.to_owned());
            kill_tree(pid);
        }
        Ok(())
    }

    /// One turn, start to end. Answers the session's status afterwards.
    fn turn(&self, meta: &Meta, prompt: &str) -> Status {
        let id = meta.id.as_str();
        let fail = |message: String| {
            let _ = self.append(id, Event::Failed { message });
            Status::Failed
        };
        let Some((program, mut args)) = (self.finder)(meta.agent) else {
            return fail(format!("{} is not installed on this device", meta.agent.label()));
        };
        // Codex asks through its app server; everything else runs one headless turn.
        let mut driver = (meta.agent == Agent::Codex && meta.mode == Mode::Ask).then(|| {
            crate::codex_server::Driver::new(&meta.cwd, prompt, meta.agent_session.as_deref())
        });
        if driver.is_some() {
            args.extend(crate::codex_server::arguments());
        } else {
            args.extend(arguments(meta.agent, meta.mode, meta.agent_session.as_deref()));
        }
        let session_dir = self.root.join(id);
        approvals::clear(&session_dir);
        if meta.agent == Agent::Claude && meta.mode == Mode::Ask {
            if let Some((server, server_args)) = lock(&self.approver).clone() {
                let mut a = server_args;
                a.push(session_dir.to_string_lossy().into_owned());
                let config = json!({"mcpServers": {"talkee": {"type": "stdio", "command": server, "args": a}}});
                let path = session_dir.join("mcp.json");
                if fs::write(&path, config.to_string()).is_ok() {
                    args.extend([
                        "--mcp-config".to_owned(),
                        path.to_string_lossy().into_owned(),
                        "--permission-prompt-tool".to_owned(),
                        "mcp__talkee__approve".to_owned(),
                    ]);
                }
            }
        }
        let mut cmd = Command::new(&program);
        cmd.args(&args).current_dir(&meta.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        no_window(&mut cmd);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return fail(format!("could not start {}: {e}", meta.agent.label())),
        };
        if let Some(r) = lock(&self.running).get_mut(id) {
            *r = child.id();
        }
        // The app server keeps reading stdin until the turn is over; a headless agent reads the
        // prompt and stdin closes.
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let write = |msg: &Value| {
            if let Some(w) = lock(&stdin).as_mut() {
                let _ = writeln!(w, "{msg}").and_then(|_| w.flush());
            }
        };
        match &driver {
            Some(d) => write(&d.begin()),
            None => {
                if let Some(mut w) = lock(&stdin).take() {
                    let _ = w.write_all(prompt.as_bytes());
                }
            }
        }
        let over = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err_tail = Arc::new(Mutex::new(String::new()));
        let err_reader = child.stderr.take().map(|mut s| {
            let tail = Arc::clone(&err_tail);
            std::thread::spawn(move || {
                let mut buf = String::new();
                let _ = s.read_to_string(&mut buf);
                let start = buf.len().saturating_sub(1500);
                let start = (start..=buf.len()).find(|i| buf.is_char_boundary(*i)).unwrap_or(buf.len());
                *lock(&tail) = buf[start..].trim().to_owned();
            })
        });
        let mut ended = None;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines().map_while(|l| l.ok()) {
                let parsed = match driver.as_mut() {
                    None => parse(meta.agent, &line),
                    Some(d) => {
                        let step = d.line(&line);
                        for msg in &step.send {
                            write(msg);
                        }
                        if let Some(q) = step.question {
                            // Waits on the person in its own thread, so Codex's other messages
                            // keep flowing; the answer goes back on the same stdin.
                            let (stdin, over, dir) = (Arc::clone(&stdin), Arc::clone(&over), session_dir.clone());
                            std::thread::spawn(move || {
                                let gone = || over.load(std::sync::atomic::Ordering::Relaxed);
                                let allow = approvals::ask(&dir, &q.tool, &q.detail, approvals::WAIT, &gone).unwrap_or(false);
                                if let Some(w) = lock(&stdin).as_mut() {
                                    let reply = crate::codex_server::Driver::answer(&q, allow);
                                    let _ = writeln!(w, "{reply}").and_then(|_| w.flush());
                                }
                            });
                        }
                        if step.finished {
                            lock(&stdin).take();
                        }
                        Parsed { events: step.events, session: step.session }
                    }
                };
                if let Some(s) = parsed.session {
                    if meta.agent_session.as_deref() != Some(s.as_str()) {
                        let _ = self.update(id, |m| m.agent_session = Some(s));
                    }
                }
                for ev in parsed.events {
                    if let Event::Text { text } = &ev {
                        let last = preview(text, 120);
                        let _ = self.update(id, |m| m.last = last);
                    }
                    if ev.ends_turn() {
                        ended = Some(matches!(ev, Event::Failed { .. }));
                    }
                    let _ = self.append(id, ev);
                }
            }
        }
        over.store(true, std::sync::atomic::Ordering::Relaxed);
        lock(&stdin).take();
        let code = child.wait().ok().and_then(|s| s.code());
        if let Some(t) = err_reader {
            let _ = t.join();
        }
        approvals::clear(&session_dir);
        if lock(&self.stopping).remove(id) {
            let _ = self.append(id, Event::Note { text: "Stopped.".into() });
            return Status::Stopped;
        }
        match ended {
            Some(false) => Status::Idle,
            Some(true) => Status::Failed,
            None => {
                let tail = lock(&err_tail).clone();
                fail(if tail.is_empty() {
                    format!("{} ended without finishing (exit code {code:?})", meta.agent.label())
                } else {
                    format!("{} ended without finishing: {tail}", meta.agent.label())
                })
            }
        }
    }

    /// Answers an `agents.*` operation; `Ok(None)` for anything else.
    pub fn handle(self: &Arc<Self>, peer: &Peer, op: &str, body: &Value) -> Result<Option<Value>> {
        self.call(&peer.name, op, body)
    }

    /// [`Host::handle`] for a caller on this device: `who` names it in the transcript unless the
    /// request says `from`.
    pub fn call(self: &Arc<Self>, who: &str, op: &str, body: &Value) -> Result<Option<Value>> {
        let from = body["from"].as_str().filter(|s| !s.is_empty()).unwrap_or(who).to_owned();
        let id = || body["id"].as_str().context("needs `id`");
        Ok(Some(match op {
            "agents.list" => json!(self.agents()),
            "agents.sessions" => json!(self.sessions()),
            "agents.start" => {
                let agent = body["agent"].as_str().and_then(Agent::parse).context("which agent? (claude or codex)")?;
                let cwd = body["cwd"].as_str().context("needs `cwd`, the folder to work in")?;
                let prompt = body["prompt"].as_str().context("needs `prompt`")?;
                let mode = serde_json::from_value(body["mode"].clone()).unwrap_or_default();
                json!({ "id": self.start(agent, Path::new(cwd), prompt, mode, &from)? })
            }
            "agents.send" => {
                let id = id()?;
                if let Ok(mode) = serde_json::from_value::<Mode>(body["mode"].clone()) {
                    self.set_mode(id, mode)?;
                }
                self.send(id, body["prompt"].as_str().context("needs `prompt`")?, &from)?;
                json!({})
            }
            "agents.events" => {
                let id = id()?;
                let (events, more) = self.events(id, body["after"].as_u64().unwrap_or(0))?;
                let pending = approvals::pending(&self.dir(id)?);
                json!({ "events": events, "more": more, "session": self.meta(id)?, "pending": pending })
            }
            "agents.attention" => json!(self.attention()),
            "agents.approve" => {
                let id = id()?;
                let rid = body["rid"].as_str().context("needs `rid`")?;
                let allow = body["allow"].as_bool().context("needs `allow`")?;
                let ask = approvals::answer(&self.dir(id)?, rid, allow)?;
                let word = if allow { "Allowed" } else { "Refused" };
                let _ = self.append(id, Event::Note { text: format!("{word} by {from}: {} {}", ask.tool, ask.detail) });
                json!({})
            }
            "agents.stop" => {
                self.stop(id()?)?;
                json!({})
            }
            _ => return Ok(None),
        }))
    }
}

/// Talkee's arguments for one headless turn. The prompt goes in on stdin, never the command line.
pub fn arguments(agent: Agent, mode: Mode, resume: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    match agent {
        Agent::Claude => {
            let perm = match mode {
                Mode::ReadOnly | Mode::Ask => "default",
                Mode::Edit => "acceptEdits",
            };
            a.extend(["-p", "--output-format", "stream-json", "--verbose", "--permission-mode", perm].map(String::from));
            if let Some(r) = resume {
                a.extend(["--resume".to_owned(), r.to_owned()]);
            }
        }
        Agent::Codex => {
            let sandbox = match mode {
                Mode::ReadOnly | Mode::Ask => "sandbox_mode=read-only",
                Mode::Edit => "sandbox_mode=workspace-write",
            };
            a.push("exec".into());
            if resume.is_some() {
                a.push("resume".into());
            }
            a.extend(["--json", "--skip-git-repo-check", "-c", sandbox].map(String::from));
            if let Some(r) = resume {
                a.push(r.to_owned());
            }
            a.push("-".into());
        }
    }
    a
}

/// Whether process `pid` is still running.
fn process_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    if cfg!(windows) {
        let mut cmd = Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]);
        no_window(&mut cmd);
        cmd.output().map(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\""))).unwrap_or(false)
    } else {
        Path::new(&format!("/proc/{pid}")).exists()
    }
}

#[cfg(windows)]
fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn no_window(_: &mut Command) {}

/// Ends a process and everything it started (npm's `.cmd` wrapper runs node underneath).
fn kill_tree(pid: u32) {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        c
    } else {
        let mut c = Command::new("kill");
        c.arg(pid.to_string());
        c
    };
    no_window(&mut cmd);
    let _ = cmd.stdout(Stdio::null()).stderr(Stdio::null()).status();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("talkee-agents-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A pretend agent: prints the lines in `script` and ignores its arguments.
    fn fake(dir: &Path, lines: &[&str]) -> Finder {
        let script = dir.join("agent-output.jsonl");
        fs::write(&script, lines.join("\n") + "\n").unwrap();
        Box::new(move |_| {
            if cfg!(windows) {
                Some((PathBuf::from("cmd"), vec!["/C".into(), "type".into(), script.display().to_string(), "&".into(), "rem".into()]))
            } else {
                Some((PathBuf::from("sh"), vec!["-c".into(), format!("cat '{}'; true", script.display()), "x".into()]))
            }
        })
    }

    fn wait_idle(host: &Host, id: &str) -> Meta {
        for _ in 0..200 {
            let m = host.meta(id).unwrap();
            if m.status != Status::Working {
                return m;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("the turn never ended");
    }

    #[test]
    fn a_turn_is_recorded_and_the_next_one_resumes() {
        let dir = tmp("turn");
        let host = Host::with_finder(
            &dir,
            fake(&dir, &[
                r#"{"type":"system","subtype":"init","session_id":"conv-1"}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hello there.\nMore."}]}}"#,
                r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5}"#,
            ]),
        );
        let id = host.start(Agent::Claude, &dir, "Say hello", Mode::ReadOnly, "phone").unwrap();
        let m = wait_idle(&host, &id);
        assert_eq!(m.status, Status::Idle);
        assert_eq!(m.agent_session.as_deref(), Some("conv-1"));
        assert_eq!(m.title, "Say hello");
        assert_eq!(m.last, "Hello there.");

        let (events, more) = host.events(&id, 0).unwrap();
        assert!(!more);
        let kinds: Vec<_> = events.iter().map(|l| l.event.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                Event::User { text: "Say hello".into(), from: "phone".into() },
                Event::Text { text: "Hello there.\nMore.".into() },
                Event::Done { cost_usd: Some(0.5) },
            ]
        );
        assert_eq!(events.iter().map(|l| l.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(host.events(&id, 2).unwrap().0.len(), 1);

        let ended = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ended);
        host.set_on_turn_end(move |m| lock(&seen).push(m.status));
        host.send(&id, "Again", "pc").unwrap();
        wait_idle(&host, &id);
        assert_eq!(host.events(&id, 3).unwrap().0[0].event, Event::User { text: "Again".into(), from: "pc".into() });
        assert_eq!(host.sessions().len(), 1);
        let att = host.attention();
        assert_eq!(att.len(), 1);
        assert_eq!(att[0]["from"], "pc");
        for _ in 0..100 {
            if !lock(&ended).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*lock(&ended), vec![Status::Idle]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_that_stops_without_an_answer_is_a_failure() {
        let dir = tmp("fail");
        let host = Host::with_finder(&dir, fake(&dir, &["not json at all"]));
        let id = host.start(Agent::Codex, &dir, "x", Mode::Edit, "pc").unwrap();
        assert_eq!(wait_idle(&host, &id).status, Status::Failed);
        assert!(matches!(host.events(&id, 0).unwrap().0.last().unwrap().event, Event::Failed { .. }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_requests_are_refused_in_words() {
        let dir = tmp("refuse");
        let host = Host::with_finder(&dir, Box::new(|_| None));
        assert!(host.start(Agent::Claude, Path::new("relative"), "x", Mode::ReadOnly, "pc").is_err());
        assert!(host.meta("../etc").is_err());
        assert!(host.events("zz", 0).is_err());
        let id = host.start(Agent::Claude, &dir, "x", Mode::ReadOnly, "pc").unwrap();
        assert_eq!(wait_idle(&host, &id).status, Status::Failed);
        assert!(host.send(&id, "  ", "pc").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_another_live_process_runs_is_left_alone() {
        let dir = tmp("alive");
        let host = Host::with_finder(&dir, Box::new(|_| None));
        let id = host.start(Agent::Claude, &dir, "x", Mode::ReadOnly, "pc").unwrap();
        wait_idle(&host, &id);
        // Pretend this live process is in the middle of a turn, then a second host opens the folder.
        host.update(&id, |m| {
            m.status = Status::Working;
            m.host_pid = Some(std::process::id());
        })
        .unwrap();
        let _second = Host::with_finder(&dir, Box::new(|_| None));
        assert_eq!(host.meta(&id).unwrap().status, Status::Working);
        // A process that has gone: the session was cut off.
        host.update(&id, |m| m.host_pid = Some(u32::MAX - 7)).unwrap();
        let _third = Host::with_finder(&dir, Box::new(|_| None));
        assert_eq!(host.meta(&id).unwrap().status, Status::Stopped);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_prompt_never_goes_on_the_command_line() {
        let a = arguments(Agent::Codex, Mode::ReadOnly, Some("th-1"));
        assert_eq!(a, ["exec", "resume", "--json", "--skip-git-repo-check", "-c", "sandbox_mode=read-only", "th-1", "-"]);
        let c = arguments(Agent::Claude, Mode::Edit, None);
        assert!(c.contains(&"acceptEdits".to_owned()) && !c.contains(&"--resume".to_owned()));
    }
}
