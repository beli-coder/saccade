#!/usr/bin/env python3
"""Build assets/python-bundle.zip, the bundled Python + SymPy runtime.

Saccade embeds this archive (include_bytes!) and unpacks it on first use to
%APPDATA%\\Saccade\\tools\\python, so the `sympy` tool works with no Python
installed and no setup by the user.

Contents (all Windows x64, fetched from their official release URLs):
  * python.org embeddable Python 3.12.10
  * sympy 1.14.0 wheel (pure Python) + mpmath 1.3.0 wheel (SymPy dependency)

Test suites inside sympy/mpmath are removed to keep the binary smaller.

Run from the repository root:  python3 scripts/make-python-bundle.py
"""

import hashlib
import io
import os
import shutil
import sys
import tempfile
import urllib.request
import zipfile

PYTHON_VERSION = "3.12.10"
PYTHON_URL = (
    f"https://www.python.org/ftp/python/{PYTHON_VERSION}/python-{PYTHON_VERSION}-embed-amd64.zip"
)
PYTHON_SHA256 = "4acbed6dd1c744b0376e3b1cf57ce906f9dc9e95e68824584c8099a63025a3c3"

SYMPY_VERSION = "1.14.0"
SYMPY_URL = (
    "https://files.pythonhosted.org/packages/a2/09/77d55d46fd61b4a135c444fc97158ef34a095e5681d0a6c10b75bf356191/"
    f"sympy-{SYMPY_VERSION}-py3-none-any.whl"
)
SYMPY_SHA256 = "e091cc3e99d2141a0ba2847328f5479b05d94a6635cb96148ccb3f34671bd8f5"

MPMATH_VERSION = "1.3.0"
MPMATH_URL = (
    "https://files.pythonhosted.org/packages/43/e3/7d92a15f894aa0c9c4b49b8ee9ac9850d6e63b03c9c32c0367a13ae62209/"
    f"mpmath-{MPMATH_VERSION}-py3-none-any.whl"
)
MPMATH_SHA256 = "a0b2b9fe80bbcd81a6647ff13108738cfb482d481d826cc0e02f5b35e5c88d2c"

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "assets", "python-bundle.zip")


def fetch(url: str, expected_sha: str, dest: str) -> None:
    print("fetching", url)
    with urllib.request.urlopen(url) as r:
        data = r.read()
    got = hashlib.sha256(data).hexdigest()
    if got != expected_sha:
        sys.exit(f"sha256 mismatch for {url}: got {got}, expected {expected_sha}")
    with open(dest, "wb") as f:
        f.write(data)


def main() -> None:
    work = tempfile.mkdtemp(prefix="saccade-pybundle-")
    try:
        root = os.path.join(work, "python")
        os.makedirs(root)
        files = []
        for name, url, sha in [
            ("python-embed.zip", PYTHON_URL, PYTHON_SHA256),
            ("sympy.whl", SYMPY_URL, SYMPY_SHA256),
            ("mpmath.whl", MPMATH_URL, MPMATH_SHA256),
        ]:
            dest = os.path.join(work, name)
            fetch(url, sha, dest)
            with zipfile.ZipFile(dest) as z:
                z.extractall(root)
            files.append(dest)

        # Drop the wheels' test suites: not needed at runtime, ~11 MB unpacked.
        for pkg in ("sympy", "mpmath"):
            for dirpath, dirnames, _ in os.walk(os.path.join(root, pkg)):
                if "tests" in dirnames:
                    dirnames.remove("tests")
                    shutil.rmtree(os.path.join(dirpath, "tests"))

        os.makedirs(os.path.dirname(OUT), exist_ok=True)
        entries = []
        for dirpath, _, filenames in os.walk(root):
            for fn in filenames:
                p = os.path.join(dirpath, fn)
                arc = os.path.relpath(p, work).replace(os.sep, "/")
                entries.append((arc, p))
        entries.sort()
        # Fixed timestamp so rebuilds are reproducible.
        stamp = (2025, 4, 8, 12, 42, 0)
        with zipfile.ZipFile(OUT, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
            for arc, p in entries:
                zi = zipfile.ZipInfo(arc, date_time=stamp)
                zi.compress_type = zipfile.ZIP_DEFLATED
                zi.external_attr = 0o644 << 16
                with open(p, "rb") as f:
                    z.writestr(zi, f.read())
        digest = hashlib.sha256(open(OUT, "rb").read()).hexdigest()
        print(f"wrote {OUT}: {len(entries)} files, {os.path.getsize(OUT)} bytes, sha256 {digest}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
