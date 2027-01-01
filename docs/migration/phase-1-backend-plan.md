# Gravix Phase 1: backend core implementation plan

Status: built 2027-01-01, with all six "done" checks passing (see §13). Plan date: 2027-01-01.

## 1. Goal and "done"

Paste a link → fetch video metadata → start the download → follow its progress → pause, resume, cancel, retry or remove it. Downloads survive an app restart. The whole thing is exposed as Tauri commands and events, so the frontend can be built against a finished API. A CLI drives the same core for manual testing today.

**Done means all of these pass:**
1. `cargo clippy --all-targets --all-features --locked -- -D warnings` is clean, and `cargo test` is green (unit tests, integration tests with a fake yt-dlp, Tauri IPC tests).
2. Through the CLI:
   - a YouTube video and a video from one other site both download
   - `ffprobe` shows a video stream and an audio stream in each file
3. Pausing mid-download leaves **no** yt-dlp or ffmpeg process. Resume continues from the partial file, with "Resuming download at byte N" in the log.
4. Killing the app mid-download and restarting shows the item as `paused`, and it resumes.
5. The Tauri app launches once with a placeholder page, and the commands work through IPC.
6. Everything still works with a stripped environment: `env -i HOME=$HOME PATH=/usr/bin:/bin`.

**Out of scope for phase 1:**
- The multi-connection engine for plain file links. yt-dlp would happily "download" a `.zip` (verified: its generic extractor returns it as a direct link with `ext: unknown_video`), so the core rejects direct links whose extension isn't audio/video with `unsupported_url`. Direct `.mp4`/`.mp3` links are allowed.
- Browser extension, converter, scheduler, updater, signing
- Bundling or managing yt-dlp, ffmpeg and Deno (phase 1 uses the copies on this machine)
- Any real UI

## 2. How the two skills shape the code

### rust-best-practices
| Rule | Applied as |
|---|---|
| Lints (ch. 2) | `[workspace.lints]`: `clippy::all` = deny as a group with `priority = -1`, so individual lints can override it; `redundant_clone` = deny; `rust.missing_docs` = warn for `gravix-core`. **`pedantic` stays out of the gate**: with `-D warnings` every pedantic warning would become an error. Run it occasionally by hand. `#[expect(lint)]` with a reason, never `#[allow]`. |
| No `unwrap`/`expect` outside tests (ch. 4) | Enforced by `clippy::unwrap_used` and `clippy::expect_used` = deny, with `clippy.toml` allowing them in tests. This includes Tauri's `run()`: log the error and exit with a non-zero code instead of `.expect(...)`. |
| `thiserror` for the library, `anyhow` only in binaries (ch. 4) | `gravix-core` returns `CoreError` (a `thiserror` struct with an `ErrorCode` enum plus a message). `gravix-cli` uses `anyhow`. The Tauri layer returns `CoreError` directly. |
| Borrow, don't clone (ch. 1, 3) | Functions take `&str`, `&Path` and `&[T]`; clones only for `Arc` handles and data handed to spawned tasks. Tauri async commands take owned `String`s, as Tauri requires. |
| Static over dynamic dispatch (ch. 6) | No `dyn` process-runner trait for mocking. Tests use a **fake yt-dlp executable** behind the same code path, so production code has no test-only abstraction. |
| Type-state (ch. 7) | **Not used for `DownloadState`.** States are stored in the database, come from a child process at runtime, and are driven by UI calls, which is the "runtime flexibility required" case. Transitions are checked in one function, `transition_allowed(from, action)`, which has its own unit tests. |
| Comments (ch. 1, 8) | `//!` doc on every module, `///` on every public item, with `# Errors` sections on fallible public functions. `// SAFETY:` on the `libc` calls. TODOs only with an issue number. |
| Tests (ch. 5) | One behaviour per test, with names like `parse_line_returns_progress_when_total_is_null`, grouped in a `mod` per unit. `rstest` cases for tables (error classification, selectors). `assert_matches!` (stable since 1.96; toolchain is 1.101). |
| Imports (ch. 1) | std → external → workspace → `super`/`crate`. `rustfmt.toml` holds `group_imports`/`imports_granularity` for occasional `cargo +nightly fmt`; stable `cargo fmt` is the gate. |

