# 06. Why the engine is efficient

Back to [the index](README.md).

Two kinds of efficiency matter for a download manager:
- **Network:** keep the pipe full, with as few requests and wasted bytes as possible.
- **Local:** every byte should cost as little disk, CPU, locking and memory as possible.

## 1. Every byte is written once: no assembly step

XDM writes each segment to its own temp file, then `assemble()` reads all of them back and writes
them into the output file. Every byte is written twice and read once more, and the disk needs
room for two copies at the end.

```mermaid
flowchart LR
    subgraph XDM["XDM"]
        direction TB
        N1["network"] --> T1["temp file seg 1"]
        N1 --> T2["temp file seg 2"]
        N1 --> T3["temp file seg n"]
        T1 --> AS["assemble():<br/>read every byte,<br/>write every byte again"]
        T2 --> AS
        T3 --> AS
        AS --> O1["output file"]
    end
    subgraph GX["Gravix"]
        direction TB
        N2["network"] --> P["one .part file<br/>positional writes<br/>at each segment's offset"]
        P --> R["rename<br/>(metadata only)"]
        R --> O2["output file"]
    end
```

| | XDM | Gravix |
|---|---|---|
| Disk writes per byte | 2 | 1 |
| Disk reads per byte | 1 | 0 |
| Peak disk use | up to 2 × file size | 1 × file size (sparse file, fills as bytes arrive) |
| Finishing a 5 GB file | a full copy (tens of seconds) | one rename (instant) |

Measured on the 5 GiB exit check: disk use of the output folder never went over the file size,
and completion was instant after the last byte.

How it works:
- **Sparse preallocation.** `set_len(total)` makes a file of the full size that uses no blocks
  yet, so segments can write anywhere from the start.
- **Positional writes.** `write_all_at` (`pwrite`) takes its offset as an argument. There is no
  shared file cursor, no seek and no lock on the file, so eight workers write into one `File`
  at once.
- **Same-folder rename.** The `.part` file lives in the destination folder, so the final
  rename never crosses a file system.

## 2. The first request is never wasted

```mermaid
sequenceDiagram
    participant G as Gravix
    participant S as Server
    G->>S: GET, Range: bytes=0-
    S-->>G: 206 + headers
    Note over G: routing, naming, free-space check,<br/>part file, journal
    S-->>G: body bytes → segment 0
    G->>S: splits: Range requests for the other segments
```

A `HEAD` request followed by a `GET` costs one extra round trip and one extra connection. Here,
the routing probe **is** the first segment's request:
- Its headers answer "file or page?", the size, resumability, the validators and the name.
- Its body is already flowing into segment 0 while the other connections are opened.

## 3. Parallelism that rebalances itself

- **Split the largest remainder.** A new connection always takes half of the biggest range
  still unclaimed, so no connection sits idle while another one has a long tail.
- **The needy-chunk merge** reuses an open connection. A segment that finishes takes over its
  untouched neighbour and keeps reading the same response (segment 0's `bytes=0-` stream runs
  to the end of the file) instead of paying for a new request.
- **Leftover bytes are kept.** If a buffer overruns a segment's end, the extra bytes are written
  into the absorbed neighbour rather than fetched again.
- **Nothing below 256 KiB is split.** A new connection costs a round trip plus TCP/TLS setup;
  below that size it would cost more than it saves.

## 4. Few requests when things go wrong

| Situation | Behaviour | Why it is cheap |
|---|---|---|
| Server caps connections (403/429/503) | the cap drops to the number that work | 14 requests instead of 100+ in the test |
| Connection drops mid-body | resume that segment from its `written` offset | only missing bytes are fetched again |
| Pause and resume | one request per unfinished segment, from `written` | the journal knows exactly what is on disk |
| App crash or `kill -9` | the same, from the last checkpoint (at most about 2 s lost) | the 5 GiB check resumed from 58% |
| Expired signed link | re-resolve once, reconnect | no restart from zero |
| Outage | backoff up to 5 s between attempts | no busy retry loop |

## 5. Cheap concurrency

```mermaid
flowchart TB
    subgraph RT["tokio runtime (shared by every download)"]
        SCH["scheduler task<br/>select! over stop, workers, 250 ms tick"]
        W1["worker task"]
        W2["worker task"]
        W3["worker task"]
    end
    subgraph BP["blocking pool"]
        WR["write_all_at / sync_data"]
    end
    TBL["SegmentTable in a std Mutex<br/>held for microseconds,<br/>never across .await"]
    LIM["Limiter<br/>rate: AtomicU64<br/>bucket: Mutex, brief"]
    W1 --> TBL
    W2 --> TBL
    W3 --> TBL
    W1 --> LIM
    W1 -- "spawn_blocking" --> WR
    SCH --> TBL
```

