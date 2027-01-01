"""``libvirtx_core``, opened with ctypes, and its requests driven from asyncio.

One library per process: every client is made by the one first opened, which stays open until
the process ends. A client handed to another module is only good in the same library, so a
module that shares one opens the path ``library_path()`` answers.

A request is polled with a waker the library wakes from its own threads: the wake schedules
the asyncio future the poll is waiting on, on that future's loop, and the next poll takes what
woke it.

What the library warns of beside an answer, such as a forwarded connection that reached nothing
in its sandbox, is logged as a warning by the ``virtx`` logger.
"""

from __future__ import annotations

import asyncio
import ctypes
import itertools
import json
import logging
import os
import sys
import threading
from collections.abc import AsyncIterator, Callable
from pathlib import Path
from typing import TYPE_CHECKING, Any, Literal

OK, ERROR, PENDING, END = 0, -1, 1, 2

#: The variable naming the library to open when ``load`` was not called first.
LIBRARY_ENV = "VIRTX_CORE_LIB"

if sys.platform == "win32":
    FILE_NAME = "virtx_core.dll"
elif sys.platform == "darwin":
    FILE_NAME = "libvirtx_core.dylib"
else:
    FILE_NAME = "libvirtx_core.so"


def _bundled() -> Path | None:
    """The library installed beside this file, named as an extension module (``_virtx_core.*``)."""
    return next(Path(__file__).parent.glob("_virtx_core.*"), None)


def args(**args: Any) -> bytes:
    """``args`` without the ones left out, as JSON."""
    return json.dumps({key: value for key, value in args.items() if value is not None}).encode()


Source = Literal["server", "job", "transport", "client"]
"""Where a request failed: the server answered it with an error, the job it started failed,
the connection failed, or this side did."""


class VirtxError(Exception):
    """A request failed: where, as ``source``, and with ``status`` the HTTP status the server
    answered with."""

    source: Source
    """Where it failed. Tell errors apart by it and ``status``, not by the message."""

    status: int | None
    """The HTTP status the server refused the request with, if it did: ``404`` for what does
    not exist, ``409`` for what is in use or has ended, and the like."""

    code: str | None
    """The protocol's code the server refused the request with, where it answered one:
    ``not_found``, ``in_use`` and the like -- what to branch on, not the message."""

    body: str | None
    """The server's response body, where it was not a JSON error."""

    reason: str | None
    """The server's reason for this code, such as the quota that was exceeded."""

    retry_after: int | None
    """Seconds the final response asks the caller to wait before retrying."""

    written: int | None
    """How many bytes of a write to a job's stdin went in before its process closed the stdin
    under it: that ``409``, ``ended``, alone has it."""

    def __init__(
        self,
        message: str,
        status: int | None = None,
        body: str | None = None,
        source: Source = "client",
        code: str | None = None,
        written: int | None = None,
        reason: str | None = None,
        retry_after: int | None = None,
    ) -> None:
        super().__init__(message)
        self.source = source
        self.status = status
        self.code = code
        self.body = body
        self.written = written
        self.reason = reason
        self.retry_after = retry_after

    @classmethod
    def _from_failure(cls, failure: dict[str, Any]) -> VirtxError:
        return cls(
            failure["message"],
            failure.get("status"),
            failure.get("body"),
            failure["source"],
            failure.get("code"),
            failure.get("written"),
            failure.get("reason"),
            failure.get("retry_after"),
        )


class _Bytes(ctypes.Structure):
    _fields_ = [("data", ctypes.c_void_p), ("len", ctypes.c_size_t)]


_CALLBACK = ctypes.CFUNCTYPE(None, ctypes.c_void_p)


class _Waker(ctypes.Structure):
    _fields_ = [("data", ctypes.c_void_p), ("wake", _CALLBACK), ("release", _CALLBACK)]


# The pending polls, by the key their waker carries as its `data`: the loop and the future to
# settle on it.
_pending: dict[int, tuple[asyncio.AbstractEventLoop, asyncio.Future[None]]] = {}
_keys = itertools.count(1)


