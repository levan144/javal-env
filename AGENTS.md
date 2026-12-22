# Agent and contributor guide

Javal Env is built mostly by AI agents. These rules keep the codebase consistent.

## Commands

```sh
# The desktop app embeds the built page, so build it once (and after page changes):
pnpm --dir app install && pnpm --dir app build
pnpm --dir app check && pnpm --dir app test
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
# The tests compile a plugin's code to WebAssembly:
rustup target add wasm32-wasip2
cargo test --workspace
# Windows code compiles on Linux too:
rustup target add x86_64-pc-windows-gnu
cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
```

All four must pass before a pull request. CI also runs `cargo-deny` and an MSRV (1.95)
check.

## Naming (strict)

Javal is a parent brand with other products. Never use bare `javal` as an identifier.

| Thing | Name |
| --- | --- |
| Product | Javal Env |
| Crates | `javal-env-*` |
| CLI | `javal-env`, alias `jve` |
| Daemon | `javal-envd` |
| Project file | `javal-env.toml` |
| Plugin IDs | `ge.javal.env.*` |
| Windows folders | `%LOCALAPPDATA%\Javal\Env`, `%APPDATA%\Javal\Env` |
| Env vars | `JAVAL_ENV_*` |

## Architecture rules

- The daemon owns state. GUI, CLI and MCP are clients of the JSON-RPC API in
  `crates/core/src/rpc.rs`; never add a feature that only one client can reach.
- `javal-env-core` stays free of I/O except behind the `ipc` feature and simple file reads.
- Windows is the primary platform. Put platform code behind `#[cfg(windows)]` /
  `#[cfg(unix)]` modules and keep both compiling.
- Idle cost matters: no polling loops, no background work without a subscriber.
- Security: bind services to `127.0.0.1`; local API access is current-user only; verify
  every download; never shell out with user-controlled strings.
- Plugin code runs only in the `javal-env-wasm` sandbox. `crates/wasm/wit/plugin.wit` is a
  public API: add interfaces, never change version 1's.
- `unsafe` only for OS APIs, in small modules with `#[allow(unsafe_code)]` and a
  `// SAFETY:` comment on every block.

## Code style

- Edition 2024, `rustfmt.toml` settings, no `unwrap()` outside tests (use `expect` with a
  reason in tests).
- Errors: `thiserror` in libraries, `anyhow` in binaries. Messages say what failed and
  which file or value was involved.
- Every new behaviour gets a unit test; anything crossing processes gets an integration
  test under `crates/<crate>/tests/`.

## Pull requests

- One phase step per PR, small enough to review.
- Update `docs/ARCHITECTURE.md` when a decision or the API changes.
