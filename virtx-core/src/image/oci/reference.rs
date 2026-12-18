//! A reference to an image in the server's registry, read into the repository and the tag or
//! digest the registry's paths take.

use std::fmt;

use crate::{Error, image::is_digest};

/// An image in one repository: `name:tag` or `name@algorithm:hex`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reference {
    /// The repository, as `alpine` or `ghcr.io/owner/name`.
    pub(crate) name: String,
    pub(crate) target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Tag(String),
    Digest(String),
}

impl Reference {
    /// `s` as `name:tag` or `name@algorithm:hex`. A name or tag the registry's paths could not
    /// carry as it is, such as one with `..` or `?` in it, is refused.
    pub(crate) fn parse(s: &str) -> Result<Reference, Error> {
        let refused = |why: &str| Error::Client(format!("{s:?} is not an image reference: {why}"));
        let (name, target) = if let Some((name, digest)) = s.split_once('@') {
            if !is_digest(digest) {
                return Err(refused("the digest is not `algorithm:hex`"));
            }
            (name, Target::Digest(digest.to_owned()))
        } else {
            match s.rsplit_once(':') {
                Some((name, tag)) if !tag.contains('/') => {
                    if !is_tag(tag) {
                        return Err(refused("the tag is not one"));
                    }
                    (name, Target::Tag(tag.to_owned()))
                }
                _ => return Err(refused("it has neither a tag nor a digest")),
            }
        };
        if !is_name(name) {
            return Err(refused("the name is not a repository's"));
        }
        Ok(Reference {
            name: name.to_owned(),
            target,
        })
    }

    /// `s` as `name:tag`, refusing a digest.
    pub(crate) fn parse_tag(s: &str) -> Result<(String, String), Error> {
        match Reference::parse(s)? {
            Reference {
                name,
                target: Target::Tag(tag),
            } => Ok((name, tag)),
            _ => Err(Error::Client(format!("{s:?} is not `name:tag`"))),
        }
    }

    /// The tag or digest, as a manifest's path ends with it.
    pub(crate) fn target(&self) -> &str {
        match &self.target {
            Target::Tag(tag) => tag,
            Target::Digest(digest) => digest,
        }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.target {
            Target::Tag(tag) => write!(f, "{}:{tag}", self.name),
            Target::Digest(digest) => write!(f, "{}@{digest}", self.name),
        }
    }
}

/// Whether `name` is a repository's: [`is_component`]s joined by `/`. With more after it, the
/// first may be a registry instead, an [`is_domain`] with a `.` or a `:`, as `ghcr.io` or
/// `localhost:5000`.
fn is_name(name: &str) -> bool {
    let Some((first, rest)) = name.split_once('/') else {
        return is_component(name);
    };
    let registry = first.contains(['.', ':']) && is_domain(first);
    (registry || is_component(first)) && rest.split('/').all(is_component)
}

/// Whether `domain` is a Docker registry host with an optional `:port`: `.`-separated labels of
/// ASCII letters, digits and `-` starting and ending with a letter or digit, and `:digits`.
fn is_domain(domain: &str) -> bool {
    let host = match domain.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            host
        }
        None => domain,
    };
    !host.is_empty()
        && host.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Whether `component` is one of a repository's path components: lower-case letters, digits
/// and `.`, `_` and `-`, starting and ending with a letter or digit, with no `..`.
fn is_component(component: &str) -> bool {
    let alphanumeric = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = component.as_bytes();
    !bytes.is_empty()
        && alphanumeric(bytes[0])
        && alphanumeric(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|&b| alphanumeric(b) || matches!(b, b'.' | b'_' | b'-'))
        && !component.contains("..")
}

/// Whether `tag` is one: `[A-Za-z0-9_][A-Za-z0-9._-]{0,127}`.
fn is_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    (1..=128).contains(&bytes.len())
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_reference_is_a_name_and_a_tag_or_a_digest() {
        let cases = [
            ("alpine:3.20", "alpine", Target::Tag("3.20".into())),
            (
                "ghcr.io/owner/jq:latest",
                "ghcr.io/owner/jq",
                Target::Tag("latest".into()),
            ),
            (
                "localhost:5000/name:tag",
                "localhost:5000/name",
                Target::Tag("tag".into()),
            ),
            (
                "127.0.0.1:9/qa/alpine:3.20",
                "127.0.0.1:9/qa/alpine",
                Target::Tag("3.20".into()),
            ),
            (
                "Registry.internal:5000/alpine:3.20",
                "Registry.internal:5000/alpine",
                Target::Tag("3.20".into()),
            ),
            (
                &format!("team/base@{DIGEST}"),
                "team/base",
                Target::Digest(DIGEST.into()),
            ),
            (
                &format!("localhost:5000/name@{DIGEST}"),
                "localhost:5000/name",
                Target::Digest(DIGEST.into()),
            ),
            (
                &format!("127.0.0.1:9/qa/alpine@{DIGEST}"),
                "127.0.0.1:9/qa/alpine",
                Target::Digest(DIGEST.into()),
            ),
        ];
        for (s, name, target) in cases {
            let reference = Reference::parse(s).unwrap();
            assert_eq!(reference.name, name, "{s}");
            assert_eq!(reference.target, target, "{s}");
            assert_eq!(reference.to_string(), s);
        }
    }

    #[test]
    fn what_a_path_could_not_carry_is_refused() {
        for s in [
            "alpine",
            "host:5000/alpine",
            "Alpine:3.20",
            "../alpine:3.20",
            "a//b:1",
            "alpine:3.20?n=1",
            "alpine:.hidden",
            "alpine@sha256:0123",
            ":latest",
            "repo:invalid/alpine:3.20",
            "repo:5000:tag",
            "repo:invalid:tag",
            "a/host:5000/alpine:3.20",
            "localhost:5000/alpine:bad:tag",
            "localhost:5000:80/alpine:3.20",
            "localhost:/alpine:3.20",
            ":5000/alpine:3.20",
            "-localhost:5000/alpine:3.20",
            "localhost-:5000/alpine:3.20",
            "a..b:5000/alpine:3.20",
            "my_host:5000/alpine:3.20",
            "localhost:5000/:3.20",
            "localhost:5000/Alpine:3.20",
            "localhost:5000/../alpine:3.20",
            "Team/alpine:3.20",
            "localhost:5000/alpine:.hidden",
            "localhost:5000/alpine:3.20?n=1",
            "repo:.invalid",
            "repo:bad!tag",
            &format!("localhost:5000/name:tag@{DIGEST}"),
            &format!("repo:invalid@{DIGEST}"),
        ] {
            assert!(Reference::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn a_tag_is_asked_for_by_name() {
        assert_eq!(
            Reference::parse_tag("alpine:3.20").unwrap(),
            ("alpine".into(), "3.20".into())
        );
        assert_eq!(
            Reference::parse_tag("localhost:5000/name:tag").unwrap(),
            ("localhost:5000/name".into(), "tag".into())
        );
        assert_eq!(
            Reference::parse_tag("127.0.0.1:9/qa/alpine:3.20").unwrap(),
            ("127.0.0.1:9/qa/alpine".into(), "3.20".into())
        );
        assert!(Reference::parse_tag(&format!("alpine@{DIGEST}")).is_err());
        assert!(Reference::parse_tag(&format!("localhost:5000/name@{DIGEST}")).is_err());
    }
}
