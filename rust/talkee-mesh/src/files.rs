//! Sending files between paired devices.
//!
//! A file goes as a short conversation of ordinary mesh requests, so it works directly and through
//! a relaying device (`mesh.relay`) alike:
//!
//! * `files.offer` `{xfer, name, size, sha256}` → `{accept: true, offset}`: the receiver says how
//!   much of this transfer it already holds (0 for a new one), so a dropped link resumes.
//! * `files.chunk` `{xfer, offset, data}` (base64, at most [`CHUNK`] bytes) → `{offset}`, the bytes
//!   held now. A chunk at the wrong offset is not written; the answer tells the sender where to go on.
//! * `files.done` `{xfer}` → `{name, path}` once the SHA-256 matches. The file is renamed into place
//!   only then, so a half-received file never looks finished.
//! * `files.cancel` `{xfer}` → `{}`: the partial file is deleted.
//!
//! The transfer id is derived from the file's hash and name, so sending the same file again after
//! a failure picks up where it stopped. Partial files are `.<peer>-<xfer>.talkee-part` in the inbox
//! folder and are deleted after a day.
//!
//! A device that only dials (a phone) cannot be offered a file, so the sender keeps it waiting
//! instead ([`queue`], a record in `outbox/<phone id>/` pointing at the file, nothing copied), and
//! the phone collects it when it next connects:
//!
//! * `files.waiting` → `[{xfer, name, size, sha256, from}]`, only what was queued for the caller.
//! * `files.read` `{xfer, offset}` → `{data}`, at most [`CHUNK`] bytes from `offset`.
//! * `files.taken` `{xfer}` → `{}`: the phone has it (hash checked); the record is deleted.
//!
//! Queued files are dropped after a week, or when the file has changed or gone.
//!
//! The receiver ([`Inbox`]) only ever writes inside its folder: names are reduced to a plain file
//! name, and the transfer id must be hex.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::peers::{now, Peer};

/// Bytes per `files.chunk`. Base64 makes it about 700 KB on the wire, inside the 1 MiB frame even
/// when wrapped in a `mesh.relay` request.
pub const CHUNK: usize = 512 * 1024;

/// Largest file accepted unless the receiver says otherwise.
pub const DEFAULT_MAX_SIZE: u64 = 4 << 30;

/// How long an unfinished transfer is kept before its partial file is deleted.
const STALE: Duration = Duration::from_secs(24 * 3600);

/// The record of received files, one JSON object per line, in the device's config folder.
const LOG: &str = "inbox.jsonl";

/// Files waiting for dial-only devices, in the device's config folder.
const OUTBOX: &str = "outbox";

/// How long a queued file waits for its phone.
const QUEUE_DAYS: u64 = 7;

/// One received file, as the inbox lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    pub name: String,
    pub path: String,
    pub size: u64,
    /// Name of the device it came from, and its id.
    pub from: String,
    pub from_id: String,
    /// Unix seconds.
    pub at: u64,
}

struct Incoming {
    name: String,
    from: String,
    size: u64,
    sha256: String,
    part: PathBuf,
    held: u64,
}

/// Called once a file is in place.
type OnReceived = Box<dyn Fn(&Received) + Send + Sync>;

/// Receives files into a folder. Hand it the `files.*` operations from a [`crate::Handler`].
pub struct Inbox {
    dir: PathBuf,
    log: PathBuf,
    outbox: PathBuf,
    max_size: u64,
    active: Mutex<HashMap<(String, String), Incoming>>,
    on_received: Option<OnReceived>,
}

