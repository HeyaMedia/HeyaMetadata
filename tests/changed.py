#!/usr/bin/env python3
"""Check this checkout against origin/main. All heavy tests still run on GitHub."""

import argparse
import json
import os
from pathlib import Path
import re
import sqlite3
import subprocess
import sys
import time
import tempfile

import gzip

ROOT = Path(__file__).resolve().parents[1]
BASE = "origin/main"
CACHE = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "heya/test-coverage"
MAX_AGE = 36 * 3600
MAP = CACHE / "metadata-service.json.gz"
GUARD = "document_fields::a_full_record_of_each_kind_keeps_its_fields"
AREAS = {
    "more": ("lead", "more_sources", "wikipedia_backfill"),
    "main": {"lead", "pages"}, "lead": {"lead"}, "service": {"access", "lead"},
    "support": {"access", "lead"}, "fixtures": {"lookups", "more_sources"},
    "db": {"lead", "changes"}, "auth": {"access"}, "budget": {"open_limits", "limits"},
    "jobs": {"gates", "limits"}, "limits": {"open_limits"}, "edge": {"musicbrainz_api"},
    "sources": {"more_sources", "refusals"}, "worker": {"gates", "limits", "lead"},
    "provider": {"gates", "refusals", "more_sources"}, "turns": {"limits", "gates"},
    "musicbrainz": {"musicbrainz_api", "mirror"}, "lookup": {"lookups", "store_search"},
    "discography": {"edition_songs", "part_releases", "release_kinds"},
    "editions": {"edition_songs"}, "recordings": {"song_families"},
    "people": {"people_join", "portraits"}, "anime": {"anime_entries"},
    "orders": {"season_order"}, "viewing_orders": {"season_order"},
    "music": {"album_series", "artist_join", "song_families"},
    "read": {"catalog_lists"}, "browse": {"catalog_lists"}, "page": {"pages"},
    "ui": {"pages"}, "shared": {"share"}, "api": {"lookups", "changes"},
    "documents": {"changes"}, "sync": {"changes"}, "save": {"changes"},
    "pending_changes": {"changes"}, "wikipedia": {"wikipedia_backfill"},
    "receipt": {"access", "lookups"}, "shop_proof": {"shop_pages"},
    "idle": {"opt_in"}, "contract": {"access"},
}


def run(*args, **kwargs):
    if args[0] == "cargo" and (profile := os.environ.get("HEYA_CARGO_PROFILE_CONFIG")):
        args = ("cargo", "--config", profile, *args[1:])
    proc = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, **kwargs)
    if proc.returncode:
        # Keep test assertion messages, compiler diagnostics and the failing command.
        for stream in (proc.stdout, proc.stderr):
            failed = stream.partition("\nfailures:\n")
            for line in (failed[2] if failed[1] else stream).splitlines():
                if not line.startswith(('{"reason":', "   Compiling ", "    Checking ")):
                    print(line, file=sys.stderr)
        raise ValueError(f"{Path(args[0]).name} failed ({proc.returncode})")
    return proc.stdout


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip("\n")


def changes():
    tracked = git("diff", "--name-only", "--no-renames", "-z", BASE, "--")
    others = git("ls-files", "-z", "--others", "--exclude-standard")
    return set((tracked + others).split("\0")) - {""}


def publish(database, cache, expected):
    """Only share complete recordings. No absolute source paths or test output."""
    with sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True) as db:
        sha = git("rev-parse", "HEAD")
        records = db.execute(
            "SELECT DISTINCT test_name,source_file FROM test_regions "
            "WHERE collect_sha=? AND binary_id='heya-metadata::service' ORDER BY test_name,source_file", (sha,)
        )
        files = {}
        for name, path in records:
            if name in expected:
                files.setdefault(path, []).append(name)
    missing = expected - {name for names in files.values() for name in names}
    if not expected or missing or "src/main.rs" not in files:
        raise ValueError(f"incomplete server coverage ({len(missing)} tests missing)")
    data = {"recorded": database.stat().st_mtime, "base": git("rev-parse", BASE),
            "sha": sha, "files": files}
    cache.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=cache.parent, delete=False) as tmp:
        tmp.write(gzip.compress(json.dumps(data, separators=(",", ":")).encode()))
    os.replace(tmp.name, cache)


def recording(cache):
    try:
        data = json.loads(gzip.decompress(cache.read_bytes()))
        if not 0 <= time.time() - data["recorded"] <= MAX_AGE:
            return {}, "stale recording"
        if subprocess.run(["git", "merge-base", "--is-ancestor", data["base"], BASE],
                          stderr=subprocess.DEVNULL).returncode:
            return {}, "unrelated recording"
        if not isinstance(data["files"], dict) or not all(
                isinstance(v, list) and all(isinstance(n, str) for n in v)
                for v in data["files"].values()):
            return {}, "invalid recording"
        return data["files"], "recording"
    except FileNotFoundError:
        return {}, "no recording"
    except (OSError, EOFError, ValueError, KeyError, TypeError):
        return {}, "invalid recording"


def names(program):
    return {s.removesuffix(": test") for s in run(program, "--list", "--format", "terse").splitlines()
            if s.endswith(": test")}


