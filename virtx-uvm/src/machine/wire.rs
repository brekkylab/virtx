//! The control channel between a server and each of its machines' processes: `ctrlin`, which
//! the server writes [`CtrlReq`]s into, and `ctrlout`, which it reads [`CtrlResp`]s
//! from -- everything the two say to each other once the process is spawned.
//!
//! The same frames go on between the process and the agent in the guest, over the
//! virtio-console port [`PORT_NAME`]: the process passes the host's on to the agent and the
//! agent's back, so the channel runs end to end. Before any of the host's, the process writes
//! one frame of its own there: the [`MachineInfo`] the agent builds its root from. The agent,
//! built apart, includes this file by path.
//!
//! The I/O channel is two more pipes, `ioin` and `ioout`, which the process wires straight to
//! the virtio-console port [`IO_PORT_NAME`]: the host writes [`IoReq`]s into it and
//! reads a [`IoResp`] for each, in turn, before it sends the next.
//!
//! Each message is one frame: its length as four big-endian bytes, then the message as JSON.
//! The bytes of a file go as a frame of their own ([`send_data`]) after the message they belong
//! to: a [`Write`](IoReq::Write), and a [`Data`](IoResp::Data). A [`Tagged`](IoResp::Tagged)
//! listing likewise has its file digests in the next frame.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// The largest frame either end reads.
pub const MAX_FRAME: usize = 16 << 20;

/// The name of the virtio-console port the channel runs on inside the machine.
pub const PORT_NAME: &str = "virtx-ctrl";

/// The name of the virtio-console port the I/O channel runs on inside the machine.
pub const IO_PORT_NAME: &str = "virtx-io";

/// Prefix of the share tags of named volumes and their sources. The agent also mounts
/// system shares, which have tags of their own.
pub const MOUNT_TAG: &str = "mnt";

/// The most of a file one [`Read`](IoReq::Read) or [`Write`](IoReq::Write)
/// moves.
pub const MAX_DATA: usize = 1 << 20;

/// What the machine's process tells the agent first, before anything of the host's: the root to
/// build. The overlay of the two disks, what is mounted over it in this order, and where the
/// guest stands in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineInfo {
    /// The read-only disk under the overlay, and the filesystem on it.
    pub lower_device: String,
    pub lower_fstype: String,
    /// The writable disk over it, and the filesystem on it.
    pub upper_device: String,
    pub upper_fstype: String,
    /// What is mounted over the overlay, in the order it is.
    pub mounts: Vec<Mount>,
    /// This sandbox has booted successfully before, so a job can have blocked a mount point.
    #[serde(default)]
    pub reopening: bool,
    /// For a kept sandbox made before mount paths were checked, accept unchanged image
    /// aliases as its volume paths.
    #[serde(default)]
    pub legacy_mount_paths: bool,
    /// The guest's network interface, on a machine with one.
    pub network: Option<GuestNetwork>,
    /// Where the agent, and so every command, stands: made where the root has no such
    /// directory, and the root in its place where it cannot be made.
    pub workdir: String,
    /// Randomness from the host the guest's pool is seeded with before anything else runs: a
    /// machine restored from a snapshot has the pool of every other restored from it.
    #[serde(default)]
    pub seed: Vec<u8>,
    /// The host's wall clock as the info is sent, seconds and nanoseconds since the epoch, which
    /// the guest's is set to: a restored machine's clock is the snapshot's.
    #[serde(default)]
    pub now: Option<(i64, u32)>,
}

/// One mount over the overlay, at `at`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Mount {
    /// A share and the index of the volume it belongs to, absent for the system shares.
    Share {
        tag: String,
        at: String,
        volume: Option<usize>,
    },
    /// The directory `dir` among the upper disk's volumes, beside the overlay's own
    /// directories and outside them: an anonymous volume, on the disk's own filesystem. Made
    /// where the disk has none, with the mode and owner of what the root has at `at`.
    Disk {
        dir: String,
        at: String,
        volume: usize,
    },
}

/// What the agent makes of the guest's virtio-net interface: its address on the link to this
/// host and the way off it, on v4 and v6, and the resolver `/etc/resolv.conf` names -- `None` leaves the image's
/// file as it is. Its loopback is reached over the link too, which is where a published port's
/// connections arrive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestNetwork {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub address_v6: Ipv6Addr,
    pub prefix_v6: u8,
    pub gateway_v6: Ipv6Addr,
    pub mtu: u32,
    pub nameserver: Option<Ipv4Addr>,
}

