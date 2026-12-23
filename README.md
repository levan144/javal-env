# Javal Env

A fast, lightweight local development environment manager for Windows, written in Rust.
Run Nginx, Apache, PHP, MySQL, MariaDB and PostgreSQL side by side, switch versions per
project, manage local sites with HTTPS, and let AI agents work with your stack over MCP.

Website: [env.javal.ge](https://env.javal.ge)

> **Status: early development.** Built so far: services, sites with HTTPS, the desktop app
> and MCP (v0.1), plugins (v0.2), and the front proxy, on-demand services and plugin code
> (v0.3). Not released yet.

## Goals

- **Native and light:** no Docker, no Electron. A small Rust daemon supervises services;
  the desktop app (Tauri + Svelte) unloads completely when its window is closed.
- **Everything is a module:** web servers, PHP and databases are modules you can switch
  off. A disabled module uses no memory.
- **Versions per project:** any number of versions installed side by side; a project picks
  its own through `javal-env.toml`.
- **Secure by default:** services bind to `127.0.0.1`, the local API is reachable only by
  your user, downloads are checksum- and signature-verified.
- **AI-ready:** a built-in MCP server with per-tool permissions and an audit log.
- **Plugins:** add Node.js, Composer, Mailpit, a Redis-compatible cache or
  Elasticsearch from signed registries; write your own with
  [docs/PLUGINS.md](docs/PLUGINS.md), with sandboxed WebAssembly code where config
  templates are not enough.

## Install

Test versions are on the [Releases page](https://github.com/levan144/javal-env/releases).
They are not signed yet, so Windows warns when you start the installer. It runs on Windows 10
and 11 and needs no administrator rights. It puts `jve`, `php` and the other commands on your
`PATH`, does not start with Windows unless you turn that on in Settings, and its uninstaller
keeps your databases and settings unless you tick the box to delete them.

To build from source you need Rust 1.95 or newer, and Node 22+ with
pnpm for the desktop app's page:

```sh
git clone https://github.com/levan144/javal-env
cd javal-env
pnpm --dir app install && pnpm --dir app build
cargo build --release
```

Binaries land in `target/release/`:

| Binary | Purpose |
| --- | --- |
| `javal-env` (alias `jve`) | Command line |
| `javal-envd` | Background daemon |
| `javal-env-app` | Desktop app (starts the daemon when it opens) |
| `javal-env-shim` | Launcher copied into the shims folder as `php.exe`, `mysql.exe`, ... |

## Usage

```sh
jve daemon start      # start the background daemon
jve daemon status     # pid, version, uptime
jve paths             # where data, config, versions and logs live
jve which php         # which PHP the current folder resolves to
jve doctor            # what does not work yet, and how to fix it
jve update            # whether a newer Javal Env is out; --install installs it
jve daemon stop       # waits until the databases have stopped
jve path add          # puts php and the others on your PATH (the installer does it)
jve settings --start-with-windows on
```

### Modules

Each service or language is a module you can switch on and off. PHP, Nginx and MariaDB
are on by default.

```sh
jve modules              # on/off, category and installed versions
jve enable postgresql    # creates shims once a version is installed
jve disable apache       # removes shims; installed versions stay
```

### Services

```sh
jve services            # state, version, ports, pid
jve start nginx         # http://127.0.0.1/ shows the welcome page
jve logs nginx -n 50
jve logs nginx -f       # keep printing new lines
jve logs nginx -s fatal # only lines with this text, from the whole log
jve top                 # live CPU and memory per service
jve restart nginx
jve stop nginx
```

A service runs the newest version you installed. To run another one:

```sh
jve use nginx 1.28          # any installed 1.28; a running Nginx restarts on it
jve use nginx latest        # follow the newest again
```

A database stays on the release that last used its data until you choose a newer one, because
its files cannot go back. PHP is chosen per site (`jve site set shop --php 8.3`).

PHP limits and extensions are per version, for its sites and for `php` on the command line:

```sh
jve php 8.4                                  # show them
jve php 8.4 --memory 1024 --upload 512       # in MB; running sites get them at once
jve php 8.4 --on xdebug --off intl           # Xdebug is downloaded when it is missing
```

Services can run **on demand**: they sleep until something needs them, start within a
moment, and stop again after some idle time. Web servers wake when a browser asks for one of
their sites (this needs the front proxy, on by default); databases, caches, mail catchers and
other services wake on the first connection to their port. It is off until you turn it on:

```sh
jve on-demand nginx on --idle 15   # sleep until the first request, stop after 15 idle minutes
jve on-demand mariadb on           # sleep until the first connection
jve on-demand mariadb              # show the setting
jve on-demand mariadb off
```

An open connection counts as use, so an app that keeps one open (a connection pool, a
database tool) keeps its database running.

Quitting Javal Env (tray Quit or `jve daemon stop`) stops every service. To keep MariaDB and
PostgreSQL running between restarts, turn on "Keep databases running after exit" in
Settings, or:

```sh
jve settings --keep-databases-running on
```

### MariaDB

```sh
jve install mariadb
jve start mariadb      # first start creates the data folder
jve db mariadb         # host, port, user, generated password, URL
mariadb -h 127.0.0.1 -P 3307 -u root -p
```

Port 3307, reachable only from this machine. The first start gives `root` a random
password; `jve db mariadb` shows it, `jve db mariadb password [NEW]` changes it (run before
the first start, it sets the password the database is created with), and
`jve db mariadb create shop --user shop` makes a database with its own user.

```sh
jve db mariadb list                        # databases and their size
jve db mariadb export shop                 # shop.sql here, or name a .sql or .sql.gz file
jve db mariadb import shop dump.sql.gz     # makes the database when it is new
```

Import only files you trust: SQL written for harm can do anything on the server. Own settings go in
`services\mariadb\conf.d\custom.cnf` under the data folder.

### PostgreSQL

```sh
jve enable postgresql
jve install postgresql
jve start postgresql   # first start creates the data folder
jve db postgresql
psql -h 127.0.0.1 -U postgres
```

Port 5432, reachable only from this machine. The first start gives `postgres` a random
password; `jve db postgresql` shows it; the other `jve db`
commands work as for MariaDB, and `import` also takes `pg_dump -Fc` files. Own
settings go in `services\postgresql\conf.d\custom.conf` under the data folder.

### phpMyAdmin

```sh
jve enable phpmyadmin
jve install phpmyadmin
jve install php
jve start mariadb
jve start nginx        # http://phpmyadmin.test/
jve db mariadb         # the password to sign in as root
```

phpMyAdmin is a built-in site: it appears in `jve sites` while the module is on and a
version is installed, and uses the newest installed PHP. It signs in to MariaDB on
`127.0.0.1:3307` with a user and password (no empty passwords). Own settings go in
`services\phpmyadmin\config.user.inc.php` under the data folder. A site of your own named
`phpmyadmin`, or using `phpmyadmin.test`, takes its place.

### Sites

```sh
jve site add shop C:\www\shop --php 8.3   # serves http://shop.test/
jve site add docs                         # current folder, static files only
jve sites                                 # name, URL, PHP version, folder
jve site set shop --php 8.4               # change one thing, keep the rest
jve site config shop --from rules.conf    # your own Nginx rules, checked before they count
jve site detect C:\www\blog               # what is it, and how to add it
jve site new blog --from laravel          # a new project: laravel, wordpress or php
jve site open shop --in vscode            # or folder, terminal, phpstorm...
jve site rm docs
```

Each site is a file in `%APPDATA%\Javal\Env\sites\`. While its web server runs, changes
apply at once: the daemon rewrites the site config, starts or stops PHP and reloads the
server.

Sites use Nginx unless you pick Apache. Both can run at once: a small front proxy in the
daemon owns ports 80 and 443 and passes each site to its server, so every site has a plain
URL:

```sh
jve enable apache
jve install apache
jve site add legacy C:\www\legacy --php 7.4 --server apache   # http://legacy.test/
jve start apache
jve proxy                                 # which server each name goes to
```

To let each server use its own ports instead (Nginx 80/443, Apache 8080/8443), run
`jve settings --front-proxy off`.

Apache sites read `.htaccess` files, so WordPress and Laravel rewrite rules work as they
are, including rules that send visitors to HTTPS.

The front proxy also gives `.test` names to programs you run yourself, and sends parts of
a site elsewhere:

```sh
jve site add api --proxy 3000             # https://api.test/ -> your dev server on 3000
jve site route add shop /socket 6001      # shop.test/socket -> a WebSocket server on 6001
jve site route ls shop
```

Modules with a web page get a name too, such as the Mailpit inbox at
`https://mailpit.test/` while Mailpit runs (`jve modules` lists them).

### `.test` names

Windows only lets administrators edit the hosts file, so `.test` names need the small
Javal Env helper service. Install it once:

```sh
jve helper install   # Windows asks for admin approval
jve helper status    # which site names are mapped
jve helper uninstall # removes the service and its hosts entries
```

The helper can only add `.test` and `.localhost` names pointing at your own computer
(127.0.0.1), and each Windows user gets a separate block. `.localhost` names
(`--domain shop.localhost`) work in most browsers without the helper.

### HTTPS

Every site is also served on `https://<domain>/` with a certificate from Javal Env's own
local certificate authority, created on the first Nginx start. If another program already
uses port 443, Nginx still starts and serves HTTP, and `jve start nginx` tells you.

```sh
jve tls trust     # trust the CA for your user; Windows asks you to confirm
jve tls status    # CA file, SHA-256 fingerprint, trusted or not
jve tls untrust   # stop trusting it
```

The CA can only sign `.test` and `.localhost` names, so even if its key leaked it could not
be used to impersonate real websites. Chrome and Edge use the Windows certificate store;
in Firefox set `security.enterprise_roots.enabled` to `true` in `about:config`.

### AI agents (MCP)

`jve mcp` is an MCP server, so AI agents can check status, read logs, start services, add
sites and create databases. Add it to your agent's MCP settings, for example in Claude
Desktop's `claude_desktop_config.json`:

```json
{
  "mcpServers": {
    "javal-env": { "command": "jve", "args": ["mcp"] }
  }
}
```

Choose how much the agent may do with `--allow`:

| Level | Allows |
| --- | --- |
| `read` | Status, logs, metrics, sites, modules, versions, database info (no passwords) |
| `change` (default) | Also start/stop services, add/remove sites, modules on/off, install versions, create databases |
| `full` | Also change superuser passwords, remove versions, trust the local CA, install the hosts helper |

Database superuser passwords are masked in everything the agent sees below `full`. Every
call is written to `logs/mcp-audit.log` in the data folder; a change is logged before it
runs.

### Installing versions

The daemon starts on its own when a command needs it.

```sh
jve versions --available   # what the registry offers for this machine
jve install php 8.3        # highest 8.3.x, verified by signature and SHA-256
jve versions               # installed versions
jve uninstall php 8.3.14
```

Every download is checked against a signed index before anything is unpacked. See
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#version-registry) for the format and
`jve registry keygen` / `jve registry sign` for publishing your own registry.

### Pinning versions per project

Add `javal-env.toml` to the project root:

```toml
[tools]
php = "8.3"     # highest installed 8.3.x
node = "22"
```

`.tool-versions`, `.php-version`, `.nvmrc` and `.node-version` are read too. The nearest
folder that names a tool wins.

### Where files live

| | Windows | Linux |
| --- | --- | --- |
| Data (versions, databases, logs) | `%LOCALAPPDATA%\Javal\Env` | `$XDG_DATA_HOME/javal-env` |
| Settings | `%APPDATA%\Javal\Env` | `$XDG_CONFIG_HOME/javal-env` |

Set `JAVAL_ENV_HOME` to keep everything in one folder (portable installs, testing).

## Development

See [AGENTS.md](AGENTS.md) for conventions and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
for the design.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Desktop app

The app lives in `crates/app` (Tauri) and `app/` (Svelte). It needs Node 22+ and pnpm;
on Linux also the WebKitGTK packages listed in the Tauri prerequisites.

```sh
pnpm --dir app install
pnpm --dir app tauri dev        # app with hot reload, starts the daemon if needed
pnpm --dir app dev              # page only, in a browser, against a fake daemon
pnpm --dir app check && pnpm --dir app test
```

## License

Javal Env is free and open source under the [Apache License 2.0](LICENSE). Up to 5 sites
are free; a license from any-amount donation unlocks unlimited sites and extras.
