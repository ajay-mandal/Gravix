//! Combining yt-dlp's per-stream progress (video and audio each go 0 → 100 %)
//! into one figure for the whole download.

use crate::model::{DownloadState, ProgressUpdate};
use crate::ytdlp::parse::RawProgress;

#[derive(Debug, Clone)]
struct Stream {
    format_id: String,
    /// Size from the start line, used until progress reports a total.
    expected: Option<u64>,
    downloaded: u64,
    total: Option<u64>,
    finished: bool,
}

impl Stream {
    fn size(&self) -> Option<u64> {
        self.total.or(self.expected)
    }

    /// A finished stream counts at its full size: yt-dlp omits the byte count
    /// for a stream that was already on disk when a download resumed.
    fn counted(&self) -> u64 {
        if self.finished {
            self.size().unwrap_or(self.downloaded).max(self.downloaded)
        } else {
            self.downloaded
        }
    }
}

/// Progress of one download across its streams.
#[derive(Debug, Clone)]
pub(crate) struct ProgressTracker {
    streams: Vec<Stream>,
    current: usize,
    speed: Option<f64>,
    eta: Option<f64>,
}

impl ProgressTracker {
    /// `streams` as given by `StartInfo::streams`: format id and expected size, in download order.
    pub(crate) fn new(streams: Vec<(String, Option<u64>)>) -> Self {
        let streams = streams
            .into_iter()
            .map(|(format_id, expected)| Stream {
                format_id,
                expected,
                downloaded: 0,
                total: None,
                finished: false,
            })
            .collect();
        Self {
            streams,
            current: 0,
            speed: None,
            eta: None,
        }
    }

    /// Apply one progress line.
    pub(crate) fn update(&mut self, p: &RawProgress) {
        let index = p
            .fmt
            .as_deref()
            .and_then(|f| self.streams.iter().position(|s| s.format_id == f))
            .unwrap_or(self.current);
        let Some(stream) = self.streams.get_mut(index) else {
            return;
        };
        self.current = index;
        if let Some(total) = p.total.or(p.estimate).and_then(to_bytes) {
            stream.total = Some(total);
        }
        if let Some(downloaded) = p.downloaded.and_then(to_bytes) {
            stream.downloaded = downloaded;
        }
        let finished = p.status.as_deref() == Some("finished");
        stream.finished |= finished;
        // A finished stream has no speed; keep the last one rather than flashing null.
        if !finished {
            self.speed = p.speed.filter(|s| *s >= 0.0);
            self.eta = p.eta.filter(|e| *e >= 0.0);
        }
    }

    /// Every stream is downloaded; what remains is merging or converting.
    pub(crate) fn all_finished(&self) -> bool {
        !self.streams.is_empty() && self.streams.iter().all(|s| s.finished)
    }

    /// Bytes downloaded across all streams.
    pub(crate) fn downloaded(&self) -> u64 {
        self.streams.iter().map(Stream::counted).sum()
    }

    /// Expected total across all streams; unknown if any stream's size is.
    pub(crate) fn total(&self) -> Option<u64> {
        self.streams.iter().map(Stream::size).sum()
    }

    /// The combined update for the UI.
    pub(crate) fn snapshot(&self, id: &str, state: DownloadState) -> ProgressUpdate {
        let downloaded = self.downloaded();
        let total = self.total().filter(|t| *t > 0);
        let percent = total.map(|t| (downloaded as f64 / t as f64 * 100.0).min(100.0));
        let remaining = total.map(|t| t.saturating_sub(downloaded));
        // Whole-download ETA from the current speed; yt-dlp's own ETA covers one stream only.
        let eta = match (remaining, self.speed) {
            (Some(r), Some(s)) if s > 0.0 => Some((r as f64 / s).round() as u64),
            _ => self.eta.map(|e| e.round() as u64),
        };
        let count = u32::try_from(self.streams.len()).unwrap_or(u32::MAX);
        ProgressUpdate {
            id: id.to_string(),
            state,
            downloaded_bytes: downloaded,
            total_bytes: total,
            percent,
            speed: if self.all_finished() { None } else { self.speed },
            eta: if self.all_finished() { None } else { eta },
            stream_index: u32::try_from(self.current + 1).unwrap_or(count).min(count),
            stream_count: count,
            connections: None,
            segments: None,
        }
    }
}