/// What the host tells the machine's process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CtrlReq {
    /// Run `cmd` in the guest, beside whatever else runs there. Answered with
    /// [`Started`](CtrlResp::Started) before the next `Exec` is, so the host that waits for
    /// it before sending another knows which it answers.
    Exec {
        cmd: Vec<String>,
        /// Its stdin a pipe, written with [`Stdin`](CtrlReq::Stdin): empty if not.
        #[serde(default)]
        stdin: bool,
        /// Variables set for it on top of the guest's environment, each name to its value.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        /// Its working directory, made first where it is not there; the guest's default when
        /// unset.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// Send `signal` to the process `id` and everything it started. Numbered as the guest's
    /// Linux numbers it, which is not every host's: `SIGUSR1` is 10 there and 30 on macOS. Not
    /// answered: what the process does with it, its [`Exited`](CtrlResp::Exited) says.
    Signal { id: u32, signal: i32 },
    /// Put what the guest has written on its disks, answer [`ShutdownSynced`](CtrlResp::ShutdownSynced)
    /// and end the machine.
    Shutdown,
    /// Write `data` to the stdin of the process `id`, one [`Exec`](CtrlReq::Exec) started with
    /// it, closed after if `eof`. Answered with a [`Written`](CtrlResp::Written) carrying `seq`
    /// once it is in the process's stdin -- which takes a pipe's worth before the process reads
    /// any -- or never will be: a process that does not read it holds up none but whoever writes
    /// to it.
    Stdin {
        id: u32,
        seq: u64,
        data: String,
        #[serde(default)]
        eof: bool,
    },
    /// Put what the guest has written on its disks, as they are about to be copied, and say so
    /// with [`Synced`](CtrlResp::Synced).
    Sync,
    /// Answered with [`Pong`](CtrlResp::Pong), from the machine's process to the agent: how it
    /// hears a guest that is up. The host never sends it.
    Ping,
    /// Has the agent say the guest's memory, [`Memory`](CtrlResp::Memory), every second from
    /// now on: from the machine's process, once, as its samples (`crate::usage`) start. The
    /// host never sends it.
    Memory,
}

/// What the machine's process tells the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CtrlResp {
    /// The agent is up and waits for its [`MachineInfo`]: everything before is the same for
    /// every machine of one shape, which is where a snapshot of it is taken. Not passed on.
    Waiting,
    /// A volume would follow a link or cover another mount in the guest's tree.
    MountRefused {
        volume: usize,
        at: String,
        symlink: bool,
    },
    /// The machine has booted and the guest takes commands, with where on this host's loopback
    /// each published guest port is reached. Once per machine.
    Ready(Vec<(u16, SocketAddr)>),
    /// The answer to the last [`Exec`](CtrlReq::Exec): the guest's pid of the process it
    /// started, the `id` everything said of it after is under, or why it could not be started.
    Started(std::result::Result<u32, String>),
    /// A line the process `id` wrote to its stdout, without its newline.
    Stdout { id: u32, line: String },
    /// A line the process `id` wrote to its stderr, without its newline.
    Stderr { id: u32, line: String },
    /// The process `id` ended with `code`; `128 + signal` for one a signal ended. `oom` where
    /// it ended `137` and its memory ran out: the kernel's OOM killer killed a process of its
    /// command's cgroup, or the agent killed the cgroup, out of memory and thrashing at its
    /// limit. The last thing said of it.
    Exited {
        id: u32,
        code: i32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        oom: bool,
    },
    /// What the guest had written is on its disks, as the last [`Sync`](CtrlReq::Sync) asked.
    Synced,
    /// The shutdown sync is done. Only the machine's process hears this, before the reboot.
    ShutdownSynced,
    /// A record of the machine process's `log`: whatever any Rust code in it -- libkrun, or
    /// this crate -- logs through the `log` facade, which `boot` points at `ctrlout`, under the
    /// `target` it was logged under, empty in a record that carries none. Among it are the
    /// guest's console, which libkrun logs under `init_or_kernel`, and why the machine could not
    /// be built or broke, logged as an error as the process's last words -- so a process that
    /// ends before [`Ready`](CtrlResp::Ready) has said why here.
    Log {
        level: String,
        #[serde(default)]
        target: String,
        message: String,
    },
    /// The answer to the [`Stdin`](CtrlReq::Stdin) `seq` to the process `id`: how many `bytes`
    /// of its `data` went in, and what became of it.
    Written {
        id: u32,
        seq: u64,
        bytes: u64,
        taken: Taken,
    },
    /// The agent's answer to a [`Ping`](CtrlReq::Ping), which the machine's process keeps.
    Pong,
    /// The guest's memory as its kernel counts it, in bytes, said every second once asked
    /// ([`Memory`](CtrlReq::Memory)): all there is (`MemTotal`), and what is used of it
    /// (`MemTotal` less `MemAvailable`). Kept by the machine's process.
    Memory { total: u64, used: u64 },
    /// What the embedder's code in the machine's process told its server: said by the
    /// machine's process, never by the agent.
    Told(serde_json::Value),
    /// What the machine's process measured of itself over a window, where its server asked
    /// (`MachineConfig::samples`): said by the machine's process, never by the agent: one the
    /// agent says goes no further.
    Sampled(Sample),
}

