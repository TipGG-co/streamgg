# Contributing to StreamGG

Thank you for helping. Issues may be written in English or Bahasa Indonesia; code, comments, documentation and
commit messages are in English.

## Before you start

- **Bugs:** search the [issues](https://github.com/TipGG-co/streamgg/issues) first, then open one with the form.
- **Small fixes:** send a pull request.
- **Features, new dependencies and larger changes:** open an issue first, so you do not spend time on something
  that does not fit.
- **Security problems:** never in an issue. See [SECURITY.md](SECURITY.md).

## Set up

You need the stable Rust toolchain, plus the MSVC build tools and Git Bash on Windows or the Xcode Command Line
Tools on macOS.

```sh
scripts/fetch-ffmpeg.sh       # once, before the first build
cargo run -p streamgg-app
```

On macOS, start the app with `HOME=<an empty folder>` to keep your own settings and scenes out of it.

## Rules a change has to follow

[CLAUDE.md](CLAUDE.md) has the full list; it is written for people as well as AI agents. The ones that most often
matter:

- Video frames never pass through the UI, and nothing runs before it is needed.
- Secrets go in the OS keychain only. Text from outside the app is never parsed as markup.
- No GPL-licensed dependencies, and no code copied or ported from OBS Studio or another project.
- UI text comes from the catalogues in `crates/streamgg-app/i18n/`. Add a new key to every language.
- Controls work with the keyboard, and status is never shown by colour alone.

[ARCHITECTURE.md](ARCHITECTURE.md) explains the design behind them.

## Check your change

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check bans licenses sources      # after a dependency change
```

The app's tests draw the real views without opening a window. A new behaviour needs a test that uses it.

### Engine tests

These start the real engine. On Windows they need a signed-in desktop session.

| Test (`cargo test -p streamgg-engine --test …`) | What it does |
|---|---|
| `native_record` | Records a short file and checks it |
| `native_outputs` | Runs recordings, the replay buffer and streaming, with a synthetic picture and tone |
| `native_audio` | Reads the meters |
| `native_plugin` | Runs a small VST3 plugin (`examples/test_plugin.rs`) that is heard, edited, crashes and hangs |
| `native_devices` | Records a real camera and microphone, only with `STREAMGG_TEST_DEVICES=1` |

| Variable | Effect |
|---|---|
| `STREAMGG_NATIVE_SECONDS`, `STREAMGG_NATIVE_FPS` | Length and frame rate of `native_record` (3 and 60) |
| `STREAMGG_NATIVE_NO_CAPTURE` | `native_record` captures no display |
| `STREAMGG_NATIVE_KEEP=<folder>` | Keeps a copy of the recordings |
| `STREAMGG_TEST_CAMERA`, `STREAMGG_TEST_MIC` | Device ids for `native_devices`, or `none` |
| `STREAMGG_TEST_PLUGIN=<path to a .vst3>` | `native_plugin` runs that plugin instead and shows its window for 8 seconds |
| `STREAMGG_TEST_MEDIAMTX=<path>` | The RTMP server `native_outputs` starts for its streaming part |
| `STREAMGG_TEST_RTMP=rtmp://host:port/app` | The server the publish test of `streamgg-ffmpeg` uses |

`scripts/fetch-mediamtx.sh <folder outside the repository>` downloads that RTMP server. Without one, the streaming
parts are skipped with a message.

### FFmpeg

`scripts/fetch-ffmpeg.sh` puts a pinned LGPL build in `third_party/ffmpeg/dist/`, which git ignores: built from
source on macOS, downloaded on Windows. `FFMPEG_DIR` points the build at another folder with the same layout.
Never enable a GPL or non-free component.

## Pull requests

- One topic per pull request, with a title that says what changes for the user, written as a commit message (below).
- Say what you tested, and on which system. Add a screenshot for a visible change.
- Add a line to `CHANGELOG.md` when users will notice the change.
- You are responsible for what you submit, including code an AI tool helped write.

### Commit messages

Commit messages and pull request titles follow [Conventional Commits](https://www.conventionalcommits.org/), in
English: `type(scope): what changes`. The scope is optional.

| Type | For |
|---|---|
| `feat` | Something new for the user |
| `fix` | A bug fix |
| `perf` | The same behaviour, lighter or faster |
| `refactor`, `test`, `docs` | Code without a change in behaviour, tests, documentation |
| `build`, `ci`, `chore` | Dependencies and packaging, workflows, everything else |

For example: `fix(engine): keep the camera running while the window is minimised`. Mark a breaking change with `!`
before the colon, and explain it in a `BREAKING CHANGE:` footer.

## Licence of your contribution

By submitting a contribution you confirm that you have the right to do so, and you license it under the GNU General
Public License, version 3 only, like the rest of StreamGG. You keep your copyright.
