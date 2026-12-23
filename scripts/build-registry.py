"""Put together the official version list, ready to be signed.

    python scripts/build-registry.py <jve> <output folder>

Takes registry/index.json, adds the packages of plugins/ whose program is in
that list, and stamps it: `serial` only ever grows, so a copy of an older
list is refused, and `expires` ends the use of one that someone holds back.
"""

import json
import pathlib
import subprocess
import sys
import time
import tomllib

VALID_DAYS = 365

jve, out = pathlib.Path(sys.argv[1]).resolve(), pathlib.Path(sys.argv[2])
root = pathlib.Path(__file__).resolve().parent.parent
index = json.loads((root / "registry/index.json").read_text())
out.mkdir(parents=True, exist_ok=True)

plugins = {}
for folder in sorted((root / "plugins").iterdir()):
    manifest = tomllib.loads((folder / "plugin.toml").read_text())
    if manifest["tool"] not in index["tools"]:
        print(f"left out: {folder.name}, the list has no {manifest['tool']}")
        continue
    name = f"{folder.name}-{manifest['version']}.zip"
    entry = subprocess.run(
        [jve, "plugin", "pack", folder, "--out", out / name, "--url", name],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    plugins[manifest["id"]] = {"versions": [json.loads(entry)]}

now = int(time.time())
index |= {"serial": now, "expires": now + VALID_DAYS * 86400, "plugins": plugins}
(out / "index.json").write_text(json.dumps(index, indent=1) + "\n")
print(f"{len(index['tools'])} programs, {len(plugins)} plugins, serial {now}")
