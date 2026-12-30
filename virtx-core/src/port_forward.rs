//! A sandbox's port forwarded by this client, on either side of the sandbox.
//!
//! A port in the sandbox is reached at an address on this machine. A server on this machine may
//! answer each such port's loopback address, its `url`, which is reached as it is where no other
//! address is asked for. Otherwise the forwarder listens at that address, and each connection to
//! it is carried to the `url` where there is one, and in a WebSocket of the subprotocol
//! `virtx.tcp.half-close` or `virtx.tcp` to `/sandboxes/{id}/ports/{port}` where there is none.
//! It carries binary messages with the requests' credentials and project: over TCP, a connection,
//! upgraded from HTTP/1.1; over stdio, a stream of the HTTP/2 connection the requests go by.
//!
//! A port on local is reached by the sandbox's processes at `10.0.2.2`, each of their
//! connections carried to the forwarder's target on this machine. The server is held a WebSocket
//! of `virtx.tcp` at `/sandboxes/{id}/client-ports/{port}` while the port is taken. A process's
//! connection to the port is said on it with an empty binary message: the target is connected to
//! then, and the connection answered with another empty message once it is reached, or the
//! WebSocket closed when it is not, which refuses it. Each WebSocket carries one connection, and
//! another is opened to wait for the next as soon as one is said.
//!
//! A connection that fails -- its WebSocket refused, or closed before the port sent a byte; its
//! target not reached -- is closed, and what was seen is kept as the forwarder's
//! [last error](PortForwarder::last_error) until a connection reaches the port, and warned of,
//! naming the port.

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::{
    convert::Infallible,
    future::Future,
    net::{SocketAddr, ToSocketAddrs},
    ops::Deref,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{
    SinkExt, StreamExt,
    stream::{FuturesUnordered, SplitSink, SplitStream},
};
use http_over_x::{WebSocket, websocket::Message};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

use crate::Client;
use http_over_x::segment;

use crate::{Error, PortSide, warning};

/// Sandbox ports prefer half-close. Ports on local always use `virtx.tcp`.
const TCP_SUBPROTOCOL: &str = "virtx.tcp";
const HALF_CLOSE: &str = "virtx.tcp.half-close";

/// How much of a port's TCP one message carries at most.
const CHUNK: usize = 64 << 10;

/// How long reaching what a connection is carried to may take before it is closed.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a port WebSocket that has sent its close waits for the server's.
const CLOSE_WAIT: Duration = Duration::from_secs(10);

/// Why a connection through a forwarder failed: its WebSocket refused, the server not reached,
/// the WebSocket closed before the port sent a byte, with the reason the server gave if it gave
/// one, or what it is carried to not reached.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ForwardError {
    /// For a person: the port, and what the server answered.
    pub message: String,
    /// Where it failed: the server, where it refused the WebSocket; the transport otherwise.
    pub source: crate::Source,
    /// The HTTP status the server refused the WebSocket with, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// The protocol's code it refused with, where it answered one: `not_found` and the like.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl ForwardError {
    fn new(message: impl Into<String>) -> ForwardError {
        ForwardError {
            message: message.into(),
            source: crate::Source::Transport,
            status: None,
            code: None,
        }
    }
}

/// A forwarder's failures: the port they are of, as a person knows it, and the last since a
/// connection last reached the port.
struct Failures {
    port: String,
    last: Mutex<Option<ForwardError>>,
}

impl Failures {
    fn new(port: String) -> Arc<Failures> {
        Arc::new(Failures {
            port,
            last: Mutex::default(),
        })
    }

    /// Keep `failed`, named for the port, as the last, and warn of it.
    fn fail(&self, failed: ForwardError) {
        let failed = ForwardError {
            message: format!("{}: {}", self.port, failed.message),
            ..failed
        };
        warning::warn(failed.message.clone());
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Some(failed);
    }

    /// A connection reached the port: what failed before is no longer the port's state.
    fn reached(&self) {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// What opening a forwarder takes: the sandbox's port, on its side, and the forwarder's local
/// end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PortForwarderArgs {
    /// The sandbox, by id.
    pub sandbox: String,

    /// The port, one the sandbox was made with on the side `on`.
    pub port: u16,

    /// Which side the port is on.
    #[serde(default)]
    pub on: PortSide,

    /// The port's `url`, as a server on this machine answers a port in the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// The local end, `host:port`: for a port in the sandbox, the address it is reached at,
    /// `127.0.0.1:0` without one, so a free port; for a port on local, the target each of the
    /// sandbox's connections to it is carried to, `127.0.0.1:{port}` without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
}

impl PortForwarderArgs {
    /// The port `port` in the sandbox `sandbox`, its local end left to the forwarder.
    pub fn new(sandbox: impl Into<String>, port: u16) -> Self {
        PortForwarderArgs {
            sandbox: sandbox.into(),
            port,
            on: PortSide::Sandbox,
            url: None,
            local: None,
        }
    }

    pub fn on(mut self, on: PortSide) -> Self {
        self.on = on;
        self
    }

    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }

    pub fn local(mut self, local: impl Into<String>) -> Self {
        self.local = Some(local.into());
        self
    }
}

/// Where a forwarder is: opening, open at its local end, or ended by what ended it.
#[derive(Clone)]
enum Phase {
    Opening,
    Open(String),
    Ended(Error),
}

/// A sandbox's port, on either side, forwarded for as long as what [`open`](Self::open) answers
/// with it runs: one in the sandbox reached at its local end, one on local reaching its local
/// end from the sandbox.
pub struct PortForwarder {
    phase: watch::Receiver<Phase>,
    /// Nothing where no connection goes through the forwarder: a port in the sandbox reached at
    /// a server's own address.
    failures: Option<Arc<Failures>>,
    #[cfg(test)]
    tasks: Arc<AtomicUsize>,
}

