#!/usr/bin/env python3
import gzip
import io
import re
import socket
import sys
import tarfile
import zlib


PATTERNS = (
    rb"/(?:Users|home)/(?!runner/)[^/\\\x00-\x1f]+(?:/|\x00|$)",
    rb"(?i)(?:[a-z]:[/\\]|\\)(?:Users|Documents and Settings)[/\\][^/\\\x00-\x1f]+(?:[/\\]|\x00|$)",
    rb"(?i)git\+iroh://[0-9a-f]{64}(?![0-9a-f])",
    rb"(?i)(?<![a-z0-9_])[0-9a-f]{64}(?![a-z0-9_])",
)


def main(path):
    with gzip.open(path, "rb") as archive:
        contents = archive.read()
    hostname = socket.gethostname().split(".", 1)[0].encode().lower()
    common = {b"localhost", b"runner"}
    patterns = PATTERNS
    if len(hostname) >= 5 and hostname not in common:
        patterns += (rb"(?i)(?<![a-z0-9-])" + re.escape(hostname) + rb"(?![a-z0-9-])",)
    return tarfile.is_tarfile(io.BytesIO(contents)) and not any(
        re.search(pattern, contents) for pattern in patterns
    )


if __name__ == "__main__":
    try:
        passed = len(sys.argv) == 2 and main(sys.argv[1])
    except (OSError, EOFError, MemoryError, zlib.error):
        passed = False
    if not passed:
        sys.exit("Archive privacy check failed.")
