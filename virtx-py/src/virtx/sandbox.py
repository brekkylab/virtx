"""Sandboxes: a VM booted from an image, with volumes mounted into it; and the processes run in
one, each a job whose log is its output."""

from __future__ import annotations

import builtins
import sys
from collections.abc import AsyncGenerator, AsyncIterator, Iterable, Mapping
from contextlib import aclosing
from dataclasses import dataclass, field
from datetime import datetime
from enum import Enum
from typing import TYPE_CHECKING, Any, Literal, TypeVar

from ._library import VirtxError, args
from .files import Files
from .image import ImageName, image_name
from .job import LogEntry, StartedJob, Truncated
from .volume import Volume

if TYPE_CHECKING:
    from .client import Client


E = TypeVar("E", bound=Enum)


PortSide = Literal["sandbox", "local"]
"""Which side of a sandbox a port is on: in the sandbox, where connections to it come from
local, or on local, the machine a client forwards it from, where the sandbox's processes reach
it at ``10.0.2.2``."""


@dataclass(frozen=True)
class SandboxPort:
    """A sandbox's port, on either side, as it was made with it, which a ``PortForwarder``
    forwards."""

    port: int

    url: str | None = None
    """For a port in the sandbox, the loopback address a server on this machine has it reached
    at: ``None`` from a server reachable from other machines, and for a port on local."""

    label: str | None = None
    """What it is for, as it was asked for with."""

    on: PortSide = "sandbox"
    """Which side it is on."""

    @classmethod
    def from_dict(cls, value: Mapping[str, Any]) -> SandboxPort:
        return cls(value["port"], value.get("url"), value.get("label"), value.get("on", "sandbox"))


EgressTarget = Literal["host", "domain", "ip", "cidr"]
"""What an ``EgressRule`` matches: one ``host`` by name, a ``domain`` and every name under it, an
``ip`` address, or every address in a ``cidr`` block, such as ``203.0.113.0/24``."""


@dataclass(frozen=True)
class EgressRule:
    """One rule of an ``EgressPolicy``: whether flows to ``value``, a ``target`` of its kind, are
    allowed or denied."""

    effect: Literal["allow", "deny"]
    target: EgressTarget
    value: str

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        return {"effect": self.effect, "target": {self.target: self.value}}


@dataclass(frozen=True)
class EgressPolicy:
    """Which flows to the internet a sandbox's processes may open, held at its VM's gateway, as
    ``create_sandbox`` takes it. With one, its network is default-deny: a flow goes only where an
    allow rule matches and no deny rule does, and an empty policy denies everything. A name
    resolves only where an allowed ``host`` or ``domain`` covers it, and an address it resolved
    to is reached; a bare address only where an allowed ``ip`` or ``cidr`` covers it.
    ``EgressPolicy().allow("domain", "pypi.org").deny("host", "upload.pypi.org")``."""

    rules: tuple[EgressRule, ...] = ()

    def allow(self, target: EgressTarget, value: str) -> EgressPolicy:
        """This policy, flows to ``value`` allowed as well."""
        return EgressPolicy((*self.rules, EgressRule("allow", target, value)))

    def deny(self, target: EgressTarget, value: str) -> EgressPolicy:
        """This policy, flows to ``value`` denied as well, over any rule that allows them."""
        return EgressPolicy((*self.rules, EgressRule("deny", target, value)))

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        return {"rules": [rule.to_dict() for rule in self.rules]}


@dataclass(frozen=True)
class PortSpec:
    """A sandbox's port to make it with, as ``create_sandbox`` takes it: its number, what it is
    for, and its side, ``"sandbox"`` unless it says otherwise. ``ports`` takes a plain ``int`` for
    a port in the sandbox that says nothing more."""

    port: int

    label: str | None = None
    """What it is for, up to 128 characters, answered with it."""

    on: PortSide = "sandbox"
    """Which side it is on."""

    def to_dict(self) -> int | dict[str, Any]:
        """As the wire has it: the number alone for a port in the sandbox that says no more."""
        if self.label is None and self.on == "sandbox":
            return self.port
        written: dict[str, Any] = {"port": self.port}
        if self.on != "sandbox":
            written["on"] = self.on
        if self.label is not None:
            written["label"] = self.label
        return written


