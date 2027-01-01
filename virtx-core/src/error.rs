//! Why a client's request failed, whichever endpoint it went to, and where.

#[cfg(feature = "client")]
use std::fmt;

use serde::{Deserialize, Serialize};

/// Where a call failed, which every error names whatever else it carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The server answered the request with an error: its HTTP status says which.
    Server,
    /// The job the request started failed, or was removed before it ended.
    Job,
    /// The request or its answer did not get through: the connection failed or the session
    /// ended.
    Transport,
    /// This side failed: an argument, a file on this machine, or an answer it could not read.
    Client,
}

/// Why a call failed. Each variant is one [`Source`]: what made the error says where it
/// failed by the variant it picks.
#[cfg(feature = "client")]
#[derive(Clone, Debug)]
pub enum Error {
    /// The request did not reach the server, or its response did not come back: the
    /// connection failed or the session ended.
    Transport(String),
    /// The server refused the request with an HTTP status: the status, and why, for a person,
    /// as `code: message` where the server answered its error as the protocol's Resources do,
    /// and as the codes and messages of its `errors` where its registry refused; and the
    /// members its error had beside those. A `401` or a `403` from any endpoint says the headers
    /// are not what it wants: a client may set new ones and send the request again.
    Status(u16, String, Members),
    /// An HTTP response that is not the protocol's error: its status, what it was rather than
    /// its body for a person, and its raw body if it had one.
    Refusal {
        status: u16,
        description: String,
        body: Option<String>,
        retry_after: Option<u64>,
    },
    /// A job ended without doing what it was started for: why, for a person, as the job's
    /// `error` says.
    Job(String),
    /// This side failed: an argument that is not what the call takes, a file on this machine
    /// that could not be read or written, or an answer it could not read.
    Client(String),
}

/// What a refusal answered as the protocol's Resources do says beside its `code` and
/// `message`, of the members this client knows.
#[cfg(feature = "client")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Members {
    /// How many bytes of a write to a job's stdin went in before its process closed it: the
    /// `409`, `ended`, of a write cut part-way.
    pub written: Option<u64>,
    /// The server's reason for this code, such as the quota that was exceeded.
    pub reason: Option<String>,
    /// Seconds the final response asks the caller to wait.
    pub retry_after: Option<u64>,
}

