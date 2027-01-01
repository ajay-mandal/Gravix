# 05. Errors, retries and the connection cap

Back to [the index](README.md).

## How a worker can end

```mermaid
flowchart LR
    W["worker"] --> F["Finished<br/>segment complete"]
    W --> G["Gone<br/>absorbed by a neighbour"]
    W --> C["Cancelled<br/>run is stopping"]
    W --> X["Failed(Failure)"]
    X --> IO["Io<br/>local disk error"]
    X --> CH["Changed<br/>response doesn't match the file"]
    X --> OF["Offline<br/>no response at all"]
    X --> BR["Broken<br/>response broke off"]
    X --> STc["Status<br/>HTTP error, retryable or not"]
```

| Failure | Examples | Scheduler reaction |
|---|---|---|
| `Io` | disk full, permission denied | fail the download at once |
| `Changed` | 206 with the wrong start, total or validators; 200 of another length; 416 | stop the run, re-probe (once per run) |
| `Offline` | DNS failure, connection refused, TLS error, timeout before the headers, hang-up before any answer | retry with backoff; give up after **5 minutes without a new byte**. A refused certificate on a run's first request fails at once (`certificate`); on a later connection (a certificate that changed mid-download) it still follows this rule |
| `Broken` | connection reset mid-body, body shorter than announced | retry with backoff; give up after **7 failures in a row** |
| `Status` retryable | 408, 429, 500, 502, 503, 504, "ignored the range request" | retry with backoff; lower the cap; give up after **7 in a row** |
| `Status` final | 404, 410, other 4xx (after a re-resolve where it applies) | give up **at once** if nothing else is running |

## `segment_failed`: one place for the rules

```mermaid
flowchart TD
    A["a segment failed"] --> RW{"split off?<br/>(no ranges)"}
    RW -- yes --> RWD["rewind: retry from the first byte"]
    RW -- no --> FL
    RWD --> FL["fail(): fails += 1<br/>retry_at = now + backoff"]
    FL --> CAP{"HTTP status and<br/>other segments still active?"}
    CAP -- yes --> LOW["cap = max(1, active count)"]
    CAP -- no --> GU
    LOW --> GU{"other segments still active?"}
    GU -- yes --> KEEP["keep going<br/>the range waits for a slot"]
    GU -- no --> RULE{"rule"}
    RULE -- "Offline" --> O{"5 min since the last new byte?"}
    RULE -- "Broken / retryable status" --> B{"7 failures in a row?"}
    RULE -- "final status" --> GIVE["fail the download<br/>with this error"]
    O -- no --> KEEP
    O -- yes --> GIVE
    B -- no --> KEEP
    B -- yes --> GIVE
```

Key points:
- **No single connection can fail the download while another one works.** As long as any
  segment is active, a failed range just waits. It is retried, or taken over by a split or a
  merge. This is XDM's `chunkFailed` behaviour.
- **Progress resets the count.** `commit` zeroes `fails`, and the offline clock measures time
  since the last new byte on any connection.
- **Outages vs dead links.** XDM retried every 5 s forever. Gravix does the same for "no
  response at all" (Wi-Fi drops, laptop sleeps, VPN reconnects) but stops after 5 minutes of
  nothing, so a dead host doesn't spin forever. A server that answers but always breaks off, or
  keeps refusing with 503, fails after 7 tries (about 17.5 s of backoff).

## The connection cap

Many servers limit connections per IP and answer extra ones with 403, 429 or 503. Retrying
those blindly hammers the server with failing requests.

```mermaid
sequenceDiagram
    participant S as scheduler (cap 8)
    participant W as workers
    participant Srv as server (max 2 per IP)
    S->>W: start 8 segments
    W->>Srv: 8 range requests
    Srv-->>W: 2 × 206, 6 × 503
    W-->>S: 503 while 2 are active
    S->>S: cap = 2
    Note over S: the 6 waiting ranges are picked up<br/>by the 2 working connections<br/>(merge and retry), never more than 2 at once
```

The cap only goes down during a run and is forgotten on the next start. It is kept apart from
the user's `maxSegments`, which is read on every planning pass: the engine uses the smaller of
the two, so raising the setting mid-run never goes past what the server accepts. In a test
against a 2-connection server, a 4 MiB file took 14 requests with the cap, against over 100
without it.

## Expired links: re-resolve once

Signed CDN links (S3, Google Drive, many file hosts) expire. The engine pins the probe's final
URL for the run, so when a 401, 403, 404 or 410 arrives:

```mermaid
flowchart TD
    A["401 / 403 / 404 / 410<br/>on the pinned URL"] --> B{"already re-resolved<br/>in this worker?"}
    B -- yes --> F["final status failure"]
    B -- no --> C["probe the ORIGINAL link again<br/>(follows redirects to a fresh signed URL)"]
    C --> D{"a file, and the same file?"}
    D -- yes --> E["pin the new final URL<br/>(and the site's login)<br/>reconnect"]
    D -- no --> F
```

## Error codes the user sees

| Condition | `ErrorCode` |
|---|---|
| 401 with a `Basic` challenge, no login saved for the site or the saved one refused (the probe resends once with it; not retried) | `credentials_required`, with `CoreError.origin` |
| 401 without a `Basic` challenge | `login_required` |
| 407, a 407 to CONNECT, a SOCKS5 proxy that wants a login or refuses it (not retried or waited out) | `proxy_login_required` |
| 403 | `forbidden` |
| 404, 410, other 4xx, a page where the file was, a second mismatch | `unavailable` |
| 5xx, 408, 429, network errors, broken responses | `network` |
| a TLS certificate refused (the site's or an https proxy's), without `ignoreCertificateErrors` | `certificate` |
| a connection silent for 60 s, or no headers within 15 s on the probe | `timeout` |
| not enough free space (checked before the start and on resume) | `disk_full` |
| other local file errors | `io` |
