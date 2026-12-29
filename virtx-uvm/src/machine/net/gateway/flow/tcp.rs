//! A TCP connection between the guest and this host: a smoltcp socket on the guest's side, a
//! host socket on the other, and the bytes moved between their buffers where they lie.
//!
//! The guest's SYN is answered only once the host socket's connect is: its SYN-ACK is held
//! until then, and a connect that fails resets it, so the guest's `connect` ends as one from
//! this host would. A connection whose route has a greeting -- one to a client's port, through
//! its relay -- is held past that too: until the greeting is written and the relay has answered
//! it [accepted](crate::machine::CLIENT_ACCEPTED), and reset by any other answer.
//!
//! The guest's half-close is passed on as a shutdown of the host socket's writing, and the
//! host's as a FIN to the guest, so each direction ends when its own sender says so. A failure
//! on the host's side resets the guest's.

use std::io::{self, Read as _, Write as _};
use std::net::{Shutdown, SocketAddr};

use smoltcp::iface::{Context, SocketHandle, SocketSet};
use smoltcp::socket::tcp::{Socket as SmolSocket, SocketBuffer, State};
use smoltcp::wire::{IpAddress, IpListenEndpoint};
use socket2::{Domain, Protocol, Socket, Type};

use super::super::egress::Route;
use super::flow::Interest;
use crate::machine::CLIENT_ACCEPTED;

/// Each direction's buffer in smoltcp: room for a few of the link's segments in flight.
const BUFFER: usize = 256 << 10;

pub(super) struct TcpFlow {
    /// The guest's side, in smoltcp's sockets.
    handle: SocketHandle,
    host: Socket,
    /// How far the connection is from carrying the guest's bytes, its SYN-ACK held until then.
    opening: Opening,
    /// What is written to the host socket first, as the route says.
    greeting: Vec<u8>,
    /// The host has written all it will, and the guest has been sent its FIN.
    host_done: bool,
    /// The guest has written all it will, and the host socket's writing is shut.
    guest_done: bool,
}

/// Where an opening connection is, each step waited on in turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Opening {
    /// A published port accepted on the host, waiting for the guest to accept it.
    Published,
    /// The host socket's connect, not yet answered.
    Connecting,
    /// Connected, and this much of the greeting written.
    Greeting(usize),
    /// The greeting written, and the relay's answer not yet read.
    Verdict,
    /// Open: the guest's SYN answered, or the connection failed.
    Open,
}

impl TcpFlow {
    /// A connection the guest is opening with a SYN to `to`: a socket listening there for
    /// smoltcp to take the SYN with, and a host socket connecting to where `route` says.
    pub(super) fn open(
        sockets: &mut SocketSet<'static>,
        to: SocketAddr,
        route: Route,
    ) -> io::Result<TcpFlow> {
        let at = route.at;
        let host = Socket::new(Domain::for_address(at), Type::STREAM, Some(Protocol::TCP))?;
        host.set_nonblocking(true)?;
        host.set_tcp_nodelay(true)?;
        match host.connect(&at.into()) {
            Ok(()) => {}
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        let mut socket = smol_socket();
        socket
            .listen(IpListenEndpoint {
                addr: Some(to.ip().into()),
                port: to.port(),
            })
            .map_err(io::Error::other)?;
        socket.pause_synack(true);
        Ok(TcpFlow {
            handle: sockets.add(socket),
            host,
            opening: Opening::Connecting,
            greeting: route.greeting,
            host_done: false,
            guest_done: false,
        })
    }

    /// A connection a client of a published port opened, `host`: carried to `to` in the guest,
    /// from `from`.
    pub(super) fn accept(
        sockets: &mut SocketSet<'static>,
        cx: &mut Context,
        host: Socket,
        to: SocketAddr,
        from: SocketAddr,
    ) -> io::Result<TcpFlow> {
        host.set_nonblocking(true)?;
        host.set_tcp_nodelay(true)?;
        let mut socket = smol_socket();
        socket
            .connect(
                cx,
                (IpAddress::from(to.ip()), to.port()),
                (IpAddress::from(from.ip()), from.port()),
            )
            .map_err(io::Error::other)?;
        Ok(TcpFlow {
            handle: sockets.add(socket),
            host,
            opening: Opening::Published,
            greeting: Vec::new(),
            host_done: false,
            guest_done: false,
        })
    }

    pub(super) fn host(&self) -> &Socket {
        &self.host
    }

    /// Move what each side has to the other. `ready` is whether the host socket was reported
    /// since the last turn.
    pub(super) fn pump(&mut self, sockets: &mut SocketSet, ready: bool) -> Interest {
        let socket = sockets.get_mut::<SmolSocket>(self.handle);
        if let Some(waiting) = self.opened(socket, ready) {
            return waiting;
        }

        let mut write = false;
        while socket.can_recv() {
            match socket.recv(|buf| match (&self.host).write(buf) {
                Ok(n) => (n, Ok(())),
                Err(e) => (0, Err(e)),
            }) {
                Ok(Ok(())) => {}
                Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                    write = true;
                    break;
                }
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => return self.fail(socket),
            }
        }
        if !self.guest_done
            && !socket.can_recv()
            && matches!(
                socket.state(),
                State::CloseWait | State::LastAck | State::Closing | State::TimeWait
            )
        {
            self.guest_done = true;
            let _ = self.host.shutdown(Shutdown::Write);
        }

        while !self.host_done && socket.can_send() {
            match socket.send(|buf| match (&self.host).read(buf) {
                Ok(n) => (n, Ok(n)),
                Err(e) => (0, Err(e)),
            }) {
                Ok(Ok(0)) => {
                    self.host_done = true;
                    socket.close();
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) if e.kind() == io::ErrorKind::WouldBlock => break,
                Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => return self.fail(socket),
            }
        }
        Interest {
            read: !self.host_done && socket.can_send(),
            write,
        }
    }

