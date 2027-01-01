# Gravix

A desktop download manager for macOS (Windows later), built with Tauri 2: a Rust core and a web frontend.
It downloads plain files over several connections at once, with pause and resume, and video pages through yt-dlp.

Status: early development. The core engine and the backend API are in place; the frontend is not built yet.

## Origin and licence

Gravix is a Rust rewrite of [Xtreme Download Manager (XDM)](https://github.com/subhra74/xdm) by Subhra Das Gupta.
Its segmented download engine is ported from XDM's Java source (`SegmentDownloader`, `HttpChannel`,
`HttpDownloader` and related classes); each ported file says which XDM files it comes from.
Thanks to XDM's author and contributors for the design this builds on.

Like XDM, Gravix is free software under the GNU General Public License: [version 3](LICENSE), or any later
version. XDM ships the GPL without limiting the version (GPL-2.0 §9 then allows any version), and version 3
is the one compatible with Gravix's Apache-2.0 dependencies (Tauri, the TLS stack).

Copyright (C) 2027 Ajay Mandal. Portions derived from XDM, Copyright (C) Subhra Das Gupta.
