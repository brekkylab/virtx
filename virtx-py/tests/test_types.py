import collections.abc
import typing

from virtx import Client, ImageJob, SandboxJob


def test_job_logs_and_image_transfers_are_annotated_as_async_generators() -> None:
    for method in (ImageJob.log, SandboxJob.log, Client.download_image, Client.upload_image):
        origin = typing.get_origin(typing.get_type_hints(method)["return"])
        assert origin is collections.abc.AsyncGenerator, (method.__qualname__, origin)
