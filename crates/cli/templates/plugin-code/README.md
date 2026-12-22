# My Thing: a Javal Env plugin with its own code

- `plugin/` is the plugin itself: `plugin.toml`, its README and the built `plugin.wasm`.
- `code/` is the Rust source of `plugin.wasm`. `code/wit/plugin.wit` describes everything
  Javal Env offers to it.

Once, for the compiler:

```sh
rustup target add wasm32-wasip2
```

Build, check and install (the same commands work in PowerShell):

```sh
cd code
cargo build --release --target wasm32-wasip2
cp target/wasm32-wasip2/release/plugin_code.wasm ../plugin/plugin.wasm
cd ..
jve plugin lint plugin
jve plugin install --dev plugin
```

Then `jve start mything`, `jve logs mything` and `jve action dev.example.mything info`.

The guide is at <https://github.com/levan144/javal-env/blob/main/docs/PLUGINS.md>.
