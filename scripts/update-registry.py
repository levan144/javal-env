"""Bring registry/index.json up to date with the releases of each program.

    python scripts/update-registry.py [program ...]

Asks the projects' own sites for the newest release of each supported line,
downloads what the list does not have yet, and writes its size and SHA-256.
A hash the project publishes must match. Entries of lines that ended stay
until someone removes them. The change is then reviewed like any other, and
the Windows job runs the programs.
"""

import hashlib
import html
import json
import os
import pathlib
import re
import sys
import urllib.error
import urllib.parse
import urllib.request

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
    return json.loads(text(url))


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
    page = text("https://xdebug.org/files/")
    names = re.findall(rf"php_xdebug-(\d+\.\d+\.\d+)-{re.escape(line)}-nts-v[cs]\d+-x86_64\.zip", page)
    version = newest(names)
    file = re.search(rf"php_xdebug-{re.escape(version)}-{re.escape(line)}-nts-v[cs]\d+-x86_64\.zip", page)[0]
    yield version, line, f"https://xdebug.org/files/{file}", {}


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
            except urllib.error.HTTPError:
                continue
            yield version, major["major"], url, {"root": "pgsql"}
            break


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
    yield version, "all", url, {"sha256": sha}


def elasticsearch():
    page = data("https://artifacts-api.elastic.co/v1/versions")
    versions = [v for v in page["versions"] if re.fullmatch(r"\d+\.\d+\.\d+", v)]
    version = newest(versions)
    url = f"https://artifacts.elastic.co/downloads/elasticsearch/elasticsearch-{version}-windows-x86_64.zip"
    yield version, "all", url, {}


PROGRAMS = {
    f.__name__: f
    for f in (nginx, apache, php, mariadb, postgresql, phpmyadmin, node, composer, wordpress, mailpit, garnet, elasticsearch)
}


def measure(url, published):
    digest, size = hashlib.sha256(), 0
    with get(url) as r:
        while block := r.read(1 << 20):
            digest.update(block)
            size += len(block)
    if published and digest.hexdigest() != published.lower():
        raise ValueError(f"{url}: its project publishes another sha256")
    return digest.hexdigest(), size


def update(tools, tool, releases):
    versions = tools.get(tool, {"versions": []})["versions"]
    for version, line, url, extra in releases:
        if any(v["version"] == version for v in versions):
            continue
        sha, size = measure(url, extra.pop("sha256", None))
        platform = extra.pop("platform", WINDOWS)
        file = {"url": url, "sha256": sha, "size": size, "format": "zip"} | extra
        old = [v for v in versions if same_line(tool, line, v["version"], version)]
        for v in old:
            versions.remove(v)
        versions.append({"version": version, "platforms": {platform: file}})
        print(f"{tool} {version} ({size >> 20} MB)" + "".join(f", instead of {v['version']}" for v in old))
    versions.sort(key=lambda v: number(v["version"]), reverse=True)
    if versions:
        tools[tool] = {"versions": versions}


def same_line(tool, line, old, new):
    if line == "all":
        return True
    if tool == "nginx":
        return number(old)[1] % 2 == number(new)[1] % 2
    return tool.startswith("php-") or f"{old}.".startswith(f"{line}.")


def main():
    index = json.loads(INDEX.read_text())
    tools = index["tools"]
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
