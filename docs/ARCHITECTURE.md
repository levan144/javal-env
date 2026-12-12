# Architecture

Javal Env is one background daemon with thin clients. The daemon owns all state and
child processes; the desktop app, the CLI and the MCP server only send it requests.

```
 Desktop app (Tauri + Svelte)   CLI (javal-env / jve)   MCP server  <-  AI agents
              \                        |                    /
               +------ JSON-RPC 2.0 over local IPC --------+
                                       |
                              javal-envd (daemon)
          supervisor | versions | sites | plugin host | (front proxy, v0.3)
              |                         |                       |
     services (Nginx, Apache,    javal-env-helper         signed registry
     PHP-CGI pools, MySQL,       (admin-only ops)         (env.javal.ge)
     MariaDB, PostgreSQL)
```

## Crates

| Crate | Role | Status |
| --- | --- | --- |
| `javal-env-core` | Paths, project files, version matching, JSON-RPC types, IPC transport (`ipc` feature) | Phase 0 |
| `javal-env-daemon` | `javal-envd`: IPC server and request dispatch; later the supervisor | Phase 0 |
| `javal-env-cli` | `javal-env` and `jve` binaries | Phase 0 |
| `javal-env-shim` | Per-tool launcher that picks the project's version | Phase 0 |

More crates (supervisor, registry, sites, plugin host, MCP, helper) start as modules and
are split out once their boundaries are stable.

## Local API

- Transport: named pipe on Windows (`\\.\pipe\javal-env-<user>-<hash>`), Unix socket
  (`<runtime>/daemon.sock`) elsewhere.
- Access: the pipe DACL allows only the current user and SYSTEM and rejects remote
  clients; the first instance is created exclusively, which blocks pipe squatting. The
  Unix socket is `0600` in a `0700` folder.
- Framing: one JSON-RPC 2.0 message per line, at most 1 MiB.
- Methods so far: `daemon.ping`, `daemon.status`, `daemon.shutdown`.

## Phase plan

| Phase | Scope | Release |
| --- | --- | --- |
| 0 | Workspace, CI, daemon, IPC, CLI, shims | |
| 1 | Signed registry, install pipeline, module manifests, on/off per module | |
| 2 | Sites: vhosts, local CA + HTTPS, hosts via helper, PHP FastCGI pools, databases | |
| 3 | Desktop app: dashboard with per-service CPU/RAM, tray, logs, marketplace page | |
| 4 | MCP server with risk levels, redaction and audit log | v0.1 |
| 5 | Third-party manifest plugins | v0.2 |
| 6 | WASM plugins, front proxy, on-demand services | v0.3 |

## Key decisions

- **Naming:** every identifier is scoped to `javal-env` (Javal is a parent brand).
- **Config:** TOML files are the source of truth; any database is rebuildable state.
- **Databases survive daemon restarts:** the daemon re-adopts them by PID instead of
  killing them.
- **PHP on Windows:** no PHP-FPM exists, so the daemon runs `php-cgi.exe` worker pools,
  one FastCGI port per version (`90<major><minor>`, e.g. 9083), 4 workers by default.
- **Ports:** Nginx on 80/443 and Apache on 8080/8443 by default; each site picks its
  server.
- **Local domains:** `.test` only.
