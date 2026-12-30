from virtx import BasicAuth, BearerAuth, ImageDigest, ImageTag, Recipe, image_name


def test_a_full_sha512_digest_is_named_a_digest() -> None:
    digest = "sha512:" + "a" * 128
    assert image_name(digest) == ImageDigest(digest)


def test_an_upper_case_or_named_digest_is_named_a_tag() -> None:
    upper = "sha256:" + "A" * 64
    named = "alpine@sha256:" + "0" * 64
    assert image_name(upper) == ImageTag(upper)
    assert image_name(named) == ImageTag(named)


def test_an_image_name_is_taken_as_it_is() -> None:
    tag = ImageTag("alpine:3.20")
    digest = ImageDigest("sha256:" + "0" * 64)
    assert image_name(tag) is tag
    assert image_name(digest) is digest


def test_an_image_name_is_written_as_the_wire_has_it() -> None:
    digest = "sha256:" + "0" * 64
    assert ImageTag("alpine:3.20").to_dict() == {"type": "tag", "tag": "alpine:3.20"}
    assert ImageDigest(digest).to_dict() == {"type": "digest", "digest": digest}


def test_a_recipe_collects_its_steps_as_the_wire_has_them() -> None:
    recipe = Recipe("alpine:3.20")
    assert recipe.run("apk add jq") is recipe
    assert recipe.run("install", mounts=[{"id": "npm"}]) is recipe
    assert recipe.env("A", "1") is recipe
    assert recipe.workdir("/app") is recipe
    assert recipe.copy("/src/tool", "/usr/bin/") is recipe
    assert recipe.to_dict() == {
        "v": 1,
        "base": "alpine:3.20",
        "steps": [
            {"run": "apk add jq"},
            {"run_with_secrets": {"command": "install", "mounts": [{"id": "npm"}]}},
            {"env": {"key": "A", "value": "1"}},
            {"workdir": "/app"},
            {"copy": {"from": "/src/tool", "to": "/usr/bin/"}},
        ],
    }


def test_a_recipe_copies_the_steps_it_is_made_with() -> None:
    steps = [{"run": "apk add jq"}]
    recipe = Recipe("alpine:3.20", steps)
    recipe.run("apk add curl")
    assert steps == [{"run": "apk add jq"}]


def test_registry_credentials_keep_their_secret_out_of_their_repr() -> None:
    basic = BasicAuth("me", "s3cret")
    assert basic.to_dict() == {"type": "basic", "username": "me", "password": "s3cret"}
    assert "s3cret" not in repr(basic)

    bearer = BearerAuth("tok")
    assert bearer.to_dict() == {"type": "bearer", "token": "tok"}
    assert "tok" not in repr(bearer)