@dataclass(frozen=True)
class VolumeMount:
    """Where a volume is mounted in a sandbox, ``path``, and which: a ``Volume`` or its name.
    Without one it is an anonymous volume: a directory of the sandbox's own disk, outside the
    overlay that is its root, which starts empty and goes with the sandbox."""

    path: str
    volume: str | Volume | None = None
    readonly: bool = False

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        if self.volume is None:
            return {"path": self.path, "readonly": self.readonly}
        volume = self.volume.name if isinstance(self.volume, Volume) else self.volume
        return {"volume": volume, "path": self.path, "readonly": self.readonly}


@dataclass(frozen=True)
class SandboxVolume:
    """A named volume mounted into a sandbox, as it was made with it."""

    volume: str
    """Which volume, by name, as ``get_volume`` takes it."""

    path: str
    """Where it appears to processes."""

    readonly: bool = False

    @classmethod
    def from_dict(cls, value: Mapping[str, Any]) -> SandboxVolume:
        return cls(value["volume"], value["path"], value.get("readonly", False))


def create_args(
    image: str | ImageName,
    *,
    name: str | None = None,
    network: bool = True,
    ports: Iterable[int | PortSpec] = (),
    vcpus: int | None = None,
    memory_mib: int | None = None,
    disk_gib: int | None = None,
    gpu: bool | None = None,
    gpu_memory_mib: int | None = None,
    volumes: Iterable[VolumeMount | Mapping[str, Any]] = (),
    abins: Iterable[str] = (),
    egress_policy: EgressPolicy | None = None,
) -> dict[str, Any]:
    """What making a sandbox takes, as the wire has it, without the members left out."""
    request = {
        "image": image_name(image).to_dict(),
        "name": name,
        "network": network,
        "ports": [p.to_dict() if isinstance(p, PortSpec) else p for p in ports],
        "vcpus": vcpus,
        "memory_mib": memory_mib,
        "disk_gib": disk_gib,
        "gpu": gpu,
        "gpu_memory_mib": gpu_memory_mib,
        "volumes": [v.to_dict() if isinstance(v, VolumeMount) else dict(v) for v in volumes],
        "abins": list(abins),
        "egress_policy": egress_policy.to_dict() if egress_policy is not None else None,
    }
    return {key: value for key, value in request.items() if value is not None}


class SandboxState(str, Enum):
    """Where a sandbox's VM is."""

    UP = "up"
    """Its VM runs."""

    PARKED = "parked"
    """Its VM was stopped while nothing used the sandbox, and boots again for the next job or
    request to its files."""

    EXITED = "exited"
    """Its VM ended on its own, or with the sandbox: nothing boots it again."""


