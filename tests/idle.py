"""Measure server and worker activity in a disposable, loopback-only database."""

import argparse
import json
import os
import subprocess as sp
import time
from pathlib import Path

from acceptance import Service, eventually, fixtures, postgres


def processes(binary):
    rows = sp.check_output(["ps", "-axo", "ppid=,pid=,rss=,time=,comm="], text=True)
    stats = []
    for row in rows.splitlines():
        parts = row.strip().split(maxsplit=4)
        if len(parts) == 5 and parts[0] == str(os.getpid()) and Path(parts[4]).name == Path(binary).name:
            stats.append({"pid": int(parts[1]), "rss_kib": int(parts[2]), "cpu": parts[3]})
    assert len(stats) == 2
    return stats


def idle(duration, interval):
    with postgres() as (base, sql), fixtures() as (origin, calls, _):
        sql("CREATE DATABASE metadata")
        service = Service("heya-metadata", base + "/metadata", HEYA_METADATA_FIXTURE_ORIGIN=origin)
        service.cli("migrate")
        with service.run("worker"), service.run("serve"):
            service.cli("movie", "ensure", "603")
            eventually(lambda: json.loads(service.cli("movie", "explain", "603"))["state"] == "ready")
            start = time.monotonic()
            while True:
                transactions = sql(
                    "select xact_commit+xact_rollback from pg_stat_database where datname='metadata'"
                )
                jobs = sql(
                    """select count(*) filter(where state in ('running','available','scheduled')),
                    (select head from stream), (select count(*) from source_record where state in ('queued','running'))
                    from river_job""",
                    "metadata",
                )
                elapsed = time.monotonic() - start
                state = {
                    "seconds": round(elapsed),
                    "processes": processes(service.binary),
                    "transactions": int(transactions),
                    "active_jobs_head_pending": jobs,
                    "calls": sum(calls.values()),
                }
                print(json.dumps(state), flush=True)
                assert state["calls"] == 1 and jobs == "0|1|0"
                if elapsed >= duration:
                    break
                time.sleep(min(interval, duration - elapsed))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--seconds", type=int, default=1800)
    parser.add_argument("--interval", type=int, default=300)
    args = parser.parse_args()
    idle(max(1, args.seconds), max(1, args.interval))
