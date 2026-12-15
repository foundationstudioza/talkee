//! Codex in "ask" mode, driven through `codex app-server`: JSON-RPC, one message per line, on its
//! stdin and stdout. `codex exec` cannot stop to ask; the app server sends a request when Codex
//! wants to run a command or change a file, and waits for the answer. Types follow the protocol
//! Codex itself generates (`codex app-server generate-ts`), checked against codex-cli 0.170.
//!
//! [`Driver`] only translates: the host feeds it each line Codex writes and sends what it returns.

use crate::events::Event;
use serde_json::{json, Value};
use std::collections::HashMap;

const INIT: u64 = 1;
const THREAD: u64 = 2;
const TURN: u64 = 3;

/// The arguments after the `codex` program.
pub fn arguments() -> Vec<String> {
    vec!["app-server".into()]
}

/// A question Codex asked: answer it with [`Driver::answer`].
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub rpc_id: Value,
    pub method: String,
    pub tool: String,
    pub detail: String,
}

/// What one line from Codex led to.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    pub events: Vec<Event>,
    /// Codex's thread id, once known: what a later turn resumes.
    pub session: Option<String>,
    /// Messages to write to Codex, in order.
    pub send: Vec<Value>,
    pub question: Option<Question>,
    /// The turn is over: close Codex's stdin.
    pub finished: bool,
}

pub struct Driver {
    cwd: String,
    prompt: String,
    resume: Option<String>,
    /// What each started item was about, for questions that only name the item.
    items: HashMap<String, String>,
}

fn rpc(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn cut(s: &str, n: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}...", &s[..i]),
        None => s.to_owned(),
    }
}

/// The paths a file change touches, as one line.
fn paths(changes: &Value) -> String {
    let list: Vec<String> = changes
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| {
                    let kind = c["kind"]["type"].as_str().or_else(|| c["kind"].as_str()).unwrap_or("edit");
                    format!("{kind} {}", c["path"].as_str().unwrap_or("?"))
                })
                .collect()
        })
        .unwrap_or_default();
    cut(&list.join(", "), 200)
}

impl Driver {
    pub fn new(cwd: &str, prompt: &str, resume: Option<&str>) -> Self {
        Driver { cwd: cwd.into(), prompt: prompt.into(), resume: resume.map(str::to_owned), items: HashMap::new() }
    }

