"""Write THIRD-PARTY-NOTICES.txt: the licenses of everything built into the program.

usage: python tools/third_party_notices.py [--linux] [--project DIR] [--features "a b"] [--out FILE]

Reads `cargo metadata` and the license files in Cargo's own copies of the crates (nothing is downloaded or
installed). Crates used only while building or testing are left out. Works for any Cargo project; run it again
after changing dependencies. With --linux: what the Linux programs are built from, in THIRD-PARTY-NOTICES-LINUX.txt.
"""
import argparse
import json
import re
import subprocess
from collections import defaultdict
from pathlib import Path

LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|copyright|.*notice|unlicense|ofl|patents)", re.I)
NOT_TEXT = {".rs", ".py", ".html", ".json", ".toml", ".png", ".svg"}

ap = argparse.ArgumentParser()
ap.add_argument("--project", type=Path, default=Path(__file__).resolve().parent.parent)
ap.add_argument("--features", default="")
ap.add_argument("--out", type=Path)
ap.add_argument("--linux", action="store_true")
args = ap.parse_args()
TARGET = "x86_64-unknown-linux-gnu" if args.linux else "x86_64-pc-windows-msvc"
out = args.out or args.project / ("THIRD-PARTY-NOTICES-LINUX.txt" if args.linux else "THIRD-PARTY-NOTICES.txt")


def run(*cmd):
    return subprocess.run(cmd, capture_output=True, check=True, encoding="utf-8").stdout


common = ["--locked", "--offline", "--manifest-path", str(args.project / "Cargo.toml")]
if args.features:
    common += ["--features", args.features]
meta = json.loads(run("cargo", "metadata", "--format-version", "1", "--filter-platform", TARGET, *common))
packages = {(p["name"], p["version"]): p for p in meta["packages"]}
root = next(p for p in meta["packages"] if p["id"] == meta["resolve"]["root"])

# What the program is built from: normal dependencies only. (`cargo tree` knows which optional ones are really on;
# the metadata also lists what only build scripts turn on.)
tree = run("cargo", "tree", "-e", "normal", "--target", TARGET, "--prefix", "none", "--format", "{p}", *common)
names = {(m[1], m[2]) for m in re.finditer(r"^(\S+) v(\S+)", tree, re.M)} - {(root["name"], root["version"])}
crates = [packages[n] for n in sorted(names)]


def read(path):
    text = path.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").lstrip("\ufeff")
    return "\n".join(line.rstrip() for line in text.split("\n")).strip("\n")


def license_files(folder, named):
    """The crate's license files, also those of code it carries in subfolders (fonts, C sources)."""
    found = [f for f in folder.rglob("*") if f.is_file() and f.suffix.lower() not in NOT_TEXT
             and not {"tests", "examples", "benches"} & set(f.relative_to(folder).parts)
             and (LICENSE_FILE.match(f.name) or f.parent.name.lower() in ("licenses", "license"))]
    if named and (folder / named).is_file():
        found.append(folder / named)
    return sorted(set(found))


texts = defaultdict(list)  # text -> who it belongs to
without = []
for p in crates:
    folder = Path(p["manifest_path"]).parent
    files = license_files(folder, p.get("license_file"))
    if not files:
        without.append(p)
    for f in files:
        rel = f.relative_to(folder).as_posix()
        texts[read(f)].append(f"{p['name']} {p['version']}" + (f" ({rel})" if "/" in rel else ""))

# Rust's own standard library is in every program too
sysroot = Path(run("rustc", "--print", "sysroot").strip())
rustc = run("rustc", "--version").split()[1]
std = sysroot / "share/doc/rust/licenses"
std_files = [f for n in ("MIT.txt", "Apache-2.0.txt") if (f := std / n).is_file()]
for f in std_files:
    texts[read(f)].append(f"Rust standard library {rustc}")

line = "=" * 100
name = root["name"]
o = [f"Third-party notices for {name}", "",
     "This program contains the software listed here, each under its own license. The license texts follow the list.",
     "Where a license is given as a choice (\"MIT OR Apache-2.0\"), any one of them may be used.", "", line, "Contents", line, ""]
o.append(f"Rust standard library {rustc}: MIT OR Apache-2.0, https://github.com/rust-lang/rust")
for p in crates:
    o.append(f"{p['name']} {p['version']}: {p['license'] or 'see its license file'}" + (f", {p['repository']}" if p.get("repository") else ""))
if without:
    o += ["", line, "Crates that come without a license file", line, "",
          "Their authors name these licenses in the crate's own description. The usual texts of those licenses are below,",
          "with other crates.", ""]
    for p in without:
        o.append(f"{p['name']} {p['version']}: {p['license']}" + (f", by {', '.join(re.sub(r' *<[^>]*>', '', a) for a in p['authors'])}" if p["authors"] else ""))
for text, who in sorted(texts.items(), key=lambda t: (-len(t[1]), t[1])):
    o += ["", line, "For: " + ", ".join(dict.fromkeys(who)), line, "", text]
out.write_text("\n".join(o) + "\n", encoding="utf-8", newline="\n")

print(f"{out}: {len(crates)} crates, {len(texts)} different texts, {out.stat().st_size / 1024:.0f} KB")
if not std_files:
    print("  the standard library's license files weren't found in", std)
if without:
    print("  no license file in: " + ", ".join(f"{p['name']} ({p['license']})" for p in without))
