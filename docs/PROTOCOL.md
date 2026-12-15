# Talkee wire protocol

This document is the contract. It is written down **once**, here, and implemented
twice: in Rust on the PC (`rust/talkee-proto`, `rust/talkee-crypto`) and in Kotlin on the
phone (`app/android/.../talkee_app`). The
alternative is discovering that two implementations disagree, in the field, in the
shape of audio that sounds fine but clips.

The Rust types live in `rust/talkee-proto`. Anything stated here that the code does
not do is a bug in the code. The cryptographic construction is stated in full in
`rust/talkee-crypto`, including known-answer vectors, so a second implementation can
be checked rather than trusted.

## What is being protected

A phone microphone on a desktop is a device anyone else on the same network would
like to write to, because Zoom, Discord and OBS read it as a live microphone. Three
properties are therefore part of the protocol rather than of any one implementation:

* **Only the holder of the pairing key can make the desktop hear anything.** A host
  in its default mode drops every audio datagram that is not authenticated, before
  it looks at the audio at all.
* **The key never crosses the wire.** It is transferred once, out of band, in a QR
  code, and afterwards only proved.
* **A recorded datagram is worthless.** Payloads are AEAD-sealed and a frame whose
  sequence number is not ahead of the highest already authenticated is discarded.

## Versioning

`PROTOCOL_VERSION` is a single byte in every audio header, and is exchanged in
`HELLO`. It is bumped for any change that is not backwards compatible. A peer that
receives a version it does not speak **drops the datagram**; it does not attempt a
best-effort parse. The failure mode of guessing is garbage audio, which is far
harder to diagnose than silence.

It is still `1`: the Opus tag (`format = 2`) and the `ENCRYPTED` flag were added
without a bump because an older peer already rejects both through rules it has — an
unknown sample format tag is refused, and an encrypted frame's `payload_len` cannot
equal the plaintext length its other fields imply. Compatibility was preserved by
the existing rules, and inventing a new version would have cut the phone app off for
no gain.

Unknown *flag bits* must be ignored. Unknown *sample format tags* must not be.

## Transport

| Channel | Protocol | Port | Notes |
|---|---|---|---|
| Audio | UDP | 47801 | One frame per datagram. No retransmission |
| Control | TCP | 47800 | Newline-delimited JSON. Carries the pairing handshake |
| Discovery | mDNS | — | `_talkee._tcp.local.` SRV port = control, TXT `ap` = audio |

UDP for audio because a late packet is worthless. An audio frame that arrives after
its deadline must be discarded, not queued — retransmitting it only adds latency to
the frames behind it. This is why the design carries `seq` and infers loss rather
than leaning on TCP.

Discovery is **discovery, not authorisation**. An mDNS advertisement says a host
exists so a user does not have to type an address; it grants nothing. A host may be
advertised and still refuse every datagram until a pairing verifies.
## Audio datagram

A fixed **24-byte** header, little-endian throughout, followed by the payload.
The header size is fixed so that the payload encoding can change without changing
the framing — which is exactly what happened when Opus and encryption arrived.

| Offset | Size | Field | Type | Meaning |
|---|---|---|---|---|
| 0 | 2 | `magic` | u16 le | Always `0x4B54`, which renders on the wire as ASCII `TK` |
| 2 | 1 | `version` | u8 | `PROTOCOL_VERSION` |
| 3 | 1 | `flags` | u8 | Bitfield, below |
| 4 | 4 | `seq` | u32 le | Monotonic per sender, wraps |
| 8 | 4 | `ts_ms` | u32 le | Sender's monotonic clock, milliseconds |
| 12 | 4 | `sample_rate` | u32 le | Hz |
| 16 | 2 | `samples` | u16 le | Frames **per channel** in this payload |
| 18 | 1 | `channels` | u8 | Interleaved channel count, must be non-zero |
| 19 | 1 | `format` | u8 | `0` = i16 le, `1` = f32 le, `2` = Opus |
| 20 | 4 | `payload_len` | u32 le | Bytes following the header |