def guards(paths):
    run("git", "diff", "--check", BASE, "--")
    run("cargo", "fmt", "--all", "--check")
    migrations = sorted(p for p in paths if p.startswith("migrations/") and p.endswith(".sql"))
    frozen = set(git("ls-tree", "-r", "--name-only", BASE, "--", "migrations").splitlines())
    if frozen.intersection(migrations):
        raise ValueError("An existing migration changed. Add a new migration instead.")
    highest = max(int(p.split("/")[1].split("_")[0]) for p in frozen if p.endswith(".sql"))
    for path in migrations:
        number = int(Path(path).name.split("_")[0])
        if number <= highest:
            raise ValueError(f"{path} needs a new, unique migration number above {highest}")
        highest = number



def test(program, chosen):
    if not chosen:
        return
    threads = os.environ.get("RUST_TEST_THREADS", "12")
    out = run(program, "--include-ignored", f"--test-threads={threads}", "--exact", *sorted(chosen))
    ran = re.search(r"^test result: ok\. (\d+) passed", out, re.M)
    if not ran or int(ran[1]) != len(chosen):
        raise ValueError(f"{program} did not run all {len(chosen)} selected tests")


def artifacts():
    programs = {}
    out = run("cargo", "test", "--locked", "--workspace", "--no-run",
              "--message-format=json-render-diagnostics")
    for line in out.splitlines():
        if line.startswith("{"):
            item = json.loads(line)
            if item.get("executable") and item["profile"]["test"]:
                programs[item["target"]["name"]] = item["executable"]
    return programs


def choose(paths, names, files):
    guards = {t for t in names["heya-metadata"] if t.startswith("http::contract::")}
    if not guards or GUARD not in names["service"] or not names["protocol"]:
        raise ValueError("Check the API, document and protocol guards in tests/changed.py.")
    selected = {k: set(names[k]) for k in ("protocol", "heya_metadata_api", "heya_metadata_client")}
    selected.update({"heya-metadata": guards, "service": {GUARD}})
    notes = []
    for path in sorted(paths):
        if path in ("scripts/dev", "tests/dev.rs", "Makefile") or path.startswith("src/bin/"):
            for k in ("dev", "heya-dev"):
                selected[k] = names[k]
            continue
        if not path.startswith(("src/", "tests/service", "crates/", "migrations/", "viewing-orders/")):
            continue
        parts = set(Path(path).with_suffix("").parts) - {
            "src", "tests", "crates", "mod", "http", "catalog", "movies",
        }
        if path.startswith("tests/service/"):
            parts.discard("service")
        if path.startswith("migrations/"):
            parts.add("db")
        if path.startswith("viewing-orders/"):
            parts.add("orders")
        areas = parts | {alias for p in parts for alias in AREAS.get(p, ())}
        service = {t for t in names["service"] if t.split("::")[0] in areas}
        if path not in {"src/main.rs", "tests/service.rs", "tests/service/support.rs"}:
            service.update(set(files.get(path, ())) & names["service"])
        units = {t for t in names["heya-metadata"] if areas.intersection(t.split("::")[:-1])}
        for t in sorted(service):
            if t.startswith("opt_in::"):
                notes.append(f"Skipped opt-in test {t}.")
                service.remove(t)
        if not (service - {GUARD} or units or path.startswith("crates/")):
            notes.append(f"No local test covers {path}, GitHub checks it.")
        selected["service"].update(service)
        selected["heya-metadata"].update(units)
    return selected, " ".join(notes)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--list", action="store_true", help="show tests without running them")
    mode.add_argument("--record", action="store_true", help="refresh the service coverage map")
    mode.add_argument("--publish", type=Path, help="share a finished cargo-affected coverage.db")
    args = parser.parse_args()
    os.chdir(ROOT)
    os.nice(max(0, 10 - os.nice(0)))
    os.environ["HEYA_TEST_LOOPBACK"] = "1"
    start = time.monotonic()
    paths = changes()
    if not args.list:
        guards(paths)
    build = time.monotonic()
    programs = artifacts()
    built = time.monotonic()
    tests = {k: names(p) for k, p in programs.items()}
    service = {t for t in tests["service"] if not t.startswith("opt_in::")}
    if args.record or args.publish:
        if git("status", "--porcelain"):
            raise ValueError("Record from a clean checkout.")
        if args.record:
            run("cargo", "affected", "collect", "--", "--locked", "-p", "heya-metadata",
                "--test", "service", "--run-ignored", "all",
                "--no-fail-fast", "-E", "not test(/^opt_in::/)")
        publish(args.publish or ROOT / "target/affected/coverage.db", MAP, service)
        print(f"Recorded {len(service)} service tests in {MAP} ({MAP.stat().st_size} bytes)")
        return
    files, reason = recording(MAP)
    selected, notes = choose(paths, tests, files)
    if args.list:
        if notes:
            print(notes, file=sys.stderr)
        for k, values in selected.items():
            for value in sorted(values):
                print(k, value)
        return
    testing = time.monotonic()
    for k, values in selected.items():
        test(programs[k], values)
    end = time.monotonic()
    print(f"Passed {sum(map(len, selected.values()))} tests including guards in {end-start:.1f}s "
          f"(build {built-build:.1f}s, tests {end-testing:.1f}s, {reason}, module matches). "
          f"GitHub runs the other {len(service-selected['service'])} service tests, remaining "
          f"workspace tests and Clippy. {notes}".rstrip())


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, sqlite3.Error, subprocess.CalledProcessError) as error:
        sys.exit(f"test-changed failed: {error}")
