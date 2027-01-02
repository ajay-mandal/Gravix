//! `gravix`: a thin command-line harness over `gravix-core`, for manual testing.
//!
//! Uses its own data folder (not the desktop app's), so the two never compete
//! for the same database. Ctrl-C during `get` or `resume` pauses the download.

use std::io::{BufRead, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use gravix_core::{
    AudioFormat, CoreEvent, Download, DownloadOptions, DownloadState, FormatChoice, Manager, MediaInfo,
    ProgressUpdate, ToolsStatus,
};
use tokio::sync::broadcast::error::RecvError;

#[derive(Parser)]
#[command(
    name = "gravix",
    version,
    about = "Gravix download manager (command-line harness)"
)]
struct Cli {
    /// Data folder (database, partial downloads). Defaults to the CLI's own folder.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show a page's title, formats and playlist entries, or a file's name and size.
    Info {
        url: String,
        /// Accept any TLS certificate (self-signed, expired, another site's).
        #[arg(long)]
        ignore_certificate_errors: bool,
    },
    /// Download a page or a file and follow its progress (Ctrl-C pauses).
    Get {
        url: String,
        /// default | best | audio | m4a | mp3 | <height>p | <format id>
        #[arg(short, long)]
        format: Option<String>,
        /// Destination folder (absolute). Defaults to the download folder setting.
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// File name without extension.
        #[arg(short, long)]
        name: Option<String>,
        /// This download's speed limit in KiB/s (files only).
        #[arg(long)]
        limit: Option<u64>,
        /// Accept any TLS certificate (self-signed, expired, another site's).
        #[arg(long)]
        ignore_certificate_errors: bool,
    },
    /// Resume a paused or failed download and follow it.
    Resume { id: String },
    /// Cancel a download and delete its partial data.
    Cancel { id: String },
    /// Remove a download from the list.
    Remove {
        id: String,
        /// Also delete the finished file.
        #[arg(long)]
        delete_file: bool,
    },
    /// List downloads, newest first (works while another gravix runs).
    List,
    /// Show where yt-dlp, ffmpeg and deno were found.
    Tools,
    /// Install the latest yt-dlp and Deno in the data folder, checked
    /// against their releases' SHA-256 sums; they are used before any other.
    /// Deno is skipped when settings name a Deno path.
    UpdateYtDlp {
        /// Only show the latest version and whether it is newer.
        #[arg(long)]
        check: bool,
    },
    /// Save a site's user name and password in the Keychain, for sites that
    /// ask for a Basic login. The password is the first line of standard
    /// input (`printf %s "$PW" | gravix login …`), never an argument.
    Login {
        /// Any link to the site.
        site: String,
        username: String,
    },
    /// Forget a site's user name and password.
    Logout {
        /// Any link to the site.
        site: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let data_dir = match cli.data_dir {
        Some(dir) => dir,
        None => dirs::data_dir()
            .context("no data folder on this system")?
            .join("dev.gravix.desktop")
            .join("cli"),
    };
    // `list` reads without taking the data folder's lock.
    if matches!(cli.command, Command::List) {
        return list(&data_dir, cli.json);
    }
    let manager = Manager::open(&data_dir).await?;
    let result = run(&manager, &data_dir, cli.command, cli.json).await;
    manager.shutdown().await;
    result
}

async fn run(manager: &Manager, data_dir: &Path, command: Command, json: bool) -> Result<()> {
    match command {
        Command::Info {
            url,
            ignore_certificate_errors,
        } => {
            let info = manager.fetch_metadata(&url, ignore_certificate_errors).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                print_info(&info);
            }
        }
        Command::Get {
            url,
            format,
            out,
            name,
            limit,
            ignore_certificate_errors,
        } => {
            let format = format.as_deref().map(parse_format).transpose()?;
            let output_dir = out
                .map(absolute)
                .transpose()?
                .map(|p| p.to_string_lossy().into_owned());
            let mut events = manager.subscribe();
            let d = manager
                .start_download(
                    &url,
                    DownloadOptions {
                        format,
                        output_dir,
                        filename: name,
                        speed_limit: limit,
                        ignore_certificate_errors: Some(ignore_certificate_errors),
                        // `get` follows the download to its end.
                        later: None,
                    },
                )
                .await?;
            eprintln!("id {}", d.id);
            follow(manager, &mut events, &d.id, json).await?;
        }
        Command::Resume { id } => {
            let mut events = manager.subscribe();
            manager.resume(&id).await?;
            follow(manager, &mut events, &id, json).await?;
        }
        Command::Cancel { id } => print_download(&manager.cancel(&id).await?, json)?,
        Command::Remove { id, delete_file } => manager.remove(&id, delete_file).await?,
        Command::Tools => print_tools(&manager.tools_status().await, json)?,
        Command::UpdateYtDlp { check: true } => {
            let update = manager.check_yt_dlp_update().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&update)?);
            } else {
                println!(
                    "latest {}, in use {}{}",
                    update.latest,
                    update.installed.as_deref().unwrap_or("none"),
                    if update.managed {
                        " (installed by gravix)"
                    } else {
                        ""
                    }
                );
                if update.update_available {
                    println!("run `gravix update-yt-dlp` to install it");
                }
            }
        }
        Command::UpdateYtDlp { check: false } => print_tools(&manager.install_yt_dlp().await?, json)?,
        Command::List => list(data_dir, json)?,
        Command::Login { site, username } => {
            let password = read_password(std::io::stdin().lock())?;
            manager
                .save_credentials(&site, &username, &password, true)
                .await?;
        }
        Command::Logout { site } => manager.remove_credentials(&site).await?,
    }
    Ok(())
}

