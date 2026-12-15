//! The Agents card in the window: sessions of Claude Code and Codex on this PC, a form to start one,
//! and the open session's conversation with a box for the next message.
//!
//! The agents run in the tray process (which also serves them to other devices); the window reaches
//! them through the local server's `POST /agents` (see `wizard.rs`), on threads, and picks up the
//! answers on later frames.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, Stroke};
use serde_json::{json, Value};
use talkee_agents::approvals::Ask;
use talkee_agents::{Agent, AgentInfo, Event, Logged, Meta, Mode, Status};

use crate::window::{AMBER, DIM, FAINT, GREEN, LINE, PANEL, RED};

/// One request to the agent host in the tray process. Errors come back in words.
fn call(port: u16, token: &str, op: &str, body: Value) -> Result<Value, String> {
    let payload = json!({"op": op, "body": body}).to_string();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .map_err(|_| "Talkee is not running in the tray".to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    write!(
        s,
        "POST /agents?t={token} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )
    .map_err(|e| e.to_string())?;
    let mut response = String::new();
    s.read_to_string(&mut response).map_err(|e| e.to_string())?;
    let (head, body) = response.split_once("\r\n\r\n").ok_or("no answer")?;
    if head.lines().next().is_some_and(|l| l.contains(" 2")) {
        serde_json::from_str(body).map_err(|e| e.to_string())
    } else {
        Err(body.trim().to_string())
    }
}

enum Reply {
    Agents(Vec<AgentInfo>),
    Sessions(Vec<Meta>),
    Events { id: String, events: Vec<Logged>, session: Meta, pending: Vec<Ask> },
    Started(String),
    Done,
    Error(String),
}

pub struct AgentsPanel {
    port: u16,
    token: String,
    replies: Arc<Mutex<Vec<Reply>>>,
    agents: Vec<AgentInfo>,
    sessions: Vec<Meta>,
    listed: Option<Instant>,
    /// The open session, its events so far, and the last time it was asked.
    open: Option<String>,
    session: Option<Meta>,
    events: Vec<Logged>,
    /// Questions the open session is waiting on.
    pending: Vec<Ask>,
    polled: Option<Instant>,
    asking: bool,
    /// The new-session form.
    form: bool,
    agent: Agent,
    folder: String,
    prompt: String,
    mode: Mode,
    picking: Option<Arc<Mutex<Option<Option<std::path::PathBuf>>>>>,
    /// The "Attach..." dialog, while it is open.
    attaching: Option<Arc<Mutex<Option<Option<std::path::PathBuf>>>>>,
    /// The next message in the open session.
    draft: String,
    error: Option<String>,
}

impl AgentsPanel {
    pub fn new(port: u16, token: String) -> Self {
        let p = AgentsPanel {
            port,
            token,
            replies: Arc::default(),
            agents: Vec::new(),
            sessions: Vec::new(),
            listed: None,
            open: None,
            session: None,
            events: Vec::new(),
            pending: Vec::new(),
            polled: None,
            asking: false,
            form: false,
            agent: Agent::Claude,
            folder: String::new(),
            prompt: String::new(),
            mode: Mode::Ask,
            picking: None,
            attaching: None,
            draft: String::new(),
            error: None,
        };
        p.ask("agents.list", json!({}));
        p
    }

    /// Sends `op` on a thread; the answer arrives in `replies`.
    fn ask(&self, op: &'static str, body: Value) {
        let (port, token, replies) = (self.port, self.token.clone(), Arc::clone(&self.replies));
        thread::spawn(move || {
            let id = body["id"].as_str().unwrap_or("").to_owned();
            let reply = match call(port, &token, op, body) {
                Err(e) => Reply::Error(e),
                Ok(v) => match op {
                    "agents.list" => Reply::Agents(serde_json::from_value(v).unwrap_or_default()),
                    "agents.sessions" => Reply::Sessions(serde_json::from_value(v).unwrap_or_default()),
                    "agents.events" => match (
                        serde_json::from_value(v["events"].clone()),
                        serde_json::from_value(v["session"].clone()),
                    ) {
                        (Ok(events), Ok(session)) => Reply::Events {
                            id,
                            events,
                            session,
                            pending: serde_json::from_value(v["pending"].clone()).unwrap_or_default(),
                        },
                        _ => Reply::Error("the answer could not be read".into()),
                    },
                    "agents.start" => Reply::Started(v["id"].as_str().unwrap_or("").to_owned()),
                    _ => Reply::Done,
                },
            };
            if let Ok(mut r) = replies.lock() {
                r.push(reply);
            }
        });
    }

    fn poll(&mut self) {
        let replies: Vec<Reply> = self.replies.lock().map(|mut r| r.drain(..).collect()).unwrap_or_default();
        for reply in replies {
            match reply {
                Reply::Agents(a) => {
                    if let Some(first) = a.first() {
                        if !a.iter().any(|x| x.id == self.agent) {
                            self.agent = first.id;
                        }
                    }
                    self.agents = a;
                }
                Reply::Sessions(s) => self.sessions = s,
                Reply::Events { id, events, session, pending } => {
                    self.asking = false;
                    if self.open.as_deref() == Some(id.as_str()) {
                        self.pending = pending;
                        let last = self.events.last().map_or(0, |l| l.seq);
                        self.events.extend(events.into_iter().filter(|l| l.seq > last));
                        self.session = Some(session);
                    }
                }
                Reply::Started(id) => {
                    self.form = false;
                    self.prompt.clear();
                    self.select(id);
                    self.listed = None;
                }
                Reply::Done => {
                    self.polled = None;
                    self.listed = None;
                }
                Reply::Error(e) => {
                    self.asking = false;
                    self.error = Some(e);
                }
            }
        }
        if let Some(slot) = &self.picking {
            if let Some(chosen) = slot.lock().ok().and_then(|mut s| s.take()) {
                self.picking = None;
                if let Some(folder) = chosen {
                    self.folder = folder.display().to_string();
                }
            }
        }
        if let Some(slot) = &self.attaching {
            if let Some(chosen) = slot.lock().ok().and_then(|mut s| s.take()) {
                self.attaching = None;
                if let Some(file) = chosen {
                    self.draft = attach_line(&self.draft, &file.display().to_string());
                }
            }
        }
        if self.listed.map_or(true, |t| t.elapsed() > Duration::from_secs(5)) {
            self.listed = Some(Instant::now());
            self.ask("agents.sessions", json!({}));
        }
        let working = self.session.as_ref().map_or(true, |s| s.status == Status::Working);
        let every = if working { Duration::from_millis(1200) } else { Duration::from_secs(6) };
        if let Some(id) = self.open.clone() {
            if !self.asking && self.polled.map_or(true, |t| t.elapsed() > every) {
                self.asking = true;
                self.polled = Some(Instant::now());
                let after = self.events.last().map_or(0, |l| l.seq);
                self.ask("agents.events", json!({"id": id, "after": after}));
            }
        }
    }

    fn select(&mut self, id: String) {
        self.open = Some(id);
        self.session = None;
        self.events.clear();
        self.pending.clear();
        self.polled = None;
        self.asking = false;
        self.draft.clear();
        self.error = None;
    }

    fn send(&mut self, text: String, allow_edits: bool) {
        let Some(id) = self.open.clone() else { return };
        let mut body = json!({"id": id, "prompt": text});
        if allow_edits {
            body["mode"] = json!(Mode::Edit);
        }
        if let Some(s) = &mut self.session {
            s.status = Status::Working;
        }
        self.error = None;
        self.ask("agents.send", body);
    }
}

fn status_colour(s: Status) -> Color32 {
    match s {
        Status::Working => AMBER,
        Status::Idle => GREEN,
        Status::Failed => RED,
        Status::Stopped => FAINT,
    }
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Working => "Working",
        Status::Idle => "Done",
        Status::Failed => "Failed",
        Status::Stopped => "Stopped",
    }
}

fn dot(ui: &mut egui::Ui, colour: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 16.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, colour);
}