### tauri-v2
| Rule | Applied as |
|---|---|
| Thin `main.rs`; all logic in `lib.rs` | `src-tauri/src/main.rs` only calls `gravix_app_lib::run()`. `lib.rs` has `#[cfg_attr(mobile, tauri::mobile_entry_point)]`, and `[lib] crate-type = ["staticlib", "cdylib", "rlib"]`. |
| Register every command | One `generate_handler![…]` listing all 12 commands, with an IPC test per command so a missing registration fails CI. |
| Capabilities | `capabilities/default.json`: `windows: ["main"]`, `permissions: ["core:default"]`. App commands need no extra permission, and no plugins are used in phase 1. |
| Errors across IPC | `CoreError` serializes to `{ code, message }` (an object, not a bare string), so the UI can switch on `code`. |
| State | `.manage(Manager)`; commands take `State<'_, Manager>` (exact type). `Manager` is an `Arc` inside, so no outer `Mutex`. |
| Don't block the main thread | `setup` only opens SQLite and resolves tool paths (file checks, no child processes), inside `tauri::async_runtime::block_on` so the manager's background tasks get a runtime. Tool version probing runs asynchronously on `tools_status`. |
| Placeholder page without a bundler | `app.withGlobalTauri: true`, so plain JS can use `window.__TAURI__`. |
| No hard-coded paths | Data folder from `app.path().app_data_dir()`, download folder from settings (default `~/Downloads`). |
| Events vs channels | **Events.** Download progress is global: many downloads that outlive any single `invoke`, a possible page reload, and later more than one window. Channels are tied to one command call, so they fit worse. Progress is batched to one `gravix://progress` event every 250 ms, keeping event traffic low whatever the number of downloads. |

## 3. Layout

```
Cargo.toml                 workspace: members, [workspace.lints], shared deps
rustfmt.toml  .cargo/config.toml (ts-rs export settings)
crates/gravix-core/        library, no Tauri dependency
  src/lib.rs               //! crate docs, re-exports, event name constants
  src/error.rs             CoreError { code: ErrorCode, message }
  src/model.rs             Download, DownloadState, FormatChoice, DownloadOptions,
                           ProgressUpdate, CoreEvent, Settings, ToolsStatus, MediaInfo…
  src/tools.rs             find yt-dlp / ffmpeg / deno (override → app bin dir → PATH → Homebrew)
  src/url.rs               accept http/https only, trim whitespace, reject credentials-only junk
  src/ytdlp/mod.rs         fetch_metadata(): run `-J` with timeout, parse
  src/ytdlp/args.rs        argv builders, format selectors, output template
  src/ytdlp/parse.rs       marker-line parser, -J parser, stderr → ErrorCode
  src/progress.rs          combine per-stream progress into one percent/ETA
  src/process.rs           spawn in own process group; stop = SIGTERM → 3 s → SIGKILL
  src/store.rs             SQLite: downloads, settings; migrations; recovery queries
  src/lifecycle.rs         transition_allowed(state, action)
  src/manager.rs           Manager: public API, queue, concurrency, job runner, ticker
  tests/fixtures/          trimmed real -J output, fake-yt-dlp script
  tests/manager.rs         integration tests against the fake yt-dlp
crates/gravix-cli/         `gravix info|get|list|resume|tools` (anyhow, clap); Ctrl-C during get/resume = pause
src-tauri/                 gravix-app: lib.rs (builder, commands, event bridge), main.rs,
                           tauri.conf.json, capabilities/default.json, icons/
ui/index.html              placeholder page (paste URL, see events) to prove the app runs
ui/src/bindings/*.ts       generated by ts-rs on `cargo test` (committed)
docs/api.md                the commands and events the frontend calls
```

**Already drafted, before this plan** (not compiled yet; will be revised against the rules above, mainly test style and docs):
- `error.rs`, `model.rs`, `tools.rs`, `ytdlp/args.rs`, `ytdlp/parse.rs`
- the trimmed `video.json` fixture

## 4. Core API (`gravix_core::Manager`)

