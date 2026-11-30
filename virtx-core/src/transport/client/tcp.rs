//! The client's end of HTTP over TCP: the server at a base URL, each endpoint a path under it.

use std::net::IpAddr;
use std::sync::{Arc, PoisonError, RwLock};

use http::{HeaderMap, header};
use http_body_util::BodyExt;
use reqwest::{RequestBuilder, Url};

use super::{Body, credentials::Credentials};
use crate::{Auth, Error};

/// What is sent with every request, read as each is sent, so that a change reaches the next
/// one: a forwarder opened before keeps a hold on it too.
pub(super) type Shared<T> = Arc<RwLock<T>>;

/// What `shared` holds, as sent now.
pub(super) fn current<T: Clone>(shared: &Shared<T>) -> T {
    shared
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// What requests go out through. Over HTTPS it speaks HTTP/2 where the server offers it, so
/// requests at once are streams of one connection rather than a connection, and a TLS
/// handshake, each. A server holds a connection to so many streams at once (virtx cloud's to
/// 128), and past them a request waits for one to end, on the one connection: so what is held
/// open for as long as a job runs goes through [`held`] instead.
pub(super) fn requests() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
}

/// What a request held open for as long as a job runs is sent through -- a log, which accepts
/// `text/event-stream` -- and a port's WebSocket opened with: HTTP/1.1 alone, a connection
/// each, which no number of them holds another back; and the version a WebSocket upgrades from.
pub(super) fn held() -> reqwest::ClientBuilder {
    reqwest::Client::builder().http1_only()
}

/// Whether `headers` accept `text/event-stream`: a log, which the server holds open for as long
/// as its job runs.
fn held_open(headers: &HeaderMap) -> bool {
    headers.get_all(header::ACCEPT).iter().any(|accept| {
        accept
            .to_str()
            .is_ok_and(|accept| accept.contains("text/event-stream"))
    })
}

/// The server at a base URL. Nothing to close: the server keeps nothing between requests.
pub(super) struct Tcp {
    /// What requests go out through ([`requests`]).
    pub(super) http: reqwest::Client,
    /// What a log is sent through, and a port's WebSocket opened with ([`held`]).
    pub(super) held: reqwest::Client,
    /// Ends in `/`, so a path joins under it.
    pub(super) base: Url,
    pub(super) credentials: Arc<Credentials>,
    pub(super) headers: Shared<HeaderMap>,
}

impl Tcp {
    /// The server whose base URL is `url`, an `http` or `https` URL, with `auth` and `headers`
    /// sent on every request to it. Nothing is sent until the first request.
    pub(super) fn connect(url: &str, auth: Auth, headers: HeaderMap) -> Result<Tcp, Error> {
        Tcp::connect_with(url, auth, headers, |client| client)
    }

    /// [`connect`](Tcp::connect), each of its clients trusting `certificate` alone: a test's
    /// own server.
    #[cfg(test)]
    pub(super) fn trusting(url: &str, certificate: reqwest::Certificate) -> Result<Tcp, Error> {
        let trust =
            move |client: reqwest::ClientBuilder| client.tls_certs_only([certificate.clone()]);
        Tcp::connect_with(url, Auth::None, HeaderMap::new(), trust)
    }

    fn connect_with(
        url: &str,
        auth: Auth,
        headers: HeaderMap,
        tls: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    ) -> Result<Tcp, Error> {
        let mut base = Url::parse(url).map_err(|e| Error::Client(format!("{url}: {e}")))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(Error::Client(format!("not an http or https URL: {base}")));
        }
        not_in_the_clear(&base, &auth)?;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let built = |client: reqwest::ClientBuilder| {
            tls(client)
                .build()
                .map_err(|e| Error::Client(format!("an HTTP client: {e}")))
        };
        Ok(Tcp {
            http: built(requests())?,
            held: built(held())?,
            base,
            credentials: Arc::new(Credentials::new(auth)),
            headers: Arc::new(RwLock::new(headers)),
        })
    }

    /// Send `auth` with every request from now on, in place of what was sent until now.
    pub(super) fn set_auth(&self, auth: Auth) -> Result<(), Error> {
        not_in_the_clear(&self.base, &auth)?;
        self.credentials.set(auth);
        Ok(())
    }

    /// Send `headers` with every request from now on, in place of those sent until now.
    pub(super) fn set_headers(&self, headers: HeaderMap) {
        *self.headers.write().unwrap_or_else(PoisonError::into_inner) = headers;
    }

    /// Send `request`, whose URI is a path under the base.
    pub(super) async fn send(
        &self,
        request: http::Request<Body>,
    ) -> Result<http::Response<Body>, Error> {
        let (parts, body) = request.into_parts();
        let url = self
            .base
            .join(parts.uri.to_string().trim_start_matches('/'))
            .map_err(|e| Error::Client(format!("{}: {e}", parts.uri)))?;
        // The request's own headers win over the ones sent with every request.
        let client = match held_open(&parts.headers) {
            true => &self.held,
            false => &self.http,
        };
        let mut headers = current(&self.headers);
        headers.extend(parts.headers);
        let request = client
            .request(parts.method, url)
            .body(reqwest::Body::wrap(body));
        let token = self.credentials.token().await.map_err(Error::Client)?;
        let response = authorized(request, headers, token.as_deref())
            .send()
            .await
            .map_err(|e| Error::Transport(format!("{e:#}")))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            self.credentials.refused();
        }
        let response: http::Response<reqwest::Body> = response.into();
        Ok(response.map(|body| body.map_err(std::io::Error::other).boxed()))
    }
}

