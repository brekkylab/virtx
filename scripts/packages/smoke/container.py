"""The HTTP server's archive in a container, as the self-hosting tutorial runs it: the image
`virtx-server-tcp/Dockerfile` builds of the archive in the directory given, run with the host's
/dev/kvm and nothing else -- as the image's user, in the device's group, with no capabilities --
boots a sandbox, and run without /dev/kvm, or without its group, refuses to. The tokens are a
key's of this script's own, served beside it as the provider's keys. Needs Docker, /dev/kvm in a
group, and the wheel with PyJWT and cryptography installed."""

import asyncio
import functools
import glob
import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

import jwt
import virtx
from cryptography.hazmat.primitives.asymmetric import rsa
from jwt.algorithms import RSAAlgorithm

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
IMAGE = "virtx-server-tcp:smoke"
NAME = "virtx-smoke"
HOME = "virtx-smoke-home"
URL = "http://127.0.0.1:8470"
ISSUER = "http://issuer.test"

failures = []


def check(ok, what):
    print(("PASS " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def docker(*args, check=True):
    return subprocess.run(["docker", *args], check=check, capture_output=True, text=True)


def shown_dockerfile():
    """The Dockerfile the tutorial shows, without the indent of the list it is in."""
    page = Path(ROOT, "docs/content/tutorials/self-hosting.mdx").read_text()
    blocks = re.findall(r"^( *)```dockerfile\n(.*?)^\1```", page, re.DOTALL | re.MULTILINE)
    if len(blocks) != 1:
        return None
    indent, block = blocks[0]
    return "".join(line.removeprefix(indent) for line in block.splitlines(True))


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass


def serve_keys(directory):
    """The provider's keys, at http://<this host>:<port>/keys.json; answers the port."""
    handler = functools.partial(Quiet, directory=directory)
    server = http.server.ThreadingHTTPServer(("0.0.0.0", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1]


def start(work, *kvm):
    """The server's container, as the tutorial runs it, with the options `kvm` for /dev/kvm."""
    docker("rm", "-f", NAME, check=False)
    docker("volume", "rm", HOME, check=False)
    docker(
        "run",
        "-d",
        "--name",
        NAME,
        *kvm,
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "-p",
        "127.0.0.1:8470:8470",
        "-v",
        f"{HOME}:/var/lib/virtx",
        "-v",
        f"{work}/server.json:/etc/virtx/server.json:ro",
        "--add-host",
        "host.docker.internal:host-gateway",
        IMAGE,
    )
    for _ in range(60):
        try:
            urllib.request.urlopen(URL, timeout=2)
        except urllib.error.HTTPError:
            return  # Any answer, the 401 a request without a token gets.
        except OSError:
            time.sleep(1)
    raise RuntimeError("the server did not answer:\n" + docker("logs", NAME, check=False).stderr)


async def boot(token):
    """Pull an image and boot a sandbox of it: what `echo` in it writes and its exit code."""
    async with virtx.Client.connect(URL, virtx.BearerAuth(token)) as client:
        await client.pull_image("alpine:latest").complete()
        sandbox = await client.create_sandbox("alpine:latest")
        try:
            lines, code = [], None
            async for item in sandbox.exec(["echo", "hello from a sandbox"]):
                match item.entry:
                    case virtx.Stdout(line):
                        lines.append(line)
                    case virtx.SandboxJobEnd(end):
                        code = end
            return lines, code
        finally:
            await sandbox.remove()


def main(archives):
    archive = glob.glob(os.path.join(archives, "virtx-server-tcp-linux-*.tar.gz"))
    check(len(archive) == 1, f"one HTTP server archive in {archives}: {archive}")
    dockerfile = os.path.join(ROOT, "virtx-server-tcp/Dockerfile")
    check(
        shown_dockerfile() == Path(dockerfile).read_text(),
        "the tutorial shows virtx-server-tcp/Dockerfile",
    )
    if failures:
        return

    work = tempfile.mkdtemp()
    shutil.copy(archive[0], work)
    build = docker(
        "build",
        "-f",
        dockerfile,
        "--build-arg",
        f"ARCHIVE={os.path.basename(archive[0])}",
        "-t",
        IMAGE,
        work,
        check=False,
    )
    check(
        build.returncode == 0,
        "the image builds" + ("" if build.returncode == 0 else ":\n" + build.stderr),
    )
    if failures:
        return

    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    jwk = json.loads(RSAAlgorithm.to_jwk(key.public_key())) | {"kid": "smoke", "alg": "RS256"}
    with open(os.path.join(work, "keys.json"), "w") as f:
        json.dump({"keys": [jwk]}, f)
    port = serve_keys(work)
    now = int(time.time())
    claims = {
        "iss": ISSUER,
        "aud": "virtx",
        "sub": "smoke",
        "email": "smoke@example.com",
        "email_verified": True,
        "iat": now,
        "exp": now + 3600,
    }
    token = jwt.encode(claims, key, algorithm="RS256", headers={"kid": "smoke"})
    config = {
        "listen": "0.0.0.0:8470",
        "home": "/var/lib/virtx",
        "oidc": {
            "issuer": ISSUER,
            "client_id": "virtx",
            "jwks_uri": f"http://host.docker.internal:{port}/keys.json",
        },
        "registry_mirror": "mirror.gcr.io",
    }
    with open(os.path.join(work, "server.json"), "w") as f:
        json.dump(config, f)
    os.chmod(os.path.join(work, "server.json"), 0o644)

    device = ["--device", "/dev/kvm"]
    group = ["--group-add", str(os.stat("/dev/kvm").st_gid)]
    try:
        start(work, *device, *group)
        user = docker(
            "exec", NAME, "sh", "-c", "id -u; grep CapEff /proc/self/status"
        ).stdout.split()
        check(
            user[:1] == ["1000"] and user[-1:] == ["0000000000000000"],
            f"the server runs as 1000 with no capabilities: {user}",
        )
        lines, code = asyncio.run(boot(token))
        check(
            code == 0 and lines == ["hello from a sandbox"],
            f"given /dev/kvm, a sandbox boots and runs echo: {lines}, {code}",
        )

        for kvm, without in [(group, "/dev/kvm"), (device, "/dev/kvm's group")]:
            start(work, *kvm)
            try:
                asyncio.run(boot(token))
                check(False, f"without {without}, creating a sandbox is refused")
            except virtx.VirtxError as e:
                check(
                    e.code == "boot_failed",
                    f"without {without}, creating a sandbox is refused: {e}",
                )
    finally:
        if failures:
            print(docker("logs", NAME, check=False).stderr)
        docker("rm", "-f", NAME, check=False)
        docker("volume", "rm", HOME, check=False)


main(sys.argv[1])
if failures:
    print(f"\n{len(failures)} failed")
    sys.exit(1)
