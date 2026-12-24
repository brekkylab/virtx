//! The sandbox's egress policy, enforced at the gateway: which names its resolver answers, and
//! which addresses its egress lets a flow reach.
//!
//! A policy is default-deny. A name resolves only where an allowed [`Host`](EgressTarget::Host)
//! or [`Domain`](EgressTarget::Domain) covers it; the addresses an allowed name resolves to are
//! pinned, so a flow to one of them goes even though no address rule names it. A flow to a bare
//! address goes only where an allowed [`Ip`](EgressTarget::Ip) or [`Cidr`](EgressTarget::Cidr)
//! covers it, or it was pinned. A denied rule wins over an allow it also matches, and over a pin.
//!
//! Names are read from the queries the guest sends the nameserver over UDP alone: under a policy,
//! its TCP is refused ([`Egress::route`](super::egress::Egress::route)), so no lookup goes past
//! it.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use virtx_core::{EgressEffect, EgressPolicy, EgressTarget};

/// How long an address an allowed name resolved to stays reachable at least, past the answer
/// that gave it, or for its record's TTL where that is longer: a guest that keeps the answer as
/// long as it says still reaches it.
const PIN: Duration = Duration::from_secs(3600);

/// How many pins are kept before those lapsed are let go of.
const PINS_HELD: usize = 1024;

/// A sandbox's egress policy as the gateway enforces it: its rules, and the addresses allowed
/// names have resolved to.
pub(super) struct Filter {
    rules: Vec<Rule>,
    /// Each address an allowed name resolved to, and when its reach lapses.
    pins: HashMap<IpAddr, Instant>,
}

struct Rule {
    allow: bool,
    target: Target,
}

enum Target {
    Host(String),
    Domain(String),
    Ip(IpAddr),
    Cidr(IpAddr, u8),
}

/// Refuse a policy whose rules do not all read: a name that is empty, or a CIDR that is not one.
pub(crate) fn check(policy: &EgressPolicy) -> Result<(), String> {
    rules(policy).map(drop)
}

/// The policy's rules as the gateway matches them, each name lowercased without a trailing dot.
fn rules(policy: &EgressPolicy) -> Result<Vec<Rule>, String> {
    let named = |name: &str| match canon(name) {
        name if name.is_empty() => Err("a host or domain names one, and an empty one does not"),
        name => Ok(name),
    };
    (policy.rules.iter())
        .map(|rule| {
            let target = match &rule.target {
                EgressTarget::Host(h) => Target::Host(named(h)?),
                EgressTarget::Domain(d) => Target::Domain(named(d)?),
                EgressTarget::Ip(ip) => Target::Ip(ip.to_canonical()),
                EgressTarget::Cidr(c) => {
                    let (addr, len) = parse_cidr(c).ok_or_else(|| {
                        format!("{c:?} is not a CIDR block: an address, `/`, and a prefix length")
                    })?;
                    Target::Cidr(addr, len)
                }
            };
            let allow = matches!(rule.effect, EgressEffect::Allow);
            Ok(Rule { allow, target })
        })
        .collect::<Result<_, String>>()
}

impl Filter {
    /// The policy as the gateway enforces it. One whose rules do not all read, which a sandbox's
    /// [`check`] refuses before it is made, denies everything rather than leave out a deny.
    pub(super) fn new(policy: &EgressPolicy) -> Filter {
        let rules = rules(policy).unwrap_or_else(|e| {
            log::error!("an egress policy that does not read denies everything: {e}");
            Vec::new()
        });
        Filter {
            rules,
            pins: HashMap::new(),
        }
    }

    /// Whether `name` resolves: an allowed host or domain covers it, and no denied one does.
    pub(super) fn resolves(&self, name: &str) -> bool {
        let name = canon(name);
        let covers = |target: &Target| match target {
            Target::Host(h) => *h == name,
            Target::Domain(d) => name == *d || name.ends_with(&dot(d)),
            _ => false,
        };
        let covered = |allow: bool| {
            self.rules
                .iter()
                .any(|r| r.allow == allow && covers(&r.target))
        };
        !covered(false) && covered(true)
    }

    /// Note that `ip` is one an allowed name resolved to, in a record of `ttl` seconds, reachable
    /// from now.
    pub(super) fn pin(&mut self, ip: IpAddr, ttl: u32) {
        let now = Instant::now();
        if self.pins.len() >= PINS_HELD {
            self.pins.retain(|_, lapse| *lapse > now);
        }
        let lasts = PIN.max(Duration::from_secs(ttl.into()));
        let lapse = self.pins.entry(ip.to_canonical()).or_insert(now);
        *lapse = (*lapse).max(now + lasts);
    }