impl PortForwarder {
    /// Forward the port `args` names over `client`'s connection, borrowed or held: the
    /// forwarder, and what forwards, a future that runs on the runtime it is polled in until the
    /// forwarder ends, and stops it when dropped. It is open, or why not, once [`opened`](Self::opened) answers.
    ///
    /// A port in the sandbox with the `url` a server on this machine answered for it is reached
    /// there, unless another local address is asked for, whose connections are carried there.
    /// Without one, each connection to the local address is carried to
    /// `/sandboxes/{id}/ports/{port}` in a WebSocket, in the project `client`
    /// names as it is opened. A port on local is taken as the module says.
    pub fn open<C>(
        client: C,
        args: PortForwarderArgs,
    ) -> (PortForwarder, impl Future<Output = ()> + Send + use<C>)
    where
        C: Deref<Target = Client> + Send + Sync,
    {
        let PortForwarderArgs {
            sandbox,
            port,
            on,
            url,
            local,
        } = args;
        let way = match on {
            PortSide::Local => Ok(Way::Take {
                target: local.unwrap_or_else(|| format!("127.0.0.1:{port}")),
                failures: Failures::new(format!("port {port} on local")),
            }),
            PortSide::Sandbox => {
                // The address a server on this machine answered, as `http://127.0.0.1:54123`.
                let served_at = |url: &str| {
                    let parsed = reqwest::Url::parse(url)
                        .map_err(|e| Error::Client(format!("{url}: {e}")))?;
                    let (Some(host), Some(port)) =
                        (parsed.host_str(), parsed.port_or_known_default())
                    else {
                        return Err(Error::Client(format!("{url} names no host and port")));
                    };
                    (host, port)
                        .to_socket_addrs()
                        .map_err(|e| Error::Transport(format!("{url}: {e}")))?
                        .next()
                        .ok_or_else(|| Error::Transport(format!("{url} is no address")))
                };
                let reached = match url.as_deref() {
                    Some(url) => served_at(url).map(Reached::Address),
                    None => Ok(Reached::Tunnel(format!(
                        "/sandboxes/{}/ports/{port}",
                        segment(&sandbox)
                    ))),
                };
                match (reached, local) {
                    (Err(e), _) => Err(e),
                    (Ok(Reached::Address(address)), None) => Ok(Way::Served(address)),
                    (Ok(reached), local) => {
                        let local = local.as_deref().unwrap_or("127.0.0.1:0");
                        let opening = |e| Error::Client(format!("listening at {local}: {e}"));
                        let listener = std::net::TcpListener::bind(local).map_err(opening);
                        let listener = listener.and_then(|listener| {
                            listener.set_nonblocking(true).map_err(opening)?;
                            Ok((listener.local_addr().map_err(opening)?, listener))
                        });
                        listener.map(|(address, listener)| Way::Listen {
                            reached,
                            listener,
                            address,
                            failures: Failures::new(format!("port {port}, forwarded at {address}")),
                        })
                    }
                }
            }
        };
        let (phase, failures) = match &way {
            Err(e) => (Phase::Ended(e.clone()), None),
            Ok(Way::Served(address)) => (Phase::Open(address.to_string()), None),
            Ok(Way::Listen {
                address, failures, ..
            }) => (Phase::Open(address.to_string()), Some(Arc::clone(failures))),
            Ok(Way::Take { failures, .. }) => (Phase::Opening, Some(Arc::clone(failures))),
        };
        let (said, phase) = watch::channel(phase);
        let forwarder = PortForwarder {
            phase,
            failures,
            #[cfg(test)]
            tasks: Arc::default(),
        };
        #[cfg(test)]
        let count = Arc::clone(&forwarder.tasks);
        let forwarding = async move {
            match way {
                Ok(Way::Take { target, failures }) => {
                    let Err(ended) =
                        take_local(&client, &sandbox, port, &target, &failures, &said).await;
                    said.send_replace(Phase::Ended(ended));
                }
                Ok(Way::Listen {
                    reached,
                    listener,
                    failures,
                    ..
                }) => match TcpListener::from_std(listener) {
                    Ok(listener) => {
                        accept(
                            &client,
                            listener,
                            reached,
                            failures,
                            #[cfg(test)]
                            count,
                        )
                        .await
                    }
                    Err(e) => {
                        let e = Error::Client(format!("listening for port {port}: {e}"));
                        said.send_replace(Phase::Ended(e));
                    }
                },
                // Open at the server's own address, which no connection goes through the
                // forwarder to, or ended before it opened: as it is until this is dropped.
                Ok(Way::Served(_)) | Err(_) => std::future::pending().await,
            }
        };
        (forwarder, forwarding)
    }

    /// Answers once it is open with its local end, as `host:port`: for a port in the sandbox
    /// the address it is reached at, for a port on local the target its connections are carried
    /// to; or with why it did not open, such as `404` for a port on local the sandbox was not
    /// made with.
    pub fn opened(&self) -> impl Future<Output = Result<String, Error>> + Send + 'static {
        let mut phase = self.phase.clone();
        async move {
            let seen = phase
                .wait_for(|phase| !matches!(phase, Phase::Opening))
                .await;
            match seen.as_deref() {
                Ok(Phase::Open(local)) => Ok(local.clone()),
                Ok(Phase::Ended(e)) => Err(e.clone()),
                _ => Err(Error::Client("the port forwarder was closed".into())),
            }
        }
    }

    /// Answers once it has ended, with what ended it: for a port on local, `404` once the
    /// sandbox is gone, or what else ended its taking; for a port in the sandbox, which is
    /// forwarded until it is closed, why it did not open. Closed, it answers so.
    pub fn closed(&self) -> impl Future<Output = Error> + Send + 'static {
        let mut phase = self.phase.clone();
        async move {
            let seen = phase
                .wait_for(|phase| matches!(phase, Phase::Ended(_)))
                .await;
            match seen.as_deref() {
                Ok(Phase::Ended(e)) => e.clone(),
                _ => Error::Client("the port forwarder was closed".into()),
            }
        }
    }

    /// Why the last connection through the forwarder that failed did, since one last reached
    /// the port: `None` while none has, and again once a connection reaches it. It is the last
    /// failure, not whether the port is reached now. A port in the sandbox reached at a server's
    /// own address has no connection through the forwarder, so none.
    pub fn last_error(&self) -> Option<ForwardError> {
        let failures = self.failures.as_ref()?;
        failures
            .last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    fn tasks(&self) -> usize {
        self.tasks.load(SeqCst)
    }
}

/// Where a port in the sandbox is reached: at a server's own address on this machine, or in a
/// WebSocket to the path.
enum Reached {
    Address(SocketAddr),
    Tunnel(String),
}

/// How a forwarder reaches its port: a port on local taken, its connections carried to
/// `target`; a port in the sandbox at the address its server answered, or through `listener`, at
/// `address`, its connections carried to where `reached` says.
enum Way {
    Take {
        target: String,
        failures: Arc<Failures>,
    },
    Served(SocketAddr),
    Listen {
        reached: Reached,
        listener: std::net::TcpListener,
        address: SocketAddr,
        failures: Arc<Failures>,
    },
}

/// Take `listener`'s connections and carry each to where `reached` says over `client`, each
/// failure said to `failures`.
async fn accept(
    client: &Client,
    listener: TcpListener,
    reached: Reached,
    failures: Arc<Failures>,
    #[cfg(test)] count: Arc<AtomicUsize>,
) {
    let mut connections = FuturesUnordered::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                // An error here is a connection's or the process's, and the listener stays open
                // either way.
                let accepted = match accepted {
                    Ok((accepted, _)) => accepted,
                    Err(e) => {
                        use std::io::ErrorKind::*;
                        // Not at all where it is one connection's, reset before it was taken,
                        // and a second where it is the process's, such as running out of
                        // descriptors, which taking the next one at once would meet again.
                        let wait = match e.kind() {
                            ConnectionAborted | ConnectionRefused | ConnectionReset
                            | Interrupted | WouldBlock => None,
                            _ => Some(Duration::from_secs(1)),
                        };
                        if let Some(wait) = wait {
                            warning::warn(format!(
                                "{}: accepting a connection failed, trying again in {}s: {e}",
                                failures.port,
                                wait.as_secs()
                            ));
                            // The connections carried go on meanwhile: their ends free what
                            // the process ran out of.
                            let pause = tokio::time::sleep(wait);
                            tokio::pin!(pause);
                            loop {
                                tokio::select! {
                                    () = &mut pause => break,
                                    Some(()) = connections.next(), if !connections.is_empty() => {}
                                }
                            }
                        }
                        continue;
                    }
                };
                let (reached, failures) = (&reached, &failures);
                connections.push(async move {
                    // Failed, the connection closes: as a port nothing listens on does.
                    if let Err(failure) = forward(client, accepted, reached, failures).await {
                        failures.fail(failure);
                    }
                });
            }
            Some(()) = connections.next(), if !connections.is_empty() => {}
        }
        #[cfg(test)]
        count.store(connections.len(), SeqCst);
    }
}

