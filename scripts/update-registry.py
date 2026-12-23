"""Bring registry/index.json up to date with the releases of each program.

    python scripts/update-registry.py [program ...]
    python scripts/update-registry.py --check

Asks the projects' own sites for the newest release of each supported line,
downloads what the list does not have yet, and writes its size and SHA-256.
A hash the project publishes must match. Entries of lines that ended stay
until someone removes them. The change is then reviewed like any other, and
the Windows job runs the programs.

`--check` changes nothing: it downloads every file of the list and compares,
from a mirror when the main address fails, as the app does.
"""

import hashlib
import html
import json
import os
import pathlib
import re
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
import zipfile

INDEX = pathlib.Path(__file__).resolve().parent.parent / "registry/index.json"
WINDOWS = "windows-x86_64"


def get(url, method="GET"):
    headers = {"User-Agent": "version-list"}
    # Without it GitHub answers only a few questions an hour.
    if url.startswith("https://api.github.com/") and (token := os.environ.get("GITHUB_TOKEN")):
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(url, method=method, headers=headers)
    return urllib.request.urlopen(request, timeout=60)


def text(url):
    return html.unescape(get(url).read().decode("utf-8", "replace"))


def data(url):
    return json.loads(get(url).read())


def number(version):
    return [int(n) for n in re.findall(r"\d+", version)]


def newest(versions):
    return max(set(versions), key=number)


def github(repo, name):
    """The file of the newest release whose name matches `name`."""
    release = data(f"https://api.github.com/repos/{repo}/releases/latest")
    found = [a for a in release["assets"] if re.fullmatch(name, a["name"])]
    if len(found) != 1:
        raise ValueError(f"{repo} {release['tag_name']}: {len(found)} files match {name}")
    sha = (found[0].get("digest") or "").removeprefix("sha256:") or None
    return release["tag_name"].lstrip("v"), found[0]["browser_download_url"], sha


# One function per program. Each gives the releases to offer: version, the
# line it belongs to (it replaces the older release of that line), url, and
# what else the entry needs. `sha256` is what the project publishes.


def nginx():
    page = text("https://nginx.org/en/download.html")
    for version in set(re.findall(r"nginx-(\d+\.\d+\.\d+)\.zip", page)):
        minor = number(version)[1]
        # Even is stable, odd is mainline; the page also lists older ones.
        same = [v for v in re.findall(r"nginx-(\d+\.\d+\.\d+)\.zip", page) if number(v)[1] % 2 == minor % 2]
        if version == newest(same):
            line = "mainline" if minor % 2 else "stable"
            yield version, line, f"https://nginx.org/download/nginx-{version}.zip", {}


def apache():
    page = text("https://www.apachelounge.com/download/")
    file = re.search(r'href="([^"]*/(httpd-(2\.4\.\d+)-\d+-Win64-VS\d+\.zip))"', page)
    url = urllib.parse.urljoin("https://www.apachelounge.com/download/", file[1])
    yield file[3], "2.4", url, {"root": "Apache24"}


def php():
    base = "https://windows.php.net/downloads/releases/"
    for line, release in data(base + "releases.json").items():
        builds = [b for name, b in release.items() if re.fullmatch(r"nts-v[cs]\d+-x64", name)]
        if number(line) < [8, 2] or not builds:
            continue
        file = builds[0]["zip"]
        # A release moves to the archive when the next one comes out.
        extra = {"mirrors": [f"{base}archives/{file['path']}"], "sha256": file["sha256"]}
        yield release["version"], line, base + file["path"], extra


def xdebug(line):
    # The builds that the PHP project makes for Windows.
    version = text("https://pecl.php.net/rest/r/xdebug/stable.txt").strip()
    page = text(f"https://pecl.php.net/package/xdebug/{version}/windows")
    file = rf"php_xdebug-{re.escape(version)}-{re.escape(line)}-nts-v[cs]\d+-x64\.zip"
    url = re.search(rf'href="(https://downloads\.php\.net/[^"]*/{file})"', page)
    if not url:
        raise ValueError(f"no build of {version} for PHP {line}")
    yield version, line, url[1], {}