    /// The first message to send.
    pub fn begin(&self) -> Value {
        rpc(INIT, "initialize", json!({
            "clientInfo": {"name": "talkee", "title": "Talkee", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": null,
        }))
    }

    /// The reply to a question: allowed or not.
    pub fn answer(q: &Question, allow: bool) -> Value {
        let decision = match (q.method.starts_with("item/"), allow) {
            (true, true) => json!("accept"),
            (true, false) => json!("decline"),
            (false, true) => json!("approved"),
            (false, false) => json!({"denied": {"rejection": "The person said no (or did not answer in time)."}}),
        };
        json!({"jsonrpc": "2.0", "id": q.rpc_id, "result": {"decision": decision}})
    }

    /// One line Codex wrote.
    pub fn line(&mut self, line: &str) -> Step {
        let mut step = Step::default();
        let Ok(m) = serde_json::from_str::<Value>(line) else { return step };
        let method = m["method"].as_str().unwrap_or("");
        let params = &m["params"];
        match (method, m.get("id")) {
            ("", Some(id)) => self.response(id.as_u64().unwrap_or(0), &m, &mut step),
            (_, Some(id)) => self.request(id.clone(), method, params, &mut step),
            _ => self.notification(method, params, &mut step),
        }
        step
    }

    fn response(&mut self, id: u64, m: &Value, step: &mut Step) {
        if let Some(e) = m.get("error") {
            let message = e["message"].as_str().unwrap_or("Codex refused").to_owned();
            step.events.push(Event::Failed { message: format!("Codex: {message}") });
            step.finished = true;
            return;
        }
        let r = &m["result"];
        match id {
            INIT => {
                step.send.push(json!({"jsonrpc": "2.0", "method": "initialized"}));
                // Ask before anything is written or run: a read-only sandbox, and a question for
                // anything that would need more.
                let mut p = json!({"cwd": self.cwd, "approvalPolicy": "untrusted", "sandbox": "read-only"});
                let method = match &self.resume {
                    Some(t) => {
                        p["threadId"] = json!(t);
                        "thread/resume"
                    }
                    None => "thread/start",
                };
                step.send.push(rpc(THREAD, method, p));
            }
            THREAD => {
                let Some(thread) = r["thread"]["id"].as_str() else {
                    step.events.push(Event::Failed { message: "Codex did not open a conversation".into() });
                    step.finished = true;
                    return;
                };
                step.session = Some(thread.to_owned());
                step.send.push(rpc(TURN, "turn/start", json!({
                    "threadId": thread,
                    "input": [{"type": "text", "text": self.prompt, "text_elements": []}],
                })));
            }
            _ => {}
        }
    }

    fn request(&mut self, rpc_id: Value, method: &str, p: &Value, step: &mut Step) {
        let item = p["itemId"].as_str().or_else(|| p["callId"].as_str()).unwrap_or("");
        let reason = p["reason"].as_str().unwrap_or("");
        let (tool, detail) = match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => {
                let command = match &p["command"] {
                    Value::String(s) => s.clone(),
                    Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
                    _ => self.items.get(item).cloned().unwrap_or_default(),
                };
                ("command".to_owned(), command)
            }
            "item/fileChange/requestApproval" | "applyPatchApproval" => {
                let what = self.items.get(item).cloned().filter(|s| !s.is_empty());
                ("edit".to_owned(), what.unwrap_or_else(|| paths(&p["fileChanges"])))
            }
            _ => {
                // Something this version of Talkee cannot ask about: say no rather than hang.
                step.send.push(json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32601, "message": format!("Talkee does not handle {method}")}}));
                return;
            }
        };
        let detail = if reason.is_empty() { cut(&detail, 300) } else { format!("{} ({})", cut(&detail, 300), cut(reason, 200)) };
        step.question = Some(Question { rpc_id, method: method.to_owned(), tool, detail });
    }

    fn notification(&mut self, method: &str, p: &Value, step: &mut Step) {
        let item = &p["item"];
        let id = item["id"].as_str().unwrap_or("").to_owned();
        match (method, item["type"].as_str().unwrap_or("")) {
            ("item/started", "commandExecution") => {
                let command = item["command"].as_str().unwrap_or("").to_owned();
                self.items.insert(id.clone(), command.clone());
                step.events.push(Event::Tool { id, name: "command".into(), detail: cut(&command, 200) });
            }
            ("item/completed", "commandExecution") => {
                let ok = item["exitCode"].as_i64() == Some(0) && item["status"].as_str() != Some("failed");
                let output = cut(item["aggregatedOutput"].as_str().unwrap_or(""), 2000);
                step.events.push(Event::ToolDone { id, ok, output });
            }
            ("item/started", "fileChange") => {
                let what = paths(&item["changes"]);
                self.items.insert(id.clone(), what.clone());
                step.events.push(Event::Tool { id, name: "edit".into(), detail: what });
            }
            ("item/completed", "fileChange") => {
                let ok = item["status"].as_str() == Some("completed");
                step.events.push(Event::ToolDone { id, ok, output: String::new() });
            }
            ("item/started", "mcpToolCall") => {
                let name = format!("{}.{}", item["server"].as_str().unwrap_or(""), item["tool"].as_str().unwrap_or(""));
                step.events.push(Event::Tool { id, name, detail: String::new() });
            }
            ("item/completed", "mcpToolCall") => {
                step.events.push(Event::ToolDone { id, ok: item["error"].is_null(), output: String::new() });
            }
            ("item/completed", "agentMessage") => {
                let text = item["text"].as_str().unwrap_or("").trim().to_owned();
                if !text.is_empty() {
                    step.events.push(Event::Text { text });
                }
            }
            ("turn/completed", _) => {
                let turn = &p["turn"];
                step.events.push(match turn["status"].as_str() {
                    Some("failed") => Event::Failed {
                        message: turn["error"]["message"].as_str().unwrap_or("Codex failed").to_owned(),
                    },
                    Some("interrupted") => Event::Failed { message: "Codex stopped before finishing".into() },
                    _ => Event::Done { cost_usd: None },
                });
                step.finished = true;
            }
            ("error", _) if p["willRetry"].as_bool() == Some(true) => {
                let why = p["error"]["message"].as_str().unwrap_or("a problem");
                step.events.push(Event::Note { text: format!("Codex is trying again after {why}") });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_turn_with_one_question() {
        let mut d = Driver::new("E:\\w", "make hello.txt", None);
        assert_eq!(d.begin()["method"], "initialize");
        let s = d.line(r#"{"id":1,"result":{"userAgent":"x"}}"#);
        assert_eq!(s.send[0]["method"], "initialized");
        assert_eq!(s.send[1]["method"], "thread/start");
        assert_eq!(s.send[1]["params"]["sandbox"], "read-only");
        let s = d.line(r#"{"id":2,"result":{"thread":{"id":"t1"}}}"#);
        assert_eq!(s.session.as_deref(), Some("t1"));
        assert_eq!(s.send[0]["params"]["input"][0]["text"], "make hello.txt");
        let s = d.line(r#"{"method":"item/started","params":{"item":{"type":"commandExecution","id":"c1","command":"echo yes > hello.txt","status":"inProgress"}}}"#);
        assert_eq!(s.events, vec![Event::Tool { id: "c1".into(), name: "command".into(), detail: "echo yes > hello.txt".into() }]);
        let s = d.line(r#"{"id":0,"method":"item/commandExecution/requestApproval","params":{"itemId":"c1","command":"echo yes > hello.txt","reason":"The workspace is read-only."}}"#);
        let q = s.question.expect("a question");
        assert_eq!(q.tool, "command");
        assert_eq!(q.detail, "echo yes > hello.txt (The workspace is read-only.)");
        assert_eq!(Driver::answer(&q, true), json!({"jsonrpc":"2.0","id":0,"result":{"decision":"accept"}}));
        assert_eq!(Driver::answer(&q, false)["result"]["decision"], "decline");
        let s = d.line(r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"c1","aggregatedOutput":"","exitCode":0,"status":"completed"}}}"#);
        assert_eq!(s.events, vec![Event::ToolDone { id: "c1".into(), ok: true, output: String::new() }]);
        let s = d.line(r#"{"method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","text":"done"}}}"#);
        assert_eq!(s.events, vec![Event::Text { text: "done".into() }]);
        let s = d.line(r#"{"method":"turn/completed","params":{"turn":{"status":"completed"}}}"#);
        assert_eq!(s.events, vec![Event::Done { cost_usd: None }]);
        assert!(s.finished);
    }

    #[test]
    fn a_resumed_turn_and_a_file_question() {
        let mut d = Driver::new("E:\\w", "again", Some("t9"));
        let s = d.line(r#"{"id":1,"result":{}}"#);
        assert_eq!(s.send[1]["method"], "thread/resume");
        assert_eq!(s.send[1]["params"]["threadId"], "t9");
        d.line(r#"{"method":"item/started","params":{"item":{"type":"fileChange","id":"f1","changes":[{"path":"a.rs","kind":{"type":"update"},"diff":""}],"status":"inProgress"}}}"#);
        let q = d.line(r#"{"id":"r7","method":"item/fileChange/requestApproval","params":{"itemId":"f1"}}"#).question.unwrap();
        assert_eq!((q.tool.as_str(), q.detail.as_str()), ("edit", "update a.rs"));
        let legacy = Question { rpc_id: json!(4), method: "applyPatchApproval".into(), tool: "edit".into(), detail: String::new() };
        assert_eq!(Driver::answer(&legacy, true)["result"]["decision"], "approved");
    }

    #[test]
    fn errors_end_the_turn() {
        let mut d = Driver::new("E:\\w", "x", None);
        let s = d.line(r#"{"id":2,"error":{"code":-1,"message":"no such thread"}}"#);
        assert!(s.finished);
        assert_eq!(s.events, vec![Event::Failed { message: "Codex: no such thread".into() }]);
        let s = d.line(r#"{"id":5,"method":"item/tool/requestUserInput","params":{}}"#);
        assert_eq!(s.send[0]["error"]["code"], -32601);
        let s = d.line(r#"{"method":"turn/completed","params":{"turn":{"status":"failed","error":{"message":"quota"}}}}"#);
        assert_eq!(s.events, vec![Event::Failed { message: "quota".into() }]);
    }
}
