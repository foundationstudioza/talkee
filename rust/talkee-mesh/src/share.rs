//! Shared folders: take files from another device instead of waiting for it to send them.
//!
//! A device shares only folders its owner chose (`shares.json` in its config folder, managed with
//! [`add`] / [`remove`]), plus its own Talkee inbox, always shared as `Talkee`. Paths on the wire
//! are `<share>/<sub>/<file>`, never a real path on the device:
//!
//! * `share.list` `{path}` → `[{name, dir, size, modified}]`. `""` lists the shares themselves.
//! * `share.read` `{path, offset}` → `{data, size}`: at most [`crate::files::CHUNK`] bytes.
//!
//! Every path is resolved under its share's folder and checked to still be inside it after links
//! are followed, so `..`, absolute paths and links pointing out are refused.

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use crate::files::CHUNK;
use crate::Peer;

const CONFIG: &str = "shares.json";
/// The name the device's own inbox is shared under.
pub const INBOX_SHARE: &str = "Talkee";

/// One shared folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    pub name: String,
    pub path: String,
}

/// One entry of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub modified: u64,
}

/// The folders this device shares (not counting the inbox).
pub fn list_shares(config_dir: &Path) -> Vec<Share> {
    fs::read(config_dir.join(CONFIG)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Shares `folder` under `name` (the folder's own name when `None`). Answers the name used.
pub fn add(config_dir: &Path, folder: &Path, name: Option<&str>) -> Result<String> {
    let folder = folder.canonicalize().with_context(|| format!("{} is not a folder here", folder.display()))?;
    if !folder.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    let base = name.map(str::to_owned).unwrap_or_else(|| {
        folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Shared".into())
    });
    let name = crate::files::safe_name(&base);
    if name.eq_ignore_ascii_case(INBOX_SHARE) {
        bail!("\"{INBOX_SHARE}\" is the inbox's name; pick another");
    }
    let mut all = list_shares(config_dir);
    all.retain(|s| !s.name.eq_ignore_ascii_case(&name));
    all.push(Share { name: name.clone(), path: folder.to_string_lossy().into_owned() });
    fs::create_dir_all(config_dir)?;
    fs::write(config_dir.join(CONFIG), serde_json::to_vec_pretty(&all)?)?;
    Ok(name)
}

/// Stops sharing `name`. Answers whether it was shared.
pub fn remove(config_dir: &Path, name: &str) -> Result<bool> {
    let mut all = list_shares(config_dir);
    let before = all.len();
    all.retain(|s| !s.name.eq_ignore_ascii_case(name));
    fs::write(config_dir.join(CONFIG), serde_json::to_vec_pretty(&all)?)?;
    Ok(all.len() != before)
}

/// Answers `share.*` for a [`crate::Handler`].
pub struct Shared {
    config_dir: PathBuf,
    inbox: PathBuf,
}

impl Shared {
    pub fn new(config_dir: &Path, inbox: &Path) -> Self {
        Self { config_dir: config_dir.to_path_buf(), inbox: inbox.to_path_buf() }
    }

    fn shares(&self) -> Vec<Share> {
        let mut all = vec![Share { name: INBOX_SHARE.into(), path: self.inbox.to_string_lossy().into_owned() }];
        all.extend(list_shares(&self.config_dir));
        all
    }

    /// The real path for a wire path, checked to be inside its share.
    fn resolve(&self, wire: &str) -> Result<PathBuf> {
        let wire = wire.replace('\\', "/");
        let mut parts = wire.split('/').filter(|p| !p.is_empty());
        let share = parts.next().ok_or_else(|| anyhow!("no share named"))?;
        let root = self
            .shares()
            .into_iter()
            .find(|s| s.name.eq_ignore_ascii_case(share))
            .ok_or_else(|| anyhow!("nothing is shared as {share}"))?;
        let root = PathBuf::from(root.path);
        if share.eq_ignore_ascii_case(INBOX_SHARE) {
            let _ = fs::create_dir_all(&root);
        }
        let root = root.canonicalize().map_err(|_| anyhow!("the shared folder {share} is gone"))?;
        let mut p = root.clone();
        for part in parts {
            let ok = Path::new(part).components().all(|c| matches!(c, Component::Normal(_)));
            if !ok || part.contains(':') {
                bail!("that path is not allowed");
            }
            p.push(part);
        }
        let real = p.canonicalize().map_err(|_| anyhow!("no such file or folder"))?;
        if !real.starts_with(&root) {
            bail!("that path is not allowed");
        }
        Ok(real)
    }

    pub fn handle(&self, _peer: &Peer, op: &str, body: &Value) -> Result<Option<Value>> {
        Ok(Some(match op {
            "share.list" => {
                let path = body["path"].as_str().unwrap_or_default();
                if path.trim_matches(['/', '\\']).is_empty() {
                    json!(self
                        .shares()
                        .iter()
                        .map(|s| Entry { name: s.name.clone(), dir: true, size: 0, modified: 0 })
                        .collect::<Vec<_>>())
                } else {
                    json!(list_dir(&self.resolve(path)?)?)
                }
            }
            "share.read" => {
                let real = self.resolve(body["path"].as_str().context("share.read needs `path`")?)?;
                let offset = body["offset"].as_u64().unwrap_or(0);
                let mut f = File::open(&real).context("that file could not be opened")?;
                let size = f.metadata()?.len();
                if !f.metadata()?.is_file() {
                    bail!("that is a folder, not a file");
                }
                if offset > size {
                    bail!("offset past the end");
                }
                f.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0u8; CHUNK.min((size - offset) as usize)];
                f.read_exact(&mut buf)?;
                json!({"data": B64.encode(&buf), "size": size})
            }
            _ => return Ok(None),
        }))
    }
}

fn list_dir(dir: &Path) -> Result<Vec<Entry>> {
    if !dir.is_dir() {
        bail!("that is a file, not a folder");
    }
    let mut out = Vec::new();
    for e in fs::read_dir(dir)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // Half-received files and hidden files are not listed.
        if name.starts_with('.') || name.ends_with(".talkee-part") {
            continue;
        }
        let Ok(m) = e.metadata() else { continue };
        let modified = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        out.push(Entry { name, dir: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() }, modified });
    }
    out.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(out)
}

