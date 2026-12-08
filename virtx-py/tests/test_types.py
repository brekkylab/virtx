import collections.abc
import typing

from virtx import ImageJob, SandboxJob


def test_log_is_annotated_as_an_async_generator_so_aclosing_accepts_it() -> None:
    for log in (ImageJob.log, SandboxJob.log):
        origin = typing.get_origin(typing.get_type_hints(log)["return"])
        assert origin is collections.abc.AsyncGenerator, origin
