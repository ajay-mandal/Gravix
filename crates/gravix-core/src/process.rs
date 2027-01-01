//! Running external tools. Each run gets its own process group, so stopping a
//! download also stops the ffmpeg that yt-dlp started.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

/// How long a group gets to exit after SIGTERM before SIGKILL.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(3);

/// stderr lines kept for error reporting.
pub(crate) const STDERR_TAIL: usize = 50;

/// A command with piped output, no stdin, a UTF-8 Python, and `PATH` set to
/// `path_env` (an app started from Finder has no shell PATH).
pub(crate) fn command(program: &Path, args: &[String], path_env: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("PATH", path_env)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Last resort if a future is dropped mid-run; `terminate` is the normal path.
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Spawn `cmd`, then write `input` to its stdin and close it (a config yt-dlp
/// reads with `--config-locations -`); without input, stdin stays empty.
pub(crate) async fn spawn_with_input(mut cmd: Command, input: Option<&str>) -> std::io::Result<Child> {
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(text.as_bytes()).await?;
    }
    Ok(child)
}

/// Stop a child and everything in its process group: SIGTERM, up to
/// [`STOP_GRACE`] to exit, then SIGKILL. `pgid` is the child's pid, taken
/// at spawn (the child's own `id()` is gone once it has been reaped).
#[cfg(unix)]
pub(crate) async fn terminate(child: &mut Child, pgid: u32) {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        let _ = child.kill().await;
        return;
    };
    signal_group(pgid, libc::SIGTERM);
    if !wait_for_group_exit(child, pgid, STOP_GRACE).await {
        signal_group(pgid, libc::SIGKILL);
        let _ = child.wait().await;
        wait_for_group_exit(child, pgid, Duration::from_secs(1)).await;
    }
}

/// Non-unix fallback until Windows job objects land: stop the child only.
#[cfg(not(unix))]
pub(crate) async fn terminate(child: &mut Child, _pgid: u32) {
    let _ = child.kill().await;
}

/// Poll until no process is left in the group. The leader is reaped on the
/// way, so its zombie doesn't count as alive.
#[cfg(unix)]
async fn wait_for_group_exit(child: &mut Child, pgid: libc::pid_t, limit: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let _ = child.try_wait();
        if !group_alive(pgid) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(unix)]
fn signal_group(pgid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: killpg only sends a signal; it touches no memory of ours. The
    // group is one we created with process_group(0), and a pid can't be reused
    // while any member of its group is alive.
    unsafe {
        libc::killpg(pgid, signal);
    }
}

#[cfg(unix)]
fn group_alive(pgid: libc::pid_t) -> bool {
    // SAFETY: signal 0 performs only the existence and permission check.
    let rc = unsafe { libc::killpg(pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// After a crash, stop the process group a previous run left behind, but only
/// if `pid` is still a yt-dlp process: the pid may belong to something else now.
#[cfg(unix)]
pub(crate) async fn kill_orphan_group(pid: u32) {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return;
    };
    let Ok(out) = Command::new("/bin/ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .await
    else {
        return;
    };
    if !String::from_utf8_lossy(&out.stdout).contains("yt-dlp") {
        return;
    }
    tracing::info!(pid, "stopping yt-dlp left over from a previous run");
    signal_group(pgid, libc::SIGTERM);
    let deadline = tokio::time::Instant::now() + STOP_GRACE;
    while group_alive(pgid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if group_alive(pgid) {
        signal_group(pgid, libc::SIGKILL);
    }
}

/// Non-unix: nothing to do until Windows support.
#[cfg(not(unix))]
pub(crate) async fn kill_orphan_group(_pid: u32) {}

/// Read a pipe to the end.
pub(crate) async fn read_all<R: AsyncRead + Unpin>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf).await;
    }
    buf
}

/// Lines of a pipe, decoded lossily: one byte that isn't UTF-8 must not stop
/// the reader, or the child blocks on a full pipe.
pub(crate) struct LossyLines<R> {
    inner: tokio::io::Split<R>,
}

impl<R: AsyncBufRead + Unpin> LossyLines<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            inner: reader.split(b'\n'),
        }
    }

    /// The next line without its line ending; `None` at end of input or on a read error.
    pub(crate) async fn next_line(&mut self) -> Option<String> {
        let bytes = self.inner.next_segment().await.ok()??;
        let line = String::from_utf8_lossy(&bytes);
        Some(line.strip_suffix('\r').unwrap_or(&line).to_string())
    }
}

