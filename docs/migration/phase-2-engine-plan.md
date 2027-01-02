# Gravix Phase 2: segmented HTTP download engine

Migrates XDM's multi-connection download engine (`SegmentDownloader`, `SegmentImpl`,
`AbstractChannel`, `HttpChannel`, `HttpDownloader`) into `gravix-core`. It follows the engine
decisions already recorded in `MIGRATION_PLAN.md` §4.3, and this file says where they apply.

## 1. Goal and "done"

Direct file links (zip, dmg, iso, pdf, mp4 on a plain server, ...) download through Gravix's own
engine with up to 8 parallel connections instead of being rejected as `unsupported_url`. Pages
(YouTube, Vimeo, HLS manifests, anything that answers HTML) keep going to yt-dlp as in phase 1.

Done means:
- `start_download(url)` on a file link downloads it with several connections, shows live
  progress, pauses, resumes after pause and after `kill -9`, cancels and retries.
- `fetch_metadata(url)` on a file link answers with the file name, size and whether it can resume.
- The fault-injection server suite passes: no Range support, 200 instead of 206, dropped
  connections, slow drip, changed ETag, redirects, Content-Disposition variants, unknown length,
  tiny files, 5xx bursts, 401/403/404.
- A large download killed with `kill -9` resumes to a file whose checksum matches, and no extra
  disk is used beyond the final file size (MIGRATION_PLAN Phase 2 exit check).
- clippy, fmt and every test pass; `api.md` and the bindings are updated.

Out of this phase's scope (each stays in the migration plan): Basic/Digest auth and Keychain
(2.7, 2.12), manual HTTP/SOCKS proxy settings (2.8; the system proxy works already, see §4),
queues and scheduler (2.10), post-completion actions and file time (2.11), FTP (2.13), link
refresh (2.14), browser headers and cookies (Phase 5), a per-download speed limit, the
"overwrite" duplicate action, categories, and per-segment bars in the UI.

Licence: porting XDM's algorithms makes Gravix a derivative work of XDM (GPL-2.0). This phase
effectively settles migration-plan D1 unless a clean-room rewrite is chosen instead.

## 2. XDM behaviour being ported

| XDM | What it does | Gravix |
|---|---|---|
| First request `Range: bytes=0-` | Learns length, range support, name; this connection keeps streaming | Same. The probe's response becomes segment 0's stream |
| `createChunk` | Up to `maxSegments` (8) active; retry failed segments first; else split the active segment with the largest remainder if remainder ≥ `minSegmentSize` (256 KiB) | Same algorithm, same numbers (`max_segments` is a setting) |
| `splitChunk` | `rem = len - downloaded`; old keeps `rem - rem/2`, new takes the last `rem/2` | Same, measured from the reserved position (§5) |
| `findNextNeedyChunk` + merge | A finished segment absorbs the untouched segment that starts at its end and keeps streaming on its connection | Same. The absorbed segment's connection is dropped |
| `copyStream1` | Reads at most the remaining length; EOF early is an error | Same; early EOF is a retryable error |
| `copyStream2` | Unknown length: read to EOF | Same, single connection |
| `HttpChannel` errors | Retry after 5 s forever; 3xx only on the first request (then the redirected URL is used); non-206 at offset > 0 = `NO_RESUME`; Content-Length mismatch = `NO_RESUME` | Retry with backoff up to 5 s (§5). The probe's final URL is pinned for the run (memory only, §4). A 200 at offset > 0 is checked against the validators before anything is restarted (§6) |
| `chunkFailed` | Waits until no segment is active, then fails the download | Same: a failing segment lowers the connection cap; the download fails only when nothing is active (§5) |
| `saveState` every 5 s (`state.txt`) | Length, segments (offset, length, downloaded), Last-Modified | Journal row in SQLite every 2 s, after `sync_data` on the file (§6) |
| One temp file per segment + `assemble()` | Extra I/O and double disk | One preallocated `<name>.part` in the destination folder, positional writes, rename at the end (§4.3.4) |
| `chunkConfirmed` naming | html without Content-Disposition → `.html`; Content-Disposition name; else extension from MIME if the name has none | Same order (§7) |
| `updateFileName` | Auto-rename `name_1.ext` when taken | Existing phase 1 rule `name (1).ext`, reserved with `create_new` |
| Free-space check | Fails when free space < Content-Length | Same, with `statvfs` before preallocating (`disk_full`) |
| Speed limit | Threads sleep, per download | One global token bucket shared by every connection (§4.3.9); live-changeable |
| No validators | A replaced file resumes into a mix | ETag / Last-Modified stored; `If-Range` on every range request; checked on resume (§6) |

