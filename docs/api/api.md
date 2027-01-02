# Gravix backend API (Tauri commands and events)

The contract between the Rust backend (`src-tauri`, over `gravix-core`) and the frontend. TypeScript types for every payload are generated from the Rust types into `ui/src/bindings/` by `cargo test`. Import them from there rather than writing your own.

```ts
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
// One file per type in ui/src/bindings/ (there is no index file):
import type { Download } from "../bindings/Download";
import type { MediaInfo } from "../bindings/MediaInfo";
import type { ProgressUpdate } from "../bindings/ProgressUpdate";
import type { CoreError } from "../bindings/CoreError";
```

Byte counts and timestamps are plain `number`s, not `bigint`.

## Conventions

- Argument and field names are **camelCase** in JS (`deleteFile`, `outputDir`, `maxConcurrent`).
- Every command rejects with a `CoreError`: `{ code: ErrorCode, message: string, origin?: string }`. Switch on `code`, and show `message` to the user. `origin` (`https://host[:port]`) comes only with `credentials_required`.
- Progress is never returned by a command. It arrives as events (below), so subscribe before starting work.

## Commands

| Command | Arguments | Resolves to | Notable errors |
|---|---|---|---|
| `fetch_metadata` | `url: string`, `ignoreCertificateErrors?: boolean` | `MediaInfo` | `invalid_url`, `unsupported_url`, `unavailable`, `login_required`, `credentials_required`, `proxy_login_required`, `network`, `certificate`, `timeout`, `tool_missing` |
| `start_download` | `url: string`, `options?: DownloadOptions` | `Download` (state `queued`, or `paused` with `later`) | `invalid_url`, `tool_missing`, `credentials_required` (only without yt-dlp), `invalid_settings` |
| `pause_download` | `id: string` | `Download` | `not_found`, `invalid_state` |
| `resume_download` | `id: string` | `Download` (state `queued`) | `not_found`, `invalid_state` |
| `cancel_download` | `id: string` | `Download` (state `canceled`) | `not_found`, `invalid_state` |
| `retry_download` | `id: string` | `Download` (state `queued`) | `not_found`, `invalid_state` |
| `remove_completed` | none | `null` | `storage` |
| `set_output` | `id: string`, `outputDir?: string`, `filename?: string` | `Download` | `not_found`, `invalid_state`, `invalid_settings`, `io` |
| `remove_download` | `id: string`, `deleteFile: boolean` | `null` | `not_found`, `io` |
| `set_speed_limit` | `id: string`, `speedLimit: number` (KiB/s, `0` = none) | `Download` | `not_found` |
| `list_downloads` | none | `Download[]`, newest first | `storage` |
| `get_download` | `id: string` | `Download` | `not_found` |
| `get_settings` | none | `Settings` | none |
| `update_settings` | `settings: Settings` | `Settings` | `invalid_settings` |
| `save_credentials` | `origin: string`, `username: string`, `password: string`, `remember: boolean` | `null` | `invalid_url`, `invalid_settings`, `storage` |
| `remove_credentials` | `origin: string` | `null` | `invalid_url`, `storage` |
| `save_proxy_credentials` | `username: string`, `password: string`, `remember: boolean` | `null` | `invalid_settings`, `storage` |
| `remove_proxy_credentials` | none | `null` | `invalid_settings`, `storage` |
| `save_page_credentials` | `origin: string`, `username: string`, `password: string`, `remember: boolean` | `null` | `invalid_url`, `invalid_settings`, `storage` |
| `remove_page_credentials` | `origin: string` | `null` | `invalid_url`, `storage` |
| `start_queue` | none | `null` | `invalid_state` (after shutdown) |
| `stop_queue` | none | `null` | `invalid_state` (after shutdown), `storage` |
| `queue_running` | none | `boolean` | none |
| `tools_status` | `refresh?: boolean` | `ToolsStatus` | none |
| `install_yt_dlp` | none | `ToolsStatus` | `invalid_state` (after shutdown), `invalid_settings`, `network`, `timeout`, `unavailable`, `io` |
| `check_yt_dlp_update` | none | `YtDlpUpdate` | `invalid_state` (after shutdown), `network`, `timeout`, `unavailable` |