def _settle(future: asyncio.Future[None]) -> None:
    if not future.done():
        future.set_result(None)


@_CALLBACK
def _wake(key: int | None) -> None:
    entry = _pending.get(key or 0)
    if entry is None:
        return
    loop, future = entry
    try:
        loop.call_soon_threadsafe(_settle, future)
    except RuntimeError:
        # The loop has closed; nothing is waiting on it.
        pass


@_CALLBACK
def _release(key: int | None) -> None:
    # Settled too, so a poll whose stream is freed under it is not left waiting.
    entry = _pending.pop(key or 0, None)
    if entry is None:
        return
    loop, future = entry
    try:
        loop.call_soon_threadsafe(_settle, future)
    except RuntimeError:
        # The loop has closed; nothing is waiting on it.
        pass


_HANDLE = ctypes.c_void_p
_OUT = ctypes.POINTER(_Bytes)
_WARN = ctypes.CFUNCTYPE(None, ctypes.c_char_p)

#: What logs the library's warnings.
logger = logging.getLogger("virtx")


@_WARN
def _warn(message: bytes | None) -> None:
    logger.warning("%s", (message or b"").decode("utf-8", "replace"))


# Each function's argument and result types, as `virtx.h` declares them. A request takes the
# client and, unless it is a list, its arguments as `(bytes, len)`.
_PLAIN = ([_HANDLE], _HANDLE)
_WITH_ARGS = ([_HANDLE, ctypes.c_char_p, ctypes.c_size_t], _HANDLE)
# A request with a body of bytes beside its args.
_WITH_DATA = (
    [_HANDLE, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_char_p, ctypes.c_size_t],
    _HANDLE,
)
_SIGNATURES: dict[str, tuple[list[Any], Any]] = {
    "virtx_ensure_virtx": ([], _HANDLE),
    "virtx_client_spawn": (
        [
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_char_p),
            ctypes.c_size_t,
            ctypes.POINTER(_HANDLE),
            _OUT,
        ],
        ctypes.c_int,
    ),
    "virtx_client_connect": (
        [
            ctypes.c_char_p,
            ctypes.c_char_p,
            ctypes.c_size_t,
            ctypes.POINTER(_HANDLE),
            _OUT,
        ],
        ctypes.c_int,
    ),
    "virtx_client_set_auth": ([_HANDLE, ctypes.c_char_p, ctypes.c_size_t, _OUT], ctypes.c_int),
    "virtx_client_set_project": ([_HANDLE, ctypes.c_char_p, _OUT], ctypes.c_int),
    "virtx_client_retain": ([_HANDLE], None),
    "virtx_client_release": ([_HANDLE], _HANDLE),
    "virtx_client_build_image": _WITH_ARGS,
    "virtx_client_pull_image": _WITH_ARGS,
    "virtx_client_push_image": _WITH_ARGS,
    "virtx_client_list_image_job": _PLAIN,
    "virtx_client_get_image_job": _WITH_ARGS,
    "virtx_client_remove_image_job": _WITH_ARGS,
    "virtx_client_image_job_log": _WITH_ARGS,
    "virtx_client_list_image": _PLAIN,
    "virtx_client_tag_image": _WITH_ARGS,
    "virtx_client_untag_image": _WITH_ARGS,
    "virtx_client_remove_image": _WITH_ARGS,
    "virtx_client_download_image": _WITH_ARGS,
    "virtx_client_upload_image": _WITH_ARGS,
    "virtx_client_prune_image": _PLAIN,
    "virtx_client_list_project": _PLAIN,
    "virtx_client_create_project": _WITH_ARGS,
    "virtx_client_get_project": _WITH_ARGS,
    "virtx_client_remove_project": _WITH_ARGS,
    "virtx_client_list_project_member": _WITH_ARGS,
    "virtx_client_set_project_member": _WITH_ARGS,
    "virtx_client_remove_project_member": _WITH_ARGS,
    "virtx_client_list_volume": _PLAIN,
    "virtx_client_create_volume": _WITH_ARGS,
    "virtx_client_get_volume": _WITH_ARGS,
    "virtx_client_remove_volume": _WITH_ARGS,
    "virtx_client_list_volume_source": _WITH_ARGS,
    "virtx_client_create_volume_source": _WITH_ARGS,
    "virtx_client_remove_volume_source": _WITH_ARGS,
    "virtx_client_stat_file": _WITH_ARGS,
    "virtx_client_read_dir": _WITH_ARGS,
    "virtx_client_file_exists": _WITH_ARGS,
    "virtx_client_is_file": _WITH_ARGS,
    "virtx_client_is_dir": _WITH_ARGS,
    "virtx_client_read_file": _WITH_ARGS,
    "virtx_client_read_text": _WITH_ARGS,
    "virtx_client_write_file": _WITH_DATA,
    "virtx_client_create_dir": _WITH_ARGS,
    "virtx_client_create_dir_all": _WITH_ARGS,
    "virtx_client_remove_file": _WITH_ARGS,
    "virtx_client_rename_file": _WITH_ARGS,
    "virtx_client_copy_file": _WITH_ARGS,
    "virtx_client_list_package": _PLAIN,
    "virtx_client_put_package": _WITH_ARGS,
    "virtx_client_get_package": _WITH_ARGS,
    "virtx_client_remove_package": _WITH_ARGS,
    "virtx_client_create_package_sandbox": _WITH_ARGS,
    "virtx_client_list_package_sandbox": _WITH_ARGS,
    "virtx_client_list_sandbox": _PLAIN,
    "virtx_client_create_sandbox": _WITH_ARGS,
    "virtx_client_get_sandbox": _WITH_ARGS,
    "virtx_client_resize_sandbox": _WITH_ARGS,
    "virtx_client_find_sandbox": _WITH_ARGS,
    "virtx_client_remove_sandbox": _WITH_ARGS,
    "virtx_client_list_sandbox_job": _WITH_ARGS,
    "virtx_client_exec_sandbox": _WITH_ARGS,
    "virtx_client_get_sandbox_job": _WITH_ARGS,
    "virtx_client_remove_sandbox_job": _WITH_ARGS,
    "virtx_client_signal_sandbox_job": _WITH_ARGS,
    "virtx_client_write_sandbox_job_stdin": _WITH_ARGS,
    "virtx_client_sandbox_job_log": _WITH_ARGS,
    "virtx_client_exec_sandbox_log": _WITH_ARGS,
    "virtx_port_forwarder_open": (
        [_HANDLE, ctypes.c_char_p, ctypes.c_size_t, ctypes.POINTER(_HANDLE)],
        _HANDLE,
    ),
    "virtx_port_forwarder_closed": ([_HANDLE], _HANDLE),
    "virtx_port_forwarder_last_error": ([_HANDLE, _OUT], ctypes.c_int),
    "virtx_port_forwarder_free": ([_HANDLE], None),
    "virtx_set_warn": ([_WARN], None),
    "virtx_bytes_free": ([_Bytes], None),
    "virtx_future_poll": ([_HANDLE, _Waker, _OUT], ctypes.c_int),
    "virtx_future_wait": ([_HANDLE, _OUT], ctypes.c_int),
    "virtx_future_free": ([_HANDLE], None),
    "virtx_stream_poll_next": ([_HANDLE, _Waker, _OUT], ctypes.c_int),
    "virtx_stream_free": ([_HANDLE], None),
}


