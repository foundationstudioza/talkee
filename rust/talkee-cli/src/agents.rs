//! `talkee agents`: coding agents on this PC, or on another device with `--on <device>`.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use talkee_agents::{Agent, Event, Host, Logged, Meta, Mode, Status};
use talkee_store::Store;

#[derive(Args, Debug)]
pub struct AgentsArgs {
    /// Run on this paired device instead of this PC (its name or id).
    #[arg(long, global = true)]
    on: Option<String>,
    #[command(subcommand)]
    command: AgentsCommand,
}

#[derive(Subcommand, Debug)]
enum AgentsCommand {
    /// Which agents are installed.
    List,
    /// The sessions, newest first.
    Sessions,
    /// Start a session and follow it until the turn ends.
    Start {
        /// claude or codex.
        #[arg(long, default_value = "claude")]
        agent: String,
        /// The folder to work in (default: this folder; with --on, a folder on that device).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Let the agent edit files there. Without it, it can only read.
        #[arg(long)]
        edit: bool,
        /// Ask before anything beyond reading (Claude Code): answer with `talkee agents approve`.
        #[arg(long, conflicts_with = "edit")]
        ask: bool,
        prompt: String,
    },
    /// Send a session its next message and follow the turn.
    Send {
        id: String,
        prompt: String,
        /// Let it edit files from now on.
        #[arg(long)]
        edit: bool,
    },
    /// Print a session from the start (and follow it while it works).
    Show { id: String },
    /// Stop the turn that is running.
    Stop { id: String },
    /// Allow what a session in ask mode is waiting to do.
    Approve { id: String, rid: String },
    /// Refuse it.
    Deny { id: String, rid: String },
    /// Serves the approval tool to Claude Code (started by Talkee itself).
    #[command(hide = true)]
    ApprovalMcp { dir: PathBuf },
}

/// Either the agent host in this process or one on another device.
enum Target {
    Here(Arc<Host>),
    There(Box<dyn talkee_mesh::files::Caller + Send>),
}

impl Target {
    fn call(&mut self, op: &str, body: Value) -> Result<Value> {
        match self {
            Target::Here(host) => host.call("this PC", op, &body)?.context("unknown operation"),
            Target::There(c) => c.call(op, body),
        }
    }
}

