//! Which user actions are allowed in which state. Checked in one place so the
//! table in `docs/migration/phase-1-backend-plan.md` §6 has exactly one implementation.

use crate::model::DownloadState;

/// A user action that changes a download's state. `remove` is allowed from
/// every state and so isn't listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Pause,
    Resume,
    Cancel,
    Retry,
}

/// Whether `action` may be applied to a download in `state`.
pub(crate) fn transition_allowed(state: DownloadState, action: Action) -> bool {
    use DownloadState::{Canceled, Completed, Downloading, Failed, Paused, Processing, Queued, Starting};
    match action {
        Action::Pause => matches!(state, Queued | Starting | Downloading | Processing),
        Action::Resume => matches!(state, Paused | Failed),
        Action::Cancel => matches!(
            state,
            Queued | Starting | Downloading | Processing | Paused | Failed
        ),
        // Also XDM's restart, of a paused or finished download.
        Action::Retry => matches!(state, Paused | Completed | Failed | Canceled),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::model::DownloadState::{self, *};

    #[rstest]
    fn pause(
        #[values(
            Queued,
            Starting,
            Downloading,
            Processing,
            Paused,
            Completed,
            Failed,
            Canceled
        )]
        state: DownloadState,
    ) {
        let expected = matches!(state, Queued | Starting | Downloading | Processing);

        assert_eq!(transition_allowed(state, Action::Pause), expected);
    }

    #[rstest]
    fn resume(
        #[values(
            Queued,
            Starting,
            Downloading,
            Processing,
            Paused,
            Completed,
            Failed,
            Canceled
        )]
        state: DownloadState,
    ) {
        let expected = matches!(state, Paused | Failed);

        assert_eq!(transition_allowed(state, Action::Resume), expected);
    }

    #[rstest]
    fn cancel(
        #[values(
            Queued,
            Starting,
            Downloading,
            Processing,
            Paused,
            Completed,
            Failed,
            Canceled
        )]
        state: DownloadState,
    ) {
        let expected = !matches!(state, Completed | Canceled);

        assert_eq!(transition_allowed(state, Action::Cancel), expected);
    }

    #[rstest]
    fn retry(
        #[values(
            Queued,
            Starting,
            Downloading,
            Processing,
            Paused,
            Completed,
            Failed,
            Canceled
        )]
        state: DownloadState,
    ) {
        let expected = matches!(state, Paused | Completed | Failed | Canceled);

        assert_eq!(transition_allowed(state, Action::Retry), expected);
    }
}
