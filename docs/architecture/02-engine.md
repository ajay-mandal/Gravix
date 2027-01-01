# 02. One engine run

Back to [the index](README.md).

`engine::run(job, probe, stop, emit)` downloads one file until it completes, fails or is
stopped. It is built from four layers:

```mermaid
flowchart LR
    RUN["run()<br/>restart loop"] --> PREP["prepare()<br/>resume or start fresh"]
    RUN --> TR["transfer()<br/>scheduler loop"]
    TR --> W1["worker: work()<br/>segment 0"]
    TR --> W2["worker: work()<br/>segment 1"]
    TR --> WN["worker: work()<br/>segment n"]
    W1 --> CH["check()<br/>is this the right response?"]
    W1 --> ST["stream() → flush()<br/>write at position"]
```

## `run`: the restart loop

```mermaid
stateDiagram-v2
    [*] --> Prepare
    Prepare --> Failed: inconclusive answer (page, error status, no response)
    Prepare --> Transfer: part file ready, Confirmed event
    Transfer --> Completed: every segment finished
    Transfer --> Stopped: stop fired (pause / cancel)
    Transfer --> Failed: I/O error or a segment gave up
    Transfer --> Reprobe: a response didn't match the file (first time)
    Reprobe --> Prepare: probe the original URL again
    Transfer --> Failed: mismatch again in the same run → unavailable
    Completed --> [*]
    Stopped --> [*]
    Failed --> [*]
```

A "mismatch" is a response that proves the server no longer serves the journal's bytes: a 206
with the wrong start or total, validators that disagree, a 200 of a different length, or a 416.
The run saves the journal and probes again. `prepare` then decides what the mismatch means; see
[04-resume-and-journal.md](04-resume-and-journal.md).

## `prepare`: resume or start fresh

```mermaid
flowchart TD
    A["prepare(probe)"] --> B{"probe target"}
    B -- "None (error status)" --> E1["Err: mapped status<br/>part file kept"]
    B -- Page --> E2["Err: unavailable<br/>'the link no longer points at the file'"]
    B -- File --> C{"journal exists?"}
    C -- no --> F["fresh"]
    C -- yes --> D{"same file?<br/>and probe resumable<br/>and journal resumable"}
    D -- yes --> O{"part file opens?"}
    O -- yes --> R["resume: SegmentTable::from_records<br/>check free space for the rest (in the part file's folder)"]
    O -- "not found" --> X["discard journal"] --> F
    D -- no --> X
    F --> N["name = Content-Disposition / URL / MIME<br/>folder = its category's (sortByCategory, folder pending) or the download's<br/>check free space for total"]
    N --> P["create <name>.part (create_new, numbered if taken)<br/>set_len(total): sparse preallocation"]
    P --> J["save journal at once<br/>(before any byte is fetched)"]
```

## `transfer`: the scheduler loop

`transfer` builds one `Shared` value for the run, shared by the scheduler and every worker
through an `Arc`:

```mermaid
classDiagram
    class Shared {
        table : Mutex~SegmentTable~
        file : Arc~File~ the part file
        client : Client
        original : Url as given
        url : Mutex~Url~ pinned final URL
        total : Option~u64~
        etag
        last_modified
        limiters : global and the download's own
        if_range() : strong ETag, else Last-Modified
    }
```

- **Splitting** is on only when the file is resumable and its length is known. Otherwise there
  is exactly one connection.
- **The connection cap** starts at `max_segments` and can only go down during a run (see
  [05-errors-and-retries.md](05-errors-and-retries.md)).
- **The pinned URL** is the probe's final URL after redirects. It lives in memory for this run
  only and is never stored, because signed links expire.

The loop itself:

