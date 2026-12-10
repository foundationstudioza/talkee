# Talkee: send files between any devices, then an agent interface

Status: 2026-12-10. **File transfer (steps 1 to 4) is built**, not yet released. PC to server tested
on real devices (20 MB at about 21 MB/s). The phone side compiles and passes its tests but has not
run on the phone yet. The agent interface is still a plan. Follows `AGENT-ENVIRONMENT.md`.

## Decisions (2026-12-10)

| Question | Decision |
| --- | --- |
| Who can send files to whom? | **Any device to any device** in the mesh: PC, phone, Linux server, later more. |
| Why now? | Files are the first input that is not text. The agent interface will need the same thing: attach a photo, PDF or log from any device to an agent running on any device. |
| End goal for the UI | Talkee becomes an interface for coding agents, like the Claude Code desktop app and Codex (desktop and mobile), on the phone and on the PC. |

## 1. What we build on

The mesh already has what file transfer needs (see `docs/PROTOCOL.md`, *Device mesh*):

* Every pair of devices has its own key; each connection is encrypted (AES-256-GCM) and both sides
  prove the key.
* Devices find each other on the LAN (mDNS) and over Tailscale, and one device can relay for two that
  cannot see each other (`mesh.relay`).
* Frames are at most 1 MiB. The code comment in `talkee-mesh/src/wire.rs` already says
  "files go in pieces", and `files` is already a listed device capability. Nothing uses it yet.

## 2. File transfer: the protocol

New ops on the mesh, all request/response like the rest:

| Op | Body | Answer |
| --- | --- | --- |
| `files.offer` | `{xfer, name, size, sha256, mime, note?}` | `{accept: true, offset}` or `{accept: false, reason}` |
| `files.chunk` | `{xfer, offset, data}` (base64, 512 KiB raw per chunk) | `{offset}` = bytes stored so far |
| `files.done` | `{xfer}` | `{ok, path}` once the SHA-256 matches |
| `files.cancel` | `{xfer}` | `{}` |
| `files.get` | `{path}` (pull a file from a device, within its shared folders only) | an offer back to the caller |

* **Resume:** `files.offer` for a transfer the receiver has already started answers with the offset
  it reached, so a dropped Wi-Fi link continues instead of starting again. Partial files are kept as
  `name.talkee-part` and removed after 24 hours.
* **Integrity:** the receiver checks the SHA-256 before renaming the file into place.
* **Relay:** chunks can go through `mesh.relay` like any other call, so a phone reaches the server
  through the PC. Slower, but it works.
* **Accepting:** files from your own paired devices are accepted automatically into the inbox (they
  are all yours). A size limit (default 2 GB) and a free-disk check apply.
* **Where files land:** PC `Downloads\Talkee`, phone `Download/Talkee`, server `~/Talkee/inbox`.
  Each device keeps an inbox list (name, from, when, size) in its config folder.
* **`files.get`** only reads from folders the owner has shared (default: none, plus the inbox). An
  agent will use this to fetch "the PDF on my phone" without the user sending it by hand.
* **Later, faster:** base64 costs a third more bytes. If speed matters, add binary frames to the mesh
  wire format (a type byte) and send raw chunks. Start with JSON; measure first.

## 3. File transfer: where the user sends from

| Device | How you send | How you see what arrived |
| --- | --- | --- |
| PC | Right-click a file > **Send to** > **Talkee device…** (a shortcut in the Windows *SendTo* folder, no shell extension); drag a file onto the Talkee window; `talkee send <file> <device>` | Toast "Photo.jpg from Phone", **Inbox** card in the window, tray item *Open received files* |
| Phone | Android **Share** menu > Talkee > pick a device; a **Send file** button on the Devices screen | Notification, **Inbox** screen |
| Server | `talkeed send <file> <device>` | `talkeed inbox`; files in `~/Talkee/inbox` |

A progress line shows on both sides (sending/receiving, percent, speed), with Cancel.

## 4. File transfer: build order

1. **Core** (`talkee-mesh`, new `files` module, no platform code): offer/chunk/done/cancel,
   resume, SHA-256, part files. Tests: interrupted transfer resumes; wrong hash is refused; size limit;
   path names can't escape the inbox (`../`).