impl Inbox {
    /// Files land in `dir`; the list of what arrived is kept in `config_dir`.
    pub fn new(dir: impl Into<PathBuf>, config_dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            log: config_dir.join(LOG),
            outbox: config_dir.join(OUTBOX),
            max_size: DEFAULT_MAX_SIZE,
            active: Mutex::new(HashMap::new()),
            on_received: None,
        }
    }

    pub fn with_max_size(mut self, bytes: u64) -> Self {
        self.max_size = bytes;
        self
    }

    /// Called after each file is complete (a notification, a log line).
    pub fn on_received(mut self, f: impl Fn(&Received) + Send + Sync + 'static) -> Self {
        self.on_received = Some(Box::new(f));
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Answers a `files.*` operation. `Ok(None)` for anything else.
    pub fn handle(&self, peer: &Peer, op: &str, body: &Value) -> Result<Option<Value>> {
        Ok(Some(match op {
            "files.offer" => self.offer(peer, body)?,
            "files.chunk" => self.chunk(peer, body)?,
            "files.done" => self.done(peer, body)?,
            "files.cancel" => self.cancel(peer, body)?,
            "files.waiting" => json!(waiting(&self.outbox, collector(peer, body))),
            "files.read" => self.read(collector(peer, body), body)?,
            "files.taken" => {
                let p = self.outbox.join(collector(peer, body)).join(format!("{}.json", xfer_id(body)?));
                fs::remove_file(p).ok();
                json!({})
            }
            _ => return Ok(None),
        }))
    }

    fn offer(&self, peer: &Peer, body: &Value) -> Result<Value> {
        let xfer = xfer_id(body)?;
        let size = body["size"].as_u64().context("files.offer needs `size`")?;
        let sha256 = body["sha256"].as_str().unwrap_or_default().to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("files.offer needs the file's sha256");
        }
        let name = safe_name(body["name"].as_str().unwrap_or_default());
        // Through a relay the caller is the relaying device; the sender names itself in `from`.
        let from = match body["from"].as_str().map(crate::identity::clean_name) {
            Some(f) if !f.is_empty() && f != peer.name => format!("{f} (through {})", peer.name),
            _ => peer.name.clone(),
        };
        if size > self.max_size {
            return Ok(json!({"accept": false, "reason": format!(
                "too large ({} MB; this device takes at most {} MB)",
                size >> 20, self.max_size >> 20
            )}));
        }
        fs::create_dir_all(&self.dir).with_context(|| format!("making {}", self.dir.display()))?;
        self.clean_stale();
        let part = self.dir.join(format!(".{}-{xfer}.talkee-part", short(&peer.id)));
        let mut held = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if held > size {
            fs::remove_file(&part).ok();
            held = 0;
        }
        // Exists from the start, so an empty file has something to rename into place.
        OpenOptions::new().create(true).append(true).open(&part)?;
        crate::lock(&self.active).insert(
            (peer.id.clone(), xfer),
            Incoming { name, from, size, sha256, part, held },
        );
        Ok(json!({"accept": true, "offset": held}))
    }

    fn chunk(&self, peer: &Peer, body: &Value) -> Result<Value> {
        let xfer = xfer_id(body)?;
        let offset = body["offset"].as_u64().context("files.chunk needs `offset`")?;
        let data = B64
            .decode(body["data"].as_str().context("files.chunk needs `data`")?)
            .context("files.chunk: data is not base64")?;
        if data.len() > CHUNK {
            bail!("chunk too large");
        }
        let mut active = crate::lock(&self.active);
        let inc = active
            .get_mut(&(peer.id.clone(), xfer))
            .ok_or_else(|| anyhow!("no such transfer; offer it first"))?;
        if offset != inc.held {
            // Out of step (a retried chunk, a resumed sender): say where to continue.
            return Ok(json!({"offset": inc.held}));
        }
        if offset + data.len() as u64 > inc.size {
            bail!("more data than the offered size");
        }
        let mut f = OpenOptions::new().create(true).append(true).open(&inc.part)?;
        if f.seek(SeekFrom::End(0))? != offset {
            // The part file changed under us; start this transfer again.
            drop(f);
            fs::remove_file(&inc.part).ok();
            inc.held = 0;
            return Ok(json!({"offset": 0}));
        }
        f.write_all(&data)?;
        inc.held += data.len() as u64;
        Ok(json!({"offset": inc.held}))
    }

    fn done(&self, peer: &Peer, body: &Value) -> Result<Value> {
        let xfer = xfer_id(body)?;
        let inc = self
            .active
            .lock()
            .unwrap()
            .remove(&(peer.id.clone(), xfer))
            .ok_or_else(|| anyhow!("no such transfer"))?;
        if inc.held != inc.size {
            bail!("only {} of {} bytes arrived", inc.held, inc.size);
        }
        let got = hash_file(&inc.part)?;
        if got != inc.sha256 {
            fs::remove_file(&inc.part).ok();
            bail!("the file arrived damaged (checksum differs); send it again");
        }
        let path = free_path(&self.dir, &inc.name);
        fs::rename(&inc.part, &path).with_context(|| format!("saving {}", path.display()))?;
        let rec = Received {
            name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            size: inc.size,
            from: inc.from.clone(),
            from_id: peer.id.clone(),
            at: now(),
        };
        self.append_log(&rec);
        if let Some(f) = &self.on_received {
            f(&rec);
        }
        Ok(json!({"name": rec.name, "path": rec.path}))
    }

    fn cancel(&self, peer: &Peer, body: &Value) -> Result<Value> {
        let xfer = xfer_id(body)?;
        if let Some(inc) = crate::lock(&self.active).remove(&(peer.id.clone(), xfer.clone())) {
            fs::remove_file(&inc.part).ok();
        } else {
            fs::remove_file(self.dir.join(format!(".{}-{xfer}.talkee-part", short(&peer.id)))).ok();
        }
        Ok(json!({}))
    }

    /// One piece of a file queued for the device `to`.
    fn read(&self, to: &str, body: &Value) -> Result<Value> {
        let xfer = xfer_id(body)?;
        let offset = body["offset"].as_u64().context("files.read needs `offset`")?;
        let q = load_queued(&self.outbox.join(to).join(format!("{xfer}.json")))
            .ok_or_else(|| anyhow!("nothing like that is waiting for you"))?;
        let mut f = File::open(&q.path).context("the file is no longer there")?;
        if f.metadata()?.len() != q.size {
            bail!("the file changed after it was sent; send it again");
        }
        if offset > q.size {
            bail!("offset past the end");
        }
        f.seek(SeekFrom::Start(offset))?;
        let want = CHUNK.min((q.size - offset) as usize);
        let mut buf = vec![0u8; want];
        f.read_exact(&mut buf)?;
        Ok(json!({"data": B64.encode(&buf)}))
    }

    fn append_log(&self, rec: &Received) {
        let Ok(line) = serde_json::to_string(rec) else { return };
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.log) {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Deletes partial files nobody has touched for a day.
    fn clean_stale(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else { return };
        for e in entries.flatten() {
            let name = e.file_name();
            if !name.to_string_lossy().ends_with(".talkee-part") {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .is_some_and(|age| age > STALE);
            if old {
                fs::remove_file(e.path()).ok();
            }
        }
    }
}

/// What arrived, newest first, at most `limit`. Reads the log in `config_dir`, so a window process
/// can list what the listening process received.
pub fn recent(config_dir: &Path, limit: usize) -> Vec<Received> {
    let text = fs::read_to_string(config_dir.join(LOG)).unwrap_or_default();
    let mut all: Vec<Received> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    all.reverse();
    all.truncate(limit);
    all
}

/// Whose queue a collecting call is about: the caller's, or, when it came through a relay (the
/// caller is then the relaying device), the device named in `for`. Every peer is one of the same
/// owner's devices, so naming another is allowed.
fn collector<'a>(peer: &'a Peer, body: &'a Value) -> &'a str {
    match body["for"].as_str() {
        Some(id) if crate::identity::valid_id(id) => id,
        _ => &peer.id,
    }
}

/// A file kept for a device that only dials, until it collects it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Queued {
    pub xfer: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    /// The sending device's name.
    pub from: String,
    /// Where the file is on this device. Never sent to the other side.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub path: String,
    pub at: u64,
}

