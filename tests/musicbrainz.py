"""Offline snapshot, hourly and recovery checks on disposable PostgreSQL."""
import hashlib
import io
import json
import os
import secrets
from pathlib import Path
import tarfile
import tempfile
from uuid import UUID

from catalog import Api, Service, Stub, postgres


def uid(n):
    return str(UUID(int=n))


def archive(directory, kind, sequence, rows, schema=1):
    directory.mkdir(exist_ok=True, parents=True)
    file = directory / (kind + ".tar.xz")
    with tarfile.open(file, "w:xz") as tar:
        for name, value in [
            ("SCHEMA_SEQUENCE", "31\n"),
            ("REPLICATION_SEQUENCE", str(sequence)),
            ("mbdump/" + kind, "\n".join(json.dumps(row) for row in rows)),
            ("JSON_DUMPS_SCHEMA_NUMBER", str(schema)),
        ]:
            data = value.encode()
            header = tarfile.TarInfo(name)
            header.size = len(data)
            tar.addfile(header, io.BytesIO(data))
    Path(str(file) + ".asc").write_text("ok")


def manifest(directory):
    (directory / "SHA256SUMS").write_text("".join(
        f"{hashlib.sha256(file.read_bytes()).hexdigest()} *{file.name}\n"
        for file in sorted(directory.glob("*.tar.xz"))
    ))
    (directory / "SHA256SUMS.asc").write_text("ok")


def link(kind, target, value):
    """A relationship as an export writes it. Each type has its own ID."""
    types = ["member of band", "free streaming", "lyrics", "purchase for download",
             "official homepage", "performance"]
    return {"type": kind, "type-id": uid(9000 + types.index(kind)), "target-type": target,
            "direction": "forward", target: value}


def empties(directory, sequence):
    """A packet carries every type. These are the ones this script never fills."""
    for kind in ("area", "event", "instrument", "label", "place", "recording", "series", "work"):
        archive(directory, kind, sequence, [])


