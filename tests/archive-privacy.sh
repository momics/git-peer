#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

python3 - "$stage" <<'PY'
import gzip
import io
from pathlib import Path
import sys
import tarfile

stage = Path(sys.argv[1])
samples = {
    "safe": b"/home/runner/repo /Users/runner/repo git+iroh://<peer>/repo",
    "mac": b"/Users/example/repo",
    "linux": b"/home/runner-extra/repo",
    "windows": rb"C:\Users\Example User\repo",
    "link": b"git+iroh://" + b"a1" * 32 + b"/repo",
    "hex": b"key=" + b"b2" * 32,
    "metadata": b"content",
}
for name, data in samples.items():
    with tarfile.open(stage / (name + ".tar.gz"), "w:gz") as archive:
        member = tarfile.TarInfo("sample")
        member.size = len(data)
        if name == "metadata":
            member.uname = "/home/example/"
        archive.addfile(member, io.BytesIO(data))
(stage / "invalid.tar.gz").write_bytes(b"not gzip")
(stage / "non-tar.tar.gz").write_bytes(gzip.compress(b"not a tar archive"))
PY

python3 "$root/scripts/check-archive.py" "$stage/safe.tar.gz"
for case in mac linux windows link hex metadata invalid non-tar; do
    if python3 "$root/scripts/check-archive.py" "$stage/$case.tar.gz" >"$stage/log" 2>&1; then
        printf 'Expected archive rejection for %s\n' "$case" >&2
        exit 1
    fi
    test "$(cat "$stage/log")" = 'Archive privacy check failed.'
done

printf '%s\n' '/home/example/repo' > "$stage/blocked"
if "$root/scripts/package.sh" "$stage/blocked" synthetic "$stage/blocked-output" >"$stage/log" 2>&1; then
    printf '%s\n' 'Packaging accepted a blocked archive.' >&2
    exit 1
fi
test "$(cat "$stage/log")" = 'Archive privacy check failed.'
test -z "$(ls -A "$stage/blocked-output")"

printf '%s\n' 'Synthetic executable' > "$stage/clean"
"$root/scripts/package.sh" "$stage/clean" synthetic "$stage/output"
test -s "$stage/output/git-peer-synthetic.tar.gz.sha256"
python3 - "$stage/output/git-peer-synthetic.tar.gz" <<'PY'
import sys
import tarfile

with tarfile.open(sys.argv[1]) as archive:
    for member in archive:
        assert (member.uid, member.gid, member.uname, member.gname) == (0, 0, "", "")
        assert not member.pax_headers
PY
