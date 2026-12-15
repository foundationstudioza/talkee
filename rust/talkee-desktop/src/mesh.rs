//! The PC's part in the device mesh.
//!
//! Two halves, in two processes:
//!
//! * the app (tray) process listens on TCP 47810 ([`start`]) so paired servers can call this PC;
//! * the window process only edits the pairing files ([`Devices`]): it pairs with a link, forgets a
//!   device, and makes an invite. The listener re-reads `mesh.dat` on every connection, so a change
//!   made in the window is seen straight away.
//!
//! The firewall rule `firewall` installs is per program with no port, so it covers 47810 as it
//! covers the audio ports. No key or link is ever logged or put in an error message here.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use talkee_mesh::clip::{self, Clipboard};
use talkee_mesh::share::Shared;
use talkee_mesh::files::{self, Inbox, Progress, Received, Sent};
use talkee_mesh::node::{self, Handler, Node};
use talkee_mesh::{Capability, Device, Kind, Peer, Peers, MESH_PORT};
use talkee_store::Store;

/// What this PC can do for other devices.
const CAPS: &[Capability] =
    &[Capability::Mic, Capability::Dictate, Capability::TypeAtCursor, Capability::Files, Capability::Agents];

/// This PC's identity, made on first use.
pub fn this_device(store: &Store) -> Result<Device> {
    let mut device = Device::load_or_create(store, Kind::Pc, CAPS)?;
    // Every way to reach this PC (LAN, Tailscale), so peers it is introduced to can dial it.
    device.addrs = talkee_discovery::mesh::local_dial_addrs(MESH_PORT);
    Ok(device)
}

/// Answers the operations this PC adds to the built-in ones.
pub struct PcHandler {
    dir: PathBuf,
    inbox: Inbox,
    clip: Clipboard,
    shared: Shared,
    /// Coding agents on this PC, for any paired device (`agents.*`).
    agents: Arc<talkee_agents::Host>,
}

/// The one agent host for a config folder in this process, shared by the mesh (other devices) and
/// the window (`/agents` on the local server): two hosts on one folder would each think the other's
/// running turns were left over from a closed Talkee.
pub fn agents_host_in(dir: &std::path::Path) -> Arc<talkee_agents::Host> {
    static HOSTS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Arc<talkee_agents::Host>>>> = std::sync::OnceLock::new();
    let mut hosts = HOSTS.get_or_init(Mutex::default).lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(hosts.entry(dir.to_path_buf()).or_insert_with(|| {
        let host = talkee_agents::Host::new(dir);
        host.set_on_turn_end(crate::notify::turn_finished);
        if let Ok(me) = std::env::current_exe() {
            host.set_approval_server(me, vec!["--approval-mcp".into()]);
        }
        host
    }))
}

/// This PC's agent host, in its usual config folder.
pub fn agents_host() -> Result<Arc<talkee_agents::Host>> {
    Ok(agents_host_in(Store::open()?.root()))
}

/// Where files from other devices land: `Downloads\Talkee`.
pub fn inbox_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join("Downloads").join("Talkee")
}

impl PcHandler {
    /// `dir` is Talkee's config folder (settings, the list of received files).
    pub fn new(dir: PathBuf) -> Self {
        Self::with_inbox(dir, inbox_dir())
    }

    pub fn with_inbox(dir: PathBuf, files_to: PathBuf) -> Self {
        let shared = Shared::new(&dir, &files_to);
        let inbox = Inbox::new(files_to, &dir).on_received(|r| {
            println!("mesh: received a file ({} bytes) from {}", r.size, r.from);
            crate::notify::file_received(&r.name, &r.from, r.size, std::path::Path::new(&r.path));
        });
        let clip = Clipboard::new(&dir).on_put(|c| {
            println!("mesh: clipboard text ({} bytes) from {}", c.text.len(), c.from);
            #[cfg(windows)]
            if crate::typing::set_clipboard(&c.text) {
                crate::notify::clipboard_received(&c.from, &c.text);
            }
        });
        let agents = agents_host_in(&dir);
        Self { dir, inbox, clip, shared, agents }
    }

