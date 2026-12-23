//! How a wait and a request failed, for a caller that acts on which it was. Each variant holds the error to report.

use crate::{Error, ErrorKind};

/// Why a wait with a deadline failed.
#[derive(Clone, Debug)]
pub(crate) enum WaitError {
    /// The deadline passed.
    OutOfTime(Error),
    Failed(Error),
}

impl WaitError {
    /// The same failure, reported as `change` makes it.
    pub(crate) fn map(self, change: impl FnOnce(Error) -> Error) -> WaitError {
        match self {
            WaitError::OutOfTime(e) => WaitError::OutOfTime(change(e)),
            WaitError::Failed(e) => WaitError::Failed(change(e)),
        }
    }

    /// Whether the deadline passed or the connection was lost: neither says whether the other side is still there.
    pub(crate) fn is_silence(&self) -> bool {
        match self {
            WaitError::OutOfTime(_) => true,
            WaitError::Failed(e) => e.kind() == ErrorKind::ConnectionLost,
        }
    }
}

impl From<Error> for WaitError {
    fn from(error: Error) -> WaitError {
        WaitError::Failed(error)
    }
}

impl From<WaitError> for Error {
    fn from(failure: WaitError) -> Error {
        match failure {
            WaitError::OutOfTime(e) | WaitError::Failed(e) => e,
        }
    }
}

/// Why a request failed, by what became of it.
#[derive(Clone, Debug)]
pub(crate) enum RequestError {
    /// Nothing of it reached the other side.
    NotSent(WaitError),
    /// It was sent, and the answer is a failure.
    Refused(Error),
    /// It may have arrived: it was sent, or the VM ended, and no answer says whether it was taken.
    Unanswered(WaitError),
}

impl RequestError {
    /// A request that `error` kept from being sent.
    pub(crate) fn not_sent(error: Error) -> RequestError {
        RequestError::NotSent(WaitError::Failed(error))
    }

    /// A request that was sent and ended with `error`, which is no answer.
    pub(crate) fn unanswered(error: Error) -> RequestError {
        RequestError::Unanswered(WaitError::Failed(error))
    }

    /// The same failure, reported as `change` makes it.
    pub(crate) fn map(self, change: impl FnOnce(Error) -> Error) -> RequestError {
        match self {
            RequestError::NotSent(e) => RequestError::NotSent(e.map(change)),
            RequestError::Refused(e) => RequestError::Refused(change(e)),
            RequestError::Unanswered(e) => RequestError::Unanswered(e.map(change)),
        }
    }
}

impl From<RequestError> for WaitError {
    fn from(failure: RequestError) -> WaitError {
        match failure {
            RequestError::NotSent(e) | RequestError::Unanswered(e) => e,
            RequestError::Refused(e) => WaitError::Failed(e),
        }
    }
}

impl From<RequestError> for Error {
    fn from(failure: RequestError) -> Error {
        WaitError::from(failure).into()
    }
}
