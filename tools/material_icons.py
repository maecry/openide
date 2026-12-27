"""Makes crates/openide/src/icons/table.rs and crates/openide/assets/material-icons/ from a checkout
of https://github.com/material-extensions/vscode-material-icon-theme, of which it runs nothing:

    python -I tools/material_icons.py <checkout> <tag> <commit>

As upstream's own build does with its default settings, it draws the open folders, the plain file and
folder, and the icons that are another one in other colours.
"""

import json
import math
import re
import shutil
import sys
from pathlib import Path

TOKEN = re.compile(
    r"""\s+|//[^\n]*|/\*.*?\*/|(?P<str>'(?:[^'\\\n]|\\.)*')|(?P<word>[A-Za-z_][\w.]*)|(?P<sign>[\[\]{}:,()])""",
    re.S,
)


def parse(path, name):
    """The array or object that `export const name` holds, as Python values. Anything that the few
    rules here do not know stops the run, so nothing is left out unseen."""
    source = path.read_text("utf-8")
    at = re.search(rf"export const {name}\b[^=]*=\s*", source).end()
    tokens = []
    while at < len(source) and source[at] != ";":
        m = TOKEN.match(source, at)
        if not m:
            sys.exit(f"{path.name}: cannot read {source[at:at + 40]!r}")
        at = m.end()
        if m.lastgroup:
            tokens.append((m.lastgroup, m[0]))
    tokens.reverse()

    def take(sign=None):
        kind, text = tokens.pop()
        if sign and text != sign:
            sys.exit(f"{path.name}: {sign!r} expected, not {text!r}")
        return kind, text

    def value():
        kind, text = take()
        if kind == "str":
            if "\\" in text:
                sys.exit(f"{path.name}: an escape in {text}")
            return text[1:-1]
        if text == "parseByPattern":
            take("(")
            inner = value()
            take(")")
            return inner
        if kind == "word":
            return {"true": True, "false": False}.get(text, text)
        end = {"[": "]", "{": "}"}[text]
        items = []
        while tokens[-1][1] != end:
            if end == "}":
                k, key = take()
                take(":")
                items.append((key[1:-1] if k == "str" else key, value()))
            else:
                items.append(value())
            if tokens[-1][1] != end:
                take(",")
        take()
        return dict(items) if end == "}" else items

    got = value()
    if tokens:
        sys.exit(f"{path.name}: {len(tokens)} tokens left")
    return got


# Colours, as chroma-js counts them in upstream's `replacementMap`.


def rgb(color):
    if len(color) == 4:
        color = "#" + "".join(c * 2 for c in color[1:])
    return [int(color[i : i + 2], 16) for i in (1, 3, 5)]


def to_hsl(color):
    r, g, b = (c / 255 for c in color)
    low, high = min(r, g, b), max(r, g, b)
    l = (low + high) / 2
    if low == high:
        return [math.nan, 0.0, l]
    d = high - low
    s = d / (high + low) if l < 0.5 else d / (2 - high - low)
    h = (g - b) / d if r == high else 2 + (b - r) / d if g == high else 4 + (r - g) / d
    return [h * 60 % 360, s, l]


def from_hsl(h, s, l):
    if s == 0:
        return [l * 255] * 3
    t2 = l * (1 + s) if l < 0.5 else l + s - l * s
    t1 = 2 * l - t2

    def part(t):  # Without a hue every comparison is false.
        t = t + 1 if t < 0 else t - 1 if t > 1 else t
        if 6 * t < 1:
            return t1 + (t2 - t1) * 6 * t
        if 2 * t < 1:
            return t2
        return t1 + (t2 - t1) * (2 / 3 - t) * 6 if 3 * t < 2 else t1

    return [part(h / 360 + d) * 255 for d in (1 / 3, 0, -1 / 3)]


def linear(color):
    return [c / 255 / 12.92 if c / 255 <= 0.04045 else ((c / 255 + 0.055) / 1.055) ** 2.4 for c in color]


def luminance(color):
    return sum(a * b for a, b in zip((0.2126, 0.7152, 0.0722), linear(color)))


def lab(color):
    r, g, b = linear(color)
    xyz = (
        (0.4124564 * r + 0.3575761 * g + 0.1804375 * b) / 0.95047,
        0.2126729 * r + 0.7151522 * g + 0.0721750 * b,
        (0.0193339 * r + 0.1191920 * g + 0.9503041 * b) / 1.08883,
    )
    x, y, z = (t ** (1 / 3) if t > 216 / 24389 else (24389 / 27 * t + 16) / 116 for t in xyz)
    return 116 * y - 16, 500 * (x - y), 200 * (y - z)


