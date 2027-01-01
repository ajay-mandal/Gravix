# 04. Part file, journal and resume

Back to [the index](README.md).

## On disk

```mermaid
flowchart LR
    subgraph OUT["output folder"]
        PART["video.mp4.part<br/>preallocated to the full size (sparse)"]
        FINAL["video.mp4<br/>(after the rename)"]
    end
    subgraph DB["gravix.db (SQLite, WAL)"]
        DL["downloads row<br/>state, kind, resumable, downloaded_bytes"]
        ES["engine_state row<br/>id → journal JSON"]
    end
    PART -- "rename at completion<br/>(same folder: no copy)" --> FINAL
    ES -. partPath .-> PART
```

- **One part file** in the destination folder, named `<final name>.part`. It is reserved with
  `create_new` (a numbered name like `a (1).zip` if something took the name) and preallocated
  with `set_len(total)`. On APFS that makes a sparse file: disk blocks are used only as bytes
  arrive, yet every segment can write at its own offset from the start.
- **The journal** is one JSON row in the `engine_state` table (schema version 2):

```json
{
  "partPath": "/Users/me/Downloads/video.mp4.part",
  "fileName": "video.mp4",
  "total": 104857600,
  "resumable": true,
  "etag": "\"abc123\"",
  "lastModified": "Wed, 01 Jan 2025 00:00:00 GMT",
  "segments": [
    { "start": 0,        "end": 52428800,  "written": 31457280 },
    { "start": 52428800, "end": 104857600, "written": 60817408 }
  ]
}
```

The journal never holds the redirected (possibly signed, expiring) URL. Each run resolves the
original link again.

## Checkpoints: never claim bytes that aren't on disk

```mermaid
sequenceDiagram
    participant S as scheduler
    participant T as SegmentTable
    participant F as .part file
    participant DB as engine_state
    S->>T: 1. snapshot records() (written values)
    S->>F: 2. sync_data() in spawn_blocking
    S->>DB: 3. save THAT snapshot
    S-->>S: emit Saved(downloaded)
```

The order matters. The snapshot is taken **before** the sync, so every byte it counts was
written before the sync began and is durable once the sync returns. Bytes written during the
sync aren't in the snapshot; they are simply fetched again after a crash. So after `kill -9` or
a power cut, the journal is at most about 2 s behind and never ahead.

When checkpoints happen:
- right after the part file is created (zero bytes), so a crash can't orphan it
- every 2 s during the transfer
- on pause, after every worker and its in-flight write has finished
- when a run fails or hits a mismatch, so the next attempt starts from the latest bytes

## Resume decisions

On resume (and after a mismatch mid-run) the engine probes again and compares the answer with
the journal:

```mermaid
flowchart TD
    P["new probe"] --> A{"answer"}
    A -- "error status / no response" --> K1["fail with the mapped code<br/>KEEP part file + journal"]
    A -- "web page / manifest<br/>(login page, captive portal, expired link)" --> K2["fail: unavailable<br/>KEEP part file + journal"]
    A -- "a file" --> S{"same file?"}
    S -- "length differs" --> R["discard and start from zero"]
    S -- "ETags on both sides differ" --> R
    S -- "no ETags, Last-Modified on both sides differs" --> R
    S -- same --> RS{"probe resumable<br/>and journal resumable?"}
    RS -- no --> R
    RS -- yes --> C["reopen the part file<br/>continue each segment from written"]
```

"Same file" is one rule, used everywhere: `same_file` on resume, `reresolve` for expired links,
and `check` for every 200 and 206 during a run.
- The lengths must match.
- If both sides have an ETag, the ETags decide.
- Otherwise, if both sides have a Last-Modified date, the dates decide.
- With neither, nothing contradicts.

Resume requests only what is missing. Each unfinished segment asks for
`bytes=<written>-<end-1>` with `If-Range`:
- **A strong ETag** is sent in `If-Range`. A weak one (`W/"…"`) isn't valid there
  (RFC 9110 §13.1.5), so Last-Modified is sent instead, or nothing.
- **If the file changed,** a correct server answers `If-Range` with a 200 carrying the whole new
  file. `check` sees the new validators and triggers a mismatch.
- **If a server ignores `If-Range`** and sends a 206 of the new file, the validators on the 206
  give it away too.

## Restart mid-run

```mermaid
sequenceDiagram
    participant W as worker
    participant T as transfer
    participant R as run
    participant P as prepare
    W-->>T: mismatch (e.g. 206 with a new ETag)
    T->>T: cancel workers, join, checkpoint
    T-->>R: Changed
    R->>R: probe the original URL again
    R->>P: prepare(new probe)
    alt file changed
        P->>P: discard, start from zero
    else same file (a confused server or cache)
        P->>P: resume from the checkpoint
    else page or error
        P-->>R: fail, part file kept
    end
    Note over R: A second mismatch in the same run fails with unavailable
```

## Completion and cleanup

1. **All segments are finished.** For an unknown length, the file is cut to the bytes received.
   Then `sync_all`.
2. **Manager renames** `<name>.part` to `<name>`, or to `<name> (n)` if the name was taken
   meanwhile. It's a same-folder rename, so there's no copy.
3. **The journal row is deleted.**

Cancel, retry and remove call `engine::discard`, which deletes the part file and the journal
row. Pause keeps both.