/// The first line of `input`, without its line ending.
fn read_password(mut input: impl BufRead) -> Result<String> {
    let mut line = String::new();
    input.read_line(&mut line).context("reading the password")?;
    Ok(line.trim_end_matches(['\n', '\r']).to_owned())
}

fn list(data_dir: &Path, json: bool) -> Result<()> {
    let downloads = gravix_core::read_downloads(data_dir)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&downloads)?);
        return Ok(());
    }
    for d in downloads {
        println!(
            "{}  {:11}  {:>9}  {}",
            d.id,
            format!("{:?}", d.state).to_lowercase(),
            bytes(d.downloaded_bytes),
            d.title.as_deref().unwrap_or(&d.url)
        );
    }
    Ok(())
}

/// Print progress until the download leaves the running states. Ctrl-C or SIGTERM pauses it.
async fn follow(
    manager: &Manager,
    events: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
    id: &str,
    json: bool,
) -> Result<()> {
    let stop = stop_signal();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            () = &mut stop => {
                eprintln!("\npausing…");
                let d = manager.pause(id).await?;
                print_download(&d, json)?;
                return Ok(());
            }
            event = events.recv() => match event {
                Ok(CoreEvent::Progress { updates }) => {
                    if let Some(p) = updates.iter().find(|u| u.id == id) {
                        print_progress(p, json)?;
                    }
                }
                Ok(CoreEvent::DownloadUpdated { download }) if download.id == id => {
                    if !json {
                        eprint!("\r\x1b[2K{:?}", download.state);
                        eprintln!();
                    }
                    match download.state {
                        DownloadState::Completed | DownloadState::Paused | DownloadState::Canceled => {
                            return print_download(&download, json);
                        }
                        DownloadState::Failed => {
                            print_download(&download, json)?;
                            let e = download.error.map(|e| format!("{:?}: {}", e.code, e.message)).unwrap_or_default();
                            bail!("download failed: {e}");
                        }
                        _ => {}
                    }
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => bail!("event stream closed"),
            },
        }
    }
}

/// Ctrl-C, or SIGTERM (e.g. from `timeout` or `kill`): both pause the download
/// instead of leaving yt-dlp without its reader.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn print_progress(p: &ProgressUpdate, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(p)?);
        return Ok(());
    }
    let percent = p.percent.map_or_else(|| "  ?  ".into(), |v| format!("{v:5.1}%"));
    let total = p.total_bytes.map_or_else(|| "?".into(), bytes);
    let speed = p
        .speed
        .map_or_else(String::new, |s| format!("{}/s", bytes(s as u64)));
    let eta = p
        .eta
        .map_or_else(String::new, |e| format!("ETA {}:{:02}", e / 60, e % 60));
    let detail = match p.connections {
        Some(c) => format!("{c} connection{}", if c == 1 { "" } else { "s" }),
        None => format!("stream {}/{}", p.stream_index, p.stream_count),
    };
    eprint!(
        "\r\x1b[2K{percent} {} / {total}  {speed}  {eta}  {detail}",
        bytes(p.downloaded_bytes)
    );
    std::io::stderr().flush()?;
    Ok(())
}