def difference(one, other):
    """CIEDE2000."""
    (l1, a1, b1), (l2, a2, b2) = lab(one), lab(other)
    mean = (math.hypot(a1, b1) + math.hypot(a2, b2)) / 2
    g = (1 - math.sqrt(mean**7 / (mean**7 + 25**7))) / 2
    a1, a2 = a1 * (1 + g), a2 * (1 + g)
    c1, c2 = math.hypot(a1, b1), math.hypot(a2, b2)
    h1, h2 = (math.degrees(math.atan2(b, a)) % 360 for a, b in ((a1, b1), (a2, b2)))
    turn = 0 if c1 * c2 == 0 else (h2 - h1 + 180) % 360 - 180
    dh = 2 * math.sqrt(c1 * c2) * math.sin(math.radians(turn / 2))
    l, c, h = (l1 + l2) / 2, (c1 + c2) / 2, (h1 + turn / 2) % 360
    cos = lambda x: math.cos(math.radians(x))
    t = 1 - 0.17 * cos(h - 30) + 0.24 * cos(2 * h) + 0.32 * cos(3 * h + 6) - 0.2 * cos(4 * h - 63)
    dl = (l2 - l1) / (1 + 0.015 * (l - 50) ** 2 / math.sqrt(20 + (l - 50) ** 2))
    dc = (c2 - c1) / (1 + 0.045 * c)
    dh /= 1 + 0.015 * c * t
    turned = 60 * math.exp(-(((h - 275) / 25) ** 2))
    both = -2 * math.sqrt(c**7 / (c**7 + 25**7)) * math.sin(math.radians(turned))
    return math.sqrt(dl * dl + dc * dc + dh * dh + both * dc * dh)


COLORS = re.compile(r'(\b(?:fill|stroke|stop-color)=")(#[0-9a-fA-F]{3}(?:[0-9a-fA-F]{3})?)(")')


def recolored(svg, color, palette):
    if "data-mit-no-recolor" in svg or "style" in svg:
        sys.exit("a clone of an icon with styles or with colours to keep: not known here")
    color = palette.get(color, color)
    base = to_hsl(rgb(color))
    found = dict.fromkeys(m[2] for m in COLORS.finditer(svg))
    found = sorted(found, key=lambda c: to_hsl(rgb(c))[2])
    new, last = {found[0]: color}, rgb(color)
    for old in found[1:]:
        _, s, l = to_hsl(rgb(old))
        s = base[1] if len(found) == 2 else s
        now = from_hsl(base[0], s, l)
        if luminance(now) < luminance(last):
            h, s, _ = to_hsl(now)
            now = from_hsl(h, s, to_hsl(last)[2] + 0.1)
        now = [min(255, max(0, round(c))) for c in now]
        new[old] = min(palette.values(), key=lambda c: difference(rgb(c), now))
        last = rgb(new[old])
    return COLORS.sub(lambda m: m[1] + new[m[2]] + m[3], svg)


ENDINGS = {
    "Ecmascript": ["js", "mjs", "cjs", "ts", "mts", "cts"],
    "Configuration": ["json", "jsonc", "json5", "yaml", "yml", "toml"],
    "Yaml": ["yaml", "yml"],
}
ENDINGS["NodeEcosystem"] = ENDINGS["Ecmascript"] + ENDINGS["Configuration"]


def pattern_names(name, pattern):
    pattern = pattern.removeprefix("FileNamePattern.")
    if pattern == "Dotfile":
        return [f".{name}", name]
    if pattern == "Cosmiconfig":
        ends = ENDINGS["NodeEcosystem"]
        rc = [f".{name}rc"] + [f".{name}rc.{e}" for e in ends]
        return rc + [f".config/{n[1:]}" for n in rc] + [f"{name}.config.{e}" for e in ends]
    return [f"{name}.{e}" for e in ENDINGS[pattern]]


CLOSED = (
    "m6.922 3.768-.644-.536A1 1 0 0 0 5.638 3H2a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V5"
    "a1 1 0 0 0-1-1H7.562a1 1 0 0 1-.64-.232"
)
OPEN = (
    "M14.483 6H4.721a1 1 0 0 0-.949.684L2 12V5h12a1 1 0 0 0-1-1H7.562a1 1 0 0 1-.64-.232l-.644-.536"
    "A1 1 0 0 0 5.638 3H2a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1h11l2.403-5.606A1 1 0 0 0 14.483 6"
)
FILE = (
    "m8.668 6h3.6641l-3.6641-3.668v3.668m-4.668-4.668h5.332l4 4v8c0 0.73828-0.59375 1.3359-1.332 "
    "1.3359h-8c-0.73828 0-1.332-0.59766-1.332-1.3359v-10.664c0-0.74219 0.59375-1.3359 1.332-1.3359"
    "m3.332 1.3359h-3.332v10.664h8v-6h-4.668z"
)