/// Lists `path` on the other side of `caller`.
pub fn list(caller: &mut dyn crate::files::Caller, path: &str) -> Result<Vec<Entry>> {
    Ok(serde_json::from_value(caller.call("share.list", json!({"path": path}))?)?)
}

/// Downloads the file `path` from the other side into `dest_dir`. A cut-off download carries on
/// from where it stopped when run again. `progress(done, size)` returning false stops it.
/// Answers where the file was saved.
pub fn get(
    caller: &mut dyn crate::files::Caller,
    path: &str,
    dest_dir: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<PathBuf> {
    let name = crate::files::safe_name(path.replace('\\', "/").rsplit('/').next().unwrap_or("file"));
    fs::create_dir_all(dest_dir)?;
    let tag = &crate::files::xfer_for(&"0".repeat(64), path)[..16];
    let part = dest_dir.join(format!(".{tag}.talkee-part"));
    let mut out = OpenOptions::new().create(true).append(true).open(&part)?;
    let mut offset = out.metadata()?.len();
    loop {
        let a = caller.call("share.read", json!({"path": path, "offset": offset}))?;
        let size = a["size"].as_u64().context("no size in the answer")?;
        if offset > size {
            // The file shrank since a previous attempt: start again.
            drop(out);
            fs::remove_file(&part).ok();
            out = OpenOptions::new().create(true).append(true).open(&part)?;
            offset = 0;
            continue;
        }
        let bytes = B64.decode(a["data"].as_str().unwrap_or_default())?;
        out.write_all(&bytes)?;
        offset += bytes.len() as u64;
        if !progress(offset, size) {
            bail!("cancelled");
        }
        if offset >= size {
            break;
        }
        if bytes.is_empty() {
            bail!("the other device stopped sending");
        }
    }
    out.flush()?;
    drop(out);
    let target = crate::files::free_path(dest_dir, &name);
    fs::rename(&part, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::Caller;

    struct Direct<'a>(&'a Shared, Peer);
    impl Caller for Direct<'_> {
        fn call(&mut self, op: &str, body: Value) -> Result<Value> {
            self.0.handle(&self.1, op, &body)?.ok_or_else(|| anyhow!("unknown op"))
        }
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("talkee-share-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_shared_folders_are_listed_and_read() {
        let root = dir("list");
        let (cfg, inbox, docs, secret) = (root.join("cfg"), root.join("inbox"), root.join("docs"), root.join("secret"));
        for d in [&cfg, &inbox, &docs.join("sub"), &secret] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(docs.join("a.txt"), b"hello").unwrap();
        fs::write(docs.join("sub").join("b.bin"), vec![7u8; CHUNK * 2 + 5]).unwrap();
        fs::write(secret.join("keys.txt"), b"no").unwrap();
        assert_eq!(add(&cfg, &docs, Some("Docs")).unwrap(), "Docs");
        assert!(add(&cfg, &docs, Some("talkee")).is_err());

        let shared = Shared::new(&cfg, &inbox);
        let mut c = Direct(&shared, Peer::for_test("pc", crate::Kind::Pc));
        let top: Vec<String> = list(&mut c, "").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(top, ["Talkee", "Docs"]);
        let docs_list = list(&mut c, "Docs").unwrap();
        assert_eq!(docs_list[0].name, "sub");
        assert!(docs_list[0].dir);
        assert_eq!(docs_list[1].size, 5);

        for bad in ["Docs/../secret/keys.txt", "Docs/..", "../secret", "Nope/a.txt", "Docs/C:/x"] {
            assert!(list(&mut c, bad).is_err(), "{bad}");
            assert!(c.call("share.read", json!({"path": bad, "offset": 0})).is_err(), "{bad}");
        }

        let dest = root.join("dest");
        let got = get(&mut c, "Docs/sub/b.bin", &dest, &mut |_, _| true).unwrap();
        assert_eq!(fs::read(&got).unwrap(), vec![7u8; CHUNK * 2 + 5]);
        // Stopped halfway, then run again: it carries on and the result is whole.
        let mut n = 0;
        assert!(get(&mut c, "Docs/a.txt", &dest, &mut |_, _| { n += 1; false }).is_err());
        let again = get(&mut c, "Docs/a.txt", &dest, &mut |_, _| true).unwrap();
        assert_eq!(fs::read(&again).unwrap(), b"hello");

        assert!(remove(&cfg, "Docs").unwrap());
        assert!(list(&mut c, "Docs").is_err());
    }
}