    /// `dictation.status`: is dictation on, is cleanup on, and the minutes used today.
    fn dictation_status(&self) -> Value {
        let config = crate::dictation::current_config(&self.dir);
        let mut body = json!({"enabled": config.enabled, "cleanup": config.cleanup});
        if let Some((used, limit)) = config.usage {
            body["minutes_used"] = json!(used.div_ceil(60).min(limit / 60));
            body["minutes_limit"] = json!(limit / 60);
        }
        body
    }
}

impl Handler for PcHandler {
    fn handle(&self, peer: &Peer, op: &str, body: &Value) -> Result<Option<Value>> {
        if op.starts_with("files.") {
            return self.inbox.handle(peer, op, body);
        }
        if op.starts_with("clip.") {
            return self.clip.handle(peer, op, body);
        }
        if op.starts_with("share.") {
            return self.shared.handle(peer, op, body);
        }
        if op.starts_with("agents.") {
            return self.agents.handle(peer, op, body);
        }
        Ok(match op {
            "dictation.status" => Some(self.dictation_status()),
            _ => None,
        })
    }
}

/// Starts listening for paired devices on a background thread. Returns a line for the log. A busy
/// port or a missing data directory is reported, never fatal.
pub fn start() -> String {
    let store = match Store::open() {
        Ok(s) => s,
        Err(e) => return format!("mesh: off, no place to keep pairings ({e:#})"),
    };
    let device = match this_device(&store) {
        Ok(d) => d,
        Err(e) => return format!("mesh: off, no device identity ({e:#})"),
    };
    let listener = match TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, MESH_PORT))) {
        Ok(l) => l,
        Err(e) => {
            return format!("mesh: port {MESH_PORT} is in use or blocked ({e}); devices cannot call this PC")
        }
    };
    let dir = store.root().to_path_buf();
    let mut node = match Node::new(store, device) {
        Ok(n) => n,
        Err(e) => return format!("mesh: off, pairings unreadable ({e:#})"),
    };
    node.resolver = Some(Box::new(talkee_discovery::mesh::resolve_mesh_peer));
    let node = Arc::new(node);
    // Introductions and addresses travel at every sync, so devices stay joined up by themselves.
    node::spawn_sync(node.clone(), std::time::Duration::from_secs(60));
    let spawned = std::thread::Builder::new().name("talkee-mesh".into()).spawn(move || {
        let _ = node::serve(node, listener, Arc::new(PcHandler::new(dir)));
    });
    match spawned {
        Ok(_) => format!("mesh: listening on port {MESH_PORT} for paired devices"),
        Err(e) => format!("mesh: could not start ({e})"),
    }
}

/// One paired device, as the window lists it. No key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRow {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub last_seen: u64,
    pub addr: String,
}

impl PeerRow {
    fn from(p: &Peer) -> Self {
        Self {
            id: p.id.clone(),
            name: p.name.clone(),
            kind: match p.kind {
                Kind::Pc => "PC",
                Kind::Phone => "Phone",
                Kind::Server => "Server",
            },
            last_seen: p.last_seen,
            addr: p.addr.clone().unwrap_or_default(),
        }
    }
}

/// The window's view of the pairing files.
#[derive(Clone)]
pub struct Devices {
    store: Store,
}

impl Devices {
    pub fn open() -> Result<Self> {
        Store::open()
            .map(|store| Self { store })
            .map_err(|_| anyhow!("Talkee has nowhere to keep its settings on this PC"))
    }

    pub fn list(&self) -> Vec<PeerRow> {
        Peers::load(&self.store)
            .map(|p| p.peers.iter().map(PeerRow::from).collect())
            .unwrap_or_default()
    }

    pub fn forget(&self, id: &str) -> Result<()> {
        let mut peers =
            Peers::load(&self.store).map_err(|_| anyhow!("The list of devices could not be read."))?;
        peers.forget(id);
        peers.save(&self.store).map_err(|_| anyhow!("The change could not be saved."))
    }

