"""Images, volumes and their sources, sandboxes, and the jobs of images and sandboxes,
against the fixture's ``virtx-stdio``, and its ``virtx-server-tcp`` where a port is forwarded."""

import asyncio
import logging
from datetime import datetime, timedelta
from pathlib import Path

import pytest
from conftest import ALPINE, alpine, tags, unique
from virtx import (
    BearerAuth,
    Client,
    EgressPolicy,
    ImageDownloadOutput,
    ImageJob,
    ImageJobEnd,
    ImageJobKind,
    ImageUploadOutput,
    Output,
    PortForwarder,
    PortSpec,
    Recipe,
    Sandbox,
    SandboxJob,
    SandboxJobEnd,
    SandboxJobEndReason,
    SandboxJobKind,
    SandboxPort,
    SandboxState,
    SandboxVolume,
    Stderr,
    Stdout,
    VirtxError,
    Volume,
    VolumeMount,
)
from virtx.image import image_job_entry
from virtx.sandbox import create_args, sandbox_job_entry


async def test_a_volume_is_created_and_got(client: Client) -> None:
    name = unique("volume")
    created = await client.create_volume(name)
    assert created == Volume(client, name, 0)
    assert await client.get_volume(name) == created
    await created.remove()
    with pytest.raises(VirtxError) as refused:
        await client.get_volume(name)
    assert refused.value.status == 404


async def test_a_sandbox_runs_a_command_whose_log_ends_with_its_code(client: Client) -> None:
    await alpine(client)
    volume = await client.create_volume(unique("volume"))
    sandbox = await client.create_sandbox(
        ALPINE,
        disk_gib=4,
        volumes=[VolumeMount("/data", volume, readonly=True), VolumeMount("/scratch")],
        ports=[8000, PortSpec(5173, label="dev server")],
        abins=["index"],
    )
    assert sandbox.state is SandboxState.UP and sandbox.running
    assert sandbox.tag == ALPINE and sandbox.image.startswith("sha256:")
    sizes = (sandbox.vcpus, sandbox.memory_mib, sandbox.disk_gib)
    assert all(isinstance(size, int) for size in sizes) and sandbox.disk_gib == 4
    assert isinstance(sandbox.created_at, datetime)
    assert sandbox.created_at.utcoffset() == timedelta(0)
    assert sandbox.abins == ["index"]
    assert sandbox.volumes == [SandboxVolume(volume.name, "/data", readonly=True)]
    assert [(p.port, p.label) for p in sandbox.ports] == [(8000, None), (5173, "dev server")]
    assert VolumeMount("/data", volume).to_dict() == {
        "volume": volume.name,
        "path": "/data",
        "readonly": False,
    }
    assert VolumeMount("/scratch").to_dict() == {"path": "/scratch", "readonly": False}
    got = await client.get_sandbox(sandbox.id)
    assert got.id == sandbox.id and got.abins == ["index"]
    assert got.created_at == sandbox.created_at
    assert got.volumes == sandbox.volumes
    # Over stdio each port's loopback address, made or asked for again.
    assert all(p.url is not None for p in sandbox.ports)
    assert got.ports == sandbox.ports
    listed = {item.id: item for item in await client.list_sandbox()}
    assert listed[sandbox.id].ports == sandbox.ports

    job = await sandbox.exec(["echo", "hi"])
    assert isinstance(job, SandboxJob) and job.sandbox_id == sandbox.id
    assert job.kind == SandboxJobKind.EXEC and job.cmd == ["echo", "hi"]
    log = [entry.entry async for entry in job.log()]
    assert log == [Stdout("hi"), SandboxJobEnd(0)]
    assert (await job.get()).code == 0
    assert (await got.job(job.id)).code == 0
    assert job.id in [item.id for item in await got.jobs()]

    failed = await sandbox.exec(["sh", "-c", "echo failed >&2; exit 1"])
    log = [entry.entry async for entry in failed.log()]
    assert log == [Stderr("failed"), SandboxJobEnd(1)]
    assert await job.complete() == 0
    assert await failed.complete() == 1

    await job.remove()
    with pytest.raises(VirtxError) as refused:
        await got.job(job.id)
    assert refused.value.status == 404
    await sandbox.remove()
    with pytest.raises(VirtxError) as refused:
        await client.get_sandbox(sandbox.id)
    assert refused.value.status == 404
    await volume.remove()