```mermaid
flowchart TD
    L["loop"] --> AF{"all segments finished?"}
    AF -- yes --> DONE["Done"]
    AF -- no --> PL["plan(cap, 256 KiB, split, now)<br/>retry due segments, then split the largest"]
    PL --> SP["spawn a worker per planned segment<br/>(segment 0 gets the probe's open response, once)"]
    SP --> SEL{"select!"}
    SEL -- "stop fired" --> STOP["Stopped"]
    SEL -- "a worker ended" --> END{"how?"}
    END -- Finished --> REL["release segment"] --> L
    END -- "Gone / Cancelled" --> L
    END -- "I/O error" --> FAIL["Failed"]
    END -- mismatch --> CHG["Changed"]
    END -- "network / status failure" --> SF["segment_failed()<br/>backoff, cap, give-up rule"]
    SF -- "keep going" --> L
    SF -- "give up" --> FAIL
    SEL -- "250 ms tick" --> TK["emit Progress (bytes, speed over 3 s, connections, segment map)<br/>track time of last new byte"]
    TK --> CP{"2 s since last save?"}
    CP -- yes --> SAVE["checkpoint(): fsync, then save journal<br/>emit Saved"] --> L
    CP -- no --> L
```

After the loop, every worker gets the cancel signal and the scheduler **waits for all of them**,
including any write still in flight. Then:

| Outcome | What happens |
|---|---|
| Done | Unknown length: cut the file to the bytes received. Then `sync_all`, and return the journal (total now known) |
| Stopped | Final checkpoint, so resume continues from exactly these bytes |
| Failed | Final checkpoint; the part file stays for a later resume |
| Changed | Checkpoint, so `prepare` can resume from it if the file turns out unchanged |

## A worker: `work`

One tokio task per active segment. It loops over connections until its segment is complete:

```mermaid
sequenceDiagram
    participant W as worker (segment k)
    participant T as SegmentTable
    participant S as Server
    participant F as .part file

    W->>T: restart_point(k) → (from, end)
    alt segment gone (absorbed by a neighbour)
        W-->>W: End::Gone
    end
    W->>S: GET pinned URL<br/>Range: bytes=from-(end-1)<br/>If-Range: strong ETag or Last-Modified
    S-->>W: response headers
    W->>W: check(): right bytes? returns where the body ends
    loop body chunks (batched up to 256 KiB)
        W->>W: limiter.acquire(batch)
        W->>T: reserve(k, n) → (position, allowed)
        W->>F: write_all_at(position) in spawn_blocking
        W->>T: commit(k, n)
        opt segment reached its end
            W->>T: absorb_next(k): take over an untouched neighbour
        end
    end
    alt body ended where it was asked to, segment grew past it
        W->>W: reconnect for the rest (same loop)
    else body ended early
        W-->>W: End::Failed(broken)
    else segment complete
        W-->>W: End::Finished
    end
```

### `check`: accepting a response

| Status | Accepted when | Otherwise |
|---|---|---|
| 206 | `Content-Range` starts at `from`, the total matches, and the validators agree | mismatch |
| 200 | Validators agree, the length matches, and `from == 0` | length or validators differ: mismatch. At `from > 0`: retryable "ignored the range request" |
| 416 | never | mismatch (the file shrank) |
| 401, 403, 404, 410 | never | re-resolve the link once (it may have expired), else a final status |
| anything else | never | status failure (retryable for 408, 429, 500, 502, 503, 504) |

`check` returns **where the response body ends** (the `Content-Range` end for a 206; the total,
or "unknown", for a 200). When the body ends, `stream` compares how far the segment got with
that point. Reaching it cleanly means the response is complete, even if the segment has grown
since (by absorbing a neighbour); anything short of it is a broken connection.

## Events

| Event | When | Manager does |
|---|---|---|
| `Confirmed { name, total, resumable, downloaded }` | after every `prepare` | sets the title, size and resumable flag; state `downloading` |
| `Progress { downloaded, total, speed, connections, segments }` | every 250 ms | queues a `ProgressUpdate`, coalesced per download, sent every 250 ms |
| `Saved { downloaded }` | after each checkpoint | writes `downloaded_bytes` to the database |

The database only records bytes the journal can vouch for (`Saved`), so the list after a crash
never claims more than resume will find.
