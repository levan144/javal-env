# Architecture

Javal Env is one background daemon with thin clients. The daemon owns all state and
child processes; the desktop app, the CLI and the MCP server only send it requests.

```
 Desktop app (Tauri + Svelte)   CLI (javal-env / jve)   MCP server  <-  AI agents
              \                        |                    /
               +------ JSON-RPC 2.0 over local IPC --------+
                                       |
                              javal-envd (daemon)
          supervisor | versions | sites | plugin host | front proxy
              |                         |                       |
     services (Nginx, Apache,    javal-env-helper         signed registry
     PHP-CGI pools, MySQL,       (admin-only ops)         (env.javal.ge)
     MariaDB, PostgreSQL)
```

## Crates

| Crate | Role | Status |
| --- | --- | --- |
| `javal-env-core` | Paths, config, project files, version matching, registry index and signatures, module manifests, JSON-RPC types, IPC transport (`ipc` feature) | Phase 0, 1a, 1b |
| `javal-env-daemon` | `javal-envd`: IPC server, request dispatch, installer, modules and shims, service supervisor | Phase 0, 1, 2a |
| `javal-env-cli` | `javal-env` and `jve` binaries | Phase 0 |
| `javal-env-shim` | Per-tool launcher that picks the project's version | Phase 0 |
| `javal-env-helper` | Windows service that maps site names in the hosts file (only admin-level part) | Phase 2d |
| `javal-env-app` | Desktop app (Tauri v2 shell around the Svelte 5 page in `app/`) | Phase 3b |
| `javal-env-wasm` | Sandbox for the code plugins bring (`plugin.wasm`) and its interface, `wit/plugin.wit` | Phase 6e |
| `javal-env-mcp` | MCP server (`jve mcp`): tools for AI agents over the local API, with allow levels, redaction and an audit log | Phase 4 |

More crates (supervisor, registry, sites, plugin host, MCP, helper) start as modules and
are split out once their boundaries are stable.

## Local API

- Transport: named pipe on Windows (`\\.\pipe\javal-env-<user>-<hash>`), Unix socket
  (`<runtime>/daemon.sock`) elsewhere.
- Access: the pipe DACL allows only the current user and SYSTEM and rejects remote
  clients; the first instance is created exclusively, which blocks pipe squatting. The
  Unix socket is `0600` in a `0700` folder.
- Framing: one JSON-RPC 2.0 message per line, at most 1 MiB.
- Methods so far: `daemon.ping`, `daemon.status`, `daemon.shutdown`,
  `versions.installed`, `versions.available`, `versions.install`, `versions.remove`,
  `modules.list`, `modules.enable`, `modules.disable`, `services.list`, `services.start`,
  `services.stop`, `services.restart`, `services.logs`, `db.credentials`, `db.set_password`, `db.create`,
  `db.list`, `db.export`, `db.import`, `php.list`, `php.set`, `sites.list`,
  `sites.detect`, `sites.add`, `sites.templates`, `sites.create`, `sites.update`, `sites.remove`, `sites.set_routes`, `sites.config`, `sites.set_config`, `proxy.status`, `tls.status`, `tls.trust`, `tls.untrust`, `hosts.status`, `hosts.sync`, `hosts.leave`,
  `helper.install`, `helper.uninstall`, `events.subscribe`, `events.unsubscribe`,
  `metrics.history`, `plugins.list`, `plugins.inspect_local`, `plugins.install_local`, `plugins.remove`,
  `plugins.available`, `plugins.install`, `plugins.update`, `plugins.sources.list`,
  `plugins.sources.add`, `plugins.sources.remove`, `modules.settings`, `modules.set_settings`.
- Error codes beyond JSON-RPC's own: `-32001` registry, `-32002` not found, `-32003`
  install failed, `-32004` module is off, `-32005` port in use. Messages about a taken port name the
  program that has it (`listeners.rs`), such as `httpd.exe (process 1234)`; it is looked up only then.

### Pushed events

Clients that show live state (the desktop app, `jve logs -f`, `jve top`) call
`events.subscribe {topics}` on their connection. The daemon then writes JSON-RPC
notifications (no `id`, method `event`) between its replies; `params.topic` says which
kind:

| Topic | Event | When |
| --- | --- | --- |
| `services` | `service` with the full `ServiceInfo` | a service (or PHP pool worker, reported as its pool) changes status |
| `metrics` | `metrics` with one sample per running service | every 2 s |
| `logs:<service>` | `log` with new complete lines | the log grows (checked every 500 ms; survives rotation) |
| any | `lagged {of}` | the client read too slowly and events were dropped; fetch state again |

- `log_lines` in `events.subscribe` first sends that many earlier lines of each new log
  topic, ending exactly where following starts (`jve logs -f` uses this).
- `services.logs {service, lines?, search?}` answers once: the last lines, or the last ones of
  the whole log that hold `search` in any case. A reply has at most 256 KiB of text.
- Subscriptions belong to the connection and end with it; at most 64 topics each.
- Polling exception: metrics (every 2 s) and followed logs (a size check every 500 ms) are
  timers, but they run only while a client follows them, so an idle daemon still sleeps.
  File change notifications were left out for logs: one `stat` per follower is cheaper
  to get right on Windows than watching a folder.
- Requests are read in their own task per connection, so a pushed event can never cut a
  half-read request.
- Idle cost: nothing runs for a topic without a subscriber. The metrics sampler starts with
  the first `metrics` subscriber and stops after the last one leaves.
- Metrics: CPU is a share of the whole machine (0 to 100), memory is the resident set
  (working set on Windows), both summed over every process of the service. Windows reads
  the service's Job Object (accounting info plus the process list); Linux sums
  `/proc/<pid>/stat` of the process group, per process so one that exits does not zero
  the rate. macOS refuses the `metrics` topic for now.
- `metrics.history {service?}` returns the samples kept in memory while someone followed
  `metrics` (one hour per service), so a chart can start filled.
- `Client::call` keeps events that arrive before its reply (up to 1024, then the oldest
  are dropped behind one `lagged`); `Client::next_event` returns them in order. Unknown
  event kinds are skipped, so older clients keep working.
- A status change whose service can no longer be described (its PHP version was just
  removed) is sent as `lagged {of: "services"}` so clients list services again.

## Version registry

A registry is two static files under a base URL (default
`https://env.javal.ge/registry/v1/`, override with `url` in `config.toml` or
`JAVAL_ENV_REGISTRY`):

- `index.json`: `schema`, `serial`, `expires` (unix seconds) and
  `tools.<tool>.versions[].platforms.<os-arch>` = `{ url, mirrors?, sha256, size, format, root? }`;
  `mirrors` are other places with the same bytes, tried in order when `url` fails;
  `format` is `zip` (default) or `file`, one file kept under the name its URL ends with
  (`composer.phar`);
  `root` names the archive folder to unpack when other files sit beside it (Apache Lounge).
  The platform `any` is for archives that fit every platform (phpMyAdmin); an entry for
  this platform wins over it. Artifact URLs are `https://` or relative to the base URL.
- `app` in it, `{ version, url, platforms }`, names the newest release of Javal Env, the page
  to get it from and, per platform, its installer: an artifact of format `file`. `app.newest` (`jve update`, MCP `check_for_update`, a card on the Overview page)
  compares it with the running version and installs nothing. The page makes the daemon read the
  list at most once a day and shows no error; the other two read it now. After a release is
  published, `registry/index.json` gets the new `app` and the list goes out again.
