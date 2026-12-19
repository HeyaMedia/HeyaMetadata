"""Rebuild the blinded edition sample from a local JSONL export of public fields.

Input rows contain artist ID, name, release-group ID, title, type, dated editions
([release ID, title, date, country]), artwork presence and credit count. No raw
provider documents, private cache keys or credentials belong in this file.
"""
import gzip
import json
import sys
from collections import defaultdict
from hashlib import sha256
from pathlib import Path


def sample(lines):
    artists = defaultdict(dict)
    for line in lines:
        artist, _, group, _, role, editions, art, credits = json.loads(line)
        if role not in ("album", "ep", "single") or not editions:
            continue
        if int(sha256(artist.encode()).hexdigest()[:8], 16) % 8:
            continue
        records = artists[artist].setdefault(group, [role, {}, art, credits])
        for uid, name, date, country in editions:
            records[1][uid] = [name, date, country]
    for artist, groups in sorted(artists.items()):
        if len(groups) < 2:
            continue
        yield [[role, [rows[k] for k in sorted(rows)], art, credits]
               for _, (role, rows, art, credits) in sorted(groups.items())]


if __name__ == "__main__":
    data = list(sample(sys.stdin))
    assert len(data) >= 300 and sum(map(len, data)) >= 4000
    payload = json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode()
    file = Path(__file__).with_name("editions.json.gz")
    file.write_bytes(gzip.compress(payload, mtime=0))
    print(len(data), "artists", sum(map(len, data)), "groups", file.stat().st_size, "compressed bytes")
