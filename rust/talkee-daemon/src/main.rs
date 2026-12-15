//! `talkeed`: headless Talkee for a Linux server (or any machine without a screen).
//!
//! * `talkeed pair`     print a one-time pairing link (and a QR code) for another device to use
//! * `talkeed run`      answer paired devices on TCP 47810 (what the systemd service runs)
//! * `talkeed peers`    list paired devices
//! * `talkeed forget`   unpair a device; its key stops working at once
//! * `talkeed rename`   change the name other devices see
//! * `talkeed service`  install and start the systemd user service
//! * `talkeed send`     send a file to a paired device
//! * `talkeed inbox`    list files other devices sent here (they land in `~/Talkee/inbox`)
//!
//! State lives in `~/.config/talkee` (`device.json`, and `mesh.dat` with mode 0600: it holds keys).
#![forbid(unsafe_code)]

use std::net::{TcpListener, UdpSocket};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use talkee_mesh::node::{self, Handler, Node};
use talkee_mesh::files::{self, Inbox};
use talkee_mesh::clip::Clipboard;
use talkee_mesh::{Capability, Device, Kind, Peer, Peers, MESH_PORT};
use talkee_store::Store;

#[derive(Parser)]
#[command(name = "talkeed", version, about = "Headless Talkee for servers")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the approval tool to Claude Code (started by talkeed itself).
    #[command(hide = true)]
    ApprovalMcp { dir: std::path::PathBuf },
    /// Answer paired devices.
    Run {
        #[arg(long, default_value_t = MESH_PORT)]
        port: u16,
    },
    /// Print a one-time pairing link, valid for 15 minutes.
    Pair {
        /// The address other devices reach this one on (default: this machine's LAN address).
        #[arg(long)]
        host: Option<String>,
        #[arg(long, default_value_t = MESH_PORT)]
        port: u16,
        /// Skip the QR code.
        #[arg(long)]
        no_qr: bool,
    },
    /// List paired devices.
    Peers,
    /// Unpair a device (by name or id).
    Forget { who: String },
    /// Change the name other devices see.
    Rename { name: String },
    /// Install and start the systemd user service.
    Service,
    /// Send a file to a paired device (by name or id).
    Send {
        file: std::path::PathBuf,
        who: String,
    },
    /// List the files other devices sent here, newest first.
    Inbox {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Shared clipboard. With no device: print the last text another device sent here. With a
    /// device: send TEXT there (or, with no TEXT, what comes in on stdin).
    Clip {
        who: Option<String>,
        text: Option<String>,
    },
    /// Share a folder with your other devices (they can list it and take files from it).
    Share {
        folder: std::path::PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// Stop sharing a folder.
    Unshare { name: String },
    /// List what a device shares: its shared folders, or one folder inside them.
    Ls { who: String, path: Option<String> },
    /// Take a file from a device's shared folders, into ~/Talkee/inbox (or --to). Resumes.
    Get {
        who: String,
        path: String,
        #[arg(long)]
        to: Option<std::path::PathBuf>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Command::ApprovalMcp { dir } = &cli.command {
        return talkee_agents::approvals::serve(dir);
    }
    let store = Store::open()?;
    // It offers agents only when one is installed here (`claude`, `codex`).
    let mut caps = vec![Capability::Files];
    if !talkee_agents::detect().is_empty() {
        caps.push(Capability::Agents);
    }
    let device = Device::load_or_create(&store, Kind::Server, &caps)?;
    match cli.command {
        Command::ApprovalMcp { .. } => unreachable!("answered above"),
        Command::Run { port } => run(store, device, port),
        Command::Pair { host, port, no_qr } => pair(store, device, host, port, no_qr),
        Command::Peers => peers(&store),
        Command::Forget { who } => forget(&store, &who),
        Command::Rename { name } => rename(&store, device, &name),
        Command::Service => service(),
        Command::Send { file, who } => send(&store, &device, &file, &who),
        Command::Inbox { limit } => inbox(&store, limit),
        Command::Clip { who, text } => clip(&store, &device, who, text),
        Command::Share { folder, name } => {
            let name = talkee_mesh::share::add(store.root(), &folder, name.as_deref())?;
            println!("Shared {} as {name}. Your other devices can now list it and take files from it.", folder.display());
            Ok(())
        }
        Command::Unshare { name } => {
            if talkee_mesh::share::remove(store.root(), &name)? {
                println!("{name} is no longer shared.");
            } else {
                println!("Nothing is shared as {name}.");
            }
            Ok(())
        }
        Command::Ls { who, path } => ls(&store, &who, path.as_deref().unwrap_or("")),
        Command::Get { who, path, to } => get(&store, &who, &path, to),
    }
}

fn run(store: Store, device: Device, port: u16) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .with_context(|| format!("listening on port {port}"))?;
    println!(
        "talkeed {}: {} ({}) listening on {port}",
        env!("CARGO_PKG_VERSION"),
        device.name,
        &device.id[..8]
    );
    // Let paired devices find this one again after its address changes. Best effort: a machine
    // with no LAN address, or no multicast, still serves on the saved address.
    let _advert = match talkee_discovery::mesh::advertise_mesh(
        &device.id,
        &device.name,
        "server",
        talkee_mesh::MESH_VERSION,
        port,
    ) {
        Ok(a) => {
            println!("advertising {}", a.fullname());
            Some(a)
        }
        Err(e) => {
            eprintln!("mDNS advertising is off: {e:#}");
            None
        }
    };
    let mut device = device;
    // Every way to reach this machine (LAN, Tailscale), handed to the devices it is introduced to.
    device.addrs = talkee_discovery::mesh::local_dial_addrs(port);
    let mut node = Node::new(store, device)?;
    node.resolver = Some(Box::new(talkee_discovery::mesh::resolve_mesh_peer));
    let node = Arc::new(node);
    // Introductions and addresses travel at every sync, so devices stay joined up by themselves.
    node::spawn_sync(node.clone(), std::time::Duration::from_secs(60));
    let inbox = Inbox::new(inbox_dir()?, node.store.root())
        .on_received(|r| println!("received {} ({} bytes) from {}", r.name, r.size, r.from));
    let clip_file = node.store.root().join(CLIP_FILE);
    let clip = Clipboard::new(node.store.root()).on_put(move |c| {
        println!("clipboard text ({} bytes) from {}", c.text.len(), c.from);
        if let Err(e) = std::fs::write(&clip_file, &c.text) {
            eprintln!("could not keep the clipboard text: {e}");
        }
    });
    let shared = talkee_mesh::share::Shared::new(node.store.root(), &inbox_dir()?);
    let agents = talkee_agents::Host::new(node.store.root());
    if let Ok(me) = std::env::current_exe() {
        agents.set_approval_server(me, vec!["approval-mcp".into()]);
    }
    node::serve(node, listener, Arc::new(Server { inbox, clip, shared, agents }))
}

/// Where files from other devices land: `~/Talkee/inbox`.
fn inbox_dir() -> Result<std::path::PathBuf> {
    let home = std::env::var("HOME").context("no HOME")?;
    Ok(std::path::Path::new(&home).join("Talkee").join("inbox"))
}

/// Operations a server adds.
struct Server {
    inbox: Inbox,
    clip: Clipboard,
    shared: talkee_mesh::share::Shared,
    agents: std::sync::Arc<talkee_agents::Host>,
}

/// The last text another device put on this server's clipboard, in the config folder.
const CLIP_FILE: &str = "clipboard.txt";

impl Handler for Server {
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
            "system.status" => Some(status()),
            _ => None,
        })
    }
}

