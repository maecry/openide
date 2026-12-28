"""Makes vendor/rscode from a checkout of https://github.com/rokartur/rscode, one of
https://github.com/microsoft/vscode, and our changes in vendor/rscode/openide.patch. It runs nothing of them:

    python -I tools/vendor_rscode.py <rscode checkout> <vscode checkout> [--check]

With --check it writes nothing there and names the files that differ. The files as they are before our
changes stay in target/vendor-rscode, as the index of a git repository of its own: vendor/rscode/README.md
says how a new openide.patch comes from that.
"""

import os
import shutil
import stat
import subprocess
import sys
from pathlib import Path

RSCODE = "408c9e284dbfa3ce12127391db5fb3cbb55e3b5d"
VSCODE = "b0a88f1ae0e77a6c2f8c67a67ff4f514ab307a97"

CRATES = [f"native/crates/{name}" for name in ("config", "exthost", "files", "search", "storage")]
PATCHES = [
    f"port/patches/src-{name}.patch"
    for name in (
        "bootstrap-exthost", "bunRequestTimeout", "extHostDebugService", "extHostExtensionService",
        "extHostInertModules", "extHostRequireInterceptor", "extensionHostMain", "extensionHostProcess",
        "ipc.net", "proxyResolver", "uncFsGuard", "webview-paste",
    )
]  # fmt: skip
FROM_RSCODE = [
    "LICENSE.txt", "NOTICE.txt", "native/Cargo.toml", "native/vscode_src.rs", "port/product.json",
    "port/tools/build/build-exthost", "port/tools/lib/vscode-src.ts", *PATCHES, *CRATES,
]  # fmt: skip
FROM_VSCODE = ["LICENSE.txt", "src/vs/platform/extensions/common/extensionsApiProposals.ts"]

# Not from the two: written by hand, or left by cargo.
OURS = {"README.md", "openide.patch", ".gitignore", "native/Cargo.lock"}

ROOT = Path(__file__).resolve().parent.parent
VENDOR = ROOT / "vendor/rscode"
WORK = ROOT / "target/vendor-rscode"


def git(folder, *args, stdin=None):
    done = subprocess.run(["git", "-C", str(folder), *args], input=stdin, capture_output=True)
    if done.returncode:
        sys.exit(f"git {args[0]} in {folder}: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def take(checkout, commit, paths, to):
    """The files at these paths of the commit, not of the working tree, whose line endings can be others."""
    head = git(checkout, "rev-parse", "HEAD").decode().strip()
    if head != commit:
        sys.exit(f"{checkout} is at {head}, not at {commit}")
    found = set()
    for entry in git(checkout, "ls-tree", "-r", "-z", "--full-tree", commit, "--", *paths).split(b"\0")[:-1]:
        about, name = entry.decode().split("\t")
        mode, kind, blob = about.split()
        if kind != "blob" or mode == "120000":
            sys.exit(f"{name} is not a file")
        found.update(path for path in paths if name == path or name.startswith(path + "/"))
        file = to / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(git(checkout, "cat-file", "blob", blob))
        file.chmod(int(mode, 8) & 0o777)
    if missing := set(paths) - found:
        sys.exit(f"{commit} has no {', '.join(sorted(missing))}")


def files(folder):
    """What is in the folder, by path. Without what is ours and what cargo built."""
    got = {}
    for at, folders, names in os.walk(folder):
        here = Path(at)
        for skip in (".git", "target"):
            if skip in folders and here in (folder, folder / "native"):
                folders.remove(skip)
        for name in names:
            got[(here / name).relative_to(folder).as_posix()] = (here / name).read_bytes()
    return {name: data for name, data in got.items() if name not in OURS}


def remove(folder):
    def writable(call, path, _):  # Git's own files are read-only.
        os.chmod(path, stat.S_IWRITE)
        call(path)

    if folder.exists():
        shutil.rmtree(folder, onexc=writable)


def main(args):
    check = "--check" in args
    folders = [arg for arg in args if arg != "--check"]
    if len(folders) != 2 or any(arg.startswith("-") for arg in folders):
        sys.exit(__doc__)
    remove(WORK)
    take(folders[0], RSCODE, FROM_RSCODE, WORK)
    take(folders[1], VSCODE, FROM_VSCODE, WORK / "upstream")
    git(WORK, "init", "-q")
    git(WORK, "config", "core.autocrlf", "false")
    git(WORK, "add", "-A", "-f")
    git(WORK, "apply", "--reject", str(VENDOR / "openide.patch"))

    want, there = files(WORK), files(VENDOR)
    if check:
        differ = sorted(name for name in want.keys() | there.keys() if want.get(name) != there.get(name))
        sys.exit("\n".join(differ) or None)
    for name in there.keys() - want.keys():
        (VENDOR / name).unlink()
    for name, data in want.items():
        file = VENDOR / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(data)
        file.chmod((WORK / name).stat().st_mode & 0o777)


if __name__ == "__main__":
    main(sys.argv[1:])