```rust
/// Read-only snapshot for `gravix list`: no lock, no recovery, never touches running jobs.
pub fn read_downloads(data_dir: &Path) -> Result<Vec<Download>>;

impl Manager {
    /// Takes an exclusive lock on the data folder (`File::try_lock` on `gravix.lock`).
    /// A second opener gets `ErrorCode::Busy`, so it can't run recovery and kill
    /// downloads that another Gravix process owns.
    pub async fn open(data_dir: &Path) -> Result<Manager>;        // lock, DB, settings, tools, recovery, ticker
    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent>;
    pub async fn tools_status(&self) -> ToolsStatus;               // runs --version probes
    pub async fn refresh_tools(&self) -> ToolsStatus;              // re-resolve after install/settings change
    pub async fn fetch_metadata(&self, url: &str) -> Result<MediaInfo>;
    pub async fn start_download(&self, url: &str, opts: DownloadOptions) -> Result<Download>;
    pub async fn pause(&self, id: &str) -> Result<Download>;
    pub async fn resume(&self, id: &str) -> Result<Download>;     // keeps partial data
    pub async fn cancel(&self, id: &str) -> Result<Download>;     // deletes partial data
    pub async fn retry(&self, id: &str) -> Result<Download>;      // fresh start
    pub async fn remove(&self, id: &str, delete_file: bool) -> Result<()>;
    pub async fn list(&self) -> Result<Vec<Download>>;            // newest first
    pub async fn get(&self, id: &str) -> Result<Download>;
    pub async fn settings(&self) -> Settings;
    pub async fn update_settings(&self, s: Settings) -> Result<Settings>;
    pub async fn shutdown(&self);                                  // pause all, wait for processes to exit
}
```

`start_download` needs only a URL. With no options it uses `Settings::default_format`, which defaults to an H.264 + AAC MP4 that plays in QuickTime (up to 1080p on YouTube). The other choices are `best`, `maxHeight`, `audioOnly` (`best`/`m4a`/`mp3`) and an exact `formatId` taken from `fetch_metadata`.

A bare `formatId` (no `+`) becomes `<id>[acodec!=?none]/<id>+ba/<id>`: it's used as-is if it has audio, and otherwise merged with the best audio, so picking a video-only format never produces a silent file.

`pause`, `cancel` and `remove` send a stop signal and **wait for the job to finish**, then return the final state. The job task is the only writer of a download's final state, so a command and a dying process can never race each other.

## 5. Tauri API (frontend contract)

**Commands** (`invoke`; arguments are camelCase in JS; every error is `{ code, message }`):

| Command | Args | Returns |
|---|---|---|
| `fetch_metadata` | `url` | `MediaInfo` |
| `start_download` | `url`, `options?` | `Download` |
| `pause_download` / `resume_download` / `cancel_download` / `retry_download` | `id` | `Download` |
| `remove_download` | `id`, `deleteFile` | `null` |
| `list_downloads` | – | `Download[]` |
| `get_download` | `id` | `Download` |
| `get_settings` | – | `Settings` |
| `update_settings` | `settings` | `Settings` |
| `tools_status` | `refresh?` | `ToolsStatus` |

**Events** (`listen`):

| Event | Payload | When |
|---|---|---|
| `gravix://download-updated` | `Download` | added, state change, title/format resolved, completed, failed |
| `gravix://download-removed` | `{ id }` | removed |
| `gravix://progress` | `ProgressUpdate[]` | at most every 250 ms, only rows that changed |

TypeScript types for every payload are generated from the Rust types (ts-rs), so the frontend can't drift from the backend.

**Event delivery rules:**
- If the bridge falls behind the core's event buffer (`Lagged`), it re-sends `download-updated` for **every** download. A dropped "completed" event can't leave the UI stuck.
- A download's pending progress is cleared **before** its final state is emitted, so a late progress tick can't flip a finished row back to "downloading".

## 6. Download lifecycle

```
queued → starting → downloading → processing → completed
   ↘          ↘            ↘             ↘
    paused ←──── (pause) ───┘             failed ─→ (retry) → queued
    canceled ←── (cancel from any non-terminal state)
```

| Action | Allowed from | Effect |
|---|---|---|
| pause | queued, starting, downloading, processing | stop process group, keep temp dir → `paused` |
| resume | paused, failed | → `queued` (same resolved format, same temp dir) |
| cancel | queued, starting, downloading, processing, paused, failed | stop, delete temp dir → `canceled` |
| retry | failed, canceled, paused, completed (XDM's restart; added in phase 2) | delete temp dir, reset progress, **clear `resolved_format`** (so a `format_unavailable` failure can't repeat forever) → `queued` |
| remove | any (stops it first if active) | delete row; optionally delete the finished file |

Anything else returns `invalid_state`. All of it is checked in one `transition_allowed()` with a unit test per row.

## 7. yt-dlp integration (verified by hand on this machine)

