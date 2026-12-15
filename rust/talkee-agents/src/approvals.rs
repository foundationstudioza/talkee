//! Live approvals for Claude Code: a small MCP server (stdio) offering one tool, `approve`, which
//! Claude calls through `--permission-prompt-tool mcp__talkee__approve` whenever it wants to do
//! something its mode does not already allow.
//!
//! The server runs in its own process, started by Claude, so it talks to the agent host through
//! files in the session folder: it writes `approvals/<rid>.ask.json` and waits for
//! `approvals/<rid>.answer.json`, which [`answer`] writes when a person presses Allow or Deny on
//! any device. No answer in [`WAIT`] means no.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a question waits for a person before it counts as refused.
pub const WAIT: Duration = Duration::from_secs(30 * 60);

/// A question waiting for a person.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    pub rid: String,
    /// The tool the agent wants to use ("Bash", "Write"…) and on what.
    pub tool: String,
    pub detail: String,
    pub at: u64,
}

fn folder(session_dir: &Path) -> PathBuf {
    session_dir.join("approvals")
}

/// The questions in a session still waiting for an answer, oldest first.
pub fn pending(session_dir: &Path) -> Vec<Ask> {
    let dir = folder(session_dir);
    let mut all: Vec<Ask> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".ask.json"))
        .filter_map(|e| serde_json::from_slice::<Ask>(&fs::read(e.path()).ok()?).ok())
        .filter(|a| !dir.join(format!("{}.answer.json", a.rid)).exists())
        .collect();
    all.sort_by_key(|a| a.at);
    all
}

/// Answers question `rid`. Answers the question, or an error when there is no such question.
pub fn answer(session_dir: &Path, rid: &str, allow: bool) -> Result<Ask> {
    if rid.is_empty() || !rid.chars().all(|c| c.is_ascii_alphanumeric()) {
        anyhow::bail!("no such question");
    }
    let dir = folder(session_dir);
    let ask: Ask = serde_json::from_slice(&fs::read(dir.join(format!("{rid}.ask.json"))).map_err(|_| anyhow::anyhow!("that question was already answered or has gone"))?)?;
    fs::write(dir.join(format!("{rid}.answer.json")), json!({ "allow": allow }).to_string())?;
    Ok(ask)
}

/// Drops every question of a session (its turn ended).
pub fn clear(session_dir: &Path) {
    let _ = fs::remove_dir_all(folder(session_dir));
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Writes a question and waits for its answer. True means allowed.
fn ask_and_wait(session_dir: &Path, tool: &str, input: &Value, wait: Duration) -> Result<bool> {
    ask(session_dir, tool, &crate::events::detail_of(input), wait, &|| false)
}

/// Writes a question with its one-line `detail` and waits for its answer, up to `wait` or until
/// `gone()` says nobody needs it any more. True means allowed.
pub(crate) fn ask(session_dir: &Path, tool: &str, detail: &str, wait: Duration, gone: &dyn Fn() -> bool) -> Result<bool> {
    let dir = folder(session_dir);
    fs::create_dir_all(&dir)?;
    let mut raw = [0u8; 6];
    getrandom::getrandom(&mut raw).map_err(|e| anyhow::anyhow!("{e}"))?;
    let rid = hex::encode(raw);
    let ask = Ask { rid: rid.clone(), tool: tool.to_owned(), detail: detail.to_owned(), at: now() };
    fs::write(dir.join(format!("{rid}.ask.json")), serde_json::to_vec(&ask)?)?;
    let answer_path = dir.join(format!("{rid}.answer.json"));
    let start = Instant::now();
    let allowed = loop {
        if let Ok(bytes) = fs::read(&answer_path) {
            break serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v["allow"].as_bool()).unwrap_or(false);
        }
        if start.elapsed() > wait || gone() {
            break false;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let _ = fs::remove_file(dir.join(format!("{rid}.ask.json")));
    let _ = fs::remove_file(answer_path);
    Ok(allowed)
}

/// Answers one JSON-RPC message; `None` for notifications.
fn reply(session_dir: &Path, msg: &Value, wait: Duration) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "talkee", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": [{
            "name": "approve",
            "description": "Asks the person, on their phone or PC, whether this action may go ahead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tool_name": { "type": "string" },
                    "input": { "type": "object" },
                    "tool_use_id": { "type": "string" },
                },
                "required": ["tool_name", "input"],
            },
        }]}),
        "tools/call" => {
            let args = &msg["params"]["arguments"];
            let tool = args["tool_name"].as_str().unwrap_or("a tool");
            let input = &args["input"];
            let decision = match ask_and_wait(session_dir, tool, input, wait) {
                Ok(true) => json!({ "behavior": "allow", "updatedInput": input }),
                Ok(false) => json!({ "behavior": "deny", "message": "The person said no (or did not answer in time)." }),
                Err(e) => json!({ "behavior": "deny", "message": format!("Talkee could not ask: {e}") }),
            };
            json!({ "content": [{ "type": "text", "text": decision.to_string() }] })
        }
        other => {
            return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {other}") } }))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Serves the approval tool on stdin/stdout until stdin closes. `session_dir` is the session's folder.
pub fn serve(session_dir: &Path) -> Result<()> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.context("reading from the agent")?;
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(r) = reply(session_dir, &msg, WAIT) {
            writeln!(out, "{r}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("talkee-approvals-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_server_introduces_its_one_tool() {
        let dir = tmp("intro");
        let init = reply(&dir, &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}), WAIT).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(reply(&dir, &json!({"jsonrpc":"2.0","method":"notifications/initialized"}), WAIT).is_none());
        let list = reply(&dir, &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}), WAIT).unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "approve");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_question_waits_for_a_person_and_carries_their_answer() {
        let dir = Arc::new(tmp("ask"));
        let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"approve",
            "arguments":{"tool_name":"Bash","input":{"command":"rm -rf build"}}}});
        let d = Arc::clone(&dir);
        let c = call.clone();
        let waiting = std::thread::spawn(move || reply(&d, &c, Duration::from_secs(10)).unwrap());
        let ask = loop {
            if let Some(a) = pending(&dir).pop() {
                break a;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!((ask.tool.as_str(), ask.detail.as_str()), ("Bash", "rm -rf build"));
        answer(&dir, &ask.rid, true).unwrap();
        let r = waiting.join().unwrap();
        let decision: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(decision["behavior"], "allow");
        assert_eq!(decision["updatedInput"]["command"], "rm -rf build");
        assert!(pending(&dir).is_empty());
        assert!(answer(&dir, &ask.rid, true).is_err(), "an answered question cannot be answered again");

        // No answer in time is a no.
        let r = reply(&dir, &call, Duration::from_millis(300)).unwrap();
        let decision: Value = serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(decision["behavior"], "deny");
        assert!(answer(&dir, "../x", true).is_err());
        let _ = fs::remove_dir_all(&*dir);
    }
}
