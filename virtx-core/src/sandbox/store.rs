//! Sandboxes: what one is, as the server answers it, and what making one takes.

use std::fmt;

use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, MapAccess, Unexpected, Visitor, value::MapAccessDeserializer},
};

use crate::image::ImageName;

/// A sandbox, as the server answers it: every answer about one, its `PATCH`'s included.
///
/// Read from a server before `state`, it has none of the members that came with it: its
/// `state` is told by `running`, and the rest are `None`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SandboxRead")]
pub struct Sandbox {
    /// The sandbox's id, which every request about it names it by.
    pub id: String,

    /// The name it was made with, which finds it again
    /// ([`Client::find_sandbox`](crate::Client::find_sandbox)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// The digest of the image it booted, as `algorithm:hex`.
    pub image: String,

    /// The tag it was made by, where it was made by one, spelled as it was asked for: the tag as
    /// it was then, which may point at another image since. `None` for one made by digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,

    /// Where its VM is: up, parked, or exited. From a server that answers none, or one this
    /// client does not know, `Up` while `running`, which does not tell up from parked, and
    /// `Exited` otherwise.
    pub state: SandboxState,

    /// Whether it takes processes: `state` is not `Exited`. Answered for clients before `state`.
    pub running: bool,

    /// How many vCPUs its VM boots with, from its next boot on; `None` from a server before
    /// `state`, as are the other members that came with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u8>,

    /// Memory its VM boots with, in MiB, from its next boot on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,

    /// How much it may write over its image, in GiB, as large as its VM next boots with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u32>,

    /// When the server made it, as an RFC 3339 time in UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,

    /// Each port it was made with, on either side, in the order asked for, each reached with
    /// [`PortForwarder`](crate::PortForwarder).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<SandboxPort>,

    /// virtx's own programs it has at `/abin`, as it was made with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub abins: Vec<String>,

    /// The named volumes mounted into it, in the order asked for. An anonymous one, which is part
    /// of its own disk, is not among them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<SandboxVolume>,

    /// Why it takes nothing but its `DELETE`, for one a server could not know again after it
    /// restarted: `exited`, and every other request about it refused `409`, `ended`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// [`Sandbox`] as it is read: `state` and `running` each told by the other where a server
/// answers one alone.
#[derive(Deserialize)]
struct SandboxRead {
    id: String,
    #[serde(default)]
    name: Option<String>,
    image: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default, deserialize_with = "known_state")]
    state: Option<SandboxState>,
    #[serde(default)]
    running: Option<bool>,
    #[serde(default)]
    vcpus: Option<u8>,
    #[serde(default)]
    memory_mib: Option<u32>,
    #[serde(default)]
    disk_gib: Option<u32>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    ports: Vec<SandboxPort>,
    #[serde(default)]
    abins: Vec<String>,
    #[serde(default)]
    volumes: Vec<SandboxVolume>,
    #[serde(default)]
    error: Option<String>,
}

impl From<SandboxRead> for Sandbox {
    fn from(read: SandboxRead) -> Sandbox {
        let state = read.state.unwrap_or(match read.running {
            Some(false) => SandboxState::Exited,
            _ => SandboxState::Up,
        });
        Sandbox {
            id: read.id,
            name: read.name,
            image: read.image,
            tag: read.tag,
            running: read.running.unwrap_or(state != SandboxState::Exited),
            state,
            vcpus: read.vcpus,
            memory_mib: read.memory_mib,
            disk_gib: read.disk_gib,
            created_at: read.created_at,
            ports: read.ports,
            abins: read.abins,
            volumes: read.volumes,
            error: read.error,
        }
    }
}

/// A `state` as read: one this client does not know, as a later server may answer, is none, and
/// told by `running`.
fn known_state<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SandboxState>, D::Error> {
    let said = Option::<String>::deserialize(d)?;
    Ok(said.and_then(|said| {
        SandboxState::deserialize(de::value::StrDeserializer::<de::value::Error>::new(&said)).ok()
    }))
}

