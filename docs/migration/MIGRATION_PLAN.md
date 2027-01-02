# XDM → Tauri migration plan (macOS first, Windows second)

Source analysed: https://github.com/subhra74/xdm (Xtreme Download Manager 7.2.11, Java 11 + Swing, commit `29153d1`).
Date: 2027-01-01. Status: plan only, nothing implemented.

---

## 0. Decisions needed before any code (with my default)

| # | Decision | Default I recommend | Why it matters |
|---|---|---|---|
| D1 | **Licence** | **Decided 2027-01-01: GPL-3.0-or-later** (`LICENSE`, README credit to XDM, a "Ported from XDM" header in each ported file). XDM's GPL has no version limit, so GPL-2.0 §9 allows version 3, which Apache-2.0 dependencies (Tauri's `tao`, rustls's `aws-lc-sys`) need; `cargo deny check licenses` (deny.toml) checks every dependency. Originally: keep it **GPL‑2.0** (the "or later" status is unclear: the LICENSE file is plain GPLv2 and only one source file carries an "or later" header). Publish the new app's source. | Porting XDM's algorithms and logic makes the new app a derivative work. If you want closed source, **this plan does not apply**: you would need a clean-room build that doesn't read XDM's code. |
| D2 | **Name and branding** | New name and icons. Don't ship as "XDM" or "Xtreme Download Manager". | The XDM name, icons, store listings and Chrome extension IDs belong to the original author. |
| D3 | **Distribution** | Developer ID–signed, notarized DMG plus a Homebrew cask. **Not the Mac App Store.** | The App Store sandbox blocks writing native-messaging manifests into other browsers' folders and running helper binaries (ffmpeg, yt-dlp). GPL also conflicts with App Store terms. |
| D4 | **Browser extension** | Ship **your own MV3 extension** and a new protocol. **Chrome and Firefox first** (decided 2027-01-02); Edge, Brave, Vivaldi and Opera come later from the same Chromium build. | Chrome finished removing MV2 extensions from its Web Store in August 2026, and you can't update the original extension IDs anyway. With that, there's no reason to keep the old wire protocol. |
| D5 | **Safari** | Out of scope for v1. | It needs a separate Xcode Safari Web Extension target and App Store distribution for the extension. |
| D6 | **Video sites** | Hand every site-specific extraction to **yt-dlp**. Drop XDM's hand-written YouTube, Facebook, Vimeo and Instagram sniffers. | Those sniffers are from 2017–2020 and almost certainly broken. yt-dlp is maintained daily. |
| D7 | **Frontend stack** | React + TypeScript + Vite, with TanStack Table/Virtual, Zustand, Radix/shadcn and i18next. | Largest ecosystem for data-table-heavy UI. Svelte or Solid would also work; the estimates barely change. |
| D8 | **Linux** | Out of scope. The architecture keeps it possible later. | Keeps the platform layer to two implementations. |
| D9 | **Minimum macOS and Intel support** | macOS 14+, shipped as a **universal binary** (arm64 + x86_64). | macOS 27 runs on Apple silicon only, so Intel Macs stop at macOS 26. Intel users still exist, and a universal build costs little. Going arm64-only would save a bit of test effort. |

---

## 1. What exists today (analysis summary)

### 1.1 Size and shape
- **34,376 lines of Java** in 194 files. Core is about 19k lines; the UI (`ui/components`, `laf`, `res`) is about 15k.
- **No real tests.** `AppTest.java` is a 38-line placeholder, and surefire is configured with `skipTests=true`. CI only runs `mvn package` on Ubuntu, with no signing or packaging.
- Dependencies: commons-net (FTP), xz, json-simple, and JNA (used only to write the Windows registry).
- Extras in the repo: a Chrome extension and a Firefox extension (both MV2), a Go native-messaging host (builds on **Windows only**), 25 translations (327 keys each), and 37 icons at 3 densities (only xxhdpi is used).

### 1.2 Architecture (as found)
```
Browser ext (MV2) ──native messaging──► Go host ──HTTP POST──► 127.0.0.1:9614 (Java, unauthenticated)
                                             ▲ polls ~/.xdman/settings.json every 1 s

XDMApp (1,404 lines; god object: core facade AND UI controller, constructs Swing windows)
 ├─ Downloaders: Http / Ftp / Hls / Dash(=2 URLs + ffmpeg mux) / Hds   (share SegmentDownloader)
 ├─ QueueManager + QueueScheduler (thread polls every ~1 s, keep-awake ping)
 ├─ Config (~60 fields, ~/.xdman/config.txt, key:value)
 ├─ downloads.txt (custom line format), per-download metadata + state.txt
 ├─ CredentialManager (~/.xdman/.credentials, base64 only, NOT encrypted)
 ├─ BrowserMonitor/MonitoringSession (HTTP server on 9614, also the single-instance lock)
 ├─ Preview server (/preview/*: ffmpeg transcodes partial files to WebM)
 └─ Media: ffmpeg + youtube-dl, downloaded at runtime over plain HTTP from sourceforge, no checksum
```

### 1.3 The download engine (the part most worth porting faithfully)
- `SegmentDownloader`: the first connection learns the file size. After that, it keeps splitting **the largest remaining segment in half** while connections are below `maxSegments`, provided the remainder is at least `minSegmentSize` (256 KB by default). When a segment finishes, it absorbs the next *untouched* segment ("needy chunk merge") and retries failed segments.
- Each segment is written to its **own temp file**, then `assemble()` joins them into the output. That costs extra I/O equal to the full file size, plus double the disk space.
- Resume data lives in `state.txt`: length, downloaded bytes, segments (id, length, offset, downloaded) and Last-Modified. On resume, `HttpChannel` only requires a 206 response and a matching segment length. Last-Modified is used just to stamp the finished file's date, and **there is no ETag or If-Range check**. A file replaced on the server by one of the same size would resume into a mix of old and new bytes.
- The speed limit works by sleeping threads inside `SegmentImpl`.
- `XDMHttpClient` is a hand-written socket HTTP/1.1 client with a keep-alive cache. `JavaHttpClient` (HttpURLConnection) is the fallback.
- HLS: a custom playlist parser (STREAM-INF, BYTERANGE, MEDIA-SEQUENCE, KEY) with AES-128-CBC decryption.
- "DASH" isn't MPD parsing. It downloads **two separately sniffed URLs** (audio T1 and video T2) in segments, then muxes them with ffmpeg.
- HDS: Adobe F4M/F4F (Flash era, 820 + 713 lines).

