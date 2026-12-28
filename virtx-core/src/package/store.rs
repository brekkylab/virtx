//! Packages: what one is, as the server answers it, what keeping one takes, and what making a
//! sandbox of one takes.

use serde::de::{self, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::sandbox::{PortSpec, SandboxCreateArgs, SandboxResizeArgs};

/// A package, as the server answers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    /// The id the server gave it, which names its project with it: what an app names it by.
    pub id: String,

    /// The name it is kept under in its project.
    pub name: String,

    /// What each sandbox made of it is made with, as a sandbox's `POST` takes it, with no name.
    pub sandbox: SandboxCreateArgs,

    /// How large one its access let in may resize a sandbox they made of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<SandboxResizeArgs>,

    /// Who beside the project's members may make a sandbox of it.
    #[serde(default)]
    pub access: Vec<PackageAccess>,

    /// The origins a web page may make a sandbox of it from, and reach that sandbox from.
    #[serde(default)]
    pub origins: Vec<String>,

    /// How many sandboxes those `access` lets in may have of it at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<PackageLimits>,
}

/// What keeping a package takes: `PUT /packages/{name}`'s body, which makes it or replaces it in
/// whole.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackagePutArgs {
    /// What each sandbox made of it is made with, as a sandbox's `POST` takes it. A `name` is
    /// refused: each sandbox is named as it is made, if at all; and so is a port on local, each
    /// sandbox's client's own, which it asks for as it is made.
    pub sandbox: SandboxCreateArgs,

    /// How large one its access let in may resize a sandbox they made of it, each no less than
    /// what `sandbox` makes it. One left out holds them to the size it was made with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<SandboxResizeArgs>,

    /// Who beside the project's members may make a sandbox of it, any one way letting a request
    /// in. Without any, its members alone may. With any, a named volume `sandbox` mounts writable
    /// is refused, since every sandbox made of it would share it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access: Vec<PackageAccess>,

    /// The origins a web page may make a sandbox of it from, and reach that sandbox from, beside
    /// those the server allows itself: each a scheme, host and port, as `https://app.example`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<String>,

    /// How many sandboxes made of it by those `access` lets in may live at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<PackageLimits>,
}

impl PackagePutArgs {
    /// A package of `sandbox`, its members alone making it, with nothing else said. Each method
    /// after sets one field, so they chain.
    ///
    /// ```
    /// # use virtx_core::{PackageAccess, PackagePutArgs, SandboxCreateArgs};
    /// let users = PackageAccess::Jwt {
    ///     issuer: "https://auth.example".into(),
    ///     audience: "my-app".into(),
    ///     jwks: None,
    ///     claims: Default::default(),
    /// };
    /// let args = PackagePutArgs::new(SandboxCreateArgs::new("app:latest"))
    ///     .access(users.clone())
    ///     .origin("https://app.example");
    ///
    /// assert_eq!(args.access, [users]);
    /// ```
    pub fn new(sandbox: SandboxCreateArgs) -> Self {
        Self {
            sandbox,
            max: None,
            access: Vec::new(),
            origins: Vec::new(),
            limits: None,
        }
    }

    pub fn max(mut self, max: SandboxResizeArgs) -> Self {
        self.max = Some(max);
        self
    }

    /// Let in whom `access` lets in, beside the ways given before.
    pub fn access(mut self, access: PackageAccess) -> Self {
        self.access.push(access);
        self
    }

    /// Let a web page at `origin` in, beside those given before.
    pub fn origin(mut self, origin: impl Into<String>) -> Self {
        self.origins.push(origin.into());
        self
    }

    pub fn limits(mut self, limits: PackageLimits) -> Self {
        self.limits = Some(limits);
        self
    }
}