/// Where a sandbox's VM is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxState {
    /// Its VM runs.
    Up,

    /// Its VM was stopped while nothing used the sandbox, and boots again for the next job or
    /// request to its files.
    Parked,

    /// Its VM ended on its own, or with the sandbox: nothing boots it again.
    Exited,
}

/// What making a sandbox takes: `POST /sandboxes/`'s body.
///
/// The machine members (`vcpus`, `memory_mib`, `disk_gib`, `gpu`, `gpu_memory_mib`) each leave
/// it to the server without one. A server gives exactly what is asked or refuses; `0` for a
/// number is refused, not another way to leave it out.
///
/// Read past a member it does not know, as [`unknown_member`](crate::unknown_member) says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCreateArgs {
    /// The image its root filesystem is built on.
    pub image: ImageName,

    /// A name to find it again by, rather than keeping its id: unique among the sandboxes a
    /// listing answers, so one another sandbox has is refused, until that one is removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Whether its processes reach a network at all: the way out, which `ports` do not need.
    #[serde(default = "on", skip_serializing_if = "is_on")]
    pub network: bool,

    /// Its TCP ports, each on one side ([`PortSide`]): one in the sandbox is opened in it, and one
    /// on local, the machine a client forwards it from, is reached by its processes at
    /// `10.0.2.2`, which does not need `network`. Each a number, a port in the sandbox, or one
    /// with its side and what it is for ([`PortSpec`]). Kept until it is removed; `0`, and a
    /// port given twice on one side, are refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortSpec>,

    /// How many vCPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u8>,

    /// Memory, in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,

    /// How much it may write over its image, in GiB, at most 1024: the size of its writable
    /// layer, which goes with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u32>,

    /// Whether it gets a GPU. `false` forbids one on a server that would attach one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu: Option<bool>,

    /// Memory the GPU may hold, in MiB, apart from `memory_mib`. Refused without a GPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_memory_mib: Option<u32>,

    /// The volumes mounted into it, named and anonymous, in order, so a later path may be inside
    /// an earlier one. Two at one path are refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeMount>,

    /// virtx's own programs it gets at `/abin`, by name, each with its `SKILL.md` at
    /// `/abin/skills/{name}/`. Without any it has no `/abin`; a name the server has no program
    /// by is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub abins: Vec<String>,

    /// Which flows to the internet its processes may open, enforced at the VM's gateway. `None`
    /// leaves [`network`](Self::network) unfiltered; a policy makes it default-deny, so only a
    /// flow an [`Allow`](EgressEffect::Allow) rule matches goes (see [`EgressPolicy`]). Refused
    /// together with `network: false`, which already reaches nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egress_policy: Option<EgressPolicy>,
}

impl SandboxCreateArgs {
    /// A sandbox of `image`, with everything else left to the server. Each method after sets
    /// one field, so they chain.
    ///
    /// ```
    /// # use virtx_core::{SandboxCreateArgs, VolumeMount};
    /// let args = SandboxCreateArgs::new("jq:latest")
    ///     .name("dev")
    ///     .port(8000)
    ///     .volume(VolumeMount::new("/data").volume("data").readonly())
    ///     .volume("/var/lib/docker")
    ///     .abin("index");
    ///
    /// assert_eq!(args.name.as_deref(), Some("dev"));
    /// assert!(args.volumes[0].readonly);
    /// assert_eq!(args.volumes[1].volume, None);
    /// assert_eq!(args.abins, ["index"]);
    /// ```
    pub fn new(image: impl Into<ImageName>) -> Self {
        Self {
            image: image.into(),
            name: None,
            network: true,
            ports: Vec::new(),
            vcpus: None,
            memory_mib: None,
            disk_gib: None,
            gpu: None,
            gpu_memory_mib: None,
            volumes: Vec::new(),
            abins: Vec::new(),
            egress_policy: None,
        }
    }

    /// Named `name`, which finds it again: letters, digits, `.`, `_` and `-`, not starting with
    /// `.` or `-`, at most 128, or it is refused `400`.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Whether its processes reach a network at all.
    pub fn network(mut self, network: bool) -> Self {
        self.network = network;
        self
    }