### 1.4 UI
About **23 real windows or pages** across 55 files:
- Main window: toolbar, category sidebar, tabs, search, sort, queue filter, table and menus.
- Settings: 2,533 lines, 6 sections, about 70 controls.
- New download, progress window (circle plus per-segment bars), download complete.
- Video download dialog, media downloader (youtube-dl format tree), floating always-on-top video popup.
- Converter (single and batch), format picker, batch download, batch pattern, batch video.
- Properties, refresh link, about, component installer, speed limiter, tray.

The look is a custom Metal look-and-feel (dark theme, about 11 colours). There is no HiDPI code.

### 1.5 Defects and security problems to **fix, not port**
- **Trust-all TLS** is always on (`HttpContext.java:58-127`).
- **Unauthenticated localhost API**: any web page can POST `/download`, `/cmd` or `/quit` to `127.0.0.1:9614`.
- **Credentials stored as base64**, which is not encryption.
- ffmpeg and youtube-dl are **downloaded over plain HTTP without verification**, then executed.
- The proxy password is passed to youtube-dl on the command line, where other processes can see it.
- `Runtime.exec(String)` is used for the antivirus and custom commands, so paths with spaces break.
- PAC proxy support is advertised but **commented out**.
- The Go host has an inverted error check on Linux and no macOS build at all. Its parser drops values containing `:`.
- Progress updates reach Swing objects from downloader threads, not the UI thread.

---

## 2. Approach: rewrite, not incremental migration

A straight port is impossible: Tauri is Rust plus a webview and can't host Swing. An incremental "strangler" approach doesn't fit either, because `XDMApp` constructs Swing windows directly and the UI reaches into core singletons about 340 times.

**Rejected alternative: keep the Java engine as a sidecar process behind a Tauri UI.** You would ship a JRE (about 40–60 MB) and have to notarize it. You'd also have to cut a new API through a god object and still carry the trust-all TLS and the flat-file state. That's most of the cost of a rewrite with none of the benefits.

**Chosen approach:** a Rust core with a React UI in Tauri 2. Treat the Java code as a **behaviour specification**: port the segment algorithm, state machine, error codes and queue rules on purpose, and keep the 7.2.11 jar as the reference to compare against during QA.

---

## 3. Feature disposition (every feature, mapped)

Legend:
- **Port**: same behaviour, new code.
- **Replace**: the same job done by something else.
- **Redesign**: same goal, different UX or mechanism.
- **Defer**: after parity.
- **Drop**: remove. Every Drop is a recommendation and needs your approval.

Phase tags: M = Mac MVP, P = full Mac parity, W = Windows phase.