@dataclass(frozen=True)
class Sandbox(Files):
    """One sandbox the server holds, and the client that reaches it: what runs processes in it
    and reads and writes its files. Dropping it leaves the sandbox; ``remove`` removes it."""

    client: Client = field(repr=False, compare=False)
    """The client its requests go through."""

    id: str

    name: str | None
    """The name it was made with, which ``find_sandbox`` finds it by."""

    image: str
    """The digest of the image it booted, as ``algorithm:hex``."""

    running: bool
    """Whether it takes processes: ``False`` once its VM has exited, as ``state`` is
    ``EXITED``."""

    state: SandboxState
    """Where its VM is, as it was answered: from an older server that says only ``running``,
    ``UP`` or ``EXITED`` by it."""

    tag: str | None = None
    """The tag it was made by, spelled as it was asked for, as the tag was then, which may point
    at another image since; ``None`` for one made by digest, and from an older server."""

    vcpus: int | None = None
    """How many vCPUs its VM boots with, from its next boot on; ``None`` from an older server."""

    memory_mib: int | None = None
    """Memory its VM boots with, in MiB, from its next boot on; ``None`` from an older server."""

    disk_gib: int | None = None
    """How much it may write over its image, in GiB, as large as its VM next boots with;
    ``None`` from an older server."""

    created_at: datetime | None = None
    """When the server made it, in UTC; ``None`` from an older server."""

    ports: list[SandboxPort] = field(default_factory=list)
    """Its ports, on either side."""

    abins: list[str] = field(default_factory=list)
    """virtx's own programs it has at ``/abin``."""

    volumes: list[SandboxVolume] = field(default_factory=list)
    """The named volumes mounted into it, not its anonymous ones; empty from an older server."""

    error: str | None = None
    """Why it takes nothing but ``remove``, for one its server could not know again after a
    restart."""

    @classmethod
    def from_dict(cls, client: Client, value: Mapping[str, Any]) -> Sandbox:
        return cls(
            client,
            value["id"],
            value.get("name"),
            value["image"],
            value["running"],
            SandboxState(value["state"]),
            tag=value.get("tag"),
            vcpus=value.get("vcpus"),
            memory_mib=value.get("memory_mib"),
            disk_gib=value.get("disk_gib"),
            created_at=_time(value.get("created_at")),
            ports=[SandboxPort.from_dict(port) for port in value.get("ports", ())],
            abins=list(value.get("abins", ())),
            volumes=[SandboxVolume.from_dict(volume) for volume in value.get("volumes", ())],
            error=value.get("error"),
        )

    @property
    def _root(self) -> dict[str, str]:
        return {"sandbox": self.id}

    def exec(
        self,
        cmd: Iterable[str],
        *,
        stdin: bool = False,
        timeout_ms: int | None = None,
        env: Mapping[str, str] | None = None,
        cwd: str | None = None,
    ) -> StartedJob[SandboxJob, SandboxJobEntry]:
        """Run ``cmd`` in it, its stdin open for ``SandboxJob.write_stdin`` if ``stdin``, killed
        after ``timeout_ms`` if one is given, with the variables ``env`` sets on top of the
        sandbox's environment, in ``cwd`` if one is given, made first where it is not there. A
        variable's name that is empty or holds ``=`` or NUL, a value that holds NUL, and a
        ``cwd`` that is empty or holds NUL are refused. Awaited, the job; iterated, its output and
        how it ended, as ``SandboxJob.log``'s; ``complete``, its exit code, as
        ``SandboxJob.complete``'s. Sent when first awaited, iterated or completed, whatever else
        is awaited before: iterated first, the job is started and its log read as one request,
        where the server answers so; awaited first, its log is a second request."""
        request = args(
            sandbox=self.id,
            cmd=list(cmd),
            stdin=stdin or None,
            timeout_ms=timeout_ms,
            env=dict(env) if env else None,
            cwd=cwd,
        )

        async def start() -> SandboxJob:
            output = await self.client._call("virtx_client_exec_sandbox", request)
            return SandboxJob.from_dict(self.client, self.id, output)

        async def run() -> AsyncIterator[SandboxJob | LogEntry[SandboxJobEntry]]:
            async for item in self.client._items("virtx_client_exec_sandbox_log", request):
                if "job" in item:
                    yield SandboxJob.from_dict(self.client, self.id, item["job"])
                elif (entry := sandbox_job_entry(item)) is not None:
                    yield entry

        return StartedJob(start, lambda job: job.log(), run)

    async def jobs(self) -> list[SandboxJob]:
        """Every job in it."""
        items = await self.client._call("virtx_client_list_sandbox_job", args(sandbox=self.id))
        return [SandboxJob.from_dict(self.client, self.id, item) for item in items]

    async def job(self, id: str) -> SandboxJob:
        """The job ``id`` in it."""
        output = await self.client._call(
            "virtx_client_get_sandbox_job", args(sandbox=self.id, job=id)
        )
        return SandboxJob.from_dict(self.client, self.id, output)

    async def resize(
        self,
        *,
        vcpus: int | None = None,
        memory_mib: int | None = None,
        disk_gib: int | None = None,
    ) -> Sandbox:
        """Resize it: its ``vcpus`` and ``memory_mib`` from its VM's next boot on, and its disk
        grown, never shrunk, to ``disk_gib`` as its VM next boots. A VM up and unused is stopped
        for its vCPUs or memory to change, and one in use is refused ``409``; its disk alone
        stops nothing. What is left out stays as it is. Answers it as it is to be, with its
        ``state`` now: one ``UP`` is the size it booted with until it boots again."""
        request = args(id=self.id, vcpus=vcpus, memory_mib=memory_mib, disk_gib=disk_gib)
        output = await self.client._call("virtx_client_resize_sandbox", request)
        return Sandbox.from_dict(self.client, output)

    async def remove(self) -> None:
        """Stop it, end its jobs, and forget it, with everything it wrote outside its named volumes."""
        await self.client._call("virtx_client_remove_sandbox", args(id=self.id))