    /// An invite link for another device to join this PC, naming this PC's LAN address.
    pub fn invite(&self) -> Result<String> {
        let host = talkee_core::local_ipv4_addresses()
            .into_iter()
            .find_map(|ip| match ip {
                IpAddr::V4(v4) => Some(v4.to_string()),
                IpAddr::V6(_) => None,
            })
            .ok_or_else(|| anyhow!("This PC has no network address another device could reach."))?;
        let me = this_device(&self.store).map_err(|_| anyhow!("This PC's device identity could not be read."))?;
        let node = Node::new(self.store.clone(), me)
            .map_err(|_| anyhow!("The list of devices could not be read."))?;
        node.invite_link(&host, MESH_PORT)
            .map_err(|_| anyhow!("Could not make an invite."))
    }

    /// Files other devices sent this PC, newest first.
    pub fn received(&self, limit: usize) -> Vec<Received> {
        files::recent(self.store.root(), limit)
    }

    /// Sends a file to a paired device, directly or through another one. Blocks: call from a thread.
    /// `progress` returning `false` cancels.
    pub fn send(&self, id: &str, path: &std::path::Path, progress: &mut dyn FnMut(Progress) -> bool) -> Result<Sent> {
        let me = this_device(&self.store).map_err(|_| anyhow!("This PC's device identity could not be read."))?;
        let mut resolve = |id: &str, t: std::time::Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
        files::send_to_peer(&self.store, &me.name, id, path, &mut resolve, progress)
            .map_err(|e| anyhow!(plain_send_error(&format!("{e:#}"))))
    }

    /// Sends this PC's clipboard text to the device `id`. Answers what happened, in words.
    #[cfg(windows)]
    pub fn send_clipboard(&self, id: &str) -> Result<String> {
        let text = crate::typing::get_clipboard().filter(|t| !t.is_empty()).ok_or_else(|| {
            anyhow!("There is no text on the clipboard. Copy some text first.")
        })?;
        let me = this_device(&self.store).map_err(|_| anyhow!("This PC's device identity could not be read."))?;
        let name = Peers::load(&self.store).ok().and_then(|p| p.get(id).map(|p| p.name.clone())).unwrap_or_default();
        let mut resolve = |id: &str, t: std::time::Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
        let kept = clip::send_to_peer(&self.store, &me.name, id, &text, &mut resolve)
            .map_err(|e| anyhow!(plain_send_error(&format!("{e:#}"))))?;
        Ok(if kept {
            format!("Ready for {name}. It gets it when Talkee is open there.")
        } else {
            format!("Copied to {name}'s clipboard.")
        })
    }

    /// The folders this PC shares with its other devices (the Talkee inbox is always shared too).
    pub fn shares(&self) -> Vec<talkee_mesh::share::Share> {
        talkee_mesh::share::list_shares(self.store.root())
    }

    /// Shares `folder`; answers the name the other devices see it under.
    pub fn share(&self, folder: &std::path::Path) -> Result<String> {
        talkee_mesh::share::add(self.store.root(), folder, None)
    }

    /// Stops sharing the folder called `name`.
    pub fn unshare(&self, name: &str) -> Result<bool> {
        talkee_mesh::share::remove(self.store.root(), name)
    }

    /// Pairs with the device that printed `link`. Blocks on the network: call from a thread.
    pub fn join(&self, link: &str) -> Result<PeerRow> {
        let me = this_device(&self.store).map_err(|_| anyhow!("This PC's device identity could not be read."))?;
        node::join(&self.store, &me, link)
            .map(|p| PeerRow::from(&p))
            .map_err(|e| anyhow!(plain_join_error(&format!("{e:#}"))))
    }
}

/// Turns a join failure into a sentence for a person. Nothing from the link is repeated.
pub fn plain_join_error(raw: &str) -> String {
    let r = raw.to_ascii_lowercase();
    if r.contains("connecting to") || r.contains("timed out") || r.contains("refused") || r.contains("resolving") {
        "Could not reach that device. Is it on, on the same network, and is its Talkee running?".into()
    } else if r.contains("already used")
        || r.contains("expired")
        || r.contains("hung up")
        || r.contains("authenticat")
        || r.contains("unknown key")
    {
        "That link has expired or was already used. Make a new one on the other device.".into()
    } else if r.contains("link") || r.contains("parse") || r.contains("talkee://") || r.contains("scheme") {
        "That is not a Talkee pairing link. It starts with talkee://pair".into()
    } else {
        "Pairing did not work. Make a new link on the other device and try again.".into()
    }
}

