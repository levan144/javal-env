# Writing Javal Env plugins

A plugin adds a service or tool to Javal Env without code: a `plugin.toml` manifest plus
optional config templates. Javal Env downloads the program, writes its config, starts and
stops it, shows its settings and actions in the app, and offers them to the CLI and MCP.

The official plugins in [`plugins/`](../plugins) are working examples:

| Plugin | Shows |
| --- | --- |
| [`mailpit`](../plugins/mailpit/plugin.toml) | One service, ports from settings, everything in arguments |
| [`garnet`](../plugins/garnet/plugin.toml) | A config file rendered from a template, `bool`/`choice`/`secret` settings |
| [`elasticsearch`](../plugins/elasticsearch/plugin.toml) | A `.bat` launcher, environment variables, actions with inputs and a confirmation |
| [`node`](../plugins/node/plugin.toml) | Commands without a service, two of them scripts (`npm`, `npx`) |
| [`composer`](../plugins/composer/plugin.toml) | A single file that another module's program runs |

## Quick start

```sh
jve plugin new dev.example.mything # a folder `mything` to start from
cd mything                         # edit plugin.toml (below)
jve plugin lint                    # check it, as the registry would
jve plugin install --dev .         # install it unsigned, for testing
jve plugin settings dev.example.mything
jve start mything
```

