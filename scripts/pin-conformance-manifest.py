#!/usr/bin/env python3
"""Point tests/conformance/upstream/manifest.toml at a corpus release.

Usage: pin-conformance-manifest.py <manifest.toml> <tag> <assets-dir>

Rewrites [release].tag and the sha256 of every [area.*] from the asset files in
<assets-dir>. Fails if an area's asset is not there or has no sha256 line.
"""
import hashlib
import pathlib
import re
import sys


def pin(text: str, tag: str, assets: pathlib.Path) -> str:
    out, section, asset = [], "", None
    tagged, areas, digested = False, set(), set()
    for line in text.splitlines(keepends=True):
        header = re.match(r"\[([^\]]+)\]", line)
        if header:
            section, asset = header.group(1), None
            if section.startswith("area."):
                areas.add(section)
        elif section == "release" and re.match(r"tag\s*=", line):
            line, tagged = f'tag  = "{tag}"\n', True
        elif section.startswith("area.") and re.match(r"asset\s*=", line):
            asset = line.split('"')[1]
        elif section.startswith("area.") and re.match(r"sha256\s*=", line):
            if asset is None:
                sys.exit(f"[{section}]: `asset` must come before `sha256`")
            digest = hashlib.sha256((assets / asset).read_bytes()).hexdigest()
            line = f'sha256 = "{digest}"\n'
            digested.add(section)
        out.append(line)
    if not tagged:
        sys.exit("no [release] tag line in the manifest")
    if not areas or areas != digested:
        sys.exit(f"areas without a sha256 line: {sorted(areas - digested)}")
    return "".join(out)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    manifest = pathlib.Path(sys.argv[1])
    manifest.write_text(pin(manifest.read_text(), sys.argv[2], pathlib.Path(sys.argv[3])))