    /// Take the connection as far towards open as it goes now: what the host socket is then
    /// waited on for, or `None` once it is open and the guest's SYN answered. While it connects
    /// it is waited on for writing alone, so it is reported once its connect is answered: what
    /// tells that on every host, where Windows' `getpeername` answers before the connect does.
    fn opened(&mut self, socket: &mut SmolSocket, mut ready: bool) -> Option<Interest> {
        const WRITE: Interest = Interest {
            read: false,
            write: true,
        };
        const READ: Interest = Interest {
            read: true,
            write: false,
        };
        loop {
            match self.opening {
                Opening::Published => match socket.state() {
                    State::SynSent | State::SynReceived | State::Closed if !socket.can_recv() => {
                        return Some(Interest::default());
                    }
                    _ => self.opening = Opening::Open,
                },
                Opening::Connecting if !ready => return Some(WRITE),
                Opening::Connecting => match self.host.take_error() {
                    Ok(None) => self.opening = Opening::Greeting(0),
                    Ok(Some(_)) | Err(_) => return Some(self.fail(socket)),
                },
                Opening::Greeting(sent) if sent == self.greeting.len() => {
                    self.opening = match self.greeting.is_empty() {
                        true => Opening::Open,
                        false => Opening::Verdict,
                    };
                }
                Opening::Greeting(sent) => match (&self.host).write(&self.greeting[sent..]) {
                    Ok(n) => self.opening = Opening::Greeting(sent + n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Some(WRITE),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return Some(self.fail(socket)),
                },
                Opening::Verdict => {
                    let mut verdict = [0u8];
                    match (&self.host).read(&mut verdict) {
                        Ok(1) if verdict[0] == CLIENT_ACCEPTED => self.opening = Opening::Open,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Some(READ),
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        _ => return Some(self.fail(socket)),
                    }
                }
                Opening::Open => {
                    socket.pause_synack(false);
                    return None;
                }
            }
            ready = false;
        }
    }

    /// Whether the connection is over on the guest's side, its last segment sent: closed and
    /// its RST out, waiting out its close, or still listening for a SYN it did not take. Not
    /// while what the guest sent is still to reach the host, which smoltcp keeps past its close
    /// -- unless the host's side failed.
    pub(super) fn over(&self, sockets: &SocketSet) -> bool {
        let socket = sockets.get::<SmolSocket>(self.handle);
        if socket.can_recv() && !self.guest_done {
            return false;
        }
        match socket.state() {
            State::Closed => socket.remote_endpoint().is_none(),
            State::TimeWait | State::Listen => true,
            _ => false,
        }
    }

    pub(super) fn close(self, sockets: &mut SocketSet) {
        // A guest that refused the connection sent a reset. A FIN would tell the
        // forwarder the port was reached and is still reading.
        if self.opening == Opening::Published {
            let _ = self.host.set_linger(Some(std::time::Duration::ZERO));
        }
        sockets.remove(self.handle);
    }

    /// Reset the guest's side, whose RST goes out at the stack's next turn.
    fn fail(&mut self, socket: &mut SmolSocket) -> Interest {
        socket.abort();
        self.opening = Opening::Open;
        self.host_done = true;
        self.guest_done = true;
        Interest::default()
    }
}

fn smol_socket() -> SmolSocket<'static> {
    let mut socket = SmolSocket::new(
        SocketBuffer::new(vec![0; BUFFER]),
        SocketBuffer::new(vec![0; BUFFER]),
    );
    // What the host gives is sent as it comes, and acknowledged as it does: the link has no
    // cost per segment worth waiting to save.
    socket.set_nagle_enabled(false);
    socket.set_ack_delay(None);
    socket
}