fn load_queued(p: &Path) -> Option<Queued> {
    serde_json::from_slice(&fs::read(p).ok()?).ok()
}

/// Keeps `file` for the device `to` (by id) to collect; it is read from where it is, not copied.
pub fn queue(config_dir: &Path, to: &str, file: &Outgoing, me: &str) -> Result<()> {
    let dir = config_dir.join(OUTBOX).join(to);
    fs::create_dir_all(&dir)?;
    let path = file.path.canonicalize().unwrap_or_else(|_| file.path.clone());
    let q = Queued {
        xfer: file.xfer.clone(),
        name: file.name.clone(),
        size: file.size,
        sha256: file.sha256.clone(),
        from: me.to_owned(),
        path: path.to_string_lossy().into_owned(),
        at: now(),
    };
    fs::write(dir.join(format!("{}.json", q.xfer)), serde_json::to_vec(&q)?)?;
    Ok(())
}

/// What is waiting for `to`, oldest first, without paths. Drops records that are too old or whose
/// file has gone or changed.
pub fn waiting(outbox: &Path, to: &str) -> Vec<Queued> {
    let Ok(entries) = fs::read_dir(outbox.join(to)) else { return Vec::new() };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let Some(q) = load_queued(&e.path()) else {
            fs::remove_file(e.path()).ok();
            continue;
        };
        let alive = now().saturating_sub(q.at) < QUEUE_DAYS * 86_400
            && fs::metadata(&q.path).map(|m| m.len() == q.size).unwrap_or(false);
        if !alive {
            fs::remove_file(e.path()).ok();
            continue;
        }
        out.push(Queued { path: String::new(), ..q });
    }
    out.sort_by_key(|q| q.at);
    out
}