pub fn run(args: AgentsArgs) -> Result<()> {
    if let AgentsCommand::ApprovalMcp { dir } = &args.command {
        return talkee_agents::approvals::serve(dir);
    }
    let store = Store::open()?;
    let mut target = match &args.on {
        None => {
            let host = Host::new(store.root());
            if let Ok(me) = std::env::current_exe() {
                host.set_approval_server(me, vec!["agents".into(), "approval-mcp".into()]);
            }
            Target::Here(host)
        }
        Some(who) => {
            let mut resolve =
                |id: &str, t: Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
            let (_, caller) = talkee_mesh::node::connect_caller(&store, who, &mut resolve)?;
            Target::There(caller)
        }
    };
    match args.command {
        AgentsCommand::List => {
            let list = target.call("agents.list", json!({}))?;
            let list = list.as_array().cloned().unwrap_or_default();
            if list.is_empty() {
                println!("No agents installed (Talkee drives claude and codex).");
            }
            for a in list {
                println!("{:<8} {:<12} {}", a["id"].as_str().unwrap_or(""), a["name"].as_str().unwrap_or(""), a["version"].as_str().unwrap_or(""));
            }
        }
        AgentsCommand::Sessions => {
            let list: Vec<Meta> = serde_json::from_value(target.call("agents.sessions", json!({}))?)?;
            if list.is_empty() {
                println!("No sessions yet.");
            }
            for m in list {
                println!("{}  {:<7} {:<8} {}  ({})", m.id, m.agent.command(), status_word(m.status), m.title, m.cwd);
            }
        }
        AgentsCommand::Start { agent, cwd, edit, ask, prompt } => {
            let agent = Agent::parse(&agent).context("which agent? claude or codex")?;
            let cwd = match cwd {
                Some(c) => c,
                None if args.on.is_none() => std::env::current_dir()?,
                None => bail!("with --on, say which folder there with --cwd"),
            };
            let cwd = if args.on.is_none() { std::fs::canonicalize(&cwd).unwrap_or(cwd) } else { cwd };
            let mode = if edit {
                Mode::Edit
            } else if ask {
                Mode::Ask
            } else {
                Mode::ReadOnly
            };
            let a = target.call(
                "agents.start",
                json!({"agent": agent.command(), "cwd": cwd.to_string_lossy().trim_start_matches(r"\\?\"), "prompt": prompt, "mode": mode}),
            )?;
            let id = a["id"].as_str().context("no session id in the answer")?.to_owned();
            println!("session {id}");
            follow(&mut target, &id, 0)?;
        }
        AgentsCommand::Send { id, prompt, edit } => {
            let (_, last) = fetch(&mut target, &id, 0)?;
            let mut body = json!({"id": id, "prompt": prompt});
            if edit {
                body["mode"] = json!(Mode::Edit);
            }
            target.call("agents.send", body)?;
            follow(&mut target, &id, last)?;
        }
        AgentsCommand::Show { id } => follow(&mut target, &id, 0)?,
        AgentsCommand::Approve { id, rid } => answer(&mut target, &id, &rid, true)?,
        AgentsCommand::Deny { id, rid } => answer(&mut target, &id, &rid, false)?,
        AgentsCommand::ApprovalMcp { .. } => unreachable!("answered above"),
        AgentsCommand::Stop { id } => {
            target.call("agents.stop", json!({"id": id}))?;
            println!("Stopping.");
        }
    }
    Ok(())
}

fn answer(target: &mut Target, id: &str, rid: &str, allow: bool) -> Result<()> {
    target.call("agents.approve", json!({"id": id, "rid": rid, "allow": allow}))?;
    println!("{}", if allow { "Allowed." } else { "Refused." });
    Ok(())
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Working => "working",
        Status::Idle => "idle",
        Status::Failed => "failed",
        Status::Stopped => "stopped",
    }
}

/// Every event after `after`, and the number of the last one.
fn fetch(target: &mut Target, id: &str, mut after: u64) -> Result<(Vec<Logged>, u64)> {
    let mut all = Vec::new();
    loop {
        let a = target.call("agents.events", json!({"id": id, "after": after}))?;
        let events: Vec<Logged> = serde_json::from_value(a["events"].clone())?;
        if let Some(l) = events.last() {
            after = l.seq;
        }
        all.extend(events);
        if a["more"] != true {
            return Ok((all, after));
        }
    }
}

/// Prints events as they come until the session stops working.
fn follow(target: &mut Target, id: &str, mut after: u64) -> Result<()> {
    let mut asked = std::collections::HashSet::new();
    loop {
        let a = target.call("agents.events", json!({"id": id, "after": after}))?;
        let events: Vec<Logged> = serde_json::from_value(a["events"].clone())?;
        for l in &events {
            print_event(&l.event);
            after = l.seq;
        }
        for q in a["pending"].as_array().into_iter().flatten() {
            let rid = q["rid"].as_str().unwrap_or("");
            if asked.insert(rid.to_owned()) {
                println!(
                    "  ? wants to use {} {}  (talkee agents approve {id} {rid}, or deny)",
                    q["tool"].as_str().unwrap_or(""),
                    q["detail"].as_str().unwrap_or("")
                );
            }
        }
        let meta: Meta = serde_json::from_value(a["session"].clone())?;
        if a["more"] == true {
            continue;
        }
        if meta.status != Status::Working {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn print_event(e: &Event) {
    match e {
        Event::User { text, from } => println!("\n> ({from}) {text}"),
        Event::Text { text } => println!("\n{text}"),
        Event::Tool { name, detail, .. } => println!("  · {name} {detail}"),
        Event::ToolDone { ok: false, output, .. } => {
            println!("    failed: {}", output.lines().next().unwrap_or(""))
        }
        Event::ToolDone { .. } => {}
        Event::Denied { what } => println!("  ! not allowed in this mode: {what}"),
        Event::Note { text } => println!("  ({text})"),
        Event::Done { cost_usd } => match cost_usd {
            Some(c) => println!("\n[done, ${c:.4}]"),
            None => println!("\n[done]"),
        },
        Event::Failed { message } => println!("\n[failed: {message}]"),
    }
}