async def test_a_sandbox_is_resized_and_its_disk_never_shrunk(client: Client) -> None:
    digest = await alpine(client)
    sandbox = await client.create_sandbox(digest, memory_mib=512, disk_gib=2)
    assert sandbox.tag is None and sandbox.image == digest
    resized = await sandbox.resize(vcpus=2, disk_gib=3)
    assert isinstance(resized, Sandbox) and resized.id == sandbox.id
    assert (resized.vcpus, resized.memory_mib, resized.disk_gib) == (2, 512, 3)
    assert resized.state is SandboxState.PARKED and resized.running
    assert resized.created_at == sandbox.created_at
    assert await client.get_sandbox(sandbox.id) == resized
    with pytest.raises(VirtxError) as refused:
        await sandbox.resize(disk_gib=1)
    assert refused.value.status == 400
    await sandbox.remove()


async def test_a_log_is_read_again_after_an_entry(client: Client) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    job = await sandbox.exec(["sh", "-c", "for i in 1 2 3; do echo $i; done"])
    log = [entry async for entry in job.log()]
    assert [entry.entry for entry in log] == [
        Stdout("1"),
        Stdout("2"),
        Stdout("3"),
        SandboxJobEnd(0),
    ]
    assert [entry async for entry in job.log(after=log[1].id)] == log[2:]
    await sandbox.remove()


async def test_stdin_written_comes_back_until_it_is_closed(client: Client) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    cat = await sandbox.exec(["cat"], stdin=True)
    await cat.write_stdin("a\nb\n")
    await cat.write_stdin(eof=True)
    log = [entry.entry async for entry in cat.log()]
    assert log == [Stdout("a"), Stdout("b"), SandboxJobEnd(0)]

    # Its process closes its stdin under a write: refused, saying how much of it went in.
    cut = await sandbox.exec(["sh", "-c", "head -c 1 >/dev/null; exec 0<&-; sleep 300"], stdin=True)
    of = 1 << 20
    with pytest.raises(VirtxError) as refused:
        await cut.write_stdin("x" * of)
    assert (refused.value.status, refused.value.code) == (409, "ended")
    assert refused.value.written is not None and 0 < refused.value.written < of
    with pytest.raises(VirtxError) as after:
        await cut.write_stdin("x")
    assert (after.value.code, after.value.written) == ("ended", None)
    await sandbox.remove()


async def test_an_exec_completed_prints_its_output_and_answers_its_code(
    client: Client, capsys: pytest.CaptureFixture[str]
) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    cmd = ["sh", "-c", "echo out; echo err >&2; exit 3"]
    assert await sandbox.exec(cmd).complete() == 3
    assert capsys.readouterr() == ("", "")
    assert await sandbox.exec(cmd).complete(print=True) == 3
    assert capsys.readouterr() == ("out\n", "err\n")
    await sandbox.remove()


async def test_a_signal_ends_a_process(client: Client) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    sleep = await sandbox.exec(["sleep", "60"])
    assert sleep.running
    assert sleep.started_at.utcoffset() == timedelta(0) and sleep.ended_at is None
    await sleep.signal("SIGTERM")
    log = [entry.entry async for entry in sleep.log()]
    assert log[-1] == SandboxJobEnd(128 + 15)
    assert await sleep.complete() == 128 + 15
    got = await client.get_sandbox(sandbox.id)
    ended = await got.job(sleep.id)
    assert not ended.running and ended.reason is None
    assert ended.started_at == sleep.started_at
    assert ended.ended_at is not None and ended.ended_at >= ended.started_at
    await sandbox.remove()


