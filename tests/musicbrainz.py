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

from catalog import Service, postgres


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
                       HEYA_METADATA_MUSICBRAINZ_KEYRING=str(key),
                       HEYA_METADATA_METABRAINZ_TOKEN=secrets.token_urlsafe(24))
    service.cli("migrate")

    def cli(*args, ok=True):
        result = service.cli("musicbrainz", *map(str, args), success=ok)
        return json.loads(result) if result else None

    def snapshot(ok=True):
        cli("snapshot", "--directory", sandbox, "--types", "artist,release-group,release", ok=ok)

    def sync(head, limit=2, ok=True):
        (sandbox / "replication-info").write_text(json.dumps({"last_packet": f"replication-{head}-v2.tar.bz2"}))
        cli("sync", "--directory", sandbox, "--max-packets", limit, ok=ok)
        return cli("status")

    def packet(n):
        return sandbox / "json-dumps" / f"json-dump-{n}"

    def group(artist):
        return {"id": uid(3), "title": "夜", "artist-credit": [{"artist": {"id": uid(artist)}}]}

    artist = {"id": uid(1), "name": 'Artist\t"\\\n', "description": "abc" * 8000}
    artist["relations"] = [{"type": "streaming", "url": {"resource": "https://www.deezer.com/artist/381"}}]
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
    assert cli("get", "artist", uid(1)) == artist
    assert cli("groups", uid(1))[0]["id"] == uid(3)
    assert cli("releases", uid(3))[0]["id"] == uid(4)
    if service.env.get("HEYA_METADATA_MUSICBRAINZ_STORAGE") != "clickhouse":
        assert sql("SELECT pg_column_compression(body) FROM mb_index.document WHERE mbid='" + uid(1) + "'", "metadata") == "lz4"
    cli("snapshot", "--directory", sandbox, "--types", "artist", ok=False)

    # Interrupted publication, duplicate MBID, wrong signer, late bad marker.
    first = packet(11)
    changed = {**artist, "name": "Updated"}
    archive(first, "artist", 11, [changed, changed])
    archive(first, "release", 11, [release])
    archive(first, "release-group", 11, [group(2)])
    cli("apply", 11, first, ok=False)
    archive(first, "artist", 11, [changed])
    (first / "release-group.tar.xz.asc").write_text("wrong")
    cli("apply", 11, first, ok=False)
    archive(first, "release-group", 11, [group(2)], schema=2)
    cli("apply", 11, first, ok=False)
    archive(first, "release-group", 11, [group(2)])
    cli("apply", 12, first, ok=False)
    assert cli("get", "artist", uid(1)) == artist
    assert cli("status")["checkpoint"]["sequence"] == 10

    archive(packet(12), "artist", 12, [{**artist, "name": "Latest"}])
    status = sync(12, limit=1)
    assert status["checkpoint"]["sequence"] == 11
    cli("apply", 11, first)
    assert cli("status") == status
    assert cli("groups", uid(1)) == [] and cli("groups", uid(2))[0]["id"] == uid(3)
    assert sync(12) == status  # fresh missing stream waits
    assert sync(14, limit=1)["gaps"] == 2  # other signed evidence, record gaps
    archive(packet(12), "release", 12, [release])
    archive(packet(12), "release-group", 12, [group(2)])
    cli("apply", 12, packet(12))
    assert cli("status")["gaps"] == 0
    assert sync(15, ok=False)["checkpoint"]["sequence"] == 12  # entire hour absent

    # An inventory can trail sync. Preserve newer records and retire only
    # missing mirror rows that haven't been seen since that inventory.
    archive(sandbox, "artist", 11, [artist])
    archive(sandbox, "release", 11, [release])
    archive(sandbox, "release-group", 11, [group(1)])
    manifest(sandbox)
    snapshot()
    assert cli("get", "artist", uid(1))["name"] == "Latest"
    cli("get", "artist", uid(2), ok=False)
    assert cli("groups", uid(1)) == []
    assert cli("status")["checkpoint"]["sequence"] == 12
    assert sql("SELECT count(*) FROM entity", "metadata") == "0"
    print("MusicBrainz · JSONB/LZ4, signature pin, rollback, replay, gaps, credit replacement and reconciliation")


if __name__ == "__main__":
    with postgres() as (base, execute), tempfile.TemporaryDirectory() as work:
        execute("CREATE DATABASE metadata")
        run(Path(work), Service("heya-metadata", base + "/metadata"), execute)