fn send(store: &Store, me: &Device, file: &std::path::Path, who: &str) -> Result<()> {
    let mut resolve = |id: &str, t: std::time::Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
    let started = std::time::Instant::now();
    let mut last = 0;
    let sent = files::send_to_peer(store, &me.name, who, file, &mut resolve, &mut |p| {
        let pct = (p.done * 100).checked_div(p.size).unwrap_or(100);
        if pct >= last + 10 || pct == 100 {
            last = pct;
            eprint!("\r{pct:>3}%  {} of {} MB", p.done >> 20, p.size >> 20);
        }
        true
    })?;
    eprintln!();
    if sent.queued {
        println!("{who} is a phone: the file waits here until Talkee on it collects it (when it is open).");
        return Ok(());
    }
    println!("Sent. Saved on {who} as {} ({:.1} s).", sent.path, started.elapsed().as_secs_f32());
    Ok(())
}

fn clip(store: &Store, me: &Device, who: Option<String>, text: Option<String>) -> Result<()> {
    let Some(who) = who else {
        match std::fs::read_to_string(store.root().join(CLIP_FILE)) {
            Ok(t) => print!("{t}"),
            Err(_) => eprintln!("No device has sent text here yet."),
        }
        return Ok(());
    };
    let text = match text {
        Some(t) => t,
        None => {
            let mut t = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut t)?;
            t
        }
    };
    let mut resolve = |id: &str, t: std::time::Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
    if talkee_mesh::clip::send_to_peer(store, &me.name, &who, &text, &mut resolve)? {
        println!("{who} is a phone: the text waits here until Talkee on it collects it (when it is open).");
    } else {
        println!("Copied to {who}'s clipboard.");
    }
    Ok(())
}

fn ls(store: &Store, who: &str, path: &str) -> Result<()> {
    let mut resolve = |id: &str, t: std::time::Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
    let (_, mut caller) = node::connect_caller(store, who, &mut resolve)?;
    let list = talkee_mesh::share::list(caller.as_mut(), path)?;
    if list.is_empty() {
        println!("(empty)");
    }
    for e in list {
        if e.dir {
            println!("{}/", e.name);
        } else {
            println!("{:<48} {:>10}", e.name, human(e.size));
        }
    }
    Ok(())
}