    /// Give it the TCP port `port`, beside those given before: a number for one in it, or a
    /// [`PortSpec`] to say its side and what it is for.
    pub fn port(mut self, port: impl Into<PortSpec>) -> Self {
        self.ports.push(port.into());
        self
    }

    pub fn vcpus(mut self, vcpus: u8) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    pub fn memory_mib(mut self, mib: u32) -> Self {
        self.memory_mib = Some(mib);
        self
    }

    pub fn disk_gib(mut self, gib: u32) -> Self {
        self.disk_gib = Some(gib);
        self
    }

    /// Whether it gets a GPU.
    pub fn gpu(mut self, gpu: bool) -> Self {
        self.gpu = Some(gpu);
        self
    }

    pub fn gpu_memory_mib(mut self, mib: u32) -> Self {
        self.gpu_memory_mib = Some(mib);
        self
    }

    /// Mount `mount` in it, after those given before: a path alone is an anonymous volume
    /// there.
    pub fn volume(mut self, mount: impl Into<VolumeMount>) -> Self {
        self.volumes.push(mount.into());
        self
    }

    /// Give it virtx's program `name` at `/abin`, beside those given before.
    pub fn abin(mut self, name: impl Into<String>) -> Self {
        self.abins.push(name.into());
        self
    }

    /// Filter its flows to the internet by `policy`, enforced at the VM's gateway: with one set,
    /// its network is default-deny (see [`EgressPolicy`]).
    pub fn egress_policy(mut self, policy: EgressPolicy) -> Self {
        self.egress_policy = Some(policy);
        self
    }
}

/// Which flows to the internet a sandbox's processes may open, enforced at the VM's gateway, not
/// by any proxy or tool the guest could sidestep.
///
/// It is **default-deny**: a flow goes only where an [`Allow`](EgressEffect::Allow) rule matches
/// its destination and no [`Deny`](EgressEffect::Deny) rule does; a `Deny` wins over an `Allow`
/// that also matches, whatever their order. A domain rule is matched by name, through the
/// gateway's own resolver: a name an [`Allow`](EgressEffect::Allow) [`Domain`](EgressTarget::Domain)
/// or [`Host`](EgressTarget::Host) covers resolves, and a connection to an address it resolved to
/// goes; every other name fails to resolve, and a connection to a bare address goes only where an
/// [`Ip`](EgressTarget::Ip) or [`Cidr`](EgressTarget::Cidr) rule allows it. An empty policy denies
/// everything; no policy at all (`None`) leaves the network unfiltered.
///
/// Names are looked up over UDP alone: the nameserver takes no TCP under a policy, so a name
/// whose answer does not fit a datagram does not resolve. An address an allowed name resolved to
/// is reached on any port, by whatever name shares it, for an hour or its record's TTL, whichever
/// is longer; a [`Deny`](EgressEffect::Deny) [`Host`](EgressTarget::Host) or
/// [`Domain`](EgressTarget::Domain) stops the name resolving, not a flow to an address another
/// rule lets through. A host or domain that is empty, or a CIDR that does not read, is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressPolicy {
    /// The rules, each allowing or denying flows to a target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<EgressRule>,
}

impl EgressPolicy {
    /// An empty policy, which denies every flow until rules are added.
    pub fn new() -> EgressPolicy {
        EgressPolicy { rules: Vec::new() }
    }

    /// Allow flows to `target`, beside the rules set before.
    pub fn allow(mut self, target: EgressTarget) -> EgressPolicy {
        self.rules.push(EgressRule {
            effect: EgressEffect::Allow,
            target,
        });
        self
    }

    /// Deny flows to `target` (overriding any allow it also matches), beside the rules set before.
    pub fn deny(mut self, target: EgressTarget) -> EgressPolicy {
        self.rules.push(EgressRule {
            effect: EgressEffect::Deny,
            target,
        });
        self
    }
}