- **Arguments:**
  - always an argv array: `--ignore-config --no-update --color never`
  - URL last, after `--`
  - `--ffmpeg-location <path>` and `--js-runtimes deno:<path>` when the tools are found
  - `--cookies-from-browser <name>` only when set in settings
- **Metadata:** `-J --flat-playlist --no-playlist`. A playlist link lists its entries without extracting each one; a watch link that carries `&list=` returns just the video. 90-second timeout, and the process group is stopped if it runs over.
- **Download output lines**, all confirmed to parse:
  - `--print before_dl:GRAVIX_START {json}`: chosen format IDs, title, id, per-stream sizes, expected file name
  - `--progress-template download:GRAVIX_PROGRESS {json}`: per-stream bytes, total or estimate, speed, ETA
  - `--print after_move:GRAVIX_FILE "<path>"`
  - `--newline --progress`, because `--print` otherwise silences progress
- **Files:** everything yt-dlp writes stays in the download's own folder `<app data>/tmp/<id>`: partial files via `-P temp:<dir>` and the finished file via `-P home:<dir>/final`. When yt-dlp reports the final path, the core **moves** the file to the destination folder, adding ` (1)`, ` (2)`… if the name is taken. Cancel = delete that folder.
  - Why: writing straight into the destination is a real bug (verified). A second download of the same video in a different quality was **silently skipped** ("already downloaded"), and yt-dlp reported the old file as the result.
  - A cross-volume destination falls back to copy + delete.
  - The output template is `%(title).150B [%(id)s].%(ext)s`; a user-supplied name is sanitized with `%` escaped.
- **Resume:** rerun with the **stored format IDs** (e.g. `398+251`), not the selector, and the same temp folder. Confirmed: yt-dlp logs `Resuming download at byte 15542444`. Media URLs expire, so they are never stored.
- **Combined progress:** video and audio each go from 0 to 100%. They're combined using the per-stream sizes from the start line, and once the last stream finishes the state becomes `processing` (merging).
  - A stream reported `finished` counts at its full size, even when yt-dlp omits `downloaded`. That happens on a resume during the second stream, when the first stream is "already downloaded".
- **Guards:**
  - The start line now also carries `n_entries`, `direct` and `ext`.
  - Reject with `playlist_not_supported` only when `n_entries > 1`; the UI starts each entry from the metadata instead. Some sites wrap a single video in a one-entry playlist, and those must still work.
  - `fetch_metadata` unwraps a one-entry playlist, re-extracting the entry so its formats are returned.
  - `direct` with a non-media extension (e.g. `unknown_video`) → `unsupported_url`, at metadata time and at start.
  - `is_live` → `live_stream`.
  - `--playlist-items 1-2`, not `1`: yt-dlp's `n_entries` counts the *requested* items (verified: 1 with `1`, 2 with `1-2` on a 182-entry playlist), so only `1-2` lets entry 1 reveal a playlist. Entry 1 is then rejected before entry 2 starts.
- **Stopping a download:** each job runs in its own process group (`process_group(0)`).
  - Stop sends `SIGTERM` to the whole group, waits 3 s, then sends `SIGKILL`.
  - While waiting, the leader is reaped so its zombie isn't mistaken for a live process.
  - Verified: a `SIGTERM` stop leaves the `.part` file, and the rerun resumed from it.
  - `SIGINT` is skipped on purpose: a process started from a background shell inherits an ignored `SIGINT`.
- **Error mapping:**
  - The last `ERROR:` line maps to `unsupported_url`, `unavailable`, `login_required`, `live_stream`, `network`, `forbidden`, `format_unavailable` or `disk_full`; anything else is `unknown` with yt-dlp's message.
  - A missing yt-dlp is `tool_missing` before launch.
  - A merge format without ffmpeg is `tool_missing` before launch, with a clear message.
- **Environment:**
  - `PYTHONUTF8=1` and `PYTHONIOENCODING=utf-8`
  - `PATH` = the tools' own folders + system folders, so a Finder-launched app works
- **Pipes:** stdout and stderr are read concurrently. The last 50 stderr lines are kept for error reporting.

## 8. Persistence and recovery

