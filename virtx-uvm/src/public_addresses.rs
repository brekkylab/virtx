//! Where this host connects on another's say -- a registry's, a package's issuer's: to the
//! addresses the internet routes, those a guest with a network reaches, and to the hosts named
//! to it wherever they are. A host is resolved once, here; it is refused if any address it
//! resolves to is one the internet does not route, and is connected to only at an address that
//! was checked.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use crate::machine::routed;

/// Why a host on a private address is refused.
pub(crate) const NOT_PUBLIC: &str = "it is not a public address";

/// The addresses the module tells of, and the hosts let through wherever they are.
#[derive(Clone, Default)]
pub struct PublicAddresses {
    named: Arc<[Named]>,
}

impl PublicAddresses {
    /// The public addresses, and `named` wherever they are: each `host` at any port, or
    /// `host:port`. Refused, saying which, if one is neither.
    pub fn new<S: AsRef<str>>(named: impl IntoIterator<Item = S>) -> Result<Self, String> {
        let named = named
            .into_iter()
            .map(|named| named.as_ref().parse())
            .collect::<Result<_, _>>()?;
        Ok(PublicAddresses { named })
    }

    /// The addresses `host` at `port` resolves to, every one let through: an error of kind
    /// [`io::ErrorKind::PermissionDenied`], saying why, where one is not.
    pub async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let host = unbracketed(host);
        let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
        if !self.named.iter().any(|named| named.names(host, port))
            && let Some(private) = addresses
                .iter()
                .find(|address| !routed(address.ip().to_canonical()))
        {
            let why = match host.parse::<IpAddr>() {
                Ok(_) => NOT_PUBLIC.to_owned(),
                Err(_) => format!("it resolves to {}, and {NOT_PUBLIC}", private.ip()),
            };
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
        Ok(addresses)
    }
}

/// A host as a reference or a URL names it: a host, at one port or at any.
#[derive(Debug, PartialEq, Eq)]
struct Named {
    /// An IPv6 address without its brackets.
    host: String,
    port: Option<u16>,
}

impl std::str::FromStr for Named {
    type Err = String;

    fn from_str(named: &str) -> Result<Named, String> {
        let refused = || format!("{named:?}: a host is named `host` or `host:port`");
        let (host, port) = match named.rsplit_once(':') {
            // `[v6]:port` and `host:port`: any other colon is inside an IPv6 address.
            Some((host, port)) if host.ends_with(']') || !host.contains(':') => (host, Some(port)),
            _ => (named, None),
        };
        let host = unbracketed(host);
        let name = |host: &str| {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        };
        if host.parse::<IpAddr>().is_err() && !name(host) {
            return Err(refused());
        }
        Ok(Named {
            host: host.to_owned(),
            port: match port {
                Some(port) => Some(port.parse().map_err(|_| refused())?),
                None => None,
            },
        })
    }
}

impl Named {
    /// Whether this is `host` at `port`: an address as itself however it is spelled, a name
    /// whatever its case.
    fn names(&self, host: &str, port: u16) -> bool {
        let host = match (self.host.parse::<IpAddr>(), host.parse::<IpAddr>()) {
            (Ok(named), Ok(asked)) => named == asked,
            _ => self.host.eq_ignore_ascii_case(host),
        };
        host && self.port.is_none_or(|named| named == port)
    }
}

/// `host` without the brackets an IPv6 address is written in beside a port.
fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_named_by_itself_or_with_its_port() {
        let named = |host: &str, port| Named {
            host: host.to_owned(),
            port,
        };
        let read = |text: &str| text.parse::<Named>();
        assert_eq!(
            read("Registry.internal"),
            Ok(named("Registry.internal", None))
        );
        assert_eq!(
            read("registry.internal:5000"),
            Ok(named("registry.internal", Some(5000)))
        );
        assert_eq!(read("10.0.0.5:5000"), Ok(named("10.0.0.5", Some(5000))));
        assert_eq!(read("[fd00::1]:5000"), Ok(named("fd00::1", Some(5000))));
        assert_eq!(read("[fd00::1]"), Ok(named("fd00::1", None)));
        assert_eq!(read("fd00::1"), Ok(named("fd00::1", None)));
        for not in [
            "",
            "https://registry.internal",
            "registry.internal/team",
            "a:b",
            "a:70000",
            "a b",
        ] {
            assert_eq!(
                read(not),
                Err(format!("{not:?}: a host is named `host` or `host:port`"))
            );
        }

        assert!(named("Registry.internal", None).names("registry.INTERNAL", 443));
        assert!(named("registry.internal", Some(5000)).names("registry.internal", 5000));
        assert!(!named("registry.internal", Some(5000)).names("registry.internal", 443));
        assert!(!named("registry.internal", None).names("other.internal", 443));
        assert!(named("fd00::1", None).names("fd00:0:0:0:0:0:0:1", 443));
    }
}