## 3. Routing: engine or yt-dlp

`probe(url)`: `GET` with `Range: bytes=0-` and `Accept-Encoding: identity`, redirects followed.
The download goes to the engine when the answer is 2xx, and:
- it isn't HTML (`text/html`, `application/xhtml+xml`), unless Content-Disposition says `attachment`
  or gives a file name; and
- it isn't a streaming manifest (`application/vnd.apple.mpegurl`, `application/x-mpegurl`,
  `audio/mpegurl`, `application/dash+xml`, or a final URL ending in `.m3u8` / `.mpd`).

One more rule keeps phase 1 working: an audio or video response (`audio/*`, `video/*`, or a media
extension from `MEDIA_EXTS`) goes to yt-dlp when the download asks for `AudioOnly`, because only
yt-dlp converts to mp3/m4a. Every other file goes to the engine whatever the format, since
`default_format` can itself be `AudioOnly`.

Everything else goes to yt-dlp: HTML pages, manifests, any error status and any network error
(yt-dlp then reports its own error, as in phase 1). `fetch_metadata` probes first too; a file
answers `MediaInfo { kind: "file", file: FileInfo { name, size, mimeType, resumable } }`.

The probe runs in the job (state `starting`), never in `start_download`, so queueing stays
instant. It has its own 15 s deadline for the response headers and reacts to pause and cancel.
`Download::kind` is stored only after a conclusive answer: `file` after a 2xx file response,
`media` after a 2xx HTML or manifest response. An error status or a network error sends this
run to yt-dlp without storing anything, so a 503 or a DNS blip on the first start doesn't pin a
file link to yt-dlp. `retry` clears `kind`. Once `kind = file`, a later run never falls back to
yt-dlp: a failed probe is an engine error (§6). Rows written before this phase have no kind;
with bytes already downloaded they stay on yt-dlp.

`start_download` still requires yt-dlp (unchanged); dropping that check for file links is a
follow-up.

## 4. HTTP client