    /// Whether a flow to `ip` goes: an allowed address rule covers it, or an allowed name
    /// resolved to it; and no denied address rule covers it. A v4 address mapped into v6 is
    /// matched as the v4 one it is.
    pub(super) fn reaches(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let covers = |target: &Target| match target {
            Target::Ip(a) => *a == ip,
            Target::Cidr(a, len) => in_cidr(ip, *a, *len),
            _ => false,
        };
        // A denied address rule wins, over an allowed one and over a pin alike.
        if self.rules.iter().any(|r| !r.allow && covers(&r.target)) {
            return false;
        }
        self.rules.iter().any(|r| r.allow && covers(&r.target))
            || self
                .pins
                .get(&ip)
                .is_some_and(|lapse| *lapse > Instant::now())
    }
}

/// `name` lowercased without a trailing dot.
fn canon(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// `name` with a leading dot, for matching a domain's subdomains by suffix.
fn dot(name: &str) -> String {
    format!(".{name}")
}

/// A CIDR `addr/len` as its address and prefix length, or `None` for one that does not parse or
/// whose length is past its address.
fn parse_cidr(cidr: &str) -> Option<(IpAddr, u8)> {
    let (addr, len) = cidr.split_once('/')?;
    let addr: IpAddr = addr.trim().parse().ok()?;
    let len: u8 = len.trim().parse().ok()?;
    let bits = if addr.is_ipv4() { 32 } else { 128 };
    (len <= bits).then_some((addr, len))
}

/// Whether `ip` is in the CIDR of `net` and `len`.
fn in_cidr(ip: IpAddr, net: IpAddr, len: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => bits_match(&ip.octets(), &net.octets(), len),
        (IpAddr::V6(ip), IpAddr::V6(net)) => bits_match(&ip.octets(), &net.octets(), len),
        _ => false,
    }
}

/// Whether the first `len` bits of `a` and `b` are the same.
fn bits_match(a: &[u8], b: &[u8], len: u8) -> bool {
    let whole = (len / 8) as usize;
    if a[..whole] != b[..whole] {
        return false;
    }
    let rest = len % 8;
    rest == 0 || {
        let mask = 0xffu8 << (8 - rest);
        (a[whole] & mask) == (b[whole] & mask)
    }
}

// ============================ DNS wire ============================
//
// A DNS message is a 12-byte header -- id, flags, then the counts of the question, answer,
// authority and additional records -- and then that many of each. A name is a run of labels,
// each a length byte and that many bytes, ended by a zero length; a length's top two bits set
// mark a two-byte pointer instead, which ends the name where it stands. A question is a name, a
// type and a class; a record is a name, a type, a class, a TTL, and a length and that many bytes
// of data. An `A` record (type 1) carries a 4-byte v4 address, an `AAAA` (type 28) a 16-byte v6.

const A: u16 = 1;
const AAAA: u16 = 28;

/// The name a DNS query asks of, lowercased without its trailing dot; `None` for a packet that is
/// not a query carrying one question whose name parses.
pub(super) fn query_name(packet: &[u8]) -> Option<String> {
    let questions = u16::from_be_bytes([*packet.get(4)?, *packet.get(5)?]);
    if questions != 1 {
        return None;
    }
    let mut labels: Vec<String> = Vec::new();
    let mut i = 12;
    loop {
        let len = *packet.get(i)? as usize;
        if len == 0 {
            break;
        }
        // A pointer, or a label too long for a bare name: not a question we read.
        if len & 0xc0 != 0 {
            return None;
        }
        let label = packet.get(i + 1..i + 1 + len)?;
        // Joined below, a dot in a label would read as one between two.
        if label.contains(&b'.') {
            return None;
        }
        labels.push(String::from_utf8_lossy(label).into_owned());
        i += 1 + len;
    }
    (!labels.is_empty()).then(|| labels.join(".").to_ascii_lowercase())
}