- `app.update` (the card's button, `jve update --install`, MCP `install_update`, level full)
  installs it, only when the user asks. The daemon downloads the installer, checks size and
  hash and starts the installer in passive mode, but not while a database is exported or
  imported, a site is created or a plugin action runs. The installer stops the daemon, which leaves what ran in `<data>/start-again.json`,
  and opens the new app; the next daemon starts what the file names if it is less than 15
  minutes old. A copy without the installer's `uninstall.exe` beside it
  (a build of one's own) refuses.
- `index.json.sig`: `{ "signatures": [{ "key_id", "signature" }] }`, Ed25519 over the
  exact bytes of `index.json`. `key_id` is the first 8 bytes of SHA-256 of the public key.

The daemon accepts an index only if a trusted key signed it, it has not expired and its
`serial` is not below the highest one it accepted before (stored in
`<data>/registry/state.json`), which blocks rollback to an old index. Trusted keys are the
built-in official keys, `trusted_keys` in
`config.toml` and `JAVAL_ENV_TRUSTED_KEYS`. Both environment variables are read by the daemon, so they
take effect when it starts (`jve daemon stop` first if it is already running).

Install steps: pick the highest version matching the request for this platform, stream
the archive into `<data>/tmp/install-*` while hashing, compare size and SHA-256, unzip
(entries must stay inside the target, links refused, setuid bits dropped, 8 GiB cap), write `.javal-env-install.json`, then rename into
`versions/<tool>/<version>`. Installs and removals run one at a time. A single top
folder is stripped only when its name contains the tool or version. Downloads time out
after 60 s without data. Leftover staging folders are swept when the daemon starts.
`file://` registries work for mirrors and tests. HTTPS uses the OS TLS stack (SChannel on
Windows) with the system root store.

The official list: `registry/index.json` holds the programs, with their own download sites
as `url`. `scripts/update-registry.py` finds new releases for it. The Windows release job
installs and runs one version of each program. The workflow "Version list" (started by hand)
downloads every file of the list and compares it, adds the packages of `plugins/`, stamps
`serial` (the time) and `expires` (a year), signs the list and publishes it on GitHub Pages
behind `env.javal.ge`, an address that can move elsewhere. Only the signing job can read the
key. It waits for the owner's approval (environment `version-list`), signs with `openssl`
(`scripts/sign-registry.sh`), runs nothing that was built, and refuses a list whose programs
or plugin packages differ from the reviewed files (`scripts/check-registry.py`). The last job installs from the signed list with the built-in
keys, so a list that no app accepts never goes out. `OFFICIAL_KEYS` holds two keys: the one
that signs, and a spare that stays offline. If the first one leaks, the next list
is signed with the spare, which released apps already trust. Those apps still trust the leaked
key too, so a release without it has to follow at once.

Publishing: `jve registry keygen --out key.hex` prints the public key;
`jve registry sign index.json --key key.hex` writes or extends `index.json.sig`.

## Modules

A module is a TOML manifest: `id` (`ge.javal.env.php`), `name`, `tool` (registry tool and
`versions/<tool>/` folder), `category` (`language`, `web-server`, `database`, `web-app`,
`tool`), `description`, `homepage` and `binaries`. Built-in manifests live in
`crates/core/modules/` and are compiled in: PHP, Nginx, Apache, MariaDB, MySQL,
PostgreSQL and phpMyAdmin. Two modules may not share a tool or a binary name, so MariaDB
exposes `mariadb*` names and MySQL `mysql*` names.

Categories: `language`, `web-server`, `database`, `web-app`, `tool`, `cache`, `mail`,
`storage`, `search`, `queue`, `other`. A description is a string or a table of
translations (`[description] en = "..." ka = "..."`).

`config.toml` `[modules] enabled` lists the modules that are on; without it PHP, Nginx and
MariaDB are on. The daemon edits only that key and keeps comments. A module that is off
keeps its installed versions and has no shims; its services do not start (`-32004`).
`versions.install` turns the module of the tool on and says so (`turned_on`).
Services join manifests in Phase 2.

Shims are derived state, rebuilt at daemon start and after every install, removal or
switch: one copy of `javal-env-shim` per binary of each enabled module with at least one
installed version, plus `shims/shims.json` mapping each shim to its tool, which the shim
reads to find `mysqld` under `versions/mysql/`. A command can be a script
(`[scripts.<command>]`, such as `npm` run by `node` or `composer` run by `php`): the map then
also names its file and the command that runs it, and the shim starts that program with the
script as its first argument, without a `.cmd` file or a shell. The program comes from the
same version when it is the same tool, otherwise from the version the current folder asks
for. `jve which` uses the same code (`resolve_command` in core). A shim that is running on Windows is
renamed into `<data>/tmp` and deleted by the next sweep.

## Plugins

A plugin is a module that does not ship with Javal Env: a folder with `plugin.toml`, in
the module format, plus config templates. The daemon reads the manifest, renders the
templates and runs the program from the plugin's tool exactly as it does for built-in
modules. What templates cannot express, a plugin does in [code of its own](#plugin-code),
which only ever runs in a sandbox.

The author guide is [PLUGINS.md](PLUGINS.md). Official plugins live in `plugins/<name>/`
(id `ge.javal.env.<name>`) and are linted as the official registry would by
`crates/core/tests/official_plugins.rs`: Mailpit (mail catcher), Garnet (Redis-compatible
cache; Redis has no official Windows build) and Elasticsearch (single node, security off,
`.bat` launcher, plugin install/list/remove actions), Node.js (`node`, `npm`, `npx`) and
Composer, which add commands but no service. MinIO was dropped: upstream no
longer publishes community binaries.

Package layout: `plugin.toml`, optional `README.md`, `LICENSE`, `icon.svg`, `plugin.wasm`
(up to 8 MiB, not counted below) and `templates/...`. Nothing else (hidden entries such as `.git` or `.DS_Store` are skipped),
no links, at most 200 files, 1 MiB per file and 4 MiB in all, names of letters, digits,
`.`, `_` and `-`, four levels deep at most.

Plugin fields on top of the module format:

- `api = 1` (required), `version` (required, the plugin's own), `author`, `license`,
  `platforms` (`windows-x86_64`, or just `windows`; empty means all).
- `[settings.<key>]`: `type` (`port`, `int`, `bool`, `string`, `secret`, `choice`,
  `list`), `default`, optional `label`, `description` (string or translations), `min`,
  `max`, `choices`. Ports are 1024-65535; text has no braces or control characters and
  256 bytes at most. `secret` is text shown as a password field and hidden from MCP
  clients below `full`. Values chosen by the user are kept in `config.toml` under
  `[module_settings."<id>"]` (a list as an array of inline tables).
- A `list` setting (such as FTP users) holds up to `max_items` (default and most 100)
  records with the `[settings.<key>.fields.<field>]` it defines: 1 to 16 fields of type
  `int`, `bool`, `string`, `secret` or `choice`, each with a `default` (used when an item
  leaves it out) and optional `required = true` (text may not be empty). `unique = "<field>"`
  refuses two items with the same value. Lists are for templates only; `{settings.<key>}`
  of a list in an argument is an error. Over RPC (`modules.settings`, `set_settings`) a
  list value is a JSON array of objects, and `SettingInfo.fields` describes the fields;
  the CLI takes JSON: `jve plugin set <id> users='[{"name":"ann"}]'`. Stored items keep
  loading after an update drops or renames a field (the old field is ignored). An MCP
  client below `full` sees secrets as `[redacted]`; sending that back keeps the stored
  value (a list item is matched by its `unique` field), and new secret values are masked
  in the audit log.
- `{settings.<key>}` in any string under `[[services]]`. It is filled when the manifest is
  loaded, as values in the parsed TOML (never by editing the text): as text everywhere,
  and as a number inside `ports`, so `ports = ["{settings.port}"]` reads as a port. An
  unknown key is an error, and a service that names a `port` setting must list it in
  `ports` (so it is checked before start and shown before install).
- `[[services.files]]` `template` (path in the package) and `dest` (`{state}/...`): written
  before every start with settings and path placeholders filled in. Template tags
  (`crates/core/src/template.rs`): `{settings.<key>}` (text), `{settings.<key>|json}`
  (JSON: quoted, escaped text, or a list as an array of objects), and
  `{#each settings.<list>}` ... `{/each}` repeating its block per item with
  `{item.<field>}` / `{item.<field>|json}` inside (no nesting). A loop tag followed by a
  line break drops it, so tags on their own lines leave no blank lines. Other braces, and
  `{item.<x>}` outside a loop, are plain text. Templates are parsed against the definitions, so a wrong tag inside a loop
  is reported by `jve plugin lint` even while the list is empty.
- `[[services.init]]` `binary`, `args`, `creates` (`{state}/...`) and `timeout_secs`
  (default 120, at most 600): run in order before a start while `creates` is missing;
  output in `<state>/logs/init.log`; an empty file is written at `creates` if the step
  made nothing there. A step may set its own `launcher`.
- `launcher = "exe"` (default) or `"script"`. A script is found as `<binary>.cmd` then
  `<binary>.bat` on Windows (such as `elasticsearch.bat`), or `<binary>.sh` then `<binary>`
  elsewhere, in the version folder or its `bin`. Rust's `Command` escapes batch-file
  arguments (and refuses ones it cannot escape safely); on top of that, every argument of
  a script service (`args`, `reload_args`, `check_args`, `stop_args` without
  `stop_binary`, and script setup steps) must not contain `% ! " ^ & | < > ( )` or
  control characters, checked in the manifest and again once paths are filled in.
- `[services.env]`: environment variables for the service, its setup steps and its stop,
  reload and check commands, such as
  `ES_JAVA_OPTS`. Names are `[A-Za-z_][A-Za-z0-9_]*` up to 64 characters; `PATH`,
  `PATHEXT`, `COMSPEC`, `SYSTEMROOT`, `WINDIR`, `SYSTEMDRIVE`, `PSMODULEPATH`,
  `NODE_OPTIONS`, `PYTHONSTARTUP`, `LD_*`, `DYLD_*` and `JAVAL_ENV_*` are refused (any
  case). Values are up to 4096 bytes, no control characters, and may use `{version}`,
  `{state}`, `{logs}` and `{settings.<key>}`; in plugins they may not hold `0.0.0.0`,
  `[::]` or `*:`.
- `on_demand = "allowed" | "never"` (default `allowed`): whether the user may let the service
  sleep until someone connects (see "On-demand services").
- `port_ranges = [[low, high]]`: inclusive, at most 100 ports each, at most 256 ports per
  service in all; bounds may be port settings. Merged into `ports` when loaded, so they are
  checked free before start, listed in the install permissions, and follow the plugin
  port rules. Start does not wait for them to accept connections (the program opens them
  on demand, like FTP passive ports).
- `[[actions]]` (any module, at most 32): commands the user runs on demand, such as
  flushing a cache. `id` (letters, digits, `-`, `_`), `label`, `description`, `binary`
  and `launcher` (from the module's tool, like a service), `args`, `[actions.inputs.<key>]`
  (typed like settings, except `list`, kept in the listed order; `required` text may
  default to empty), `confirm` (a question; the daemon refuses to run without
  `confirmed`), `service` (default: the module's first service), `requires_running` or `requires_stopped`,
  `timeout_secs` (default 60, at most 600). Arguments may use `{version}`, `{state}`,
  `{logs}`, `{settings.<key>}` (filled at load) and `{input.<key>}` (filled once at run
  time, never expanded again; no shell; for script launchers input values are refused if
  they hold characters a `.cmd` cannot take safely). Plugin actions may not listen on
  every interface: argument, input defaults and choices are checked at install, the
  filled arguments again before each run. An action runs in the service's state folder
  with its `[services.env]` and the version the service runs or would run (a database's
  data folder can pin a major); an action of a module without services runs in
  `<data>/modules/<module id>` (deleted when the plugin is removed with its data) with
  the newest installed version. It runs as a process tree that is killed on timeout;
  output is read for at most 2 s after the program exits, so a background child holding
  the pipes cannot hang it. Output (stdout then stderr) is kept to the last 64 KiB; a
  non-zero exit is a result (`ok: false`), not an RPC error.
  RPC: `modules.actions`, `modules.run_action {module, action, inputs, confirmed}`. CLI:
  `jve action <module>` lists, `jve action <module> <id> key=value [--yes]` runs. MCP:
  `list_module_actions` (read), `run_module_action` (change; actions with `confirm` need
  `full`; secret inputs, and below `full` secret setting values, are masked in the output
  and the audit log). The app shows an Actions panel with
  an input form, an inline confirmation and the output. Install permissions list action
  ids, so a registry entry must declare them too.

Rules only plugins follow (built-in manifests are reviewed with the code): ids under
`ge.javal.env.` are reserved; no built-in `config`; ports 1024 and up; no argument that
listens on every interface (`0.0.0.0`, `[::]`, `::`, `::0`, `[::0]`, `*`, or a host-less
`:8025`, `*:8025`, `0:8025`), and no template or environment value holding such an
address, a bare `*` after a `bind`/`listen` directive, or a `listen` with only a port.
Templates are checked rendered: at lint with the defaults, again with the new values
when settings change (`modules.set_settings` refuses), and again before every start, so
a setting cannot put a wildcard address into a config. Plugins must
name 127.0.0.1 explicitly; a program whose default is every interface needs its bind
option set. Every module still has its own
tool, binaries and service names, so a plugin cannot take over PHP's shim or MariaDB's
service.

Installed plugins live in `<data>/plugins/<id>/` with `.javal-env-plugin.json` (source,
original path, time). The catalog is built-in modules plus each plugin folder that loads,
matches its folder name, runs on this platform and does not clash with what is already
in; the others are reported by `plugins.list` with the reason and are otherwise ignored.

Install from a folder (`plugins.install_local`, `jve plugin install <path> --dev`) is for
plugin authors and is unsigned: the daemon checks the folder (`plugin::lint`), checks it
fits with the other modules using the settings already saved for it, copies only the
package files into `<data>/tmp/install-plugin-*`, checks the copy again, then swaps it in
by rename. A new plugin is switched on; an update stops the plugin's running services and
starts them again afterwards (same names, plus services the new copy adds; failures come
back as `warnings`). `plugins.inspect_local` runs the same checks and returns what an
install would do (ports, commands, setup steps) without installing. `plugins.remove` only accepts installed plugin ids, stops its services
(read from its manifest without the full checks, so a plugin that no longer loads is
still stopped), switches it off and deletes the folder; `purge` also deletes its
services' state folders and saved settings. `modules.set_settings` checks every value
against its definition, checks the manifest still loads, saves only the values the user
chose (defaults stay defaults, so a newer plugin's defaults apply), and restarts the
module's running services; one that fails is reported in `problems`.

### Plugin code

`[code] hooks = [...]` in the manifest says which hooks `plugin.wasm` implements. The daemon
calls only those, so the manifest (and with it the review before install and the signed
registry entry) says everything the code is used for, and nothing has to be compiled to find
out. The file is part of the package, so its hash is signed like the templates.

- **Interface:** `crates/wasm/wit/plugin.wit`, package `javal-env:plugin@1.0.0`, one
  interface per hook, so a component exports just what it needs. New hooks are new
  interfaces; existing ones never change. It targets WASI 0.2 with plain synchronous calls.
- **Sandbox:** the `javal-env-wasm` crate, on Wasmtime's component model. Every call gets a
  new instance on its own thread. WASI is linked because language runtimes expect it, with
  nothing behind it: no files, environment, arguments or programs, and every socket and name
  lookup refused.
- **Access** only for the hooks that do things (`before-start`, `after-stop`, `health`,
  `run-action`): the service's state folder as `/state`, the plugin's folder as `/plugin`
  (read-only), TCP to its own ports on 127.0.0.1 with `connect = true`, and `programs.run` for
  the tool's programs that `[code] programs` lists, under the rules of actions. Both are shown
  before install. The two hooks that turn settings into an answer get none, so trying out
  settings has no effect.
- **The state folder is not trusted:** the daemon keeps its own notes about plugin
  services in `<data>/run` (a forged run record would make it run any program) and writes to a
  state folder through a directory handle (`cap-std`) that no link leads out of.
- **`before-start`** runs right before the process, once arguments and ports are checked, so
  data is not migrated for a start that cannot happen. **`after-stop`** runs in the
  supervisor's task before the service counts as stopped, so a restart waits for it, and with
  the settings the service ran with.
  **`health`** is asked only while a start waits (at most 15 s, no polling later); what it
  still waits for becomes the start's message. **`run-action`** serves actions with
  `code = true`, with the same confirmation and access levels as other actions.
- **Limits:** 64 MiB over all memories and tables, 5 s of real time, 60 s for
  `before-start`, 10 s for `after-stop`, `timeout_secs` for actions (epoch interruption stops
  code that computes, a timeout stops code that sleeps), 16 MiB copied out of the sandbox,
  1000 open handles, 200 files with 4 MiB of text, 200 log lines.
- **`render-files`** runs for one service before its start. It returns `{state}/...` paths
  and text; the daemon applies the checks templates get (plain path inside the state folder,
  no listen-everywhere address, no clash with templates, setup outputs or each other), fills in the path placeholders
  and writes them. `<data>/run/<service>.files` lists them, so files that are no longer
  returned are deleted, also after an update that drops the hook.
- **`validate-settings`** runs in `modules.set_settings` after the type checks.
  `render-files` is then tried for every service, so settings that would stop a start are
  refused before they are saved. The whole check shares one 5 s limit, since other changes
  wait for it.
- **Install** (and `plugins.inspect_local`) compiles the code without running it and checks
  that it exports its hooks and imports only what the sandbox offers.
- **Cost:** compiled code is cached in `<data>/cache/wasm` by Wasmtime's own cache, which
  keys by content, compiler settings and version and trims itself. Engine and code are
  dropped after each use, so nothing stays in memory. The daemon's cargo feature `wasm` (on
  by default) leaves all of it out; such a build refuses plugins with code.
- **Starting point:** `jve plugin new <id> [--code]` only writes files, so it needs no daemon.
  Its templates are in `crates/cli/templates`; a test builds the generated code and runs every
  hook in the sandbox, so template and interface cannot drift apart.
- **Logs and errors** from the code are cut to one line, and values of secret settings are
  blanked in them before anything is cut, since AI clients below full access can read both.

### Plugin registries

Plugins are published in the same signed `index.json` as tool versions, under
`plugins."<id>".versions`: `version`, `api`, `name`, `description`, `author`, `license`,
`homepage`, `category`, `platforms`, `permissions` (ports, binaries, services,
keeps_running, setup_steps) and `artifact` (zip of the plugin folder, at most 8 MiB,
same URL, size and SHA-256 rules as tool archives). `jve plugin pack <dir>` writes a
reproducible zip and prints that entry; `jve registry sign` signs the index.

Sources:

- The official registry (`[registry] url`, keys built in or in `trusted_keys`). Only it
  may offer ids under `ge.javal.`; plugins installed from it are recorded as `official`
  and may use the `ge.javal.env.` prefix.
- User-added sources, `[[plugin_sources]] url, key, name` in `config.toml`
  (`plugins.sources.add`, `jve plugin source add <url> --key <hex>`). Each is verified
  only with its own key, never the official keys and never another source's, and keeps
  its own rollback serial. `https://` (or `file://` for mirrors) only. Reserved ids it
  lists are ignored and reported in `problems`.
- Local folders (`--dev`), unsigned, as above.

`plugins.available` lists the newest installable version (plugin format `api = 1`, this
platform) of every plugin from every source, with the installed version and whether a
newer one exists from the same source; a source that cannot be read is reported in
`problems` and the rest are still listed. `plugins.install {id, version?, source?}` picks
the named source, else the official registry when it offers the id, else the only source
that does (several: an error asking to choose). It downloads into `<data>/tmp`, checks
size and SHA-256 against the signed entry, unpacks, lints, and refuses the package unless
its id, version and permissions are exactly what the entry (and so the marketplace)
showed. Then it goes through the same install path as a folder, recording the source in
`.javal-env-plugin.json`. A plugin installed from one registry cannot be replaced from
another (remove it first), so a second source cannot take over its updates.
`plugins.update {id}` installs the newest version from the recorded source and returns
the current one with a warning when nothing is newer. Removing a source keeps its
plugins; their updates then fail with a clear message.

Tools of a plugin installed from a user-added source (`versions.install <tool>`) are
downloaded from that source's own `tools` block and verified with its key; every other
tool comes from the official registry. The owner is found from the installed plugin
folders directly, so a plugin that does not load right now still keeps its tool away
from the official registry; two sources naming one tool is an error.

A plugin entry this build cannot use (bad id, version, URL, size or name) is left out of
the index with a warning in the daemon log; tools must all be valid. One odd plugin entry
therefore never blocks tool installs. `jve plugin lint` and `jve plugin pack` skip the
platform check, so a Windows-only plugin can be packed on Linux CI; installing still
checks it. `jve plugin install --dev` asks `plugins.inspect_local` first and installs
exactly what it showed (with the saved settings), like the app.

CLI: `jve plugin list|search|install|update|remove|lint|pack|settings|set` and
`jve plugin source list|add|remove`. MCP: `list_plugins`, `module_settings`,
`list_available_plugins`, `list_plugin_sources` (read), `set_module_settings`,
`inspect_plugin_folder` (change), `install_plugin_folder`, `install_plugin`,
`update_plugin`, `add_plugin_source`, `remove_plugin_source`, `remove_plugin` (full).
App: a Plugins page with three tabs. Browse lists `plugins.available` with search and
category filter, and shows a plugin's permissions for review before Install (updates show
as a button). Installed lists `plugins.list` with update, remove (with or without data)
and a settings form built from `modules.settings` (port, int, bool, string, secret,
choice, and lists as an editable table;
checked in the page, again by the daemon; only changed values are sent). Sources lists and
adds or removes user sources (https URL plus a 64-hex key). "Install from folder" runs
`plugins.inspect_local` and asks before `plugins.install_local`, passing what was reviewed
as `expected` (id, version, permissions) so a folder that changed in between is refused;
every install also checks that the staged copy matches the checked source. Install and
update send the exact version and source shown, and updates show the new version's
permissions first. Remove offers "keep data" and "delete data" as separate buttons. A
plugin's homepage opens only if it is a plain `https://` page. Turning plugins on or
off and installing their program versions stays on the Modules page.

## Services

A manifest can declare `[[services]]`: `name`, `binary` (found in the highest installed
version), `args` with the placeholders `{version}`, `{state}` (`<data>/services/<name>`) and
`{logs}`, optional `stop_args` for a graceful stop (run with `binary`, or with
`stop_binary` from the same version, such as `pg_ctl`), optional `reload_args` (a config
reload without a restart), optional `check_args` (a config test run before every reload; a
failure keeps the old config running and is reported) and, Windows only, `stop_event` / `reload_event` (named events
the server waits on, `{pid}` replaced with its process id; `reload_event` is used instead of
`reload_args` there), `ports` and `config` (a built-in config the daemon writes before
every start). Arguments are a list and never go through a shell.

The supervisor runs one tokio task per service that waits on the child; nothing polls.
Output goes to `<logs>/<name>.log` (rotated at 10 MiB). Ports are checked on 127.0.0.1
before start: a port taken by another program gives `-32005`, any other bind error (such as
no permission) fails the start with the OS message. A service that exits by itself restarts
after 1, 2, 4 ... 30 s and is marked failed after 5 exits in 2 minutes. Stop runs
`stop_args` (or SIGTERM on Unix; on Windows without `stop_args` the tree is ended at once),
waits 10 s, then kills the whole tree. A service shows `stopping` until its processes are
gone. Starting a running service changes nothing and does not rewrite its config.

- Windows: each service has its own Job Object with `KILL_ON_JOB_CLOSE`, so workers and
  children die with it, and with the daemon (databases differ, see below). The child starts suspended, is put in the job,
  then resumed, so nothing it spawns can escape the job. No console window.
- Unix: each service leads its own process group. The daemon stops services on Ctrl+C,
  SIGTERM and SIGHUP. Known limit: signals go to the group id, so a group whose leader
  already exited could in theory be reused by the OS; the window is a few milliseconds.

Turning a module off stops its services. Daemon shutdown stops all services, unless the
`keep_databases_running` setting is on (see below).

### Databases and daemon exit

Manifests mark MariaDB and PostgreSQL `outlive = true`. Such a service runs in a *named*
job without `KILL_ON_JOB_CLOSE` (Windows; on Unix its process group simply survives) and
the daemon writes `services/<name>/run.json` (`run/<name>.json` for plugins) (pid, process start time, full spec) when it
starts it. So a daemon crash never kills a database mid-write.

- **Clean exit** (`jve daemon stop`, tray Quit, `daemon.shutdown`): the global setting
  `[services] keep_databases_running` (default **off**, like FlyEnv, which stops everything
  on quit) decides. Off: databases are stopped like every other service and the record is
  deleted. On: they are let go of and keep running.
- **Start:** before serving requests the daemon reads each record, checks that the pid
  still runs the same program with the same start time (so a reused pid is never taken),
  and takes the process over: same status, metrics through the reopened job, exit seen
  through a pidfd (Linux) or a registered wait (Windows), no polling. A crash after the
  takeover restarts it as usual; a stop removes the record. Stale records are deleted.
- Settings: RPC `settings.get` / `settings.set {keep_databases_running, front_proxy,
  start_with_windows}`, CLI `jve settings [--keep-databases-running on|off]
  [--front-proxy on|off] [--start-with-windows on|off]`, Settings page "On exit", "Front
  proxy" and "On sign-in".
- Only Windows and Linux can watch a process that is not their child without polling, so
  on other systems (macOS, later) databases are ordinary services that stop with the
  daemon.
- If the run record cannot be written, the database is not started (it could not be
  taken over later).
- **One daemon per data folder:** the daemon holds a lock on `<data>/daemon.lock` until it
  has stopped its services. The next one accepts connections at once but answers when it
  has the lock, so a restart never takes over a database that is shutting down.
  `<data>/daemon.pid` names the holder. `jve daemon stop` waits until the daemon it
  asked no longer has the lock.

A version that a running service uses cannot be removed (`versions.remove` answers `-32602`), and
`services.list` reports the version that is running. Nginx is the first service: the daemon
writes `services/nginx/conf/nginx.conf` (listens on `127.0.0.1:80`, includes
`services/nginx/sites/*.conf`, errors to stderr so they show in `jve logs nginx`) and a
welcome page. The access log rotates at 10 MiB before each start.

## MariaDB

The `mariadb` service runs `mariadbd --defaults-file=services/mariadb/my.ini` on
`127.0.0.1:3307` (3307 so it never fights a MySQL on 3306). `my.ini` is rewritten on every
start (utf8mb4, 128 MiB buffer pool, `skip-name-resolve`), then includes `conf.d/`, where
`custom.cnf` is created once and never overwritten, then sets `datadir`, `port` and
`bind-address=127.0.0.1` last so user settings cannot move them. On the first start the
daemon runs `mariadb-install-db` (at most 180 s) into `data.tmp` and renames it to `data`
only on success, so a failed first start leaves nothing half made; its output goes to
`logs/mariadb-install.log`. Before the rename, `mariadbd --bootstrap` runs on the new folder
with SQL on stdin that gives `root` at `localhost`, `127.0.0.1` and `::1` a generated
password and drops `root` at the machine's name and anonymous users (see "Database
passwords"). Its output goes to `logs/mariadb-bootstrap.log`; both steps together get the 180 s, and a
failed step removes the folder like a failed install.

Clean stop: on Windows the manifest's `stop_event = "MySQLShutdown{pid}"` names the event
mariadbd waits on, so the daemon sets it instead of killing the process; on Unix it gets
SIGTERM. The manifest gives MariaDB 60 s (`stop_timeout_secs`, default 10 s) before the
tree is ended. `stop_event` must contain `{pid}` and only letters, digits and `_`, so a
manifest cannot signal another program's events. `services.start` answers once the
service's ports accept connections (at most 15 s, sooner if it crashes), so a script can
connect right after `jve start mariadb`; when the service is down again by then, `jve start`
and `jve restart` name its log and exit with 1. A start asked for between two tries after a
crash runs at once, with the settings of that moment. It survives a daemon crash and, with
`keep_databases_running`, a clean exit (see [Databases and daemon exit](#databases-and-daemon-exit)).

## Apache

The `apache` service runs `httpd -d <version> -f services/apache/conf/httpd.conf
-DFOREGROUND`. Behind the [front proxy](#front-proxy) (the default) it listens on its
internal ports `127.0.0.1:18081` and `18444`; with the proxy off, on `127.0.0.1:8080` and,
when HTTPS works, `127.0.0.1:8443`, next to Nginx on 80/443. The daemon writes `httpd.conf` on every start:
`ServerRoot` is the version folder (Apache Lounge layout on Windows: `bin/httpd.exe`,
`modules/`, `conf/mime.types`), runtime files go to `services/apache/logs`, errors and
access to `<logs>/apache-error.log` / `apache-access.log`, and it includes
`services/apache/sites/*.conf`. Each `LoadModule` sits in `<IfModule !x>`, since builds
differ in which modules are compiled in (Linux packages build `log_config` in, Windows
builds the MPM and `unixd` in). As root (containers, CI) workers run as uid 65534.

Stop: SIGTERM on Unix; on Windows the event `ap<pid>_shutdown` that console httpd waits on.
Reload: `httpd -k graceful` on Unix (signals the pid file's process). On Windows `-k`
only talks to an installed Windows service, which may be someone else's Apache (XAMPP and
others install `Apache2.4`), so the daemon sets `ap<pid>_restart` instead
(`reload_event`). That event does not test the config, so `httpd -t` (`check_args`) runs
first. Windows Apache has no CI run yet.

PHP goes through `mod_proxy_fcgi` to a `balancer://` over the pool's php-cgi ports
(`retry=0`, so a restarted worker is used again at once). Through a balancer,
mod_proxy_fcgi passes `SCRIPT_FILENAME` with extra leading slashes, an empty `SCRIPT_NAME`
and the file path as `PATH_INFO`; php-fpm repairs that, php-cgi does not. Each Apache site
therefore sets the CGI variables itself with `ProxyFCGISetEnvIf` (`ProxyFCGIBackendType
GENERIC`): `SCRIPT_FILENAME` as a plain path (keeping a Windows drive letter),
`SCRIPT_NAME` from the path under the site root, `PATH_INFO` from the URL after `.php`.
That matches what Nginx sends, so front controllers (`.htaccess` rewrites to `index.php`)
and `/index.php/route` URLs behave the same on both servers. Sites read `.htaccess`
(`AllowOverride All`); `mod_rewrite`, `mod_access_compat`, `mod_authz_host`, `mod_env` and
`mod_headers` are loaded for it.

## PostgreSQL

The `postgresql` service runs `postgres -D services/postgresql/data -c
config_file=services/postgresql/postgresql.conf` plus `-c port=5432 -c
listen_addresses=127.0.0.1 -c unix_socket_directories=`. Command-line settings win over
every config file, including `postgresql.auto.conf` from `ALTER SYSTEM`, so neither a user
setting nor a tool can move the port or open the server to the network. Only TCP is used,
which avoids socket path limits. `postgresql.conf` is rewritten on every start: it includes
initdb's `data/postgresql.conf` (memory sized for the machine), then `conf.d/`, where
`custom.conf` is created once and never overwritten.

On the first start (no `data` folder) the daemon runs `initdb -U postgres
--pwfile=<file> --auth=scram-sha-256 --encoding=UTF8 --no-locale` through the same bounded `data.tmp` then rename step as
MariaDB, logging to `logs/postgresql-init.log`. A `data` folder without `PG_VERSION` is
refused with an error and never deleted. A data folder works only with the major version
that made it, so the daemon reads `PG_VERSION` and runs the highest installed version of
that major; installing 17 next to a 16 cluster keeps running 16, and with no 16 installed
the start says which major to install. Upgrading data between majors (`pg_upgrade`) is not
automated yet.

Superuser `postgres` gets a generated password; the password file for initdb is
owner-only and removed right after. With scram-sha-256 for every connection, a password is
needed even from this machine, which matters because a superuser can run programs (`COPY
... TO PROGRAM`) as the user that runs the server.

## Database passwords

When the daemon creates a MariaDB or PostgreSQL data folder, it generates a 24-character
password (letters and digits, from the OS random source) for the superuser and saves it in
`services/<name>/password`: owner-only on Unix, and inside the user's own
`%LOCALAPPDATA%` on Windows. The password never appears on a command line (stdin for
MariaDB, a temporary file for initdb), so other processes cannot read it from the process
list. `db.credentials` (CLI `jve db <service>`) returns host, port, user, password and a
connection URL. Any client of the local API can read it, which is the same user who can
read the file; the MCP server redacts it (see [MCP server](#mcp-server)). FlyEnv, by comparison, sets the
fixed password `root` for MySQL/MariaDB and uses trust authentication for PostgreSQL.

A new first start deletes any old password file before it begins, and `db.credentials`
reports a password only while the `data` folder exists, so a stale file never shows. Data
folders made before this keep their superuser as it was (no password unless the user
set one); `db.credentials` says so in `note`. A password the user changes outside Javal
Env (for example in phpMyAdmin) is not tracked: the file keeps the old one.

### Choosing passwords and creating databases

The generated password is only the default. Two calls change things, for the CLI, the GUI
and MCP alike:

- `db.set_password {service, user?, password?}` (`jve db <service> password [PW] [--user U]`):
  a random password when `password` is left out. For the superuser before the first start,
  it is kept in `password.next` and the first start uses it instead of a random one. On a
  running server it runs `ALTER USER` for every host of the account (MariaDB) or `ALTER
  ROLE` (PostgreSQL), signed in with the current password, then saves the new one.
  Other users may not be server-owned names (`mysql`, `public`, `pg_*`, ...). There
  is never a window without authentication; FlyEnv instead restarts MySQL with
  `--skip-grant-tables` to change a password.
- `db.create {service, database, user?, password?}` (`jve db <service> create NAME [--user U]
  [--password PW]`): creates the database (MariaDB `utf8mb4_unicode_ci`, PostgreSQL UTF-8)
  and, with `user`, an account that may use only that database: MariaDB grants on `db.*`
  for `localhost`, `127.0.0.1` and `::1`; PostgreSQL makes it the owner and revokes the
  database from `PUBLIC`. An existing user gets the new password, and the answer warns in
  `note`. The answer carries the connection details and URL. An existing database is
  refused.

The daemon runs the server's own client (`mariadb`, `psql`) from the running version, with
the superuser password in the environment (`MYSQL_PWD`, `PGPASSWORD`) and the SQL on stdin.
- `db.list {service}` (`jve db <service> list`): the user's databases with their size.
- `db.export {service, database, file, replace?}` (`jve db <service> export NAME [FILE]`) and
  `db.import {service, database, file}` (`jve db <service> import NAME FILE`): see
  [Import and export](#import-and-export).

Database and user names must match `[a-z_][a-z0-9_]{0,62}` and server-owned names (`mysql`,
`root`, `postgres`, `pg_*`, ...) are refused. Chosen passwords are 1-128 printable ASCII
characters without spaces. MariaDB gets them as escaped literals (scripts first drop
`NO_BACKSLASH_ESCAPES` for the session). PostgreSQL never sees them in SQL: the daemon
computes the SCRAM-SHA-256 verifier itself (as `psql \password` does), so a statement log
cannot leak them. URLs percent-encode them.

`db.*` changes hold the daemon's change lock, like starts and stops, so they never race a
first start that is creating the data folder. Accounts change in one statement per call,
and `db.create` changes an existing user's password only as its last step, so a failure
leaves the old password working.
In a MariaDB database-level grant `_` is a wildcard, so it is escaped (`my\_shop`.*). A
`db.create` whose user step fails drops the new database (MariaDB) or the new role
(PostgreSQL) again. An existing MariaDB user keeps every host it had, all with the new
password and the grant. Setting the superuser password while the first start is still
creating the data folder is refused.

Stop runs `pg_ctl stop -m fast` (`stop_binary`), which works on Windows too, where there are
no signals; the manifest allows 60 s. A stop command that fails at once (for example before
the server wrote its pid file) falls back to the normal stop instead of waiting out the
timeout. PostgreSQL refuses to run as root on Unix and, on Windows, from an elevated
(administrator) process. The daemon runs as the signed-in user, whose normal UAC token is
not elevated, so this only matters if the daemon is started from an elevated terminal;
initdb's or postgres's own message then shows in the error or in `jve logs postgresql`.

### Import and export

`dbdump.rs` runs the server's own programs (`mariadb-dump` and `mariadb`, `pg_dump` and
`psql` or `pg_restore`) and moves the bytes itself, so nothing goes through a shell and a dump
is never held in memory.

- **Files** are full paths ending in `.sql` or `.sql.gz`. What a file is, is read from its
  first bytes: gzip, plain SQL, or a `pg_dump -Fc` archive. Empty files, zip and UTF-16 (what
  PowerShell's `>` writes) are refused before the server sees them.
- **Export** writes to a temporary file in the target folder and renames it when it is
  whole. A file that exists needs `replace`. The dump drops the tables it has before it makes
  them, so it can restore the database it came from.
- **Import** makes the database when it does not exist, and drops it again when the dump
  fails. PostgreSQL runs a dump in one transaction, so a failed one is undone, unless the
  file commits on its own. MariaDB has no such thing for tables: what ran before the error
  stays, and the message says so. A second import into the same database is
  refused while one runs. A table that another program holds in an open transaction ends a
  MariaDB import after 30 s; PostgreSQL waits for it, because its dumps turn that limit off.
- **PostgreSQL owners:** the dump runs as the superuser, so that extensions and tables that
  belong to someone else are no obstacle. Afterwards what the import made goes to the
  database's owner, or its user could not use the new tables; what was there before stays as
  it is. Dumps hold no rights (`GRANT`), so tables that an import replaces lose theirs.
- **Trust:** the clients' own commands (`\!`, `\copy`, `source`) do not work in a dump
  (`--binary-mode`; `\restrict`, which `psql` has since August 2025: an older one is
  refused). This is not a sandbox: the superuser signs in, so SQL written for harm can do
  what a superuser can, as in phpMyAdmin. The app says so before an import, and MCP offers
  export and import only at `full`.
- Neither holds the change lock, because a large dump takes minutes. Stopping the server
  meanwhile makes the call fail with the client's message. An import that is cut off by the
  daemon's exit leaves a new MariaDB database with what came before; importing again
  replaces it.

## Sites and PHP pools

A site is `<config>/sites/<name>.toml` with `name`, `root`, optional `domain` (default
`<name>.test`, must end in `.test` or `.localhost`), optional `php` (a version request
such as `8.3`) and optional `server` (`nginx`, the default, or `apache`). Each site has
exactly one web server. Behind the front proxy every site's URL is plain
(`http://shop.test/`); with the proxy off, URLs carry the port when it is not 80/443
(`http://shop.test:8080/`). `sites.list` reports `server`. A site whose server module is
off or not installed gets a warning saying so. The files are the source of truth. Names, domains and roots are validated
strictly because they end up inside web server config (no quotes, `$`, braces or `;`).
`sites.update` changes only the fields it is given and checks only those, so a site whose PHP
version or folder is gone can still be changed otherwise; clients: `jve site set`, MCP
`update_site`, the app's Sites page.

`sites.detect {folder}` looks at a project folder before it is added: framework, folder to serve
(`public` for Laravel), whether it needs PHP, or the port of its own dev server. It checks file
names and `package.json` only (`core/framework.rs`, one table line per framework). Sites also
report `project` and `folder`, the project's own folder. Clients open that folder themselves
(`core/desktop.rs`: the app's site buttons, `jve site open`), because the file manager, terminal
and editors belong to the user's session. Only programs in that table run, by full path, without
a shell; the page passes a site name, never a path.

`sites.create {name, template, folder?, php?, server?}` starts a new project and adds it as a site
(`daemon/templates.rs`). A template is one file in `crates/core/site-templates/`, with only what
it needs of: `unpack` (a tool of the official version list, checked like any download, unpacked
into the folder), `files`, `run` (a command of Javal Env, run without a shell in the new folder
with the site's PHP) and `database` with `config` (a database and user of its own, written into
the project's settings file). Laravel, WordPress and an empty PHP page ship today;
`sites.templates` lists them with the tools still to install. The folder must be new or empty,
no site or database is ever replaced, and a project that could not be finished is deleted again.
Clients: `jve site new`, MCP `create_site`, the New site window. The official list must
therefore have a `wordpress` entry for platform `any`.

On every web server start, and after a site is added, changed or removed while it runs, the daemon
writes `services/<server>/sites/site-<name>.conf` for that server's sites plus
`_php-upstreams.conf` (an Nginx `upstream`, or an Apache `balancer://` that
`mod_proxy_fcgi` uses), lines up the PHP pools, then reloads each running server. Other `.conf` files in
that folder are the user's and are kept. A site whose PHP version is missing answers 503
for `.php` files, so PHP source is never served as a download.

**The user's own rules** for a site are a plain file next to the site's,
`<config>/sites/<name>.nginx.conf` or `<name>.apache.conf`, one per server so switching back
finds them again. The written site file includes it: before our own rules for Nginx, where
the first regex location wins, and after them for Apache, where the last setting wins. Nginx
rules with a `location /` replace ours. `sites.config` returns the rules and the whole
written file. `sites.set_config` saves new rules only if a test run (`nginx -t`, `httpd -t`)
accepts the config with them, then reloads a running server. Refused rules are put back and
the answer carries the server's message with file and line. They are saved with a warning
when no server is installed, or when another site's broken rules are what it refuses.
`server` and `was` guard against overwriting a change made meanwhile. Removing a site removes
its rules. Clients: `jve site config`, MCP `site_config` and `set_site_config` (needs `full`,
since Apache rules can start programs), the config tab of the app's Sites page.

A PHP pool serves one minor version (`php-8.3`) with its newest installed patch. Windows has
no PHP-FPM and php-cgi cannot fork workers there, so a pool is N plain `php-cgi -b`
processes (`[php] workers`, default 4, max 8), each supervised on its own port
(`20000 + major*100 + minor*10 + worker`, so 8.3 uses 20830-20837) and balanced by an
Nginx `upstream`. The same design runs on every OS. `PHP_FCGI_MAX_REQUESTS=0` keeps
workers from exiting on their own. Each pool gets a managed `php.ini` (see "PHP settings") and
`conf.d/custom.ini` for the user, which is never overwritten and loads last via
`PHP_INI_SCAN_DIR`.

Pools run only while the PHP module is on and a web server that has one of the pool's sites
runs: they start before that server and stop when the last such server stops (a restart
keeps them unless the server fails to come back), or when PHP or that server's module is
turned off. While the PHP module is off, PHP sites are written with the "no PHP" config
(503 for `.php`) and say why, rather than pointing at stopped pools. Site changes with no server running leave pools started by hand alone. Both servers share a pool. Before starting Nginx the
daemon waits until the pool ports listen (a bounded check of at most 5 s during start, not
background polling). A pool starts all or nothing; a pool that cannot start is reported as a
warning (on the `services.start` result or the `sites.*` result) and never keeps Nginx or
the other pools down. `services.list` shows one entry per installed PHP version, used by a
site or not; `jve start php-8.2` starts a pool by hand. Service names starting with `php-`
are reserved for pools.

### Built-in sites (phpMyAdmin)

With the phpMyAdmin module on and a version installed, `sites.list` (and the hosts file,
TLS and pools) also has a site `phpmyadmin` (`phpmyadmin.test`, Nginx, PHP `latest`, root =
newest installed version). It has no file in `sites/`; `SiteInfo.module` names its module
and `sites.remove` refuses it. A user site with that name or domain wins, so a user can
always override it. Turning the module on or off, or installing or removing a version,
writes the sites again and syncs the hosts file, like a site change.

Each time the site is written the daemon writes `config.inc.php` into the version folder
(owner-only): cookie auth, `127.0.0.1` and the MariaDB manifest port, `AllowNoPassword`
false, `VersionCheck` false (no call home), `TempDir` in `services/phpmyadmin/tmp`, and an
`include` of `services/phpmyadmin/config.user.inc.php` if present. The cookie secret
(32 random bytes, hex in `services/phpmyadmin/blowfish`, owner-only) is made once, so
sign-ins survive upgrades. The archive comes through the signed registry like every tool.

## Front proxy

The daemon itself listens on `127.0.0.1:80` and `:443` (`proxy.rs`, hyper 1 + rustls with
ring) and forwards each request by host name to the server of that site. It replaces the
v0.1 rule "Nginx owns 80/443, Apache gets 8080/8443"; the `front_proxy` setting (`[services]
front_proxy` in `config.toml`, default on, `jve settings --front-proxy on|off`) switches
between the two layouts, and changing it restarts running web servers.

- **Internal ports.** Each server gets two ports on loopback
  (`site::backend_ports`): Nginx 18080/18443, Apache 18081/18444. The proxy sends requests
  that came over HTTP to the first and those that came over HTTPS to the second, so a server
  knows the scheme from the port and never trusts a header. Nginx maps `$server_port` to
  `HTTPS` and `SERVER_PORT` for PHP and turns `absolute_redirect` off; Apache's second
  vhost has `ServerName https://<domain>:443`, so its own redirects keep `https://`.
- **TLS to Apache.** All of these ports speak plain HTTP except Apache's second one
  (`site::backend_tls`). `RewriteCond %{HTTPS} off` in `.htaccess` looks at the connection
  itself, so over plain HTTP a site that forces HTTPS would redirect forever. All vhosts
  there share the `localhost` certificate, and the proxy does not check it
  (`backend_tls.rs`): it connects only to a fixed port on 127.0.0.1, as it does without TLS
  for the first port. Each request gets its own connection (sessions are resumed), since
  Apache spends a worker on every TLS connection that has not sent a request yet.
- **Headers.** `Host` is kept as the browser sent it. `X-Forwarded-For`, `-Proto`, `-Host`,
  `-Port` and `X-Real-IP` are set, replacing anything the browser sent (the proxy is the
  first hop). Hop-by-hop headers are removed, and cookies an HTTP/2 browser split into
  several fields are joined into one `Cookie` header for the HTTP/1.1 backend.
- **TLS.** An SNI resolver serves each site's certificate from the local CA
  (`tls/sites/<site>.crt`) and the `localhost` certificate for other names. ALPN offers
  HTTP/2 and HTTP/1.1; backends always get HTTP/1.1. WebSocket and other upgrades pass
  through.
- **Route types.** A host name goes to one of: a site with files (its server's internal
  ports), an **app site** (`proxy = 3000` in the site file instead of `root`, for a Node,
  Go or Python dev server), or a module **web page** (`[[web]]` in a manifest, such as
  Mailpit's inbox at `mailpit.test`). Any site may add **path rules** (`[[routes]]` with
  `path` and `port`): a request whose path is the rule's path or below it at a `/` boundary
  goes to that port, longest path first, path unchanged. Every target is a port on
  `127.0.0.1`; ports 80, 443 and the servers' internal ports are refused, so a rule cannot
  loop back into the proxy.
- **Names.** Sites and web pages share one namespace (`web::local_names`), which drives
  certificates and the hosts file. The user's sites win, then built-in sites (phpMyAdmin),
  then web pages of built-in modules, official plugins and other plugins, in that order; a
  page that loses keeps its port and reports why it has no name (`WebPage.problem`). Page
  certificates are stored under the key `_web-<domain>`, which no site name can take.
- **Lifecycle.** The proxy listens only while something needs it: a site server running
  behind it (its running spec has its internal port), a running service with a web page,
  or a site with a proxy port or path rules (their targets are the user's own programs,
  which come and go on their own), so 80/443 stay free otherwise. With the setting off,
  app sites, web page names and path rules are not served: `sites.list` says so on each
  affected site, and web pages get `problem` and leave the hosts file. Starting such a server binds 80 first: a taken port 80 fails the start
  with `-32005` (port in use); a taken 443 only turns HTTPS off with a warning, and the
  next start or site change tries 443 again. Starting a server whose layout differs from
  the other running server's (the setting was edited by hand) is refused with `-32005`,
  since both would want port 80. Turning a web server module off or stopping the last
  server frees 80/443; stopping the proxy also ends upgraded (WebSocket) connections.
  Routes and certificates are set as soon as a server starts and rebuilt after every site
  change, swapped in place. `settings.set` saves `front_proxy` and restarts running web
  servers; a server that does not come back is reported in `Settings.warnings`, not as an
  error, since the setting itself was saved.
- **Answers of its own.** Unknown names go to the first running server's welcome page. A
  site whose server (or a page whose service) is stopped gets a 503 page naming
  `jve start <name>`; a server that does not answer, a 502 naming `jve logs <name>`; an
  app site or path rule whose port has nothing listening, a 502 saying to start the app.
  Path rules still work while the site's own server is stopped.
- **Changes.** Routes are rebuilt after site changes, `sites.set_routes`, the start or stop
  of a site server or of a service with a web page, a module switch, and a plugin install,
  removal or settings change that changes its pages (a page's port or name may come from a
  setting); the last three also sync the hosts file.
- **API.** `proxy.status` (`ProxyStatus`: enabled, running, ports, routes with `kind`
  site/app/web and `paths`, warnings); `sites.add` takes `proxy` and `routes`;
  `sites.set_routes` replaces one site's rules (`sites.add` without `routes` keeps a
  replaced site's rules, so every client behaves the same); `modules.list` reports each module's
  `web` pages. CLI `jve proxy`, `jve site add <name> --proxy <port>`,
  `jve site route add|remove|list`; MCP `proxy_status` (read), `add_site` with `proxy`,
  `set_site_routes` (change); app Sites (app sites, path rules) and Modules (page links).

### On-demand services

Any service with a port can **run on demand** (`ondemand.rs`): it sleeps until something
needs it, and stops after `idle_minutes` (1-1440, default 15) without use. The setting is
`[on_demand.<service>] idle_minutes = 15` in `config.toml`; nothing else changes, so the
user can still start and stop it by hand (a stopped one sleeps again). It is off by default
for every service.

- **Which services, and what wakes them.** `ondemand::capable`, reported as
  `ServiceInfo.on_demand_capable`:
  - Site servers (`site::SERVERS`) wake on a request through the front proxy, which they
    therefore need. Their own ports are internal.
  - Every other service with a port wakes on a connection to it, which needs no proxy. If it
    also has a `[[web]]` page with a name, a request for the page wakes it too.
  - Not PHP pools (they follow their web server), services without a port, and services
    whose manifest says `on_demand = "never"`, for ones that work without connections.
  - The setting is kept but inactive (`OnDemandInfo.active = false`) while nothing can wake
    the service: module off, nothing installed to start, a port another program has (the
    service's `message` says so), or no front proxy for a site server.
- **Sleeping.** A stopped service whose setting is active reports status `sleeping`. The
  proxy keeps running for it, and its routes carry the ports it will listen on with
  `Demand::Asleep` (`ProxyRoute.sleeping`).
- **Held ports** (`held.rs`). While a service that wakes on connections sleeps, the daemon
  itself listens on its `ports` on 127.0.0.1 (not on `port_ranges`): on all of them or, when
  one is taken, on none. The first connection wakes the service. The daemon lets go of the
  ports at the last moment before the program starts (before a plugin's `before-start` hook
  when that may run programs or connect, since it may need the ports itself), takes the connections still in the
  queue along, and passes these waiting connections on (a plain two-way copy) once the
  service listens, for at most 60 s. From then on clients reach the service directly, so
  the daemon adds nothing to a query. Connections made in the short gap between letting go
  and the program listening are refused, as with any start. A failed start closes the
  waiting connections and is not tried again for 30 s; the log says why. A service that
  keeps crashing ends up `failed` and its ports are not held again until the user starts or
  stops it. An action with `requires_stopped` keeps its service from being woken while it
  runs. Held ports are lined up again
  (`ondemand::sync_ports`, under the change lock) after every start and stop, setting,
  module, plugin and version change, at daemon start, and by the idle watch: when a service
  ended by itself, and once a minute while a port is taken by another program. Status is `sleeping` only once they are held (a `services` event says so);
  until then it is `stopped`. Starting another service on a held port fails with `PORT_IN_USE` naming
  the sleeping one. `db.create` and `db.set_password` start a sleeping database first.
- **Waking.** A request for a sleeping service asks the daemon's `DaemonWaker` to start
  it, through the same path as `services.start` (pools, ports, routes), one start per
  service at a time; requests that arrive meanwhile join that start, also once the routes
  already say it is awake (they do before it listens). The request waits up to 10 s for the
  start to finish, then is forwarded as usual.
  If the start takes longer, the browser gets a 503 page that reloads itself every 2 s
  (`Retry-After: 2`). It gets the same page while the service refuses connections in the
  first 2 minutes after it woke, since `services.start` waits at most 15 s for a slow one. A failed start is reported on the page for 30 s before the next
  request tries again, so a broken service is not restarted on every request. Path rules
  never wake anything, since they go to other ports.
- **Idle stop.** For services with held ports the daemon is not in the path, so once a
  minute it reads the system's TCP connection table (`conns.rs`: `GetTcpTable` on Windows,
  `/proc/net/tcp` and `tcp6` on Linux). A loopback connection to one of the ports counts as
  use while open; a closed one the system still lists counts once, so short connections
  between two looks are seen too. On Linux, open connections to a Unix socket in the
  service's data folder count as well (they cannot wake it). If the table cannot be read, nothing is stopped. An app
  with a connection pool keeps its database awake. Requests for its page count as well.
  Platforms without a readable table (macOS for now) offer on demand for site servers only.
  For web requests, the proxy counts requests per awake on-demand service: open requests,
  responses still streaming and upgraded connections (WebSocket) keep it busy; the last
  one to end sets the idle clock. A service counts as used from the moment it woke (or was
  started by hand). The idle watch runs only while some on-demand service is awake, checks
  once a minute, and stops the ones idle for their `idle_minutes` through `services.stop`,
  checking again once it holds the change lock so a request or connection that came
  meanwhile keeps the service up; it ends itself when none is awake, so an idle daemon still does no periodic
  work. A start task that ended without a result does not block later wakes.
- **API.** `services.set_on_demand` (`OnDemandParams`: `service`, `enabled`,
  `idle_minutes`; returns `ServiceInfo` with `on_demand`); `services.list` shows
  `on_demand` and `on_demand_capable`; `proxy.status` marks sleeping routes. CLI
  `jve on-demand <service> [on|off] [--idle MINUTES]`; MCP `set_service_on_demand`
  (change); app Services page (switch and idle time per service); the tray offers
  "Start … (sleeping)".

## PHP settings

`[php.versions."8.4"]` in `config.toml` holds what the user changed for one minor version:
`memory_mb` (512), `upload_mb` (128), `max_seconds` (120) and `extensions`, a table of names
turned on or off. The common extensions a build ships are on by default (`php.rs`). The
daemon writes `services/php-8.4/php.ini` from it at every start, install, removal and change.

- **An extension** comes with PHP (its `ext` folder) or is a tool of its own in the registry,
  named `php-<minor>-<extension>` (`php-8.4-xdebug`), whose archive holds the library file at
  its root. So a new one needs a registry entry and no code. Turning it on installs it.
- **`php.set`** (`PhpSetParams`; returns `PhpInfo`) first runs `php-cgi -m` with the new
  extensions; one that PHP does not list is refused with its message and nothing is saved.
  Then it saves, writes the file and restarts the version's running workers. `php.list`
  shows every installed minor version.
- **Command line.** The shim points `php` to the same files (`PHPRC`, `PHP_INI_SCAN_DIR`),
  unless the user set these variables, so Composer and Artisan see the extensions the sites
  have. `extension_dir` is `${JAVAL_ENV_PHP_DIR}/ext`, which the shim and the pool set,
  because a project may pin another patch release than the pool runs.
- **Xdebug** is an extension with fixed settings: it debugs only requests that ask for it
  (`start_with_request = trigger`) and connects to `127.0.0.1:9003`.
- **Web servers** set no limits of their own: the body limits of Nginx (1 MB) and Apache (1 GB) are off, and both wait
  an hour for PHP, which also lets a page stop at a breakpoint.
- CLI `jve php [version] [--memory --upload --time --on --off]`; MCP `php_settings` (read)
  and `set_php_settings` (change); app: the settings button of a PHP version on Services.

## Service versions

A service runs the newest installed version unless the user chose one:
`[service_versions] nginx = "1.28"` in `config.toml` (a version or the start of one).
`services.set_version` (`ServiceVersionParams`: `service`, `version`; returns `ServiceInfo`
with `chosen_version`) refuses what is not installed, and restarts a running service only
when its version changes. A chosen version that was removed is an error on start, never
silently replaced. CLI `jve use <service> [version|latest]`; MCP `set_service_version`
(change); app Services page.

Database files only move forward (`service_version.rs`). PostgreSQL needs the major in
`PG_VERSION`. MariaDB notes the newest version that came up on its data in
`data/.javal-env-version` (`ServiceInfo.data_version`): it stays on that release (the first
two numbers) until the choice names another, so installing a newer one or removing the old
one never upgrades data by itself, and an older release is refused. The first start on a
newer release runs `mariadb-upgrade --upgrade-system-tables`; the note's second line is the
version those tables are for, so a failed update is tried again on the next start. Database plugins are not
covered: their code can put links into the folder that the daemon must not follow.

## HTTPS (local CA)

Every site is served on `127.0.0.1:80` and `127.0.0.1:443`, and a default HTTPS server
(`<data>/tls/default.crt`, for `localhost`) answers names without a site. Port 443 is
optional: if another program holds it when Nginx starts, or the certificates cannot be
written, Nginx starts HTTP-only and the start result says why. A reload keeps whatever
the running Nginx listens on, and `services.list` shows the ports really in use.

- **CA:** created on the first Nginx start (or `tls.trust`) in `<data>/tls/`: `ca.crt`,
  `ca.key` (owner-only on Unix; `%LOCALAPPDATA%` is already private on Windows) and
  `ca.json`. ECDSA P-256, valid 10 years, path length 0, and a critical
  **name constraint** that permits only DNS names under `test` and `localhost`. A leaked
  CA key therefore cannot impersonate real websites. Each install gets its own CA with a
  random name suffix; there is no shared key.
- **Site certificates:** `<data>/tls/sites/<site>.crt` (leaf plus CA) and `.key`, for the
  site's domain, valid 397 days (browser maximum is 398). Written on every Nginx config
  render and reissued when missing, within 30 days of expiry, after a domain change or
  when the CA changed. A `.json` record next to each file holds domain, CA fingerprint and
  expiry, so no X.509 parsing is needed. Certificates of removed sites are deleted. The CA
  is recreated when it is within 30 days of expiry; that render returns a warning to run
  `jve tls trust` again, and the old serial is kept so `tls.untrust` still removes it. Damaged
  or partial CA files are never replaced silently, since the user may trust that CA: HTTPS
  stays off with an error naming the folder. Records are removed before and written after
  the key and certificate, so an interrupted write is reissued, not trusted.
- **Trust is explicit:** `tls.trust` adds `ca.crt` to the **current user's** Root store
  with `%SystemRoot%\System32\certutil.exe -user -addstore -f Root`. Windows shows its own
  confirmation dialog; no admin rights are needed. `tls.untrust` removes it by serial
  number; `tls.status` checks it with `certutil -user -store Root <serial>` (run without a
  console window). After `tls.trust` the daemon re-renders and reloads a running Nginx, so
  a CA created or renewed by it is served at once. Chrome and
  Edge use the Windows store. Firefox reads it when `security.enterprise_roots.enabled` is
  true. On macOS and Linux trust is manual for now: `tls.trust` returns the file path.

## Hosts helper (`.test` names)

Only administrators may write the hosts file, so a small Windows service does it:
`javal-env-helper` (crate `javal-env-helper`, service `JavalEnvHelper`, LocalSystem).

- **Install:** `helper.install` starts `javal-env-helper install --report <file>` with
  `ShellExecuteEx("runas")` (no shell, no command string), so Windows shows the UAC prompt
  once; only `ERROR_CANCELLED` counts as "cancelled", and the installer writes its error
  to the report file because its console is hidden; that file is written only if it is a
  plain file reached without links or junctions. It copies the binary it runs from (opened
  so it cannot be renamed, and checked against the mapped image, since the user could
  swap the file at that path after approving the prompt) to
  `%ProgramFiles%\Javal\Env\helper\` (admin-only, so no user process can swap the program
  that runs as SYSTEM), registers an auto-start service, starts it and waits until it
  reports Running, which the service does only after opening its pipe. Installing again
  upgrades in place: the new copy is staged first and the running (locked) exe is renamed
  aside, so a failed copy never leaves the machine without a service.
  `helper.uninstall` stops and deletes it, removes every Javal Env hosts block, the exe
  and the folder (and `Javal\Env`, `Javal` when empty).
- **Protocol:** JSON-RPC on `\\.\pipe\javal-env-helper`, SDDL
  `O:SYD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12018b;;;IU)`. Interactive users may read and
  write data but not create pipe instances (`0x12018b`; `FILE_CREATE_PIPE_INSTANCE` is the
  `FILE_APPEND_DATA` bit), so clients open it with `GENERIC_READ | FILE_WRITE_DATA` only
  (`ipc::connect_restricted`, which also limits the server to identification-level
  impersonation). The daemon refuses a pipe not owned by SYSTEM: a user process that grabbed
  the name while the service was down cannot pose as the helper. Remote clients are
  rejected. A broken pipe instance is replaced, so a client that connects and vanishes
  cannot wedge the accept loop. Methods: `helper.ping`, `helper.get_hosts`,
  `helper.set_hosts {names}`.
- **Scope:** the helper only ever writes `127.0.0.1 <name>` lines (no `::1`: the servers
  listen on 127.0.0.1 only, and IPv6-first clients would be refused), for
  lowercase names under `.test` or `.localhost` (checked by `javal_env_core::hosts`), at
  most 1000 per user. It cannot point any name at another address or touch other lines.
- **Per user:** each caller gets its own block, `# BEGIN javal-env <SID>` ...
  `# END javal-env <SID>`. The SID comes from the pipe, never from the request, so one
  user cannot change another's names. It is read from the pipe's client token
  (`ImpersonateNamedPipeClient` at identification level, reverted at once), not from a
  process id that could be reused.
- **Writes:** only when something changed: the previous file is copied to
  `hosts.javal-env.bak`, the new text is written to a temporary file in `etc` and renamed
  over `hosts`, so a crash never leaves it half written. A BEGIN marker without its END
  covers only its own line, so a damaged block never swallows the rest of the file. A
  hosts file that is not UTF-8 is left alone with an error. A read-only hosts file is
  updated and stays read-only; a file briefly locked by another program is retried.
- **Paths** come from Windows (`SHGetKnownFolderPath`, `GetSystemDirectoryW`), never from
  `%ProgramFiles%` or `%SystemRoot%`, which the elevated installer inherits from the user.
- **Daemon side:** syncs all site domains on start and after `sites.add` / `sites.remove`
  (no polling), with a 5 s timeout, under the daemon's change lock so an older list never
  lands after a newer one. If any site file fails to load, the hosts file is left as it
  is (a partial list would drop names). A helper that answers with an error still counts
  as running. A declined admin prompt is reported as cancelled. If the helper is missing, adding a `.test` site
  returns a warning; `.localhost` names need no helper in most browsers.
- **Tested on real Windows:** CI job `release` (`scripts/windows-e2e.ps1`) installs the
  service through `jve helper install`, checks resolution, re-installs while running, runs a
  second daemon as a standard non-admin user, sends forbidden requests and a
  connect-and-close storm, then uninstalls and compares the hosts file.
- macOS and Linux: no helper yet; `hosts.*` explain how to add the lines by hand.

## Desktop app

`crates/app` (Tauri v2) hosts the Svelte 5 page in `app/` (Vite, Tailwind v4,
TypeScript). The app is one more daemon client: it holds no state of its own.

- **Start-up:** the Rust side connects with `launch::connect_or_start` (shared with
  the CLI in `javal-env-core`), so opening the app starts `javal-envd` next to its own
  executable when it is not running.
- **Window <-> Rust contract** (all in `crates/app/src/lib.rs`):

  | Kind | Name | What |
  | --- | --- | --- |
  | command | `rpc {method, params}` | Forwards one JSON-RPC call. Only an allowlist passes (`bridge::check_method`): `daemon.*` only status and ping, `helper.*` only install/uninstall, no `events.*`. Calls use a small connection pool, so a long install does not block others. Only read-only methods are retried after a dropped connection; a change is never sent twice. |
  | command | `follow_log {service, lines}` -> id / `unfollow_log {service, id}` | One subscription task per followed log; a late unfollow of an old id leaves a newer follow running. |
  | command | `connection_state` | Current connection, for a page that loaded after the first event. |
  | command | `start_daemon` | Starts the daemon again after it was stopped. |
  | command | `restart_daemon` | Stops a daemon of another version, starts this app's, and starts the services that ran. |
  | command | `take_notice` | A message from before the page was loaded (see Tray). |
  | command | `open_url {url}` | Opens a local site (`.test`, `.localhost`, loopback) in the default browser; links with `target=_blank` go through it. |
  | event | `daemon://event` | Every pushed `services` and `metrics` event, as the daemon sent it. |
  | event | `daemon://log` / `daemon://log-error` | Log lines of followed services; the reason when the daemon refuses a log (the task then stops instead of retrying). |
  | event | `daemon://connection` | `{connected, error?, other_version?}` on every change; `other_version` when the daemon is not the version of the app (left running over an update), which the page offers to restart. |

- **Reconnect:** a background task keeps one subscription to `services` (and, while the
  window is shown, a second one to `metrics` where the platform has readings). When the pipe closes it reports disconnected and
  reconnects with backoff (0.5 s doubling, 10 s cap). The daemon is started only when
  the app opens or the user presses "Start service": a daemon stopped on purpose
  stays stopped. Metrics sampling in the daemon runs only while a window exists.
- **Build:** the `custom-protocol` feature (default) embeds `app/dist` in the binary,
  so `pnpm --dir app build` must run before `cargo build`. `pnpm tauri dev` turns
  default features off and loads the Vite dev server instead.
- **Security:** strict CSP (`default-src 'self'`, no remote code), frozen prototype,
  capabilities limited to events, app info and the folder picker. The page never sees
  the pipe; it can only call the allowlisted methods.
- **Without Tauri** (`pnpm dev` in a browser), `app/src/lib/mock.ts` stands in for the
  daemon so pages can be designed and screenshotted without services.
- **Shell:** a sidebar with the pages and every service of an enabled module (state and
  memory, live), and a top bar with search (Ctrl+K), stop or start all, and new site. The
  address says what is open (`#/services/nginx`, `#/sites/new`), so any button or command
  can lead anywhere. "Start all" and "Stop all" are plain `services.start` / `services.stop`
  calls in order: databases start before the web servers and stop after them; PHP pools go
  with their web server.
- **Pages:** overview (what runs, memory and CPU per service for up to an hour from
  `metrics.history` plus live samples, a switch per service, sites, ports in use, and what
  needs attention with a button that fixes it), services (on demand, restart, live log with search),
  sites (a list and the open site: PHP version, web server, folder, address and path rules
  change in place; add with folder picker; remove), modules (the
  first-party marketplace: on/off per module, install a registry version, remove an
  installed one), plugins (browse, install, settings, sources), databases (shown only while
  MariaDB or PostgreSQL is on: connection details, change a password, create a database with
  its own user, export and import), settings (HTTPS trust, hosts helper, front proxy, exit, theme, daemon info).
  All of it uses existing RPC methods.
- **Page code:** what the pages say and do is decided in plain functions under
  `app/src/lib` (`services.ts` looks and wording, `usage.ts` chart, `problems.ts`,
  `commands.ts` search, `route.ts`), with unit tests; components only draw the result.
- **Look:** tokens in `app/src/app.css` as `light-dark(light, dark)` pairs. Colour carries
  meaning: green runs, blue sleeps, amber needs attention. Each built-in service has one
  colour everywhere, checked for colour blindness in the order the chart stacks them;
  plugin services share a neutral grey. Geist and Geist Mono (OFL 1.1) are bundled, so
  the page loads nothing from the network.
- **Tray:** open the window, start or stop each service of an enabled module, quit.
  The menu is rebuilt from the same `services` events the window gets (and from
  `services.list` after a reconnect or `lagged`), so it costs nothing while nothing
  changes. Events that arrive while a `services.list` reload is in flight are queued
  and applied on top of it, and replies to older loads are dropped, so the menu never
  shows a status older than the last event. On Windows and macOS the app
  goes on in the tray when the window is closed; on Linux it quits, because some desktops show no tray. Quitting
  asks the daemon to shut down (`daemon.shutdown`, sent by the app itself; the page may
  not call it), which stops its services as the "On exit" setting says. A second launch shows the running instance's
  window (single instance). A failed tray action brings the window up with the reason
  (`app://notice` `{kind, text}`).
- **Closed window:** it is hidden, and destroyed five minutes later, because its web view
  uses far more memory than the rest of the app. Opening then makes a new one in the same
  size. A call of the page that is still under way delays it, so the page can report the
  result. Unsaved site rules are kept in the page's local storage.
- **Idle cost:** CPU and memory samples come over their own connection only while the
  window is shown; closing it ends the subscription, so the daemon stops
  sampling.
- **Theme:** dark (default), light or system, kept in the page's local storage (a window
  preference, not daemon state) and applied as `data-theme` on `<html>`, which picks the
  `color-scheme`.

## Installer

An NSIS installer made by `tauri bundle` from the release build, for the current user, in
`%LOCALAPPDATA%\Javal Env`. `crates/app/installer/` holds its settings (which programs go
in) and hooks. The hooks only call `javal-env.exe`, where the logic has tests:

- **Install:** closes the app (after asking) and the daemon, whose services stop with it.
  Programs that are in use, such as an editor's `jve mcp`, are renamed to `*.old`, so they
  run on and the next install deletes them. Then `jve.exe` becomes a hard link to
  `javal-env.exe`, and `jve path add` runs. That puts the shims folder and the program
  folder in front of the user's own `PATH`; the machine's `PATH` still comes before both,
  which `jve doctor` reports when it matters.
- **Update by hand:** an installer of a newer version updates after one click. The
  template's question whether to uninstall first, with "yes" as its suggestion, is
  passed; it still comes for the same and for an older version.
- **Start with Windows** is off. `settings.set {start_with_windows}` writes or deletes the
  entry in the user's `Run` key, which is the setting itself, and respects what the user
  switched off in Task Manager. The entry starts the app with `--tray`: no window.
- **Uninstall** runs `jve cleanup`: stops every service, removes the hosts helper (asks for
  administrator rights; it stays while another user of the computer has names in the hosts
  file: RPC `hosts.leave`) and the folders from `PATH`. When a part fails, the user can try
  again, and no data is deleted. An installer that uninstalls the other version first can
  leave all of this alone; the user is asked. With "Delete the application data"
  ticked, and confirmed, `jve cleanup --data` also removes the local CA from the trust store
  and deletes data and settings, without following links into the user's projects.
- `scripts/windows-installer.ps1` installs, updates over a running app and MCP server (silently, by
  clicking and from inside the app), and
  uninstalls with and without the data on every pull request; the installer is kept as an artifact of the
  run. A new version in `Cargo.toml` on `main` also makes a
  draft release with it; publishing that makes the tag.

## MCP server

`jve mcp` serves the [Model Context Protocol](https://modelcontextprotocol.io) on stdin and
stdout, so an AI agent (Claude Desktop, Claude Code, Cursor, VS Code) starts it as a child
process. It is one more client of the local API: every tool is a daemon RPC call, and the
daemon starts on its own when a tool needs it. Built on the official Rust SDK (`rmcp`).

- **Transport:** stdio only. No network listener, so no port, token or origin check to get
  wrong; only programs the user runs can reach it.
- **Allow levels** (`--allow` or `JAVAL_ENV_MCP_ALLOW`), each including the one before.
  Tools above the level are not listed and cannot be called.

  | Level | Tools |
  | --- | --- |
  | `read` | `status`, `list_services`, `service_logs`, `metrics`, `list_sites`, `list_modules`, `list_versions`, `database_info`, `list_databases`, `https_status`, `hosts_status` |
  | `change` (default) | `start_service`, `stop_service`, `restart_service`, `add_site`, `remove_site`, `enable_module`, `disable_module`, `install_version`, `create_database` |
  | `full` | `set_database_password`, `export_database`, `import_database`, `remove_version`, `trust_https`, `untrust_https`, `install_hosts_helper`, `uninstall_hosts_helper` |

  `full` holds what deletes data, changes the superuser password, changes what Windows
  trusts or needs admin rights. Tools carry MCP hints (`readOnlyHint`, `destructiveHint`,
  `idempotentHint`) so agents can ask before risky calls.
- **Redaction:** before each call the server reads the MariaDB and PostgreSQL superuser
  passwords (`db.credentials`) and masks them as `[redacted]` wherever they stand as a
  whole token in a result: logs, error messages, URLs (so a password `postgres` does not
  hide the service `postgresql`; name fields such as `service` and `user` are never
  masked). It also masks `password=`/`token:` pairs, `--password x` and URL passwords.
  Below `full`, every plugin `secret` setting value is masked the same way (a service
  log that prints its arguments, for example).
  Errors are also masked with passwords from the arguments and, after a failed change,
  with the superuser passwords read again. `database_info` shows the superuser password
  only at `full`. A password the agent chose or asked for (`create_database` user,
  `set_database_password`) is returned to it, in URLs too (percent-encoded).
- **Existing accounts:** below `full`, `create_database` refuses a user that already
  exists (`db.create` with `require_new_user`), since its password would change.
- **Audit log:** JSON lines in `<data>/logs/mcp-audit.log` (time, tool, level, redacted
  arguments, `status`, redacted error, duration), rotated to `.1` at 5 MB under an OS file
  lock, since each agent app starts its own server. A tool that changes something gets a
  `started` line before it runs and does not run if that line cannot be written; reads
  get one line after. The server refuses to start if the log cannot be written. A call
  runs in its own task, so one the client cancels still gets its closing line. If the
  log cannot be rotated (Windows, a viewer holds it), the server keeps appending.
- **Metrics:** the `metrics` tool subscribes to the daemon's metrics for two to four
  seconds and returns the second sample (the first has no CPU rate yet; an error if none
  comes within 7 s), so the sampler still runs only while someone asks.

FlyEnv, by comparison, runs MCP over Streamable HTTP on 127.0.0.1 with a bearer token and
origin check (and an audit log).

## Phase plan

| Phase | Scope | Release |
| --- | --- | --- |
| 0 | Workspace, CI, daemon, IPC, CLI, shims | |
| 1 | Signed registry, install pipeline, module manifests, on/off per module | |
| 2 | Sites: vhosts, PHP FastCGI pools, MariaDB, local CA + HTTPS, hosts via helper, more servers | |
| 3 | Desktop app: dashboard with per-service CPU/RAM, tray, logs, marketplace page | |
| 4 | MCP server with risk levels, redaction and audit log | v0.1 |
| 5 | Third-party manifest plugins (5a format + local install, 5b signed sources, 5c app + MCP, 5d launchers, list settings, actions and first official plugins) | v0.2 |
| 6 | WASM plugins, front proxy, on-demand services | v0.3 |

## Key decisions

- **Naming:** every identifier is scoped to `javal-env` (Javal is a parent brand).
- **Config:** TOML files are the source of truth; any database is rebuildable state.
- **File formats:** `config.toml`, site files and `javal-env.toml` may start with
  `version = 1`, the same as leaving it out. A format that this release cannot read gets
  the next number, so older releases refuse the file and say why.
- **`jve doctor` has no method of its own:** it reads what every client can read
  (services, sites, front proxy, hosts, HTTPS, the daemon's version) and adds what only a terminal can
  tell: whether the commands come first on `PATH`. The app shows the same on its overview.
- **Exit stops everything by default:** quitting stops all services. Databases survive a
  daemon crash, and a clean exit too with `keep_databases_running`; the next daemon takes
  them over by PID and process start time.
- **PHP on Windows:** no PHP-FPM exists, so the daemon runs `php-cgi.exe` worker pools,
  one FastCGI port per version (`90<major><minor>`, e.g. 9083), 4 workers by default.
- **Ports:** the daemon's front proxy owns 80/443 and forwards to Nginx (18080/18443) and
  Apache (18081/18444) by host name; each site picks its server. With `front_proxy` off,
  Nginx uses 80/443 and Apache 8080/8443.
- **Local domains:** `.test` only.
- **MCP over stdio:** no listener; three allow levels (default `change`), redaction of
  database passwords, audit log.
- **MSRV 1.95:** required by Wasmtime 48, the long-term support line with security fixes
  until August 2028. The older line that builds with 1.89 (36) ends a year earlier.