async def test_a_process_past_its_timeout_ends_with_the_reason(client: Client) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    sleep = await sandbox.exec(["sleep", "60"], timeout_ms=200)
    log = [entry.entry async for entry in sleep.log()]
    assert log[-1] == SandboxJobEnd(137, SandboxJobEndReason.TIMEOUT)
    ended = await sleep.get()
    assert (ended.code, ended.reason) == (137, SandboxJobEndReason.TIMEOUT)
    await sandbox.remove()


def test_an_egress_policy_goes_as_its_rules_an_empty_one_too() -> None:
    policy = EgressPolicy().allow("domain", "pypi.org").deny("cidr", "10.0.0.0/8")
    assert create_args(ALPINE, egress_policy=policy)["egress_policy"] == {
        "rules": [
            {"effect": "allow", "target": {"domain": "pypi.org"}},
            {"effect": "deny", "target": {"cidr": "10.0.0.0/8"}},
        ]
    }
    assert create_args(ALPINE, egress_policy=EgressPolicy())["egress_policy"] == {"rules": []}
    assert "egress_policy" not in create_args(ALPINE)


async def test_an_egress_policy_without_a_network_is_refused(client: Client) -> None:
    await alpine(client)
    with pytest.raises(VirtxError) as refused:
        await client.create_sandbox(ALPINE, network=False, egress_policy=EgressPolicy())
    assert refused.value.status == 400


async def test_a_process_runs_with_the_variables_and_in_the_directory_it_is_given(
    client: Client,
) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    script = 'echo "$GREETING"; pwd'
    job = await sandbox.exec(["sh", "-c", script], env={"GREETING": "hi"}, cwd="/work")
    said = [entry.entry async for entry in job.log()]
    assert said[:2] == [Stdout("hi"), Stdout("/work")]
    with pytest.raises(VirtxError) as refused:
        await sandbox.exec(["true"], env={"A=B": "1"})
    assert refused.value.status == 400
    await sandbox.remove()


async def test_a_process_whose_sandbox_is_removed_ends_with_the_reason(client: Client) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    up = await sandbox.exec(["sh", "-c", "echo up; sleep 60"])
    log = up.log()
    assert (await anext(log)).entry == Stdout("up")
    await sandbox.remove()
    rest = [entry.entry async for entry in log]
    assert rest[-1] == SandboxJobEnd(137, SandboxJobEndReason.SANDBOX_DELETED)