/// What a machine's process measured of itself over a window (`crate::usage`): the time the
/// guest's vCPUs ran in it and waited for a host CPU, the memory the process held, and the memory
/// the guest used as its agent said it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// When the window ended: milliseconds since the epoch, by the host's wall clock.
    pub at_ms: u64,
    /// How long the window was, in milliseconds: about what the server chose
    /// (`usage::watch`), longer where the process was stopped meanwhile or could not read its
    /// host as the window was to end, which it then does at the next second it can.
    pub window_ms: u64,
    /// The time the vCPUs ran in it, summed over them, in nanoseconds: `window_ms` in
    /// nanoseconds times the vCPUs where each ran all of it.
    pub cpu_ns: u64,
    /// The most the vCPUs ran, summed over them, in any one second of it, in nanoseconds: the
    /// busiest second, which the window's sum averages away. Seconds its host could not be read
    /// in count as their average.
    pub cpu_peak_ns: u64,
    /// The time the vCPUs were ready to run in it but had no host CPU, summed over them, in
    /// nanoseconds, which `cpu_ns` does not show: kept from them by the host's other threads, the
    /// machine's own and its other vCPUs among them, or by a CPU limit on its process. None where
    /// the host does not count it, on macOS and on a Linux kernel that keeps no schedstat.
    pub cpu_waited_ns: Option<u64>,
    /// The memory the process held on the host as it ended, in bytes: the guest's as far as the
    /// guest has touched it, its page cache among it, and libkrun's own.
    pub memory: u64,
    /// The most memory the process held at once in it, in bytes: never less than `memory`. On
    /// macOS, where it held no more in it than it ever had before, the most at any of its seconds.
    pub memory_peak: u64,
    /// The memory the guest used, as its agent says it every second: none where it has said
    /// nothing in the last two seconds of it. It is the guest's to say, so a guest can make it up.
    pub guest: Option<GuestMemory>,
}

/// The guest's memory as its own kernel counts it, in bytes: what its programs and its kernel
/// hold, without the page cache and the other caches the kernel gives back for them, which the
/// machine's process holds on the host all the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestMemory {
    /// All there is: `/proc/meminfo`'s `MemTotal`, never more than the machine was given.
    pub total: u64,
    /// What was used, `MemTotal` less `MemAvailable`, as the agent last said it: never more than
    /// `total`, whatever the agent said.
    pub used: u64,
    /// The most used the agent said in the window, or `used` where it said nothing new in it:
    /// never less than `used`, nor more than `total`.
    pub used_peak: u64,
}

/// What became of a [`Stdin`](CtrlReq::Stdin) write, in its [`Written`](CtrlResp::Written).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Taken {
    /// All of its `data` is in the process's stdin. An empty `data` is, while the stdin still
    /// has a reader.
    Whole,
    /// The stdin is gone -- its reader closed it, or the process ended -- with `bytes` of it in:
    /// nothing more will be.
    Closed,
    /// None of it taken: the agent already holds as many writes to that stdin as it holds. The
    /// stdin is as it was, `eof` and all, and takes it once its process reads.
    Full,
}

/// What the host asks of the guest's files on the I/O channel, each answered with a
/// [`IoResp`]: what it says, or [`Failed`](IoResp::Failed). Each path is
/// absolute, as the guest's processes spell it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IoReq {
    /// What `path` is: [`IoResp::Meta`].
    Stat {
        path: String,
        #[serde(default)]
        tag: bool,
    },
    /// The entries of the directory `path`, each by its name: [`IoResp::Entries`] or [`IoResp::Tagged`].
    ReadDir {
        path: String,
        #[serde(default)]
        tag: bool,
    },
    /// Up to `len` bytes of `path` from `offset`, and never more than [`MAX_DATA`]:
    /// [`IoResp::Data`].
    Read { path: String, offset: u64, len: u64 },
    /// The bytes that follow written at `offset` in `path`, made if it is not there; without
    /// an offset the file is those bytes and nothing else. [`IoResp::Done`].
    Write { path: String, offset: Option<u64> },
    /// The directory `path`, whose parent is there. [`IoResp::Done`].
    CreateDir { path: String },
    /// `path` gone: a file, or a directory with everything in it. [`IoResp::Done`].
    Remove { path: String },
    /// `from` moved to `to`, over whatever is there. With `keep`, a file at `to` gives `from`
    /// its mode and owner first, so a file written whole beside it keeps what it was.
    /// [`IoResp::Done`].
    Rename {
        from: String,
        to: String,
        keep: bool,
    },
    /// The file `from` copied to `to`, over whatever is there. [`IoResp::Done`].
    Copy { from: String, to: String },
}