/// One rule of an [`EgressPolicy`]: whether flows to `target` are allowed or denied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressRule {
    pub effect: EgressEffect,
    pub target: EgressTarget,
}

/// Whether a rule allows or denies the flows it matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressEffect {
    Allow,
    Deny,
}

/// What a rule matches: a destination a flow may or may not reach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressTarget {
    /// One host, by name, exactly: `example.com` and no name under it.
    Host(String),
    /// A domain and every name under it: `example.com` matches `example.com`, `api.example.com`
    /// and deeper.
    Domain(String),
    /// A single IP address.
    Ip(std::net::IpAddr),
    /// Every address in a CIDR block, written `addr/len`, as `203.0.113.0/24` or `2001:db8::/32`.
    Cidr(String),
}

/// What resizing a sandbox takes: `PATCH /sandboxes/{id}`'s body, each member optional and left
/// as it is without one. Its vCPUs and memory are those its VM boots with from its next boot on;
/// its disk only grows, to as large as its VM next boots with.
/// Read past a member it does not know, as [`unknown_member`](crate::unknown_member) says.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxResizeArgs {
    /// How many vCPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vcpus: Option<u8>,

    /// Memory, in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u32>,

    /// How much it may write over its image, in GiB, at most 1024: grown, never shrunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_gib: Option<u32>,
}

impl SandboxResizeArgs {
    /// Each method sets one field, so they chain from [`default`](Self::default).
    ///
    /// ```
    /// # use virtx_core::SandboxResizeArgs;
    /// let args = SandboxResizeArgs::default().vcpus(2).disk_gib(8);
    ///
    /// assert_eq!((args.vcpus, args.memory_mib, args.disk_gib), (Some(2), None, Some(8)));
    /// ```
    pub fn vcpus(mut self, vcpus: u8) -> Self {
        self.vcpus = Some(vcpus);
        self
    }

    pub fn memory_mib(mut self, mib: u32) -> Self {
        self.memory_mib = Some(mib);
        self
    }

    pub fn disk_gib(mut self, gib: u32) -> Self {
        self.disk_gib = Some(gib);
        self
    }
}

fn on() -> bool {
    true
}

fn is_on(flag: &bool) -> bool {
    *flag
}

/// A sandbox's port, the side it is on, and where it is reached from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPort {
    /// The port, on its side.
    pub port: u16,

    /// Which side it is on.
    #[serde(default)]
    pub on: PortSide,

    /// For a port in the sandbox, where a server on the client's machine has it reached: a
    /// loopback address, which only that machine reaches. `None` from a server reachable from
    /// other machines, whose ports are reached at `/sandboxes/{id}/ports/{port}`, and for a port
    /// on local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,

    /// What it is for, as it was asked for with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Which side of a sandbox a port is on: in the sandbox, where connections to it come from
/// local, or on local, the machine a client forwards it from, where the sandbox's processes
/// reach it at `10.0.2.2`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PortSide {
    #[default]
    Sandbox,
    Local,
}

/// A sandbox's port to make it with: its number, its side, and what it is for. Written as the
/// number alone for a port in the sandbox that says nothing more, `{port, on?, label?}`
/// otherwise; read as either.
///
/// ```
/// # use virtx_core::{PortSide, PortSpec, SandboxCreateArgs};
/// let args = SandboxCreateArgs::new("node:22")
///     .port(PortSpec::new(5173).label("dev server"))
///     .port(PortSpec::new(5037).on(PortSide::Local).label("adb"));
///
/// assert_eq!(args.ports[0].label.as_deref(), Some("dev server"));
/// assert_eq!(args.ports[1].on, PortSide::Local);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortSpec {
    /// The port, on its side.
    pub port: u16,

    /// Which side it is on: in the sandbox, unless it says otherwise.
    pub on: PortSide,

    /// What it is for, free text of up to 128 characters, answered with it.
    pub label: Option<String>,
}

impl PortSpec {
    /// The port `port` in the sandbox, saying nothing more.
    pub fn new(port: u16) -> PortSpec {
        PortSpec {
            port,
            on: PortSide::Sandbox,
            label: None,
        }
    }