/// A way in to make a sandbox of a package, and reach it after, for one who is no member of its
/// project. Each request they send carries the token it takes.
///
/// As JSON, an object of its `type` and its members, read past a member it does not know, as
/// [`unknown_member`](crate::unknown_member) says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageAccess {
    /// A request whose bearer token is a JSON Web Token `issuer` signed for `audience`: its
    /// subject is the token's `sub`, of that issuer.
    Jwt {
        /// The issuer, as its tokens' `iss` has it: an `https` URL.
        issuer: String,

        /// What the tokens' `aud` is, or holds.
        audience: String,

        /// Where the issuer's keys are, as a JWK Set, for an issuer with no OpenID Connect
        /// discovery document.
        jwks: Option<String>,

        /// Claims the token carries, each equal to the value here.
        claims: Map<String, Value>,
    },

    /// A way in of a type this client does not know, by its type alone: one a newer server
    /// answers. A server refuses one it is sent.
    Other {
        /// Its `type`.
        kind: String,
    },
}

impl Serialize for PackageAccess {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self {
            PackageAccess::Jwt {
                issuer,
                audience,
                jwks,
                claims,
            } => {
                map.serialize_entry("type", "jwt")?;
                map.serialize_entry("issuer", issuer)?;
                map.serialize_entry("audience", audience)?;
                if let Some(jwks) = jwks {
                    map.serialize_entry("jwks", jwks)?;
                }
                if !claims.is_empty() {
                    map.serialize_entry("claims", claims)?;
                }
            }
            PackageAccess::Other { kind } => map.serialize_entry("type", kind)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for PackageAccess {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Read member by member, not whole before its `type` as a tagged enum is, so a member
        // passed over is passed over where `unknown_member` sees it.
        struct Way;

        impl<'de> Visitor<'de> for Way {
            type Value = PackageAccess;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(r#"{"type", ...}"#)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PackageAccess, A::Error> {
                fn once<'de, A: MapAccess<'de>, T: Deserialize<'de>>(
                    map: &mut A,
                    slot: &mut Option<T>,
                    name: &'static str,
                ) -> Result<(), A::Error> {
                    if slot.is_some() {
                        return Err(de::Error::duplicate_field(name));
                    }
                    *slot = Some(map.next_value()?);
                    Ok(())
                }
                let mut kind: Option<String> = None;
                let mut issuer: Option<String> = None;
                let mut audience: Option<String> = None;
                let mut jwks: Option<Option<String>> = None;
                let mut claims: Option<Map<String, Value>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => once(&mut map, &mut kind, "type")?,
                        "issuer" => once(&mut map, &mut issuer, "issuer")?,
                        "audience" => once(&mut map, &mut audience, "audience")?,
                        "jwks" => once(&mut map, &mut jwks, "jwks")?,
                        "claims" => once(&mut map, &mut claims, "claims")?,
                        _ => drop(map.next_value::<IgnoredAny>()?),
                    }
                }
                match kind.ok_or_else(|| de::Error::missing_field("type"))? {
                    kind if kind == "jwt" => Ok(PackageAccess::Jwt {
                        issuer: issuer.ok_or_else(|| de::Error::missing_field("issuer"))?,
                        audience: audience.ok_or_else(|| de::Error::missing_field("audience"))?,
                        jwks: jwks.flatten(),
                        claims: claims.unwrap_or_default(),
                    }),
                    kind => Ok(PackageAccess::Other { kind }),
                }
            }
        }

        deserializer.deserialize_map(Way)
    }
}

/// How many sandboxes made of a package by those its access lets in may live at once.
/// Read past a member it does not know, as [`unknown_member`](crate::unknown_member) says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageLimits {
    /// All of theirs together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandboxes: Option<u32>,

    /// Each subject's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_subject: Option<u32>,
}

/// What making a sandbox of a package takes: `POST /packages/{package}/sandboxes/`'s body.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSandboxCreateArgs {
    /// A name to find it again by, given by a member alone: one the package's access lets in is
    /// refused one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Its ports on local, the machine its client forwards them from, beside those in the
    /// sandbox the package gives it: each [`PortSide::Local`](crate::PortSide::Local), since a port in the sandbox is
    /// the package's to give.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortSpec>,
}