`jve plugin new dev.example.mything --code` starts a plugin with [code of its own](#code): the
plugin in `plugin/`, a Rust project in `code/` that uses every hook, and a README with the
build commands.

Change the folder and run `jve plugin install --dev .` again to update it.

## Folder layout

```
my-plugin/
  plugin.toml        required
  README.md          shown to users; say what it does and what it listens on
  LICENSE            optional
  icon.svg           optional
  templates/         optional config templates (text, UTF-8)
  plugin.wasm        optional code of your own (see Code)
```

Nothing else is allowed in a package, and no symbolic links. Programs are never inside the
plugin: they come from the registry (see [Programs](#programs)).

## `plugin.toml`

```toml
api = 1                          # plugin format; this build reads 1
id = "dev.example.mything"       # reverse domain; ge.javal.env.* is reserved
name = "My Thing"
version = "0.1.0"                # the plugin's own version, semver
tool = "mything"                 # registry tool whose versions it runs
category = "cache"               # language, web-server, database, web-app, tool,
                                 # cache, mail, storage, search, queue, other
author = "You"
license = "MIT"
homepage = "https://example.com"
binaries = ["mything"]           # commands added to the PATH shims (may be empty)
platforms = []                   # empty = all; or ["windows", "linux-x86_64"]

[description]
en = "One sentence on what it does."
```

Text shown to people (`description`, `label`, `confirm`, ...) is a string, or a table of
translations keyed by language (`en`, `ka`, ...).

### Commands

Each name in `binaries` becomes a command that runs the version the current folder asks for
(`javal-env.toml`, or a file such as `.nvmrc`). `jve which <command>` says which one.

A command that is a script needs the program that runs it:

```toml
binaries = ["node", "npm"]

[scripts.npm]
run = "node"                             # a command of this plugin or another module
files = ["node_modules/npm/bin/npm-cli.js"] # in the version folder; the first that exists
```

The script becomes the first argument of `run`, followed by the user's own arguments, with
no shell in between. A command of the same plugin runs in the same version; one of another
module (`composer` with `php`) in the version the current folder asks for.

### Settings

Each `[settings.<key>]` becomes a field in the app, a `jve plugin set` key and an MCP
argument. Values are checked by the daemon before anything is written.

| `type` | Value | Extra keys |
| --- | --- | --- |
| `port` | 1024-65535 | |
| `int` | integer | `min`, `max` |
| `bool` | `true`/`false` | |
| `string` | text | `required` |
| `choice` | one of `choices` | `choices` (required) |
| `secret` | text, masked in MCP below full access and in logs | `required` |
| `list` | rows of `fields` (each a setting definition) | `fields`, `unique`, `max_items` (≤ 100) |

All take `label`, `description` and a `default`.

### Services

```toml
[[services]]
name = "mything"
binary = "mything"               # from the installed version folder or its bin/
launcher = "exe"                 # or "script": mything.cmd/.bat (Windows), .sh elsewhere
args = ["--port", "{settings.port}", "--data", "{state}/data"]
ports = ["{settings.port}", 8080]    # waited on at start; must be free
port_ranges = [[50000, 50010]]       # e.g. FTP passive ports (not waited on)
stop_args = ["shutdown"]             # optional clean stop; else the tree is ended
stop_timeout_secs = 30
outlive = false                      # true only for databases kept across exits
on_demand = "allowed"                # "never": may not sleep until someone connects

[services.env]
MYTHING_OPTS = "-Xmx{settings.heap_mb}m"

[[services.files]]
template = "templates/mything.conf"
dest = "{state}/mything.conf"        # rendered before every start

[[services.init]]                    # one-time setup, skipped once `creates` exists
binary = "mything"
args = ["init", "{state}/data"]
creates = "{state}/data"
```

Placeholders in arguments, environment values and destinations:

| Placeholder | Meaning |
| --- | --- |
| `{version}` | the version folder being run |
| `{state}` | the service's own data folder; rendered files and setup outputs must be here |
| `{logs}` | the Javal Env logs folder |
| `{settings.<key>}` | a setting's current value |

### Web pages

A service that serves a page in the browser (an inbox, a dashboard) can give it a `.test`
name. The daemon's front proxy then serves it at `https://<domain>/`, with a certificate
from the local CA, while the service runs; the app and `jve modules` link to it.

```toml
[[web]]
port = "{settings.http_port}"   # one of the service's ports
service = "mything"             # optional; the first service when left out
domain = "mything.test"         # optional; `<tool>.test` when left out
label = "Dashboard"             # optional
```

At most 4 pages per plugin; the domain must end in `.test` or `.localhost`. Names are
shared with sites: a user's site with the same name wins, then built-in modules, official
plugins and other plugins. A page that loses its name still works on its port. Users see
the names on the review screen before install (`permissions.web`), and a registry entry
must list them too.

### On demand

Users can let any service with a port **run on demand** (`jve on-demand <service> on`): it
sleeps until the first connection to one of its `ports`, or request for its page, and stops
after its idle time without connections. The manifest needs nothing for that, but the
service should:

- listen on its ports soon after it starts. The first connection waits up to 60 seconds;
  a browser asking for the page gets one that reloads itself after 10;
- not do its work without connections. A queue runner or scheduler would sleep through it:
  set `on_demand = "never"`, and users cannot turn it on.

`port_ranges` are not held while it sleeps, so they wake nothing.

### Templates

Templates are plain text with:

- `{settings.key}`: the value as is.
- `{settings.key|json}`: the value as a JSON literal (quoted and escaped). Use it in JSON,
  YAML or any format where a password could break quoting.
- `{#each settings.list}...{/each}` with `{item.field}` / `{item.field|json}` inside: one
  copy per row, for things like FTP users.
- `{state}`, `{version}` and `{logs}`: the same paths as in arguments, filled after the
  settings.

Any other text in braces is left alone, so `{` in your config format is fine.

### Code

When templates are not enough (hashing passwords, one file per user, settings that must fit
together, data to migrate before a start), a plugin can bring its own code: a WebAssembly component named `plugin.wasm`
beside `plugin.toml`, and the hooks it implements:

```toml
[code]
hooks = ["render-files", "validate-settings"]
```

| Hook | Called | Returns |
| --- | --- | --- |
| `render-files` | before a service starts, and to try out changed settings | config files for that service, or an error |
| `validate-settings` | before changed settings are saved | nothing, or the reason they are refused |
| `before-start` | before each start, after config files and setup steps; not when a crashed service is started again | nothing, or an error that stops the start |
| `after-stop` | when the service was stopped or crashed too often, with the settings it ran with | nothing; an error is only logged |
| `health` | while the service starts, once its ports answer, until it is content or 15 seconds are over | nothing when ready, or what it is waiting for |
| `run-action` | when the user runs an [action](#actions) with `code = true` | text to show, or an error |

The interface is [`plugin.wit`](../crates/wasm/wit/plugin.wit) (`javal-env:plugin@1.0.0`).
`jve plugin new <id> --code` writes a Rust project with all hooks to start from; its source is
[here](../crates/cli/templates/plugin-code/code/src/lib.rs). By hand, with the `wit-bindgen` crate, `crate-type = ["cdylib"]` and a copy of that file in
`wit/`:

```rust
wit_bindgen::generate!({ path: "wit", world: "renders-files" });

use exports::javal_env::plugin::render::{File, Guest, Setting};

struct Plugin;
export!(Plugin);

impl Guest for Plugin {
    fn render_files(service: String, settings: Vec<Setting>) -> Result<Vec<File>, String> {
        Ok(vec![File {
            path: "{state}/conf/users.conf".to_owned(),
            content: format!("# {} settings for {service}\n", settings.len()),
        }])
    }
}
```

```sh
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/my_plugin.wasm ../plugin.wasm
```

There is a world per hook (`renders-files`, `validates-settings`, `prepares-start`,
`cleans-up`, `checks-health`, `runs-actions`); `plugin` has all of them. For a few hooks, write
your own world that `include`s theirs.

The last four hooks can do things, the first two cannot:

- `/state` is the service's folder (`{state}`), to read and write; `/plugin` is the plugin's
  own folder, read-only. Plain `std::fs` works. An action of a plugin without services gets a
  folder of its own as `/state`.
- `connect = true` in `[code]` allows TCP connections to the plugin's own `ports` on
  127.0.0.1, with plain `std::net::TcpStream`.
- `programs = ["mything-cli"]` in `[code]` allows `programs.run` to run these programs of the
  tool. There is no shell; they run in `/state` with the service's `env`, and `{state}`,
  `{logs}` and `{version}` in arguments become real paths. The rules for action arguments
  apply. A program still running when the hook's time is up is ended.
- While `before-start` of a sleeping service works, clients that connect wait for it. With
  `connect` or `programs` they are refused until the service listens, because the ports are
  then free for the hook to use.

```toml
[code]
hooks = ["before-start", "health"]
programs = ["mything-cli"]
connect = true
```

Good to know:

- Files go to `{state}/...` paths of letters, digits, `.`, `_` and `-`, and not where a template or a
  setup step writes. `{state}`, `{logs}` and `{version}` in the text are filled in afterwards, as in templates. A file you returned
  last time and not this time is deleted.
- Each call starts fresh, with 64 MiB of memory. `render-files`, `validate-settings` and one
  `health` question have 5 seconds, `after-stop` 10, `before-start` 60 and actions their
  `timeout_secs`. Besides the above it sees its settings, the clock and random numbers.
- Javal Env does not follow links out of `/state` when it writes config files.
- An error you return is shown to the user as is. `logging.log` lines go to the service's
  log. Secret settings are blanked in both, but do not rely on it: a hash or a part of a
  secret is not recognised. What `run-action` returns is shown as it is, secrets included.
- At most 200 files with 4 MiB of text in all; `plugin.wasm` may be 8 MiB.

### Actions

Actions are buttons (and `jve action`, and the `run_module_action` MCP tool) that run one
of the tool's programs on demand. With `code = true` instead of `binary`, `args` and
`launcher`, the plugin's own code does the work (hook `run-action`); it needs an installed
version of the tool only if `[code]` lists `programs`.

```toml
[[actions]]
id = "flush"
label = "Flush all keys"
binary = "mything-cli"
args = ["-p", "{settings.port}", "flush", "{input.db}"]
confirm = "Delete every key?"        # the user must confirm; MCP needs full access
requires_running = true              # or requires_stopped, for actions that change
                                     # files the running program holds open
timeout_secs = 60                    # at most 600

[actions.inputs.db]
type = "int"                         # same kinds as settings, except list
default = 0
```

`{input.<key>}` is filled once per run and never expanded again; there is no shell. Output
(last 64 KiB) and the exit code are shown to the user.

## Rules the lint enforces

- Listen on `127.0.0.1` only. Arguments, environment values, rendered templates and action
  inputs that would bind every interface (`0.0.0.0`, `[::]`, `*:`) are refused.
- Rendered files (`dest`) and setup outputs (`creates`) must be inside `{state}`. Point the
  program's data at `{state}` and its logs at `{logs}`.
- Ports below 1024 are refused; only numbers and `{settings.*}` port values are allowed.
- Script launchers: arguments and input values may not contain `% ! " ^ & | < > ( )`.
- Environment names that change how programs load (`PATH`, `LD_PRELOAD`, ...) are refused.
- `ge.javal.env.*` ids are only accepted from the official registry.
- `[code]` and `plugin.wasm` come together, with at least one hook. Installing also compiles
  the code and checks that it exports the hooks and asks for nothing the sandbox lacks.
- At most 32 actions; templates and settings must refer to settings that exist.

Before install, users see what the plugin will do: ports, added commands, setup steps,
actions, web page names, hooks run by its own code with the programs and connections it may use,
and whether it keeps running after exit. A registry entry must declare the same.

## Programs

A plugin names a `tool`; its versions come from the registry that offers the plugin, in the
index's `tools` section (Ed25519-signed, SHA-256 per archive). A third-party source may only
supply tools for its own plugins. Archives are zips of the program's folder; `binary` is
looked up in the folder and its `bin/`. For a program that is a single file, such as
`composer.phar`, give its artifact `"format": "file"`: the file is kept as it is, under the name
its URL ends with.

## Publishing

1. `jve plugin lint` and test with `jve plugin install --dev .`.
2. `jve plugin pack . --url plugins/<id>/<file>.zip` writes the zip and prints its index
   entry.
3. Once: `jve registry keygen --out <secret key file>` creates your signing key and prints
   the public key users will trust. Keep the file private.
4. Add the entry (and any tool versions) to your registry's `index.json`, raise `serial`,
   then `jve registry sign index.json --key <secret key file>`.
5. Host `index.json`, `index.json.sig` and the zips over HTTPS. Users add the source with
   `jve plugin source add <url> --key <public key>`.

Official plugins live in this repository under `plugins/` and are checked by
`cargo test -p javal-env-core --test official_plugins`.
