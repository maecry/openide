"""Writes the licenses of all crates that are linked into openide.exe into one file: python -I tools/licenses.py <file>

Fails if a crate comes without the text of its license. The vendored crates are not in it: THIRD_PARTY_NOTICES.md has those.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = "x86_64-pc-windows-msvc"
NAME = re.compile(r"(licen[cs]e|copying|notice|copyright|(^|[-_.])ofl)", re.I)
TEXT = {"", ".txt", ".md", ".mit", ".apache", ".apache2", ".apache-2.0", ".bsd", ".zlib", ".boost", ".html"}


def linked(meta):
    """The packages that openide needs to run, without those only for building or testing."""
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    todo = [i for i, p in packages.items() if p["name"] == "openide"]
    seen = set()
    while todo:
        at = todo.pop()
        if at in seen:
            continue
        seen.add(at)
        todo += [d["pkg"] for d in nodes[at]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    found = [packages[i] for i in seen if packages[i]["source"]]
    return sorted(found, key=lambda p: (p["name"], p["version"]))


def texts(package):
    """The license files in the crate, and at the top of the repository if it comes out of one."""
    crate = Path(package["manifest_path"]).parent
    files = [f for f in crate.rglob("*") if "target" not in f.relative_to(crate).parts]
    if package["source"].startswith("git+"):
        top = next((d for d in [crate, *crate.parents] if (d / ".git").exists()), crate)
        files += top.iterdir()
    files = {f for f in files if NAME.search(f.name) and f.suffix.lower() in TEXT and f.is_file()}
    return [f.read_text(encoding="utf-8", errors="replace").strip() for f in sorted(files)]


def main():
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET]
    meta = json.loads(subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, check=True).stdout)
    packages = linked(meta)
    users = {}
    missing = []
    for package in packages:
        # Some licenses, as the MPL, want the place of the sources named.
        place = package["repository"] or f"https://crates.io/crates/{package['name']}"
        name = f"{package['name']} {package['version']} ({package['license']}) {place}"
        found = [text for text in texts(package) if text]
        if not found:
            missing.append(name)
        for text in found:
            names = users.setdefault(text, [])
            if name not in names:
                names.append(name)
    if missing or not packages:
        sys.exit(f"No license text for: {', '.join(missing) or 'any crate'}")
    parts = ["OpenIDE is built with the crates below. Each text is there once, under the names of the crates it came with.\n"]
    parts += [f"{'=' * 80}\n" + "\n".join(names) + f"\n{'-' * 80}\n{text}\n" for text, names in users.items()]
    Path(sys.argv[1]).write_text("\n".join(parts), encoding="utf-8", newline="\n")
    print(f"{len(packages)} crates, {len(users)} texts")


if __name__ == "__main__":
    main()