#[cfg(feature = "client")]
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Transport(reason) | Error::Job(reason) | Error::Client(reason) => {
                f.write_str(reason)
            }
            Error::Status(status, body, _) => {
                let reason = http::StatusCode::from_u16(*status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("");
                write!(f, "the server answered {status} {reason}")?;
                if !body.is_empty() {
                    write!(f, ": {body}")?;
                }
                Ok(())
            }
            Error::Refusal {
                status,
                description,
                ..
            } => {
                let reason = http::StatusCode::from_u16(*status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("");
                write!(f, "the server answered {status} {reason}")?;
                if !description.is_empty() {
                    write!(f, "; {description}")?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(feature = "client")]
impl std::error::Error for Error {}

#[cfg(feature = "client")]
impl Error {
    /// Where it failed.
    pub fn source_kind(&self) -> Source {
        match self {
            Error::Status(..) | Error::Refusal { .. } => Source::Server,
            Error::Job(_) => Source::Job,
            Error::Transport(_) => Source::Transport,
            Error::Client(_) => Source::Client,
        }
    }

    /// The HTTP status the server refused the request with, if it did.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Status(status, _, _) | Error::Refusal { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// How many bytes of a write to a job's stdin went in, where its process closed it under
    /// the write part-way: the `written` of that `409`, `ended`.
    pub fn written(&self) -> Option<u64> {
        match self {
            Error::Status(_, _, members) => members.written,
            _ => None,
        }
    }

    /// The protocol's reason for this refusal, when the server supplied one.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Error::Status(_, _, members) => members.reason.as_deref(),
            _ => None,
        }
    }

    /// The final response's Retry-After in seconds, independent of the client's backoff.
    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Error::Status(_, _, members) => members.retry_after,
            Error::Refusal { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub(crate) async fn refused(response: http::Response<http_over_x::Body>) -> Error {
        let retry_after = response
            .headers()
            .get(http::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|value| value.parse().ok());
        let mut error = Error::from(http_over_x::refused(response).await);
        match &mut error {
            Error::Status(_, _, members) => members.retry_after = retry_after,
            Error::Refusal {
                retry_after: delay, ..
            } => *delay = retry_after,
            _ => {}
        }
        error
    }

    /// The code of a refusal the server answered as the protocol's Resources do
    /// (`{"error": {"code", "message"}}`): `not_found`, `in_use`, `quota` and the like. What a
    /// client branches on, rather than the message.
    pub fn code(&self) -> Option<&str> {
        let Error::Status(_, said, _) = self else {
            return None;
        };
        let (code, _) = said.split_once(": ")?;
        let protocol = !code.is_empty()
            && code
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        protocol.then_some(code)
    }
}

/// The wire's error, as this crate's: the members of a refusal this client knows kept.
#[cfg(feature = "client")]
impl From<http_over_x::Error> for Error {
    fn from(error: http_over_x::Error) -> Self {
        match error {
            http_over_x::Error::Transport(reason) => Error::Transport(reason),
            http_over_x::Error::Client(reason) => Error::Client(reason),
            http_over_x::Error::Status(status, said, members) => {
                let written = members.get("written").and_then(serde_json::Value::as_u64);
                let reason = members
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                Error::Status(
                    status,
                    said,
                    Members {
                        written,
                        reason,
                        retry_after: None,
                    },
                )
            }
            http_over_x::Error::Refusal {
                status,
                description,
                body,
            } => match body.as_deref().and_then(registry_errors) {
                Some(why) => Error::Status(status, why, Members::default()),
                None => Error::Refusal {
                    retry_after: None,
                    status,
                    description,
                    body,
                },
            },
        }
    }
}

/// The codes and messages of `body`, a registry's `{"errors": [{"code", "message"}]}`, as
/// `CODE message`, joined by `; `: none for a body in any other shape, or with no errors.
#[cfg(feature = "client")]
fn registry_errors(body: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Errors {
        errors: Vec<ErrorItem>,
    }
    #[derive(Deserialize)]
    struct ErrorItem {
        code: String,
        #[serde(default)]
        message: String,
    }
    let Errors { errors } = serde_json::from_str(body).ok()?;
    let errors: Vec<_> = errors
        .iter()
        .map(|e| format!("{} {}", e.code, e.message).trim().to_owned())
        .collect();
    (!errors.is_empty()).then(|| errors.join("; "))
}

/// Why a call by name failed, as a package reads it, through the C ABI or not: `{"message": "...", "source": "server"}`, `source` where
/// it failed (`server`, `job`, `transport` or `client`), with `"status": 404` beside it when
/// the server refused the request with that HTTP status, `"code"` the protocol's where it
/// answered its error as the protocol does (`not_found`, `in_use`), `"written"` where that error
/// had it, and `"body"` where the refusal had a body that was not a JSON error.
#[cfg(feature = "client")]
#[derive(Debug, Serialize)]
pub struct Failure {
    message: String,
    source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    written: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

#[cfg(feature = "client")]
impl From<Error> for Failure {
    fn from(error: Error) -> Failure {
        let status = error.status();
        let body = match &error {
            Error::Refusal { body, .. } => body.clone(),
            _ => None,
        };
        Failure {
            message: error.to_string(),
            source: error.source_kind(),
            status,
            code: error.code().map(str::to_owned),
            written: error.written(),
            reason: error.reason().map(str::to_owned),
            retry_after: error.retry_after(),
            body,
        }
    }
}

#[cfg(all(test, feature = "client"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_plain_refusal_keeps_its_body_and_delay() {
        let response = http::Response::builder()
            .status(429)
            .header("retry-after", "17")
            .body(http_over_x::full("slow down"))
            .unwrap();
        let failure = Failure::from(Error::refused(response).await);
        assert_eq!(failure.body.as_deref(), Some("slow down"));
        assert_eq!(failure.retry_after, Some(17));
        assert_eq!(failure.reason, None);
    }

    #[tokio::test]
    async fn a_refusal_keeps_its_reason_and_the_delay_from_its_headers() {
        for (status, code, reason, seconds) in [
            (422, "quota", "machine_size", None),
            (400, "unsupported", "gpu_unsupported", None),
            (429, "quota", "requests", Some(37)),
            (429, "quota", "disk", Some(0)),
            (503, "capacity", "busy", Some(2)),
        ] {
            let mut response = http::Response::builder().status(status);
            if let Some(wait) = seconds {
                response = response.header("retry-after", wait.to_string());
            }
            let body = serde_json::json!({"error":{"code":code, "message":"denied", "reason":reason, "retry_after":99}});
            let response = response.body(http_over_x::full(body.to_string())).unwrap();
            let error = Error::refused(response).await;
            assert_eq!(error.code(), Some(code));
            assert_eq!(error.reason(), Some(reason));
            assert_eq!(error.retry_after(), seconds);
            let failure = serde_json::to_value(Failure::from(error)).unwrap();
            assert_eq!(failure["reason"], reason);
            assert_eq!(
                failure.get("retry_after"),
                seconds.map(serde_json::Value::from).as_ref()
            );
        }
    }

    #[tokio::test]
    async fn malformed_details_do_not_hide_the_refusal() {
        for header in ["", "-1", "+1", "1.5", "18446744073709551616"] {
            let response = http::Response::builder()
                .status(429)
                .header("retry-after", header)
                .body(http_over_x::full(
                    r#"{"error":{"code":"quota","message":"denied","reason":7}}"#,
                ))
                .unwrap();
            let error = Error::refused(response).await;
            assert_eq!(error.code(), Some("quota"));
            assert_eq!(error.reason(), None);
            assert_eq!(error.retry_after(), None);
        }
    }

    #[test]
    fn a_refusal_reads_as_its_status_and_why() {
        let refused = Error::Status(409, "in_use: held".into(), Members::default());
        assert_eq!(
            refused.to_string(),
            "the server answered 409 Conflict: in_use: held"
        );
        assert_eq!(
            Error::Status(404, String::new(), Members::default()).to_string(),
            "the server answered 404 Not Found"
        );
        // A status HTTP gives no reason has none.
        assert_eq!(
            Error::Status(599, "odd".into(), Members::default()).to_string(),
            "the server answered 599 : odd"
        );
        assert_eq!(Error::Transport("gone".into()).to_string(), "gone");
    }

    #[test]
    fn a_refusal_gives_its_status() {
        assert_eq!(
            Error::Status(404, "not found".into(), Members::default()).status(),
            Some(404)
        );
        assert_eq!(
            Error::Refusal {
                status: 503,
                description: "not the server's answer".into(),
                body: None,
                retry_after: None,
            }
            .status(),
            Some(503)
        );
        assert_eq!(Error::Transport("connection reset".into()).status(), None);
        assert_eq!(Error::Client("bad json".into()).status(), None);
    }

    #[test]
    fn a_refusal_in_the_protocol_s_shape_gives_its_code() {
        assert_eq!(
            Error::Status(
                409,
                "in_use: volume `dev` is mounted".into(),
                Members::default()
            )
            .code(),
            Some("in_use")
        );
        assert_eq!(
            Error::Status(404, "not_found: no sandbox s1".into(), Members::default()).code(),
            Some("not_found")
        );
        // A refusal not in the protocol's shape, or none: no code.
        assert_eq!(
            Error::Status(500, "Internal Server Error".into(), Members::default()).code(),
            None
        );
        assert_eq!(
            Error::Status(
                503,
                "no room for it yet: try again".into(),
                Members::default()
            )
            .code(),
            None
        );
        assert_eq!(
            Error::Status(
                404,
                "MANIFEST_UNKNOWN: no such tag".into(),
                Members::default()
            )
            .code(),
            None
        );
        assert_eq!(
            Error::Status(404, String::new(), Members::default()).code(),
            None
        );
        assert_eq!(
            Error::Status(404, "/work/a.txt".into(), Members::default()).code(),
            None
        );
        assert_eq!(Error::Transport("refused: x".into()).code(), None);
    }

    #[test]
    fn a_registry_s_refusal_reads_as_its_codes_and_messages() {
        let refusal = |body: &str| {
            Error::from(http_over_x::Error::Refusal {
                status: 401,
                description: "not the server's answer (application/json, 61 bytes)".into(),
                body: Some(body.into()),
            })
        };
        let refused = refusal(r#"{"errors":[{"code":"UNAUTHORIZED","message":"Unauthorized"}]}"#);
        assert!(
            matches!(&refused, Error::Status(401, why, _) if why == "UNAUTHORIZED Unauthorized"),
            "{refused:?}"
        );
        assert_eq!(
            refused.to_string(),
            "the server answered 401 Unauthorized: UNAUTHORIZED Unauthorized"
        );
        assert_eq!(refused.code(), None);
        let two =
            refusal(r#"{"errors":[{"code":"DENIED","message":"no"},{"code":"NAME_UNKNOWN"}]}"#);
        assert_eq!(
            two.to_string(),
            "the server answered 401 Unauthorized: DENIED no; NAME_UNKNOWN"
        );
        // No errors, or another shape: the refusal as the wire read it, its body kept.
        for body in [r#"{"errors":[]}"#, r#"{"detail":"no"}"#, "<html></html>"] {
            let refused = refusal(body);
            assert!(
                matches!(&refused, Error::Refusal { status: 401, body: Some(b), .. } if b == body),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn an_error_names_where_it_failed() {
        let cases = [
            (
                Error::Status(409, "in_use: held".into(), Members::default()),
                Source::Server,
            ),
            (Error::Job("step 1 exited 3".into()), Source::Job),
            (
                Error::Transport("connection reset".into()),
                Source::Transport,
            ),
            (Error::Client("not UTF-8".into()), Source::Client),
        ];
        for (error, source) in cases {
            assert_eq!(error.source_kind(), source, "{error:?}");
        }
    }
}