/// Carry `accepted` to where `reached` says over `client`, until both directions end.
async fn forward(
    client: &Client,
    mut accepted: TcpStream,
    reached: &Reached,
    failures: &Failures,
) -> Result<(), ForwardError> {
    match reached {
        Reached::Address(address) => {
            let reaching = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address));
            let mut reached = match reaching.await {
                Ok(Ok(reached)) => reached,
                Ok(Err(e)) => {
                    return Err(ForwardError::new(format!(
                        "the server's address {address} was not reached: {e}"
                    )));
                }
                Err(_) => {
                    return Err(ForwardError::new(format!(
                        "the server's address {address} was not reached in time"
                    )));
                }
            };
            failures.reached();
            let _ = tokio::io::copy_bidirectional(&mut accepted, &mut reached).await;
            Ok(())
        }
        Reached::Tunnel(path) => {
            // Offer one name at a time: the wire does not report which the server chose.
            let open = |protocol| {
                client
                    .wire()
                    .websocket(path, client.headers(), Some(protocol))
            };
            let (socket, halves) = match open(HALF_CLOSE).await.map_err(refusal) {
                Ok(socket) => (socket, true),
                Err(e) if e.status == Some(400) && e.code.as_deref() == Some("invalid") => {
                    (open(TCP_SUBPROTOCOL).await.map_err(refusal)?, false)
                }
                Err(e) => return Err(e),
            };
            carry(accepted, socket, Some(failures), halves).await
        }
    }
}

/// Why a port WebSocket did not open: the server's refusal, with its status and code,
/// or the server not reached.
fn refusal(error: http_over_x::Error) -> ForwardError {
    let error = Error::from(error);
    match error.status() {
        None => ForwardError {
            source: error.source_kind(),
            ..ForwardError::new(format!("the server was not reached: {error}"))
        },
        status => ForwardError {
            message: format!("its WebSocket was refused: {error}"),
            source: error.source_kind(),
            status,
            code: error.code().map(str::to_owned),
        },
    }
}

/// How a carried connection ended.
enum End {
    /// Its TCP ended, by the client.
    Client,
    /// The server closed the WebSocket, saying why if it did.
    Closed(Option<String>),
    /// The WebSocket failed.
    Failed(String),
}

/// With half-close, an empty binary message ends one direction. A sandbox port is reached
/// on its first binary message, even an immediate FIN; a local target before it is accepted.
async fn carry(
    mut tcp: TcpStream,
    socket: WebSocket,
    mut waiting: Option<&Failures>,
    halves: bool,
) -> Result<(), ForwardError> {
    let (mut sink, mut messages) = socket.split();
    let (mut from, mut to) = tcp.split();
    let end = {
        let send = async {
            let mut buffer = vec![0u8; CHUNK];
            loop {
                let n = from.read(&mut buffer).await.map_err(|_| End::Client)?;
                if n == 0 && !halves {
                    return Ok(());
                }
                let message = Message::Binary(Bytes::copy_from_slice(&buffer[..n]));
                sink.send(message)
                    .await
                    .map_err(|e| End::Failed(e.to_string()))?;
                if n == 0 {
                    return Ok(());
                }
            }
        };
        tokio::pin!(send);
        // Keep a partial write across polls of the other direction, at most one message.
        let mut pending = Bytes::new();
        let (mut read_all, mut written_all) = (false, false);
        loop {
            if read_all && written_all {
                break End::Client;
            }
            tokio::select! {
                sent = &mut send, if !read_all => match sent {
                    Ok(()) if !halves => {
                        // EOF ends both directions, after the message already being written.
                        let _ = tokio::time::timeout(CLOSE_WAIT, to.write_all(&pending)).await;
                        break End::Client;
                    }
                    Ok(()) => read_all = true,
                    Err(End::Failed(why)) if waiting.is_some() => {
                        // The server's close can follow the failed send.
                        let closing = tokio::time::timeout(Duration::from_secs(1), messages.next());
                        break match closing.await {
                            Ok(Some(Ok(Message::Close(close)))) => {
                                End::Closed(close.map(|close| close.reason).filter(|r| !r.is_empty()))
                            }
                            Ok(None) => End::Closed(None),
                            _ => End::Failed(why),
                        };
                    }
                    Err(end) => break end,
                },
                written = to.write_buf(&mut pending), if !pending.is_empty() => {
                    if matches!(written, Ok(0) | Err(_)) {
                        break End::Client;
                    }
                }
                received = messages.next(), if pending.is_empty() => match received {
                    Some(Ok(Message::Binary(bytes))) if !written_all => {
                        if let Some(failures) = waiting.take() {
                            failures.reached();
                        }
                        if halves && bytes.is_empty() {
                            written_all = true;
                            if to.shutdown().await.is_err() {
                                break End::Client;
                            }
                        } else {
                            pending = bytes;
                        }
                    }
                    Some(Ok(Message::Binary(_))) => break End::Client,
                    Some(Ok(Message::Close(close))) => {
                        break End::Closed(close.map(|close| close.reason).filter(|r| !r.is_empty()));
                    }
                    Some(Ok(Message::Text(_))) => break End::Failed("it sent text, which no TCP is".into()),
                    Some(Err(e)) => break End::Failed(e.to_string()),
                    None => break End::Closed(None),
                },
            }
        }
    };
    drop(tcp);
    close(sink, messages).await;
    if waiting.is_none() {
        return Ok(());
    }
    let before = "before the port sent a byte";
    match end {
        End::Client => Ok(()),
        End::Closed(None) => Err(ForwardError::new(format!(
            "the server closed its WebSocket {before}"
        ))),
        End::Closed(Some(reason)) => Err(ForwardError::new(format!(
            "the server closed its WebSocket {before}: {reason}"
        ))),
        End::Failed(e) => Err(ForwardError::new(format!(
            "its WebSocket failed {before}: {e}"
        ))),
    }
}

/// The longest wait before a WebSocket that failed is opened again.
const MOST_WAIT: Duration = Duration::from_secs(8);

/// Take the port `port` on local of the sandbox `sandbox` over `client`, each connection to it
/// carried to `target`, `host:port`, and each failure on the way said to `failures`: said
/// [open](Phase::Open) to `said` once it is taken, and ended with the error that ends it, `404`
/// for a sandbox or a port that is no one's, or once the sandbox is gone. Once taken, a refusal
/// that can pass, `401`, `429`, a `5xx` or, over TCP, no answer, is taken again after a wait;
/// any other, such as `403`, ends it. Dropped, the port is let go of, and the connections it
/// carries closed.
async fn take_local(
    client: &Client,
    sandbox: &str,
    port: u16,
    target: &str,
    failures: &Arc<Failures>,
    said: &watch::Sender<Phase>,
) -> Result<Infallible, Error> {
    let path = format!("/sandboxes/{}/client-ports/{port}", segment(sandbox));
    let mut carried = JoinSet::new();
    let (mut opened, mut failed) = (false, 0u32);
    loop {
        while carried.try_join_next().is_some() {}
        let waiting = (client.wire())
            .websocket(&path, client.headers(), Some(TCP_SUBPROTOCOL))
            .await
            .map_err(refusal);
        let mut waiting = match waiting {
            Ok(waiting) => waiting,
            Err(refused) => {
                // Taken again only past what can pass: a token renewed, a server that is
                // busy or down. Over stdio, the server's process gone does not come back.
                let passing = match refused.status {
                    None => {
                        refused.source == crate::Source::Transport && client.wire().reconnects()
                    }
                    Some(status) => status == 401 || status == 429 || status >= 500,
                };
                if !opened || !passing {
                    let message = format!("port {port} on local: {}", refused.message);
                    return Err(match (refused.status, refused.source) {
                        (Some(status), _) => Error::Status(status, message, Default::default()),
                        (None, crate::Source::Client) => Error::Client(message),
                        (None, _) => Error::Transport(message),
                    });
                }
                if failed == 0 {
                    failures.fail(ForwardError {
                        message: format!("taking it again: {}", refused.message),
                        ..refused
                    });
                }
                failed += 1;
                let wait = Duration::from_millis(250) * 2u32.pow(failed.min(5));
                tokio::time::sleep(wait.min(MOST_WAIT)).await;
                continue;
            }
        };
        failed = 0;
        if !opened {
            opened = true;
            said.send_replace(Phase::Open(target.to_owned()));
        }
        // Until a connection is said on it, or it ends.
        let connected = matches!(
            waiting.next().await,
            Some(Ok(Message::Binary(bytes))) if bytes.is_empty()
        );
        if connected {
            carried.spawn(reach_target(
                waiting,
                target.to_owned(),
                Arc::clone(failures),
            ));
        }
    }
}