### Notes per command

- **`fetch_metadata`**
  - A plain file link (zip, dmg, iso, pdf, …) returns `kind: "file"` with `file: { name, size, mimeType, resumable }`, a `title` equal to the name, and no formats. It doesn't need yt-dlp.
  - An audio or video file link is still described by yt-dlp (`kind: "video"` with formats), so audio-only choices stay available.
  - A playlist link returns `kind: "playlist"` with `entries` (each with its own page `url`) and no formats. Start each entry separately.
  - A playlist that wraps a single video returns that video.
  - `isLive: true` means the link can't be downloaded yet.
  - `ignoreCertificateErrors: true` accepts any TLS certificate, as the download option does. Offer it after a `certificate` error.
  - A link behind a site's login: see `save_credentials`. A media file behind one is described as a plain file, and a page behind one fails with `unsupported_url`, because yt-dlp never gets that login. A page whose site wants an account (a sign-in form) gives `login_required`: see `save_page_credentials`.
- **`start_download`** needs only the URL. `options` may set:
  - `format`, a `FormatChoice`:
    - `{ kind: "default" }`: H.264 + AAC MP4 that plays everywhere
    - `{ kind: "best" }`
    - `{ kind: "maxHeight", height: 720 }`
    - `{ kind: "audioOnly", format: "best" | "m4a" | "mp3" }`
    - `{ kind: "formatId", id: "137" }`: an id from `MediaInfo.formats`. A video-only id is merged with the best audio automatically.
  - `outputDir`: an absolute folder. Without it, the folder is the download-folder setting, or, with `sortByCategory` on, the download's category folder, chosen once the file name is known: a file's when the server answers, media's when yt-dlp finishes. Until then `Download.folderPending` is `true` and `Download.outputDir` is the base. Once chosen, the folder stays, whatever later changes to the settings.
  - `filename`: without extension. For a file, the server's extension is kept.
  - `speedLimit`: this download's own limit in KiB/s, on top of the global `speedLimit` setting (the smaller one holds). `0` or absent = none. Files only, like the global limit. Stored as `Download.speedLimit`.
  - A user name and password in the link (`https://me:pw@host/f`, percent-encoded as usual) become the site's login for this session (as `save_credentials` with `remember: false`) and are removed from `Download.url`.
  - `ignoreCertificateErrors`: accept any TLS certificate for this download: self-signed, expired, or issued for another site. For the file engine and yt-dlp (`--no-check-certificates`) alike, redirect targets and an `https://` proxy included. Offer it, with a warning, after a `certificate` error; the connection is no longer protected against impersonation. Stored as `Download.ignoreCertificateErrors`, so resumes and restarts keep it. A download started without it can't gain it: start the link again with it.
  - `Download.category` (`documents`, `compressed`, `music`, `programs`, `videos`, `other`) comes from the file's extension, whatever `sortByCategory` says, for grouping the list. It is `null` until the file name is known. An `audioOnly` download is `music` whatever its extension.
  - `later: true` ("Download later"): the download is added to the download queue instead of started. It comes back `paused`, with `Download.queue` set to `"default"` (`null` otherwise), and runs when the queue is started or when it is resumed.
  - A plain file link starts even when yt-dlp or ffmpeg is missing (the engine needs neither); a page link then fails with `tool_missing`.

  The first start requests the URL to decide who downloads it, and records the decision in `Download.kind`:
  - `"file"`: Gravix's own engine, with up to `maxSegments` connections. `format` is ignored. The exception is an audio or video file with an `audioOnly` format, which goes to yt-dlp for conversion.
  - `"media"`: yt-dlp, for pages, HLS/DASH manifests and anything answering HTML.

  If the server answers with an error or not at all, that start goes to yt-dlp and `kind` stays `null`, so the next start asks again. For a file, the title (the file name), the size and `resumable` fill in through `download-updated` when the server answers. For media, the title, thumbnail and sizes fill in when yt-dlp starts.
