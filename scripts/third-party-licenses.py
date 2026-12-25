#!/usr/bin/env python3
"""Collects the licenses of the libraries that are built into Atlas.

usage: scripts/third-party-licenses.py <output file>

Many of them ask that their copyright notice and license text accompany the
program, so scripts/build-release.sh puts the result into the packages.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

TARGET = "x86_64-unknown-linux-gnu"
LICENSE_FILE = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
RULE = "=" * 78

# For crates that name the MIT license but do not ship its text.
MIT = """\
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""


def libraries():
    """The packages from other projects that `atlas-gtk` links."""
    command = ["cargo", "metadata", "--format-version", "1", "--locked"]
    root = Path(__file__).resolve().parent.parent
    output = subprocess.check_output([*command, "--filter-platform", TARGET], cwd=root)
    metadata = json.loads(output)
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    pending = [
        id
        for id in metadata["workspace_members"]
        if packages[id]["name"] == "atlas-gtk"
    ]
    seen = set()
    while pending:
        id = pending.pop()
        if id in seen:
            continue
        seen.add(id)
        for dependency in nodes[id]["deps"]:
            if any(kind["kind"] is None for kind in dependency["dep_kinds"]):
                pending.append(dependency["pkg"])
    found = [packages[id] for id in seen if packages[id]["source"] is not None]
    return sorted(found, key=lambda package: (package["name"], package["version"]))


def license_texts(package):
    folder = Path(package["manifest_path"]).parent
    files = sorted(
        path for path in folder.iterdir() if path.is_file() and LICENSE_FILE.match(path.name)
    )
    texts = [path.read_text(encoding="utf-8", errors="replace").strip() for path in files]
    license = package["license"] or ""
    if not texts and "MIT" in license:
        texts = [MIT]
    # CC0 asks for nothing; everything else has to come with a text.
    if not texts and license != "CC0-1.0":
        sys.exit(f"error: no license text for {package['name']} ({license or 'unknown'})")
    return texts


def main():
    if len(sys.argv) != 2:
        sys.exit(f"usage: {sys.argv[0]} <output file>")
    packages = libraries()
    users = {}
    lines = [
        "Atlas is built with these open source libraries. The license texts follow the list.",
        "",
        "Rust standard library: MIT OR Apache-2.0, The Rust Project Developers",
    ]
    for package in packages:
        name = f"{package['name']} {package['version']}"
        authors = ", ".join(re.sub(r"\s*<[^>]*>", "", author) for author in package["authors"])
        license = package["license"] or "see below"
        lines.append(f"{name}: {license}" + (f", {authors}" if authors else ""))
        for text in license_texts(package):
            users.setdefault(text, []).append(name)
    for text, names in users.items():
        lines += ["", RULE, *dict.fromkeys(names), RULE, "", text]
    Path(sys.argv[1]).write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"{sys.argv[1]}: {len(packages)} libraries, {len(users)} license texts")


if __name__ == "__main__":
    main()
