# AxioSozo Browser

One native macOS window, three web engines: open a tab in WebKit, Chromium or
Gecko, and reopen the same address in another one. Written in Rust with GPUI and
AppKit.

> **Status: development build, no release yet.** There is no download, installer
> or updater, and the window does not restore your tabs after you quit. Keep
> another browser for daily use.
>
> **From this repository you can build the WebKit version only.** The version with
> all three engines needs an engine kit that is not distributed.

## What you can run

| Build | Engines | Who can build it |
| --- | --- | --- |
| WebKit only | the WebKit that is part of macOS | meant for any Apple Silicon Mac; steps below |
| Full | WebKit, Chromium and Gecko in one window | only the maintainer, for now |

Both had been built on the maintainer's Apple Silicon Mac when this code was merged
on 17 December 2026. [Pull request 27](https://github.com/AxioSozo/browser/pull/27)
lists what was checked and what stayed open. No build on another computer has been
reported yet. If you try it, please open an issue with your macOS and Xcode versions,
also when it simply works.

## Build the WebKit version

You need:

- an Apple Silicon Mac with macOS 14.5 or later, and Xcode
- Python 3.11 or later
- rustup, which picks the [pinned Rust version](rust-toolchain.toml)

```sh
git clone --depth 1 https://github.com/AxioSozo/browser
cd browser
./dev setup --webkit-only
./dev
```

`setup` downloads the Rust packages, then builds the window and the helper that runs
WebKit from source. It refuses a checkout with uncommitted changes. `./dev` opens the
result, an app called AxioSozo Main. The build stays in `.local/native-build` inside
the checkout; nothing is copied to Applications. `--depth 1` keeps the download of
this repository to about 2 MB; the full history is much larger.

| Command | What it does |
| --- | --- |
| `./dev --fresh` | opens the app with a new, empty profile and prints its path |
| `./dev doctor` | checks that the built app belongs to the current commit |
| `./dev test` | runs the automated tests (needs Node 24) |
| `./dev smoke` | opens the app with an empty profile on a local test page (port 18080) |

## What does not work yet

In the WebKit version:

- Tabs and split views do not come back after you quit. The window starts with one
  empty tab.
- Links that open a new tab or window do nothing.
- Downloads are refused, and a file upload field picks nothing.
- Dialogs, password prompts and requests for the camera, microphone, location or
  notifications are refused without being shown.
- Pages cannot go full screen.
- Links in other apps do not open here. The app does not register itself for them.
- The window has no extensions and no developer tools.
- Web pages are not fully accessible yet. Spoken VoiceOver output has not been checked.

[docs/NATIVE.md](docs/NATIVE.md) names more open points, also for the full version,
and says what the tests can and cannot show.

## Your data

Each build has its own profile folder. Each engine keeps its own site data; the
address history is shared between engines. Passwords, profiles and tabs from your
other browsers are not imported.

## The full build

This part is for the maintainer. The three-engine build starts from engine kit 776, a
signed app bundle that is not in this repository. No kit or signing key is
distributed. Set `AXIO_ENGINE_KIT` to the absolute path of that bundle, then run
`./dev setup` and `./dev`. It also needs the matching signing identity and cached
Cargo packages. The [packager](scripts/native_app.py) checks the kit's signature and
the Gecko manifest before it builds a new shell.

## Older code in this repository

The first version was a layer on top of Zen, a browser based on Firefox. Its build
scripts are still here under `./dev zen`. They need the maintainer's own build disk,
so they do not run on another Mac. `docs/SETUP_STATUS.md`,
`docs/IMPLEMENTATION_HANDOFF.md`, `docs/UPSTREAMS.md`, `docs/zen-notes.md` and the
decisions in `docs/adr` describe that version, and so does the README on the `dev`
branch.

## Who makes this

Wout Haak makes AxioSozo Browser at AxioSozo, largely with AI coding agents. Most
commits on the `dev` branch name the model that helped write them.

Questions and bugs: [open an issue](https://github.com/AxioSozo/browser/issues).
There is no private channel for security reports yet. Please keep the details of a
security problem out of the issue and ask there for a private contact.

## Licence

[Mozilla Public License 2.0](LICENSE) for AxioSozo's own code. Parts taken from other
projects keep their own licence: see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

AxioSozo Browser is an independent project. It is not affiliated with Apple, Google,
Mozilla or Zen.
