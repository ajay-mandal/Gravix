# Gravix core architecture

How a download moves through `gravix-core`, with the emphasis on the segmented HTTP engine
(`crates/gravix-core/src/http/`). The engine is a port of XDM's `SegmentDownloader`, with the
improvements listed in `docs/migration/MIGRATION_PLAN.md` §4.3. The decisions behind it are in
`docs/migration/phase-2-engine-plan.md`; these pages explain how the code works.

| Page | What it covers |
|---|---|
| [01-routing.md](01-routing.md) | The probe, and how a link is sent to the engine or to yt-dlp |
| [02-engine.md](02-engine.md) | One engine run: prepare, the scheduler loop, workers, completion |
| [03-segments.md](03-segments.md) | The segment table: reserve/commit, splitting, the needy-chunk merge |
| [04-resume-and-journal.md](04-resume-and-journal.md) | The part file, the journal, checkpoints, resume and restart decisions |
| [05-errors-and-retries.md](05-errors-and-retries.md) | Failure classes, backoff, give-up rules, the connection cap, expired links |
| [06-efficiency.md](06-efficiency.md) | Why it is fast and cheap: one write per byte, no assembly, few syscalls and locks |

## The layers

```mermaid
flowchart TB
    subgraph UI["ui/ (web frontend)"]
        FE["invoke() / listen()"]
    end
    subgraph APP["src-tauri (gravix-app)"]
        CMD["tauri::command wrappers"]
        BR["event bridge"]
    end
    subgraph CLI["crates/gravix-cli"]
        GX["gravix get / resume / list"]
    end
    subgraph CORE["crates/gravix-core (no Tauri dependency)"]
        MGR["Manager<br/>queue, states, settings"]
        STORE[("SQLite (WAL)<br/>downloads, settings,<br/>engine_state journal")]
        subgraph HTTP["http/"]
            PROBE["probe.rs<br/>first request"]
            ENG["engine.rs<br/>scheduler + workers"]
            SEG["segments.rs<br/>segment table"]
            LIM["limiter.rs<br/>token buckets: global, per download"]
            NAME["naming.rs<br/>file names"]
        end
        YTDLP["ytdlp/<br/>yt-dlp + ffmpeg child processes"]
    end
    FE --> CMD --> MGR
    MGR -- CoreEvent broadcast --> BR --> FE
    GX --> MGR
    MGR --> PROBE
    MGR --> ENG
    MGR --> YTDLP
    ENG --> SEG
    ENG --> LIM
    ENG --> NAME
    ENG --> STORE
    MGR --> STORE
```

- **Manager** owns every download's state machine, the queue (`maxConcurrent` jobs at once),
  the settings and the event stream. It decides per run whether the engine or yt-dlp handles
  a download.
- **The engine** downloads one plain file over up to `maxSegments` (default 8, range 1–32)
  parallel HTTP connections into a single preallocated `<name>.part` file.
- **yt-dlp** handles pages (YouTube and other sites), manifests (HLS/DASH) and audio
  extraction. It runs as a child process group.
- **SQLite** holds downloads and settings, plus the engine's resume journal (`engine_state`).

## One download, end to end

```mermaid
sequenceDiagram
    autonumber
    participant UI as UI / CLI
    participant M as Manager
    participant P as probe()
    participant E as engine::run
    participant S as Server
    participant DB as SQLite

    UI->>M: start_download(url)
    M->>DB: insert row (queued)
    M->>M: scheduler picks it (slot free)
    M->>P: GET url, Range: bytes=0-
    P->>S: request
    S-->>P: 206 headers (body not read yet)
    P-->>M: Probe {total, resumable, etag, type, ...}
    M->>M: target() = File → kind = File
    M->>E: run(job, probe)
    E->>DB: journal (part path, validators, segments)
    E->>S: segment 0 keeps streaming the probe's body
    E->>S: segments 1..7: Range requests
    loop every 250 ms
        E-->>M: Event::Progress
        M-->>UI: CoreEvent::Progress (coalesced)
    end
    loop every 2 s
        E->>E: fsync the part file
        E->>DB: save journal snapshot
    end
    E-->>M: Completed {part, name}
    M->>M: rename .part → final name
    M->>DB: delete journal, state = completed
    M-->>UI: CoreEvent (completed)
```

## Source map

| File | Role |
|---|---|
| `manager.rs` | `execute` (routing), `execute_file` (engine events → download row), `execute_media` (yt-dlp) |
| `http/mod.rs` | `client()` (shared reqwest client), status and transport error mapping, `Content-Range` parser |
| `http/probe.rs` | `probe()`, `Probe::target()` (file or page), `is_media()`, `file_name()` |
| `http/naming.rs` | Content-Disposition / URL / MIME naming, sanitising, numbered names |
| `http/segments.rs` | `SegmentTable`: pure logic, no I/O |
| `http/limiter.rs` | `Limiter`: a token bucket; one global for all downloads, and one per download |
| `http/engine.rs` | `run`, `prepare`, `transfer`, `work`, `check`, `stream`, `flush` |
| `store.rs` | `save_journal` / `load_journal` / `delete_journal` on `engine_state` |
