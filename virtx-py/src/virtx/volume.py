"""Volumes: storage the server keeps under a name, apart from any VM, and the remote sources in
one.

A path in a volume is relative to its root, ``/``-separated, as ``dir/file.txt``; the empty path
is the root. The server refuses one that leads outside the volume.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from enum import Enum
from typing import TYPE_CHECKING, Any, ClassVar

from ._library import args
from .files import Files

if TYPE_CHECKING:
    from .client import Client


class SourceType(str, Enum):
    """A remote source's type, without its credentials."""

    NOTION = "notion"
    GDRIVE = "gdrive"
    ONEDRIVE = "onedrive"


@dataclass(frozen=True)
class NotionSource:
    """The pages a Notion integration can reach."""

    source_type: ClassVar[SourceType] = SourceType.NOTION

    api_key: str = field(repr=False)

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        return {"type": "notion", "api_key": self.api_key}


@dataclass(frozen=True)
class GdriveSource:
    """A Google Drive."""

    source_type: ClassVar[SourceType] = SourceType.GDRIVE

    client_id: str
    client_secret: str = field(repr=False)
    refresh_token: str = field(repr=False)

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        return {
            "type": "gdrive",
            "client_id": self.client_id,
            "client_secret": self.client_secret,
            "refresh_token": self.refresh_token,
        }


@dataclass(frozen=True)
class OnedriveSource:
    """A OneDrive. ``client_secret`` is for a confidential app; a public one, as a personal
    account's usually is, has none."""

    source_type: ClassVar[SourceType] = SourceType.ONEDRIVE

    client_id: str
    refresh_token: str = field(repr=False)
    client_secret: str | None = field(default=None, repr=False)

    def to_dict(self) -> dict[str, Any]:
        """As the wire has it."""
        value = {
            "type": "onedrive",
            "client_id": self.client_id,
            "refresh_token": self.refresh_token,
        }
        if self.client_secret is not None:
            value["client_secret"] = self.client_secret
        return value


RemoteSource = NotionSource | GdriveSource | OnedriveSource
"""What a source in a volume reaches, and the credentials to reach it."""


@dataclass(frozen=True)
class Volume(Files):
    """One volume the server holds, as ``list_volume``, ``get_volume`` and ``create_volume``
    answer it, and the client that reaches it: its files, and the sources in it. Dropping it
    leaves the volume; ``remove`` removes it."""

    client: Client = field(repr=False, compare=False)
    """The client its requests go through."""

    name: str

    size: int
    """The bytes the volume's files took on the server when it was answered."""

    @classmethod
    def from_dict(cls, client: Client, value: Mapping[str, Any]) -> Volume:
        return cls(client, value["name"], value["size"])

    @property
    def _root(self) -> dict[str, str]:
        return {"volume": self.name}

    async def sources(self) -> list[VolumeSource]:
        """The sources in it, without their credentials."""
        items = await self.client._call("virtx_client_list_volume_source", args(volume=self.name))
        return [VolumeSource.from_dict(item) for item in items]

    async def add_source(self, path: str, source: RemoteSource) -> VolumeSource:
        """Add ``source`` at ``path`` in it, a directory the source creates."""
        output = await self.client._call(
            "virtx_client_create_volume_source",
            args(volume=self.name, path=path, source=source.to_dict()),
        )
        return VolumeSource.from_dict(output)

    async def remove_source(self, path: str) -> None:
        """Take away the source at ``path``, leaving what it reaches as it is."""
        await self.client._call(
            "virtx_client_remove_volume_source", args(volume=self.name, path=path)
        )

    async def remove(self) -> None:
        """Delete it and everything in it."""
        await self.client._call("virtx_client_remove_volume", args(name=self.name))


@dataclass(frozen=True)
class VolumeSource:
    """One remote source in a volume, as ``Volume.sources`` and ``Volume.add_source`` answer it.
    Its credentials are not answered."""

    path: str
    """Where it is in the volume."""

    source_type: SourceType

    @classmethod
    def from_dict(cls, value: Mapping[str, Any]) -> VolumeSource:
        return cls(value["path"], SourceType(value["source_type"]))