def mariadb():
    api = "https://downloads.mariadb.org/rest-api/mariadb/"
    for major in data(api)["major_releases"]:
        if major["release_status"] != "Stable" or "Long Term" not in major["release_support_type"]:
            continue
        line = major["release_id"]
        if number(line) < [10, 11]:
            continue
        version = newest(data(f"{api}{line}/")["releases"])
        folder = f"https://archive.mariadb.org/mariadb-{version}/winx64-packages/"
        yield version, line, f"{folder}mariadb-{version}-winx64.zip", {}


def postgresql():
    missing = []
    for major in data("https://www.postgresql.org/versions.json"):
        if not major["supported"] or not major["major"].isdigit() or int(major["major"]) < 14:
            continue
        version = f"{major['major']}.{major['latestMinor']}"
        base = f"https://get.enterprisedb.com/postgresql/postgresql-{version}"
        # Repackaged releases count up.
        for build in (3, 2, 1):
            url = f"{base}-{build}-windows-x64-binaries.zip"
            try:
                get(url, "HEAD")
            except urllib.error.HTTPError as e:
                if e.code not in (403, 404):  # What file stores answer for "no such file".
                    raise
                continue
            yield version, major["major"], url, {"root": "pgsql"}
            break
        else:
            missing.append(version)
    if missing:
        raise ValueError(f"no archive for Windows: {', '.join(missing)}")


def phpmyadmin():
    version = data("https://www.phpmyadmin.net/home_page/version.json")["version"]
    url = f"https://files.phpmyadmin.net/phpMyAdmin/{version}/phpMyAdmin-{version}-all-languages.zip"
    yield version, "all", url, {"platform": "any", "sha256": text(url + ".sha256").split()[0]}


def node():
    lines = {}
    for release in data("https://nodejs.org/dist/index.json"):
        if not re.fullmatch(r"v\d+\.\d+\.\d+", release["version"]):
            continue
        major = number(release["version"])[0]
        # Long-term lines, and the current one (listed first).
        if release["lts"] or not lines:
            lines.setdefault(major, release["version"])
    for major in sorted(lines, reverse=True)[:3]:
        version = lines[major]
        file = f"node-{version}-win-x64.zip"
        sums = text(f"https://nodejs.org/dist/{version}/SHASUMS256.txt")
        sha = re.search(rf"^(\w{{64}})  {re.escape(file)}$", sums, re.M)[1]
        yield version[1:], str(major), f"https://nodejs.org/dist/{version}/{file}", {"sha256": sha}


def composer():
    version, url, sha = github("composer/composer", r"composer\.phar")
    yield version, "all", url, {"platform": "any", "format": "file", "sha256": sha}


def wordpress():
    offer = data("https://api.wordpress.org/core/version-check/1.7/")["offers"][0]
    version = offer["version"]
    url = f"https://downloads.wordpress.org/release/wordpress-{version}.zip"
    yield version, "all", url, {"platform": "any"}


def mailpit():
    version, url, sha = github("axllent/mailpit", r"mailpit-windows-amd64\.zip")
    yield version, "all", url, {"sha256": sha}


def garnet():
    version, url, sha = github("microsoft/garnet", r"win-x64-based-readytorun\.zip")
    # In a folder named after the .NET release it is built for.
    yield version, "all", url, {"sha256": sha, "root_of": "GarnetServer.exe"}


def elasticsearch():
    # The newest one: patches of older lines come out later.
    releases = data("https://api.github.com/repos/elastic/elasticsearch/releases?per_page=100")
    version = newest(r["tag_name"][1:] for r in releases if re.fullmatch(r"v\d+\.\d+\.\d+", r["tag_name"]))
    url = f"https://artifacts.elastic.co/downloads/elasticsearch/elasticsearch-{version}-windows-x86_64.zip"
    yield version, "all", url, {}