    pub fn on(mut self, on: PortSide) -> PortSpec {
        self.on = on;
        self
    }

    pub fn label(mut self, label: impl Into<String>) -> PortSpec {
        self.label = Some(label.into());
        self
    }
}

impl From<u16> for PortSpec {
    fn from(port: u16) -> PortSpec {
        PortSpec::new(port)
    }
}

/// [`PortSpec`] as an object.
#[derive(Serialize, Deserialize)]
struct PortSpecObject {
    port: u16,
    #[serde(default, skip_serializing_if = "is_sandbox")]
    on: PortSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

fn is_sandbox(on: &PortSide) -> bool {
    *on == PortSide::Sandbox
}

impl Serialize for PortSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.label.is_none() && self.on == PortSide::Sandbox {
            return serializer.serialize_u16(self.port);
        }
        PortSpecObject {
            port: self.port,
            on: self.on,
            label: self.label.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PortSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Told apart by what was sent, so a failure inside the object is told as itself, at its
        // member, rather than as neither form.
        struct Either;

        impl<'de> Visitor<'de> for Either {
            type Value = PortSpec;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"a whole number from 0 to 65535, or {"port", "on"?, "label"?}"#)
            }

            fn visit_u64<E: de::Error>(self, port: u64) -> Result<PortSpec, E> {
                u16::try_from(port)
                    .map(PortSpec::new)
                    .map_err(|_| E::invalid_value(Unexpected::Unsigned(port), &self))
            }

            fn visit_i64<E: de::Error>(self, port: i64) -> Result<PortSpec, E> {
                match u64::try_from(port) {
                    Ok(port) => self.visit_u64(port),
                    Err(_) => Err(E::invalid_value(Unexpected::Signed(port), &self)),
                }
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<PortSpec, A::Error> {
                let spec = PortSpecObject::deserialize(MapAccessDeserializer::new(map))?;
                Ok(PortSpec {
                    port: spec.port,
                    on: spec.on,
                    label: spec.label,
                })
            }
        }

        deserializer.deserialize_any(Either)
    }
}

/// A named volume mounted into a sandbox, as it was asked for with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxVolume {
    /// Which volume, by name.
    pub volume: String,

    /// Where it appears to processes.
    pub path: String,

    /// Whether it is mounted read-only.
    #[serde(default)]
    pub readonly: bool,
}

/// Where a volume is mounted into a sandbox, and which: one kept under a name, or an anonymous
/// one. Read past a member it does not know, as [`unknown_member`](crate::unknown_member) says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    /// Where it appears to processes: absolute. An anonymous volume's is refused at or under
    /// `/proc`, `/sys` and `/dev`.
    pub path: String,

    /// Which volume, by name. Without one it is an anonymous volume: a directory of the
    /// sandbox's own disk, outside its root's overlay, where what an overlay cannot hold can
    /// be, as another overlay's layers and a container engine's storage. It starts empty over
    /// whatever the image has at `path`, counts against `disk_gib`, and goes with the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,

    /// Mount it read-only, so a process's write in it fails. Refused of an anonymous volume,
    /// which nothing else could write.
    #[serde(default)]
    pub readonly: bool,
}

impl VolumeMount {
    /// An anonymous volume at `path`, until [`volume`](Self::volume) names one.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            volume: None,
            readonly: false,
        }
    }

    /// The volume `name` there.
    pub fn volume(mut self, name: impl Into<String>) -> Self {
        self.volume = Some(name.into());
        self
    }

    /// Mounted read-only.
    pub fn readonly(mut self) -> Self {
        self.readonly = true;
        self
    }
}

/// An anonymous volume at the path.
impl From<&str> for VolumeMount {
    fn from(path: &str) -> Self {
        Self::new(path)
    }
}

