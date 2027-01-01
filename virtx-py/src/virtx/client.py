"""The client: a ``VirtxClient*`` held, and each request of ``virtx.h`` as a method."""

from __future__ import annotations

import atexit
import ctypes
import json
import os
import weakref
from collections.abc import AsyncGenerator, AsyncIterator, Callable, Iterable, Mapping
from dataclasses import dataclass
from typing import Any, Generic, Self, TypeVar

from ._library import OK, Library, VirtxError, _Bytes, library
from ._library import args as _args
from .image import (
    BearerAuth,
    ImageDownloadOutput,
    ImageJob,
    ImageJobEntry,
    ImageListOutputItem,
    ImageName,
    ImagePruneOutput,
    ImageUploadOutput,
    Recipe,
    RegistryAuth,
)
from .job import StartedJob
from .package import Package, PackageAccess, PackageLimits
from .project import Project
from .sandbox import EgressPolicy, PortSpec, Sandbox, VolumeMount, create_args
from .volume import Volume

T = TypeVar("T")
C = TypeVar("C")


@dataclass(frozen=True)
class Progress(Generic[C]):
    """A notification about a request: how far it has got, what that will reach when known, and
    its ``content``, if it sent one, such as a line of its log."""

    progress: int
    total: int | None = None
    content: C | None = None


@dataclass(frozen=True)
class Output(Generic[T]):
    """What a request answered, after its progress."""

    value: T


Event = Output[T] | Progress[C]


def _event(item: Mapping[str, Any], output: Callable[[Any], T]) -> Event[T, Any]:
    if "progress" in item:
        progress = item["progress"]
        return Progress(progress["progress"], progress.get("total"), progress.get("content"))
    return Output(output(item["output"]))