PROGRAMS = {
    f.__name__: f
    for f in (nginx, apache, php, mariadb, postgresql, phpmyadmin, node, composer, wordpress, mailpit, garnet, elasticsearch)
}


def download(url, file):
    """Writes what `url` gives to `file`; returns its sha256 and size."""
    digest, size = hashlib.sha256(), 0
    with get(url) as r:
        while block := r.read(1 << 20):
            digest.update(block)
            size += len(block)
            file.write(block)
        # A connection that closes early looks like the end of the file.
        expected = r.headers.get("Content-Length")
    if expected and size != int(expected):
        raise ValueError(f"{url}: got {size} of {expected} bytes")
    return digest.hexdigest(), size


def folder_of(program, archive):
    with zipfile.ZipFile(archive) as z:
        found = [n.rpartition("/")[0] for n in z.namelist() if n.rpartition("/")[2] == program]
    if not found:
        raise ValueError(f"the archive has no {program}")
    return newest(found)


def entry(url, extra):
    published, root_of = extra.pop("sha256", None), extra.pop("root_of", None)
    with tempfile.TemporaryFile() as file:
        sha, size = download(url, file)
        if published and sha != published.lower():
            raise ValueError(f"{url}: its project publishes another sha256")
        if root_of and (root := folder_of(root_of, file)):
            extra["root"] = root
    return {"url": url, "sha256": sha, "size": size, "format": "zip"} | extra


def update(tools, tool, releases):
    for version, line, url, extra in releases:
        versions = tools.get(tool, {"versions": []})["versions"]
        platform = extra.pop("platform", WINDOWS)
        # A release that was packaged again has the same number and another address.
        if any(v["version"] == version and v["platforms"][platform]["url"] == url for v in versions):
            continue
        new = {"version": version, "platforms": {platform: entry(url, extra)}}
        old = [v for v in versions if same_line(tool, line, v["version"], version)]
        kept = [v for v in versions if v not in old]
        # Saved one by one: when the next release fails, this one stays.
        tools[tool] = {"versions": sorted([*kept, new], key=lambda v: number(v["version"]), reverse=True)}
        size = new["platforms"][platform]["size"] >> 20
        print(f"{tool} {version} ({size} MB)" + "".join(f", instead of {v['version']}" for v in old))


def works(url, file):
    try:
        with open(os.devnull, "wb") as nowhere:
            same = download(url, nowhere) == (file["sha256"], file["size"])
        result = "ok" if same else "WRONG size or sha256"
    except Exception as e:
        result = f"FAILED {type(e).__name__}: {e}"
    print(f"{url}: {result}", flush=True)
    return result == "ok"


def check(tools):
    files = [f for t in tools.values() for v in t["versions"] for f in v["platforms"].values()]
    # A list, so that one bad file does not hide the next.
    good = [any(works(url, f) for url in [f["url"], *f.get("mirrors", [])]) for f in files]
    return 0 if all(good) else 1


def same_line(tool, line, old, new):
    if line == "all":
        return True
    if tool == "nginx":
        return number(old)[1] % 2 == number(new)[1] % 2
    return tool.startswith("php-") or f"{old}.".startswith(f"{line}.")


def main():
    index = json.loads(INDEX.read_text())
    tools = index["tools"]
    if sys.argv[1:] == ["--check"]:
        return check(tools)
    failed = []
    wanted = sys.argv[1:] or [*PROGRAMS, "xdebug"]

    def attempt(tool, releases):
        try:
            update(tools, tool, releases())
        except Exception as e:  # One site that is down or changed must not stop the others.
            failed.append(tool)
            print(f"FAILED {tool}: {type(e).__name__}: {e}")

    for name in wanted:
        if name != "xdebug":
            attempt(name, PROGRAMS[name])
    if "xdebug" in wanted:
        for line in sorted({".".join(v["version"].split(".")[:2]) for v in tools["php"]["versions"]}):
            attempt(f"php-{line}-xdebug", lambda line=line: xdebug(line))
    INDEX.write_text(json.dumps(index, indent=2) + "\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