fn print_tools(status: &ToolsStatus, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(status)?);
        return Ok(());
    }
    for (name, tool) in [
        ("yt-dlp", &status.yt_dlp),
        ("ffmpeg", &status.ffmpeg),
        ("deno", &status.deno),
    ] {
        match tool {
            Some(t) => println!(
                "{name:7} {} ({})",
                t.path,
                t.version.as_deref().unwrap_or("version unknown")
            ),
            None => println!("{name:7} not found"),
        }
    }
    Ok(())
}

fn print_download(d: &Download, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(d)?);
    } else {
        println!(
            "{:?}: {}",
            d.state,
            d.file_path.as_deref().or(d.title.as_deref()).unwrap_or(&d.url)
        );
    }
    Ok(())
}

fn print_info(info: &MediaInfo) {
    println!("{}", info.title.as_deref().unwrap_or("(untitled)"));
    if let Some(uploader) = &info.uploader {
        println!("by {uploader}");
    }
    if let Some(duration) = info.duration {
        let secs = duration.round() as u64;
        println!(
            "{}:{:02} · {}",
            secs / 60,
            secs % 60,
            info.extractor.as_deref().unwrap_or("?")
        );
    }
    if info.is_live {
        println!("live stream");
    }
    if let Some(file) = &info.file {
        println!(
            "file · {} · {}{}",
            file.size.map_or_else(|| "size unknown".into(), bytes),
            file.mime_type.as_deref().unwrap_or("unknown type"),
            if file.resumable { "" } else { " · can't resume" }
        );
    }
    for f in &info.formats {
        let kind = match (f.has_video, f.has_audio) {
            (true, true) => "video+audio",
            (true, false) => "video only",
            (false, true) => "audio only",
            (false, false) => "?",
        };
        println!(
            "  {:>12}  {:5}  {:>5}  {:11}  {:>9}  {}",
            f.format_id,
            f.ext,
            f.height.map_or_else(String::new, |h| format!("{h}p")),
            kind,
            f.filesize.map_or_else(String::new, bytes),
            f.note.as_deref().unwrap_or("")
        );
    }
    for (i, e) in info.entries.iter().enumerate() {
        println!("  {:3}. {}  {}", i + 1, e.title.as_deref().unwrap_or("?"), e.url);
    }
}

fn parse_format(s: &str) -> Result<FormatChoice> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "default" => FormatChoice::Default,
        "best" => FormatChoice::Best,
        "audio" => FormatChoice::AudioOnly {
            format: AudioFormat::Best,
        },
        "m4a" => FormatChoice::AudioOnly {
            format: AudioFormat::M4a,
        },
        "mp3" => FormatChoice::AudioOnly {
            format: AudioFormat::Mp3,
        },
        other => match other.strip_suffix('p').and_then(|h| h.parse().ok()) {
            Some(height) => FormatChoice::MaxHeight { height },
            None => FormatChoice::FormatId { id: s.to_string() },
        },
    })
}

fn absolute(p: PathBuf) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_with_p_is_max_height() {
        assert_eq!(
            parse_format("720p").unwrap(),
            FormatChoice::MaxHeight { height: 720 }
        );
    }

    #[test]
    fn unknown_word_is_a_format_id() {
        assert_eq!(
            parse_format("137+140").unwrap(),
            FormatChoice::FormatId { id: "137+140".into() }
        );
    }

    #[test]
    fn password_is_the_first_line_without_its_ending() {
        let got = read_password("p w\t \r\nnext\n".as_bytes()).unwrap();

        assert_eq!(got, "p w\t ");
    }

    #[test]
    fn password_without_a_line_ending_is_whole() {
        assert_eq!(read_password("pw".as_bytes()).unwrap(), "pw");
    }

    #[test]
    fn bytes_uses_binary_units() {
        assert_eq!(bytes(1536), "1.5 KB");
    }
}