def run(sandbox, service, sql):
    # Fake only the gpgv subprocess. Exercise actual pinning, checksum checks,
    # streamed COPY, SQL publication and CLI against generated tar.xz archives.
    key = sandbox / "keyring"
    key.touch()
    verifier = sandbox / "gpgv"
    verifier.write_text("""#!/bin/sh
set -eu
test -z "${HEYA_METADATA_METABRAINZ_TOKEN:-}"
test -z "${HEYA_METADATA_DATABASE_URL:-}"
test -z "${HEYA_METADATA_TMDB_TOKEN:-}"
test -z "${APP_PASSWORD:-}"
signer=D5E63B4BDCCE195642948684B8FC2375C777580F
case "$(cat "$5")" in
    ok) ;;
    wrong) signer=ABC ;;
    *) exit 1 ;;
esac
echo "[GNUPG:] VALIDSIG $signer 2026-01-01 1 0 4 0 1 10 00 $signer"
""")
    verifier.chmod(0o700)
    service.env.update(PATH=str(sandbox) + os.pathsep + os.environ["PATH"],
                       APP_PASSWORD="fixture", HEYA_METADATA_TMDB_TOKEN="fixture",
                       HEYA_METADATA_MUSICBRAINZ_KEYRING=str(key),
                       HEYA_METADATA_METABRAINZ_TOKEN=secrets.token_urlsafe(24))
    service.cli("migrate")

    def cli(*args, ok=True):
        result = service.cli("musicbrainz", *map(str, args), success=ok)
        answer = json.loads(result) if result else None
        # The size on disk moves with every write and says nothing here.
        if isinstance(answer, dict):
            answer.pop("storage_bytes", None)
        return answer

    def snapshot(*more, ok=True):
        cli("snapshot", "--directory", sandbox, "--types", "artist,release-group,release", *more, ok=ok)

    def sync(head, limit=2, ok=True):
        (sandbox / "replication-info").write_text(json.dumps({"last_packet": f"replication-{head}-v2.tar.bz2"}))
        cli("sync", "--directory", sandbox, "--max-packets", limit, ok=ok)
        return cli("status")

    def packet(n):
        return sandbox / "json-dumps" / f"json-dump-{n}"

    def group(artist):
        return {"id": uid(3), "title": "夜", "artist-credit": [{"artist": {"id": uid(artist)}}]}

    artist = {"id": uid(1), "name": 'Artist\t"\\\n', "description": "abc" * 8000}
    artist["relations"] = [{"type": "streaming", "type-id": uid(8), "target-type": "url", "direction": "forward", "url": {"id": uid(9), "resource": "https://www.deezer.com/artist/381"}}]
    another = {"id": uid(2), "name": "Second"}
    release = {"id": uid(4), "title": "Edition", "release-group": {"id": uid(3)}}
    assert cli("status") == {"checkpoint": None}
    cli("snapshot", "--types", "../other", ok=False)
    archive(sandbox, "artist", 10, [artist, another])
    archive(sandbox, "release", 10, [release])
    archive(sandbox, "release-group", 10, [group(1)], schema=2)
    manifest(sandbox)
    snapshot(ok=False)  # unsupported marker after the last row
    archive(sandbox, "release-group", 11, [group(1)])
    snapshot(ok=False)  # correct file, stale checksum
    manifest(sandbox)
    snapshot(ok=False)  # mixed sequences
    assert cli("status") == {"checkpoint": None}
    archive(sandbox, "release-group", 10, [group(1)])
    manifest(sandbox)
    snapshot()
    assert cli("get", "artist", uid(1))["name"] == artist["name"]
    assert cli("groups", uid(1))[0]["id"] == uid(3)
    assert cli("releases", uid(3))[0]["id"] == uid(4)

    # Interrupted publication, wrong signer, late bad marker.
    first = packet(11)
    changed = {**artist, "name": "Updated"}
    empties(first, 11)
    archive(first, "release", 11, [release])
    archive(first, "release-group", 11, [group(2)])
    archive(first, "artist", 11, [changed])
    (first / "release-group.tar.xz.asc").write_text("wrong")
    cli("apply", 11, first, ok=False)
    archive(first, "release-group", 11, [group(2)], schema=2)
    cli("apply", 11, first, ok=False)
    archive(first, "release-group", 11, [group(2)])
    cli("apply", 12, first, ok=False)
    assert cli("get", "artist", uid(1))["name"] == artist["name"]
    assert cli("status")["checkpoint"]["sequence"] == 10

    archive(packet(12), "artist", 12, [{**artist, "name": "Latest"}])
    empties(packet(12), 12)
    status = sync(12, limit=1)
    assert status["checkpoint"]["sequence"] == 11
    cli("apply", 11, first)
    assert cli("status") == status
    assert cli("groups", uid(1)) == [] and cli("groups", uid(2))[0]["id"] == uid(3)
    partial = sync(12)
    assert partial["checkpoint"]["sequence"] == 12
    assert partial["omissions_by_kind"] == {"release": 1, "release-group": 1}
    assert partial["files_to_recheck"] == partial["gaps"] == 2
    assert sync(13) == partial  # no signed data for hour 13
    archive(packet(12), "release", 12, [release])
    repaired = sync(13)
    assert repaired["checkpoint"]["sequence"] == 12
    assert repaired["omissions_by_kind"] == {"release-group": 1}
    assert repaired["files_to_recheck"] == 1
    archive(packet(12), "release-group", 12, [group(2)])
    cli("apply", 12, packet(12))
    assert cli("status")["gaps"] == 0
    assert sync(15)["checkpoint"]["sequence"] == 12  # the hour is absent: wait for it

    # An inventory can trail sync. Preserve newer records and retire only
    # missing mirror rows that haven't been seen since that inventory.
    prolific = {"id": uid(1000), "name": "Prolific", "aliases": [{"name": "Pen & Ink"}]}
    prolific["relations"] = [link("member of band", "artist", {"id": uid(1), "name": "Latest"})]
    unlinked = {
        "id": uid(1001), "name": "Archive <Trio>", "aliases": [{"name": "Orkestret"}, {"name": "Prolific"}],
        "disambiguation": "Danish group", "raw-field": "private fixture data",
        "relations": [link("member of band", "artist", prolific), *(
            link(kind, "url", {"id": uid(9100 + i), "resource": resource})
            for i, (kind, resource) in enumerate((
                ("free streaming", "https://www.deezer.com/artist/12345"),
                ("lyrics", "https://genius.com/artists/Archive"),
                ("purchase for download", "https://open.qobuz.com/artist/12345"),
                ("official homepage", "javascript:alert(1)"))))],
    }
    albums = [{
        "id": uid(2000 + i), "title": f"Album {i}", "first-release-date": str(1900 + i),
        "artist-credit": [{"artist": prolific}], "primary-type": "Album",
    } for i in range(116)]
    editions = [{
        "id": uid(3000 + i), "title": f"Edition {i}", "date": str(1900 + i),
        "release-group": {"id": albums[-1]["id"]},
    } for i in range(103)]
    editions[-1].update({
        "artist-credit": [{"artist": prolific}], "country": "DK",
        "media": [{"position": 1, "format": "CD", "tracks": [{
            "id": uid(4000), "number": "A1", "position": 1, "title": "First <track>",
            "recording": {
                "id": uid(4001), "title": "Studio & Live", "length": 185000,
                "artist-credit": [{"artist": prolific}], "isrcs": ["DKXXX0400001"],
                "relations": [link("performance", "work", {"id": uid(4002), "title": "First work"})],
            },
        }]}],
    })
    # This old credit was replaced at sequence 12. It must not be counted
    # in the CLI listing or in either page of the local provider result.
    old = group(1)
    old["artist-credit"].append({"artist": prolific})
    various = {"id": "89ad4ac3-39f7-470e-963a-56509c546377", "name": "Various Artists"}
    compilations = [
        {"id": uid(5000 + i), "title": f"Sampler {i}", "first-release-date": str(1980 + i),
         "artist-credit": [{"artist": various}], "primary-type": "Album"}
        for i in range(25)
    ]
    archive(sandbox, "artist", 11, [artist, prolific, unlinked, various])
    archive(sandbox, "release", 11, [release, *editions])
    archive(sandbox, "release-group", 11, [old, *albums, *compilations])
    manifest(sandbox)
    # One of five artists is gone from this export. That much needs a yes.
    snapshot(ok=False)
    snapshot("--allow-removals")
    assert cli("get", "artist", uid(1))["name"] == "Latest"
    cli("get", "artist", uid(2), ok=False)
    assert cli("groups", uid(1)) == []
    assert [g["id"] for g in cli("groups", prolific["id"])] == [g["id"] for g in reversed(albums)]
    assert [r["id"] for r in cli("releases", albums[-1]["id"])] == [r["id"] for r in reversed(editions)]
    assert cli("status")["checkpoint"]["sequence"] == 12
    del service.env["HEYA_METADATA_TMDB_TOKEN"], service.env["APP_PASSWORD"]
    print("MusicBrainz · signature pin, rollback, replay, gaps, credit replacement and reconciliation")


def paging(service):
    token = service.cli("client", "add", "paging").strip()
    stub = Stub()
    with stub.serve() as origin:
        service.env.update(HEYA_METADATA_FIXTURE_ORIGIN=origin)
        with service.run("serve") as url, service.run("worker"):
            api = Api(url, token)
            # Our copy holds every release group and edition, so nothing is
            # fetched in pages and MusicBrainz is never asked.
            record = api.get("/v1/catalog/" + uid(1000))["record"]
            assert record["counts"]["release_group"] == 116, record["counts"]
            record = api.get("/v1/catalog/" + uid(2115))["record"]
            assert record["counts"]["release"] == 103, record["counts"]
            assert not any("/ws/" in str(call) for call in stub.calls), stub.calls
    print("MusicBrainz · complete artist and edition counts, no requests to MusicBrainz")


if __name__ == "__main__":
    with postgres() as (base, execute), tempfile.TemporaryDirectory() as work:
        execute("CREATE DATABASE metadata")
        metadata = Service("heya-metadata", base + "/metadata")
        run(Path(work), metadata, execute)
        paging(metadata)