/// What the agent answers a [`IoReq`] with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IoResp {
    Meta(IoMeta),
    Entries(Vec<(String, IoMeta)>),
    /// Like Entries, with one SHA-256 digest per regular file, in order, in the next frame.
    Tagged(Vec<(String, IoMeta)>),
    /// What was read, in the frame that follows.
    Data,
    Done,
    /// Why it did not do what it was asked.
    Failed(IoFailure),
}

/// What a file or a directory is. Nothing else is shown: a link, a device or a pipe is not
/// there as far as the I/O channel says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IoMeta {
    pub is_dir: bool,
    pub len: u64,
    /// When it was last modified, since the Unix epoch.
    pub modified: Option<Duration>,
    /// A regular file's content tag when requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<[u8; 32]>,
}

/// Why the guest did not do what it was asked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IoFailure {
    NotFound,
    Exists,
    /// What a path leads through is not a directory.
    NotADirectory,
    /// A file was asked for and a directory is there.
    IsADirectory,
    /// The guest will not have it: its permissions, a read-only mount, or a path the channel
    /// does not show.
    Forbidden,
    Full,
    Other(String),
}

/// Write `message` as one frame.
pub fn send(out: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    send_all(out, std::slice::from_ref(message))
}

/// `messages`, a frame each, handed to `out` as one buffer: fewer writes than a frame each,
/// where a write is a machine's exit to its host.
pub fn send_all<M: Serialize>(out: &mut impl Write, messages: &[M]) -> io::Result<()> {
    let mut frames = Vec::new();
    for message in messages {
        let message = serde_json::to_vec(message).map_err(io::Error::other)?;
        let length = u32::try_from(message.len()).map_err(io::Error::other)?;
        frames.extend_from_slice(&length.to_be_bytes());
        frames.extend_from_slice(&message);
    }
    out.write_all(&frames)?;
    out.flush()
}

/// The next frame's message; `None` at the end of the channel, between frames.
pub fn recv<M: DeserializeOwned>(input: &mut impl Read) -> io::Result<Option<M>> {
    let mut length = [0; 4];
    match input.read_exact(&mut length) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut message = vec![0; frame_length(length)?];
    input.read_exact(&mut message)?;
    decode(&message).map(Some)
}

/// Write `data` as one frame, as it is.
pub fn send_data(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let length = u32::try_from(data.len()).map_err(io::Error::other)?;
    out.write_all(&length.to_be_bytes())?;
    out.write_all(data)?;
    out.flush()
}

/// The next frame, as it is: the bytes [`send_data`] wrote.
pub fn recv_data(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let mut data = vec![0; frame_length(length)?];
    input.read_exact(&mut data)?;
    Ok(data)
}

fn frame_length(length: [u8; 4]) -> io::Result<usize> {
    let length = u32::from_be_bytes(length) as usize;
    match length <= MAX_FRAME {
        true => Ok(length),
        false => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a frame of {length} bytes is past the {MAX_FRAME} this reads"),
        )),
    }
}

fn decode<M: DeserializeOwned>(message: &[u8]) -> io::Result<M> {
    serde_json::from_slice(message).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_comes_out_as_it_went_in() {
        let sent = [
            CtrlResp::Ready(vec![(80, "127.0.0.1:49152".parse().unwrap())]),
            CtrlResp::Stdout {
                id: 0,
                line: "hello".into(),
            },
            CtrlResp::Log {
                level: "ERROR".into(),
                target: "virtx_uvm".into(),
                message: "no".into(),
            },
        ];
        let mut wire = Vec::new();
        for message in &sent {
            send(&mut wire, message).unwrap();
        }
        let mut input = &wire[..];
        for message in &sent {
            assert_eq!(
                recv::<CtrlResp>(&mut input).unwrap().as_ref(),
                Some(message)
            );
        }
        assert_eq!(recv::<CtrlResp>(&mut input).unwrap(), None);
    }

    #[test]
    fn a_log_record_without_a_target_is_read_under_none() {
        let record = br#"{"Log":{"level":"ERROR","message":"no"}}"#;
        let expected = CtrlResp::Log {
            level: "ERROR".into(),
            target: String::new(),
            message: "no".into(),
        };
        assert_eq!(decode::<CtrlResp>(record).unwrap(), expected);
    }

    #[test]
    fn a_file_s_bytes_follow_their_message_as_they_are() {
        let write = IoReq::Write {
            path: "/a b".into(),
            offset: Some(3),
        };
        let mut wire = Vec::new();
        send(&mut wire, &write).unwrap();
        send_data(&mut wire, b"\0\xffbytes").unwrap();
        let mut input = &wire[..];
        assert_eq!(recv::<IoReq>(&mut input).unwrap(), Some(write));
        assert_eq!(recv_data(&mut input).unwrap(), b"\0\xffbytes");
        assert!(recv_data(&mut input).is_err());
    }
}