fn to_bytes(v: f64) -> Option<u64> {
    (v.is_finite() && v >= 0.0).then_some(v as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(fmt: &str, downloaded: Option<f64>, total: Option<f64>) -> RawProgress {
        RawProgress {
            status: Some("downloading".into()),
            fmt: Some(fmt.into()),
            downloaded,
            total,
            speed: Some(100.0),
            ..RawProgress::default()
        }
    }

    fn finished(fmt: &str, downloaded: Option<f64>) -> RawProgress {
        RawProgress {
            status: Some("finished".into()),
            fmt: Some(fmt.into()),
            downloaded,
            ..RawProgress::default()
        }
    }

    fn two_streams() -> ProgressTracker {
        ProgressTracker::new(vec![("137".into(), Some(900)), ("140".into(), Some(100))])
    }

    #[test]
    fn total_sums_expected_stream_sizes() {
        assert_eq!(two_streams().total(), Some(1000));
    }

    #[test]
    fn total_is_unknown_when_a_stream_size_is() {
        let t = ProgressTracker::new(vec![("137".into(), Some(900)), ("140".into(), None)]);

        assert_eq!(t.total(), None);
    }

    #[test]
    fn first_stream_progress_counts_toward_whole() {
        let mut t = two_streams();

        t.update(&tick("137", Some(450.0), Some(900.0)));

        assert_eq!(t.snapshot("x", DownloadState::Downloading).percent, Some(45.0));
    }

    #[test]
    fn second_stream_adds_to_finished_first() {
        let mut t = two_streams();
        t.update(&finished("137", Some(900.0)));

        t.update(&tick("140", Some(50.0), Some(100.0)));

        assert_eq!(t.downloaded(), 950);
    }

    #[test]
    fn finished_stream_without_byte_count_counts_at_full_size() {
        let mut t = two_streams();

        t.update(&finished("137", None));

        assert_eq!(t.downloaded(), 900);
    }

    #[test]
    fn resume_during_second_stream_reaches_full_percent() {
        let mut t = two_streams();
        t.update(&finished("137", None));

        t.update(&finished("140", Some(100.0)));

        assert_eq!(t.snapshot("x", DownloadState::Processing).percent, Some(100.0));
    }

    #[test]
    fn reported_total_replaces_expected_size() {
        let mut t = ProgressTracker::new(vec![("18".into(), Some(10))]);

        t.update(&tick("18", Some(5.0), Some(20.0)));

        assert_eq!(t.total(), Some(20));
    }

    #[test]
    fn estimate_is_used_when_total_is_missing() {
        let mut t = ProgressTracker::new(vec![("hls".into(), None)]);

        t.update(&RawProgress {
            estimate: Some(400.0),
            ..tick("hls", Some(100.0), None)
        });

        assert_eq!(t.total(), Some(400));
    }

    #[test]
    fn percent_never_exceeds_100_when_estimate_is_low() {
        let mut t = ProgressTracker::new(vec![("hls".into(), None)]);

        t.update(&RawProgress {
            estimate: Some(100.0),
            ..tick("hls", Some(150.0), None)
        });

        assert_eq!(t.snapshot("x", DownloadState::Downloading).percent, Some(100.0));
    }

    #[test]
    fn unknown_format_id_updates_current_stream() {
        let mut t = ProgressTracker::new(vec![("mp4".into(), Some(100))]);

        t.update(&tick("other", Some(10.0), None));

        assert_eq!(t.downloaded(), 10);
    }

    #[test]
    fn all_finished_only_after_every_stream() {
        let mut t = two_streams();

        t.update(&finished("137", Some(900.0)));

        assert!(!t.all_finished());
    }

    #[test]
    fn all_finished_after_last_stream() {
        let mut t = two_streams();
        t.update(&finished("137", Some(900.0)));

        t.update(&finished("140", Some(100.0)));

        assert!(t.all_finished());
    }

    #[test]
    fn eta_covers_remaining_bytes_of_all_streams() {
        let mut t = two_streams();

        t.update(&tick("137", Some(500.0), Some(900.0)));

        assert_eq!(t.snapshot("x", DownloadState::Downloading).eta, Some(5));
    }

    #[test]
    fn stream_index_is_one_based() {
        let mut t = two_streams();

        t.update(&tick("140", Some(1.0), None));

        assert_eq!(t.snapshot("x", DownloadState::Downloading).stream_index, 2);
    }

    #[test]
    fn snapshot_has_no_speed_once_all_finished() {
        let mut t = ProgressTracker::new(vec![("18".into(), Some(10))]);
        t.update(&tick("18", Some(5.0), None));

        t.update(&finished("18", Some(10.0)));

        assert_eq!(t.snapshot("x", DownloadState::Processing).speed, None);
    }

    #[test]
    fn media_progress_has_no_segments() {
        let t = two_streams();

        let p = t.snapshot("x", DownloadState::Downloading);

        assert_eq!((p.connections, p.segments), (None, None));
    }
}