def main(upstream, tag, commit):
    core = upstream / "src/core"
    files = parse(core / "icons/fileIcons.ts", "fileIcons")["icons"]
    folders = parse(core / "icons/folderIcons.ts", "folderIcons")[0]["icons"]
    languages = parse(core / "icons/languageIcons.ts", "languageIcons")
    palette = parse(core / "generator/clones/utils/color/materialPalette.ts", "materialPalette")

    def original(name):
        path = upstream / f"icons/{name}.svg"
        if name in ("file", "folder"):
            d = FILE if name == "file" else CLOSED
            svg = '<svg viewBox="0 0 16 16" xmlns="http://www.w3.org/2000/svg">'
            return f'{svg}<path id="{name}" d="{d}" fill="#90a4ae"/></svg>'
        return path.read_text("utf-8").strip() if path.exists() else None

    def drawn(icon, light):
        clone = icon.get("clone")
        if not clone:
            return original(icon["name"] + "_light" * light)
        base = original(clone["base"] + "_light" * light) or original(clone["base"])
        color = clone.get("lightColor", clone["color"]) if light else clone["color"]
        return recolored(base, color, palette)

    out = Path(__file__).resolve().parent.parent / "crates/openide"
    assets = out / "assets/material-icons"
    icons, svgs = {}, {}

    def add(name, svg):
        # It becomes the name of a file here.
        if not re.fullmatch(r"[\w.-]+", name):
            sys.exit(f"{name!r}: not a name for an icon")
        if svg is None or not COLORS.search(svg):
            sys.exit(f"{name}: no such icon, or one without a colour")
        if name not in icons:
            icons[name], svgs[name] = len(icons), svg
        elif svgs[name] != svg:
            sys.exit(f"{name}: two icons of one name")
        return icons[name]

    def add_folder(icon, light=False):
        svg, end = drawn(icon, light), "_light" * light
        at = add(icon["name"] + end, svg)
        opened, n = re.subn(r'(<path\b[^>]*\bid="folder"[^>]*\sd=")[^"]*', rf"\g<1>{OPEN}", svg)
        if n != 1 or 'viewBox="0 0 16 16"' not in svg:
            sys.exit(f"{icon['name']}: not drawn as the other folders are")
        if add(f"{icon['name']}-open{end}", opened) != at + 1:
            sys.exit(f"{icon['name']}: the open folder must follow the closed one")
        return at

    def table(entries, add):
        dark, light, below = {}, {}, set()
        for icon, keys in entries:
            # `angular` is the pack that is on by default.
            if "IconPack.Angular" not in icon.get("enabledFor", ["IconPack.Angular"]):
                continue
            below |= {k for k in keys if "/" in k}
            keys = [k for k in keys if "/" not in k]
            if keys:
                dark |= dict.fromkeys(keys, add(icon))
                if icon.get("light"):
                    light |= dict.fromkeys(keys, add(icon, True))
        rows = {k.lower(): (at, light.get(k, at)) for k, at in dark.items()}
        return sorted(rows.items(), key=lambda row: row[0].encode()), below

    def add_file(icon, light=False):
        return add(icon["name"] + "_light" * light, drawn(icon, light))

    add_file({"name": "file"})
    add_folder({"name": "folder"})
    named = lambda i: [n for p in i.get("patterns", {}).items() for n in pattern_names(*p)]
    around = [("", ""), (".", ""), ("_", ""), ("-", ""), ("__", "__")]
    tables = {
        "NAMES": table([(i, named(i) + i.get("fileNames", [])) for i in files], add_file),
        "EXTENSIONS": table([(i, i.get("fileExtensions", [])) for i in files], add_file),
        "LANGUAGES": table([(i, i["ids"]) for i in languages], add_file),
        "FOLDERS": table(
            [(i, [a + n + z for n in i["folderNames"] for a, z in around]) for i in folders],
            add_folder,
        ),
    }

    text = f"// Made by tools/material_icons.py from Material Icon Theme {tag}. Do not edit.\n\n"
    text += "use super::{Entry, icon};\nuse rune::Icon;\n\n"
    text += "/// The plain file, the plain folder, and that one open. Each folder has its open one next.\n"
    text += f"pub static ICONS: [Icon; {len(icons)}] = [\n"
    text += "".join(f"    icon!({json.dumps(name)}),\n" for name in icons) + "];\n"
    for name, (rows, below) in tables.items():
        text += f"\npub static {name}: [Entry; {len(rows)}] = [\n"
        text += "".join(
            f"    ({json.dumps(k, ensure_ascii=False)}, {dark}, {light}),\n" for k, (dark, light) in rows
        )
        text += "];\n"
        print(f"{name}: {len(rows)}, left out for the folder in them: {len(below)}")
    licence = (upstream / "LICENSE").read_bytes()
    # Nothing is touched before all of the input is known to be good.
    shutil.rmtree(assets, ignore_errors=True)
    assets.mkdir(parents=True)
    for name, svg in svgs.items():
        (assets / f"{name}.svg").write_text(svg, "utf-8", newline="\n")
    (out / "src/icons").mkdir(exist_ok=True)
    (out / "src/icons/table.rs").write_text(text, "utf-8", newline="\n")
    (assets / "LICENSE").write_bytes(licence)
    (assets / "README.md").write_text(
        "File icons of [Material Icon Theme]"
        "(https://github.com/material-extensions/vscode-material-icon-theme), tag "
        f"{tag}, commit {commit}, MIT.\n"
        "`tools/material_icons.py` put them here: do not edit them.\n",
        "utf-8",
        newline="\n",
    )
    size = sum(p.stat().st_size for p in assets.glob("*.svg"))
    print(f"{len(files)} + {len(folders)} + {len(languages)} upstream entries, {len(icons)} icons, {size} bytes")


if __name__ == "__main__":
    main(Path(sys.argv[1]), sys.argv[2], sys.argv[3])