@dataclass(frozen=True)
class CommandAuth:
    """The token ``program`` with ``args`` prints, sent as ``Authorization: Bearer <token>``:
    a token alone, or ``{"token": ..., "expires_in": <seconds>}``. It is run for the first
    request, and again when its token is a minute from running out or the server refuses it:
    a person's short-lived token, as ``virtx token --json`` prints it."""

    program: str
    args: tuple[str, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        return {"type": "command", "program": self.program, "args": list(self.args)}


Auth = BearerAuth | CommandAuth
"""The credentials a server wants with every request."""


def _auth_bytes(auth: Auth | None) -> bytes:
    """``auth`` as ``virtx_client_connect`` takes it: JSON, or nothing for none."""
    return b"" if auth is None else json.dumps(auth.to_dict()).encode()


# Every client not yet closed, closed at exit: a hold left to the interpreter's teardown would
# end its session after the waker's callbacks can still run.
_open: weakref.WeakSet[Client] = weakref.WeakSet()


@atexit.register
def _close_all() -> None:
    for client in list(_open):
        client.close()


async def ensure_virtx() -> str:
    """Fetch ``virtx-stdio``, the server of the library's version, into this host's cache if it
    is not there, and give its path: what ``Client.spawn()`` without a program starts.

    The server is kept one directory per version, so a library that is upgraded fetches its
    own. ``$VIRTX_STDIO`` names a server to use as it is; ``$VIRTX_STDIO_VERSION`` another
    version; ``$VIRTX_DIST_URL`` where releases are fetched from; ``$VIRTX_HOME`` the cache.
    """
    lib = library()
    return await lib.answer(lib.virtx_ensure_virtx())


class Client:
    """A client of one server, over stdio or HTTP, made by ``libvirtx_core``.

    Each method is a coroutine, or an async iterator for a request that streams: a job's log,
    or the progress of a download or upload. One that starts a job answers a ``StartedJob``,
    both.
    Holds of one session are counted: ``clone`` takes another, ``close`` lets this one go, and
    the session ends with the last, which answers every request still waiting with an error.
    """

    def __init__(self, raw: int, lib: Library) -> None:
        self._raw: int | None = raw
        self._lib = lib
        _open.add(self)

    @classmethod
    def spawn(cls, program: str | None = None, args: Iterable[str] = ()) -> Client:
        """Start ``program`` with ``args`` as the server, and talk to it over its stdin and
        stdout. Without ``program``, the server is ``virtx-stdio`` of this library's version,
        fetched first if this host has none -- blocking for the fetch; ``ensure_virtx`` does
        that fetch alone, on the event loop."""
        lib = library()
        if program is None:
            # `Library.wait` returns `Any`, which narrows nothing; the fetched path is a str.
            fetched: str = lib.wait(lib.virtx_ensure_virtx())
            program = fetched
        argv = [arg.encode() for arg in args]
        array = (ctypes.c_char_p * len(argv))(*argv)
        raw = ctypes.c_void_p()
        error = _Bytes()
        status = lib.virtx_client_spawn(
            program.encode(),
            array,
            len(argv),
            ctypes.byref(raw),
            ctypes.byref(error),
        )
        return cls._opened(lib, status, raw, error)

    @classmethod
    def connect(
        cls,
        url: str,
        auth: Auth | None = None,
        project: str | None = None,
    ) -> Client:
        """Reach the server at ``url``, its base ``http`` or ``https`` URL, sending ``auth``, the
        credentials it wants, and ``project``, the project every request is in (the user's own
        without one), with every request. Refused when a token would go in the clear: over
        ``http`` to any host but this machine."""
        lib = library()
        auth_json = _auth_bytes(auth)
        raw = ctypes.c_void_p()
        error = _Bytes()
        status = lib.virtx_client_connect(
            url.encode(),
            auth_json,
            len(auth_json),
            ctypes.byref(raw),
            ctypes.byref(error),
        )
        client = cls._opened(lib, status, raw, error)
        try:
            client.set_project(project)
        except BaseException:
            client.close()
            raise
        return client

    def set_auth(self, auth: Auth | None) -> None:
        """Send ``auth`` with every request from now on, in place of what was given at
        ``connect``: a new token, when the server's are short-lived. A forwarder already open
        sends it with its next connection. Over stdio, where none is sent, nothing changes.
        Refused as at ``connect``, the auth unchanged."""
        auth_json = _auth_bytes(auth)
        error = _Bytes()
        status = self._lib.virtx_client_set_auth(
            self._held(), auth_json, len(auth_json), ctypes.byref(error)
        )
        if status != OK:
            self._lib.take(status, error)

    def set_project(self, project: str | None) -> None:
        """Name ``project`` in every request from now on, over either transport. With ``None``,
        none is named, for the user's own project. A name no header carries raises, the project
        unchanged."""
        error = _Bytes()
        status = self._lib.virtx_client_set_project(
            self._held(), None if project is None else project.encode(), ctypes.byref(error)
        )
        if status != OK:
            self._lib.take(status, error)

    @classmethod
    def _opened(cls, lib: Library, status: int, raw: ctypes.c_void_p, error: _Bytes) -> Client:
        if status == OK and raw.value:
            return cls(raw.value, lib)
        lib.take(status, error)
        raise VirtxError(f"unknown status {status}")

    @classmethod
    def from_raw(cls, raw: int) -> Client:
        """Take over one hold of the ``VirtxClient*`` ``raw``, as ``into_raw`` or C's
        ``virtx_client_retain`` gave it, made by the library this process opened."""
        return cls(raw, library())

    def as_raw(self) -> int:
        """The ``VirtxClient*`` this holds, still held by it."""
        return self._held()

    def into_raw(self) -> int:
        """Give up this hold of the ``VirtxClient*``, for whoever takes the pointer to release.
        This client is closed after."""
        raw = self._held()
        self._raw = None
        _open.discard(self)
        return raw

    def clone(self) -> Client:
        """Another hold of the same session."""
        raw = self._held()
        self._lib.virtx_client_retain(raw)
        return Client(raw, self._lib)

    def close(self) -> None:
        """Let go of this hold; the last ends the session, blocking until it has. Closing twice
        does nothing."""
        raw = self._let_go()
        if raw is not None:
            self._lib.wait(self._lib.virtx_client_release(raw))

    async def aclose(self) -> None:
        """``close``, awaited on the event loop."""
        raw = self._let_go()
        if raw is not None:
            await self._lib.answer(self._lib.virtx_client_release(raw))

    def _let_go(self) -> int | None:
        raw, self._raw = self._raw, None
        _open.discard(self)
        return raw

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *exc: object) -> None:
        await self.aclose()

    def __del__(self) -> None:
        if getattr(self, "_raw", None) is not None:
            self.close()

    def _held(self) -> int:
        if self._raw is None:
            raise VirtxError("the client is closed")
        return self._raw

    async def _call(self, name: str, args: bytes | None = None, *, raw: bool = False) -> Any:
        start = getattr(self._lib, name)
        held = self._held()
        handle = start(held) if args is None else start(held, args, len(args))
        return await self._lib.answer(handle, raw)

    def _items(self, name: str, args: bytes) -> AsyncIterator[Any]:
        handle = getattr(self._lib, name)(self._held(), args, len(args))
        return self._lib.items(handle)

    async def _events(
        self, name: str, args: bytes, output: Callable[[Any], T]
    ) -> AsyncGenerator[Event[T, Any], None]:
        async for item in self._items(name, args):
            yield _event(item, output)

    def _image_job(self, name: str, args: bytes) -> StartedJob[ImageJob, ImageJobEntry]:
        async def start() -> ImageJob:
            return ImageJob.from_dict(self, await self._call(name, args))

        return StartedJob(start, lambda job: job.log())

    def build_image(
        self,
        recipe: Recipe | Mapping[str, Any],
        reference: str,
        *,
        secrets: Mapping[str, str] | None = None,
    ) -> StartedJob[ImageJob, ImageJobEntry]:
        """Build ``recipe``, to point ``reference`` at what it builds: awaited, the job;
        iterated, its log, as ``ImageJob.log``'s; ``complete``, its digest, as
        ``ImageJob.complete``'s. Sent when first awaited, iterated or completed."""
        recipe = recipe.to_dict() if isinstance(recipe, Recipe) else recipe
        return self._image_job(
            "virtx_client_build_image",
            _args(recipe=recipe, reference=reference, secrets=dict(secrets) if secrets else None),
        )

    def pull_image(
        self, reference: str, auth: RegistryAuth | None = None
    ) -> StartedJob[ImageJob, ImageJobEntry]:
        """Pull ``reference`` from its registry, to point it at what it pulls; without ``auth``
        the server pulls anonymously. Awaited, the job; iterated, its log, as
        ``ImageJob.log``'s; ``complete``, its digest, as ``ImageJob.complete``'s. Sent when first
        awaited, iterated or completed."""
        return self._image_job(
            "virtx_client_pull_image", _args(reference=reference, auth=auth and auth.to_dict())
        )

    def push_image(
        self, reference: str, auth: RegistryAuth | None = None
    ) -> StartedJob[ImageJob, ImageJobEntry]:
        """Push the image ``reference`` points at to the registry ``reference`` names; without
        ``auth`` the server pushes anonymously. Awaited, the job; iterated, its log, as
        ``ImageJob.log``'s; ``complete``, its digest, as ``ImageJob.complete``'s. Sent when first
        awaited, iterated or completed."""
        return self._image_job(
            "virtx_client_push_image", _args(reference=reference, auth=auth and auth.to_dict())
        )

    async def list_image_job(self) -> list[ImageJob]:
        """Every image job the server holds."""
        items = await self._call("virtx_client_list_image_job")
        return [ImageJob.from_dict(self, item) for item in items]

    async def get_image_job(self, id: str) -> ImageJob:
        """The image job ``id``."""
        output = await self._call("virtx_client_get_image_job", _args(id=id))
        return ImageJob.from_dict(self, output)

    async def list_image(self) -> list[ImageListOutputItem]:
        """Every tag on the server's images, as ``name:tag``, with the digest it points at."""
        items = await self._call("virtx_client_list_image")
        return [ImageListOutputItem.from_dict(item) for item in items]

    async def tag_image(self, source: str, target: str) -> None:
        """Point the tag ``target`` (``name:tag``) at the image ``source`` names (``name:tag`` or
        ``name@algorithm:hex``), moving it if it is in use."""
        await self._call("virtx_client_tag_image", _args(source=source, target=target))

    async def untag_image(self, reference: str) -> None:
        """Remove the tag ``reference`` (``name:tag``), leaving the image it points at. The last
        tag of an image a sandbox or a build uses is refused ``409``, and kept."""
        await self._call("virtx_client_untag_image", _args(reference=reference))

    async def remove_image(self, reference: str) -> None:
        """Remove the image ``reference`` names (``name:tag`` or ``name@algorithm:hex``), and
        every tag on it in that name. An image a sandbox or a build uses is refused ``409``, with
        nothing removed."""
        await self._call("virtx_client_remove_image", _args(reference=reference))

    def download_image(
        self, reference: str, path: str | os.PathLike[str]
    ) -> AsyncGenerator[Event[ImageDownloadOutput, str], None]:
        """Write the image ``reference`` names to ``path``, as an OCI image layout in a tar
        archive, replacing what is there once all of it is written. Its events are a line of log
        a blob, then what it wrote."""
        return self._events(
            "virtx_client_download_image",
            _args(reference=reference, path=os.fspath(path)),
            ImageDownloadOutput.from_dict,
        )

    def upload_image(
        self, path: str | os.PathLike[str], reference: str
    ) -> AsyncGenerator[Event[ImageUploadOutput, str], None]:
        """Upload the image in the OCI image layout archive at ``path``, and point the tag
        ``reference`` (``name:tag``) at it: the archive's only image, or the one it names by that
        tag. Its events are a line of log a blob, then what it uploaded."""
        return self._events(
            "virtx_client_upload_image",
            _args(path=os.fspath(path), reference=reference),
            ImageUploadOutput.from_dict,
        )

    async def prune_image(self) -> ImagePruneOutput:
        """Delete each image no tag points at and no sandbox uses, and what only such images
        held."""
        return ImagePruneOutput.from_dict(await self._call("virtx_client_prune_image"))

    async def list_project(self) -> list[Project]:
        """Every project the client has a role in."""
        items = await self._call("virtx_client_list_project")
        return [Project.from_dict(self, item) for item in items]

    async def create_project(self, name: str) -> Project:
        """Make the project ``name``, the client its owner."""
        output = await self._call("virtx_client_create_project", _args(name=name))
        return Project.from_dict(self, output)

    async def get_project(self, name: str) -> Project:
        """The project ``name`` names -- a project of the user's by name, or any by its id --
        with the client's role in it."""
        output = await self._call("virtx_client_get_project", _args(name=name))
        return Project.from_dict(self, output)

    async def list_volume(self) -> list[Volume]:
        """Every volume the server holds."""
        items = await self._call("virtx_client_list_volume")
        return [Volume.from_dict(self, item) for item in items]

    async def create_volume(self, name: str | None = None) -> Volume:
        """Keep a new, empty volume under ``name``; without one the server picks it."""
        output = await self._call("virtx_client_create_volume", _args(name=name))
        return Volume.from_dict(self, output)

    async def get_volume(self, name: str) -> Volume:
        """The volume ``name``."""
        output = await self._call("virtx_client_get_volume", _args(name=name))
        return Volume.from_dict(self, output)

    async def list_package(self) -> list[Package]:
        """Every package in the project."""
        items = await self._call("virtx_client_list_package")
        return [Package.from_dict(self, item) for item in items]

    async def put_package(
        self,
        name: str,
        image: str | ImageName,
        *,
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
        max: Mapping[str, int] | None = None,
        access: Iterable[PackageAccess] = (),
        origins: Iterable[str] = (),
        limits: PackageLimits | None = None,
    ) -> Package:
        """Keep the package ``name``, made or replaced in whole: each sandbox made of it made of
        ``image`` as ``create_sandbox`` makes one with the rest, but a name, which each is given
        as it is made. ``max`` is how large one its access let in may resize theirs, as
        ``{"vcpus": n, "memory_mib": n, "disk_gib": n}``; ``access`` who beside the project's
        members may make one, each a ``JwtAccess``, with which its named volumes are
        mounted read-only; ``origins`` the web pages they may do so from, and reach it from; and
        ``limits`` how many of theirs may live at once. The image and the named volumes have to
        be on the server already."""
        sandbox = create_args(
            image,
            network=network,
            ports=ports,
            vcpus=vcpus,
            memory_mib=memory_mib,
            disk_gib=disk_gib,
            gpu=gpu,
            gpu_memory_mib=gpu_memory_mib,
            volumes=volumes,
            abins=abins,
            egress_policy=egress_policy,
        )
        package = {
            "sandbox": sandbox,
            "max": dict(max) if max is not None else None,
            "access": [way.to_dict() for way in access],
            "origins": list(origins),
            "limits": limits.to_dict() if limits is not None else None,
        }
        request = _args(name=name, args={k: v for k, v in package.items() if v is not None})
        return Package.from_dict(self, await self._call("virtx_client_put_package", request))

    async def get_package(self, package: str) -> Package:
        """The package ``package`` names: by its id, or its name in the project."""
        output = await self._call("virtx_client_get_package", _args(package=package))
        return Package.from_dict(self, output)

    async def create_package_sandbox(
        self, package: str, *, name: str | None = None, ports: Iterable[PortSpec] = ()
    ) -> Sandbox:
        """Make a sandbox of the package ``package`` names, by its id or its name, named ``name``
        where one is given, with ``ports`` on local, each ``on="local"``, beside those the
        package gives it in the sandbox."""
        request = _args(package=package, name=name, ports=[p.to_dict() for p in ports] or None)
        output = await self._call("virtx_client_create_package_sandbox", request)
        return Sandbox.from_dict(self, output)

    async def list_package_sandbox(self, package: str) -> list[Sandbox]:
        """The sandboxes made of the package ``package`` names that this client's credentials
        made: a member's, every one; one its access let in, those of the same issuer and subject.
        A server over stdio answers none of this."""
        items = await self._call("virtx_client_list_package_sandbox", _args(package=package))
        return [Sandbox.from_dict(self, item) for item in items]

    async def list_sandbox(self) -> list[Sandbox]:
        """Every sandbox the server holds."""
        items = await self._call("virtx_client_list_sandbox")
        return [Sandbox.from_dict(self, item) for item in items]

    async def create_sandbox(
        self,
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
    ) -> Sandbox:
        """Make a sandbox of ``image``, with ``volumes`` mounted into it, each a ``VolumeMount``,
        and virtx's programs named in ``abins`` at ``/abin``, each with its ``SKILL.md`` at
        ``/abin/skills/{name}/``. ``ports`` are its TCP ports, each a number for one in it, or a
        ``PortSpec`` to say its side and what it is for: one in it is opened in it, reserved as it
        is made, and one ``on="local"`` is reached by its processes at ``10.0.2.2``, with or
        without a ``network``. Each is answered a ``SandboxPort`` and forwarded with
        ``PortForwarder.open``. ``egress_policy`` holds its flows to the internet to an
        ``EgressPolicy``, at its VM's gateway; with ``network=False`` it is refused with ``400``.
        Whatever is left out the server picks. ``disk_gib`` is how much it may write over its
        image, in GiB, at most 1024, which goes with it. ``name`` finds it again with
        ``find_sandbox``, rather than keeping its id: letters, digits, ``.``, ``_`` and ``-``, not
        starting with ``.`` or ``-``, at most 128, or it is refused with ``400``; one another
        sandbox has is refused with ``409``.

        ``image`` has to be on the server already, pulled or built: this does not pull it, and a
        tag the server has no image by is refused with ``404``."""
        request = create_args(
            image,
            name=name,
            network=network,
            ports=ports,
            vcpus=vcpus,
            memory_mib=memory_mib,
            disk_gib=disk_gib,
            gpu=gpu,
            gpu_memory_mib=gpu_memory_mib,
            volumes=volumes,
            abins=abins,
            egress_policy=egress_policy,
        )
        output = await self._call("virtx_client_create_sandbox", json.dumps(request).encode())
        return Sandbox.from_dict(self, output)

    async def get_sandbox(self, id: str) -> Sandbox:
        """The sandbox ``id``."""
        return Sandbox.from_dict(self, await self._call("virtx_client_get_sandbox", _args(id=id)))

    async def find_sandbox(self, name: str) -> Sandbox | None:
        """The sandbox named ``name``, or ``None`` if none is."""
        found = await self._call("virtx_client_find_sandbox", _args(name=name))
        return Sandbox.from_dict(self, found) if found is not None else None