| Area | Feature (current) | Disposition | Phase | Notes |
|---|---|---|---|---|
| Engine | Multi-segment HTTP/HTTPS with dynamic splitting | **Port** (redesigned storage) | M | Write into one preallocated `.part` file with positional writes. No assembly step. |
| Engine | Resume | **Port + fix** | M | Journal in SQLite; validate with ETag / Last-Modified / If-Range. |
| Engine | Max simultaneous downloads, pending buffer | Port | M | |
| Engine | Speed limiter (global) | Port | M | Token bucket; adds a per-download limit. |
| Engine | Connection timeout, segments per download | Port | M | |
| Engine | TCP window size setting | **Drop** | – | No meaningful equivalent; the OS tunes this. |
| Engine | "Optimize network" presets | **Drop** | – | Folded into the segments setting. |
| Engine | Categories and per-category folders, force single folder | Port | M | |
| Engine | Duplicate file action | Port | M | |
| Engine | Save as / change output file, restart, delete, delete completed, delete with files | Port | M | Actions in the main window context menu (6.2) backed by the manager (2.5). |
| Engine | Temporary folder setting | **Redesign** | P | `.part` now sits in the destination folder, so the setting only applies to stream fragments (phase 3). |
| Engine | Force assemble | **Drop** | – | No assembly step any more. |
| Engine | Start download automatically (skip the new-download dialog) | Port | M | Setting in 6.5, behaviour in 2.5. |
| Engine | Quiet mode (no dialogs) | Port | M | Setting in 6.5. |
| Engine | "Ignore URL" (adds the host to the blocked list) | Port | M | Button in the new-download dialog (6.3). |
| Engine | Get timestamp from server | Port | P | |
| Engine | FTP (commons-net) | Port | P | Rust `suppaftp` crate. |
| Engine | Link refresh (re-capture an expired URL from the browser) | Port | P | |
| Engine | Trust-all TLS | **Drop** | – | Verified TLS by default, with a visible per-download "ignore certificate errors" option. |
| Network | Proxy: none / manual HTTP / SOCKS | Port | M | |
| Network | System proxy | **New** | M | Free with reqwest on macOS and Windows. |
| Network | PAC | **New** (was dead code) | P | |
| Network | Basic auth, per-host saved credentials | Port → **Keychain** | M | `keyring` crate. |
| Network | Digest auth | Port (JDK did it implicitly) | P | |
| Network | NTLM / Kerberos | **Defer** | W | Windows SSPI; uncommon on Mac. |
| Queue | Default queue, start/stop ("Download later") | Port | M | In 2.5; the queue filter in the main window waits for 6.10. |
| Queue | Multiple queues, scheduler (start/stop time, once or daily with weekday mask) | Port | P | |
| Post-actions | Run command, antivirus scan, shutdown when done | Port | P | Use an argv array, never a shell string. Shutdown needs macOS Automation permission. |
| Post-actions | Prevent sleep during downloads | Port | M | IOPMAssertion via the `keepawake` crate. |
| Input | Clipboard monitor | **Redesign** | P | Poll `changeCount` and check types before reading the contents. Apple has announced a pasteboard privacy prompt. I found no confirmation it's enforced by default as of macOS 27, but design as if it is. |
| Input | Batch download (paste or file), batch pattern | Port | P | |
| Input | Batch video (several detected videos into a queue with one format) | Port | P | In 6.11. |
| Input | Editable file-type, video-type and site-exception lists | Port | M | Browser section of Settings (6.5), pushed to the extension (§4.4). |
| Input | CLI args `-u -o -q -m` and second-instance hand-off | Port | M | Tauri single-instance plugin forwards argv. |
| Input | Import / export download list | Port (JSON) | P | |
| Streaming | HLS including AES-128 | **Replace** (yt-dlp) in M, **Port** natively in P | M/P | Native gives multi-connection speed and preview. |
| Streaming | "DASH" (audio + video URL pair + mux) | Replace (yt-dlp) in M, Port in P | M/P | |
| Streaming | HDS / F4M | **Drop** | – | Flash-era format; almost no live sources left. |
| Video | YouTube itag pairing, Facebook, Vimeo, Instagram sniffers | **Replace** with yt-dlp | M | |
| Video | Media downloader (youtube-dl `-J` format picker) | **Replace** with yt-dlp | M | yt-dlp needs a JS runtime (Deno) for YouTube; see §6. |
| Video | Site login (username and password) in the media downloader | Port | M | Passed to yt-dlp through a temp config file, never on argv (4.3). |
| Video | Convert after download (output format chosen in the video dialog) | Port | P | Uses the converter presets (WP 4.4). |
| Video | Floating always-on-top "download video" popup | **Redesign** | M/P | The video list moves to the extension popup plus app notifications. While a video plays, the extension also shows a "Download video" button at the bottom right of the page, which opens the app's Add download window to pick the quality (decided 2027-01-02; see `phase-5-extension-design.md`). An optional always-on-top window comes in P. |
| Video | Preview of a partial download (ffmpeg → WebM over localhost) | Defer | P | Reimplement behind a custom Tauri URI scheme, not an open port. |
| Media | Converter with a 4,635-line device format DB | **Redesign** | P | About 15 curated presets (MP4 H.264/AAC, MP3, M4A, WebM, …) plus a custom mode. |
| Media | Thumbnails | Port | P | |
| Media | ffmpeg / youtube-dl runtime installer | **Replace** | M | ffmpeg ships as a signed sidecar. yt-dlp is managed in Application Support with checksum verification. |
| Browser | Chrome MV2 extension | **Replace** with MV3 | M | |
| Browser | Firefox extension | Rebuild from the same source | M | |
| Browser | Edge, Brave, Vivaldi, Opera | Via the Chromium build | P | Chrome and Firefox come first (decided 2027-01-02). Later: native-host registration for each and an Edge Add-ons listing; Brave, Vivaldi and Opera load from the Chrome Web Store. Not estimated yet. |
| Browser | Go native host | **Replace** with a Rust host binary | M | |
| Browser | HTTP server on 9614 and settings-file polling | **Drop** | – | Native messaging plus a user-only local socket with push updates. |
| Browser | "Download all links" | Port | P | |
| UI | Custom Swing look-and-feel, translucency toggle, zoom levels | **Redesign** | M | CSS tokens, system light/dark, and the webview's own zoom. |
| UI | 25 translations | Port (convert .properties → JSON) | P | English ships in M; RTL for ar and fa. |
| UI | Tray with check items, dock reopen | Port | M | |
| UI | Progress window, download-complete dialog | Port (each optional in settings) | M | |
| App | Update checker (GitHub API) | **Replace** | M | Tauri updater with signed manifests. |
| App | Autostart at login | Port | M | Tauri autostart plugin. |
| App | Import old `~/.xdman` data | New | P | See §9. |
| Platform | Linux | Defer | – | Decision D8. |

---

## 4. Target architecture

```
┌──────────────── Browser ────────────────┐
│ MV3 extension (TS, one codebase)        │
│  service worker: downloads.onCreated →  │
│  cancel+erase → hand off; webRequest    │
│  (observe only) for headers + media     │
└──────────────┬──────────────────────────┘
               │ native messaging (stdio, length-prefixed JSON)
┌──────────────▼──────────────┐
│ native-host (tiny Rust bin) │  launches app if not running
└──────────────┬──────────────┘  (open -b <bundle-id> --args --background)
               │ Unix socket (~/Library/Application Support/<app>/ipc.sock, 0600)
┌──────────────▼───────────────────────────────────────────────────────┐
│ Tauri app (Rust)                                                     │
│  app/ (src-tauri): commands, events, tray, windows, menus, updater   │
│    ├─ bridge     : versioned protocol types, socket server           │
│    ├─ engine     : http, probe, segmenter, writer, resume, limiter,  │
│    │               manager, queue, scheduler, ftp, hls, pair-mux     │
│    ├─ media      : ffmpeg runner, yt-dlp manager/runner              │
│    ├─ store      : SQLite (downloads, segments, queues, history)     │
│    └─ platform   : trait + macos.rs / windows.rs (autostart,         │
│                    keep-awake, shutdown, reveal, credentials, paths) │
│  ── typed IPC (tauri-specta → generated TS) ──                       │
│  Webview: React/TS UI (main window, dialogs, settings, converter)    │
└──────────────────────────────────────────────────────────────────────┘
```

### 4.1 Rules
- **`engine` and `media` have no Tauri dependency.** They are plain async Rust libraries (tokio) with their own CLI test harness. This keeps them testable without a GUI and reusable on Windows.
- **One direction of calls.** The UI calls commands and the core emits events. The core never reaches into UI code, which fixes XDM's biggest structural flaw.
- **Progress events are batched.** The engine updates in-memory state; a 250 ms ticker emits one batched `downloads:progress` event with only the changed rows. The SQLite journal is flushed every 1–2 s and on every state change.
- **One source of truth for types.** Rust types generate the TS bindings via `tauri-specta`, and the extension protocol types are generated from the same source.

