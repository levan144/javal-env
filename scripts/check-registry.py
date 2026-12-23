"""Compare a built version list with the reviewed files, before it is signed.

    python scripts/check-registry.py <folder with index.json>

The list comes from a job that ran other people's build code, so everything
in it that an app would install or trust is checked again here.
"""

import hashlib
import json
import pathlib
import sys
import time
import tomllib
import zipfile

dist = pathlib.Path(sys.argv[1])
root = pathlib.Path(__file__).resolve().parent.parent
index = json.loads((dist / "index.json").read_text())


def same(what, found, expected):
    if found != expected:
        sys.exit(f"{what} differs from the reviewed files")


reviewed = json.loads((root / "registry/index.json").read_text())
same("the programs", index["tools"], reviewed["tools"])
same("the app release", index.get("app"), reviewed.get("app"))
same("the fields", set(index), {*reviewed, "plugins"})
same("the schema", index["schema"], reviewed["schema"])

sources = {tomllib.loads(f.read_text())["id"]: f.parent for f in (root / "plugins").glob("*/plugin.toml")}
for plugin, entry in index["plugins"].items():
    if plugin not in sources or len(entry["versions"]) != 1:
        sys.exit(f"{plugin} is not one of plugins/")
    artifact = entry["versions"][0]["artifact"]
    package = dist / pathlib.Path(artifact["url"]).name
    same(f"the address of {plugin}", artifact["url"], package.name)
    same(f"the hash of {plugin}", artifact["sha256"], hashlib.sha256(package.read_bytes()).hexdigest())
    source = sources[plugin]
    files = {p.relative_to(source).as_posix(): p.read_bytes() for p in source.rglob("*") if p.is_file()}
    with zipfile.ZipFile(package) as z:
        same(f"the package of {plugin}", {n: z.read(n) for n in z.namelist() if not n.endswith("/")}, files)

# A serial from the future would keep apps from taking any later list.
now = time.time()
if not now - 7 * 86400 < index["serial"] <= now or index["expires"] > now + 366 * 86400:
    sys.exit("the dates of the list are wrong")
print(f"{len(index['tools'])} programs and {len(index['plugins'])} plugins are the reviewed ones")