/// An anonymous volume at the path.
impl From<String> for VolumeMount {
    fn from(path: String) -> Self {
        Self::new(path)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_sandbox_is_read_past_members_it_does_not_know() {
        let value = json!({
            "id": "s",
            "image": "sha256:00",
            "state": "up",
            "running": true,
            "vcpus": 4,
            "memory_mib": 4096,
            "disk_gib": 2,
            "created_at": "2026-12-11T00:00:00.000Z",
            "ports": [{"port": 80, "url": "http://127.0.0.1:1/", "region": "r1"}],
            "cell": "c1",
        });
        let sandbox: Sandbox = serde_json::from_value(value).unwrap();
        assert_eq!(sandbox.name, None);
        assert_eq!(
            sandbox.ports,
            [SandboxPort {
                port: 80,
                on: PortSide::Sandbox,
                url: Some("http://127.0.0.1:1/".into()),
                label: None,
            }]
        );
    }

    /// A member a create does not take is passed over as it is read, and named where a caller's
    /// is refused.
    #[test]
    fn a_create_with_a_member_it_does_not_take_is_refused() {
        let mut value = serde_json::to_value(SandboxCreateArgs::new("img:latest")).unwrap();
        value["cell"] = json!("c1");
        let sent = value.to_string();
        assert_eq!(
            crate::unknown_member::<SandboxCreateArgs>(sent.as_bytes()),
            Some("cell".into())
        );
        let read: SandboxCreateArgs = serde_json::from_value(value).unwrap();
        assert_eq!(read, SandboxCreateArgs::new("img:latest"));

        let mut value = serde_json::to_value(
            SandboxCreateArgs::new("img:latest").volume(VolumeMount::new("/a").volume("a")),
        )
        .unwrap();
        value["volumes"][0]["cell"] = json!("c1");
        assert_eq!(
            crate::unknown_member::<SandboxCreateArgs>(value.to_string().as_bytes()),
            Some("volumes[0].cell".into())
        );
    }

    #[test]
    fn a_create_says_only_what_it_asked_for() {
        let args = SandboxCreateArgs::new("img:latest");
        let value = serde_json::to_value(&args).unwrap();
        let keys: Vec<_> = value.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["image"]);

        let decoded: SandboxCreateArgs = serde_json::from_value(value).unwrap();
        assert_eq!(decoded, args);
        assert!(decoded.network);
    }

    #[test]
    fn a_resize_says_only_what_it_asked_for_and_takes_no_other_member() {
        let args = SandboxResizeArgs::default().memory_mib(512);
        let value = serde_json::to_value(&args).unwrap();
        assert_eq!(value, json!({ "memory_mib": 512 }));
        assert_eq!(
            serde_json::from_value::<SandboxResizeArgs>(value).unwrap(),
            args
        );
        let other = br#"{"cpus": 2}"#;
        assert_eq!(
            crate::unknown_member::<SandboxResizeArgs>(other),
            Some("cpus".into())
        );
    }

    #[test]
    fn each_method_sets_its_field() {
        let args = SandboxCreateArgs::new("img:latest")
            .name("work")
            .network(false)
            .port(80)
            .port(443)
            .vcpus(2)
            .memory_mib(512)
            .disk_gib(8)
            .gpu(true)
            .gpu_memory_mib(256)
            .volume(VolumeMount::new("/a").volume("a"))
            .volume(VolumeMount::new("/a/b").volume("b").readonly())
            .volume("/c");
        let mut expected = SandboxCreateArgs::new("img:latest");
        expected.name = Some("work".into());
        expected.network = false;
        expected.ports = vec![80.into(), 443.into()];
        expected.vcpus = Some(2);
        expected.memory_mib = Some(512);
        expected.disk_gib = Some(8);
        expected.gpu = Some(true);
        expected.gpu_memory_mib = Some(256);
        expected.volumes = vec![
            VolumeMount {
                volume: Some("a".into()),
                path: "/a".into(),
                readonly: false,
            },
            VolumeMount {
                volume: Some("b".into()),
                path: "/a/b".into(),
                readonly: true,
            },
            VolumeMount {
                volume: None,
                path: "/c".into(),
                readonly: false,
            },
        ];
        assert_eq!(args, expected);
    }