/// Turns a send failure into a sentence for a person.
pub fn plain_send_error(raw: &str) -> String {
    let r = raw.to_ascii_lowercase();
    if r.contains("cancelled") {
        "Cancelled.".into()
    } else if r.contains("too long to send") || r.contains("clipboard is empty") {
        let last = raw.rsplit(": ").next().unwrap_or(raw);
        let mut w = last.to_owned();
        if let Some(c) = w.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        format!("{w}.")
    } else if r.contains("cannot be reached") || r.contains("connecting to") || r.contains("no address") {
        "Could not reach that device, directly or through another one. Is it on and is Talkee running?".into()
    } else if r.contains("declined") {
        raw.rsplit("declined: ").next().map(|w| format!("The other device said no: {w}.")).unwrap_or_else(|| "The other device said no.".into())
    } else if r.contains("damaged") {
        "The file arrived damaged. Send it again.".into()
    } else if r.contains("unknown") || r.contains("not known") {
        "That device's Talkee is too old to receive files. Update it first.".into()
    } else if r.contains("reading") || r.contains("opening") || r.contains("not a file") {
        "That file could not be read on this PC.".into()
    } else {
        "Sending failed. Try again.".into()
    }
}

/// "just now", "5 min ago", "2 h ago", "3 days ago".
pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_plainly() {
        assert_eq!(ago(100, 100), "just now");
        assert_eq!(ago(1000, 700), "5 min ago");
        assert_eq!(ago(10_000, 0), "2 h ago");
        assert_eq!(ago(300_000, 0), "3 days ago");
        assert_eq!(ago(5, 10), "just now");
    }

    #[test]
    fn errors_do_not_echo_the_link() {
        let msg = plain_join_error("connecting to 10.0.0.2:47810 key=SECRET");
        assert!(!msg.contains("SECRET") && !msg.contains("10.0.0.2"));
        assert!(plain_join_error("bad link").contains("pairing link"));
    }

    #[test]
    fn the_handler_answers_dictation_status_and_nothing_else() {
        let dir = std::env::temp_dir().join("talkee-desktop-mesh-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let handler = PcHandler::new(dir);
        let body = handler.dictation_status();
        assert!(body["enabled"].is_boolean() && body["cleanup"].is_boolean());
        let peer = Peer::new(
            "a".repeat(32),
            "x".into(),
            Kind::Server,
            vec![],
            &talkee_crypto::Psk::generate().unwrap(),
            None,
        );
        assert!(handler.handle(&peer, "dictation.status", &Value::Null).unwrap().is_some());
        assert!(handler.handle(&peer, "nope", &Value::Null).unwrap().is_none());
    }

    #[test]
    fn a_bad_link_is_refused_in_plain_words() {
        let root = std::env::temp_dir().join("talkee-desktop-mesh-test-pair");
        let _ = std::fs::remove_dir_all(&root);
        let pc = Devices { store: Store::at(&root) };
        assert!(pc.list().is_empty());
        let err = pc.join("garbage").unwrap_err().to_string();
        assert!(err.contains("pairing link"), "{err}");
    }

    #[test]
    fn pairing_with_a_listening_server_and_forgetting_it() {
        let s_root = std::env::temp_dir().join("talkee-desktop-mesh-test-server");
        let c_root = std::env::temp_dir().join("talkee-desktop-mesh-test-pc");
        let _ = std::fs::remove_dir_all(&s_root);
        let _ = std::fs::remove_dir_all(&c_root);
        let s_store = Store::at(&s_root);
        let server_dev = Device::load_or_create(&s_store, Kind::Server, &[Capability::Agents]).unwrap();
        let server = Arc::new(Node::new(s_store, server_dev).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let link = server.invite_link("127.0.0.1", port).unwrap();
        {
            let server = server.clone();
            let handler: Arc<dyn Handler> = Arc::new(PcHandler::new(s_root.clone()));
            std::thread::spawn(move || node::serve(server, listener, handler));
        }
        let pc = Devices { store: Store::at(&c_root) };
        let row = pc.join(&link).unwrap();
        assert_eq!(row.kind, "Server");
        assert_eq!(pc.list().len(), 1);
        pc.forget(&row.id).unwrap();
        assert!(pc.list().is_empty());
    }
}