fn get(store: &Store, who: &str, path: &str, to: Option<std::path::PathBuf>) -> Result<()> {
    let mut resolve = |id: &str, t: std::time::Duration| talkee_discovery::mesh::resolve_mesh_peer(id, t);
    let (_, mut caller) = node::connect_caller(store, who, &mut resolve)?;
    let dest = match to {
        Some(d) => d,
        None => inbox_dir()?,
    };
    let mut last = u64::MAX;
    let saved = talkee_mesh::share::get(caller.as_mut(), path, &dest, &mut |done, size| {
        let pct = (done * 100).checked_div(size).unwrap_or(100);
        if pct != last {
            last = pct;
            eprint!("\r{pct:>3}%  {} of {}", human(done), human(size));
        }
        true
    })?;
    eprintln!();
    println!("Saved as {}", saved.display());
    Ok(())
}

fn inbox(store: &Store, limit: usize) -> Result<()> {
    let list = files::recent(store.root(), limit);
    if list.is_empty() {
        println!("Nothing received yet. Files land in {}.", inbox_dir()?.display());
    }
    for r in list {
        println!("{:<40} {:>10}  from {:<20} {}", r.name, human(r.size), r.from, ago(r.at));
    }
    Ok(())
}

fn human(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1048575 => format!("{:.0} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1048576.0),
    }
}

/// Load, memory and uptime, read from /proc. Fields are absent where the platform has no /proc.
fn status() -> Value {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let load: Vec<f64> = read("/proc/loadavg")
        .split_whitespace()
        .take(3)
        .filter_map(|v| v.parse().ok())
        .collect();
    let uptime = read("/proc/uptime")
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .map(|v| v as u64);
    let mem = read("/proc/meminfo");
    let kib = |key: &str| {
        mem.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    };
    json!({
        "load": load,
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        "uptime_secs": uptime,
        "mem_total_mib": kib("MemTotal:").map(|k| k / 1024),
        "mem_available_mib": kib("MemAvailable:").map(|k| k / 1024),
        "os": std::env::consts::OS,
    })
}

fn pair(store: Store, device: Device, host: Option<String>, port: u16, no_qr: bool) -> Result<()> {
    let host = match host {
        Some(h) => h,
        None => lan_address().context("could not work out this machine's address; pass --host")?,
    };
    let node = Node::new(store, device)?;
    let link = node.invite_link(&host, port)?;
    if !no_qr {
        let code = qrcode::QrCode::new(link.as_bytes())?;
        let art = code
            .render::<qrcode::render::unicode::Dense1x2>()
            .quiet_zone(true)
            .build();
        println!("{art}");
    }
    println!("On your PC, run:\n\n  talkee mesh join \"{link}\"\n");
    println!("The link works once, for 15 minutes. Anyone who sees it in that time can pair.");
    println!("`talkeed run` (or the service) must be running for the other device to connect.");
    Ok(())
}

/// The address this machine uses to reach the network: the source address of a route outwards.
/// Nothing is sent; connecting a UDP socket only picks the route.
fn lan_address() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:9").ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

fn peers(store: &Store) -> Result<()> {
    let peers = Peers::load(store)?;
    if peers.peers.is_empty() {
        println!("No paired devices. Run `talkeed pair`.");
    }
    for p in &peers.peers {
        println!("{:<24} {:<7} {}  last seen {}", p.name, format!("{:?}", p.kind).to_lowercase(), &p.id[..8], ago(p.last_seen));
    }
    let pending = peers.pending_invites();
    if pending > 0 {
        println!("{pending} unused invite(s) pending.");
    }
    Ok(())
}

fn ago(t: u64) -> String {
    let d = talkee_mesh::peers::now().saturating_sub(t);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86399 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86400),
    }
}

fn forget(store: &Store, who: &str) -> Result<()> {
    let mut peers = Peers::load(store)?;
    let Some(peer) = peers.get(who).cloned() else { bail!("no paired device called {who}") };
    peers.forget(&peer.id);
    peers.save(store)?;
    println!("Forgot {}. Its key no longer works here.", peer.name);
    Ok(())
}

fn rename(store: &Store, mut device: Device, name: &str) -> Result<()> {
    let name = talkee_mesh::identity::clean_name(name);
    if name.is_empty() {
        bail!("that name is empty once cleaned");
    }
    device.name = name;
    device.save(store)?;
    println!("Renamed to {}. Restart the service for peers to see it.", device.name);
    Ok(())
}

fn service() -> Result<()> {
    let exe = std::env::current_exe()?;
    let home = std::env::var("HOME").context("no HOME")?;
    let dir = std::path::Path::new(&home).join(".config/systemd/user");
    std::fs::create_dir_all(&dir)?;
    let unit = format!(
        "[Unit]\nDescription=Talkee headless node\nAfter=network-online.target\n\n\
         [Service]\nExecStart={} run\nRestart=on-failure\nRestartSec=3\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display()
    );
    std::fs::write(dir.join("talkeed.service"), unit)?;
    for args in [&["daemon-reload"][..], &["enable", "--now", "talkeed.service"], &["restart", "talkeed.service"]] {
        let ok = std::process::Command::new("systemctl").arg("--user").args(args).status()?.success();
        if !ok {
            bail!("systemctl --user {} failed", args.join(" "));
        }
    }
    println!("talkeed is running as a user service. Logs: journalctl --user -u talkeed -f");
    Ok(())
}