`payload_len` counts the bytes **after** the header, not the plaintext. When
`ENCRYPTED` is set those bytes are `[12-byte nonce][ciphertext][16-byte tag]`, so the
declared length is the plaintext length plus 28, and the plaintext length is what
`samples`, `channels` and `format` imply. Both ends derive the same number from the
same fields, which is what turns a lying `payload_len` into a rejected datagram
rather than an out-of-bounds read.

### Validation rules

A receiver **must** reject a datagram when:

* it is shorter than 24 bytes;
* `magic` is wrong — this is how we ignore unrelated traffic on the port;
* `version` is not ours;
* `channels` or `sample_rate` is zero;
* `format` is a tag we do not know;
* `channels` exceeds 2 for Opus — this protocol carries mono or stereo audio;
* `payload_len` exceeds `MAX_PAYLOAD_LEN` (8 KiB);
* for a PCM format, `payload_len` is not exactly
  `samples × channels × bytes_per_sample` (plus 28 when `ENCRYPTED` is set);
* for Opus, `payload_len` is zero, or (when `ENCRYPTED` is set) smaller than 29 —
  a nonce, a tag and at least one byte of packet.

A payload that is *shorter* than `samples` claims is not rejected: it is decoded
as far as the bytes go and then stops. A truncated datagram should degrade, not
crash the stream.

### Flag bits

| Bit | Name | Meaning |
|---|---|---|
| 0 | `FEC` | Payload carries Opus in-band FEC |
| 1 | `DTX` | Encoder was in discontinuous transmission |
| 2 | `SILENCE` | Sender deliberately sent this as no-voice |
| 3 | `REDUNDANT` | Duplicate of an earlier frame, for loss resilience |
| 4 | `ENCRYPTED` | Payload is `[12-byte nonce][ciphertext][16-byte tag]`, AES-256-GCM |
### Sequence numbers and loss

`seq` increments by one per frame. Receivers infer loss from gaps rather than
being told:

| Condition | Interpretation | Action |
|---|---|---|
| First datagram seen | Session start | Establish baseline |
| `seq == expected` | On time | Accept |
| `expected < seq ≤ expected + 1000` | Lost `seq - expected` frames | Accept, bill the loss |
| `seq > expected + 1000` | Sender restarted | Resync, clear the buffer, **do not** bill 1000+ as loss |
| `seq < expected` | Duplicate or reordered | Discard, count as `late` |

The 1000-frame threshold (10 seconds at 10 ms frames) exists because a
reconnection would otherwise poison the loss statistic with a nonsense number and
make the health line useless.

All comparisons use **wrapping** arithmetic, so a sender that runs long enough to
wrap from `u32::MAX` to `0` is seen as on time rather than as a four-billion-frame
gap.