class SandboxJobKind(str, Enum):
    """What a sandbox job does."""

    EXEC = "exec"


class SandboxJobEndReason(str, Enum):
    """Why a process did not end by itself: the server, or the kernel, killed it, as ``SIGKILL``
    does, its code ``137``. A reason this version does not know is read as the server's string
    itself."""

    TIMEOUT = "timeout"
    """Its ``timeout_ms`` ran out."""

    CANCELLED = "cancelled"
    """Its job was removed while it ran; its sandbox is still there."""

    SANDBOX_DELETED = "sandbox_deleted"
    """Its sandbox was removed under it, and everything it had with it."""

    VM_EXITED = "vm_exited"
    """Its sandbox's VM exited on its own under it."""

    OOM = "oom"
    """Its memory ran out: it, or a process it started, was killed for want of memory."""

    RESTARTED = "restarted"
    """Its server restarted while it ran, keeping its sandbox."""


@dataclass(frozen=True)
class SandboxJob:
    """A process run in a sandbox, as ``Sandbox.exec``, ``Sandbox.jobs`` and ``Sandbox.job``
    answer it, and the client and sandbox that reach it: what signals it, writes to its stdin
    and reads its log. Dropping it leaves the job; ``remove`` removes it."""

    client: Client = field(repr=False, compare=False)
    """The client its requests go through."""

    sandbox_id: str
    """The id of the sandbox it runs in."""

    id: str
    """The job's id, which every request about it names it by, beside its sandbox's."""

    kind: SandboxJobKind

    pid: int
    """Its process's id in the sandbox."""

    cmd: list[str]

    running: bool
    """Whether its process runs still."""

    started_at: datetime
    """When its process started, in UTC."""

    ended_at: datetime | None = None
    """Once it has ended, when, in UTC."""

    code: int | None = None
    """Once it has ended, its exit code."""

    reason: SandboxJobEndReason | str | None = None
    """Once it has ended, why, if it did not end by itself: a ``str`` for a reason this version
    does not know."""

    @classmethod
    def from_dict(cls, client: Client, sandbox_id: str, value: Mapping[str, Any]) -> SandboxJob:
        return cls(
            client,
            sandbox_id,
            value["id"],
            SandboxJobKind(value["kind"]),
            value["pid"],
            list(value["cmd"]),
            value["running"],
            datetime.fromisoformat(value["started_at"]),
            _time(value.get("ended_at")),
            value.get("code"),
            _reason(value),
        )

    def _args(self, **fields: Any) -> bytes:
        return args(sandbox=self.sandbox_id, job=self.id, **fields)

    async def get(self) -> SandboxJob:
        """It as the server has it now."""
        output = await self.client._call("virtx_client_get_sandbox_job", self._args())
        return SandboxJob.from_dict(self.client, self.sandbox_id, output)

    async def signal(self, signal: str) -> None:
        """Send ``signal``, such as ``"SIGTERM"``, to its process and every process it
        started."""
        await self.client._call("virtx_client_signal_sandbox_job", self._args(signal=signal))

    async def write_stdin(self, data: str | None = None, eof: bool = False) -> None:
        """Write ``data`` to its process's stdin, then close it if ``eof``. Returns once it is
        written: await it before the next write, so the writes land in order."""
        await self.client._call(
            "virtx_client_write_sandbox_job_stdin", self._args(data=data, eof=eof or None)
        )

    async def log(
        self, after: int | None = None
    ) -> AsyncGenerator[LogEntry[SandboxJobEntry], None]:
        """Its log, its process's output, from its start or after its ``after``th entry, until
        its ``SandboxJobEnd``. Closing it leaves the job as it is."""
        async for item in self.client._items(
            "virtx_client_sandbox_job_log", self._args(after=after)
        ):
            if (entry := sandbox_job_entry(item)) is not None:
                yield entry

    async def complete(self, print: bool = False) -> int:
        """Follow it to its end, printing what its process writes to stdout and stderr as it
        wrote them if ``print``: its exit code, ``128 + signal`` for one a signal ended."""
        async with aclosing(self.log()) as log:
            async for item in log:
                match item.entry:
                    case Stdout(line) if print:
                        builtins.print(line)
                    case Stderr(line) if print:
                        builtins.print(line, file=sys.stderr)
                    case Truncated() if print:
                        builtins.print(
                            "(the log reached the server's limit; the rest is not kept)",
                            file=sys.stderr,
                        )
                    case SandboxJobEnd(code):
                        return code
        raise VirtxError("the job was removed before it ended", source="job")

    async def remove(self) -> None:
        """Cancel it if it runs, killing its process, and forget it."""
        await self.client._call("virtx_client_remove_sandbox_job", self._args())