/// Files waiting in `config_dir` for the device `to`, for the sender's own display.
pub fn waiting_for(config_dir: &Path, to: &str) -> Vec<Queued> {
    waiting(&config_dir.join(OUTBOX), to)
}

fn xfer_id(body: &Value) -> Result<String> {
    let x = body["xfer"].as_str().unwrap_or_default();
    if x.len() != 32 || !x.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        bail!("bad transfer id");
    }
    Ok(x.to_owned())
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

/// A file name that is safe on Windows, Linux and Android: the last path component only, no
/// control or reserved characters, no reserved device names, not empty, not hidden.
pub fn safe_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut s: String = base
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .collect();
    s = s.trim_matches(|c: char| c == '.' || c.is_whitespace()).to_owned();
    if s.chars().count() > 200 {
        let (stem, ext) = split_ext(&s);
        let keep = 200 - ext.chars().count();
        s = stem.chars().take(keep).collect::<String>() + ext;
    }
    let stem = split_ext(&s).0.to_ascii_uppercase();
    const RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL"];
    let reserved = RESERVED.contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        s.insert(0, '_');
    }
    if s.is_empty() {
        s = "file".into();
    }
    s
}

/// `("photo", ".jpg")`; a name without a dot (or only a leading one) has no extension.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// `dir/name`, or `dir/name (2).ext`, … if that is taken.
pub(crate) fn free_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = split_ext(name);
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .expect("some free name")
}

/// SHA-256 of a file, lowercase hex.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

// ---------------------------------------------------------------------------------------------
// Sending

/// Something that can make a request to one peer: a direct [`crate::Client`] or one going
/// through a relaying device.
pub trait Caller {
    fn call(&mut self, op: &str, body: Value) -> Result<Value>;
}

impl Caller for crate::Client {
    fn call(&mut self, op: &str, body: Value) -> Result<Value> {
        crate::Client::call(self, op, body)
    }
}

/// Calls go to a device that forwards each one to `to` (`mesh.relay`).
pub struct Relayed {
    pub client: crate::Client,
    pub to: String,
}

impl Caller for Relayed {
    fn call(&mut self, op: &str, body: Value) -> Result<Value> {
        self.client.call("mesh.relay", json!({"to": self.to, "op": op, "body": body}))
    }
}

/// How a send is going: bytes the receiver holds, of the total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub size: u64,
}

/// A file about to be sent: its name, size and hash, worked out once.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub xfer: String,
}

impl Outgoing {
    pub fn new(path: &Path) -> Result<Self> {
        let meta = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
        if !meta.is_file() {
            bail!("{} is not a file", path.display());
        }
        let name = safe_name(&path.file_name().unwrap_or_default().to_string_lossy());
        let sha256 = hash_file(path)?;
        let xfer = xfer_for(&sha256, &name);
        Ok(Self { path: path.to_owned(), name, size: meta.len(), sha256, xfer })
    }
}

/// The transfer id: same file, same name, same id, so a retry resumes. The phone computes it the
/// same way (`MeshFiles.xferId`).
pub fn xfer_for(sha256_hex: &str, name: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"talkee-xfer-v1");
    h.update(sha256_hex.as_bytes());
    h.update(name.as_bytes());
    hex::encode(&h.finalize()[..16])
}

