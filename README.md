# Gravix

A fast, native download manager for macOS (Windows later), built with [Tauri 2](https://tauri.app):
a Rust core and a web frontend.

## What it does

- **Fast file downloads.** Splits a file across up to 8 connections (configurable up to 32) and
  writes them straight into one file, so there is no slow "joining parts" step at the end.
- **Pause and resume.** Downloads survive pausing, network outages, app restarts and crashes, and
  continue from where they stopped.
- **Video pages.** Pages such as YouTube go through [yt-dlp](https://github.com/yt-dlp/yt-dlp),
  with [ffmpeg](https://ffmpeg.org) merging the video and audio.
- **Speed limit.** One limit shared by every download, changeable while they run.

Planned next:

- the desktop interface
- a browser extension for Chrome and Firefox (Edge and other Chromium browsers later) that hands downloads to Gravix
- macOS conveniences: start at login, keep the Mac awake while downloading
- a signed app with yt-dlp, ffmpeg and Deno bundled
- Windows support

## Status

Early development. Nothing is released yet.

| Part | State |
|---|---|
| Backend core and app API (queue, storage, yt-dlp, events) | Done |
| Multi-connection download engine | Done |
| Desktop interface | Not started (placeholder page) |
| Browser extension, packaging, Windows | Planned |

For now the engine is easiest to try through the `gravix` command-line tool (see below).

## Getting started

You need macOS, and:

- **Rust**, installed with [rustup](https://rustup.rs). The toolchain version is pinned in
  `rust-toolchain.toml` and installs itself on the first build.
- **yt-dlp, ffmpeg and Deno**, from Homebrew for now: `brew install yt-dlp ffmpeg deno`

```sh
git clone https://github.com/ajay-mandal/Gravix.git
cd Gravix
cargo build --workspace

cargo run -p gravix-cli -- info <url>   # show what a link points to
cargo run -p gravix-cli -- get <url>    # download it with progress (Ctrl-C pauses)
cargo run -p gravix-cli -- list         # list downloads
cargo run -p gravix-app                 # the desktop app (a placeholder page for now)

cargo test --workspace                  # run the tests
```

## Project structure

```
Gravix/
├── crates/
│   ├── gravix-core/         all the logic, with no Tauri dependency
│   │   ├── src/http/        the download engine: probe, file naming, segments, speed limit
│   │   ├── src/ytdlp/       running yt-dlp and reading its output
│   │   ├── src/manager.rs   the public API: queue, jobs, progress
│   │   ├── src/store.rs     SQLite storage and the resume journal
│   │   └── tests/           integration tests, a local test server and a fake yt-dlp
│   └── gravix-cli/          the `gravix` command-line tool, for manual testing
├── src-tauri/               the desktop app: thin Tauri commands over gravix-core
├── ui/                      the frontend (placeholder); ui/src/bindings is generated
└── docs/
    ├── architecture/        how the core and the engine work, with diagrams
    ├── api/                 the commands and events the frontend uses
    └── migration/           the plan and its phases
```

## How it works

A link is first probed once. A plain file goes to Gravix's own engine, which splits it into
ranges, downloads them in parallel into one preallocated file, and saves its progress in SQLite so
it can resume. A web page goes to yt-dlp. [docs/architecture](docs/architecture/README.md) explains
each part with diagrams.

## Contributing

Contributions are welcome. For anything larger than a small fix, please open an issue first so we
can agree on the approach.

- Branch from `development` and open pull requests against it.
- Keep each pull request to one change, with its tests.
- Before submitting, run:
  ```sh
  cargo fmt --all
  cargo clippy --all-targets --all-features --locked -- -D warnings
  cargo test --workspace
  ```
- Tests never use real websites: use the local test server in `crates/gravix-core/tests/support`
  and the fake yt-dlp in `crates/gravix-core/tests/fixtures`.
- A new dependency must pass `cargo deny check licenses`.
- Project conventions, and how test quality is checked (coverage of changed lines, mutation
  testing), are in [CLAUDE.md](CLAUDE.md).

By contributing, you agree that your work is licensed under the GPL, version 3 or later, like the
rest of Gravix.

## Origin and licence

Gravix is a Rust rewrite of [Xtreme Download Manager (XDM)](https://github.com/subhra74/xdm) by Subhra Das Gupta.
Its segmented download engine is ported from XDM's Java source (`SegmentDownloader`, `HttpChannel`,
`HttpDownloader` and related classes); each ported file says which XDM files it comes from.
Thanks to XDM's author and contributors for the design this builds on.

Like XDM, Gravix is free software under the GNU General Public License: [version 3](LICENSE), or any later
version. XDM ships the GPL without limiting the version (GPL-2.0 §9 then allows any version), and version 3
is the one compatible with Gravix's Apache-2.0 dependencies (Tauri, the TLS stack).

Copyright (C) 2027 Ajay Mandal. Portions derived from XDM, Copyright (C) Subhra Das Gupta.