### 4.2 Crate and tool choices
| Need | Choice |
|---|---|
| Async runtime | tokio |
| HTTP | reqwest (hyper) with `http1_only()` for segmented downloads, all auto-decompression features off, rustls + `rustls-platform-verifier` (uses the OS trust store) |
| FTP | suppaftp |
| HLS parsing (P) | m3u8-rs; AES via the `aes` + `cbc` crates |
| Storage | rusqlite (bundled) with migrations (refinery or hand-rolled) |
| Credentials | keyring (macOS Keychain, Windows Credential Manager) |
| Local IPC | interprocess (Unix socket on macOS, named pipe on Windows) |
| Keep-awake | keepawake |
| Tauri plugins | single-instance, autostart, updater, notification, dialog, clipboard-manager, opener, shell (sidecar), window-state, log |
| UI | React, TS, Vite, TanStack Table + Virtual, Zustand, Radix/shadcn, i18next |
| Extension | TypeScript, one source built for Chromium MV3 and Firefox, WXT or a plain Vite build |

### 4.3 Engine design notes (decided up front)
1. **Force HTTP/1.1 for segmented downloads.** Over HTTP/2, all segments multiplex onto one TCP connection and the speed-up is lost. Use a dedicated client instance with `http1_only()`. If a server only speaks HTTP/2, fall back to a single connection on the normal client.
2. **No transparent decompression.** Send `Accept-Encoding: identity` on range requests. Otherwise byte offsets stop matching the file on disk.
3. **Resume safety.** Store ETag and Last-Modified at the first response. On resume, send `If-Range`. If the server answers 200 instead of 206, or the validator changed, restart and tell the user. Record a segment's progress in the journal only **after** its bytes are written. Sync the file data before each journal flush so progress survives a power loss.
4. **Storage.** Preallocate `<name>.part` in the destination folder and write at positions. On completion it's an atomic rename, with no assembly pass. `set_len` gives a sparse file on APFS. On NTFS it doesn't: the file has to be marked sparse first (`FSCTL_SET_SPARSE`, phase 11.3), otherwise writing a late segment first forces a long zero-fill. exFAT and FAT drives also work, just slower to preallocate.
5. **Port the split algorithm exactly:** split the largest active remainder in half when it's at least the minimum segment size, merge untouched neighbours, and retry failed segments with backoff. Add property tests that segments never overlap or leave gaps (§8).
6. **Servers without range support:** fall back to a single connection, and mark the download "not resumable" in the UI.
7. **Filename resolution:** `Content-Disposition` (including RFC 5987 `filename*`), then the final URL after redirects, then MIME type to extension. Sanitize for macOS and Windows both.
8. **Cookies and headers from the browser** are attached per download and never stored in plain text longer than needed. Session cookies go in the SQLite row and are wiped on completion.
9. **Limiter:** one global token bucket plus an optional bucket per download, shared across segments.

### 4.4 Browser protocol (new, versioned)
JSON messages, each with a `v` field:
- Extension → app: `hello`, `download{url, referrer, headers[], cookies[], filename?, size?, tabTitle?}`, `media{...}`, `links{urls[]}`, `itemSelected{id}`.
- App → extension: `config{enabled, fileExts, blockedHosts, videoExts, minVideoSize}`, `mediaList{items[]}`.

The extension design (`phase-5-extension-design.md` §7) needs more than this: a way for the popup's on/off switch to change `enabled` (or keep it in the browser), a reply when the app takes a link, the fields of a `mediaList` item, and a `media` message from the in-page video button. Not decided yet.

The host relays both directions. The socket sits in a user-only directory with mode 0600, so no auth token is needed on macOS; Windows uses a named pipe ACL in phase W. Config changes are pushed, with no file polling.

### 4.5 MV3 takeover design
- `chrome.downloads.onCreated` checks the filters (extensions, blocked hosts, size). If the download matches: `downloads.cancel` + `erase`, then send the download to the app with cookies (`cookies.getAll`) and the request headers captured by a non-blocking `webRequest.onSendHeaders` (`extraHeaders`).
- **Known limits:** `blob:`/`data:` URLs, POST-form downloads, and downloads that depend on page state beyond cookies can't be handed off. For these, let the browser download and optionally show a "captured by browser" note.
- Media detection uses observe-only `webRequest.onHeadersReceived` (content-type, m3u8/mpd extensions). The badge and popup list detected media; picking one sends `media` to the app, which runs yt-dlp or a direct download.
- A content script on pages the extension can see shows a "Download video" button while a video plays; clicking it sends `media` with the page address and title (`phase-5-extension-design.md` §4).
- The service worker stays alive while a `connectNative` port is open. Reconnect with backoff on `onDisconnect`, which the old extension didn't handle.

---

## 5. Phases, work packages and exit criteria

Estimates are **person-days of one full-time developer already comfortable with Rust and TypeScript**, given as low–high. They **exclude contingency**: add 15–20%. If the developer is learning Rust, multiply the Rust-heavy packages (phases 2, 3, 4, 5.1–5.2 and 7) by 1.3–1.5.

### Phase 0: Decisions and risk spikes (M)
| WP | Work | Days |
|---|---|---|
| 0.1 | Sign off decisions D1–D8, the feature table (§3) and the MVP cut | 1–2 |
| 0.2 | Spike: MV3 extension → Rust native host → Tauri app over a Unix socket on macOS, in Chrome and Firefox, carrying cookies and headers; app auto-launch | 3–5 |
| 0.3 | Spike: signed and notarized universal (arm64 + x86_64) build including the native-host helper and an ffmpeg sidecar. The app also downloads yt-dlp and Deno at runtime into Application Support, verifies their checksums and runs a YouTube extraction. Test on a clean Mac, on both macOS 26 Intel and macOS 27 Apple silicon. | 3–4 |
| 0.4 | Spike: multi-connection ranged download with dynamic splitting and resume; throughput compared with the 7.2.11 jar on the same link | 3–4 |
| | **Subtotal** | **10–15** |