@dataclass(frozen=True)
class Stdout:
    """A line the process wrote to stdout."""

    line: str


@dataclass(frozen=True)
class Stderr:
    """A line the process wrote to stderr."""

    line: str


@dataclass(frozen=True)
class SandboxJobEnd:
    """How the process ended, last in its log."""

    code: int

    reason: SandboxJobEndReason | str | None = None
    """Why, if it did not end by itself: a ``str`` for a reason this version does not know."""


def _known(kind: type[E], value: str) -> E | str:
    """``value`` as a member of ``kind``, or as the server said it where this version does not
    know it."""
    try:
        return kind(value)
    except ValueError:
        return value


def _time(value: str | None) -> datetime | None:
    """An RFC 3339 time, if there is one."""
    return None if value is None else datetime.fromisoformat(value)


def _reason(value: Mapping[str, Any]) -> SandboxJobEndReason | str | None:
    """A job's, or its end's, ``reason``, if it has one."""
    reason = value.get("reason")
    return None if reason is None else _known(SandboxJobEndReason, reason)


SandboxJobEntry = Stdout | Stderr | Truncated | SandboxJobEnd
"""An entry of a sandbox job's log."""


def sandbox_job_entry(item: Mapping[str, Any]) -> LogEntry[SandboxJobEntry] | None:
    """An item of ``SandboxJob.log``'s stream, as ``{"id": n, "stdout": "..."}`` and the
    like; ``None`` for an entry of a kind this version does not know, to be passed over."""
    entry: SandboxJobEntry
    if "stdout" in item:
        entry = Stdout(item["stdout"])
    elif "stderr" in item:
        entry = Stderr(item["stderr"])
    elif "truncated" in item:
        entry = Truncated()
    elif "end" in item:
        entry = SandboxJobEnd(item["end"]["code"], _reason(item["end"]))
    else:
        return None
    return LogEntry(item["id"], entry)