class Library:
    """The functions of ``virtx.h``, found in the library at ``path``."""

    if TYPE_CHECKING:
        # __init__ uses setattr to attach each C function named in _SIGNATURES.
        def __getattr__(self, name: str) -> Any: ...

    def __init__(self, path: str) -> None:
        self.path = path
        # `CDLL` lets go of the GIL for each call, so a call that blocks (opening a client, or
        # releasing the last hold) leaves the waker's callbacks free to take it.
        self._dll = ctypes.CDLL(path)
        for name, (argtypes, restype) in _SIGNATURES.items():
            function = getattr(self._dll, name)
            function.argtypes = argtypes
            function.restype = restype
            setattr(self, name, function)
        self.virtx_set_warn(_warn)

    def take(self, status: int, out: _Bytes, raw: bool = False) -> Any:
        """What the library wrote for ``status``, read and freed: the output, as JSON unless
        ``raw``, or raised."""
        data = ctypes.string_at(out.data, out.len) if out.data else b""
        if out.data:
            self.virtx_bytes_free(out)
        if status == OK:
            return data if raw else json.loads(data)
        if status == ERROR:
            if not data:
                raise VirtxError("the call failed")
            raise VirtxError._from_failure(json.loads(data))
        raise VirtxError(f"unknown status {status}")

    def _poll(
        self, poll: Callable[..., int], handle: int
    ) -> tuple[int, _Bytes, asyncio.Future[None]]:
        loop = asyncio.get_running_loop()
        future = loop.create_future()
        key = next(_keys)
        _pending[key] = (loop, future)
        out = _Bytes()
        status = poll(handle, _Waker(key, _wake, _release), ctypes.byref(out))
        return status, out, future

    def wait(self, handle: int, raw: bool = False) -> Any:
        """Block until the future ``handle`` answers, freeing it after, for a caller off the
        event loop. Its answer is as ``answer``'s."""
        try:
            out = _Bytes()
            status = self.virtx_future_wait(handle, ctypes.byref(out))
            return self.take(status, out, raw)
        finally:
            self.virtx_future_free(handle)

    async def answer(self, handle: int, raw: bool = False) -> Any:
        """Await the future ``handle``, freeing it after, or on cancelling, which cancels it.
        Its answer is JSON, or bytes as they are if ``raw``."""
        try:
            while True:
                status, out, woken = self._poll(self.virtx_future_poll, handle)
                if status != PENDING:
                    return self.take(status, out, raw)
                await woken
        finally:
            self.virtx_future_free(handle)

    async def next_item(
        self, handle: int, freed: Callable[[], bool] | None = None
    ) -> tuple[bool, Any]:
        """The next item of the stream ``handle``, as ``(True, item)``, or ``(False, None)`` once it
        has ended, or once ``freed()`` says its holder freed it while this waited, which wakes
        it; its error raised. The stream is left to its holder to free."""
        while True:
            status, out, woken = self._poll(self.virtx_stream_poll_next, handle)
            if status == END:
                return False, None
            if status != PENDING:
                return True, self.take(status, out)
            await woken
            if freed is not None and freed():
                return False, None

    async def items(self, handle: int) -> AsyncIterator[Any]:
        """Each item of the stream ``handle``, freeing it after, or on closing, which cancels
        it."""
        try:
            while True:
                status, out, woken = self._poll(self.virtx_stream_poll_next, handle)
                if status == END:
                    return
                if status != PENDING:
                    yield self.take(status, out)
                    continue
                await woken
        finally:
            self.virtx_stream_free(handle)


_library: Library | None = None
_lock = threading.Lock()


def load(path: str | os.PathLike[str]) -> None:
    """Open the library at ``path`` for this process's clients. Opening the one already open does
    nothing; another is refused, since a process has one."""
    global _library
    path = os.fspath(path)
    with _lock:
        if _library is None:
            try:
                _library = Library(path)
            except OSError as e:
                raise VirtxError(f"opening {path}: {e}") from e
        elif _library.path != path:
            raise VirtxError(f"{_library.path} is open already, so {path} is not opened")


def library_path() -> str | None:
    """The path the open library was opened by; ``None`` before the first client or ``load``."""
    return _library.path if _library is not None else None


def library() -> Library:
    """The open library, opening it first if none is: ``$VIRTX_CORE_LIB``, else the one in this
    package, else the platform's file name for the system's loader to look up."""
    if _library is None:
        bundled = _bundled()
        path = os.environ.get(LIBRARY_ENV) or (str(bundled) if bundled else FILE_NAME)
        load(path)
    assert _library is not None
    return _library
