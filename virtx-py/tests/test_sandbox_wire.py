from virtx import PortSpec, SandboxVolume
from virtx.sandbox import create_args


def test_a_port_on_local_writes_its_side_and_optional_label() -> None:
    assert PortSpec(5432, on="local").to_dict() == {"port": 5432, "on": "local"}
    assert PortSpec(5432, label="db", on="local").to_dict() == {
        "port": 5432,
        "on": "local",
        "label": "db",
    }


def test_create_args_omits_unset_members() -> None:
    assert create_args("alpine:3.20") == {
        "image": {"type": "tag", "tag": "alpine:3.20"},
        "network": True,
        "ports": [],
        "volumes": [],
        "abins": [],
    }


def test_create_args_writes_ports_and_named_volumes() -> None:
    assert create_args(
        "alpine:3.20",
        name="a",
        network=False,
        ports=[80, PortSpec(5432, on="local")],
        vcpus=2,
        volumes=[SandboxVolume("data", "/data"), {"volume": "v", "path": "/v"}],
        abins=["browser"],
    ) == {
        "image": {"type": "tag", "tag": "alpine:3.20"},
        "name": "a",
        "network": False,
        "ports": [80, {"port": 5432, "on": "local"}],
        "vcpus": 2,
        "volumes": [
            {"volume": "data", "path": "/data", "readonly": False},
            {"volume": "v", "path": "/v"},
        ],
        "abins": ["browser"],
    }


def test_create_args_names_an_image_by_its_digest() -> None:
    digest = "sha256:" + "0123456789abcdef" * 4

    assert create_args(digest)["image"] == {"type": "digest", "digest": digest}