fn folder_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).find(|s| !s.is_empty()).unwrap_or(path)
}

fn panel_frame() -> Frame {
    Frame::default()
        .fill(PANEL)
        .stroke(Stroke::new(1.0_f32, LINE))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::symmetric(14, 10))
}

/// The Agents card.
pub fn agents_card(ui: &mut egui::Ui, p: &mut AgentsPanel) {
    p.poll();
    ui.ctx().request_repaint_after(Duration::from_millis(600));
    ui.label(egui::RichText::new("Agents").size(16.0).strong());
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new("Claude Code and Codex on this PC. Your phone can start and follow these too.")
            .color(DIM)
            .size(12.5),
    );
    ui.add_space(8.0);
    if p.open.is_some() {
        session_view(ui, p);
    } else {
        list_view(ui, p);
    }
    if let Some(e) = &p.error {
        ui.add_space(4.0);
        ui.label(egui::RichText::new(e.as_str()).color(RED).size(12.0));
    }
}

fn list_view(ui: &mut egui::Ui, p: &mut AgentsPanel) {
    let mut chosen = None;
    panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        if p.sessions.is_empty() {
            ui.label(egui::RichText::new("No sessions yet.").color(DIM).size(12.5));
        }
        for s in p.sessions.iter().take(8) {
            let r = ui
                .horizontal(|ui| {
                    dot(ui, status_colour(s.status));
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(&s.title).size(13.5).strong());
                        ui.label(
                            egui::RichText::new(format!(
                                "{} \u{b7} {} \u{b7} {}",
                                s.agent.label(),
                                status_word(s.status),
                                folder_name(&s.cwd)
                            ))
                            .color(DIM)
                            .size(12.0),
                        );
                    });
                })
                .response
                .interact(egui::Sense::click());
            if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                chosen = Some(s.id.clone());
            }
            ui.add_space(4.0);
        }
    });
    if let Some(id) = chosen {
        p.select(id);
    }
    ui.add_space(6.0);
    if !p.form {
        if ui.add_enabled(!p.agents.is_empty(), egui::Button::new("New session")).clicked() {
            p.form = true;
        }
        if p.agents.is_empty() {
            ui.label(egui::RichText::new("No agent found on this PC (Talkee drives claude and codex).").color(FAINT).size(12.0));
        }
        return;
    }
    panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            for a in &p.agents {
                ui.radio_value(&mut p.agent, a.id, a.name.as_str());
            }
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut p.folder).hint_text("Folder to work in").desired_width(ui.available_width() - 90.0));
            if ui.add_enabled(p.picking.is_none(), egui::Button::new("Choose...")).clicked() {
                let slot = Arc::new(Mutex::new(None));
                p.picking = Some(Arc::clone(&slot));
                let ctx = ui.ctx().clone();
                thread::spawn(move || {
                    let chosen = crate::folder_pick::pick_folder("Choose the folder the agent works in");
                    if let Ok(mut s) = slot.lock() {
                        *s = Some(chosen);
                    }
                    ctx.request_repaint();
                });
            }
        });
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::multiline(&mut p.prompt)
                .hint_text("What should it do?")
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        );
        ui.horizontal(|ui| {
            ui.radio_value(&mut p.mode, Mode::ReadOnly, "Read only");
            ui.radio_value(&mut p.mode, Mode::Ask, "Ask me first");
            ui.radio_value(&mut p.mode, Mode::Edit, "Can edit files");
        });
        let hint = match p.mode {
            Mode::ReadOnly => "It can read and look, nothing more.",
            Mode::Ask => "It asks you here (or on your phone) before it edits or runs anything. Claude Code only.",
            Mode::Edit => "It edits files in that folder without asking.",
        };
        ui.label(egui::RichText::new(hint).color(FAINT).size(11.5));
        ui.horizontal(|ui| {
            let ready = !p.folder.trim().is_empty() && !p.prompt.trim().is_empty();
            if ui.add_enabled(ready, egui::Button::new("Start")).clicked() {
                let mode = p.mode;
                p.error = None;
                p.ask(
                    "agents.start",
                    json!({"agent": p.agent, "cwd": p.folder.trim(), "prompt": p.prompt.trim(), "mode": mode}),
                );
            }
            if ui.button("Cancel").clicked() {
                p.form = false;
            }
        });
    });
}