- **One owner per data folder.** `Manager::open` holds an exclusive lock on `<app data>/gravix.lock` for its lifetime. The app and the CLI use different data folders; `gravix list` reads without the lock.
- SQLite (`rusqlite`, bundled) at `<app data>/gravix.db`, WAL mode, with a `user_version` migration.
- `downloads(id TEXT PK, state TEXT, created_at INTEGER, pid INTEGER NULL, data TEXT)`:
  - `data` is the `Download` as JSON, so the schema doesn't churn while the model grows.
  - `state` and `created_at` are real columns for sorting and recovery.
- `settings(key TEXT PK, value TEXT)`, holding one JSON row.
- Progress is written at most every 2 s and on every state change. Live progress otherwise lives in memory.
- **On startup:**
  - every `queued`/`starting`/`downloading`/`processing` row becomes `paused`
  - if a row has a `pid`, the process group is killed, but only after confirming it's still a yt-dlp process (`ps -o command=`), to avoid pid reuse
- **On app exit** (Tauri `RunEvent::Exit`, CLI Ctrl-C): `shutdown()` pauses every job and waits for the process groups to exit.

## 9. Concurrency model

- tokio. `Manager(Arc<Inner>)`.
- `Inner` holds:
  - the `Store` (`std::sync::Mutex<Connection>`, only short queries)
  - settings and tools behind `RwLock`s
  - one `tokio::sync::Mutex<Registry>` with the queue and the running jobs
  - a `broadcast::Sender<CoreEvent>` (capacity 1024)
  - the pending-progress map
- **Lock discipline:** the registry lock is never held across process I/O or a wait. Jobs get the stop signal through a `oneshot`.
- **Scheduler:** after every start, stop or settings change, pick queued items while `running < max_concurrent` (1–10, default 3).
- **Ticker:** every 250 ms, drain the pending-progress map into one `Progress` event. It holds a `Weak<Inner>`, so it stops when the manager drops.
- **Tauri bridge:** one task forwards the broadcast receiver to `app.emit(...)`. On `Lagged`, it re-sends every download's current state (§5).

## 10. Tests