/// The v4 and v6 addresses a DNS answer carries, each with its record's TTL in seconds, for
/// pinning what an allowed name resolved to. Empty for a packet that is not an answer whose
/// records parse.
pub(super) fn answer_addrs(packet: &[u8]) -> Vec<(IpAddr, u32)> {
    let mut addrs = Vec::new();
    let read = |addrs: &mut Vec<(IpAddr, u32)>| -> Option<()> {
        let questions = u16::from_be_bytes([*packet.get(4)?, *packet.get(5)?]);
        let answers = u16::from_be_bytes([*packet.get(6)?, *packet.get(7)?]);
        let mut i = 12;
        for _ in 0..questions {
            i = skip_name(packet, i)?;
            i += 4; // type and class
        }
        for _ in 0..answers {
            i = skip_name(packet, i)?;
            let kind = u16::from_be_bytes([*packet.get(i)?, *packet.get(i + 1)?]);
            let ttl = u32::from_be_bytes(packet.get(i + 4..i + 8)?.try_into().unwrap());
            let len = u16::from_be_bytes([*packet.get(i + 8)?, *packet.get(i + 9)?]) as usize;
            let data = packet.get(i + 10..i + 10 + len)?;
            match (kind, len) {
                (A, 4) => addrs.push((<[u8; 4]>::try_from(data).unwrap().into(), ttl)),
                (AAAA, 16) => addrs.push((<[u8; 16]>::try_from(data).unwrap().into(), ttl)),
                _ => {}
            }
            i += 10 + len;
        }
        Some(())
    };
    read(&mut addrs);
    addrs
}

/// Where the name at `i` in `packet` ends: past its zero length, or past a pointer, which ends
/// it. `None` where it runs off the packet.
fn skip_name(packet: &[u8], mut i: usize) -> Option<usize> {
    loop {
        let len = *packet.get(i)?;
        if len == 0 {
            return Some(i + 1);
        }
        if len & 0xc0 == 0xc0 {
            return Some(i + 2);
        }
        if len & 0xc0 != 0 {
            return None;
        }
        i += 1 + len as usize;
    }
}