- **`pause_download`, `cancel_download`, `remove_download`** stop the download's processes and wait for them to exit, then resolve with the final state. This takes up to about 3 s.
- **`retry_download`** of a completed download downloads it again; the finished file stays, and the new one gets a free name (`name (1).ext`) unless `overwriteExisting` is on.
- **`set_output`** (XDM's "save as") changes the folder (absolute) and/or the name (without extension; the file keeps its extension) of a download that isn't completed; an absent or blank value keeps the current one. A running download is paused, changed and started again, and comes back `queued`. A file's `<name>.part` moves with it (taking a numbered name if the new one is taken), so no progress is lost; a page's name is applied when it finishes. If the part file can't be moved, the call fails with `io` and nothing changes.
- **`remove_completed`** removes every completed download from the list, with a `download-removed` event each; the files stay (XDM's "delete completed").
- **`remove_download`** with `deleteFile: true` also deletes the finished file (completed downloads only). Partial data (yt-dlp's work folder, a file's `<name>.part`) is always deleted.
- **Files in progress** sit in the output folder as `<name>.part`, preallocated to the full size, and are renamed when complete. A file is resumed only when the server still serves the same file: same size, and same ETag (or Last-Modified). If it changed, the download starts over. If the link now answers with a web page or an error, the download fails with the part file kept, so a later resume can still continue.
- **`set_speed_limit`** works in any state. A running file download follows at once (and a `download-updated` event carries the new value); otherwise it applies from the next start. yt-dlp downloads are not limited.
- **`start_queue`, `stop_queue`, `queue_running`**: the download queue (XDM's default queue). A started queue runs its members (`Download.queue` is `"default"`) that are `paused` or `failed`, one at a time and oldest first, whatever `maxConcurrent` allows; other downloads keep their own slots. A member runs once per start: one that fails, or that the user pauses, isn't started again until the queue is. Members added while it runs join it. Resuming a member by hand runs it at once, and the queue waits for it. `stop_queue` pauses the members that are queued or running. The queue is stopped at each launch, and its members keep their place. Starting a started queue, or stopping a stopped one, changes nothing and sends no event.
- **`tools_status`**: `ready: false` means yt-dlp is missing and nothing can download. A missing `ffmpeg` blocks formats that merge or convert; a missing `deno` weakens YouTube support.
- **`install_yt_dlp`** downloads the latest yt-dlp release's macOS build from GitHub, checks it against the release's `SHA2-256SUMS`, and installs it in the data folder's `bin`, which is searched before PATH (so it is used instead of a Homebrew yt-dlp). It is the install and the update: when the latest is installed already, nothing is downloaded. On any failure the yt-dlp in use stays as it was. It takes a while (about 55 MB), and sends no progress events yet. `invalid_settings` while settings name a `ytDlpPath`, which would still win; `network` also when the download doesn't match its checksum; `unavailable` when the release lacks the build or its checksum. Call it when `tool_missing` or `ready: false` says yt-dlp is missing, or when `check_yt_dlp_update` says an update is available. It installs the latest Deno (yt-dlp's JavaScript runtime for YouTube, about 40 MB) the same way at the same time, from Deno's GitHub releases, checked against the `.sha256sum` beside its build; it is then used before any other Deno. Not when settings name a `denoPath`. A failed Deno install doesn't fail the call: the Deno in use stays, and `ToolsStatus.deno` shows which one it is. The new yt-dlp is used as soon as it is in; the call returns once both installs are done.
- **`check_yt_dlp_update`** reads the latest release's version (`latest`) and compares it with the yt-dlp in use (`installed`, `null` if none answered). `managed` is true when the one in use is the one `install_yt_dlp` installed. `updateAvailable` is true when `latest` is newer, or nothing is installed.

## Launch arguments

The app reads XDM's arguments: `-u <url>` downloads a link, `-o <file>` (`--output`) names it, `-q` (`--quiet`) downloads without asking, `-m` keeps the window hidden. A second launch hands its arguments to the running app and exits; the running app acts on them as on its own.

- **`-o`**: the last part is the file name, whose extension gives way to the one the download resolves to (the server's, or yt-dlp's), as for any name the user gives. A folder before it is used as given when absolute, and inside the download folder when relative (XDM's rule; not the working directory). Without a folder, the download goes where any other would, category folders included.
- **The window** shows unless `-m`; a quiet download handed to the running app doesn't show it either. On macOS the Dock icon shows a hidden window.
- **The download** starts with or without `-q`: there is no new-download window yet. When there is one, a launch without `-q` should open it instead. `-q` is for that launch only (XDM saved it in its settings). A refused link (`invalid_url`, `tool_missing`, …) is logged with its error code only, since a link can carry a login; no event reports it yet.
- Not read: XDM's `-i` (Windows installer) and `-s` (screen density). Other arguments are skipped.

## Events

| Event | Payload | Sent when |
|---|---|---|
| `gravix://download-updated` | `Download` | added, state changed, metadata resolved, completed, failed |
| `gravix://download-removed` | `{ id: string }` | removed |
| `gravix://progress` | `ProgressUpdate[]` | at most every 250 ms, with one entry per download that changed |
| `gravix://queue-changed` | `{ running: boolean }` | the download queue was started or stopped |

```ts
await listen<Download>("gravix://download-updated", (e) => upsert(e.payload));
await listen<{ id: string }>("gravix://download-removed", (e) => drop(e.payload.id));
await listen<ProgressUpdate[]>("gravix://progress", (e) => e.payload.forEach(applyProgress));
```

Delivery guarantees:
- **Progress never follows the final state.** After a `download-updated` with `completed`, `failed`, `paused` or `canceled`, no `progress` entry for that id arrives until it runs again. It's safe to clear live progress when you see a final state.
- **Reacting to a final state is safe.** When `failed` arrives, `retry_download` and `resume_download` are accepted immediately.
- **Falling behind resyncs.** If the backend's event buffer overflows, it re-sends `queue-changed` with the queue's state and `download-updated` for every download.

**Page load, without losing events:**
1. Await the `listen` calls first, and only then call `list_downloads` (and `queue_running`). Anything emitted between the two would otherwise be lost.
2. Keep the newer copy of each download. Every `Download` carries `updatedAt` (ms), so ignore one older than the copy you hold. This covers the list racing the events.
3. The same applies to the `Download` returned by `start_download` and the other commands: its `starting` event can arrive before the command resolves.

`ProgressUpdate`:
- `percent` and `totalBytes` cover all streams together. Video and audio are separate streams, reported as `streamIndex` of `streamCount`.
- Either field is `null` when the size is unknown (some live-like or HLS sources, or a file served without a length).
- `speed` is in bytes/s, and `eta` in seconds.
- `connections`: open connections for a file download; `null` for media.
- `segments`: a file download's segments in file order, for a segment map; `null` for media. Each is `{ start, end, written, active }`: bytes `start` to `end` (exclusive; `end` is `null` while the length is unknown), `written` bytes on disk from `start`, and `active` while a connection is downloading it. The `written` values add up to `downloadedBytes`. A paused download sends no progress, so its map comes only with the next run.

## Download lifecycle

```
queued → starting → downloading → processing → completed
```

| Action | Allowed in | Result |
|---|---|---|
| pause | queued, starting, downloading, processing | `paused`; partial data kept |
| resume | paused, failed | `queued`; continues from partial data with the same format |
| cancel | queued, starting, downloading, processing, paused, failed | `canceled`; partial data deleted |
| retry | failed, canceled, paused, completed | `queued`; fresh start, and the format is chosen again (XDM's "restart" for paused and completed) |
| remove | any | deleted from the list (stopped first) |

Anything else rejects with `invalid_state`. When the app restarts, downloads that were running come back as `paused`.

States mean:
- `starting`: the URL is being requested, then yt-dlp reads the page (media only).
- `downloading`: bytes are flowing.
- `processing`: ffmpeg is merging or converting (media only).

- **`save_credentials`** keeps a user name and password for a site that asks for an HTTP Basic login (`credentials_required`, whose `origin` says which site):
  - `origin`: any http(s) link to the site; only its scheme, host and port count.
  - `remember: true` saves it in the macOS Keychain (account = origin), so it survives restarts; `false` keeps it in memory until the app quits. Nothing goes to the database.
  - It is sent only to that site, and only after the site answers 401 with a `Basic` challenge: the first request of each run goes without it. A redirect to another site asks for that site's. When the site takes the login and then redirects to another (a signed download link, say), the login is not sent there; if that other site asks for a login too, the download fails with `unsupported_url`.
  - Then `retry_download` (or `resume_download`) the download. A refused login gives `credentials_required` again, with a different message.
  - A user name can't contain `:`. Unsigned development builds may make macOS ask again for Keychain access after each rebuild.
  - Digest and other schemes aren't supported: those sites keep failing as before (`login_required` from the engine, or yt-dlp's error).
- **`remove_credentials`** forgets a site's login, in memory and in the Keychain. Forgetting one never saved is not an error.
- **`save_proxy_credentials`** keeps a user name and password for the manual proxy in the settings (`invalid_settings` without one), for a proxy that answers `proxy_login_required`:
  - It belongs to that proxy's scheme, host and port: after switching to another proxy it isn't sent, and switching back brings it back.
  - `remember: true` saves it in the macOS Keychain, apart from site logins; `false` keeps it in memory until the app quits. Nothing goes to the database.
  - It applies at once, to file downloads (an HTTP proxy's `Proxy-Authorization`, through CONNECT for https links, or SOCKS5's user name and password) and to yt-dlp, which reads the proxy from its standard input rather than its command line.
  - A user name can't contain `:`.
- **`remove_proxy_credentials`** forgets the manual proxy's login, in memory and in the Keychain.
- **`save_page_credentials`** keeps the account yt-dlp signs in with on a site's pages (yt-dlp's `--username` and `--password`), for a page that gave `login_required`:
  - `origin`: any http(s) link to the site; only its scheme, host and port count, so save it for the page's own site (`https://www.example.com`, not `https://example.com`).
  - `remember: true` saves it in the macOS Keychain, apart from site and proxy logins; `false` keeps it in memory until the app quits. Nothing goes to the database.
  - yt-dlp gets it on its standard input, never on its command line, when it reads or downloads a page of that site. A playlist entry on another site gets that site's account, if one is saved.
  - Basic logins (`save_credentials`) are never given to yt-dlp, and this account is never sent by the engine.
  - Then `retry_download` the download. An account the site refuses gives `login_required` again. Many sites (YouTube among them) don't take a password at all: for those use `cookiesFromBrowser`.
  - yt-dlp offers the account to whichever of its site handlers reads the page, which can include a player embedded from another site.
  - A user name can't contain `:`.
- **`remove_page_credentials`** forgets a site's account for its pages, in memory and in the Keychain.

A file with `resumable: false` (the server doesn't support ranges, or sends no length) uses one connection, and pausing or an interruption starts it over. Retry also asks again whether the URL is a file or media.

## Error codes

| Code | Meaning |
|---|---|
| `invalid_url` | not an http(s) link |
| `unsupported_url` | no extractor for this site (yt-dlp) |
| `unavailable` | private, removed, region-blocked, or doesn't exist; for files also HTTP 404/410 and other 4xx, a link that now serves a web page, or answers that still don't match the file after one re-check during a download |
| `login_required` | sign-in, age check or bot check; `save_page_credentials` for the page's site, or enabling `cookiesFromBrowser` in settings, usually helps. For files: a 401 without a Basic challenge |
| `credentials_required` | the site (`CoreError.origin`) asks for a Basic login and none is saved, or it refused the saved one: `save_credentials`, then retry |
| `proxy_login_required` | the manual proxy wants a user name and password and none is saved, or it refused the saved one (HTTP 407, a 407 to CONNECT, or a SOCKS5 handshake). Not retried: `save_proxy_credentials`, then retry |
| `live_stream` | live or upcoming stream |
| `playlist_not_supported` | a playlist link was started; start its entries instead |
| `network` | DNS, connection, TLS or server error; for files, after 7 failed attempts in a row on the last connection, or 5 minutes without a byte while the server can't be reached |
| `certificate` | the site's (or an https proxy's) TLS certificate was refused: self-signed, expired, or issued for another site. Not retried; starting the link again with `ignoreCertificateErrors` gets past it |
| `forbidden` | HTTP 403 |
| `format_unavailable` | the requested format doesn't exist for this video |
| `disk_full` | no space left (files are checked before they start) |
| `tool_missing` | yt-dlp (or ffmpeg, when needed) not found |
| `not_found` | unknown download id |
| `invalid_state` | the action isn't allowed in the current state, or the app is shutting down |
| `invalid_settings` | a setting or option out of range (`maxConcurrent` 1–10, `maxSegments` 1–32, absolute folders) |
| `timeout` | the site took too long (metadata: 90 s; a file connection silent for 60 s, when that was the last error) |
| `storage` | local database error |
| `io` | local file error |
| `busy` | another Gravix process owns the data folder |
| `unknown` | anything else; `message` carries yt-dlp's text |

## Settings

| Field | Default | Notes |
|---|---|---|
| `downloadDir` | `~/Downloads` | absolute path |
| `maxConcurrent` | `3` | 1–10; raising it starts queued downloads at once |
| `maxSegments` | `8` | 1–32 connections per file download; applies to running downloads too (lowering it starts no new connections and stops none) |
| `networkTimeout` | `60` | 0–3600 seconds a file download's connection may stay silent before it is dropped and opened again (XDM's "timeout"); `0` = never. Applies from each download's next start. yt-dlp gets it as `--socket-timeout` (connect and read); it has no "never", so `0` gives it a day |
| `speedLimit` | `0` | KiB/s across all file downloads together, `0` = no limit; applies at once. yt-dlp downloads are not limited |
| `sortByCategory` | `false` | Put each download without an `outputDir` in its category's folder (XDM's default; off here, as macOS keeps one Downloads folder). Applies to downloads whose folder isn't chosen yet |
| `categoryFolders` | `{}` | `{ documents?, compressed?, music?, programs?, videos?, other? }`: absolute folders for `sortByCategory`. An unset one is `<base>/Documents`, `<base>/Compressed`, `<base>/Music`, `<base>/Programs` or `<base>/Videos`; `other` is the base itself. The base is the download's folder when it started (`downloadDir` then). A relative folder is refused (`invalid_settings`) |
| `overwriteExisting` | `false` | A finished download replaces a file of the same name in its folder instead of getting a numbered name (`name (1).ext`). If the file can't be replaced (say a folder has that name), the download keeps the numbered name |
| `preventSleep` | `true` | keep the Mac from idle sleep while any download runs, page or file (XDM's "keep the system awake"); the display may still sleep |
| `proxy` | `{ mode: "system" }` | How file downloads, probes and yt-dlp reach the network: `{ mode: "system" }` (the system's proxy settings), `{ mode: "none" }` (always direct) or `{ mode: "manual", url }` with `url` like `http://host:port`, `https://host:port`, `socks5://host:port` or `socks5h://host:port` (the proxy resolves host names). http and https may leave out the port. A URL with a user name or password is refused (`invalid_settings`): save them with `save_proxy_credentials`. Applies from each download's next start |
| `defaultFormat` | `{ kind: "default" }` | used when `start_download` gets no format |
| `cookiesFromBrowser` | `null` | `"chrome"`, `"firefox"`, `"safari"`, … for sites that need a login |
| `ytDlpPath`, `ffmpegPath`, `denoPath` | `null` | override tool locations; otherwise found automatically |
