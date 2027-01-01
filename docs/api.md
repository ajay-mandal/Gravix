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
- Every command rejects with a `CoreError`: `{ code: ErrorCode, message: string }`. Switch on `code`, and show `message` to the user.
- Progress is never returned by a command. It arrives as events (below), so subscribe before starting work.

## Commands

| Command | Arguments | Resolves to | Notable errors |
|---|---|---|---|
| `fetch_metadata` | `url: string` | `MediaInfo` | `invalid_url`, `unsupported_url`, `unavailable`, `login_required`, `network`, `timeout`, `tool_missing` |
| `start_download` | `url: string`, `options?: DownloadOptions` | `Download` (state `queued`) | `invalid_url`, `tool_missing`, `invalid_settings` |
| `pause_download` | `id: string` | `Download` | `not_found`, `invalid_state` |
| `resume_download` | `id: string` | `Download` (state `queued`) | `not_found`, `invalid_state` |
| `cancel_download` | `id: string` | `Download` (state `canceled`) | `not_found`, `invalid_state` |
| `retry_download` | `id: string` | `Download` (state `queued`) | `not_found`, `invalid_state` |
| `remove_download` | `id: string`, `deleteFile: boolean` | `null` | `not_found`, `io` |
| `list_downloads` | none | `Download[]`, newest first | `storage` |
| `get_download` | `id: string` | `Download` | `not_found` |
| `get_settings` | none | `Settings` | none |
| `update_settings` | `settings: Settings` | `Settings` | `invalid_settings` |
| `tools_status` | `refresh?: boolean` | `ToolsStatus` | none |

### Notes per command

- **`fetch_metadata`**
  - A playlist link returns `kind: "playlist"` with `entries` (each with its own page `url`) and no formats. Start each entry separately.
  - A playlist that wraps a single video returns that video.
  - `isLive: true` means the link can't be downloaded yet.
- **`start_download`** needs only the URL. `options` may set:
  - `format`, a `FormatChoice`:
    - `{ kind: "default" }`: H.264 + AAC MP4 that plays everywhere
    - `{ kind: "best" }`
    - `{ kind: "maxHeight", height: 720 }`
    - `{ kind: "audioOnly", format: "best" | "m4a" | "mp3" }`
    - `{ kind: "formatId", id: "137" }`: an id from `MediaInfo.formats`. A video-only id is merged with the best audio automatically.
  - `outputDir`: an absolute folder. Defaults to the download-folder setting.
  - `filename`: without extension.

  The title, thumbnail and sizes fill in when yt-dlp starts, through `download-updated`.
- **`pause_download`, `cancel_download`, `remove_download`** stop the download's processes and wait for them to exit, then resolve with the final state. This takes up to about 3 s.
- **`remove_download`** with `deleteFile: true` also deletes the finished file (completed downloads only).
- **`tools_status`**: `ready: false` means yt-dlp is missing and nothing can download. A missing `ffmpeg` blocks formats that merge or convert; a missing `deno` weakens YouTube support.

## Events

| Event | Payload | Sent when |
|---|---|---|
| `gravix://download-updated` | `Download` | added, state changed, metadata resolved, completed, failed |
| `gravix://download-removed` | `{ id: string }` | removed |
| `gravix://progress` | `ProgressUpdate[]` | at most every 250 ms, with one entry per download that changed |

```ts
await listen<Download>("gravix://download-updated", (e) => upsert(e.payload));
await listen<{ id: string }>("gravix://download-removed", (e) => drop(e.payload.id));
await listen<ProgressUpdate[]>("gravix://progress", (e) => e.payload.forEach(applyProgress));
```

Delivery guarantees:
- **Progress never follows the final state.** After a `download-updated` with `completed`, `failed`, `paused` or `canceled`, no `progress` entry for that id arrives until it runs again. It's safe to clear live progress when you see a final state.
- **Reacting to a final state is safe.** When `failed` arrives, `retry_download` and `resume_download` are accepted immediately.
- **Falling behind resyncs.** If the backend's event buffer overflows, it re-sends `download-updated` for every download.

**Page load, without losing events:**
1. Await the three `listen` calls first, and only then call `list_downloads`. Anything emitted between the two would otherwise be lost.
2. Keep the newer copy of each download. Every `Download` carries `updatedAt` (ms), so ignore one older than the copy you hold. This covers the list racing the events.
3. The same applies to the `Download` returned by `start_download` and the other commands: its `starting` event can arrive before the command resolves.

`ProgressUpdate`:
- `percent` and `totalBytes` cover all streams together. Video and audio are separate streams, reported as `streamIndex` of `streamCount`.
- Either field is `null` when the size is unknown (some live-like or HLS sources).
- `speed` is in bytes/s, and `eta` in seconds.

## Download lifecycle

```
queued → starting → downloading → processing → completed
```

| Action | Allowed in | Result |
|---|---|---|
| pause | queued, starting, downloading, processing | `paused`; partial data kept |
| resume | paused, failed | `queued`; continues from partial data with the same format |
| cancel | queued, starting, downloading, processing, paused, failed | `canceled`; partial data deleted |
| retry | failed, canceled | `queued`; fresh start, and the format is chosen again |
| remove | any | deleted from the list (stopped first) |

Anything else rejects with `invalid_state`. When the app restarts, downloads that were running come back as `paused`.

States mean:
- `starting`: yt-dlp is reading the page.
- `downloading`: bytes are flowing.
- `processing`: ffmpeg is merging or converting.

## Error codes

| Code | Meaning |
|---|---|
| `invalid_url` | not an http(s) link |
| `unsupported_url` | no extractor for this site, or a plain file link that isn't audio/video |
| `unavailable` | private, removed, region-blocked, or doesn't exist |
| `login_required` | sign-in, age check or bot check; enabling `cookiesFromBrowser` in settings usually helps |
| `live_stream` | live or upcoming stream |
| `playlist_not_supported` | a playlist link was started; start its entries instead |
| `network` | DNS, connection, TLS or server error |
| `forbidden` | HTTP 403 |
| `format_unavailable` | the requested format doesn't exist for this video |
| `disk_full` | no space left |
| `tool_missing` | yt-dlp (or ffmpeg, when needed) not found |
| `not_found` | unknown download id |
| `invalid_state` | the action isn't allowed in the current state, or the app is shutting down |
| `invalid_settings` | a setting or option out of range (`maxConcurrent` 1–10, absolute folders) |
| `timeout` | the site took too long (metadata: 90 s) |
| `storage` | local database error |
| `io` | local file error |
| `busy` | another Gravix process owns the data folder |
| `unknown` | anything else; `message` carries yt-dlp's text |

## Settings

| Field | Default | Notes |
|---|---|---|
| `downloadDir` | `~/Downloads` | absolute path |
| `maxConcurrent` | `3` | 1–10; raising it starts queued downloads at once |
| `defaultFormat` | `{ kind: "default" }` | used when `start_download` gets no format |
| `cookiesFromBrowser` | `null` | `"chrome"`, `"firefox"`, `"safari"`, … for sites that need a login |
| `ytDlpPath`, `ffmpegPath`, `denoPath` | `null` | override tool locations; otherwise found automatically |