/// `query` turned into an answer that says the name does not exist (`NXDOMAIN`), kept for the
/// guest to hear back with its own id: the header's response bit set, its reply code 3, and no
/// records. `None` for a packet too short to be a query.
pub(super) fn nxdomain(query: &[u8]) -> Option<Vec<u8>> {
    // The header, and whatever question the query carried, which the answer echoes.
    let keep = skip_name(query, 12).map_or(query.len(), |end| (end + 4).min(query.len()));
    let mut out = query.get(..keep)?.to_vec();
    if out.len() < 12 {
        return None;
    }
    out[2] |= 0x80; // a response
    out[2] &= !0x02; // not truncated
    out[3] = (out[3] & 0xf0) | 0x03; // reply code: the name does not exist
    out[6..12].fill(0); // no answer, authority or additional records; the question count stays
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use virtx_core::{EgressRule, EgressTarget};

    fn policy(rules: Vec<(bool, EgressTarget)>) -> Filter {
        Filter::new(&EgressPolicy {
            rules: rules
                .into_iter()
                .map(|(allow, target)| EgressRule {
                    effect: if allow {
                        EgressEffect::Allow
                    } else {
                        EgressEffect::Deny
                    },
                    target,
                })
                .collect(),
        })
    }

    #[test]
    fn a_domain_covers_itself_and_its_subdomains_but_not_a_lookalike() {
        let f = policy(vec![(true, EgressTarget::Domain("example.com".into()))]);
        assert!(f.resolves("example.com"));
        assert!(f.resolves("api.example.com"));
        assert!(f.resolves("a.b.example.com"));
        assert!(!f.resolves("notexample.com"));
        assert!(!f.resolves("example.com.evil.test"));
        assert!(!f.resolves("other.test"));
    }

    #[test]
    fn a_host_covers_itself_alone() {
        let f = policy(vec![(true, EgressTarget::Host("example.com".into()))]);
        assert!(f.resolves("example.com"));
        assert!(f.resolves("EXAMPLE.com."));
        assert!(!f.resolves("api.example.com"));
    }

    #[test]
    fn a_deny_wins_over_an_allow_that_also_covers() {
        let f = policy(vec![
            (true, EgressTarget::Domain("example.com".into())),
            (false, EgressTarget::Host("secret.example.com".into())),
        ]);
        assert!(f.resolves("api.example.com"));
        assert!(!f.resolves("secret.example.com"));
    }

    #[test]
    fn nothing_resolves_or_reaches_under_an_empty_policy() {
        let f = policy(vec![]);
        assert!(!f.resolves("example.com"));
        assert!(!f.reaches("93.184.215.14".parse().unwrap()));
    }

    #[test]
    fn a_cidr_reaches_its_block_and_a_deny_cuts_a_hole() {
        let f = policy(vec![
            (true, EgressTarget::Cidr("10.0.0.0/8".into())),
            (false, EgressTarget::Cidr("10.1.0.0/16".into())),
        ]);
        assert!(f.reaches("10.2.3.4".parse().unwrap()));
        assert!(!f.reaches("10.1.2.3".parse().unwrap()));
        assert!(!f.reaches("11.0.0.1".parse().unwrap()));
    }

    #[test]
    fn a_pinned_address_reaches_until_a_deny_rule_covers_it() {
        let mut f = policy(vec![(false, EgressTarget::Cidr("192.168.0.0/16".into()))]);
        let ok: IpAddr = "93.184.215.14".parse().unwrap();
        let denied: IpAddr = "192.168.1.1".parse().unwrap();
        assert!(!f.reaches(ok));
        f.pin(ok, 0);
        f.pin(denied, 0);
        assert!(f.reaches(ok));
        // The deny rule wins over the pin.
        assert!(!f.reaches(denied));
    }

    #[test]
    fn a_v4_address_mapped_into_v6_is_held_to_the_v4_rules() {
        let mut f = policy(vec![
            (true, EgressTarget::Cidr("10.0.0.0/8".into())),
            (false, EgressTarget::Cidr("10.1.0.0/16".into())),
        ]);
        assert!(f.reaches("::ffff:10.2.3.4".parse().unwrap()));
        assert!(!f.reaches("::ffff:10.1.2.3".parse().unwrap()));
        f.pin("93.184.215.14".parse().unwrap(), 0);
        assert!(f.reaches("::ffff:93.184.215.14".parse().unwrap()));
    }

    #[test]
    fn a_policy_whose_rules_do_not_read_is_refused_and_denies_everything() {
        for target in [
            EgressTarget::Cidr("10.0.0.0/33".into()),
            EgressTarget::Cidr("10.0.0.0".into()),
            EgressTarget::Domain(".".into()),
            EgressTarget::Host("".into()),
        ] {
            let policy = EgressPolicy::new()
                .allow(EgressTarget::Cidr("0.0.0.0/0".into()))
                .deny(target.clone());
            assert!(check(&policy).is_err(), "{target:?}");
            let f = Filter::new(&policy);
            assert!(!f.reaches("93.184.215.14".parse().unwrap()), "{target:?}");
        }
        let fine = EgressPolicy::new().allow(EgressTarget::Cidr("10.0.0.0/8".into()));
        assert_eq!(check(&fine), Ok(()));
    }

    #[test]
    fn a_query_name_is_read_and_an_answer_gives_its_addresses() {
        // A query for example.com, A.
        let query = [
            0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // header
            7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm',
            0, // example.com
            0x00, 0x01, 0x00, 0x01, // A, IN
        ];
        assert_eq!(query_name(&query).as_deref(), Some("example.com"));
        assert!(answer_addrs(&query).is_empty());

        // The same query asking a second question, of one.one.one.one: none is read of it.
        let two = [
            0x12, 0x34, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // header
            7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0, //
            0x00, 0x01, 0x00, 0x01, // A, IN
            3, b'o', b'n', b'e', 3, b'o', b'n', b'e', 3, b'o', b'n', b'e', 3, b'o', b'n', b'e', 0,
            0x00, 0x01, 0x00, 0x01, // A, IN
        ];
        assert_eq!(query_name(&two), None);

        // A label holding a dot, a name under com: not evil.example.com, which `example.com` covers.
        let dotted = [
            0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // header
            12, b'e', b'v', b'i', b'l', b'.', b'e', b'x', b'a', b'm', b'p', b'l', b'e', //
            3, b'c', b'o', b'm', 0, //
            0x00, 0x01, 0x00, 0x01, // A, IN
        ];
        assert_eq!(query_name(&dotted), None);

        // The same with one answer, example.com A 93.184.215.14, the name a pointer to offset 12.
        let answer = [
            0x12, 0x34, 0x81, 0x80, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, // header
            7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm',
            0, // question name
            0x00, 0x01, 0x00, 0x01, // question A, IN
            0xc0, 0x0c, // answer name: pointer to offset 12
            0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x0e, 0x10, // A, IN, ttl 3600
            0x00, 0x04, 93, 184, 215, 14, // rdlength 4, the address
        ];
        assert_eq!(query_name(&answer).as_deref(), Some("example.com"));
        assert_eq!(
            answer_addrs(&answer),
            [("93.184.215.14".parse::<IpAddr>().unwrap(), 3600)]
        );
    }

    #[test]
    fn an_nxdomain_answers_the_query_with_its_id_and_no_records() {
        let query = [
            0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
            7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0, //
            0x00, 0x01, 0x00, 0x01,
        ];
        let answer = nxdomain(&query).unwrap();
        assert_eq!(&answer[0..2], &[0x12, 0x34]); // the id as it was
        assert_eq!(answer[2] & 0x80, 0x80); // a response
        assert_eq!(answer[3] & 0x0f, 0x03); // the name does not exist
        assert_eq!(&answer[6..8], &[0, 0]); // no answers
        assert_eq!(query_name(&answer).as_deref(), Some("example.com")); // the question echoed
    }
}