impl PackageSandboxCreateArgs {
    /// Named `name`, which a member alone may give. Each method sets one field, so they chain
    /// from [`default`](Self::default).
    ///
    /// ```
    /// # use virtx_core::{PackageSandboxCreateArgs, PortSide, PortSpec};
    /// let args = PackageSandboxCreateArgs::default().port(PortSpec::new(5037).on(PortSide::Local));
    ///
    /// assert_eq!(args.ports[0].on, PortSide::Local);
    /// ```
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Give it the port `port` on local, beside those given before.
    pub fn port(mut self, port: PortSpec) -> Self {
        self.ports.push(port);
        self
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::sandbox::VolumeMount;

    #[test]
    fn a_way_in_is_tagged_by_its_type() {
        let jwt: PackageAccess = serde_json::from_value(json!({
            "type": "jwt",
            "issuer": "https://idp.example",
            "audience": "app",
            "claims": {"repository": "owner/app"},
        }))
        .unwrap();
        let PackageAccess::Jwt { jwks, claims, .. } = &jwt else {
            panic!("{jwt:?}");
        };
        assert_eq!((jwks, &claims["repository"]), (&None, &json!("owner/app")));
        assert_eq!(
            serde_json::to_value(&jwt).unwrap(),
            json!({"type": "jwt", "issuer": "https://idp.example", "audience": "app",
                "claims": {"repository": "owner/app"}})
        );
        let missing = json!({"type": "jwt", "issuer": "https://idp.example"});
        assert!(serde_json::from_value::<PackageAccess>(missing).is_err());
        assert!(serde_json::from_value::<PackageAccess>(json!({"issuer": "i"})).is_err());
    }

    /// A way in of a type a newer server takes is read by its type alone, and written so.
    #[test]
    fn a_way_in_of_a_type_unknown_is_read_by_its_type() {
        let public: PackageAccess =
            serde_json::from_value(json!({"type": "public", "realm": "r"})).unwrap();
        assert_eq!(
            public,
            PackageAccess::Other {
                kind: "public".into()
            }
        );
        assert_eq!(
            serde_json::to_value(&public).unwrap(),
            json!({"type": "public"})
        );
    }

    #[test]
    fn a_package_is_read_past_members_it_does_not_know() {
        let value = json!({
            "id": "p", "name": "app", "sandbox": {"image": {"type": "tag", "tag": "app:1"}},
            "access": [], "origins": [], "cell": "c1",
        });
        let package: Package = serde_json::from_value(value).unwrap();
        assert_eq!(package.sandbox, SandboxCreateArgs::new("app:1"));
    }

    /// So is a member inside it: of its sandbox, a volume, a port, its `max`, a way in or its
    /// `limits`.
    #[test]
    fn a_package_is_read_past_members_it_does_not_know_inside_it() {
        let value = json!({
            "id": "p", "name": "app",
            "sandbox": {"image": {"type": "tag", "tag": "app:1"}, "cell": "c1",
                "volumes": [{"volume": "v", "path": "/v", "readonly": true, "cache": "on"}],
                "ports": [{"port": 8000, "scheme": "h2"}]},
            "max": {"vcpus": 4, "gpus": 1},
            "access": [{"type": "jwt", "issuer": "https://idp.example", "audience": "app",
                "leeway": 30}],
            "origins": [],
            "limits": {"sandboxes": 10, "per_ip": 2},
        });
        let package: Package = serde_json::from_value(value).unwrap();
        let sandbox = SandboxCreateArgs::new("app:1")
            .volume(VolumeMount::new("/v").volume("v").readonly())
            .port(8000);
        assert_eq!(package.sandbox, sandbox);
        assert_eq!(package.max, Some(SandboxResizeArgs::default().vcpus(4)));
        assert_eq!(package.limits.unwrap().sandboxes, Some(10));
        assert!(matches!(package.access[0], PackageAccess::Jwt { .. }));
    }
}