    /// An entry of `volumes` without `volume` is an anonymous volume, written without one, and
    /// one with it is the volume named, as it was before a volume could be anonymous.
    #[test]
    fn a_volume_without_a_name_is_anonymous_and_written_without_one() {
        let args = SandboxCreateArgs::new("img:latest")
            .volume(VolumeMount::new("/data").volume("data"))
            .volume("/var/lib/docker");
        let written = serde_json::to_value(&args).unwrap();
        assert_eq!(
            written["volumes"],
            json!([
                {"volume": "data", "path": "/data", "readonly": false},
                {"path": "/var/lib/docker", "readonly": false},
            ])
        );
        let read: SandboxCreateArgs = serde_json::from_value(json!({
            "image": {"type": "tag", "tag": "img:latest"},
            "volumes": [{"volume": "data", "path": "/data"}, {"path": "/var/lib/docker"}],
        }))
        .unwrap();
        assert_eq!(read, args);
    }

    #[test]
    fn a_port_is_written_as_its_number_unless_it_says_more() {
        let plain = PortSpec::new(8080);
        assert_eq!(serde_json::to_value(&plain).unwrap(), json!(8080));
        let labelled = PortSpec::new(5173).label("dev server");
        let written = serde_json::to_value(&labelled).unwrap();
        assert_eq!(written, json!({"port": 5173, "label": "dev server"}));
        let read: Vec<PortSpec> =
            serde_json::from_value(json!([8080, written, {"port": 22}])).unwrap();
        assert_eq!(read, [plain, labelled, PortSpec::new(22)]);
        let other = br#"{"port": 1, "x": 2}"#;
        assert_eq!(crate::unknown_member::<PortSpec>(other), Some("x".into()));
    }

    #[test]
    fn a_port_on_local_says_so_and_one_on_no_side_is_refused() {
        let local = PortSpec::new(5037).on(PortSide::Local);
        let written = serde_json::to_value(&local).unwrap();
        assert_eq!(written, json!({"port": 5037, "on": "local"}));
        assert_eq!(serde_json::from_value::<PortSpec>(written).unwrap(), local);
        let sandbox = json!({"port": 5037, "on": "sandbox"});
        assert_eq!(
            serde_json::from_value::<PortSpec>(sandbox).unwrap(),
            PortSpec::new(5037)
        );
        let elsewhere = json!({"port": 5037, "on": "host"});
        assert!(serde_json::from_value::<PortSpec>(elsewhere).is_err());
    }

    #[test]
    fn a_port_that_is_neither_form_is_refused_saying_what_a_port_is() {
        let refused = serde_json::from_value::<PortSpec>(json!("5900")).unwrap_err();
        assert_eq!(
            refused.to_string(),
            r#"invalid type: string "5900", expected a whole number from 0 to 65535, or {"port", "on"?, "label"?}"#
        );
    }

    #[test]
    fn a_port_asked_for_with_a_way_in_other_than_its_url_is_refused() {
        for (asked, member) in [
            (json!({"port": 5173, "protocol": "http"}), "protocol"),
            (
                json!({"port": 22, "inbound": [{"source": "203.0.113.7"}]}),
                "inbound",
            ),
        ] {
            let asked = asked.to_string();
            assert_eq!(
                crate::unknown_member::<PortSpec>(asked.as_bytes()),
                Some(member.into())
            );
        }
    }

    #[test]
    fn a_port_asked_for_again_is_read_without_its_url_and_answered_with_its_side() {
        let asked = json!({"port": 5173, "label": "dev server"});
        let port: SandboxPort = serde_json::from_value(asked).unwrap();
        assert_eq!(port.url, None);
        assert_eq!(port.on, PortSide::Sandbox);
        assert_eq!(port.label.as_deref(), Some("dev server"));
        assert_eq!(
            serde_json::to_value(&port).unwrap(),
            json!({"port": 5173, "on": "sandbox", "label": "dev server"})
        );
    }

