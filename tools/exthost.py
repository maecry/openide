"""Makes the folder that VS Code's extension host runs from, `target/exthost`, for Windows on x64:

    python -I tools/exthost.py [--from-release | --build] [--out target/exthost] [--keep-build]

--from-release, the default, takes the host out of a release of RSCode. That is for developer builds
only: names and addresses of RSCode are compiled into it. --build makes it from the sources of VS Code
with what is in vendor/rscode, and needs Git for Windows. Downloads are kept in target/exthost-build.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORK = ROOT / "target/exthost-build"
VENDORED = ROOT / "vendor/rscode"
VSCODE_COMMIT = "b0a88f1ae0e77a6c2f8c67a67ff4f514ab307a97"

# The app takes only a folder of these versions, so it is the one that names them.
RUNTIME_RS = (ROOT / "crates/openide/src/ext/runtime.rs").read_text("utf-8")
VERSIONS = {
    name: re.search(rf'pub const {name.upper()}: &str = "([^"]+)";', RUNTIME_RS)[1]
    for name in ("vscode", "rscode", "bun")
}

VSCODE_RAW = f"https://raw.githubusercontent.com/microsoft/vscode/{VSCODE_COMMIT}"
# Name in WORK: address, bytes, SHA-256.
DOWNLOADS = {
    "RSCode-1.151.0.6-win32-x64.zip": (
        "https://github.com/rokartur/rscode/releases/download/v1.151.0.6/RSCode-1.151.0.6-win32-x64.zip",
        179_801_446,
        "837ab9af31c6e8f5157879b7ec904e8b88bcd01a4453ccdedb986e0ab5675143",
    ),
    "bun-windows-x64.zip": (
        f"https://github.com/oven-sh/bun/releases/download/bun-v{VERSIONS['bun']}/bun-windows-x64.zip",
        54_437_990,
        "815ab45ec7f549abf87e6869584b506eab088e24225683957b7e150b47d6de30",
    ),
    "bun-LICENSE.md": (
        f"https://raw.githubusercontent.com/oven-sh/bun/bun-v{VERSIONS['bun']}/LICENSE.md",
        14_778,
        "362fe32c954ec829240bd7429c53d705eef08c6bfa45ffc2d02005f857cba4dd",
    ),
    "vscode-LICENSE.txt": (
        f"{VSCODE_RAW}/LICENSE.txt",
        1_088,
        "9480271317925265e806a9a196aaa33410a962fa9d4d1e248a4a5187bc8c9df9",
    ),
    "vscode-ThirdPartyNotices.txt": (
        f"{VSCODE_RAW}/ThirdPartyNotices.txt",
        179_764,
        "4cb210d0c8f8fa304b37a31d44436ebf86dff59466a4033fbcd0c401d63c6568",
    ),
}


def sha256(path):
    with open(path, "rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def download(name):
    """The file of DOWNLOADS, from an earlier run if that one is still right."""
    url, size, digest = DOWNLOADS[name]
    path = WORK / name
    if path.is_file() and sha256(path) == digest:
        return path
    print(f"downloading {url}")
    part = WORK / f"{name}.part"
    try:
        with urllib.request.urlopen(url, timeout=60) as reply, open(part, "wb") as file:
            shutil.copyfileobj(reply, file)
    except OSError as e:
        sys.exit(f"{url}: {e}")
    got = part.stat().st_size, sha256(part)
    if got != (size, digest):
        part.unlink()
        sys.exit(f"{url}: {got[0]} bytes with SHA-256 {got[1]}, expected {size} and {digest}")
    part.replace(path)
    return path


def is_plain(part):
    """Whether a part of a name in an archive is only a name to Windows, too: not a way out of the
    folder, a drive, a stream or a device. Windows drops dots and spaces at the end."""
    return (
        part != ""
        and part == part.rstrip(". ")
        and not re.search(r'[\\:*?"<>|\x00-\x1f]', part)
        and not re.match(r"(?i)(con|prn|aux|nul|conin\$|conout\$|(com|lpt)[0-9¹²³]) *(\.|$)", part)
    )


def self_check():
    """Run it after a change to `is_plain`: python -I tools/exthost.py --self-check"""
    bad = ["a/../../x", "a/..\\x", "C:/x", "a/.. /x", "a/NUL", "a/nul.txt", "a/x.", "/x", "a//x", "a/./x"]
    good = ["a/.b/x.js", "@a/b-c/null.js", "a/..x", "console.js", "a/ü x"]
    for name in bad + good:
        if all(map(is_plain, name.split("/"))) != (name in good):
            sys.exit(f"self-check: wrong about {name!r}")
    print("self-check: ok")


def unpack(archive, prefix, to):
    """The one file `prefix`, or all below it if it ends in a slash."""
    names = [
        n
        for n in archive.namelist()
        if not n.endswith("/") and (n == prefix or prefix.endswith("/") and n.startswith(prefix))
    ]
    if not names:
        sys.exit(f"{archive.filename}: no {prefix}")
    for name in names:
        below = name.removeprefix(prefix)
        parts = below.split("/") if below else []
        if not all(map(is_plain, parts)):
            sys.exit(f"{archive.filename}: the name {name!r} is not one for a file in the folder")
        path = to.joinpath(*parts)
        path.parent.mkdir(parents=True, exist_ok=True)
        with archive.open(name) as source, open(path, "wb") as target:
            shutil.copyfileobj(source, target)


def run(command, **options):
    """Stops the script if the program is missing or fails."""
    print(">", *command, flush=True)
    try:
        subprocess.run(command, check=True, **options)
    except (OSError, subprocess.CalledProcessError) as e:
        sys.exit(f"--build stopped: {e}")


def remove(folder):
    """Git writes its objects read-only, and Windows does not delete such files."""

    def again(function, path, _):
        os.chmod(path, stat.S_IWRITE)
        function(path)

    if folder.exists():
        shutil.rmtree(folder, onexc=again)


def rename(folder, to):
    """A virus scanner can hold new files for some seconds."""
    for left in range(20, -1, -1):
        try:
            return folder.rename(to)
        except OSError as e:
            if not left:
                sys.exit(f"cannot rename {folder}, does a program still use it? {e}")
            time.sleep(0.5)


def discard(folder):
    shutil.rmtree(folder, ignore_errors=True)
    if folder.exists():
        print(f"left behind, delete it yourself: {folder}")


def from_release(to):
    app = "resources/app/"
    with zipfile.ZipFile(download("RSCode-1.151.0.6-win32-x64.zip")) as archive:
        unpack(archive, "bun.exe", to / "bun.exe")
        for folder in ("out-exthost", "node_modules"):
            unpack(archive, f"{app}{folder}/", to / folder)
        for name in ("LICENSE.txt", "NOTICE.txt"):
            unpack(archive, app + name, to / "licenses" / f"rscode-{name}")


def git_tools():
    """The folder with `patch` and `cp`, which come with Git for Windows but are not on its PATH."""
    try:
        said = subprocess.run(["git", "--exec-path"], check=True, capture_output=True, text=True)
    except (OSError, subprocess.CalledProcessError) as e:
        sys.exit(f"--build needs Git for Windows: {e}")
    for folder in Path(said.stdout.strip()).parents:
        if (folder / "usr/bin/patch.exe").is_file():
            return folder / "usr/bin"
    sys.exit(f"--build needs Git for Windows: no usr/bin/patch.exe above {said.stdout.strip()}")


def build(to):
    if not (VENDORED / "port/tools/build/build-exthost").is_file():
        sys.exit(f"--build needs {VENDORED / 'port'}, which is not there")
    tools = git_tools()
    with zipfile.ZipFile(download("bun-windows-x64.zip")) as archive:
        unpack(archive, "bun-windows-x64/bun.exe", to / "bun.exe")
    bun = str(to / "bun.exe")

    sources = WORK / "vscode"
    # With other line endings the patches do not apply.
    git = ["git", "-c", "core.autocrlf=false", "-c", "core.longpaths=true", "-C", str(sources)]
    sources.mkdir(exist_ok=True)
    run([*git, "init", "--quiet"])
    run([*git, "config", "remote.origin.url", "https://github.com/microsoft/vscode"])
    run([*git, "sparse-checkout", "set", "--no-cone", "/src/", "/product.json", "/package.json"])
    run([*git, "fetch", "--depth", "1", "--filter=blob:none", "origin", VSCODE_COMMIT])
    run([*git, "checkout", "--quiet", "--force", "--detach", VSCODE_COMMIT])
    # build-exthost links to it, though the bundle takes nothing out of it.
    (sources / "node_modules").mkdir(exist_ok=True)

    work = WORK / "build"
    remove(work)
    shutil.copytree(VENDORED / "port", work / "port")
    env = {
        **os.environ,
        "PATH": f"{tools}{os.pathsep}{os.environ['PATH']}",
        "VSCODE_SRC": str(sources),
        "BUN_INSTALL_CACHE_DIR": str(WORK / "bun-cache"),
    }
    run([bun, "port/tools/build/build-exthost"], cwd=work, env=env)
    (to / "out-exthost").mkdir()
    shutil.copy(work / "out-exthost/bootstrap-exthost.js", to / "out-exthost")

    packages = work / "packages"
    shutil.copytree(
        ROOT / "tools/exthost", packages, ignore=shutil.ignore_patterns("node_modules", "*.test.js")
    )
    shutil.copy(ROOT / "LICENSE", packages / "spdlog")
    options = "--frozen-lockfile --production --ignore-scripts --omit=optional --backend=copyfile"
    run([bun, "install", *options.split()], cwd=packages, env=env)
    shutil.copytree(packages / "node_modules", to / "node_modules")

    (to / "licenses").mkdir()
    for name in ("LICENSE.txt", "NOTICE.txt"):
        shutil.copy(VENDORED / name, to / "licenses" / f"rscode-{name}")


def package_licenses(to):
    """Copies the licence of each package, and gives the packages that have none."""
    without = []
    for manifest in sorted((to / "node_modules").rglob("package.json")):
        package = manifest.parent
        folder = package.parent.parent if package.parent.name.startswith("@") else package.parent
        if folder.name != "node_modules":
            continue
        name = package.relative_to(to / "node_modules").as_posix()
        found = [f for f in package.iterdir() if f.is_file() and re.match(r"(?i)licen[cs]e", f.name)]
        if not found:
            without.append(name)
        for file in found:
            target = to / "licenses/node_modules" / name / file.name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(file, target)
    return without


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--from-release", action="store_true", help="the default")
    source.add_argument("--build", action="store_true")
    parser.add_argument("--out", type=Path, default=ROOT / "target/exthost")
    parser.add_argument(
        "--keep-build", action="store_true", help="keep the sources and the work folder of --build"
    )
    parser.add_argument("--self-check", action="store_true", help="test the check of names")
    args = parser.parse_args()
    if args.self_check:
        return self_check()
    if sys.platform != "win32":
        sys.exit("only for Windows on x64")
    out = args.out.absolute()
    if out.exists() and not (out / "exthost.json").is_file():
        sys.exit(f"{out} is there and not one of ours: delete it or name another folder")

    WORK.mkdir(parents=True, exist_ok=True)
    out.parent.mkdir(parents=True, exist_ok=True)
    # Beside `out`, so that it only has to be renamed and `out` is never half done.
    fresh = out.with_name(f"{out.name}-new-{os.getpid()}")
    old = out.with_name(f"{out.name}-old-{os.getpid()}")
    fresh.mkdir()
    try:
        (build if args.build else from_release)(fresh)
        shutil.copy(ROOT / "tools/exthost/bun-gaps.js", fresh)
        for name in ("bun-LICENSE.md", "vscode-LICENSE.txt", "vscode-ThirdPartyNotices.txt"):
            shutil.copy(download(name), fresh / "licenses")
        without = package_licenses(fresh)
        if without:
            said = f"packages without a licence: {', '.join(without)}"
            if args.build:
                sys.exit(said)
            print(said)
        about = {
            "source": "built" if args.build else "release",
            **VERSIONS,
            "bundle_sha256": sha256(fresh / "out-exthost/bootstrap-exthost.js"),
        }
        (fresh / "exthost.json").write_text(json.dumps(about, indent=2) + "\n", "utf-8", newline="\n")
        if out.exists():
            rename(out, old)
        try:
            rename(fresh, out)
        except SystemExit:
            if old.exists():
                rename(old, out)
            raise
    finally:
        discard(fresh)
    discard(old)
    if args.build and not args.keep_build:
        remove(WORK / "vscode")
        remove(WORK / "build")
    size = sum(f.stat().st_size for f in out.rglob("*") if f.is_file())
    print(f"{out}: {about['source']}, {size / 1e6:.0f} MB")


if __name__ == "__main__":
    main()
