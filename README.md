# AxioSozo Browser

Main opens a native macOS browser window built with Rust, GPUI and AppKit.
This is a development build. Keep a separate browser for daily use.
There is no installer, updater or automatic import.

## Run locally

Use an Apple Silicon Mac with macOS 14.5 or later, Xcode, Python 3.11+,
rustup and the [pinned Rust toolchain](rust-toolchain.toml). Build from a
clean Git checkout. On Macs without the external build helper, native build
output goes under the ignored `.local/native-build` directory.

```sh
./dev setup --webkit-only
./dev
```

This builds the shell and the system WebKit host from source. The full
three-engine build requires a locally provisioned signed 776 engine kit,
its matching local signing identity and cached Cargo dependencies.
Set `AXIO_ENGINE_KIT` to the absolute path of that app bundle and run
`./dev setup` followed by `./dev`. The [packager](scripts/native_app.py)
checks the kit signature and Gecko manifest and builds a new shell from
this checkout. The engine binaries are separate inputs. No kit or signing
key is distributed here. The two configurations have separate profiles.

- `./dev --fresh` opens a new test profile and prints its temporary path.
- `./dev doctor` verifies the active package against the current commit.
- `./dev test` exercises the shell, UI and offline Gecko adapter with Node 24.
- `./dev smoke` uses LaunchServices, a fresh profile and a local page on port 18080.

See the [native transition and test limits](docs/NATIVE.md). The earlier
Zen build scripts remain under `./dev zen`. Historical setup and handoff
notes describe that implementation.
