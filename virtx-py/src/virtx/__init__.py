"""A virtx client for Python, over the C ABI of ``libvirtx_core``.

The client is not compiled into this package: ``libvirtx_core`` is opened at run time, from the
path given to ``load``, or ``$VIRTX_CORE_LIB``, or the copy installed beside these files,
or the system loader's search for its file name. So every module in a process can make its
requests through the one library, and hand a ``Client`` between them as the ``VirtxClient*`` it
is, with ``Client.as_raw``, ``Client.into_raw`` and ``Client.from_raw``.

Requests take and answer the types of ``virtx.image``, ``virtx.volume``, ``virtx.project``,
``virtx.sandbox`` and ``virtx.files``, and plain values elsewhere: what the wire calls a map is
a ``dict``.

A build, pull or push of an image, and a process in a sandbox, is a job the server runs apart from
the request that started it. The method that starts one answers a ``StartedJob``, sent when first
awaited or iterated: awaited, it is the job, an ``ImageJob`` or a ``SandboxJob``; iterated, it
yields the job's log, as ``ImageJob.log`` or ``SandboxJob.log`` does, each a ``LogEntry``
numbered for ``after`` to resume from, until its end entry. A download or upload of an image yields its
``Progress``, each with a line of its log as its ``content``, then its ``Output``.

A sandbox, a volume, a sandbox job and an image job are answered as a ``Sandbox``, a ``Volume``,
a ``SandboxJob`` and an ``ImageJob``, each carrying the client its requests go through: what acts
on one is the handle, so it is all a caller hands on. The client lists, makes and gets them; one
known by its id or name is had with ``get_sandbox``, ``find_sandbox``, ``get_volume``,
``get_image_job`` or ``Sandbox.job``. The two with files read and write them as ``Files``:
``await volume.read_file("a.txt")``.

A package is answered as a ``Package``, which makes sandboxes of it; an app's user reaches the
sandboxes they made with an ``AppClient``, by the token that let them in.

A project is answered as a ``Project``, carrying its client the same way: its members, and its
removal. What is in it, a client reaches in the project ``Client.set_project`` names.

A sandbox's port, a number or a ``PortSpec``, is on one side of it: in the sandbox, reached on
this machine, or on local, this machine's, reached by its processes at ``10.0.2.2``. Either is
forwarded by a ``PortForwarder``, opened with the sandbox and the port. What the library warns
of, such as a forwarded connection that reached nothing, the ``virtx`` logger logs.
"""

from ._library import LIBRARY_ENV, Source, VirtxError, library_path, load
from .client import Auth, Client, CommandAuth, Event, Output, Progress, ensure_virtx
from .files import DirEntry, Files, Metadata
from .image import (
    BasicAuth,
    BearerAuth,
    ImageDigest,
    ImageDownloadOutput,
    ImageJob,
    ImageJobEnd,
    ImageJobEntry,
    ImageJobKind,
    ImageListOutputItem,
    ImageName,
    ImagePruneOutput,
    ImageTag,
    ImageUploadOutput,
    Log,
    Recipe,
    RegistryAuth,
    image_name,
)
from .job import LogEntry, StartedJob, Truncated
from .package import (
    AppClient,
    JwtAccess,
    OtherAccess,
    Package,
    PackageAccess,
    PackageLimits,
)
from .port_forward import PortForwarder
from .project import Project, ProjectMemberListOutputItem, Role
from .sandbox import (
    EgressPolicy,
    EgressRule,
    EgressTarget,
    PortSide,
    PortSpec,
    Sandbox,
    SandboxJob,
    SandboxJobEnd,
    SandboxJobEndReason,
    SandboxJobEntry,
    SandboxJobKind,
    SandboxPort,
    SandboxState,
    SandboxVolume,
    Stderr,
    Stdout,
    VolumeMount,
)
from .volume import (
    GdriveSource,
    NotionSource,
    OnedriveSource,
    RemoteSource,
    SourceType,
    Volume,
    VolumeSource,
)

__all__ = [
    "LIBRARY_ENV",
    "AppClient",
    "Auth",
    "BasicAuth",
    "BearerAuth",
    "Client",
    "CommandAuth",
    "DirEntry",
    "EgressPolicy",
    "EgressRule",
    "EgressTarget",
    "Event",
    "Files",
    "GdriveSource",
    "ImageDigest",
    "ImageDownloadOutput",
    "ImageJob",
    "ImageJobEnd",
    "ImageJobEntry",
    "ImageJobKind",
    "ImageListOutputItem",
    "ImageName",
    "ImagePruneOutput",
    "ImageTag",
    "ImageUploadOutput",
    "JwtAccess",
    "Log",
    "LogEntry",
    "Metadata",
    "NotionSource",
    "OnedriveSource",
    "OtherAccess",
    "Output",
    "Package",
    "PackageAccess",
    "PackageLimits",
    "PortForwarder",
    "PortSide",
    "PortSpec",
    "Progress",
    "Project",
    "ProjectMemberListOutputItem",
    "Recipe",
    "RegistryAuth",
    "RemoteSource",
    "Role",
    "Sandbox",
    "SandboxJob",
    "SandboxJobEnd",
    "SandboxJobEndReason",
    "SandboxJobEntry",
    "SandboxJobKind",
    "SandboxPort",
    "SandboxState",
    "SandboxVolume",
    "Source",
    "SourceType",
    "StartedJob",
    "Stderr",
    "Stdout",
    "Truncated",
    "VirtxError",
    "Volume",
    "VolumeMount",
    "VolumeSource",
    "ensure_virtx",
    "image_name",
    "library_path",
    "load",
]