- **Async tasks, not threads.** XDM uses one OS thread per connection. Here each connection is
  a tokio task costing a few KB, and all downloads share one runtime.
- **Blocking file I/O runs off the async threads.** Writes and fsyncs go to `spawn_blocking`, so
  a slow disk never stalls network reads.
- **Short critical sections.** The segment-table mutex is a `std` mutex, held only for a
  reserve or commit (a few comparisons), never across an `.await`. There is no contention worth
  an async lock.
- **Batched writes.** Chunks are collected into buffers of up to 256 KiB before each
  reserve/write/commit. That means fewer syscalls, fewer lock acquisitions and fewer
  `spawn_blocking` hops per byte. The buffer is reused across writes, not reallocated.
- **One shared HTTP client** (rustls, the `proxy` setting) for every download: one TLS
  configuration and one connection pool. It is rebuilt only when the proxy setting changes;
  running downloads keep the client they started with.

## 6. A speed limit that doesn't cost throughput

```mermaid
flowchart LR
    W1["worker 1"] -- "acquire(n)" --> B
    W2["worker 2"] -- "acquire(n)" --> B
    W8["worker 8"] -- "acquire(n)" --> B
    D1["other download"] -- "acquire(n)" --> B
    B["one token bucket<br/>rate = speedLimit<br/>burst = max(1 s of rate, 16 KiB)"]
    W1 -- "then acquire(n)" --> O["this download's own bucket<br/>rate = Download.speedLimit"]
    W8 -- "then acquire(n)" --> O
```

- **One bucket for everything.** XDM slept inside each segment. A single bucket shared by every
  connection of every download keeps the **total** under the limit, whatever the number of
  connections.
- **A second bucket per download.** Each running download also has its own bucket (the
  `speedLimit` download option, changed live with `set_speed_limit`). A write waits for the
  global bucket, then its own, so the smaller limit holds; the batch is the smaller of the two.
  The manager keeps the running downloads' buckets in one map, and a download is saved under
  that map's lock with its bucket's current rate, so a job never writes back an old limit.
- **Debt instead of deadlock.** A batch larger than the available tokens is let through, and
  the bucket goes negative; the next caller waits the debt off. No request is ever split to fit.
- **A changed limit reaches waiting connections.** A waiter remembers the point where its own
  debt is paid (a running count of tokens earned), and a rate change wakes every waiter to
  recompute its wait at the new rate. Clearing the limit lets them go at once and drops the
  debt, so a connection held at a low limit doesn't sleep for minutes after the limit is raised.
- **Smaller batches when limited.** The batch is `rate / 8` (clamped to 4 KiB–256 KiB), so
  eight connections share a small limit smoothly instead of in bursts. A connection reads it
  on every chunk, so it follows a limit changed mid-stream.
- **Unlimited is almost free.** The rate is read with an atomic load, and with no limit
  `acquire` returns at once.
- **Live changes.** Changing the setting applies to running downloads immediately.

## 7. Durability at a fixed, low cost

- **One `fsync` every 2 s** for the whole file, not one per write, followed by one small SQLite
  row update (WAL mode).
- **Bounded loss.** The snapshot → sync → save order means a crash loses at most about 2 s of
  transfer, and the journal never lies.
- **Progress without database writes.** Progress events go to the UI every 250 ms and are
  coalesced per download. Only `Saved` events (every 2 s) touch the database.

## 8. Correctness that avoids re-downloading

Correctness also saves bandwidth. Each of these rules exists so the engine never has to throw a
finished download away:
- **`Accept-Encoding: identity`.** The bytes on disk are exactly the server's bytes, so byte
  offsets stay valid across connections and resumes.
- **Validators on every response** (ETag, else Last-Modified, the same rule everywhere), plus
  `If-Range` with a strong ETag. A changed file is caught at the first response, not after a
  corrupt file has been assembled.
- **A mismatch re-probes instead of deleting.** A confused cache or a temporary login page
  doesn't cost the bytes already downloaded.
- **`Content-Range` is checked** (start and total), so a misbehaving server can't shift bytes
  into the wrong place.

## Numbers from the checks

| Check | Result |
|---|---|
| 5 GiB, loopback, release build | about 270 MB/s over 8 connections (server throttled to about 40 MB/s per connection); `kill -9` at 3.13 GB; resumed from 58%; SHA-256 identical; disk use ≤ file size |
| 5 GiB unthrottled loopback | the whole file in about 5 s (about 1 GB/s) |
| Public 10 MB file | 8 connections; pause, resume, `kill -9`, resume; SHA-256 matches `curl` |
| Connection cap test (2 allowed) | 14 requests for 4 MiB, against over 100 without the cap |
