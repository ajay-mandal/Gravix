# 01. The probe and routing

Back to [the index](README.md).

Every run of a download starts in `Manager::execute` with one HTTP request, the **probe**.
Its answer decides whether the segmented engine or yt-dlp does the work.

## The probe

`http::probe(client, url)` sends:

```
GET <url>
Range: bytes=0-
Accept-Encoding: identity
```

It waits at most 15 s for the headers, then reads **only the headers**. The body is left unread
on the connection, and the open `Response` is stored in `Probe::response`.

| Answer | `total` | `resumable` |
|---|---|---|
| `206` with `Content-Range: bytes 0-N/T` | `T` | `true` |
| `206` with any other `Content-Range` | unknown | `false` |
| `200` | `Content-Length` (if any) | `false` |

The probe also records `final_url` (after up to 10 redirects), `ETag`, `Last-Modified`,
`Content-Type` and `Content-Disposition`.

Asking for `bytes=0-` rather than sending a `HEAD` request does two jobs at once:
- The response shows whether ranges work (206, not 200).
- If the answer is a file, its body becomes **segment 0's stream**. The download starts without
  a second request (see [06-efficiency.md](06-efficiency.md)).

## File or page: `Probe::target(audio_only)`

```mermaid
flowchart TD
    A["probe answer"] --> B{"2xx?"}
    B -- no --> N["None<br/>(inconclusive)"]
    B -- yes --> C{"HLS/DASH manifest?<br/>type or .m3u8 / .mpd"}
    C -- yes --> PG["Page"]
    C -- no --> D{"HTML without<br/>Content-Disposition: attachment?"}
    D -- yes --> PG
    D -- no --> E{"audio-only format asked<br/>and the file is audio/video?"}
    E -- yes --> PG
    E -- no --> F["File"]
```

- **Page** means yt-dlp: it extracts streams from web pages, fetches manifests and converts
  audio.
- **File** means the engine.
- **None** (an error status, or no answer at all) means "can't tell this time".

## The routing decision in `Manager::execute`

`Download.kind` stores the decision once it is known (`File` or `Media`). Each run starts in
the `starting` state:

```mermaid
flowchart TD
    S["execute(download)"] --> K{"stored kind?"}
    K -- Media --> YT["yt-dlp"]
    K -- "none, but bytes > 0<br/>(row from before the engine)" --> YT
    K -- "File, or none" --> P["probe(url)"]
    P --> R{"kind, target"}
    R -- "kind = File<br/>(any probe result)" --> EN["engine<br/>(execute_file)"]
    R -- "none, File" --> SET1["kind = File"] --> EN
    R -- "none, Page" --> SET2["kind = Media, saved"] --> YT
    R -- "none, None" --> YT2["yt-dlp this run only<br/>kind stays unset,<br/>probe again next run"]
```

Rules worth knowing:
- **Once a file, always the engine.** A resumed file whose probe fails (expired link, login
  page, outage) goes to the engine anyway. The engine fails with the right error and **keeps
  the part file**. It never falls through to yt-dlp, which would start over in a different
  folder.
- **Logins stay with the engine.** A probe that needs a Basic login (none saved, or refused)
  fails the download with `credentials_required` instead of going to yt-dlp. A link that
  logged in but isn't a plain file (a page, or media for an audio-only format) fails with
  `unsupported_url`: yt-dlp never gets a site's login. A login goes only to the site that
  asked: after it redirects elsewhere, the run's segments go without it.
- **Inconclusive first start.** A 503 or a network error on the first start doesn't decide
  anything. That run uses yt-dlp, and the next run (retry or resume) probes again.
- **Legacy rows.** Downloads that yt-dlp began before the engine existed (`kind` unset, bytes
  on disk) stay on yt-dlp, so their partial data isn't dropped.
- **Retry** clears `kind` and `resumable`, so the link is judged afresh.
- **`fetch_metadata`** uses the same probe: a plain file returns `FileInfo { name, size,
  mimeType, resumable }` without starting yt-dlp.

## What the engine gets

```mermaid
classDiagram
    class FileJob {
        id
        url : the link as given
        output_dir
        stem : user's name without extension
        max_segments
        client : shared reqwest Client
        limiters : shared global and the download's own
        store : SQLite Store
    }
    class Probe {
        response : Option~Response~ unread body
        status
        final_url
        total : Option~u64~
        resumable : bool
        etag
        last_modified
        content_type
        disposition
    }
    FileJob ..> Probe : run(job, probe, stop, emit)
```

`run` also receives `stop` (a future that resolves on pause or cancel) and `emit` (a callback
for `Confirmed`, `Progress` and `Saved` events). `execute_file` turns those events into updates
of the download row and `CoreEvent::Progress` messages.