    fn made(more: serde_json::Value) -> Sandbox {
        let mut value = json!({
            "id": "s",
            "image": "sha256:00",
            "state": "parked",
            "running": true,
            "vcpus": 2,
            "memory_mib": 1024,
            "disk_gib": 8,
            "created_at": "2026-12-11T00:00:00.000Z",
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_sandbox_named_says_its_name_and_one_unnamed_says_none() {
        let named = made(json!({"name": "work"}));
        assert_eq!(named.name.as_deref(), Some("work"));
        let value = serde_json::to_value(&named).unwrap();
        assert_eq!(value["name"], "work");
        let unnamed = Sandbox {
            name: None,
            ..named
        };
        let value = serde_json::to_value(&unnamed).unwrap();
        assert!(value.get("name").is_none(), "{value}");
    }

    #[test]
    fn a_sandbox_says_its_volumes_and_one_with_none_leaves_them_out() {
        let volumes = json!([{"volume": "data", "path": "/data", "readonly": true}]);
        let mounting = made(json!({"volumes": volumes}));
        assert_eq!(
            mounting.volumes,
            [SandboxVolume {
                volume: "data".into(),
                path: "/data".into(),
                readonly: true,
            }]
        );
        assert_eq!(serde_json::to_value(&mounting).unwrap()["volumes"], volumes);

        // As a server before `volumes` answers.
        let without = made(json!({}));
        assert_eq!(without.volumes, []);
        let value = serde_json::to_value(&without).unwrap();
        assert!(value.get("volumes").is_none(), "{value}");
    }

    #[test]
    fn a_sandbox_says_its_state_size_and_making_and_its_tag_where_it_had_one() {
        let tagged = made(json!({"tag": "jq:latest"}));
        assert_eq!(tagged.tag.as_deref(), Some("jq:latest"));
        assert_eq!(tagged.state, SandboxState::Parked);
        let size = (tagged.vcpus, tagged.memory_mib, tagged.disk_gib);
        assert_eq!(size, (Some(2), Some(1024), Some(8)));
        assert_eq!(
            tagged.created_at.as_deref(),
            Some("2026-12-11T00:00:00.000Z")
        );
        let value = serde_json::to_value(&tagged).unwrap();
        assert_eq!(value["tag"], "jq:latest");
        assert_eq!(
            (&value["state"], &value["running"]),
            (&json!("parked"), &json!(true))
        );

        let by_digest = made(json!({}));
        assert_eq!(by_digest.tag, None);
        let value = serde_json::to_value(&by_digest).unwrap();
        assert!(value.get("tag").is_none(), "{value}");

        for (state, said) in [
            (SandboxState::Up, "up"),
            (SandboxState::Parked, "parked"),
            (SandboxState::Exited, "exited"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), said);
        }
    }

    /// A `state` this client does not know, as a later server may answer, is told by `running`.
    #[test]
    fn a_state_not_known_here_is_told_by_running() {
        for (running, state) in [(true, SandboxState::Up), (false, SandboxState::Exited)] {
            let read = made(json!({"state": "starting", "running": running}));
            assert_eq!((read.state, read.running), (state, running));
        }
    }

    /// A server before `state` answers `running` alone: up while it runs -- up and parked are
    /// one there -- exited otherwise, and none of the members that came with `state`.
    #[test]
    fn a_sandbox_from_a_server_before_its_state_is_told_by_running() {
        for (running, state) in [(true, SandboxState::Up), (false, SandboxState::Exited)] {
            let value = json!({"id": "s", "image": "sha256:00", "running": running});
            let read: Sandbox = serde_json::from_value(value).unwrap();
            assert_eq!((read.state, read.running), (state, running));
            assert_eq!(
                (read.vcpus, read.memory_mib, read.disk_gib),
                (None, None, None)
            );
            assert_eq!((read.created_at, read.tag), (None, None));
        }
        // And `running` told by `state` from a server that answers it alone.
        let value = json!({"id": "s", "image": "sha256:00", "state": "exited"});
        let read: Sandbox = serde_json::from_value(value).unwrap();
        assert!(!read.running);
    }
}