fn session_view(ui: &mut egui::Ui, p: &mut AgentsPanel) {
    if ui.add(egui::Label::new(egui::RichText::new("\u{2190} All sessions").color(DIM)).sense(egui::Sense::click())).clicked() {
        p.open = None;
        p.listed = None;
        return;
    }
    ui.add_space(4.0);
    let (working, read_only) = match &p.session {
        Some(s) => {
            ui.label(egui::RichText::new(&s.title).size(14.0).strong());
            ui.horizontal(|ui| {
                dot(ui, status_colour(s.status));
                ui.label(
                    egui::RichText::new(format!(
                        "{} \u{b7} {} \u{b7} {} \u{b7} {}",
                        s.agent.label(),
                        status_word(s.status),
                        match s.mode {
                            Mode::Edit => "can edit",
                            Mode::Ask => "asks first",
                            Mode::ReadOnly => "read only",
                        },
                        s.cwd
                    ))
                    .color(DIM)
                    .size(12.0),
                );
            });
            (s.status == Status::Working, s.mode == Mode::ReadOnly)
        }
        None => (true, false),
    };
    ui.add_space(6.0);
    let mut allow = false;
    panel_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical().max_height(420.0).stick_to_bottom(true).show(ui, |ui| {
            ui.set_width(ui.available_width());
            for l in &p.events {
                allow |= event_row(ui, &l.event, &p.events, read_only && !working);
            }
            if working {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new("Working...").color(DIM).size(12.0));
                });
            }
        });
    });
    if allow {
        p.send("Go ahead, you may edit files now.".into(), true);
    }
    let mut answered = None;
    for q in &p.pending {
        ui.add_space(6.0);
        Frame::default()
            .stroke(Stroke::new(1.0_f32, AMBER.gamma_multiply(0.7)))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(egui::RichText::new("It wants to:").color(DIM).size(12.0));
                ui.label(egui::RichText::new(format!("{} {}", q.tool, q.detail)).monospace().size(12.5));
                ui.horizontal(|ui| {
                    if ui.button("Allow").clicked() {
                        answered = Some((q.rid.clone(), true));
                    }
                    if ui.button("Deny").clicked() {
                        answered = Some((q.rid.clone(), false));
                    }
                });
            });
    }
    if let (Some((rid, allow)), Some(id)) = (answered, p.open.clone()) {
        p.pending.retain(|q| q.rid != rid);
        p.ask("agents.approve", json!({"id": id, "rid": rid, "allow": allow}));
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let edit = ui.add_enabled(
            !working,
            egui::TextEdit::multiline(&mut p.draft)
                .hint_text(if working { "Working..." } else { "Message (Ctrl+Enter to send)" })
                .desired_rows(2)
                .desired_width(ui.available_width() - 140.0),
        );
        if ui
            .add_enabled(!working && p.attaching.is_none(), egui::Button::new("Attach..."))
            .on_hover_text("Name a file on this PC in the message, so the agent can open it")
            .clicked()
        {
            let slot = Arc::new(Mutex::new(None));
            p.attaching = Some(Arc::clone(&slot));
            let ctx = ui.ctx().clone();
            thread::spawn(move || {
                let chosen = crate::folder_pick::pick_file("Attach a file for the agent");
                if let Ok(mut s) = slot.lock() {
                    *s = Some(chosen);
                }
                ctx.request_repaint();
            });
        }
        let ctrl_enter = edit.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.ctrl);
        if working {
            if ui.button("Stop").clicked() {
                if let Some(id) = p.open.clone() {
                    p.ask("agents.stop", json!({"id": id}));
                }
            }
        } else if (ui.add_enabled(!p.draft.trim().is_empty(), egui::Button::new("Send")).clicked() || ctrl_enter)
            && !p.draft.trim().is_empty()
        {
            let text = std::mem::take(&mut p.draft);
            p.send(text.trim().to_owned(), false);
        }
    });
}

