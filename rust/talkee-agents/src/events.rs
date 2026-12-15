//! One set of events for every agent, and the parsers that turn each agent's JSON lines into them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Agent;

/// Longest tool output kept; the rest is cut (the agent itself still saw all of it).
pub const MAX_OUTPUT: usize = 2_000;
/// Longest single message kept.
pub const MAX_TEXT: usize = 64 * 1024;

/// What happened in a session, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A prompt: who sent it, from which device.
    User { text: String, from: String },
    /// The agent's words.
    Text { text: String },
    /// The agent used a tool: `name` ("Bash", "Edit", "command"…) and one line saying on what.
    Tool { id: String, name: String, detail: String },
    /// That tool finished.
    ToolDone { id: String, ok: bool, output: String },
    /// Something the agent wanted to do and was not allowed in this mode.
    Denied { what: String },
    /// Something worth showing that is not the agent's answer (a retry, a warning).
    Note { text: String },
    /// The turn finished.
    Done {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    /// The turn failed.
    Failed { message: String },
}

impl Event {
    /// True for the event that ends a turn.
    pub fn ends_turn(&self) -> bool {
        matches!(self, Event::Done { .. } | Event::Failed { .. })
    }
}

/// An event as kept and served: its number in the session (from 1) and when (Unix seconds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Logged {
    pub seq: u64,
    pub at: u64,
    #[serde(flatten)]
    pub event: Event,
}

/// What one line of agent output meant.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub events: Vec<Event>,
    /// The agent's own id for the conversation, to resume it on the next turn.
    pub session: Option<String>,
}

/// Turns one line an agent printed into events. Lines that are not JSON, or that carry nothing to
/// show, give nothing.
pub fn parse(agent: Agent, line: &str) -> Parsed {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { return Parsed::default() };
    match agent {
        Agent::Claude => claude(&v),
        Agent::Codex => codex(&v),
    }
}

fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn str_of(v: &Value) -> String {
    v.as_str().map(str::to_owned).unwrap_or_default()
}

/// One line saying what a tool was used on: the command, the file, the pattern.
pub fn detail_of(input: &Value) -> String {
    detail(input)
}

fn detail(input: &Value) -> String {
    for key in ["command", "file_path", "path", "pattern", "url", "query", "description", "prompt"] {
        if let Some(s) = input[key].as_str() {
            return cut(s.lines().next().unwrap_or(""), 200);
        }
    }
    if input.is_null() {
        return String::new();
    }
    cut(&input.to_string(), 200)
}

/// Text of a tool result: a string, or a list of `{type: text, text}` blocks.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

/// Claude Code: `claude -p --output-format stream-json --verbose`.
fn claude(v: &Value) -> Parsed {
    let mut out = Parsed { session: v["session_id"].as_str().map(str::to_owned), ..Default::default() };
    match v["type"].as_str().unwrap_or("") {
        "assistant" => {
            for part in v["message"]["content"].as_array().into_iter().flatten() {
                match part["type"].as_str() {
                    Some("text") => {
                        let text = str_of(&part["text"]);
                        if !text.trim().is_empty() {
                            out.events.push(Event::Text { text: cut(&text, MAX_TEXT) });
                        }
                    }
                    Some("tool_use") => out.events.push(Event::Tool {
                        id: str_of(&part["id"]),
                        name: str_of(&part["name"]),
                        detail: detail(&part["input"]),
                    }),
                    _ => {}
                }
            }
        }
        "user" => {
            for part in v["message"]["content"].as_array().into_iter().flatten() {
                if part["type"] == "tool_result" {
                    out.events.push(Event::ToolDone {
                        id: str_of(&part["tool_use_id"]),
                        ok: !part["is_error"].as_bool().unwrap_or(false),
                        output: cut(&result_text(&part["content"]), MAX_OUTPUT),
                    });
                }
            }
        }
        "result" => {
            for d in v["permission_denials"].as_array().into_iter().flatten() {
                let what = format!("{} {}", str_of(&d["tool_name"]), detail(&d["tool_input"]));
                out.events.push(Event::Denied { what: what.trim().to_owned() });
            }
            let failed = v["is_error"].as_bool().unwrap_or(false) || v["subtype"].as_str() != Some("success");
            out.events.push(if failed {
                let why = v["result"].as_str().filter(|s| !s.is_empty()).or(v["subtype"].as_str()).unwrap_or("it failed");
                Event::Failed { message: cut(why, MAX_OUTPUT) }
            } else {
                Event::Done { cost_usd: v["total_cost_usd"].as_f64() }
            });
        }
        _ => {}
    }
    out
}