/// Reach `target` for the connection said on `socket`, and carry the one to the other; or, not
/// reached, close `socket`, which refuses it, and say why to `failures`.
async fn reach_target(mut socket: WebSocket, target: String, failures: Arc<Failures>) {
    let reached = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&target)).await;
    let reached = match reached {
        Ok(Ok(reached)) => reached,
        failed => {
            let why = match failed {
                Ok(Err(e)) => e.to_string(),
                _ => "not in time".to_owned(),
            };
            failures.fail(ForwardError::new(format!(
                "{target} was not reached: {why}"
            )));
            let _ = socket.close().await;
            return;
        }
    };
    failures.reached();
    let _ = reached.set_nodelay(true);
    if socket.send(Message::Binary(Bytes::new())).await.is_ok() {
        let _ = carry(reached, socket, None, true).await;
    }
}

/// Close the WebSocket `sink` and `messages` are the halves of once the server has read all that
/// was sent on it: over stdio, a WebSocket is a stream of the HTTP/2 connection, which, dropped
/// before the server has ended its side, is reset, and what it had not yet sent is lost with it.
/// The server's close comes after all it has read, and what comes before it is the server's
/// alone; a server that sends none in [`CLOSE_WAIT`] is not waited for.
async fn close(mut sink: SplitSink<WebSocket, Message>, mut messages: SplitStream<WebSocket>) {
    let closed = async {
        let _ = sink.send(Message::Close(None)).await;
        while let Some(Ok(message)) = messages.next().await {
            if let Message::Close(_) = message {
                break;
            }
        }
    };
    let _ = tokio::time::timeout(CLOSE_WAIT, closed).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::Auth;
    use axum::{
        extract::{
            Path,
            ws::{self, WebSocketUpgrade},
        },
        response::IntoResponse,
    };
    use http::{HeaderMap, StatusCode, header};

    /// A server's ports under the path `base`: its port `open` echoes what it is sent, its port
    /// `deaf` closes its WebSocket at once, `gone` closes it saying why, `late` closes its first
    /// connection at once and echoes every later one, and every other port is refused. Given
    /// `token`, it wants it as a bearer token.
    fn ports(base: &str, token: Option<&'static str>) -> axum::Router {
        let late = Arc::new(AtomicUsize::new(0));
        axum::Router::new().route(
            &format!("{base}/sandboxes/{{sandbox}}/ports/{{port}}"),
            axum::routing::any(
                move |Path((sandbox, _port)): Path<(String, u16)>,
                      headers: HeaderMap,
                      upgrade: WebSocketUpgrade| async move {
                    let first = sandbox == "late" && late.fetch_add(1, SeqCst) == 0;
                    let offered = headers
                        .get(header::SEC_WEBSOCKET_PROTOCOL)
                        .is_some_and(|value| value == HALF_CLOSE);
                    if !["open", "deaf", "gone", "late"].contains(&sandbox.as_str()) || !offered {
                        return (
                            StatusCode::NOT_FOUND,
                            axum::Json(serde_json::json!({
                                "error": {"code": "not_found", "message": "no such port"}
                            })),
                        )
                            .into_response();
                    }
                    if let Some(token) = token
                        && headers.get(header::AUTHORIZATION).map(|v| v.as_bytes())
                            != Some(format!("Bearer {token}").as_bytes())
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if sandbox == "deaf" || first {
                        // Closed at once, as a port nothing listens on is.
                        return upgrade.protocols([HALF_CLOSE]).on_upgrade(
                            |mut socket| async move {
                                let _ = socket.send(ws::Message::Close(None)).await;
                            },
                        );
                    }
                    if sandbox == "gone" {
                        return upgrade.protocols([HALF_CLOSE]).on_upgrade(
                            |mut socket| async move {
                                let frame = ws::CloseFrame {
                                    code: 1011,
                                    reason: "no machine runs to reach port 7000 in".into(),
                                };
                                let _ = socket.send(ws::Message::Close(Some(frame))).await;
                            },
                        );
                    }
                    upgrade
                        .protocols([HALF_CLOSE])
                        .on_upgrade(|mut socket| async move {
                            while let Some(Ok(message)) = socket.recv().await {
                                if let ws::Message::Binary(_) = message
                                    && socket.send(message).await.is_err()
                                {
                                    break;
                                }
                            }
                        })
                },
            ),
        )
    }

    /// [`ports`] under the base path `/virtx/` over HTTP, and its base URL.
    async fn serve(token: Option<&'static str>) -> String {
        let app = ports("/virtx", token);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/virtx/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        base
    }

    #[tokio::test]
    async fn each_connection_is_carried_in_a_websocket_to_the_url_under_the_base() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("open", 7000));
        let forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        assert!(address.ip().is_loopback());

        // Two at once, each its own WebSocket.
        let mut first = TcpStream::connect(address).await.unwrap();
        let mut second = TcpStream::connect(address).await.unwrap();
        for (stream, said) in [(&mut first, b"one"), (&mut second, b"two")] {
            stream.write_all(said).await.unwrap();
            let mut echoed = [0u8; 3];
            stream.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, said);
        }
        assert_eq!(forward.last_error(), None, "each reached the port");

        // Gone with the forward: looked for a minute, ending once it refuses.
        forwarding.abort();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(address).await.is_ok() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(TcpStream::connect(address).await.is_err());
    }

    /// The forwarder's last error, looked for a minute: it is kept once the connection that
    /// failed has closed, not before.
    async fn failed(forward: &PortForwarder) -> ForwardError {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(failed) = forward.last_error() {
                return failed;
            }
            assert!(std::time::Instant::now() < deadline, "no error was kept");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_connection_the_server_refuses_is_closed_and_says_why() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("shut", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        assert_eq!(forward.last_error(), None);
        let mut stream = TcpStream::connect(address).await.unwrap();
        let mut read = Vec::new();
        assert_eq!(stream.read_to_end(&mut read).await.unwrap(), 0);

        let failed = failed(&forward).await;
        assert_eq!(failed.status, Some(404));
        assert_eq!(failed.code.as_deref(), Some("not_found"));
        let named = format!("port 7000, forwarded at {}: ", address);
        assert!(failed.message.starts_with(&named), "{}", failed.message);
        assert!(
            failed.message.contains("no such port"),
            "{}",
            failed.message
        );
    }

    #[tokio::test]
    async fn a_websocket_closed_before_the_port_sent_a_byte_says_so() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("deaf", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        // Sent or not before the server closes it, the line goes nowhere.
        let _ = stream.write_all(b"hello\n").await;
        let mut read = Vec::new();
        let _ = stream.read_to_end(&mut read).await;
        assert!(read.is_empty());

        let failed = failed(&forward).await;
        assert_eq!(failed.status, None);
        assert!(
            failed.message.starts_with("port 7000, forwarded at "),
            "{}",
            failed.message
        );
        assert!(
            failed
                .message
                .ends_with("the server closed its WebSocket before the port sent a byte"),
            "{}",
            failed.message
        );
    }

    #[tokio::test]
    async fn a_websocket_closed_with_a_reason_says_the_servers_reason() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("gone", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        let _ = stream.read_to_end(&mut Vec::new()).await;
        let failed = failed(&forward).await;
        assert!(
            failed.message.ends_with(
                "the server closed its WebSocket before the port sent a byte: no machine runs \
                 to reach port 7000 in"
            ),
            "{}",
            failed.message
        );
    }

    #[tokio::test]
    async fn a_connection_that_reaches_the_port_clears_the_last_error() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("late", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        let _ = stream.read_to_end(&mut Vec::new()).await;
        failed(&forward).await;

        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(b"up").await.unwrap();
        let mut echoed = [0u8; 2];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"up");
        assert_eq!(forward.last_error(), None, "the port was reached");
    }

    #[tokio::test]
    async fn a_silent_half_close_clears_the_last_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/sandboxes/{sandbox}/ports/{port}",
            axum::routing::any(move |upgrade: WebSocketUpgrade| {
                let first = calls.fetch_add(1, SeqCst) == 0;
                async move {
                    upgrade
                        .protocols([HALF_CLOSE])
                        .on_upgrade(move |mut socket| async move {
                            if !first {
                                // A reached port ends its writing with no data.
                                socket
                                    .send(ws::Message::Binary(Bytes::new()))
                                    .await
                                    .unwrap();
                                while let Some(Ok(ws::Message::Binary(bytes))) = socket.recv().await
                                {
                                    if bytes.is_empty() {
                                        break;
                                    }
                                }
                            }
                            let _ = socket.send(ws::Message::Close(None)).await;
                        })
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = Arc::new(Client::connect(&base, Auth::None).unwrap());
        let (forward, forwarding) =
            PortForwarder::open(client, PortForwarderArgs::new("quiet", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address = forward.opened().await.unwrap();
        let mut stream = TcpStream::connect(&address).await.unwrap();
        assert_eq!(stream.read_to_end(&mut Vec::new()).await.unwrap(), 0);
        failed(&forward).await;

        let mut stream = TcpStream::connect(&address).await.unwrap();
        let read =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut Vec::new()))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(read, 0);
        assert_eq!(forward.last_error(), None, "even a silent port was reached");
        stream.shutdown().await.unwrap();
    }

    /// Over stdio, a port without the address a server may answer for it is carried in a
    /// WebSocket, as over HTTP.
    #[tokio::test]
    async fn a_port_over_stdio_is_carried_in_a_websocket() {
        let client = Client::over(http_over_x::Client::embed(ports("", None)));
        let (forward, forwarding) =
            PortForwarder::open(&client, PortForwarderArgs::new("open", 7000));
        let carried = async {
            let address = forward.opened().await.unwrap();
            let mut stream = TcpStream::connect(address).await.unwrap();
            stream.write_all(b"one").await.unwrap();
            let mut echoed = [0u8; 3];
            stream.read_exact(&mut echoed).await.unwrap();
            echoed
        };
        tokio::select! {
            echoed = carried => assert_eq!(&echoed, b"one"),
            () = forwarding => panic!("ended"),
        }
        assert_eq!(forward.last_error(), None);
    }

    /// Over stdio, where a WebSocket is a stream of the one HTTP/2 connection, what a connection
    /// says just before it closes reaches the server whole, connection after connection, on a
    /// runtime with threads, as the library's is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn over_stdio_a_connections_last_bytes_reach_the_server() {
        let (heard, mut hearing) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/sandboxes/{sandbox}/ports/{port}",
            axum::routing::any(move |upgrade: WebSocketUpgrade| {
                let heard = heard.clone();
                async move {
                    // A server that only speaks virtx.tcp ends on Close, not an empty message.
                    let upgrade = upgrade.protocols([TCP_SUBPROTOCOL]);
                    if upgrade.selected_protocol().is_none() {
                        return (
                            StatusCode::BAD_REQUEST,
                            axum::Json(serde_json::json!({
                                "error": {"code": "invalid", "message": "expected virtx.tcp"}
                            })),
                        )
                            .into_response();
                    }
                    upgrade.on_upgrade(move |mut socket| async move {
                        let mut said = Vec::new();
                        while let Some(Ok(ws::Message::Binary(bytes))) = socket.recv().await {
                            assert!(!bytes.is_empty());
                            said.extend_from_slice(&bytes);
                        }
                        let _ = heard.send(said);
                    })
                }
            }),
        );
        let client = Client::over(http_over_x::Client::embed(app));
        let (forward, forwarding) = PortForwarder::open(&client, PortForwarderArgs::new("s", 7000));
        let said = async {
            let address = forward.opened().await.unwrap();
            for _ in 0..200 {
                let mut stream = TcpStream::connect(&address).await.unwrap();
                stream.write_all(b"bye").await.unwrap();
                drop(stream);
                assert_eq!(hearing.recv().await.unwrap(), b"bye");
            }
        };
        tokio::select! {
            () = said => {}
            () = forwarding => panic!("ended"),
        }
    }

    /// Over stdio, a connection that ends has its end at once, even where the server never
    /// answers the forwarder's Close.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn over_stdio_a_connections_end_does_not_wait_for_the_servers_close() {
        let app = axum::Router::new().route(
            "/sandboxes/{sandbox}/ports/{port}",
            axum::routing::any(|upgrade: WebSocketUpgrade| async move {
                upgrade
                    .protocols([HALF_CLOSE])
                    .on_upgrade(move |mut socket| async move {
                        // Answer only after the client's FIN, then leave the Close unanswered.
                        while let Some(Ok(ws::Message::Binary(bytes))) = socket.recv().await {
                            if bytes.is_empty() {
                                let reply = ws::Message::Binary(Bytes::from_static(b"back"));
                                socket.send(reply).await.unwrap();
                                socket
                                    .send(ws::Message::Binary(Bytes::new()))
                                    .await
                                    .unwrap();
                                std::future::pending::<()>().await;
                            }
                        }
                    })
            }),
        );
        let client = Client::over(http_over_x::Client::embed(app));
        let (forward, forwarding) = PortForwarder::open(&client, PortForwarderArgs::new("s", 7000));
        let ended = async {
            let address = forward.opened().await.unwrap();
            let mut stream = TcpStream::connect(&address).await.unwrap();
            stream.write_all(b"bye").await.unwrap();
            stream.shutdown().await.unwrap();
            let mut rest = Vec::new();
            let read =
                tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut rest)).await;
            assert!(matches!(read, Ok(Ok(4))), "{read:?}");
            assert_eq!(rest, b"back");
        };
        tokio::select! {
            () = ended => {}
            () = forwarding => panic!("ended"),
        }
    }

    #[tokio::test]
    async fn a_connection_goes_with_the_auth_current_when_it_is_made() {
        let client = Client::connect(&serve(Some("later")).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("open", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        let mut read = Vec::new();
        assert_eq!(stream.read_to_end(&mut read).await.unwrap(), 0, "refused");
        assert_eq!(failed(&forward).await.status, Some(401));

        client
            .set_auth(Auth::Bearer {
                token: "later".into(),
            })
            .unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(b"now").await.unwrap();
        let mut echoed = [0u8; 3];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"now");
    }

    /// Over stdio, a port asked for at another local address is carried to the server's own.
    #[tokio::test]
    async fn a_port_over_stdio_at_another_address_is_carried_to_the_servers() {
        let served = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", served.local_addr().unwrap());
        let client = Arc::new(Client::over(
            http_over_x::Client::embed(axum::Router::new()),
        ));
        // A free port of the forwarder's own: one found free here and asked for could be taken
        // by another test before the forwarder binds it.
        let args = PortForwarderArgs::new("s", 5173)
            .url(&url)
            .local("127.0.0.1:0");
        let (forward, forwarding) = PortForwarder::open(client, args);
        let _forwarding = tokio::spawn(forwarding);
        let local: SocketAddr = forward.opened().await.unwrap().parse().unwrap();
        assert_eq!(local.ip(), std::net::Ipv4Addr::LOCALHOST);
        assert_ne!(local, served.local_addr().unwrap(), "not the server's own");

        let mut stream = TcpStream::connect(&local).await.unwrap();
        // Looked for a minute: a connection the forwarder failed to carry never reaches it.
        let reaching = tokio::time::timeout(Duration::from_secs(60), served.accept());
        let Ok(reached) = reaching.await else {
            panic!("not reached: {:?}", forward.last_error());
        };
        let (mut reached, _) = reached.unwrap();
        stream.write_all(b"up").await.unwrap();
        let mut said = [0u8; 2];
        reached.read_exact(&mut said).await.unwrap();
        assert_eq!(&said, b"up");
        assert_eq!(forward.last_error(), None);
    }

    #[tokio::test]
    async fn completed_connection_tasks_are_reaped() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("open", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();

        for i in 0..10 {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let msg = format!("msg{i}");
            stream.write_all(msg.as_bytes()).await.unwrap();
            let mut echoed = vec![0u8; msg.len()];
            stream.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, msg.as_bytes());
            drop(stream);
        }

        // Looked for a minute: what is tried is that they go, not how soon.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while forward.tasks() > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(forward.tasks(), 0, "completed tasks were not reaped");
    }

    #[tokio::test]
    async fn refused_connection_tasks_are_reaped() {
        let client = Client::connect(&serve(None).await, Auth::None).unwrap();
        let client = Arc::new(client);
        let (forward, forwarding) =
            PortForwarder::open(Arc::clone(&client), PortForwarderArgs::new("shut", 7000));
        let _forwarding = tokio::spawn(forwarding);
        let address: SocketAddr = forward.opened().await.unwrap().parse().unwrap();

        for _ in 0..5 {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let mut read = Vec::new();
            assert_eq!(stream.read_to_end(&mut read).await.unwrap(), 0);
        }

        // Looked for a minute: what is tried is that they go, not how soon.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while forward.tasks() > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(forward.tasks(), 0, "failed tasks were not reaped");
    }

    /// A port on local, taken over HTTP.
    #[cfg(unix)]
    mod local {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::SeqCst},
        };

        use axum::{
            Router,
            extract::{
                Path,
                ws::{Message as WsMessage, WebSocketUpgrade},
            },
            response::IntoResponse,
            routing::any,
        };
        use tokio::sync::mpsc;

        use super::*;

        /// A server whose sandbox `s` has the port 9222 on local: each WebSocket to it is said one
        /// connection at once, and once that is answered it is sent `hi` and the connection's end,
        /// and what comes back before the target's end, or the WebSocket's, is sent to
        /// `answered`. Every WebSocket opened is counted in `opened`; another port, or another
        /// sandbox, is `404`.
        fn app(opened: Arc<AtomicUsize>, answered: mpsc::UnboundedSender<Vec<u8>>) -> Router {
            Router::new().route(
                "/sandboxes/{id}/client-ports/{port}",
                any(
                    move |Path((id, port)): Path<(String, u16)>, upgrade: WebSocketUpgrade| {
                        let (opened, answered) = (Arc::clone(&opened), answered.clone());
                        async move {
                            if id != "s" || port != 9222 {
                                let body =
                                    r#"{"error": {"code": "not_found", "message": "no such port"}}"#;
                                return (StatusCode::NOT_FOUND, body).into_response();
                            }
                            opened.fetch_add(1, SeqCst);
                            upgrade
                                .protocols(["virtx.tcp"])
                                .on_upgrade(move |mut socket| async move {
                                    let said = WsMessage::Binary(Vec::new().into());
                                    if socket.send(said).await.is_err() {
                                        return;
                                    }
                                    match socket.recv().await {
                                        Some(Ok(WsMessage::Binary(bytes))) if bytes.is_empty() => {}
                                        _ => return,
                                    }
                                    let hi = WsMessage::Binary(b"hi".to_vec().into());
                                    let end = WsMessage::Binary(Vec::new().into());
                                    if socket.send(hi).await.is_err()
                                        || socket.send(end).await.is_err()
                                    {
                                        return;
                                    }
                                    let mut back = Vec::new();
                                    while let Some(Ok(WsMessage::Binary(bytes))) =
                                        socket.recv().await
                                    {
                                        if bytes.is_empty() {
                                            break;
                                        }
                                        back.extend_from_slice(&bytes);
                                    }
                                    let _ = answered.send(back);
                                })
                        }
                    },
                ),
            )
        }

        /// [`app`] over HTTP, and its base URL.
        async fn serve(
            opened: Arc<AtomicUsize>,
            answered: mpsc::UnboundedSender<Vec<u8>>,
        ) -> String {
            let app = app(opened, answered);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            base
        }

        /// Each connection said is carried between its WebSocket and the target, each end with
        /// it, and another WebSocket waits for the next, over HTTP and over stdio alike; the
        /// forwarder answers the target as its local end.
        #[tokio::test]
        async fn each_connection_said_is_carried_to_the_target() {
            for over_stdio in [false, true] {
                let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let at = target.local_addr().unwrap().to_string();
                let (answered, mut answers) = mpsc::unbounded_channel();
                let opened = Arc::new(AtomicUsize::new(0));
                let client = match over_stdio {
                    true => Client::over(http_over_x::Client::embed(app(
                        Arc::clone(&opened),
                        answered,
                    ))),
                    false => {
                        let base = serve(Arc::clone(&opened), answered).await;
                        Client::connect(&base, Auth::None).unwrap()
                    }
                };
                let args = PortForwarderArgs::new("s", 9222)
                    .on(PortSide::Local)
                    .local(&at);
                let (forward, forwarding) = PortForwarder::open(&client, args);
                let carried = async {
                    assert_eq!(forward.opened().await.unwrap(), at);
                    let (mut reached, _) = target.accept().await.unwrap();
                    let mut said = Vec::new();
                    reached.read_to_end(&mut said).await.unwrap();
                    assert_eq!(said, b"hi");
                    reached.write_all(b"back").await.unwrap();
                    drop(reached);
                    answers.recv().await.unwrap()
                };
                tokio::select! {
                    answer = carried => assert_eq!(answer, b"back"),
                    () = forwarding => panic!("ended"),
                }
                assert!(
                    opened.load(SeqCst) >= 2,
                    "no other WebSocket waits for the next"
                );
                assert_eq!(forward.last_error(), None);
            }
        }

        /// Over stdio, where a WebSocket is a stream of the one HTTP/2 connection, a target that
        /// answers and closes at once has its answer and its end carried to the server whole,
        /// connection after connection, on a runtime with threads, as the library's is.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn over_stdio_a_targets_last_answer_reaches_the_server() {
            let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = target.local_addr().unwrap().to_string();
            let (answered, mut answers) = mpsc::unbounded_channel();
            let client = Client::over(http_over_x::Client::embed(app(Arc::default(), answered)));
            let args = PortForwarderArgs::new("s", 9222)
                .on(PortSide::Local)
                .local(&at);
            let (_forward, forwarding) = PortForwarder::open(&client, args);
            let carried = async {
                for _ in 0..200 {
                    let (mut reached, _) = target.accept().await.unwrap();
                    reached.read_to_end(&mut Vec::new()).await.unwrap();
                    reached.write_all(b"back").await.unwrap();
                    drop(reached);
                    assert_eq!(answers.recv().await.unwrap(), b"back");
                }
            };
            tokio::select! {
                () = carried => {}
                () = forwarding => panic!("ended"),
            }
        }

        /// Over stdio, a target whose WebSocket fails has its end at once, even where the server
        /// never answers the forwarder's Close.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn over_stdio_a_targets_end_does_not_wait_for_the_servers_close() {
            let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = target.local_addr().unwrap().to_string();
            let said = Arc::new(AtomicUsize::new(0));
            let app = Router::new().route(
                "/sandboxes/{id}/client-ports/{port}",
                any(move |upgrade: WebSocketUpgrade| {
                    let first = said.fetch_add(1, SeqCst) == 0;
                    async move {
                        upgrade
                            .protocols(["virtx.tcp"])
                            .on_upgrade(move |mut socket| async move {
                                // On the first WebSocket, a connection said and, once answered,
                                // text, which no TCP is; then every WebSocket held and not read.
                                if first {
                                    let said = WsMessage::Binary(Vec::new().into());
                                    let _ = socket.send(said).await;
                                    let _ = socket.recv().await;
                                    let _ = socket.send(WsMessage::Text("no".into())).await;
                                }
                                std::future::pending::<()>().await;
                            })
                    }
                }),
            );
            let client = Client::over(http_over_x::Client::embed(app));
            let args = PortForwarderArgs::new("s", 9222)
                .on(PortSide::Local)
                .local(&at);
            let (_forward, forwarding) = PortForwarder::open(&client, args);
            let ended = async {
                let (mut reached, _) = target.accept().await.unwrap();
                let mut rest = Vec::new();
                let read =
                    tokio::time::timeout(Duration::from_secs(2), reached.read_to_end(&mut rest))
                        .await;
                assert!(matches!(read, Ok(Ok(0))), "{read:?}");
            };
            tokio::select! {
                () = ended => {}
                () = forwarding => panic!("ended"),
            }
        }

        /// Over stdio, a port taken ends once the server is gone, which does not come back,
        /// rather than taking it again.
        #[tokio::test]
        async fn over_stdio_a_port_taken_ends_once_the_server_is_gone() {
            let (answered, _answers) = mpsc::unbounded_channel();
            // The server and the client's end of its pipe on a runtime of their own, which shut
            // down is the server's process gone.
            let server = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let client = {
                let _entered = server.enter();
                Client::over(http_over_x::Client::embed(app(Arc::default(), answered)))
            };
            let args = PortForwarderArgs::new("s", 9222)
                .on(PortSide::Local)
                .local("127.0.0.1:9");
            let (forward, forwarding) = PortForwarder::open(&client, args);
            tokio::pin!(forwarding);
            tokio::select! {
                opened = forward.opened() => opened.unwrap(),
                () = &mut forwarding => panic!("ended"),
            };
            server.shutdown_background();
            tokio::time::timeout(Duration::from_secs(60), forwarding)
                .await
                .expect("taken again");
            assert_eq!(
                forward.closed().await.source_kind(),
                crate::Source::Transport
            );
        }

        /// A connection whose target is not reached has its WebSocket closed, which refuses it,
        /// and is the forwarder's last error.
        #[tokio::test]
        async fn a_connection_whose_target_is_not_reached_is_refused_and_says_why() {
            let unreached = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let at = unreached.local_addr().unwrap().to_string();
            drop(unreached);
            let (answered, mut answers) = mpsc::unbounded_channel();
            let base = serve(Arc::default(), answered).await;
            let client = Client::connect(&base, Auth::None).unwrap();
            let args = PortForwarderArgs::new("s", 9222)
                .on(PortSide::Local)
                .local(&at);
            let (forward, forwarding) = PortForwarder::open(&client, args);
            let failed = async {
                // Looked for a minute.
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                loop {
                    if let Some(failed) = forward.last_error() {
                        return failed;
                    }
                    assert!(std::time::Instant::now() < deadline, "no error was kept");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            let failed = tokio::select! {
                failed = failed => failed,
                () = forwarding => panic!("ended"),
            };
            let named = format!("port 9222 on local: {at} was not reached: ");
            assert!(failed.message.starts_with(&named), "{}", failed.message);
            assert!(
                answers.try_recv().is_err(),
                "a connection not reached was answered"
            );
        }

        /// A port that is no one's is why it does not open, and what ended it.
        #[tokio::test]
        async fn a_port_the_server_has_not_is_refused() {
            let (answered, _answers) = mpsc::unbounded_channel();
            let base = serve(Arc::default(), answered).await;
            let client = Client::connect(&base, Auth::None).unwrap();
            let args = PortForwarderArgs::new("s", 5037).on(PortSide::Local);
            let (forward, forwarding) = PortForwarder::open(&client, args);
            forwarding.await;
            assert_eq!(forward.opened().await.unwrap_err().status(), Some(404));
            assert_eq!(forward.closed().await.status(), Some(404));
        }

        /// Refused once it was taken, with what will not pass, such as a member removed, it ends
        /// with that refusal rather than taking it again.
        #[tokio::test]
        async fn a_refusal_after_it_was_taken_ends_it() {
            let taken = Arc::new(AtomicUsize::new(0));
            let counted = Arc::clone(&taken);
            let app = Router::new().route(
                "/sandboxes/{id}/client-ports/{port}",
                any(move |upgrade: WebSocketUpgrade| {
                    let taken = Arc::clone(&counted);
                    async move {
                        if taken.fetch_add(1, SeqCst) > 0 {
                            let body =
                                r#"{"error": {"code": "forbidden", "message": "not a member"}}"#;
                            return (StatusCode::FORBIDDEN, body).into_response();
                        }
                        // Taken, then closed with no connection said.
                        upgrade
                            .protocols(["virtx.tcp"])
                            .on_upgrade(|socket| async move { drop(socket) })
                    }
                }),
            );
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}/", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            let client = Client::connect(&base, Auth::None).unwrap();
            let args = PortForwarderArgs::new("s", 9222)
                .on(PortSide::Local)
                .local("127.0.0.1:9");
            let (forward, forwarding) = PortForwarder::open(&client, args);
            tokio::time::timeout(Duration::from_secs(60), forwarding)
                .await
                .expect("taken again");
            assert_eq!(taken.load(SeqCst), 2, "refused only once it was taken");
            assert_eq!(forward.closed().await.status(), Some(403));
        }
    }
}