async def test_a_port_on_local_is_reached_while_it_is_forwarded(client: Client) -> None:
    await alpine(client)

    async def answer(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        writer.write(b"back " + await reader.readline())
        await writer.drain()
        writer.close()

    server = await asyncio.start_server(answer, "127.0.0.1", 0)
    port = server.sockets[0].getsockname()[1]
    ask = ["sh", "-c", f"echo hi | nc -w 5 10.0.2.2 {port}"]
    sandbox = await client.create_sandbox(
        ALPINE, network=False, ports=[PortSpec(port, label="answers back", on="local")]
    )
    assert sandbox.ports == [SandboxPort(port, label="answers back", on="local")]
    assert (await client.get_sandbox(sandbox.id)).ports == sandbox.ports
    assert await sandbox.exec(ask).complete() != 0

    async with await PortForwarder.open(sandbox, port, on="local") as taken:
        assert (taken.port, taken.on, taken.local) == (port, "local", f"127.0.0.1:{port}")
        asked = await sandbox.exec(ask)
        said = [entry.entry async for entry in asked.log()]
        assert said == [Stdout("back hi"), SandboxJobEnd(0)]
        waiting = asyncio.create_task(taken.wait_closed())
        await asyncio.sleep(0)
    # Closed while it is waited on, it is answered so.
    assert isinstance(await asyncio.wait_for(waiting, 10), VirtxError)
    with pytest.raises(VirtxError) as refused:
        await PortForwarder.open(sandbox, port + 1, on="local")
    assert refused.value.status == 404
    await sandbox.remove()
    server.close()


def test_a_reason_this_version_does_not_know_is_kept_as_the_server_said_it() -> None:
    end = sandbox_job_entry({"id": 3, "end": {"code": 137, "reason": "disk_full"}})
    assert end is not None and end.entry == SandboxJobEnd(137, "disk_full")
    known = sandbox_job_entry({"id": 3, "end": {"code": 137, "reason": "timeout"}})
    assert known is not None and known.entry == SandboxJobEnd(137, SandboxJobEndReason.TIMEOUT)


def test_a_log_entry_of_a_kind_this_version_does_not_know_is_passed_over() -> None:
    assert sandbox_job_entry({"id": 4, "progress": None}) is None
    assert image_job_entry({"id": 4, "layer": None}) is None


async def test_an_image_build_is_a_job_whose_log_ends_with_its_digest(client: Client) -> None:
    await alpine(client)
    reference = f"{unique('built')}:latest"
    job = await client.build_image(Recipe(ALPINE).run(f"echo {reference} > /built"), reference)
    assert isinstance(job, ImageJob)
    assert (job.kind, job.reference) == (ImageJobKind.BUILD, reference)
    log = [entry async for entry in job.log()]
    digest = (await tags(client))[reference]
    assert log[-1].entry == ImageJobEnd(digest=digest)
    assert [entry async for entry in job.log(after=log[0].id)] == log[1:]
    assert (await job.get()).digest == digest
    assert await job.complete() == digest
    assert (await client.get_image_job(job.id)).digest == digest
    assert job.id in [item.id for item in await client.list_image_job()]
    await job.remove()
    with pytest.raises(VirtxError) as refused:
        await job.get()
    assert refused.value.status == 404
    await client.remove_image(reference)


async def test_a_build_iterated_yields_its_log_to_its_end(client: Client) -> None:
    await alpine(client)
    reference = f"{unique('iterated')}:latest"
    log = [
        entry
        async for entry in client.build_image(
            Recipe(ALPINE).run(f"echo {reference} > /built"), reference
        )
    ]
    built = (await tags(client))[reference]
    assert log[-1].entry == ImageJobEnd(built)
    await client.remove_image(reference)


async def test_a_build_completed_prints_its_log_and_answers_its_digest(
    client: Client, capsys: pytest.CaptureFixture[str]
) -> None:
    await alpine(client)
    reference = f"{unique('completed')}:latest"
    recipe = Recipe(ALPINE).run(f"echo {reference}-step | tee /built")
    digest = await client.build_image(recipe, reference).complete(print=True)
    assert (await tags(client))[reference] == digest
    assert f"{reference}-step" in capsys.readouterr().out
    await client.remove_image(reference)


async def test_an_exec_iterated_yields_its_output_and_how_it_ended(client: Client) -> None:
    await alpine(client)
    sandbox = await client.create_sandbox(ALPINE)
    started = sandbox.exec(["echo", "hi"])
    log = [entry.entry async for entry in started]
    assert log == [Stdout("hi"), SandboxJobEnd(0)]
    # Iterated first, read with its job: the job is the one it started, awaited after.
    job = await started
    assert isinstance(job, SandboxJob) and job.cmd == ["echo", "hi"]
    assert (await sandbox.job(job.id)).code == 0
    assert [j.id for j in await sandbox.jobs()] == [job.id]
    await sandbox.remove()


async def test_a_started_job_awaited_then_iterated_starts_it_once(client: Client) -> None:
    await alpine(client)
    reference = f"{unique('once')}:latest"
    before = len(await client.list_image_job())
    build = client.build_image(Recipe(ALPINE).run(f"echo {reference} > /built"), reference)
    assert len(await client.list_image_job()) == before
    job = await build
    assert await build == job
    log = [entry.entry async for entry in build]
    digest = (await tags(client))[reference]
    assert log[-1] == ImageJobEnd(digest=digest)
    assert (await client.get_image_job(job.id)).digest == digest
    assert len(await client.list_image_job()) == before + 1
    await client.remove_image(reference)


async def test_an_image_is_tagged_downloaded_removed_and_uploaded_back(
    client: Client, tmp_path: Path
) -> None:
    digest = await alpine(client)
    reference = f"{unique('copy')}:1"
    await client.tag_image(ALPINE, reference)
    assert (await tags(client))[reference] == digest

    archive = tmp_path / "copy.tar"
    events = [event async for event in client.download_image(reference, archive)]
    assert events[-1] == Output(ImageDownloadOutput(digest))
    await client.remove_image(reference)
    assert reference not in await tags(client)
    events = [event async for event in client.upload_image(archive, reference)]
    assert events[-1] == Output(ImageUploadOutput(digest))
    assert (await tags(client))[reference] == digest

    await client.untag_image(reference)
    assert reference not in await tags(client)


async def test_a_push_that_fails_raises_its_error_from_its_log_and_its_complete(
    client: Client,
) -> None:
    await alpine(client)
    # A registry that does not resolve, so the push fails before it reaches anyone.
    reference = f"registry.invalid/{unique('pushed')}:latest"
    await client.tag_image(ALPINE, reference)
    job = await client.push_image(reference, BearerAuth("test-secret"))
    assert job.kind == ImageJobKind.PUSH
    log = []
    with pytest.raises(VirtxError) as failed:
        async for entry in job.log():
            log.append(entry.entry)
    assert not any(isinstance(entry, ImageJobEnd) for entry in log)
    assert (failed.value.source, failed.value.status) == ("job", None)
    assert (await job.get()).error == str(failed.value)
    with pytest.raises(VirtxError) as completed:
        await job.complete()
    assert str(completed.value) == str(failed.value)
    await client.remove_image(reference)


def test_a_port_says_what_it_is_for() -> None:
    assert PortSpec(22).to_dict() == 22
    assert PortSpec(22, label="ssh").to_dict() == {"port": 22, "label": "ssh"}
    answered = SandboxPort.from_dict({"port": 22, "url": "http://127.0.0.1:1", "label": "ssh"})
    assert answered == SandboxPort(22, "http://127.0.0.1:1", "ssh")


async def test_a_sandbox_is_found_by_its_name_which_no_other_has(client: Client) -> None:
    await alpine(client)
    name = unique("named")
    made = await client.create_sandbox(ALPINE, name=name)
    assert made.name == name
    found = await client.find_sandbox(name)
    assert found is not None and found.id == made.id and found.name == name
    assert found.client is client
    assert await client.find_sandbox(unique("nobody")) is None
    with pytest.raises(VirtxError) as refused:
        await client.create_sandbox(ALPINE, name=name)
    assert (refused.value.source, refused.value.status) == ("server", 409)
    await made.remove()
    assert await client.find_sandbox(name) is None


async def test_a_forwarded_port_nothing_listens_on_says_so(
    tcp_client: Client, caplog: pytest.LogCaptureFixture
) -> None:
    caplog.set_level(logging.WARNING, logger="virtx")
    await alpine(tcp_client)
    sandbox = await tcp_client.create_sandbox(ALPINE, ports=[7000])
    # Asked for again, it forwards its port as the one made does.
    again = await tcp_client.get_sandbox(sandbox.id)
    with await PortForwarder.open(again, 7000) as forwarder:
        assert forwarder.last_error is None
        host, port = forwarder.local.rsplit(":", 1)
        reader, writer = await asyncio.open_connection(host, int(port))
        assert await reader.read() == b""
        writer.close()

        # Kept once the connection that failed has closed: looked for a minute.
        for _ in range(6000):
            if forwarder.last_error is not None:
                break
            await asyncio.sleep(0.01)
        error = forwarder.last_error
        assert isinstance(error, VirtxError), "no error was kept"
        assert str(error).startswith(f"port 7000, forwarded at {forwarder.local}: ")
        assert "before the port sent a byte" in str(error)

        for _ in range(6000):
            if any(r.name == "virtx" and r.getMessage() == str(error) for r in caplog.records):
                break
            await asyncio.sleep(0.01)
        warned = [r for r in caplog.records if r.name == "virtx"]
        assert [(r.levelno, r.getMessage()) for r in warned][-1:] == [(logging.WARNING, str(error))]
    await sandbox.remove()