reqwest 0.13 without default features, with `rustls` (OS trust store through
rustls-platform-verifier), `system-proxy` (macOS system proxy settings) and `socks` (manual
SOCKS5 proxies; the `proxy` setting picks system, none or a manual URL, and a change rebuilds the
client for the next download start). No `http2` feature, so
every connection is HTTP/1.1 (§4.3.1) and no decompression feature, plus
`Accept-Encoding: identity` on every request (§4.3.2). One client per manager, shared by all
connections: connect timeout 30 s, read timeout 60 s (XDM's `networkTimeout`), up to 10
redirects, `User-Agent: Gravix/<version>`.

As in XDM, the probe's final URL (after redirects) is used for every segment request of that
run, so all connections hit the same mirror. It lives in memory only (never stored: CLAUDE.md,
expiring URLs); each run starts again from the pasted URL. When the pinned URL answers 401, 403,
404 or 410, it is re-resolved once from the original URL before the status counts as an error
(signed CDN links expire mid-download).

HTTP/2-only servers are a follow-up. A download started with `ignoreCertificateErrors` gets a
client of its own with certificate checks off (through the same proxy), so no verified download
shares its connections; a refused certificate is the `certificate` error, never retried.

## 5. Segment table and workers

`http/segments.rs` is pure logic and has no I/O. A segment is `{ start, end, reserved, written }`
over `[start, end)`:
- `written` counts bytes on disk. It only grows, one contiguous prefix.
- `reserved` is ≥ `written`: the bytes a worker has claimed and is writing now.

A worker claims bytes before writing (`reserve`), then commits them (`commit`). A split cuts at
`reserved + rem - rem/2`, so it can't take bytes a worker is already writing. Segments never
overlap or leave gaps. Property tests (proptest) check this across random reserve, commit, split,
merge, fail and resume sequences.

One table per download sits behind a `std::sync::Mutex` (held briefly, never across `.await`).

**Worker** (one tokio task per active segment):
1. Reset `reserved = written` (a failed write must not leave a hole) and send
   `Range: bytes=<written>-<end-1>` to the pinned URL. `If-Range` carries the stored ETag only if
   it is strong; a weak one (`W/"..."`) is invalid there, so Last-Modified is sent instead, or no
   `If-Range` at all. Segment 0 of a fresh download uses the probe's response instead.
2. Check the response. A 206 must start at `written`, report the stored total and carry
   validators that agree with the stored ones (the rule of §6: ETag when both sides have one,
   otherwise Last-Modified), so a server that ignores `If-Range` can't mix in a new file. A 200
   is accepted when `written == 0` and it covers the whole file. A 200 at offset > 0 is compared
   with the stored validators and length. If they differ, the file changed (§6). If they match,
   the server isn't honouring ranges: splitting stops for this run and the range is left to the
   connections that work.
3. Read chunks into a buffer of up to 256 KiB. For each buffer: take tokens from the limiter,
   `reserve`, then `write_all_at` on a shared `File` inside `spawn_blocking`, then `commit`.
4. When the segment reaches its end, try the needy-chunk merge. If the response still has data
   past that point, keep reading it. When a bounded response ends where it was asked to but the
   segment has grown past it, open a new request for the rest; ending anywhere earlier is a
   broken response.
5. If its segment was split or absorbed away, the worker ends quietly.

**Scheduler** (the job's own loop, `select!` over worker results, a 250 ms tick and the stop signal):
- After each event, run `create_chunks`: retry failed segments whose backoff has passed, then
  split while fewer than `max_segments` are active.
- Each tick pushes a `ProgressUpdate` (committed bytes, speed over a 3 s window, ETA, connections).
- Every 2 s, save the journal.

Errors (XDM's `chunkFailed` waits until no segment is active; so does this):
- **Local I/O.** `disk_full` (ENOSPC) and other I/O errors (`io`) stop every worker and fail the
  download at once.
- **Connection-level.** This covers:
  - no response at all: DNS, connect and TLS errors, a timeout before the headers
  - broken responses: resets and early EOF
  - 408, 429, 500, 502, 503, 504
  - 401, 403, 404 and 410 on an extra connection while another one streams (servers that cap
    connections per IP answer like this)

  The segment becomes inactive, with a backoff of 0.5, 1, 2, 4, then 5 s. A status failure
  lowers this run's connection cap to the number still active (at least 1), so the range is
  picked up by a working connection (split, merge or retry) rather than hammering the server.
- **When the download fails.** Only when no segment is active and the last failing one can't go
  on:
  - no response at all: when no byte has arrived for 5 minutes. XDM retried every 5 s forever;
    this keeps that for network outages but still ends a dead link.
  - broken responses and retryable statuses: 7 failures in a row without receiving a byte
  - other statuses: at once

  The last error gives the code:
  - 401 / 407: `login_required`
  - 403: `forbidden`
  - 404 / 410 and other 4xx: `unavailable`
  - timeouts: `timeout`
  - everything else: `network`
- **File changed.** A 200 whose validators or length differ, a Content-Range with a different
  total, or a 416. This is §6's restart.

## 6. Storage, journal and resume

- **Part file.** The final name is resolved first (§7). Then `<name>.part` is reserved with
  `create_new` in the destination folder and preallocated with `set_len` (sparse on APFS).
- **Journal.** A new table, `engine_state(id TEXT PRIMARY KEY, data TEXT)` (schema
  `user_version` 2), stores `{ partPath, fileName, total, resumable, etag, lastModified,
  segments: [{ start, end, written }] }`. The first save happens right after the part file is
  created, before any byte is fetched, so a crash can't orphan it. After that it is saved every
  2 s and on pause, always in this order: snapshot the table's `written` values, run `sync_data`
  (in `spawn_blocking`), then save **that snapshot**. The journal therefore never claims bytes
  that weren't synced (§4.3.3). Pause first joins the workers and their in-flight writes, then
  takes the final snapshot.
- **Resume.** Probe again and compare with the journal.
  - **Inconclusive answer: keep the part file and the journal.** This covers an error status, a
    network error, or an HTML or manifest answer where the original was a file (expired link,
    captive portal, login page). The run fails with the mapped error (or `unavailable`, "the link
    no longer points at the file"). It never falls through to yt-dlp, and nothing is deleted.
  - **Valid file answer, restart from zero** (delete the part file and the journal, then start
    fresh) only when:
    - the length differs
    - both sides have an ETag and it differs
    - neither has an ETag but both have Last-Modified and it differs
    - the server truly can't resume: it answers 200 to the probe **and** the original download
      was already marked non-resumable

    A server that answered 206 before and 200 now gets the §5 step 2 check on its validators.
  - **Otherwise**, reopen the part file and continue with the journal's segments.
- **Restart mid-run.** A response that doesn't match the file stops the run: the journal is
  saved, the URL is probed again, and the probe is judged as on resume. A page or an error
  status fails and keeps the part file; a changed file starts from zero; an unchanged file
  continues from the journal. This happens once per run. A second mismatch in the same run
  fails with `unavailable` ("the server's answers don't match the file").
- **Completion.** For an unknown length, cut the part file to the bytes received (an earlier,
  longer attempt may have left bytes past the end). Sync the file. Rename `<name>.part` to the final name with the existing
  `move_to_destination`, which is changed to take the target file name (it currently derives
  it from the source, which would keep `.part`). It reserves a free name with the existing rule
  if something took it meanwhile. Then delete the journal row. A same-folder rename never copies.
- **Cleanup.** Cancel, retry and remove delete the part file and the journal row, in the same
  place that already deletes the work folder.
- **Non-resumable downloads.** This covers no range support and unknown length. There is one
  connection, and pause or a retryable error restarts from zero. `Download::resumable = false`
  lets the UI say so (§4.3.6).

## 7. File naming

Order, as in XDM's `chunkConfirmed` and §4.3.7:
1. **Content-Disposition.** RFC 5987 `filename*=UTF-8''...` first, then `filename=` (quoted or not).
2. **Final URL.** The last path segment after redirects, without the query, percent-decoded.
3. **Fallback.** `download`.
4. XDM's HTML rule (an HTML answer without Content-Disposition gets `.html`) is not ported:
   after routing (§3), the engine only sees HTML when Content-Disposition is present, so it
   could never apply.
5. **Missing extension.** A name with no extension gets one from the MIME type (XDM's `MimeUtil`
   table plus common modern types).

Sanitize for macOS and Windows:
- Drop path separators, control characters and `: * ? " < > |`.
- Trim dots and spaces at the ends.
- Avoid Windows reserved names.
- Cap the name at 255 bytes, keeping the extension.

`DownloadOptions.filename` replaces the stem and keeps the resolved extension.

## 8. API changes

- `Download`:
  - `kind: "media" | "file" | null`
  - `resumable: boolean | null`
- `ProgressUpdate`:
  - `connections: number | null` (null for yt-dlp)
- `MediaKind`: adds `file`.
- `MediaInfo`: adds `file: FileInfo | null`, where `FileInfo` is `{ name, size, mimeType, resumable }`.
- `Settings`:
  - `maxSegments` (default 8, 1–32)
  - `speedLimit` (KiB/s, 0 = off; applies live to running downloads). The token bucket's
  burst is one second of rate (at least 16 KiB), and each take is capped to the burst, so a
  small limit can't deadlock and eight connections keep receiving data rather than stalling
  until the server drops them.
- No new commands or events. No new error codes: the existing codes cover every case in §5.

## 9. Module layout

```
crates/gravix-core/src/http/
  mod.rs       client builder, request helpers, error classification
  probe.rs     first request, ProbeInfo, routing decision
  naming.rs    Content-Disposition, URL name, MIME extensions, sanitising
  segments.rs  segment table (pure) + property tests
  limiter.rs   global token bucket
  engine.rs    run_file: workers, scheduler loop, journal, restart
crates/gravix-core/tests/support/server.rs   fault-injection HTTP server (tokio, hand-rolled
                                             HTTP/1.1 so faults can cut bytes anywhere)
```
`manager.rs` gets a second branch in `execute`: probe → `kind` → yt-dlp (unchanged) or
`run_file`. `store.rs` gets the `engine_state` table.

## 10. Tests

- **Unit tests:** naming (table of Content-Disposition and URL cases), routing decisions,
  segment table (split, merge, retry, invariants, proptest), limiter, backoff.
- **Engine tests against the fault server.** The server logs every range it receives, so tests
  can assert that splits really happened and that a resume didn't refetch committed bytes.
  - a multi-connection download is byte-identical
  - splits reach `max_segments`
  - tiny file: one segment
  - no Range support: one connection, `resumable = false`
  - unknown length (chunked)
  - dropped connections recover
  - a 503 burst recovers
  - a fatal status fails with the right code
  - a changed ETag on resume restarts from zero
  - a weak ETag still resumes
  - pause and resume continue from the journal
  - Content-Disposition and redirect naming
  - a redirector alternating between two mirrors with different ETags
  - connection cap (403 / 503 beyond N connections) completes with fewer
  - a signed URL expiring mid-run is re-resolved
  - HTML 200 on resume fails and keeps the part file
  - 503 on the first probe, then OK
  - every request asks for `identity` encoding, and a body sent with `Content-Encoding: gzip`
    anyway is stored byte for byte
  - the speed limit holds the rate
- **Existing tests.** Tests that drive fake yt-dlp currently use `https://fake.test/...`. They
  switch to a local server answering HTML at the same paths, so the probe doesn't depend on DNS.
- **Manager integration tests:**
  - file URLs take the engine, HTML URLs take fake yt-dlp
  - `fetch_metadata` for a file
  - cancel deletes the part file
  - remove deletes the part file
  - crash recovery resumes from the journal
- **CLI test:** `kill -9` during `gravix get`, then `gravix resume`; the checksum matches.
- **Live check:** a large public test file, paused, resumed, killed and resumed; checksum compared.

## 11. Build order and checkpoints

1. reqwest and proptest added; `naming.rs` and `segments.rs` with tests (pure logic).
2. Fault server in `tests/support`; `probe.rs` and the client; routing tests.
3. `engine.rs` with the limiter and journal table; engine tests against the server.
4. Manager wiring, model and settings fields, `fetch_metadata` for files; integration tests.
5. CLI `kill -9` test, live check, clippy / fmt / mutation sweep on the new guards;
   `api.md`, bindings, CLAUDE.md and this file's results section.

## 12. Build results and follow-ups (2027-01-01)

Built as planned: `crates/gravix-core/src/http/` (`mod.rs`, `probe.rs`, `naming.rs`,
`segments.rs`, `limiter.rs`, `engine.rs`), the `engine_state` journal table (schema 2), the
routing branch in `Manager::execute`, the model and settings fields of §8, and the CLI output for
files. Direct file links no longer reach yt-dlp.

Fixed after the final review (each with tests for its class):
- **Needy-chunk merge when bytes are left over.** A segment that completes with part of a
  buffer left takes over the untouched next segment and writes the rest. An earlier mutation
  pass had removed this copy of the merge as redundant; it isn't (an odd-sized file on a server
  that stops honouring ranges failed without it).
- **Where a response ends.** A bounded response that ends where it was asked to, after its
  segment absorbed a neighbour, now reconnects for the rest instead of counting as an early close.
- **Mismatch mid-run.** The part file is no longer deleted before the re-probe: the journal is
  saved and the probe decides (§6 "Restart mid-run").
- **Network outages.** No response at all is retried until no byte has arrived for 5 minutes;
  the 7-failure rule stays for statuses and broken responses (§5).
- **Unknown length.** The part file is cut to the bytes received at completion.
- **Validators on 206.** Range answers are checked with the same ETag/Last-Modified rule as a
  resume, so a server that ignores `If-Range` can't mix two versions of a file.

Verified:
- **clippy and fmt.** `cargo clippy --all-targets --all-features --locked -D warnings` is clean.
- **716 tests pass** (693 when the phase was built; the rest came with the follow-ups below).
  - 618 core unit tests: the engine against the fault server (§10), the `check` table (every
    status and header case), give-up rules, the segment-table property test
  - 76 Manager integration tests (34 of them for files)
  - 17 IPC tests
  - 3 CLI unit tests
  - the CLI `kill -9` test
  - 1 doctest
- **Existing tests.** Tests that used `https://fake.test` now use the local server, so no test
  touches DNS.
- **Test checks.** Hand-written mutation sweeps were dropped for dedicated tools (CLAUDE.md,
  "Checking the tests"):
  - Earlier hand sweeps found real gaps, all now tested: the merge site after `absorb_next`,
    and the `check` end values and header trimming (the `check` table).
  - The last hand sweep was stopped at 98 of 147 mutants. It had left one mutant in the source
    from an earlier run (the offline give-up rule), so its results are void; that line is
    restored.
  - Changed-line coverage (cargo-llvm-cov + covgate): 94.9% of changed lines and 91.9% of
    regions run under a test. Most unrun lines are I/O error branches and the CLI.
  - cargo-mutants, full run over the phase's diff (534 mutants, 55 min with 4 jobs): 382 caught,
    56 timeouts (caught), 55 unviable, 41 missed. Of the missed:
    - 18 can't change behaviour on macOS: Windows or non-Unix code (11), a log-only branch (3),
      the CLI's display (2), a parser step with no effect (1), a repeatable schema step (1).
    - 4 can't happen as the code is called (`commit` of 0 bytes, `release_all` before the table
      is dropped, flush batching) or can't be pinned (the exact free-space boundary in
      `ensure_space`).
    - 19 were real gaps, all now tested and re-checked with cargo-mutants: error message text
      (`error_chain`), a malformed Content-Range, the split threshold (`MIN_SEGMENT`), a taken
      `.part` name and an unwritable folder, resuming with an unopenable part file, the
      free-space check, when the connection cap is lowered, re-resolving to a changed file or
      to a link that expires again (`fail_resumes` in the test server), and the speed window.
      Earlier, the file-download percent and `naming::truncate`'s length were found the same way.
  - Hand checks where cargo-mutants has no same-line mutant (60 mutants, in copies of the tree):
    55 caught, 3 timeouts, 2 missed (journal records not clamped or not sorted in
    `from_records`), both now tested.
  - Test timers are shortened under `cfg!(test)` (backoff a tenth, offline limit 6 s): the suite
    went from about 38 s to 18 s, and the give-up mutants (failures counted while offline, giving
    up at once or never, idle counted from the start or reset every tick, broken responses
    treated as offline) are all still caught.
- **5 GiB exit check** on loopback (release build, a Range-capable server streaming a random
  5 GiB file from disk at about 270 MB/s over 8 connections):
  - `kill -9` with 3.13 GB saved, then `resume`, which continued from 58%
  - the SHA-256 matches the source
  - disk use of the output folder never went over the file size (the sparse `.part`)
- **Live check** against a public 10 MB test file:
  - `info` reports the file.
  - `get` used 8 connections at about 2.5 MB/s.
  - SIGTERM paused with the preallocated `.part` in the output folder.
  - `resume`, then `kill -9`, then `resume` completed.
  - The SHA-256 matches a plain `curl` download.

Follow-ups (not in this phase):
- **yt-dlp for file links.** Done: `start_download` accepts a plain file link when yt-dlp or
  ffmpeg is missing (it probes only then); a page link is still refused with `tool_missing`.
- **Not yet migrated from the MVP list.**
  - Basic auth and Keychain (2.7): done for servers. A 401 with a `Basic` challenge makes the
    probe look up the login saved for the final URL's origin (this session's, then the macOS
    Keychain's, account = origin) and resend once; the login is pinned with the URL for every
    segment of the run, unless that site redirected to another, which gets no login (a chain of
    logins across sites is `unsupported_url` for now). Nothing reaches the database, events,
    logs or argv; a link's `user:pass@` becomes a session login. `save_credentials` / `remove_credentials`,
    `credentials_required` with `CoreError.origin`, CLI `login` / `logout`. yt-dlp never gets a
    Basic login: a page behind one fails with `unsupported_url`. Follow-ups: Digest auth (2.12), a
    list of saved logins (6.9), and a segment refused mid-run after the re-check still says
    `login_required`.
  - manual HTTP/SOCKS proxy: done, the `proxy` setting (system, none, or an http, https,
    socks5 or socks5h URL), also passed to yt-dlp as `--proxy`. A URL with a user name or
    password is refused, so no secret reaches the database.
  - proxy user name and password: done, `save_proxy_credentials` / `remove_proxy_credentials`
    for the manual proxy, kept in the Keychain under its own service (account =
    `scheme://host:port`) or for the session. The HTTP client gets it percent-encoded in the
    proxy URL (HTTP `Proxy-Authorization`, CONNECT, SOCKS5 user/password); yt-dlp reads the
    proxy from a config on stdin (`--ignore-config --config-locations -`), never argv. A proxy
    that wants a login or refuses it is `proxy_login_required`, not retried. The handshake
    refusals (407 to CONNECT, SOCKS5) are recognised by hyper-util's error texts, whose types
    are private: a hyper-util update that changes them makes them `network` again, which the
    tests would catch. yt-dlp sends a non-ASCII proxy password as Latin-1, reqwest as UTF-8.
  - page accounts for yt-dlp (4.3): done, `save_page_credentials` / `remove_page_credentials`,
    kept in the Keychain under a third service ("Gravix page login", account = origin) or for
    the session. Looked up by each page's origin, a single-entry playlist's entry by its own;
    given as `--username` / `--password` in the same stdin config as the proxy, quoted for
    yt-dlp's `shlex` parser (checked against yt-dlp's `parseOpts`). Both are always sent, since
    a user name alone makes yt-dlp prompt. A refused account ("unable to log in", "wrong
    password", …) is `login_required`. yt-dlp's `--username` is global to the run, so an
    embedded player's extractor may see it too; a `--netrc-cmd` per extractor key would scope
    it but needs the key before the run (a follow-up).
  - per-download speed limit: done, the `speedLimit` download option and `set_speed_limit`
  - "overwrite" duplicate action: done, the `overwriteExisting` setting (XDM's checkbox)
  - categories: done, `Download.category` from the file's extension (XDM's lists, compared
    exactly, plus flac, m4a, m4v, dmg, iso, pkg, tar, xz and zst) and the `sortByCategory` and
    `categoryFolders` settings (off by default; XDM's is on). The folder is chosen once the file
    name is known and then kept. Follow-ups: a category in `fetch_metadata`, custom categories,
    editable extension lists, and moving finished files when the settings change.
  - without yt-dlp, a self-signed file link fails with `tool_missing` rather than `certificate`
    (the probe's error isn't shown); a follow-up.
  - per-download TLS opt-out: done, the `ignoreCertificateErrors` option of `start_download` and
    `fetch_metadata` (also yt-dlp's `--no-check-certificates`) and the `certificate` error code.
    Turning it on for an existing download is a follow-up; starting the link again covers it.
  - default queue, "Download later" (2.5): done, the `later` download option (held `paused`
    with `Download.queue = "default"`), `start_queue` / `stop_queue` / `queue_running` and the
    `queue-changed` event. Ported from XDM's `DownloadQueue`: one member at a time, oldest
    first, paused and failed members only, stop pauses the running ones, the running flag not
    saved. Not ported: XDM's pass wraps to the start on the next event, so a failing member
    is retried forever; here each member runs once per start. Follow-ups (with 2.10):
    adding an existing download to the queue or taking one out, and reordering.
  - yt-dlp manager (4.2): done, `install_yt_dlp` / `check_yt_dlp_update` (CLI
    `update-yt-dlp [--check]`). The latest version is the tag `releases/latest` redirects to
    (no GitHub API, no rate limit); the sums and the build are then read from that tag, so two
    releases can't mix. The build is `yt-dlp_macos.zip`, the one-folder build: the one-file
    `yt-dlp_macos` unpacks itself on every run (measured about 5 s per run, once 14 s), the
    folder build starts in 0.15 s after its first run (4.7 s, macOS checking it). It is
    checked against `SHA2-256SUMS` (exact file name: the names are prefixes of one another),
    unpacked with the system's bsdtar into `bin/yt-dlp-<version>/`, and `bin/yt-dlp` becomes
    a link to its program, replaced atomically. The previous version's folder stays for
    downloads still running it; older ones are deleted. Any failure leaves the yt-dlp in use
    as it was. Refused while settings name a `ytDlpPath`. Installed by the app's own client,
    so it carries no quarantine flag. Follow-ups: progress events for the 55 MB download, a
    periodic update check (UI or scheduler), the release's GPG signature (`SHA2-256SUMS.sig`;
    the sums come over HTTPS from the same place as the build, so they catch a damaged
    download, not a replaced release), and Windows (`yt-dlp_win.zip`, no symlink).
    Deno, yt-dlp's JavaScript runtime for YouTube, is installed by the same code, at the same
    time as yt-dlp (both downloads run at once): the latest release's
    `deno-<arch>-apple-darwin.zip`, its tag `v<version>`, checked against the
    `<zip>.sha256sum` beside it, into `bin/deno-<version>/` with `bin/deno` linking to it.
    Always installed, not only when no Deno is found: like yt-dlp, the managed copy is
    searched first, so every machine runs the same Deno (yt-dlp needs 2.3 or newer). Skipped
    while settings name a `denoPath`; a failed Deno install is logged and doesn't fail
    `install_yt_dlp`. Follow-up: a Deno update check in `check_yt_dlp_update`.
  - launch arguments (6a): done, XDM's `-u -o -q -m` (`LaunchRequest`, `Manager::start_launch`)
    and the second-instance hand-off (tauri-plugin-single-instance, registered first, so a
    second launch hands off in `build()` before it opens the data folder). The app's own
    arguments and hand-offs go through one channel, read once the manager is attached. Fixed
    rather than ported: XDM read `-u` only when handed to a running instance, and saved `-q`
    in its settings for good. `-o` follows XDM: a relative folder is inside the download
    folder. The window starts hidden and is shown from code unless `-m`; the Dock shows it
    again. Follow-ups: the new-download window for a launch without `-q` (phase 6), an event
    for a refused launch link, and macOS's "open URL" events (deep links, phase 5).
  - parallel pieces for yt-dlp downloads: deferred (2027-01-02). yt-dlp's `-N`
    (`--concurrent-fragments`) only works on fragmented formats (native HLS and DASH);
    YouTube's usual formats are plain HTTPS read in 10 MB chunks one after another, so `-N`
    alone does nothing there. `--extractor-args youtube:formats=dashy` turns them into DASH
    fragments (same format IDs), which `-N` fetches in parallel, video and audio at once.
    Measured on a 130 MB format over a link that gives about 4 MiB/s: plain, dashy `-N 1`
    and dashy `-N 8` all ran at about 4 MiB/s with identical files, since one connection
    already fills that line. To check before building it: a faster link; formats without a
    known size, which dashy drops; whether `--limit-rate` applies per fragment thread;
    resuming a download paused before the change (a plain `.part`, no `.ytdl`); progress
    lines of two formats interleaving. Item 13 (native streams in Gravix's own engine) is
    the other route.
  - browser headers and cookies (Phase 5)
  - an HTTP/2-only fallback
- **Live `maxSegments` changes.** Done: running downloads read it on every planning pass, kept
  apart from the cap learned from refusals (the smaller one wins). Lowering it starts no new
  connections and stops none.
- **Outage at the start.** Done: a probe that gets no response (at a resume, or the check
  after a mismatch) is repeated with the segments' backoff for up to 5 minutes, the rule a
  run follows for an outage. Pausing stops the wait; giving up keeps the part file.
- **Progress detail.** Done: every file progress update carries the segment map (start, end,
  written, active), read under the same lock as the byte count. A paused download sends no
  progress, so WP 6.4's window has no map for it until it runs again.