#[cfg(feature = "ffi")]
mod ffi {
    //! [`PortForwarder`] behind the C ABI: opened over a client, forwarding on its runtime, and
    //! freed.

    use std::{ffi::c_int, ptr, sync::Mutex};

    use serde::Serialize;
    use tokio::{
        runtime::Handle,
        task::{AbortHandle, JoinSet},
    };

    use super::{PortForwarder, PortForwarderArgs};
    use crate::{
        client::ffi::VirtxClient,
        ffi::{VIRTX_ERROR, VIRTX_OK, VirtxBytes, VirtxFuture, failure, json, start, write},
    };

    /// Where a forwarder is, as `host:port`.
    #[derive(Serialize)]
    struct Opened {
        local: String,
    }

    /// A `PortForwarder`, as C holds it: forwarding until it is freed, and the runtime its
    /// requests run on.
    pub struct VirtxPortForwarder {
        forwarder: PortForwarder,
        forwarding: AbortHandle,
        runtime: Handle,
        requests: Mutex<JoinSet<()>>,
    }

    impl Drop for VirtxPortForwarder {
        fn drop(&mut self) {
            self.forwarding.abort();
        }
    }

    /// Forward a port of a sandbox's, on either side of it, given
    /// `{"sandbox": "...", "port": n, "on"?: "sandbox" | "local", "url"?: "...",
    /// "local"?: "host:port"}`: write the forwarder to `forwarder`, and hand C the future that
    /// answers once it is open, as `{"local": "host:port"}`, or why it did not open.
    ///
    /// A port in the sandbox is reached at `local`, a free port on `127.0.0.1` without it; at its
    /// `url`, where the server answered one, without it. A port on local, one the sandbox was made with `"on": "local"`, is
    /// reached by its processes at `10.0.2.2:{port}`, each connection carried to `local` on this
    /// machine, `127.0.0.1:{port}` without it, and refused when that is not reached; its opening
    /// is refused `404` for a port the sandbox was not made with. What fails on the way is
    /// handed to the function `virtx_set_warn` set, as well as kept for
    /// `virtx_port_forwarder_last_error`.
    ///
    /// It runs on `client`'s runtime, so the client's last release stops it, and is freed with
    /// `virtx_port_forwarder_free`; arguments that are not these write null to `forwarder`.
    ///
    /// # Safety
    ///
    /// `client` is one `virtx_client_spawn` or `virtx_client_connect` wrote, still held, and
    /// `args` as in `virtx_client_build_image`. `forwarder` is writable.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn virtx_port_forwarder_open(
        client: *mut VirtxClient,
        args: *const u8,
        args_len: usize,
        forwarder: *mut *mut VirtxPortForwarder,
    ) -> *mut VirtxFuture {
        let held = unsafe { &(*client).0 };
        let args = match unsafe { json::<PortForwarderArgs>(args, args_len) } {
            Ok(args) => args,
            Err(e) => {
                unsafe { *forwarder = ptr::null_mut() };
                return held.future(|_| async move { Err::<(), _>(e) });
            }
        };
        let mut opened = None;
        let forwarding = held.spawn(|client| {
            let (made, forwarding) = PortForwarder::open(client, args);
            opened = Some(made);
            forwarding
        });
        let opened = opened.expect("made as it was spawned");
        let opening = opened.opened();
        let made = VirtxPortForwarder {
            forwarder: opened,
            forwarding,
            runtime: held.handle(),
            requests: Mutex::default(),
        };
        unsafe { *forwarder = Box::into_raw(Box::new(made)) };
        held.future(|_| async move { opening.await.map(|local| Opened { local }) })
    }

    /// Hand C the future that answers once `forwarder` has ended, with what ended it as an
    /// error: for a port on local, `404` once its sandbox is gone. A port in the sandbox is
    /// forwarded until it is freed, which answers the future as the call ended.
    ///
    /// # Safety
    ///
    /// `forwarder` is one `virtx_port_forwarder_open` wrote, not yet freed.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn virtx_port_forwarder_closed(
        forwarder: *const VirtxPortForwarder,
    ) -> *mut VirtxFuture {
        let held = unsafe { &*forwarder };
        let closed = held.forwarder.closed();
        start(&held.runtime, &held.requests, async move {
            failure(closed.await)
        })
    }

    /// Why the last connection through `forwarder` that failed did, since one last reached the
    /// port: its WebSocket refused, or closed before the port sent a byte, with the server's
    /// reason if it gave one, or its target not reached. `VIRTX_OK` with `null` written to `out`
    /// while none has, or `VIRTX_ERROR` with the failure written as a call's error is, its
    /// message naming the port: `{"message", "status"?, "code"?}`, `status` and `code` the
    /// server's refusal of the WebSocket. Each such failure is also handed to the function
    /// `virtx_set_warn` set.
    ///
    /// # Safety
    ///
    /// `forwarder` is one `virtx_port_forwarder_open` wrote, not yet freed. `out` is writable.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn virtx_port_forwarder_last_error(
        forwarder: *const VirtxPortForwarder,
        out: *mut VirtxBytes,
    ) -> c_int {
        let (status, bytes) = match unsafe { &(*forwarder).forwarder }.last_error() {
            None => (VIRTX_OK, b"null".to_vec()),
            Some(failed) => (
                VIRTX_ERROR,
                serde_json::to_vec(&failed).expect("a failure encodes"),
            ),
        };
        unsafe { write(out, bytes) };
        status
    }

    /// Stop `forwarder` and free it, answering its futures not yet answered as ended. Null does
    /// nothing.
    ///
    /// # Safety
    ///
    /// `forwarder` is null, or one `virtx_port_forwarder_open` wrote, not used again.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn virtx_port_forwarder_free(forwarder: *mut VirtxPortForwarder) {
        if !forwarder.is_null() {
            drop(unsafe { Box::from_raw(forwarder) });
        }
    }

    #[cfg(test)]
    mod tests {
        use std::ptr;

        use super::*;
        use crate::{
            client::ffi::{virtx_client_connect, virtx_client_release},
            ffi::virtx_bytes_free,
        };

        /// What the library warned of, through the hook this module's test sets.
        static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

        #[test]
        fn a_forwarder_answers_its_loopback_address_until_it_is_freed() {
            let mut client = ptr::null_mut();
            let mut out = VirtxBytes {
                data: ptr::null_mut(),
                len: 0,
            };
            // Nothing listens there: each connection to the forwarder is closed.
            let url = c"http://127.0.0.1:9/";
            let status = unsafe {
                virtx_client_connect(url.as_ptr(), std::ptr::null(), 0, &mut client, &mut out)
            };
            assert_eq!(status, crate::ffi::VIRTX_OK);

            unsafe extern "C" fn warned(message: *const std::ffi::c_char) {
                let message = unsafe { std::ffi::CStr::from_ptr(message) };
                WARNED
                    .lock()
                    .unwrap()
                    .push(message.to_string_lossy().into_owned());
            }
            crate::warning::ffi::virtx_set_warn(Some(warned));

            let args = br#"{"sandbox": "abc", "port": 7009}"#;
            let mut forwarder = ptr::null_mut();
            let opening = unsafe {
                virtx_port_forwarder_open(client, args.as_ptr(), args.len(), &mut forwarder)
            };
            assert_eq!(
                unsafe { crate::ffi::virtx_future_wait(opening, &mut out) },
                crate::ffi::VIRTX_OK
            );
            unsafe { crate::ffi::virtx_future_free(opening) };
            let written = unsafe { std::slice::from_raw_parts(out.data, out.len) };
            let opened: serde_json::Value = serde_json::from_slice(written).unwrap();
            let address: std::net::SocketAddr = opened["local"].as_str().unwrap().parse().unwrap();
            assert!(address.ip().is_loopback());
            unsafe { virtx_bytes_free(out) };

            let mut stream = std::net::TcpStream::connect(address).unwrap();
            let mut read = Vec::new();
            assert_eq!(
                std::io::Read::read_to_end(&mut stream, &mut read).unwrap(),
                0
            );

            // Why, kept and warned of, each naming the port: looked for a minute.
            let named = format!("port 7009, forwarded at {address}: the server was not reached");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let failed = loop {
                let mut out = VirtxBytes {
                    data: ptr::null_mut(),
                    len: 0,
                };
                let status = unsafe { virtx_port_forwarder_last_error(forwarder, &mut out) };
                let written = unsafe { std::slice::from_raw_parts(out.data, out.len) };
                let failed: serde_json::Value = serde_json::from_slice(written).unwrap();
                unsafe { virtx_bytes_free(out) };
                if status == VIRTX_ERROR {
                    break failed;
                }
                assert_eq!((status, &failed), (VIRTX_OK, &serde_json::Value::Null));
                assert!(std::time::Instant::now() < deadline, "no error was kept");
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            let message = failed["message"].as_str().unwrap();
            assert!(message.starts_with(&named), "{message}");
            assert_eq!(failed.get("status"), None);
            let warned = || WARNED.lock().unwrap().iter().any(|m| m == message);
            while !warned() {
                assert!(std::time::Instant::now() < deadline, "no warning was given");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            unsafe { virtx_port_forwarder_free(forwarder) };
            unsafe { virtx_client_release(client) };
            // A process another test spawns meanwhile holds the port's descriptor until it
            // execs, and the port answers until then.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::net::TcpStream::connect(address).is_ok() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the port still answers after the forwarder is freed"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}
