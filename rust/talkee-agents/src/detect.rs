//! Which agents are installed here, found on `PATH` and asked their version. Nothing is started that
//! could open a session, run an MCP server or ask for a login.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The agents Talkee knows how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Codex,
}

impl Agent {
    pub const ALL: [Agent; 2] = [Agent::Claude, Agent::Codex];

    /// The command on `PATH`.
    pub fn command(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }

    /// The name people know it by.
    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
        }
    }

    pub fn parse(s: &str) -> Option<Agent> {
        Agent::ALL.into_iter().find(|a| a.command() == s.trim().to_ascii_lowercase())
    }
}

/// One agent as found on this device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: Agent,
    pub name: String,
    /// What `--version` printed, first line; empty when it did not answer.
    pub version: String,
}

/// The full path of `name` on `PATH`, trying Windows' runnable extensions (npm installs `.cmd`).
pub fn find(name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat"] } else { &[""] };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| exts.iter().map(move |e| dir.join(format!("{name}{e}"))))
        .find(|p| p.is_file())
}

/// The agents installed here. Takes a second or two (each is asked its version, in parallel).
pub fn detect() -> Vec<AgentInfo> {
    let found: Vec<_> = Agent::ALL
        .into_iter()
        .filter_map(|a| find(a.command()).map(|p| (a, p)))
        .map(|(a, p)| (a, std::thread::spawn(move || version(&p))))
        .collect();
    found
        .into_iter()
        .map(|(a, t)| AgentInfo { id: a, name: a.label().to_owned(), version: t.join().unwrap_or_default() })
        .collect()
}

fn version(program: &std::path::Path) -> String {
    let child = Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return String::new() };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < Duration::from_secs(20) => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                return String::new();
            }
        }
    }
    let mut out = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut s, &mut out);
    }
    out.lines().next().unwrap_or("").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_named_by_their_command() {
        assert_eq!(Agent::parse("Claude"), Some(Agent::Claude));
        assert_eq!(Agent::parse("codex"), Some(Agent::Codex));
        assert_eq!(Agent::parse("gemini"), None);
        assert_eq!(serde_json::to_string(&Agent::Codex).unwrap(), "\"codex\"");
    }
}