**Exit:** all three spikes work. Throughput is within ~10% of the jar. A notarized build opens with no Gatekeeper warning. The runtime-downloaded yt-dlp and Deno launch from the notarized app without Gatekeeper prompts.

### Phase 1: Foundation (M)

> **Re-scoped (2027-01-01):** the first build phase is now the backend slice in [phase-1-backend-plan.md](phase-1-backend-plan.md): paste a link, get metadata, download via yt-dlp, with the full Tauri API. The packages below still apply and are folded in as the work reaches them.
| WP | Work | Days |
|---|---|---|
| 1.1 | Repo and Cargo workspace (crates from §4), Tauri 2 + React/TS/Vite, lint and format, test runners, CI building macOS **and Windows** from day one | 2–3 |
| 1.2 | Typed IPC contract (tauri-specta), command and event layer, batched progress ticker | 2–3 |
| 1.3 | SQLite schema and migrations (downloads, segments, queues, settings, credential refs), repository layer | 2–3 |
| 1.4 | Logging (rotating files), error model and codes (mapped from XDM's 10 error codes), i18n scaffold (English) | 1–2 |
| 1.5 | Single instance and CLI args (`-u`, `-o`, `-q`, `-m`): a second launch hands its arguments to the running app (single-instance plugin) | 1 |
| | **Subtotal** | **8–12** |

**Exit:** the app launches and shows an empty list. A fake engine drives live progress rows. CI is green on macOS and Windows.

### Phase 2: Download engine
| WP | Work | Tag | Days |
|---|---|---|---|
| 2.1 | HTTP client config: HTTP/1.1, identity encoding, redirects, header and cookie replay, verified TLS plus per-download opt-out | M | 2–3 |
| 2.2 | Probe and naming: range support, size, Content-Disposition, category, duplicate action | M | 2–3 |
| 2.3 | Segment scheduler (split, merge, retry) and preallocated positional writer | M | 5–7 |
| 2.4 | Resume journal and validators (ETag, Last-Modified, If-Range) | M | 2–3 |
| 2.5 | Download manager: lifecycle states, max concurrent, pending buffer, retry/backoff, error codes, restart/delete actions, default queue with start/stop ("Download later") | M | 4–5 |
| 2.6 | Speed limiter, global and per download | M | 1–2 |
| 2.7 | Basic auth, credential prompt flow, Keychain storage | M | 2–3 |
| 2.8 | Proxy: system, manual HTTP, SOCKS5 | M | 1–2 |
| 2.9 | Fault-injection test server and integration suite (§8) | M | 3–5 |
| | **MVP subtotal** | | **22–33** |
| 2.10 | Multiple queues and scheduler (time window, once or daily with weekday mask) | P | 3–4 |
| 2.11 | Post-completion actions (run command, antivirus command, shutdown); set file time from the server's Last-Modified | P | 2–3 |
| 2.12 | Digest auth, PAC proxy | P | 3–4 |
| 2.13 | FTP with resume (REST), passive mode | P | 3–4 |
| 2.14 | Link refresh: re-capture a new URL for an existing download | P | 2–3 |
| | **Parity subtotal** | | **13–18** |

**Exit (M):** the fault suite passes. A 5 GB download survives kill -9 and resumes without corruption (checksum match). No extra disk is used beyond the final file size.

### Phase 3: Native streaming (P only; in the MVP, sniffed streams go to yt-dlp)
| WP | Work | Days |
|---|---|---|
| 3.1 | HLS: master and media playlists, variant choice, BYTERANGE, AES-128, parallel segment fetch through the engine, ffmpeg remux to MP4 | 5–7 |
| 3.2 | Paired audio + video download and mux (XDM's "DASH") | 2–3 |
| 3.3 | Partial-download preview via a custom URI scheme and ffmpeg | 3–5 |
| | **Subtotal** | **10–15** |

### Phase 4: Media tools
| WP | Work | Tag | Days |
|---|---|---|---|
| 4.1 | ffmpeg as a signed sidecar (per architecture); runner with progress parsing (`time=` / `Duration:`) and cancel | M | 2–3 |
| 4.2 | yt-dlp manager: install into Application Support, verify against the release's SHA-256 sums, self-update check, JS runtime handling (§6) | M | 3–4 |
| 4.3 | yt-dlp backend: `-J` parsing into a format model; pass headers, cookies, site login and proxy through a temp cookie or config file (never on argv); download with progress | M | 3–4 |
| | **MVP subtotal** | | **8–11** |
| 4.4 | Converter backend with about 15 presets plus a custom mode | P | 3–4 |
| 4.5 | Thumbnails | P | 1 |
| | **Parity subtotal** | | **4–5** |

### Phase 5: Browser integration
| WP | Work | Tag | Days |
|---|---|---|---|
| 5.1 | Rust native host: stdio framing, socket relay, app auto-launch, protocol versioning | M | 3–4 |
| 5.2 | Host manifest registration on macOS (Chrome and Firefox paths; the other Chromium browsers come later, §3); status and "repair" button in Settings | M | 2–3 |
| 5.3 | MV3 extension core: downloads takeover, filters, header capture, cookies, context menu ("Download with …"), on/off toggle, reconnect | M | 5–7 |
| 5.4 | Media detection, popup list and the in-page video button in the extension (design: `phase-5-extension-design.md`; the days don't include the video button yet) | M | 3–4 |
| 5.5 | Firefox build from the same source (manifest differences, `browser_specific_settings` id) | M | 2–3 |
| 5.6 | App side: capture intake, detected media list, dedupe, tab title | M | 2–3 |
| 5.7 | Store listings and reviews: Chrome Web Store and AMO; privacy policy (cookies are sent to a local app). Edge Add-ons comes later (§3) | M | 2–3 |
| | **MVP subtotal** | | **19–27** |
| 5.8 | "Download all links", feeding batch intake | P | 1–2 |

**Exit (M):** in Chrome and in Firefox, clicking a `.zip` link hands it to the app with the right cookies. An authenticated download (for example from a cloud drive link) succeeds. This works whether or not the app was already running.

### Phase 6: UI (React)
| WP | Work | Tag | Days |
|---|---|---|---|
| 6.1 | Design tokens, component kit, light and dark themes | M | 3–5 |
| 6.2 | Main window: virtualized table, category sidebar, All/Incomplete/Complete tabs, search, sort, toolbar, context menu (open, reveal, save as, pause, resume, restart, delete, copy URL, properties), native macOS menu bar, keyboard shortcuts | M | 5–7 |
| 6.3 | New download (with "Ignore URL"), video download and download-complete dialogs | M | 3–4 |
| 6.4 | Progress window with a canvas segment map | M | 2–3 |
| 6.5 | Settings, MVP sections: General (incl. quiet mode, start automatically), Browser (editable type and exception lists), Network, basic Advanced | M | 3–4 |
| 6.6 | Media downloader window (yt-dlp format picker) | M | 2–3 |
| 6.7 | Tray menu with check items, notifications (replacing popup frames), dock reopen | M | 2–3 |
| 6.8 | Properties and About | M | 1 |
| | **MVP subtotal** | | **21–30** |
| 6.9 | Remaining settings: credentials manager, scheduler, full Advanced | P | 2–3 |
| 6.10 | Queue manager UI and the queue filter in the main window | P | 2–3 |
| 6.11 | Batch download, batch pattern and batch video | P | 4–5 |
| 6.12 | Converter UI (single and batch, trim, hardware acceleration toggle) | P | 2–3 |
| 6.13 | Refresh-link UI | P | 1 |
| 6.14 | Optional always-on-top floating video window | P | 2–3 |
| 6.15 | i18n: convert 25 locales (327 keys), RTL for ar and fa | P | 2–3 |
| 6.16 | Accessibility and keyboard pass | P | 1–2 |
| | **Parity subtotal** | | **16–23** |

### Phase 7: macOS platform layer
| WP | Work | Tag | Days |
|---|---|---|---|
| 7.1 | Autostart, keep-awake, open and reveal, default folders | M | 2–3 |
| 7.2 | Shutdown when done (Apple Events / Automation permission prompt) | P | 1 |
| 7.3 | Clipboard monitor, privacy-aware (`changeCount`, type sniffing before reading) | P | 1–2 |
| | **Parity subtotal** | | **2–3** |

### Phase 8: Import from old XDM (P)
| WP | Work | Days |
|---|---|---|
| 8.1 | Importer for `~/.xdman` (mapping in §9), and import/export of the download list as JSON | 4–5 |

### Phase 9: Packaging and release
| WP | Work | Tag | Days |
|---|---|---|---|
| 9.1 | CI release pipeline: universal binary, codesign with hardened runtime and entitlements, notarize (app, host and sidecars), staple, DMG, Homebrew cask | M | 3–4 |
| 9.2 | Updater: signed update manifest on GitHub Releases, stable and beta channels | M | 2–3 |
| | **MVP subtotal** | | **5–7** |
| 9.3 | Diagnostics export (logs plus anonymised settings) | P | 1–2 |

### Phase 10: QA and beta
| WP | Work | Tag | Days |
|---|---|---|---|
| 10.1 | MVP test matrix (Chrome and Firefox × macOS 14/15/26 on Intel and Apple silicon, plus macOS 27 on Apple silicon), beta fixes | M | 6–9 |
| 10.2 | Parity regression against the 7.2.11 jar, beta cycle | P | 6–9 |

### Phase 11: Windows (W)
| WP | Work | Days |
|---|---|---|
| 11.1 | Bundling (NSIS and/or MSI, WebView2 bootstrap), Authenticode signing, SmartScreen reputation | 3–5 |
| 11.2 | Native messaging on Windows: `host.exe`, HKCU registry keys per browser, named pipe with ACL | 3–4 |
| 11.3 | `platform/windows.rs`: autostart, `SetThreadExecutionState`, shutdown, reveal, Credential Manager, long paths, default folders, sparse `.part` files (`FSCTL_SET_SPARSE`) | 3–4 |
| 11.4 | System proxy and WPAD; NTLM/Kerberos via SSPI (for corporate users) | 3–6 |
| 11.5 | Windows ffmpeg and yt-dlp binaries; antivirus false-positive submissions | 1–2 |
| 11.6 | Windows UI fixes (title bar, fonts, tray behaviour), Windows QA and beta | 5–8 |
| | **Subtotal** | **18–29** |

---

## 6. External tools: how they ship

| Tool | How | Why |
|---|---|---|
| **ffmpeg** | Bundled as a Tauri `externalBin` sidecar per target triple, signed and notarized with the app. Use an LGPL or GPL build (GPL is fine for a GPL app). | Stable, rarely needs updating, needed for every mux. |
| **yt-dlp** | **Not bundled.** Download on first use into `~/Library/Application Support/<app>/bin/`, verify against the release's `SHA2-256SUMS`, and update through the app. Done (2027-01-02): the one-folder build `yt-dlp_macos.zip`, since the one-file build unpacks itself on every run (about 5 s each). | It changes weekly. Updating a file inside a signed `.app` breaks the signature. Files the app downloads itself don't get the quarantine flag, so Gatekeeper doesn't block them. |
| **JS runtime for yt-dlp (Deno)** | Same managed download as yt-dlp, passed via `--js-runtimes deno:<path>`. Done (2027-01-02): `install_yt_dlp` installs the latest Deno alongside yt-dlp, at the same time, unless settings name a `denoPath`; checked against the `.sha256sum` beside the build. The user chose the managed Deno download on 2027-01-02; it is about 40 MB. | yt-dlp now needs an external JS runtime for full YouTube support. |

---

## 7. Workload totals

Assumes **one full-time developer already comfortable with Rust and TypeScript**. Headline figures **include contingency** (+15% on the low end, +20% on the high end):

| Milestone | Person-days (with contingency) | Calendar, 1 dev | Calendar, 2 devs (Rust + frontend/extension) |
|---|---|---|---|
| Internal alpha (optional go/no-go; see below) | **70–108** | ~14–22 weeks | ~8–13 weeks |
| **Mac MVP** | **116–176** | **~23–35 weeks** (5–8 months) | ~14–21 weeks |
| **Full Mac parity** | **182–275** | **~36–55 weeks** (8–13 months) | ~22–33 weeks (5–7.5 months) |
| **Windows add-on** (after parity, or after the MVP) | **21–35** | **~4–7 weeks** | ~3–4 weeks |

Raw package sums before contingency:

| Milestone | Packages | Raw person-days | Check |
|---|---|---|---|
| Mac MVP | all M packages in phases 0, 1, 2, 4, 5, 6, 7, 9, 10 | 101–147 | low 10+8+22+8+19+21+2+5+6 = 101; high 15+12+33+11+27+30+3+7+9 = 147 |
| Parity additions | all P packages | 57–82 | low 13+10+4+1+16+2+4+1+6 = 57; high 18+15+5+2+23+3+5+2+9 = 82 |
| Full Mac parity | MVP + additions | 158–229 | |
| Windows | phase 11 | 18–29 | |
| Internal alpha | phases 0, 1 and 2 (MVP), 5.1–5.3, 6.1–6.3 | 61–90 | low 10+8+22+3+2+5+3+5+3 = 61; high 15+12+33+4+3+7+5+7+4 = 90 |

- **Two developers:** the 2-dev column is **about 60% of one developer's calendar time**, not half, because of integration and review overhead.
- **Learning Rust:** multiply the Rust-heavy packages (phases 2, 3, 4, 5.1–5.2 and 7) by 1.3–1.5.

**Where the effort goes:** the engine (~22%), UI (~21%) and browser integration (~19%) dominate the MVP. Browser integration is brand-new work on the Mac, not a port. No working macOS native host exists in the repo, the MV3 extension is a rewrite, and store review adds waiting time.

**Internal alpha (recommended checkpoint):**
- Covers the spikes, foundation, MVP engine, Chrome takeover and basic UI, with no video.
- For your own use: it's not signed for distribution and not in the stores.
- It shows early whether the engine and browser path are good enough before you build the rest.

**What an MVP user gets:**
- Browser takeover of downloads in Chrome and Firefox.
- Fast, resumable segmented downloads, with a default queue ("Download later").
- Video downloads, from detected media and from pasted page URLs, via yt-dlp.
- Main window, progress window, essential settings, tray, auto-update, and a signed DMG.

Deferred to parity: multiple queues and the scheduler, FTP, converter, batch, native HLS and preview, translations, and data import.

---

## 8. Testing strategy (there are no tests to port)

1. **Fault-injecting local test server** (Rust, axum) used by engine integration tests and CI. Modes:
   - no Range support
   - ignores Range and answers 200
   - drops the connection at byte N
   - slow drip
   - changes the ETag between requests
   - 401/407 challenges
   - redirect chains
   - Content-Disposition variants
   - gzip on range requests
   - HTTP/2-only
   - expiring signed URLs
   - tiny files (smaller than one segment)
   - unknown length (chunked encoding)
2. **Property tests** (proptest) on the segment scheduler: segments never overlap, never leave gaps, and their bytes sum to the file length across random split, merge, fail and resume sequences.
3. **Parser fuzzing** (cargo-fuzz) for m3u8, Content-Disposition, yt-dlp JSON, and native-messaging frames.
4. **Reference comparison.** Run the 7.2.11 jar and the new engine against the same test-server scenarios and compare outcomes, final checksums and error codes. Run the jar in a separate macOS user account or a VM: on first run it adds a login item and writes browser native-host manifests (`XDMApp.instanceStarted`).
5. **Extension end-to-end:** Playwright with unpacked Chromium and Firefox extensions against a local page, with a mock native host.
6. **App end-to-end.** WKWebView has no WebDriver, so `tauri-driver` can't run on macOS. Use component tests for the UI, the headless engine CLI for core logic, a manual checklist per release on macOS, and tauri-driver end-to-end tests on Windows in phase W.
7. **Soak test:** 50 queued downloads over 24 h on a throttled link with random disconnects, plus checks for memory and file-handle leaks.

---

## 9. Data import from old XDM (`~/.xdman`)

| Source | Target | Notes |
|---|---|---|
| `config.txt` (key:value, about 60 keys) | settings table | Map supported keys and ignore dropped ones (TCP window, transparency, zoom). |
| `downloads.txt` | download history | Finished entries imported as history. |
| Per-download metadata | — | Incomplete downloads: **import as "paused, restart required"** with the URL and headers kept; don't convert XDM's part files. Converting isn't worth it and risks corrupt output. |
| Queues file | queues table | Names, order, schedules. |
| `.credentials` (base64) | Keychain | Only after explicit user consent. Offer to delete the old file afterwards. |

---

## 10. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| **Chrome Web Store policy** on extensions that download YouTube videos | Extension listing rejected or removed | Keep the extension generic (download takeover and media detection); do YouTube inside the app via yt-dlp; read the policy before submitting, since the in-page video button makes this more visible. |
| MV3 can't take over some downloads (blob, POST, page-state) | Users see some downloads stay in the browser | Document the limits; leave those to the browser; optional "send to app" context action. |
| yt-dlp or YouTube breakage; JS runtime requirement | The video feature breaks without warning | Managed yt-dlp updates; surface yt-dlp errors verbatim; YouTube treated as best-effort. |
| Verified TLS refuses sites the old app reached | "It worked in XDM" reports | Clear error plus a per-download "ignore certificate" option with a warning. |
| Throughput below XDM | Core value proposition lost | Spike 0.4 gate; HTTP/1.1 client; benchmark on every release. |
| Notarization and entitlements for helpers | Release blocked | Spike 0.3 gate before building features. |
| macOS pasteboard privacy | Clipboard monitor prompts or fails | Opt-in feature, type checks before reading, clear prompt copy. |
| GPL compliance (app + ffmpeg) | Legal | Publish source, ship licence notices, link ffmpeg's source. |
| Branding and trademark | Takedown | New name and icons (D2). |
| Single developer | Schedule slip | Milestones with working releases; MVP cut is enforced. |

**Recurring costs and work (approximate; check current prices):**
- Apple Developer Program, about US$99 a year.
- Windows code signing (Azure Trusted Signing or an OV certificate), roughly US$10 a month to a few hundred a year.
- Chrome Web Store one-time fee of about US$5.
- About 1–2 days a month for extension and store upkeep, yt-dlp and browser changes, and macOS releases.

---

## 10a. Backend progress against §3 (2027-01-02)

Checked against §3 and against XDM's `Config` fields and `XDMApp` actions. Done rows are in
`phase-2-engine-plan.md` §12.

Done (M): segmented engine with resume, max simultaneous downloads and pending buffer, global and
per-download speed limit, segments per download, categories and folders, duplicate action
(XDM has only rename and overwrite), retry of failed and canceled downloads, delete, delete with files, manual and system
proxy with login, Basic auth with Keychain, per-download TLS opt-out, yt-dlp for pages, default
queue ("Download later").

Still to do, in this order:
| # | Item | WP | Phase | Where |
|---|---|---|---|---|
| 1 | Done: restart (`retry` of a paused or completed download), `remove_completed`, and save as (`set_output`, XDM's `MainWindow.changeFile`) | 2.5 | M | core |
| 2 | Done: the `networkTimeout` setting (XDM's read timeout, 60 s, 0 = never); connect stays 30 s. yt-dlp gets it as `--socket-timeout` (a day for 0: yt-dlp has no never) | 2.5 | M | core |
| 3 | Done: the `preventSleep` setting (on): an idle-sleep assertion while any job runs, through `keepawake`. XDM pinged `caffeinate -i` whatever its checkbox said | §3 | M | core |
| 4 | Done: site login for yt-dlp pages (`save_page_credentials`; user name and password through the config on stdin, per origin, Keychain or session) | 4.3 | M | core |
| 5 | Done: yt-dlp manager (`install_yt_dlp`, `check_yt_dlp_update`): the latest release's one-folder macOS build in the data folder's `bin`, checked against `SHA2-256SUMS`. Deno (§6) is installed with it. Follow-ups: progress events, GPG signature | 4.2 | M | core |
| 6 | Start automatically / quiet mode / blocked hosts / editable file and video type lists (settings only; used by 5.x and 6.x) | §3 | M | with phases 5 and 6 |
| 6a | Done: launch arguments (`-u -o -q -m`, `LaunchRequest`, `Manager::start_launch`) and second-instance hand-off (Tauri single-instance plugin). Follow-ups: the new-download window for a launch without `-q`, an event for a refused launch link | §3 | M | app, with a core entry point |
| 7 | HTTP/2-only fallback | 2.1 follow-up | – | core |
| 8 | Multiple queues and scheduler; add to / take out of a queue, reorder | 2.10 | P | core |
| 9 | Post-actions (run command, antivirus, shutdown), file time from the server (XDM `fetchTs`) | 2.11 | P | core |
| 10 | Digest auth, PAC | 2.12 | P | core |
| 11 | FTP with resume | 2.13 | P | core |
| 12 | Link refresh | 2.14 | P | core |
| 13 | Native HLS and paired streams, preview | 3.x | P | core |
| 14 | Converter presets, thumbnails | 4.4, 4.5 | P | core |
| 15 | Batch download and pattern, batch video (several videos, one format), import / export list | §3 | P | core |
| 15a | Convert after download (video dialog's output format), clipboard monitor, temporary folder for stream fragments | §3 | P | core |
| 16 | Browser integration, UI, platform layer, packaging | 5–9 | M | app |

Needs the user before it can ship: Apple Developer ID (signing, notarization), store accounts
(Chrome Web Store, AMO; Edge Add-ons later).

---

## 11. Recommended order

1. Phase 0 (decisions and spikes). **Stop here** if any spike fails, and rethink.
2. Phases 1 → 2 (MVP) → 4 (MVP) → 5 (MVP), with phase 6 (MVP) running alongside once the IPC contract exists.
3. Phases 7.1, 9 and 10.1: **ship the Mac MVP beta.**
4. The P packages, in order of user demand (queues/scheduler, converter, batch, FTP, native HLS, translations, import), then 10.2.
5. Phase 11 (Windows). Windows CI has been green since phase 1, so this is platform work, not a port.

---

## Sources (time-sensitive facts checked on 2027-01-01)
- Chrome MV2 timeline: https://developer.chrome.com/docs/extensions/develop/migrate/mv2-deprecation-timeline
- Chrome Web Store purge of MV2 extensions (Aug 2026): https://www.ghacks.net/2026/09/01/manifest-v2-is-dead-as-the-chrome-web-store-permanently-purges-legacy-extensions/
- yt-dlp external JS runtime (EJS): https://github.com/yt-dlp/yt-dlp/issues/15012 and https://github.com/yt-dlp/ejs
- Tauri 2 plugin releases: https://v2.tauri.app/release/tauri-plugin/
- macOS pasteboard privacy: https://www.macrumors.com/2025/05/12/apple-mac-apps-clipboard-change/ and https://developer.apple.com/forums/thread/794560
- macOS 27 requires Apple silicon; Tahoe (26) is the last Intel release: https://www.macrumors.com/2026/06/03/macos-27-wont-run-on-these-macs/ and https://www.techradar.com/computing/mac-os/its-official-your-intel-mac-wont-get-macos-27-with-macos-tahoe-26-marking-the-end-of-an-era