/// What the receiver answered at the end.
#[derive(Debug, Clone)]
pub struct Sent {
    /// The name it was saved under and the path on the receiving device.
    pub name: String,
    pub path: String,
    /// The receiver only dials (a phone): the file waits here until it collects it.
    pub queued: bool,
}

/// Sends one file over `caller`. `progress` is called after every chunk; returning `false`
/// cancels the transfer (the receiver deletes what it has). A failed link leaves the receiver's
/// partial file in place, so calling this again with a new connection resumes.
pub fn send(
    caller: &mut dyn Caller,
    me: &str,
    file: &Outgoing,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Sent> {
    let answer = caller.call(
        "files.offer",
        json!({"xfer": file.xfer, "name": file.name, "size": file.size, "sha256": file.sha256, "from": me}),
    )?;
    if answer["accept"].as_bool() != Some(true) {
        bail!(
            "the other device declined: {}",
            answer["reason"].as_str().unwrap_or("no reason given")
        );
    }
    let mut offset = answer["offset"].as_u64().unwrap_or(0).min(file.size);
    let mut f = File::open(&file.path)?;
    let mut buf = vec![0u8; CHUNK];
    let mut stuck = 0;
    while offset < file.size {
        if !progress(Progress { done: offset, size: file.size }) {
            let _ = caller.call("files.cancel", json!({"xfer": file.xfer}));
            bail!("cancelled");
        }
        f.seek(SeekFrom::Start(offset))?;
        let want = CHUNK.min((file.size - offset) as usize);
        f.read_exact(&mut buf[..want])
            .with_context(|| format!("reading {} (did it change?)", file.path.display()))?;
        let answer = caller.call(
            "files.chunk",
            json!({"xfer": file.xfer, "offset": offset, "data": B64.encode(&buf[..want])}),
        )?;
        let held = answer["offset"].as_u64().context("odd answer to files.chunk")?;
        if held == offset {
            stuck += 1;
            if stuck > 3 {
                bail!("the other device stopped taking data");
            }
        } else {
            stuck = 0;
        }
        offset = held.min(file.size);
    }
    progress(Progress { done: file.size, size: file.size });
    let answer = caller.call("files.done", json!({"xfer": file.xfer}))?;
    Ok(Sent {
        name: answer["name"].as_str().unwrap_or(&file.name).to_owned(),
        path: answer["path"].as_str().unwrap_or_default().to_owned(),
        queued: false,
    })
}

/// Sends a file to a paired device, reconnecting (directly or through another device) and resuming
/// up to three times if the link drops. `me` is this device's name, shown to the receiver.
pub fn send_to_peer(
    store: &talkee_store::Store,
    me: &str,
    who: &str,
    path: &Path,
    resolve: crate::node::Resolver,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Sent> {
    let file = Outgoing::new(path)?;
    // A phone dials and never listens: keep the file for it to collect when it next connects.
    let target = crate::Peers::load(store)?
        .get(who)
        .cloned()
        .ok_or_else(|| anyhow!("no paired device called {who}"))?;
    if target.kind == crate::Kind::Phone {
        queue(store.root(), &target.id, &file, me)?;
        return Ok(Sent { name: file.name.clone(), path: String::new(), queued: true });
    }
    let mut tries = 0;
    loop {
        let (_, mut caller) = crate::node::connect_caller(store, who, resolve)?;
        match send(caller.as_mut(), me, &file, progress) {
            Ok(s) => return Ok(s),
            Err(e) => {
                let msg = format!("{e:#}");
                let link = msg.contains("hung up")
                    || msg.contains("connect")
                    || msg.contains("os error")
                    || msg.contains("timed out");
                tries += 1;
                if !link || tries >= 3 {
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Kind;

    fn peer(name: &str) -> Peer {
        let mut p = Peer::for_test(name, Kind::Pc);
        p.name = name.into();
        p
    }

    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("talkee-files-test-{name}"));
        let _ = fs::remove_dir_all(&root);
        let (inbox, cfg) = (root.join("inbox"), root.join("cfg"));
        fs::create_dir_all(&cfg).unwrap();
        (inbox, cfg)
    }

    /// Calls an inbox in-process, as if over the mesh, optionally failing after `fail_after` calls.
    struct Local<'a> {
        inbox: &'a Inbox,
        from: Peer,
        calls: usize,
        fail_after: Option<usize>,
    }

    impl Caller for Local<'_> {
        fn call(&mut self, op: &str, body: Value) -> Result<Value> {
            self.calls += 1;
            if self.fail_after.is_some_and(|n| self.calls > n) {
                bail!("link dropped");
            }
            // Round-trip through JSON text, as the wire does.
            let body: Value = serde_json::from_str(&body.to_string())?;
            self.inbox.handle(&self.from, op, &body)?.ok_or_else(|| anyhow!("unknown op"))
        }
    }

    fn sample(dir: &Path, name: &str, len: usize) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        let data: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(&p, data).unwrap();
        p
    }

    #[test]
    fn sends_resumes_and_logs() {
        let (inbox_dir, cfg) = dirs("resume");
        let src = sample(&cfg.join("src"), "big file.bin", CHUNK * 2 + 1234);
        let inbox = Inbox::new(&inbox_dir, &cfg);
        let file = Outgoing::new(&src).unwrap();

        // The link drops after the offer and one chunk.
        let mut c = Local { inbox: &inbox, from: peer("phone"), calls: 0, fail_after: Some(2) };
        assert!(send(&mut c, "phone", &file, &mut |_| true).is_err());

        // A new connection resumes from the chunk that arrived.
        let mut c = Local { inbox: &inbox, from: peer("phone"), calls: 0, fail_after: None };
        let mut first = None;
        let sent = send(&mut c, "phone", &file, &mut |p| {
            first.get_or_insert(p.done);
            true
        })
        .unwrap();
        assert_eq!(first, Some(CHUNK as u64), "resumed, not restarted");
        assert_eq!(sent.name, "big file.bin");
        assert_eq!(fs::read(&sent.path).unwrap(), fs::read(&src).unwrap());

        // The same file again does not overwrite the first.
        let mut c = Local { inbox: &inbox, from: peer("phone"), calls: 0, fail_after: None };
        assert_eq!(send(&mut c, "phone", &file, &mut |_| true).unwrap().name, "big file (2).bin");

        let log = recent(&cfg, 10);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].name, "big file (2).bin");
        assert_eq!(log[0].from, "phone");
        // No partial files left.
        let leftover = fs::read_dir(&inbox_dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".talkee-part"));
        assert!(!leftover);
    }

    #[test]
    fn empty_file_works() {
        let (inbox_dir, cfg) = dirs("empty");
        let src = sample(&cfg.join("src"), "empty.txt", 0);
        let inbox = Inbox::new(&inbox_dir, &cfg);
        let mut c = Local { inbox: &inbox, from: peer("pc"), calls: 0, fail_after: None };
        let sent = send(&mut c, "pc", &Outgoing::new(&src).unwrap(), &mut |_| true).unwrap();
        assert_eq!(fs::read(sent.path).unwrap().len(), 0);
    }

    #[test]
    fn damaged_file_is_refused() {
        let (inbox_dir, cfg) = dirs("damaged");
        let src = sample(&cfg.join("src"), "a.bin", 1000);
        let inbox = Inbox::new(&inbox_dir, &cfg);
        let mut file = Outgoing::new(&src).unwrap();
        file.sha256 = "0".repeat(64);
        let mut c = Local { inbox: &inbox, from: peer("pc"), calls: 0, fail_after: None };
        let e = send(&mut c, "phone", &file, &mut |_| true).unwrap_err();
        assert!(e.to_string().contains("damaged"), "{e}");
        assert!(!inbox_dir.join("a.bin").exists());
    }

    #[test]
    fn too_large_is_declined_and_cancel_cleans_up() {
        let (inbox_dir, cfg) = dirs("limits");
        let src = sample(&cfg.join("src"), "a.bin", CHUNK + 10);
        let small = Inbox::new(&inbox_dir, &cfg).with_max_size(100);
        let file = Outgoing::new(&src).unwrap();
        let mut c = Local { inbox: &small, from: peer("pc"), calls: 0, fail_after: None };
        assert!(send(&mut c, "phone", &file, &mut |_| true).unwrap_err().to_string().contains("declined"));

        let inbox = Inbox::new(&inbox_dir, &cfg);
        let mut c = Local { inbox: &inbox, from: peer("pc"), calls: 0, fail_after: None };
        let mut n = 0;
        let e = send(&mut c, "phone", &file, &mut |_| {
            n += 1;
            n < 2
        })
        .unwrap_err();
        assert_eq!(e.to_string(), "cancelled");
        assert_eq!(fs::read_dir(&inbox_dir).unwrap().count(), 0, "partial file deleted");
    }

    #[test]
    fn transfers_from_different_peers_do_not_mix() {
        let (inbox_dir, cfg) = dirs("peers");
        let inbox = Inbox::new(&inbox_dir, &cfg);
        let src = sample(&cfg.join("src"), "a.bin", 10);
        let file = Outgoing::new(&src).unwrap();
        let mut a = Local { inbox: &inbox, from: peer("a"), calls: 0, fail_after: None };
        a.call("files.offer", json!({"xfer": file.xfer, "name": "a.bin", "size": 10, "sha256": file.sha256}))
            .unwrap();
        let mut b = Local { inbox: &inbox, from: peer("b"), calls: 0, fail_after: None };
        let e = b.call("files.chunk", json!({"xfer": file.xfer, "offset": 0, "data": "AAAA"})).unwrap_err();
        assert!(e.to_string().contains("offer it first"));
    }

    #[test]
    fn a_queued_file_is_collected_by_its_device_only() {
        let (inbox_dir, cfg) = dirs("queue");
        let src = sample(&cfg.join("src"), "notes.pdf", CHUNK + 99);
        let file = Outgoing::new(&src).unwrap();
        let phone = peer("phone");
        queue(&cfg, &phone.id, &file, "pc").unwrap();
        let sender = Inbox::new(&inbox_dir, &cfg);

        let other = peer("other");
        let none = sender.handle(&other, "files.waiting", &Value::Null).unwrap().unwrap();
        assert_eq!(none, json!([]));
        assert!(sender.handle(&other, "files.read", &json!({"xfer": file.xfer, "offset": 0})).is_err());

        let list = sender.handle(&phone, "files.waiting", &Value::Null).unwrap().unwrap();
        assert_eq!(list[0]["name"], "notes.pdf");
        assert_eq!(list[0]["from"], "pc");
        assert!(list[0].get("path").is_none(), "the sender's path is not shared");

        let mut got = Vec::new();
        while (got.len() as u64) < file.size {
            let a = sender
                .handle(&phone, "files.read", &json!({"xfer": file.xfer, "offset": got.len()}))
                .unwrap()
                .unwrap();
            got.extend(B64.decode(a["data"].as_str().unwrap()).unwrap());
        }
        assert_eq!(got, fs::read(&src).unwrap());
        sender.handle(&phone, "files.taken", &json!({"xfer": file.xfer})).unwrap();
        assert_eq!(sender.handle(&phone, "files.waiting", &Value::Null).unwrap().unwrap(), json!([]));

        // A file that changes after it was queued is dropped, not served.
        queue(&cfg, &phone.id, &file, "pc").unwrap();
        fs::write(&src, b"different").unwrap();
        assert!(waiting_for(&cfg, &phone.id).is_empty());
    }

    #[test]
    fn transfer_id_matches_the_phone() {
        // The same vector is in the phone's MeshTests.kt.
        assert_eq!(xfer_for(&"ab".repeat(32), "photo 1.jpg"), "674fda200fcb02127562f48eefb46097");
    }

    #[test]
    fn names_stay_inside_the_inbox() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(r"C:\Windows\evil.exe"), "evil.exe");
        assert_eq!(safe_name(".."), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("com1"), "_com1");
        assert_eq!(safe_name("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(safe_name("photo 1.jpg"), "photo 1.jpg");
        let long = format!("{}.pdf", "x".repeat(300));
        let s = safe_name(&long);
        assert_eq!(s.chars().count(), 200);
        assert!(s.ends_with(".pdf"));
        assert!(xfer_id(&json!({"xfer": "../../aaaaaaaaaaaaaaaaaaaaaaaaaaaa"})).is_err());
    }
}
