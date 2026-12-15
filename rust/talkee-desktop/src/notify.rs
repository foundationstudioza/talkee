//! "A file arrived" notifications: a Windows toast with the file's name and where it came from.
//! Clicking it, or its "Show" button, opens Explorer on the file; "Open" opens it.
//!
//! Toasts are shown under Talkee's own app id, which the installer puts on the Start menu shortcut.
//! A build run without that shortcut (from `cargo run`) may get no toast; that is harmless.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Matches `AppUserModelID` on the Start menu shortcut in `installer/talkee.iss`.
pub const APP_ID: &str = "FoundationStudio.Talkee";

/// The words on the toast: (title, line).
pub fn words(name: &str, from: &str, size: u64) -> (String, String) {
    (format!("{name} arrived"), format!("From {from}, {}. In Downloads\\Talkee.", crate::send_window::size_text(size)))
}

/// Shows the toast. Never fails: a toast that cannot be shown is only logged.
#[cfg(windows)]
pub fn file_received(name: &str, from: &str, size: u64, path: &Path) {
    use tauri_winrt_notification::{Sound, Toast};
    let (title, line) = words(name, from, size);
    let file: PathBuf = path.to_path_buf();
    let shown = Toast::new(APP_ID)
        .title(&title)
        .text1(&line)
        .sound(Some(Sound::Default))
        .add_button("Open", "open")
        .add_button("Show in folder", "show")
        .on_activated(move |action| {
            match action.as_deref() {
                Some("open") => {
                    let _ = Command::new("explorer.exe").arg(&file).spawn();
                }
                _ => {
                    let _ = Command::new("explorer.exe").arg(format!("/select,{}", file.display())).spawn();
                }
            }
            Ok(())
        })
        .show();
    if let Err(e) = shown {
        println!("notify: could not show the toast ({e})");
    }
}

#[cfg(not(windows))]
pub fn file_received(_: &str, _: &str, _: u64, _: &Path) {}

/// "Clipboard from X": shown when another device put text on this PC's clipboard.
#[cfg(windows)]
pub fn clipboard_received(from: &str, text: &str) {
    use tauri_winrt_notification::Toast;
    let shown = Toast::new(APP_ID).title(&format!("Clipboard from {from}")).text1(&preview(text)).show();
    if let Err(e) = shown {
        println!("notify: could not show the toast ({e})");
    }
}

/// Title and line for a finished agent turn.
pub fn turn_words(m: &talkee_agents::Meta) -> (String, String) {
    use talkee_agents::Status;
    let agent = m.agent.label();
    let title = match m.status {
        Status::Failed => format!("{agent} failed"),
        Status::Stopped => format!("{agent} stopped"),
        _ => format!("{agent} finished"),
    };
    let short: String = m.title.chars().take(60).collect();
    let line = if m.last.is_empty() || m.status != Status::Idle {
        short
    } else {
        format!("{short}: {}", m.last.chars().take(100).collect::<String>())
    };
    (title, line)
}

/// "Claude Code finished": shown when an agent turn on this PC ends. Clicking opens the Talkee window.
#[cfg(windows)]
pub fn turn_finished(m: &talkee_agents::Meta) {
    use tauri_winrt_notification::Toast;
    let (title, line) = turn_words(m);
    let shown = Toast::new(APP_ID).title(&title).text1(&line).show();
    if let Err(e) = shown {
        println!("notify: could not show the toast ({e})");
    }
}

#[cfg(not(windows))]
pub fn turn_finished(_: &talkee_agents::Meta) {}

/// The first line of `text`, at most 80 characters, then "Paste with Ctrl+V."
pub fn preview(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let short: String = line.chars().take(80).collect();
    let more = if short.len() < line.len() || text.trim().lines().count() > 1 { "…" } else { "" };
    format!("\"{short}{more}\" Paste with Ctrl+V.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_turn_toast_names_the_agent_and_the_task() {
        let m: talkee_agents::Meta = serde_json::from_value(serde_json::json!({
            "id": "ab", "agent": "claude", "cwd": "E:\\x", "title": "Fix the header", "mode": "read_only",
            "status": "idle", "created": 0, "updated": 0, "last": "Done, the header is fixed."
        }))
        .unwrap();
        assert_eq!(turn_words(&m), ("Claude Code finished".into(), "Fix the header: Done, the header is fixed.".into()));
        let failed = talkee_agents::Meta { status: talkee_agents::Status::Failed, ..m };
        assert_eq!(turn_words(&failed), ("Claude Code failed".into(), "Fix the header".into()));
    }

    #[test]
    fn the_clipboard_toast_shows_the_start_of_the_text() {
        assert_eq!(preview("hello"), "\"hello\" Paste with Ctrl+V.");
        assert_eq!(preview("\nfirst\nsecond"), "\"first…\" Paste with Ctrl+V.");
        assert!(preview(&"x".repeat(200)).starts_with(&format!("\"{}…", "x".repeat(80))));
    }

    #[test]
    fn the_toast_says_what_arrived_and_from_whom() {
        let (title, line) = words("photo.jpg", "samsung SM-A366B", 2_400_000);
        assert_eq!(title, "photo.jpg arrived");
        assert!(line.starts_with("From samsung SM-A366B, "), "{line}");
        assert!(line.ends_with("In Downloads\\Talkee."), "{line}");
    }
}
