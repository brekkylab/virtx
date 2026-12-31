use std::fmt;

use virtx_core::Source;

/// Why a call, or opening a client, failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// `libvirtx_core` did not open, or lacks a function this crate calls.
    Library(String),
    /// The server refused the request with this HTTP status, as the protocol lists them: `404` for
    /// what does not exist, `409` for what is in use or has ended, and the like; with the
    /// protocol's code where the server answered one (`not_found`, `in_use`), the message,
    /// an optional response body, optional `reason` and `retry_after` (seconds), and
    /// `written`, how many bytes of a write to a job's stdin went
    /// in where its process closed the stdin under it part-way.
    Status {
        status: u16,
        code: Option<String>,
        message: String,
        written: Option<u64>,
        /// A `Box<str>`, as a `String` makes `Error` large enough for clippy's `result_large_err`.
        reason: Option<Box<str>>,
        retry_after: Option<u64>,
        body: Option<String>,
    },
    /// The library answered with an error that is not the server refusing the request: where
    /// it failed, and why.
    Call(Source, String),
    /// What crosses the C ABI did not encode or read back.
    Json(String),
    /// An argument cannot cross the C ABI: a string with a NUL in it.
    Argument(String),
}

impl Error {
    /// Where it failed: [`Source::Server`] for a request the server refused, and for each
    /// [`Call`](Self::Call) what the library said; [`Source::Client`] for what failed here.
    pub fn source_kind(&self) -> Source {
        match self {
            Error::Status { .. } => Source::Server,
            Error::Call(source, _) => *source,
            Error::Library(_) | Error::Json(_) | Error::Argument(_) => Source::Client,
        }
    }

    /// The HTTP status the server refused the request with, if it did.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The protocol's code the server refused the request with, if it answered one:
    /// `not_found`, `in_use` and the like -- what to branch on, not the message.
    pub fn code(&self) -> Option<&str> {
        match self {
            Error::Status { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    /// The server's reason for this code, such as the quota that was exceeded.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Error::Status { reason, .. } => reason.as_deref(),
            _ => None,
        }
    }

    /// Seconds the final response asks the caller to wait before retrying.
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Error::Status { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// The response body the library kept separately from the message, such as
    /// a proxy's HTML error page. A protocol error has no separate body.
    pub fn body(&self) -> Option<&str> {
        match self {
            Error::Status { body, .. } => body.as_deref(),
            _ => None,
        }
    }

    /// How many bytes of a write to a job's stdin went in before its process closed the stdin
    /// under it: that `409`, `ended`, alone has it.
    pub fn written(&self) -> Option<u64> {
        match self {
            Error::Status { written, .. } => *written,
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Library(message)
            | Error::Status { message, .. }
            | Error::Call(_, message)
            | Error::Json(message)
            | Error::Argument(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(code: Option<&str>, written: Option<u64>) -> Error {
        Error::Status {
            status: 409,
            code: code.map(String::from),
            message: "the job has ended".into(),
            written,
            reason: None,
            retry_after: None,
            body: None,
        }
    }

    /// One of each error other than a server refusal.
    fn not_refusals() -> [Error; 4] {
        [
            Error::Library("library".into()),
            Error::Call(Source::Transport, "call".into()),
            Error::Json("json".into()),
            Error::Argument("argument".into()),
        ]
    }

    #[test]
    fn a_refusal_is_the_servers() {
        assert_eq!(
            refusal(Some("ended"), Some(7)).source_kind(),
            Source::Server
        );
    }

    #[test]
    fn a_call_error_keeps_the_source_it_carries() {
        for source in [
            Source::Server,
            Source::Job,
            Source::Transport,
            Source::Client,
        ] {
            let error = Error::Call(source, "call".into());
            assert_eq!(error.source_kind(), source);
        }
    }

    #[test]
    fn what_failed_here_is_the_clients() {
        for error in [
            Error::Library("library".into()),
            Error::Json("json".into()),
            Error::Argument("argument".into()),
        ] {
            assert_eq!(error.source_kind(), Source::Client, "{error:?}");
        }
    }

    #[test]
    fn a_refusal_answers_its_status_code_and_written_count() {
        let error = refusal(Some("ended"), Some(7));
        assert_eq!(error.status(), Some(409));
        assert_eq!(error.code(), Some("ended"));
        assert_eq!(error.written(), Some(7));
        assert_eq!(error.body(), None);
    }

    #[test]
    fn a_refusal_without_a_code_or_written_count_answers_none_for_them() {
        let error = refusal(None, None);
        assert_eq!(error.status(), Some(409));
        assert_eq!(error.code(), None);
        assert_eq!(error.written(), None);
    }

    #[test]
    fn only_a_refusal_has_a_status_code_or_written_count() {
        for error in not_refusals() {
            assert_eq!(error.status(), None, "{error:?}");
            assert_eq!(error.code(), None, "{error:?}");
            assert_eq!(error.written(), None, "{error:?}");
            assert_eq!(error.reason(), None);
            assert_eq!(error.retry_after(), None);
            assert_eq!(error.body(), None, "{error:?}");
        }
    }

    #[test]
    fn display_is_the_message_alone() {
        assert_eq!(
            refusal(Some("ended"), Some(7)).to_string(),
            "the job has ended"
        );
        for (error, message) in not_refusals()
            .into_iter()
            .zip(["library", "call", "json", "argument"])
        {
            assert_eq!(error.to_string(), message, "{error:?}");
        }
    }
}
