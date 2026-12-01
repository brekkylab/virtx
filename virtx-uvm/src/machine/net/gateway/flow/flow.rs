use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use polling::{Event, Poller};
use slab::Slab;
use smoltcp::iface::{Context, SocketSet};
use smoltcp::wire::IpProtocol;
use socket2::Socket;

use super::super::LAN;
use super::super::egress::Route;
use super::super::link::Link;
use super::tcp::TcpFlow;
use super::udp::{self, UdpFlow};

/// A flow's two ends: the guest's, and the one it sent to.
pub(in crate::machine::net::gateway) type EndpointPair = (SocketAddr, SocketAddr);

/// The first port the gateway's end of a connection to a published port takes.
const EPHEMERAL: u16 = 49152;

/// The most flows a machine holds at once: each holds a host socket, and a TCP connection
/// half a megabyte of smoltcp's buffers.
const MOST: usize = 1024;

enum Flow {
    Tcp(TcpFlow),
    Udp(UdpFlow),
}

/// What a flow's host socket is waited on for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Interest {
    pub(super) read: bool,
    pub(super) write: bool,
}

impl Flow {
    /// What it carries, which with its ends is what tells it from another: TCP and UDP each
    /// have ports of their own.
    fn protocol(&self) -> IpProtocol {
        match self {
            Flow::Tcp(_) => IpProtocol::Tcp,
            Flow::Udp(_) => IpProtocol::Udp,
        }
    }

    fn host(&self) -> &Socket {
        match self {
            Flow::Tcp(tcp) => tcp.host(),
            Flow::Udp(udp) => udp.host(),
        }
    }

    /// `ready` is whether its host socket was reported since the last turn.
    fn pump(&mut self, sockets: &mut SocketSet, link: &mut Link, ready: bool) -> Interest {
        match self {
            Flow::Tcp(tcp) => tcp.pump(sockets, ready),
            Flow::Udp(udp) => udp.pump(link, ready),
        }
    }

    fn over(&self, sockets: &SocketSet) -> bool {
        match self {
            Flow::Tcp(tcp) => tcp.over(sockets),
            Flow::Udp(udp) => udp.over(),
        }
    }

    fn close(self, sockets: &mut SocketSet) {
        if let Flow::Tcp(tcp) = self {
            tcp.close(sockets);
        }
    }
}

struct Entry {
    flow: Flow,
    ends: (IpProtocol, EndpointPair),
    /// What the poller has been asked to report, and not yet reported.
    armed: Interest,
    ready: bool,
}

pub(in crate::machine::net::gateway) struct Flows {
    entries: Slab<Entry>,
    by_ends: HashMap<(IpProtocol, EndpointPair), usize>,
    /// The ends of each UDP flow a datagram was refused for, with when the last one was: each
    /// later one is dropped unasked until none has come for as long as a flow lasts idle.
    refused: HashMap<EndpointPair, std::time::Instant>,
    /// The port the gateway's end of the next connection to a published port tries.
    next_port: u16,
    /// Past which no flow is opened: a SYN is reset, a datagram dropped, and a connection to a
    /// published port closed.
    most: usize,
}

impl Default for Flows {
    fn default() -> Flows {
        Flows {
            entries: Slab::new(),
            by_ends: HashMap::new(),
            refused: HashMap::new(),
            next_port: EPHEMERAL,
            most: MOST,
        }
    }
}

impl Flows {
    /// How long the stack may wait before its next turn: as long as a UDP flow may be idle,
    /// while there are flows to put away when they are.
    pub(in crate::machine::net::gateway) fn timeout(&self) -> Option<Duration> {
        (!self.entries.is_empty()).then_some(udp::IDLE)
    }

    /// The guest's SYN between `ends`: a connection opened to where `route` says, unless one is
    /// open between them already. With none, smoltcp finds no socket for the SYN, and resets it.
    pub(in crate::machine::net::gateway) fn syn(
        &mut self,
        poller: &Poller,
        sockets: &mut SocketSet<'static>,
        ends: EndpointPair,
        route: impl FnOnce() -> Option<Route>,
    ) {
        if self.by_ends.contains_key(&(IpProtocol::Tcp, ends)) || self.entries.len() >= self.most {
            return;
        }
        if let Some(route) = route()
            && let Ok(tcp) = TcpFlow::open(sockets, ends.1, route)
            && let Err(flow) = self.insert(poller, ends, Flow::Tcp(tcp))
        {
            flow.close(sockets);
        }
    }

    /// A datagram the guest sent between `ends`, sent on the flow between them -- opened to
    /// where `route` says if there is none. One with nowhere to go is dropped, and so is each
    /// later one between the same ends, `route` not asked again, until none has come for
    /// [`udp::IDLE`].
    pub(in crate::machine::net::gateway) fn udp(
        &mut self,
        poller: &Poller,
        ends: EndpointPair,
        payload: &[u8],
        route: impl FnOnce() -> Option<SocketAddr>,
    ) {
        let key = match self.by_ends.get(&(IpProtocol::Udp, ends)) {
            Some(&key) => key,
            None if self.entries.len() >= self.most => return,
            None => {
                let now = std::time::Instant::now();
                if let Some(last) = self.refused.get_mut(&ends)
                    && now.duration_since(*last) < udp::IDLE
                {
                    *last = now;
                    return;
                }
                let Some(at) = route() else {
                    if self.refused.len() >= self.most {
                        self.refused
                            .retain(|_, last| now.duration_since(*last) < udp::IDLE);
                    }
                    if self.refused.len() < self.most {
                        self.refused.insert(ends, now);
                    }
                    return;
                };
                self.refused.remove(&ends);
                let Ok(udp) = UdpFlow::open(ends, at) else {
                    return;
                };
                let Ok(key) = self.insert(poller, ends, Flow::Udp(udp)) else {
                    return;
                };
                key
            }
        };
        if let Some(Flow::Udp(udp)) = self.entries.get_mut(key).map(|entry| &mut entry.flow) {
            udp.send(payload);
        }
    }