/// Codex: `codex exec --json`.
fn codex(v: &Value) -> Parsed {
    let mut out = Parsed::default();
    let item = &v["item"];
    let id = str_of(&item["id"]);
    match (v["type"].as_str().unwrap_or(""), item["type"].as_str().unwrap_or("")) {
        ("thread.started", _) => out.session = v["thread_id"].as_str().map(str::to_owned),
        ("item.started", "command_execution") => {
            out.events.push(Event::Tool { id, name: "command".into(), detail: cut(&str_of(&item["command"]), 200) })
        }
        ("item.completed", "command_execution") => out.events.push(Event::ToolDone {
            id,
            ok: item["exit_code"].as_i64() == Some(0) && item["status"].as_str() != Some("failed"),
            output: cut(&str_of(&item["aggregated_output"]), MAX_OUTPUT),
        }),
        ("item.completed", "agent_message") => {
            let text = str_of(&item["text"]);
            if !text.trim().is_empty() {
                out.events.push(Event::Text { text: cut(&text, MAX_TEXT) });
            }
        }
        ("item.completed", "file_change") => {
            let files: Vec<String> = item["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| format!("{} {}", str_of(&c["kind"]), str_of(&c["path"])).trim().to_owned())
                .collect();
            out.events.push(Event::Tool { id: id.clone(), name: "edit".into(), detail: cut(&files.join(", "), 200) });
            out.events.push(Event::ToolDone {
                id,
                ok: item["status"].as_str() != Some("failed"),
                output: String::new(),
            });
        }
        ("item.completed", "mcp_tool_call") => {
            let name = format!("{}.{}", str_of(&item["server"]), str_of(&item["tool"]));
            out.events.push(Event::Tool { id: id.clone(), name, detail: String::new() });
            out.events.push(Event::ToolDone { id, ok: item["status"].as_str() != Some("failed"), output: String::new() });
        }
        ("item.completed", "web_search") => {
            out.events.push(Event::Tool { id: id.clone(), name: "web search".into(), detail: str_of(&item["query"]) });
            out.events.push(Event::ToolDone { id, ok: true, output: String::new() });
        }
        ("item.completed", "error") | ("error", _) => {
            let text = v["message"].as_str().or(item["message"].as_str()).unwrap_or("").to_owned();
            if !text.is_empty() {
                out.events.push(Event::Note { text: cut(&text, MAX_OUTPUT) });
            }
        }
        ("turn.completed", _) => out.events.push(Event::Done { cost_usd: None }),
        ("turn.failed", _) => out.events.push(Event::Failed {
            message: cut(v["error"]["message"].as_str().unwrap_or("the turn failed"), MAX_OUTPUT),
        }),
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_lines_become_events() {
        let init = r#"{"type":"system","subtype":"init","session_id":"s-1","cwd":"x"}"#;
        assert_eq!(parse(Agent::Claude, init), Parsed { events: vec![], session: Some("s-1".into()) });

        let tool = r#"{"type":"assistant","session_id":"s-1","message":{"content":[
            {"type":"thinking","thinking":"hmm"},
            {"type":"text","text":"Looking."},
            {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls -la\nmore","description":"list"}}]}}"#;
        assert_eq!(
            parse(Agent::Claude, &tool.replace('\n', " ")).events,
            vec![
                Event::Text { text: "Looking.".into() },
                Event::Tool { id: "t1".into(), name: "Bash".into(), detail: "ls -la".into() },
            ]
        );

        let result = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"no such file"}]}]}}"#;
        assert_eq!(
            parse(Agent::Claude, result).events,
            vec![Event::ToolDone { id: "t1".into(), ok: false, output: "no such file".into() }]
        );

        let done = r#"{"type":"result","subtype":"success","is_error":false,"result":"hi","session_id":"s-1","total_cost_usd":0.012,
            "permission_denials":[{"tool_name":"Write","tool_input":{"file_path":"a.txt"}}]}"#;
        assert_eq!(
            parse(Agent::Claude, &done.replace('\n', " ")).events,
            vec![Event::Denied { what: "Write a.txt".into() }, Event::Done { cost_usd: Some(0.012) }]
        );

        let failed = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"s-1"}"#;
        assert_eq!(parse(Agent::Claude, failed).events, vec![Event::Failed { message: "error_max_turns".into() }]);
        assert_eq!(parse(Agent::Claude, "not json"), Parsed::default());
    }

    #[test]
    fn codex_lines_become_events() {
        let p = |l: &str| parse(Agent::Codex, l);
        assert_eq!(p(r#"{"type":"thread.started","thread_id":"th-9"}"#).session.as_deref(), Some("th-9"));
        assert_eq!(
            p(r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"cargo test","status":"in_progress"}}"#).events,
            vec![Event::Tool { id: "i1".into(), name: "command".into(), detail: "cargo test".into() }]
        );
        assert_eq!(
            p(r#"{"type":"item.completed","item":{"id":"i1","type":"command_execution","command":"cargo test","aggregated_output":"ok","exit_code":0,"status":"completed"}}"#).events,
            vec![Event::ToolDone { id: "i1".into(), ok: true, output: "ok".into() }]
        );
        assert_eq!(
            p(r#"{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"All done."}}"#).events,
            vec![Event::Text { text: "All done.".into() }]
        );
        assert_eq!(
            p(r#"{"type":"item.completed","item":{"id":"i3","type":"file_change","changes":[{"path":"a.rs","kind":"update"}],"status":"completed"}}"#).events[0],
            Event::Tool { id: "i3".into(), name: "edit".into(), detail: "update a.rs".into() }
        );
        assert_eq!(p(r#"{"type":"error","message":"Reconnecting... 2/5"}"#).events, vec![Event::Note { text: "Reconnecting... 2/5".into() }]);
        assert_eq!(p(r#"{"type":"turn.completed","usage":{}}"#).events, vec![Event::Done { cost_usd: None }]);
        assert_eq!(
            p(r#"{"type":"turn.failed","error":{"message":"quota"}}"#).events,
            vec![Event::Failed { message: "quota".into() }]
        );
    }

    #[test]
    fn long_output_is_cut_on_a_character_boundary() {
        let s = "é".repeat(MAX_OUTPUT);
        let c = cut(&s, MAX_OUTPUT);
        assert!(c.len() <= MAX_OUTPUT + "…".len());
        assert!(c.ends_with('…'));
    }

    #[test]
    fn events_keep_their_kind_on_the_wire() {
        let l = Logged { seq: 3, at: 9, event: Event::Text { text: "hi".into() } };
        let j = serde_json::to_value(&l).unwrap();
        assert_eq!(j, serde_json::json!({"seq":3,"at":9,"kind":"text","text":"hi"}));
        assert_eq!(serde_json::from_value::<Logged>(j).unwrap(), l);
    }
}