| Level | What |
|---|---|
| Unit (in each module) | format selectors, argv (URL after `--`, optional tools omitted), output template escaping, marker parsing (nulls, floats, `NA`), `-J` parsing (real fixture, flat playlist, single-file), error classification (`rstest` table), progress combination (two streams, unknown totals, estimates), state transition table, URL validation, tool lookup |
| Integration (`tests/manager.rs`) with a **fake yt-dlp** script | Each case below is its own test:<br>• success with two streams → completed, file in the destination<br>• same video twice → second file gets ` (1)`, first untouched<br>• private video → `failed/unavailable`<br>• hang → pause leaves no processes (the fake records its child pids; the test checks they're gone)<br>• resumable → pause then resume completes and reuses the resolved format<br>• resume during the second stream → progress still reaches 100%<br>• cancel deletes the temp folder<br>• retry clears the resolved format<br>• playlist with 2 entries rejected; with 1 entry accepted<br>• direct `.zip` → `unsupported_url`<br>• max concurrent = 1 queues the second job<br>• restart recovery turns `downloading` into `paused`<br>• a second `Manager::open` on the same folder → `busy`<br>• no progress event after a download's final state |
| Tauri (`tauri::test` mock runtime) | every command through IPC; errors arrive as `{ code, message }` |
| Live (`#[ignore]`, run with `cargo test -- --ignored`) | real YouTube and Vimeo downloads, `ffprobe` check; not in CI (network-dependent) |
| Manual | CLI in a stripped environment; app launch; kill-and-restart |

## 11. Build order and checkpoints

1. **Workspace hygiene:** lints, `clippy.toml`, rustfmt, toolchain pin (`rust-toolchain.toml`: channel 1.101, `components = ["clippy", "rustfmt"]`), `CLAUDE.md`. Revise the drafted modules to the test and doc rules. *Check: `cargo clippy -D warnings` is clean.*
2. **Pure logic:** `url`, `progress`, `transition_allowed`, parsers, args, all with unit tests. *Check: `cargo test -p gravix-core --lib`.*
3. **`process` and `ytdlp::fetch_metadata`:** a live metadata smoke test via the CLI's `gravix info <url>`.
4. **`store` and `manager`:** the fake-yt-dlp integration suite, then live `gravix get <url>`, pause/resume by hand, and kill-and-restart.
5. **`src-tauri`:** commands, event bridge, capabilities, placeholder page, IPC tests, one real launch.
6. **Contract:** ts-rs bindings plus `docs/api.md`; final clippy, test and stripped-environment run.

Each checkpoint is a natural commit point on `development`. I won't commit or push unless you ask.

## 12. Decisions I've defaulted (say if you want different)

- App identifier `dev.gravix.desktop` (reverse-DNS; macOS dislikes a trailing `.app`).
- Default format: H.264/AAC MP4 (≤1080p on YouTube) for compatibility, with `best` available.
- Max 3 simultaneous downloads.
- Cookies from the browser: off by default; a setting turns it on when a site demands login or a bot check.
- The CLI uses its own data folder (`…/dev.gravix.desktop/cli`), so it never fights the running app over the same database.
- Licence: still your open decision (D1 in the migration plan); none is set in the manifests.

## 13. Build results and follow-ups (2027-01-01)

**Checks run:**
- `cargo clippy --all-targets --all-features --locked -- -D warnings`: clean.
- `cargo test --workspace`: 349 tests pass:
  - 286 core unit tests, including crash recovery against a live fake process
  - 42 integration tests against `tests/fixtures/fake-yt-dlp`
  - 17 Tauri IPC tests: every command, plus the event bridge end to end with the fake yt-dlp
  - 4 CLI/doc tests
- Mutation sweep over the guards: every mutant is caught:
  - playlist, direct-link and live checks; `--playlist-items 1-2`
  - pending-progress clear; unique-name reservation
  - orphan kill; cancel-after-stop; URL host check; finished-stream sizing
- Live, through the CLI:
  - YouTube and Dailymotion (HLS) download, and ffprobe shows H.264 + AAC for both.
  - Pausing a 170 MB YouTube download with SIGINT leaves no yt-dlp or ffmpeg. Resume continued from 4.1 MB, and its first tick was 4.69 MB.
  - After the CLI was killed, reopening marked the row `paused`, and resume continued from 82 MB to completion.
  - `env -i HOME=$HOME PATH=/usr/bin:/bin` finds all three tools and downloads.
- Every format choice works on YouTube, and ffprobe confirms each:
  - `mp3` and `m4a` give audio only; `audio` keeps the original Opus.
  - `best` gives AV1 + Opus in MKV.
  - A video-only id (`133`) gets merged with audio.
- The desktop app:
  - The placeholder page shows tool versions returned by `tools_status` over real IPC.
  - A download started from the page shows live `progress` and `download-updated` events.
  - Quitting through AppKit while downloading runs `RunEvent::Exit` → `shutdown()`: the row is `paused` and no yt-dlp is left.
  - A second copy logs `busy` and exits with code 1.

**Changed from the plan during the build:**
- `--playlist-items 1-2` (see §7).
- The final state is published and the job deregistered under one lock, so `retry`/`resume` right after a `failed` event never sees "still running".
- stdout and stderr are read lossily, so a non-UTF-8 byte can't stall a job.
- A `fetch_metadata` one-entry playlist whose entry already carries formats is parsed directly, with no second run.
- The CLI pauses on SIGTERM as well as Ctrl-C.
- The placeholder page shows tool status.
- The Tauri app opens the manager between `build()` and `run()`, not in a `setup` hook. Tauri panics when a setup hook fails (verified: a second copy crashed with exit 134). Now `busy` or a database error logs and exits with code 1.
- CSP adds `connect-src ipc: http://ipc.localhost` for Tauri's IPC transport.
- `cancel` clears a failed download's error.
- **Dropped:** the `#[ignore]` live tests from §10. Live coverage is the manual CLI and app runs listed above, because network tests against real sites are flaky by nature. Add them later if CI gets a network lane.

**Follow-ups (not done; outside phase 1):**
- A format whose audio codec yt-dlp doesn't know (e.g. archive.org MP4s) reports `hasAudio: false`. The UI may need a third "unknown" state. `FormatId` selection is unaffected, because `acodec!=?none` lets unknown through.
- Vimeo now needs a login for most videos. It works only with `cookiesFromBrowser` set.
- Windows:
  - `rename` onto the reserved name fails when the target exists, so the move needs `MoveFileEx`/replace.
  - Process groups need job objects.
  - Orphan detection needs a replacement for `ps`.
- YouTube sometimes answers HTTP 403 mid-download (seen once in the app at 9.8 MB). Gravix reports `forbidden`, and the download is resumable. If it gets frequent, look at yt-dlp's PO-token / client options.
- A second app copy exits with a log line. A single-instance plugin that focuses the running window would be friendlier.
