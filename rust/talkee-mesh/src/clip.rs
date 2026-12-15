//! A shared clipboard: copy on one device, paste on another.
//!
//! * `clip.put` `{text, from}` → `{}`: the receiver puts `text` on its clipboard (a PC), or keeps it
//!   for `talkeed clip` (a server). What to do is the receiver's [`Clipboard::on_put`].
//! * A phone dials and never listens, so text for a phone waits on the sender (`outbox/<phone
//!   id>/clip.json`, only the latest) until the phone asks: `clip.waiting` `{for}` →
//!   `{text, from, at}` or `null`, then `clip.taken` `{for}` → `{}`.
//!
//! Text only, at most [`MAX_TEXT`] bytes, so one request always fits in a frame.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

use crate::Peer;

/// Largest text sent in one go (256 KiB of UTF-8).
pub const MAX_TEXT: usize = 256 * 1024;

const OUTBOX: &str = "outbox";
const FILE: &str = "clip.json";
/// Text left for a phone is dropped after a day: an old clipboard is not what anyone wants to paste.
const KEEP_SECS: u64 = 86_400;

/// Text from another device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clip {
    pub text: String,
    /// The sending device's name ("phone (through pc)" when it came through a relay).
    pub from: String,
    /// Unix seconds.
    pub at: u64,
}

type OnPut = Box<dyn Fn(&Clip) + Send + Sync>;

/// Answers the `clip.*` operations of a [`crate::Handler`].
pub struct Clipboard {
    outbox: PathBuf,
    on_put: Option<OnPut>,
}

impl Clipboard {
    /// `config_dir` holds the text waiting for phones.
    pub fn new(config_dir: &Path) -> Self {
        Self { outbox: config_dir.join(OUTBOX), on_put: None }
    }

    /// What to do with text another device sent here.
    pub fn on_put(mut self, f: impl Fn(&Clip) + Send + Sync + 'static) -> Self {
        self.on_put = Some(Box::new(f));
        self
    }

    /// Answers a `clip.*` operation; `Ok(None)` for anything else.
    pub fn handle(&self, peer: &Peer, op: &str, body: &Value) -> Result<Option<Value>> {
        Ok(Some(match op {
            "clip.put" => {
                let text = body["text"].as_str().context("clip.put needs `text`")?;
                if text.len() > MAX_TEXT {
                    bail!("that text is too long to send ({} KB; the most is {} KB)", text.len() / 1024, MAX_TEXT / 1024);
                }
                let sender = body["from"].as_str().filter(|s| !s.is_empty()).unwrap_or(&peer.name);
                let from =
                    if sender == peer.name { peer.name.clone() } else { format!("{sender} (through {})", peer.name) };
                let clip = Clip { text: text.to_owned(), from, at: now() };
                if let Some(f) = &self.on_put {
                    f(&clip);
                }
                json!({})
            }
            "clip.waiting" => json!(waiting(&self.outbox, collector(peer, body))),
            "clip.taken" => {
                fs::remove_file(self.outbox.join(collector(peer, body)).join(FILE)).ok();
                json!({})
            }
            _ => return Ok(None),
        }))
    }
}

/// Whose waiting text a call is about: the caller's, or the device named in `for` (a phone asking
/// through a relay). Every peer belongs to the same owner.
fn collector<'a>(peer: &'a Peer, body: &'a Value) -> &'a str {
    match body["for"].as_str() {
        Some(id) if crate::identity::valid_id(id) => id,
        _ => &peer.id,
    }
}

/// Keeps `text` for the device `to` (by id) to collect. Replaces anything older.
pub fn queue(config_dir: &Path, to: &str, text: &str, me: &str) -> Result<()> {
    check(text)?;
    let dir = config_dir.join(OUTBOX).join(to);
    fs::create_dir_all(&dir)?;
    let clip = Clip { text: text.to_owned(), from: me.to_owned(), at: now() };
    fs::write(dir.join(FILE), serde_json::to_vec(&clip)?)?;
    Ok(())
}