/// `request` with `headers`, and `token` as its `Authorization` in place of any among them.
pub(super) fn authorized(
    request: RequestBuilder,
    mut headers: HeaderMap,
    token: Option<&str>,
) -> RequestBuilder {
    match token {
        None => request.headers(headers),
        Some(token) => {
            headers.remove(header::AUTHORIZATION);
            request.headers(headers).bearer_auth(token)
        }
    }
}

/// Refuses `auth` to `base` when its token would go in the clear: over `http` to any host but this
/// machine's loopback, where a local server is (the protocol) and no wire.
fn not_in_the_clear(base: &Url, auth: &Auth) -> Result<(), Error> {
    if matches!(auth, Auth::None) || base.scheme() == "https" {
        return Ok(());
    }
    let loopback = base.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if !loopback {
        return Err(Error::Client(format!(
            "a token would go in the clear to {base}: reach the server over https"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(headers: &[(&str, &str)], token: Option<&str>) -> HeaderMap {
        let mut given = HeaderMap::new();
        for (name, value) in headers {
            let name = header::HeaderName::from_bytes(name.as_bytes()).unwrap();
            given.append(name, value.parse().unwrap());
        }
        let request = reqwest::Client::new().get("http://127.0.0.1:9/");
        authorized(request, given, token)
            .build()
            .unwrap()
            .headers()
            .clone()
    }

    #[test]
    fn a_token_takes_the_place_of_an_authorization_header_and_leaves_the_rest() {
        let given = [("authorization", "Bearer mine"), ("virtx-project", "p")];
        let headers = sent(&given, Some("t"));
        let authorization: Vec<_> = headers.get_all(header::AUTHORIZATION).iter().collect();
        assert_eq!(authorization, ["Bearer t"]);
        assert_eq!(headers["virtx-project"], "p");
    }

    #[test]
    fn without_a_token_the_headers_go_as_given() {
        let headers = sent(&[("authorization", "Bearer mine")], None);
        assert_eq!(headers[header::AUTHORIZATION], "Bearer mine");
    }

    /// Over HTTPS to a server that offers HTTP/2, requests sent at once once a connection is
    /// open go as HTTP/2 streams of that one connection. The client trusts the test's own
    /// certificate and is otherwise the one `connect` makes.
    #[tokio::test]
    async fn over_https_requests_are_http2_streams_of_one_connection() {
        let router = axum::Router::new().route(
            "/version",
            axum::routing::get(|version: http::Version| async move { format!("{version:?}") }),
        );
        let (url, certificate, accepted) = super::super::tls::serve(router).await;
        let tcp = Tcp::trusting(&url, certificate).unwrap();
        let version = async || {
            let request = http::Request::get("/version")
                .body(super::super::full(""))
                .unwrap();
            let body = tcp.send(request).await.unwrap().into_body();
            String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap()
        };

        assert_eq!(version().await, "HTTP/2.0");
        let versions = futures_util::future::join_all((0..8).map(|_| version())).await;
        assert!(versions.iter().all(|v| v == "HTTP/2.0"), "{versions:?}");
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Over HTTPS to a server that holds a connection to two streams at once, two logs held open
    /// hold no other request back: a log goes on a connection of its own.
    #[tokio::test]
    async fn over_https_logs_held_open_hold_no_request_back_past_the_servers_streams() {
        let router = axum::Router::new()
            .route(
                "/log",
                axum::routing::get(|| async {
                    // Held open, as a running job's log is.
                    let never = futures_util::stream::pending::<Result<String, std::io::Error>>();
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from_stream(never),
                    )
                }),
            )
            .route("/version", axum::routing::get(|| async { "answered" }));
        let (url, certificate, _) = super::super::tls::serve_streams(router, 2).await;
        let tcp = Tcp::trusting(&url, certificate).unwrap();
        // A log asked for alone, as one is read, and beside JSON, as an exec that reads its log
        // asks.
        for accept in ["text/event-stream", "text/event-stream, application/json"] {
            let mut logs = Vec::new();
            for _ in 0..2 {
                let request = http::Request::get("/log")
                    .header(header::ACCEPT, accept)
                    .body(super::super::full(""))
                    .unwrap();
                logs.push(tcp.send(request).await.unwrap());
            }

            let request = http::Request::get("/version")
                .body(super::super::full(""))
                .unwrap();
            // A minute: what is tried is that it is answered, not how soon.
            let answered =
                tokio::time::timeout(std::time::Duration::from_secs(60), tcp.send(request))
                    .await
                    .unwrap_or_else(|_| panic!("held back behind the logs accepting {accept}"))
                    .unwrap();
            let body = answered.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body, "answered");
            drop(logs);
        }
    }
}