2. **CLI and server:** `talkee send`, `talkeed send`, `talkeed inbox`. Test PC ↔ Compaq first.
3. **PC app:** Send to menu, drag and drop, Inbox card, toasts.
4. **Phone:** Kotlin side of the protocol (reuse the mesh code in `Mesh.kt`), share-sheet target,
   Inbox screen, notifications.
5. **Pull:** `files.get` and shared folders. (Done differently for phones: a file for a phone waits
   on the sender, `files.waiting` / `files.read` / `files.taken`, see `docs/PROTOCOL.md`.)
6. **Shared clipboard** (later): copy on one device, paste on another. Same mesh, small payloads.

## 5. Research: how agent interfaces look today

Sources are mostly third-party guides; check the real apps before copying details.

**Claude Code desktop (the Code tab of the Claude app).** A sidebar of sessions, which run in
parallel, each in its own git worktree. A prompt box with a **+** button for attachments (images and
PDFs), skills, connectors and plugins. A diff view you can comment on, a built-in browser to preview
the app, a terminal pane. Sessions can be moved between terminal, desktop and web; cloud sessions keep
running after the app closes.

**Claude Code on mobile.** No separate app: the Code tab of the normal Claude app. *Remote Control*
lets the phone steer a session that runs on your own computer. Mobile is mainly for starting tasks,
checking on them and approving, not for close code review.

**Codex desktop.** Threads grouped by project, local folders or worktrees. The composer can use what
you have open as context. (Reported merged into the ChatGPT desktop app in July 2026.)

**Codex mobile.** Inside the ChatGPT app (a *Remote* tab). You pair it with the desktop app by
**scanning a QR code**, then review threads, approve commands and start new tasks; terminal output,
diffs, screenshots and test results stream in live.

**Happy (open source, MIT).** A phone and web client for Claude Code and Codex: you run `happy`
instead of `claude`, and the session shows on the phone, end-to-end encrypted, with push notifications
when the agent needs permission or hits an error. Closest to what Talkee wants on the phone.

**T3 Code** (already studied, see `AGENT-ENVIRONMENT.md`): multi-agent, multi-machine, phone apps,
dictation in the composer, an MCP server given to every agent.

### What they all have (our checklist)

1. **Sidebar of sessions** grouped by project, with a status dot (working / waiting for you / done / failed).
2. **Composer**: text box, **+** for attachments, microphone, model and permission pickers, send/stop.
3. **Live transcript**: messages, tool calls folded into one line each, expandable.
4. **Approval cards**: "Allow this command?" with Allow / Deny, and a push notification on the phone.
5. **Diff view** of what changed, with comments.
6. **Pair the phone by QR code** with the computer that runs the agents.
7. **Phone = start, check, approve. Desktop = work and review.**

### What Talkee adds that none of them have

* **Voice everywhere**, not only in the composer: the phone is already the PC's microphone and
  dictation already types into any app.
* **Any device runs agents, any device controls them**: PC, phone, Linux server, in one mesh with no
  outside server (they all depend on a cloud relay or one host machine).
* **Inputs from any device**: the + menu offers "from this device" and "from another device" (photo
  from the phone, a log from the server). The file is sent over the mesh to the device that runs the
  agent, and the agent gets a local path. This is why file transfer comes first.
* Small native apps (Rust on the PC, no browser engine).

## 6. UI technology

* **PC:** stays native Rust (see the memory rule: no WebView). The current window is `egui`. A chat
  view with streaming markdown is possible in egui (e.g. `egui_commonmark`), but it needs care for
  long transcripts. **GPUI** (Zed's toolkit) is what some native agent apps are built on and handles
  large, fast-updating text well, but it is less mature as a library and pins to git revisions. Next
  step: build a small prototype of the transcript + composer in egui and judge it; switch to GPUI only
  if egui can't stay smooth.
* **Phone:** Flutter screens over the Kotlin engine, as now.

## 7. Next steps

1. Build file transfer, steps 1 to 4 above. The first test is PC ↔ Compaq, then the phone.
2. In parallel, UI research done properly: screenshots of the Claude Code desktop and mobile screens
   he uses every day, Codex mobile, and Happy, side by side, and a first set of Talkee screens
   (sessions list, session view, composer with attachments, approvals, devices, inbox) for him to
   react to before any agent code.
3. Then the agent phases in `AGENT-ENVIRONMENT.md`, with attachments using the file transfer from day one.