/// The message with a line naming an attached file added at the end.
fn attach_line(draft: &str, path: &str) -> String {
    let before = draft.trim_end();
    if before.is_empty() {
        format!("Attached file: {path}")
    } else {
        format!("{before}\nAttached file: {path}")
    }
}

/// Draws one event. Answers true when its "let it edit" button was pressed.
fn event_row(ui: &mut egui::Ui, e: &Event, all: &[Logged], can_allow: bool) -> bool {
    match e {
        Event::User { text, from } => {
            ui.add_space(8.0);
            Frame::default()
                .fill(Color32::from_rgb(0x1F, 0x29, 0x37))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(format!("You ({from})")).color(DIM).size(11.0));
                    ui.label(text);
                });
            ui.add_space(4.0);
        }
        Event::Text { text } => {
            crate::markdown::show(ui, text, crate::window::TEXT);
            ui.add_space(4.0);
        }
        Event::Tool { id, name, detail } => {
            let done = all.iter().find_map(|l| match &l.event {
                Event::ToolDone { id: d, ok, output } if d == id => Some((*ok, output.as_str())),
                _ => None,
            });
            let (mark, colour) = match done {
                None => ("\u{2026}", DIM),
                Some((true, _)) => ("\u{2713}", FAINT),
                Some((false, _)) => ("\u{2715}", RED),
            };
            let line = egui::RichText::new(format!("{mark} {name} {detail}")).monospace().size(11.5).color(colour);
            match done {
                Some((_, out)) if !out.is_empty() => {
                    egui::CollapsingHeader::new(line).id_salt(id).default_open(false).show(ui, |ui| {
                        ui.add(egui::Label::new(egui::RichText::new(out).monospace().size(11.0).color(DIM)).wrap());
                    });
                }
                _ => {
                    ui.label(line);
                }
            }
        }
        Event::ToolDone { .. } => {}
        Event::Denied { what } => {
            let mut pressed = false;
            Frame::default()
                .stroke(Stroke::new(1.0_f32, RED.gamma_multiply(0.5)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(format!("Not allowed while it can only read: {what}")).size(12.5));
                    if can_allow && ui.button("Let it edit and try again").clicked() {
                        pressed = true;
                    }
                });
            return pressed;
        }
        Event::Note { text } => {
            ui.label(egui::RichText::new(text).italics().color(DIM).size(12.0));
        }
        Event::Done { .. } => {
            ui.label(egui::RichText::new("Done").color(FAINT).size(11.5));
        }
        Event::Failed { message } => {
            ui.label(egui::RichText::new(format!("Failed: {message}")).color(RED).size(12.5));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attached_file_is_named_on_its_own_line() {
        assert_eq!(attach_line("", "C:\\a.txt"), "Attached file: C:\\a.txt");
        assert_eq!(attach_line("Read this  \n", "C:\\a.txt"), "Read this\nAttached file: C:\\a.txt");
    }

    #[test]
    fn a_folder_is_named_by_its_last_part() {
        assert_eq!(folder_name(r"E:\Desktop\Talkee"), "Talkee");
        assert_eq!(folder_name("/home/x/site/"), "site");
    }

    #[test]
    fn the_window_reaches_the_agent_host_with_its_token_only() {
        // Only refusals here: a real answer would open the agent host in this PC's own config folder.
        let controls = talkee_core::live::LiveControls::new(true, true, true);
        let wizard = crate::wizard::Wizard::start_on(0, controls).unwrap();
        let bad = call(wizard.port(), "wrong", "agents.sessions", json!({}));
        assert_eq!(bad.unwrap_err(), "bad token");
        let not_agents = call(wizard.port(), wizard.token(), "files.offer", json!({}));
        assert_eq!(not_agents.unwrap_err(), "not an agents operation");
    }
}