/// Read a pipe line by line, keeping the last [`STDERR_TAIL`] lines.
pub(crate) async fn tail_lines<R: AsyncRead + Unpin>(pipe: Option<R>) -> Vec<String> {
    let mut tail = VecDeque::with_capacity(STDERR_TAIL);
    if let Some(pipe) = pipe {
        let mut lines = LossyLines::new(BufReader::new(pipe));
        while let Some(line) = lines.next_line().await {
            tracing::debug!(target: "gravix::yt_dlp", "{line}");
            if tail.len() == STDERR_TAIL {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    }
    tail.into()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        command(
            Path::new("/bin/sh"),
            &["-c".to_string(), script.to_string()],
            "/usr/bin:/bin",
        )
    }

    #[tokio::test]
    async fn terminate_stops_grandchildren_in_the_group() {
        let mut child = sh("sleep 30 & echo $!; wait").spawn().unwrap();
        let pgid = child.id().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        let grandchild: libc::pid_t = out.next_line().await.unwrap().unwrap().parse().unwrap();

        terminate(&mut child, pgid).await;

        // SAFETY: existence check only.
        assert_ne!(unsafe { libc::kill(grandchild, 0) }, 0);
    }

    #[tokio::test]
    async fn terminate_kills_a_group_that_ignores_sigterm() {
        let mut child = sh("trap '' TERM; echo ready; while :; do sleep 0.1; done")
            .spawn()
            .unwrap();
        let pgid = child.id().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
        out.next_line().await.unwrap();

        terminate(&mut child, pgid).await;

        assert!(!group_alive(libc::pid_t::try_from(pgid).unwrap()));
    }

    #[tokio::test]
    async fn tail_lines_keeps_only_the_last_lines() {
        let mut child = sh("i=0; while [ $i -lt 60 ]; do echo line$i >&2; i=$((i+1)); done")
            .spawn()
            .unwrap();

        let tail = tail_lines(child.stderr.take()).await;

        assert_eq!(
            (tail.len(), tail.first().map(String::as_str)),
            (STDERR_TAIL, Some("line10"))
        );
    }

    #[tokio::test]
    async fn tail_lines_survives_invalid_utf8() {
        let mut child = sh("printf 'bad \\377 byte\\nafter\\n' >&2").spawn().unwrap();

        let tail = tail_lines(child.stderr.take()).await;

        assert_eq!(tail.last().map(String::as_str), Some("after"));
    }

    #[tokio::test]
    async fn lossy_lines_strips_carriage_return() {
        let mut lines = LossyLines::new(&b"one\r\ntwo"[..]);

        assert_eq!(lines.next_line().await.as_deref(), Some("one"));
    }

    #[tokio::test]
    async fn child_gets_utf8_python_environment() {
        let mut child = sh("echo $PYTHONIOENCODING").spawn().unwrap();

        let out = read_all(child.stdout.take()).await;

        assert_eq!(String::from_utf8_lossy(&out).trim(), "utf-8");
    }

    #[tokio::test]
    async fn kill_orphan_group_leaves_non_yt_dlp_processes_alone() {
        let mut child = sh("sleep 30").spawn().unwrap();
        let pid = child.id().unwrap();

        kill_orphan_group(pid).await;

        assert!(child.try_wait().unwrap().is_none());
        terminate(&mut child, pid).await;
    }
}