/// The text waiting for `to`, if any and not too old.
pub fn waiting(outbox: &Path, to: &str) -> Option<Clip> {
    let p = outbox.join(to).join(FILE);
    let clip: Clip = serde_json::from_slice(&fs::read(&p).ok()?).ok()?;
    if now().saturating_sub(clip.at) >= KEEP_SECS {
        fs::remove_file(&p).ok();
        return None;
    }
    Some(clip)
}

fn check(text: &str) -> Result<()> {
    if text.is_empty() {
        bail!("the clipboard is empty");
    }
    if text.len() > MAX_TEXT {
        bail!("that text is too long to send ({} KB; the most is {} KB)", text.len() / 1024, MAX_TEXT / 1024);
    }
    Ok(())
}

/// Sends `text` to the paired device `who`: straight onto its clipboard, or, for a phone, kept here
/// until it collects it. Answers whether it was kept (`true`) rather than delivered.
pub fn send_to_peer(
    store: &talkee_store::Store,
    me: &str,
    who: &str,
    text: &str,
    resolve: crate::node::Resolver,
) -> Result<bool> {
    check(text)?;
    let target = crate::Peers::load(store)?
        .get(who)
        .cloned()
        .ok_or_else(|| anyhow!("no paired device called {who}"))?;
    if target.kind == crate::Kind::Phone {
        queue(store.root(), &target.id, text, me)?;
        return Ok(true);
    }
    let (_, mut caller) = crate::node::connect_caller(store, who, resolve)?;
    caller.call("clip.put", json!({"text": text, "from": me}))?;
    Ok(false)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("talkee-clip-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn put_hands_the_text_over_and_names_a_relay() {
        let got: Arc<Mutex<Vec<Clip>>> = Arc::default();
        let g = got.clone();
        let c = Clipboard::new(&dir("put")).on_put(move |clip| g.lock().unwrap().push(clip.clone()));
        let pc = Peer::for_test("pc", crate::Kind::Pc);
        c.handle(&pc, "clip.put", &json!({"text": "hello", "from": "pc"})).unwrap();
        c.handle(&pc, "clip.put", &json!({"text": "hi", "from": "phone"})).unwrap();
        let got = got.lock().unwrap();
        assert_eq!(got[0].text, "hello");
        assert_eq!(got[0].from, "pc");
        assert_eq!(got[1].from, "phone (through pc)");
        assert!(c.handle(&pc, "clip.put", &json!({"text": "x".repeat(MAX_TEXT + 1)})).is_err());
        assert!(c.handle(&pc, "other", &Value::Null).unwrap().is_none());
    }

    #[test]
    fn text_for_a_phone_waits_for_that_phone_only() {
        let cfg = dir("queue");
        let phone = Peer::for_test("phone", crate::Kind::Phone);
        let other = Peer::for_test("other", crate::Kind::Pc);
        queue(&cfg, &phone.id, "first", "pc").unwrap();
        queue(&cfg, &phone.id, "latest", "pc").unwrap();
        let c = Clipboard::new(&cfg);
        assert_eq!(c.handle(&other, "clip.waiting", &Value::Null).unwrap().unwrap(), Value::Null);
        let w = c.handle(&phone, "clip.waiting", &Value::Null).unwrap().unwrap();
        assert_eq!(w["text"], "latest");
        assert_eq!(w["from"], "pc");
        // Through a relay the phone names itself.
        let w = c.handle(&other, "clip.waiting", &json!({"for": phone.id})).unwrap().unwrap();
        assert_eq!(w["text"], "latest");
        c.handle(&phone, "clip.taken", &Value::Null).unwrap();
        assert_eq!(c.handle(&phone, "clip.waiting", &Value::Null).unwrap().unwrap(), Value::Null);
        assert!(queue(&cfg, &phone.id, "", "pc").is_err());
    }
}
