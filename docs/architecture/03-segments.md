# 03. The segment table

Back to [the index](README.md).

`http/segments.rs` is pure logic: no I/O, no async, no clock of its own (the caller passes
`now`). That makes it fully unit- and property-tested. It decides which bytes each connection
fetches.

## A segment

```mermaid
classDiagram
    class Segment {
        id : u32
        start : u64
        end : u64 exclusive or UNKNOWN_END
        written : u64 bytes on disk
        reserved : u64 claimed by the writer
        active : bool a worker owns it
        fails : u32 in a row, reset by data
        retry_at : Option~Instant~
    }
    class SegmentTable {
        segments : Vec~Segment~ sorted by start
        next_id
        plan(max, min, split, now)
        reserve(id, want)
        commit(id, n)
        absorb_next(id)
        fail(id, now)
        restart_point(id)
        records()
        from_records()
    }
    SegmentTable o-- Segment
```

**Invariant:** `start ≤ written ≤ reserved ≤ end`. Segments are contiguous: each one's `end` is
the next one's `start`, with no gaps or overlaps. A proptest drives random sequences of
reserve, commit, split, merge, fail and resume and checks this after every step.

```
          start        written     reserved                end
            |============|~~~~~~~~~~~|-----------------------|
              on disk      being       not claimed yet
                           written     (can be split off)
```

## Reserve, write, commit

A worker never writes bytes it hasn't claimed:

```mermaid
sequenceDiagram
    participant W as worker
    participant T as table (mutex held briefly)
    participant F as file
    W->>T: reserve(id, 256 KiB)
    T-->>W: (at = reserved, n = min(want, end - reserved)), reserved += n
    Note over W,F: mutex released, nothing held across .await
    W->>F: write_all_at(buf[..n], at)
    W->>T: commit(id, n): written += n, fails = 0
```

Why the two steps matter:
- **Splits cut above `reserved`,** so a split can never take bytes a worker is writing.
- **A failed or cancelled write** leaves `written` behind `reserved`. The next `restart_point`
  resets `reserved = written`, so the range is fetched again and no hole can appear.
- **The journal saves `written`, never `reserved`:** only bytes that really reached the file.

## Planning: `plan(max, min, split, now)`

Called by the scheduler after every event. It fills up to `max` active segments:

```mermaid
flowchart TD
    A["plan()"] --> B{"active < max?"}
    B -- no --> Z["return started"]
    B -- yes --> C{"an inactive unfinished segment<br/>whose backoff has passed?"}
    C -- yes --> D["mark active, start it<br/>(retries come first)"] --> B
    C -- no --> E{"split on, and the largest<br/>unclaimed remainder ≥ 256 KiB?"}
    E -- yes --> F["split it, start the new half"] --> B
    E -- no --> Z
```

## Splitting: XDM's "split the largest remainder in half"

```
before:  seg A  |====~~~~-------------------------------------|
                start   reserved                              end
                          rem = end - reserved

after:   seg A  |====~~~~------------------|
         seg B                              |-----------------|
                                           cut = end - rem/2
```

The new segment gets the **upper half of the unclaimed remainder**. The old worker keeps
streaming from its open connection without interruption; its `end` just moved closer. Because
the largest remainder is split each time, the work keeps rebalancing toward whichever range has
the most left. Fast connections finish and their slot goes to a new half of the slowest
connection's range.

Starting 8 connections on a fresh file (each step halves the largest unclaimed range):

```mermaid
flowchart LR
    S1["1 range<br/>seg 0: whole file,<br/>streaming the probe's body"] --> S2["2 ranges<br/>seg 0 keeps the lower half"]
    S2 --> S4["4 ranges"]
    S4 --> S8["8 ranges of about 1/8 each<br/>(all started in one plan() call)"]
    S8 --> T["as connections finish:<br/>retry failed ones first,<br/>then split whatever has<br/>the most left"]
```

## The needy-chunk merge: `absorb_next(id)`

When a segment reaches its end, it may take over the next segment, provided that segment hasn't
written or claimed a byte yet (`reserved == start`):

```
before:  seg A  |===========================|   (finished)
         seg B                              |------------|   (untouched)

after:   seg A  |===========================|------------|   (end extended)
         seg B  removed; its worker, if any, finds it gone and ends quietly
```

This happens in two places in `flush`:
1. **Right after a write** that brings the segment to its end. If the response keeps going
   (segment 0 reads the whole file from `bytes=0-`), the same connection keeps writing into the
   absorbed range. **No new request is needed.**
2. **Inside the write loop**, when a buffer holds more bytes than the segment has room for
   (`reserve` grants 0). The leftover bytes belong to the next segment; if it's untouched,
   they are written there instead of being thrown away.

If the response was bounded (a `Range: a-b` request) and ends where it was asked to, the grown
segment reconnects for the rest.

## Failure bookkeeping

- **`fail(id, now)`** marks the segment inactive, drops its reservation, counts `fails` and sets
  `retry_at = now + backoff(fails)`.
- **Backoff:** 0.5 s, 1 s, 2 s, 4 s, then 5 s for every later failure.
- **`commit` resets `fails` to 0.** Any progress proves the connection works.
- **`rewind(id)`** throws away what a segment wrote. It's only used without range support, where
  a retry must start from the first byte.

## Unknown length

With no known total there is one segment with `end = UNKNOWN_END` and no splitting. When the
body ends cleanly, `finish_unknown` sets `end = written`, and the file is cut to that length.