The replay rule for encrypted audio is **stricter**: see
[Sealed audio payload](#sealed-audio-payload). It is not a window, and it
does not use `expected`.

### Raw PCM payload, `format = 0` and `format = 1`

Raw interleaved PCM. At 48 kHz mono f32 that is **~1.6 Mbps**, which is fine on a
LAN and indefensible over anything else. That number is the entire argument for the
Opus tag.

Multi-channel payloads are averaged down to mono on receipt. Averaging rather than
taking channel 0 is deliberate: a stereo stream with one dead channel still
produces usable audio.

### Opus payload, `format = 2`

One Opus packet per datagram, encoded by the sender at the requested sample rate
(48 kHz), channels (1) and frame duration (10 ms), targeting 64 kbps.

* `samples` is the number of frames per channel the packet **decodes to** — 480 at
  48 kHz for a 10 ms frame. A receiver knows how much audio to expect before it
  decodes anything, which is what lets a decoder size its output buffer once.
* `payload_len` is the length of the packet. It cannot be derived from `samples`,
  because Opus is variable rate, so it is carried in the header and range-checked
  instead.
* An empty payload is invalid. Packet loss concealment is signalled by the *absence*
  of a datagram, never by an empty packet: a zero-length packet is a bug, and
  silently treating it as a lost frame would hide that bug.
* `FEC` means the packet carries in-band forward error correction for the previous
  frame, `DTX` means the encoder was in discontinuous transmission and the packet is
  a comfort-noise marker, and `REDUNDANT` means this is a duplicate of an earlier
  frame sent to survive loss. None of the three changes how a packet is parsed.
### Sealed audio payload

With `ENCRYPTED` set the payload is `[12-byte nonce][ciphertext][16-byte tag]`:
AES-256-GCM, authenticated with the 24-byte header as associated data, encrypted
with the session key from the pairing handshake. Nothing about the audio is in the
clear, and **nothing about the header is malleable**: sample rate, channel count,
format, flags, `seq` and the length itself are all authenticated, so a frame cannot
be relabelled in flight.

#### The nonce

```text
byte  0      direction: 0 = phone -> desktop, 1 = desktop -> phone
bytes 1..5   seq, little-endian u32
bytes 5..12  zero
```

Twelve bytes is the size GCM is fastest and best analysed at. A GCM nonce needs
uniqueness, not unpredictability, and under a session key the pair
`(direction, seq)` is unique by construction.

#### The session key

| Value | Construction |
|---|---|
| session id | 4 random bytes, chosen by the **sender**, sent in `PAIR` as 8 hex characters |
| session key | `HMAC-SHA256(psk, "talkee-session-v1" ‖ session_id)` |

There is a per-session key because "the nonce is just `seq`" is only safe if `seq`
never repeats under one key, and it does repeat: a phone that restarts begins again
at zero, while a stored pairing key does not change. Reusing a GCM nonce under one
key leaks the XOR of two plaintexts *and* allows tag forgery, so the session key is
what makes the cheap nonce legitimate. The domain separator keeps this HMAC from
ever being interchangeable with the pairing proof.

#### The replay rule

A receiver **must** drop a frame whose `seq` is not greater than the highest it has
already authenticated (wrapping comparison, for a session that runs for months).

This is not a replay *window*. A window would have to be sized, tested and justified,
and the reason it is unnecessary is in the product: audio that arrives after a newer
frame has already been played is worthless, so a reordered frame is dropped anyway.
The rule has three consequences worth stating plainly:

* the high-water mark advances **only after the tag verifies**, so a forged frame
  cannot push it forward and silence the real sender;
* a new `PAIR` installs a new session with a fresh key and a reset high-water mark,
  which is how a phone that reconnected at `seq = 0` is heard at all;
* the receiver applies the rule before it does any cryptography *except* that it
  must authenticate first if the nonce does not match the one it would have derived —
  there is only one nonce per `(direction, seq)`, so a mismatch is refused outright.

Sealed frames are accepted from any source address. The address is not the access
control — the tag is — and pinning it would break a phone that roams between Wi-Fi
and its own hotspot.

#### Known-answer vector

For `psk = 00 01 .. 1f`, `nonce = 00 01 .. 1f` and `session_id = 01 02 03 04`:

```text
proof       = 8cd6e1b4ba154c4521f0de5d302208a1f10478bf708bcae98038aeb5b1c60593
session key = acbcb7a70f5e3ba04af029614c9d5959ab97d297fc807264dc30e6f4d3b9af49
```

The session key is never sent; the vector is published so that a second
implementation can prove it derives the same key rather than assuming it does.
## Control channel

Newline-delimited JSON over TCP, port 47800. `type` is the discriminant and matches
the enum in `talkee-proto::ControlMsg`. One JSON object per line, `\n` terminated,
UTF-8, and **at most 4096 bytes** — a peer that sends bytes without ever sending a
newline is refused rather than buffered, because the alternative is unbounded memory
growth on a connection we are holding open on purpose.

```json
{"type":"HELLO","ver":1,"dev_id":"...","name":"Pixel 8","caps":["aes-gcm","opus"]}
{"type":"CHALLENGE","nonce":"<32 random bytes, hex>"}
{"type":"PAIR","proof":"<HMAC-SHA256(psk, nonce ‖ session), hex>","session":"<4 random bytes, hex>"}
{"type":"CONFIG","sample_rate":48000,"channels":1,"format":2,"frame_ms":10,
 "bitrate":64000,"fec":true,"source":"unprocessed"}
{"type":"REJECTED","reason":"the pairing proof did not verify against this host key"}
{"type":"START"}
{"type":"STOP"}
{"type":"PING","ts":12345}
{"type":"STATS","frames_sent":41230,"frames_dropped":0,"battery_pct":78}
```

An unknown `type` is a hard error, not a silent skip: a newer peer speaking a
message we do not understand is a version mismatch, and pretending otherwise
would let the two sides diverge silently.

`REJECTED` exists so that a wrong key reads as a refusal rather than a timeout. It
is sent before the connection closes, and its `reason` never contains key material.

`START` and `STOP` control the phone's capture loop; they do not gate the desktop,
which accepts any sealed frame whose sequence number is ahead of what it has seen.
`PING` is echoed with the same `ts`. A host that itself sends `PING` must not also
answer its own echo, or two peers will ping each other until one of them is closed —
the reference implementation ignores a `PING` whose `ts` it has just echoed.

### Dictation

```json
{"type":"DICTATE_STATE","id":0,"phase":"idle"}
{"type":"DICTATE_START","id":7}
{"type":"DICTATE_STOP","id":7}
{"type":"DICTATE_CANCEL","id":7}
{"type":"DICTATE_STATE","id":7,"phase":"done","text":"Meet at 6 at the office."}
{"type":"DICTATE_STATE","id":7,"phase":"failed","error":"No speech was heard"}
```

The phone's hold-to-talk button. While a dictation records, the desktop collects the
phone's processed audio (after echo cancellation and noise suppression) instead of
playing it into the virtual cable, transcribes it, and types the text where its own
cursor is.

* The desktop sends `DICTATE_STATE` with phase `idle` as soon as the phone connects.
  That is how a phone learns the desktop can dictate, and a phone sends `DICTATE_*`
  only after receiving one, because an older desktop treats an unknown type as an error.
  An older phone simply ignores `DICTATE_STATE`.
* `id` is chosen by the phone and echoed back for its own dictations; `0` marks one
  started on the desktop (its Ctrl+Win hotkey), which is reported too, so the phone can
  show the words.
* `phase` is `idle`, `recording`, `transcribing`, `done` (with `text`), or `failed`
  (with `error`). `text` is shortened to 1,800 bytes, so the line stays under the 4,096
  byte limit even when JSON escaping doubles it; the desktop typed all of it.
* `DICTATE_CONFIG` carries the desktop's dictation settings to the phone, with the first
  `DICTATE_STATE` and whenever they change (on the phone, in the desktop window, or in the
  files): `{"type":"DICTATE_CONFIG","enabled":true,"cleanup":true,"vocabulary":["Compaq"],
  "used_seconds":125,"limit_seconds":3600}`. The vocabulary is cut to 2,500 bytes so the line
  fits; the usage fields are absent until the relay has reported them.
* `DICTATE_CONFIGURE` is the phone asking for a change; fields left out are left alone and
  `vocabulary` replaces the whole list: `{"type":"DICTATE_CONFIGURE","cleanup":false}`. The
  desktop owns the settings and answers with a new `DICTATE_CONFIG`.
* A dictation records even while muted: the mute keeps audio out of the call, and a
  dictation never reaches the call either. The phone keeps streaming for 250 ms after
  the button comes up before sending `DICTATE_STOP`, so the last word arrives.

## Pairing

The desktop generates a 32-byte key from the OS random number generator and shows it
once as a QR code / deep link:

```
talkee://pair?v=1&h=192.168.1.42&p=47800&fpid=66687aad&name=DESKTOP&k=<base64url>
```

| Parameter | Required | Meaning |
|---|---|---|
| `v` | yes | Link format version. `1`. Independent of `PROTOCOL_VERSION`: this is an artefact handed between apps, not a wire format |
| `h` | yes | Host address or DNS name: digits, letters, `.`, `-`, `:`, `[`, `]`, `_` |
| `p` | yes | Control port. Audio is `p + 1` by convention; a sender with an explicit `--to` overrides it |
| `fpid` | yes | The host's fingerprint: 8 to 64 hex characters. The reference host publishes the first 4 bytes of `SHA-256(key)` |
| `name` | yes | Human-readable host name, 1-64 bytes, percent-encoded, printable ASCII only |
| `k` | yes | The 32-byte key, base64url, RFC 4648 §5, unpadded |

Strictness, and why:

* a **repeated** parameter is an error, never "last one wins". Two parsers
disagreeing about which `k` is real is a pairing failure that presents as a wrong
key, and an attacker who can smuggle one past a lenient parser wins;
* `k` must decode to exactly 32 bytes, and must be **canonical** base64url — a
final symbol with non-zero unused bits is rejected, because two encodings of the
same key is a fingerprint-comparison bug waiting to happen;
* `name` is restricted to printable ASCII so that a hostile link cannot inject
terminal escape sequences into the console or the UI that displays it;
* unknown parameters are ignored, so a newer host can add fields without breaking an
older phone;
* nothing in the parser may panic: a link arrives from a QR code that somebody else
may have printed.
### The handshake, in order

```text
phone                                     desktop
  |  TCP connect to h:p                     |
  |  HELLO{ver, dev_id, name, caps}  -----> |
  |  <-----  CHALLENGE{nonce}                |  32 fresh random bytes
  |  PAIR{proof, session}  ----------------> |
  |               (verify)                   |
  |  <-----  CONFIG{...}                     |  accepted: the session is installed
  |  <-----  REJECTED{reason}                |  refused: the connection closes
  |  audio datagrams (sealed)  ----------->  |
```

* The **receiver** picks the challenge, for every connection. A peer that supplied
  its own nonce could answer one it had already seen answered.
* The **sender** picks the session id, at random, for every stream. It is the one
  that must promise never to reuse a nonce, and it can only promise that about a
  value it owns.
* The proof is `HMAC-SHA256(psk, "talkee-pair-v1" ‖ nonce ‖ session_id)`, over the
  challenge's **raw 32 bytes**, not over its hex text. Two implementations
  disagreeing about that is how a phone and a desktop end up unable to pair for no
  visible reason, which is why the known-answer vector above exists.
* The session is installed only after the proof verifies. Before that, a peer has no
  influence on the audio path at all: an unauthenticated datagram is counted and
  dropped, and cannot even reach the jitter buffer.
* The session lives as long as the control connection. Closing it — including the
  phone's process exiting — drops the session, so a phone that goes away stops being
  able to inject frames rather than merely stopping of its own accord. A phone that
  reconnects pairs again, with a new session id.

### Key handling

* `k` is shown in the pairing QR code and nowhere else. The key belongs to the machine, not the
  process: the desktop stores it with Windows DPAPI (`%APPDATA%\Talkee\pairing.dat`, see
  `rust/talkee-store`) and the phone stores the link with an Android Keystore key, so a phone pairs
  once. It is never written to a plain config file.
* Anything that prints a key prints a redacted form. Both the `Debug` and `Display`
  of the key type in `talkee-crypto` print the fingerprint and not the key, and
  nothing in the pairing path echoes an input that contains one.
* `fpid` is a short, non-public-in-meaning digest of the key (4 bytes of SHA-256) so
  a phone can recognise a host it has paired with before. It is published in the
  link, where it costs an attacker 2^32 work per candidate key to invert — and a
  candidate that matches is a key they would have had to guess outright.

### Plaintext is refused by default

The desktop app accepts only sealed audio from a paired phone. `talkee-app --no-pairing` turns that
off, and the startup log says so, because its failure mode is a stranger on the same network
speaking through your microphone.

The developer receiver `talkee host` is the other way round: plaintext by default, so it can be used
for measurement with nothing to set up, and `--secure` (or `--key`) to make it pair like the app.

The phone never sends unsealed audio. Until it has scanned a code it keeps the microphone closed and
sends nothing; after that it streams only to the PC it paired with. Plaintext on the wire therefore
only ever comes from `talkee send`.

A pairing link reaches the phone only through its own camera. Release builds ignore a link handed to
the app by another app, because that would let it point the microphone at a PC of its choosing.

## Device mesh (TCP 47810)

Device to device, separate from the microphone link: a PC and a server running `talkeed` today,
phones later. Implemented in `rust/talkee-mesh`.

**One key per pair.** `talkeed pair` makes a fresh 32-byte key, keeps it as an *invite* (single use,
15 minutes), and prints it in an ordinary `talkee://pair?...` link with `p=47810`. The first device
to complete the handshake with it and send `pair.complete` becomes a peer; the invite is gone, and
its key with it: the answer carries a **new** key for the pair, made then and sent only inside the
encrypted link, so a link left in scrollback or a chat is worth nothing once used.
Forgetting a peer deletes its key, so it is locked out at once and nothing else is.

**Handshake**, JSON lines in the clear (nothing secret in them):

```
dialer   -> {"t":"MESH_HELLO","v":1,"fp":"<key fingerprint>","nonce":"<32 bytes, hex>"}
listener -> {"t":"MESH_CHALLENGE","nonce":"<32 bytes, hex>","proof":"<hex>"}   or MESH_DENY
dialer   -> {"t":"MESH_PROOF","proof":"<hex>"}
```

With `Nd`, `Nl` the dialer's and listener's nonces (raw bytes):

* listener proof = HMAC-SHA256(key, `"talkee-mesh-listener-v1"` ‖ Nd ‖ Nl)
* dialer proof = HMAC-SHA256(key, `"talkee-mesh-dialer-v1"` ‖ Nd ‖ Nl)
* link key = HMAC-SHA256(key, `"talkee-mesh-link-v1"` ‖ Nd ‖ Nl)

Both sides prove the key, under different labels, so a proof cannot be reflected. The link key is new
for every connection. An unknown key and an expired invite get the same `MESH_DENY`.

**Frames:** `[length u32 BE][seq u32 LE][nonce ‖ ciphertext ‖ tag]`, at most 1 MiB, AES-256-GCM under
the link key with the audio path's nonce layout (direction bit 0 dialer→listener, 1 back), `seq` as
associated data, starting at 0 and rising by one in each direction.

**Messages:** a request `{"id":1,"op":"device.info","body":...}` gets
`{"id":1,"ok":true,"body":...}` or `{"id":1,"ok":false,"error":"..."}`. A connection made with an
invite may only send `pair.complete` (body: the dialer's device; answer:
`{"device": <the listener's>, "key": "<new pair key, base64url>"}`). Every node
answers `device.info`, `peers.list` (never keys) and `ping`; `talkeed` adds `system.status`.

**Pair once, join the mesh.** When a device joins any member, that member makes a fresh key for
the newcomer and each of its other peers. It hands the newcomer's half over in the `pair.complete`
answer (`"introductions": [...]`, each `{"id","name","kind","caps","key","addr","alt_addrs"}`) and
queues the other half for each peer. Queued introductions are delivered with `mesh.introduce`
(`{"introductions": [...]}`) when the peer is reachable, or collected by the peer with `mesh.sync`
(body: the caller's device, so the answerer also learns its current addresses; answer:
`{"device": ..., "introductions": [...]}`). Every listening node syncs with its peers every minute.
One key per pair still holds, and the introducer is the only third party that ever knew it. A
device that already had a key for that peer keeps the old one as a fallback, so a pair where only one
side has heard of the new key still connects.

**Relay.** `mesh.relay` (`{"to": "<peer id>", "op": "...", "body": ...}`) asks a member to make one
call to one of its own peers and return the answer: how a phone on Wi-Fi reaches a server only the PC
can see. `mesh.*` and `pair.*` cannot be relayed, and relays do not chain. The target sees the call
as coming from the relaying device. Callers try every address directly (1.5 s each), then each other
peer as a relay.

**Away from home.** A listening device reports every address it has in its device's `addrs`
(private LAN first, then Tailscale's 100.64.0.0/10; container and VM bridges left out), and peers try
them in turn, so two devices on Tailscale reach each other anywhere. There is no Talkee-run internet
relay yet.

A device is `{"id":"<32 hex>","name":"...","kind":"pc"|"phone"|"server","caps":[...],
"version":"...","os":"...","addrs":["host:port",...]}`, with capabilities `mic`, `dictate`, `type-at-cursor`, `agents`,
`files`. Keys are kept in `mesh.dat` (DPAPI on Windows; mode 0600 under `~/.config/talkee` on Linux).

**Files.** Any device sends a file to any paired device with four requests (implemented in
`talkee-mesh/src/files.rs`; the phone's sender is `MeshFiles.kt`):

```
files.offer  {xfer, name, size, sha256, from}  -> {accept: true, offset} | {accept: false, reason}
files.chunk  {xfer, offset, data}               -> {offset}          (data: base64, at most 512 KiB)
files.done   {xfer}                             -> {name, path}      (after the SHA-256 matches)
files.cancel {xfer}                             -> {}
```

`xfer` is 32 hex: the first 16 bytes of SHA-256(`"talkee-xfer-v1"` ‖ file sha256 hex ‖ name), so
the same file sent again has the same id. `offset` in the offer's answer is how much of that
transfer the receiver already holds (a part file `.<sender id[..8]>-<xfer>.talkee-part` in its
inbox folder), so a dropped link resumes. A chunk at the wrong offset is not written; the answer
says where to continue. The file is renamed into place only once the hash matches, under a plain
file name (no path, no reserved names) that does not overwrite an existing file (`name (2).ext`).
Parts nobody touched for a day are deleted. `from` is the sender's own name: through a relay the
caller is the relaying device, and the receiver records "phone (through pc)". Chunks go through
`mesh.relay` like any request (base64 of 512 KiB is about 700 KB, inside the frame limit even when
wrapped). Received files are listed in `inbox.jsonl` in the device's config folder. They land in
`Downloads\Talkee` on a PC and `~/Talkee/inbox` on a server; the default size limit is 4 GiB. 

A phone dials and never listens, so a file for a phone is not offered: the sender keeps it waiting
(a record in `outbox/<phone id>/<xfer>.json` in its config folder, pointing at the file; nothing is
copied) and the phone collects it when it connects (on opening the app, and once a minute while its
service runs):

```
files.waiting {for?}               -> [{xfer, name, size, sha256, from, at}]   (never the sender's path)
files.read    {for?, xfer, offset} -> {data}                                  (base64, at most 512 KiB)
files.taken   {for?, xfer}         -> {}                                      (after the phone checked the hash)
```

`for` is the phone's own id: through a relay the caller is the relaying device, so the phone names
whose queue it means (every peer belongs to the same owner). A record is dropped after a week, or as
soon as its file has gone or changed size. The phone saves into Download/Talkee (MediaStore; on
Android 8 and 9, the app's own folder).

**Clipboard.** Text onto another device's clipboard (`talkee-mesh/src/clip.rs`; the phone's side is
`MeshClip` in `MeshFiles.kt` and `PhoneInbox.kt`):

```
clip.put     {text, from}  -> {}                       (text: at most 256 KiB of UTF-8)
clip.waiting {for?}        -> {text, from, at} | null  (text kept for a phone)
clip.taken   {for?}        -> {}
```

A PC puts the text on its clipboard and shows a notification; a server keeps it in
`clipboard.txt` in its config folder (`talkeed clip` prints it). Text for a phone waits on the
sender (`outbox/<phone id>/clip.json`, only the latest, for a day) and the phone collects it with
its files.

**Shared folders.** Take files from another device instead of waiting for it to send them
(`talkee-mesh/src/share.rs`; the phone's side is `MeshShare.kt`):

```
share.list {path}          -> [{name, dir, size, modified}]   ("" lists the shared folders)
share.read {path, offset}  -> {data, size}                    (data: base64, at most 512 KiB)
```

A device shares only folders its owner chose (`shares.json` in its config folder: `talkee mesh
share <folder>`, `talkeed share <folder>`, or *Share a folder* in the PC window), plus its own
inbox, always shared as `Talkee`. Paths on the wire are `<share>/<sub>/<file>`, resolved under that
share's folder and checked to still be inside it after links are followed; `..`, absolute paths
and drive letters are refused. Hidden files and half-received `.talkee-part` files are not
listed. The taker writes a part file and carries on from its length when run again.

**Agents.** Coding agents on a device with the `agents` capability (`talkee-agents`; the PC app
and `talkeed` both serve it). Each turn runs the agent's headless mode in the session's folder
(`claude -p --output-format stream-json`, `codex exec --json`), with the prompt on stdin; the next
turn resumes the agent's own conversation. What it prints becomes one set of events, kept in
`<config>/agents/<id>/events.jsonl`:

```
agents.list                                -> [{id, name, version}]
agents.sessions                            -> [{id, agent, cwd, title, mode, status, last, ...}]
agents.start  {agent, cwd, prompt, mode?}  -> {id}            mode: read_only (default) | ask | edit
agents.send   {id, prompt, mode?}          -> {}              refused while a turn runs
agents.events {id, after}                  -> {events, more, session}
agents.stop   {id}                         -> {}
agents.approve {id, rid, allow}            -> {}              answers a question (mode ask)
agents.attention                           -> [{id, name, title, status, updated, last, from, pending}]
                                              sessions asking, working or changed in 10 minutes;
                                              the phone asks every 20 s in the background
```

Mode `ask` (Claude Code): Talkee starts Claude with `--permission-prompt-tool
mcp__talkee__approve` and a one-tool MCP server (the Talkee program itself, hidden argument
`--approval-mcp` / `approval-mcp`). When Claude wants to do more than read, that server writes the
question into the session folder and waits; `agents.events` lists it under `pending: [{rid, tool,
detail, at}]` until a device answers with `agents.approve`. No answer in 30 minutes is a no.

Codex in mode `ask` runs as `codex app-server` (JSON-RPC on stdin/stdout) instead of `codex exec`:
a read-only sandbox with approval policy `untrusted`. Its `item/commandExecution/requestApproval`
and `item/fileChange/requestApproval` requests become the same `pending` questions, and the answer
goes back as `accept` or `decline`. A later turn resumes the thread with `thread/resume`.

Events: `user {text, from}`, `text {text}`, `tool {id, name, detail}`, `tool_done {id, ok,
output}`, `denied {what}`, `note {text}`, `done {cost_usd?}`, `failed {message}`, each with
`seq` (from 1) and `at`. A headless turn has no one to ask, so anything beyond the mode is refused
and reported as `denied`; sending the next message with `mode: edit` allows edits from then on.

**Finding a peer again.** Every mesh node advertises `_talkee-mesh._tcp.local.` (separate from the
microphone's `_talkee._tcp`) with the SRV port = the mesh port and TXT records `id` (32 hex device
id), `n` (name, at most 100 bytes), `k` (`pc`/`phone`/`server`), `v` (mesh version). No key and no
key fingerprint is published; the id is a label, and whoever answers at an address still has to
prove the pair's key in the handshake. Only LAN-reachable addresses are advertised (not
link-local, WSL or Tailscale).
A dialler tries the saved address first. If that fails it browses for about 2 s for a service whose
`id` is the peer's, dials its addresses, and on success saves the new address in `mesh.dat`
(`node::connect_peer_with`; the mDNS resolver is injected, so `talkee-mesh` has no discovery code).
Across subnets or a VPN, where multicast does not travel, set the address by hand:
`talkee mesh set-addr <who> <host[:port]>` (a Tailscale name or fixed IP; port defaults to 47810).
`talkee mesh discover` lists the nodes currently advertising.

## What is deliberately *not* here

* **No session resumption without a handshake.** A pairing is a fresh challenge and
a fresh session id every time. There is no ticket to steal, and a stored key does
not by itself let a recorder inject frames.
* **No replay window.** Sealed audio is accepted strictly forward. A frame that has
been overtaken is worthless, so the simpler rule is also the better one.
* **No key derivation from user input.** The link carries 256 bits of OS entropy or
nothing.
* **No silent downgrade for a paired phone.** A phone holding a pairing that cannot reach its PC
retries and says so; it never falls back to sending unsealed audio to whatever host it finds.
* **No forward secrecy.** The key is a long-lived shared secret, so a device that is
compromised *and* was recording earlier traffic can decrypt it. Closing that would
need a Diffie-Hellman exchange, which needs an authenticated channel to run over —
the deep link is that channel, and building an ephemeral exchange on top of it is a
larger piece of work than this milestone. It is written down here so nobody assumes
it was overlooked.