    /// A connection a client of a published port opened, `host`, carried to `guest` from a port
    /// of the gateway's that no other connection to `guest` holds.
    pub(in crate::machine::net::gateway) fn accept(
        &mut self,
        poller: &Poller,
        sockets: &mut SocketSet<'static>,
        cx: &mut Context,
        host: Socket,
        guest: SocketAddr,
    ) {
        if self.entries.len() >= self.most {
            return;
        }
        let gateway = loop {
            let gateway = SocketAddr::from((LAN.gateway, self.next_port));
            self.next_port = self.next_port.checked_add(1).unwrap_or(EPHEMERAL);
            if !self
                .by_ends
                .contains_key(&(IpProtocol::Tcp, (guest, gateway)))
            {
                break gateway;
            }
        };
        if let Ok(tcp) = TcpFlow::accept(sockets, cx, host, guest, gateway)
            && let Err(flow) = self.insert(poller, (guest, gateway), Flow::Tcp(tcp))
        {
            flow.close(sockets);
        }
    }

    /// Keep `flow` between `ends`, its host socket waited on by `poller` under the key this
    /// answers; or give it back, for a poller that will not take it.
    fn insert(&mut self, poller: &Poller, ends: EndpointPair, flow: Flow) -> Result<usize, Flow> {
        let key = self.entries.vacant_key();
        let ends = (flow.protocol(), ends);
        // SAFETY: deleted from the poller in `reap` before the flow, and its socket, drops --
        // or the poller goes first, with the stack.
        if unsafe { poller.add(flow.host(), Event::none(key)) }.is_err() {
            return Err(flow);
        }
        self.entries.insert(Entry {
            flow,
            ends,
            armed: Interest::default(),
            ready: false,
        });
        self.by_ends.insert(ends, key);
        Ok(key)
    }

    /// The poller reported the host socket under `key`, which it then waits on for nothing.
    pub(in crate::machine::net::gateway) fn ready(&mut self, key: usize) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.armed = Interest::default();
            entry.ready = true;
        }
    }

    /// Pump every flow, and ask the poller for what each now waits on.
    pub(in crate::machine::net::gateway) fn pump(
        &mut self,
        poller: &Poller,
        sockets: &mut SocketSet<'static>,
        link: &mut Link,
    ) {
        for (key, entry) in self.entries.iter_mut() {
            let interest = entry.flow.pump(sockets, link, entry.ready);
            entry.ready = false;
            if interest != entry.armed {
                let event = Event::new(key, interest.read, interest.write);
                if poller.modify(entry.flow.host(), event).is_ok() {
                    entry.armed = interest;
                }
            }
        }
    }

    /// Put away every flow that is over.
    pub(in crate::machine::net::gateway) fn reap(
        &mut self,
        poller: &Poller,
        sockets: &mut SocketSet<'static>,
    ) {
        let over: Vec<usize> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.flow.over(sockets))
            .map(|(key, _)| key)
            .collect();
        for key in over {
            let entry = self.entries.remove(key);
            let _ = poller.delete(entry.flow.host());
            self.by_ends.remove(&entry.ends);
            entry.flow.close(sockets);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener, UdpSocket};

    use super::*;

    /// Past its most flows, no other is opened, a TCP connection's or a UDP flow's.
    #[test]
    fn past_its_most_flows_no_other_is_opened() {
        let mut flows = Flows {
            most: 2,
            ..Flows::default()
        };
        let mut sockets = SocketSet::new(Vec::new());
        // Declared after the flows, so it is dropped first.
        let poller = Poller::new().unwrap();
        let host = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let to = SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 53));
        let from = |port| SocketAddr::from((LAN.guest, port));

        for port in [40000, 40001, 40002] {
            flows.udp(&poller, (from(port), to), b"ping", || {
                host.local_addr().ok()
            });
        }
        assert_eq!(flows.entries.len(), 2);
        flows.syn(&poller, &mut sockets, (from(40003), to), || {
            Some(Route {
                at: listener.local_addr().unwrap(),
                greeting: Vec::new(),
            })
        });
        assert_eq!(flows.entries.len(), 2);
    }

    /// A datagram refused is the flow refused: each later one between the same ends is dropped
    /// unasked until none has come for as long as a flow lasts idle, and other ends are asked.
    #[test]
    fn a_refused_datagram_s_flow_is_not_asked_again_while_it_would_last() {
        let mut flows = Flows::default();
        let poller = Poller::new().unwrap();
        let to = SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 53));
        let ends = (SocketAddr::from((LAN.guest, 40000)), to);
        let asked = std::cell::Cell::new(0);
        let refuse = || {
            asked.set(asked.get() + 1);
            None
        };

        for _ in 0..3 {
            flows.udp(&poller, ends, b"ping", refuse);
        }
        assert_eq!(asked.get(), 1, "asked once for the flow");
        flows.udp(
            &poller,
            (SocketAddr::from((LAN.guest, 40001)), to),
            b"ping",
            refuse,
        );
        assert_eq!(asked.get(), 2, "other ends asked of their own");

        // Idle past a flow's life, it is asked again.
        *flows.refused.get_mut(&ends).unwrap() -= udp::IDLE;
        flows.udp(&poller, ends, b"ping", refuse);
        assert_eq!(asked.get(), 3);
        assert!(flows.entries.is_empty());
    }
}
