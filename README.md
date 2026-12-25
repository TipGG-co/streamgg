# StreamGG Desktop

[![CI](https://github.com/TipGG-co/streamgg/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/TipGG-co/streamgg/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/TipGG-co/streamgg?label=release)](https://github.com/TipGG-co/streamgg/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/TipGG-co/streamgg/total)](https://github.com/TipGG-co/streamgg/releases)
[![Licence: GPL-3.0-only](https://img.shields.io/badge/licence-GPL--3.0--only-blue)](LICENSE.md)
[![Platforms: Windows and macOS](https://img.shields.io/badge/platform-Windows%20%7C%20macOS-lightgrey)](#install)

StreamGG is a free, open-source live-streaming studio for Windows and macOS, built by [TipGG](https://tipgg.co).
Build scenes from your camera, screen and games, mix your audio, then go live to several platforms or record. It
is a native Rust app with its own media engine, made to be light to run while you play and stream.

[Website](https://streamgg.co) · [Download](https://github.com/TipGG-co/streamgg/releases/latest) · [Changelog](CHANGELOG.md) · [Report a bug](https://github.com/TipGG-co/streamgg/issues/new/choose)

## Features

- **Scenes and sources:** displays, windows, games, cameras, images, text, colours, media files and web pages,
  with video filters, transitions and studio mode.
- **Streaming:** YouTube, Twitch, TikTok, Restream or any RTMP(S) server, several at once, with the bitrate
  lowered while a connection is congested.
- **Recording:** Matroska, MP4 or MOV on your hardware encoder, a replay buffer, and a clip editor.
- **Mixer:** filters, VST3 plugins, noise suppression, ducking, monitoring and separate recording tracks.
- **Vertical canvas:** a 9:16 picture beside the main one.
- **TipGG:** sign in to add tip alerts, widgets and live chat to the studio. An account is optional.
- **Yours to move:** scene collections use OBS Studio's JSON format, and OBS Studio and Streamlabs Desktop
  collections can be imported.
- **Control:** hotkeys, Elgato Stream Deck and MIDI controllers.
- **Twelve interface languages.**

## Install

| System | Installer |
|---|---|
| Windows 10 (22H2 or later) or 11, 64-bit | `StreamGG_x64-setup.exe` |
| macOS 13 or later, Apple Silicon | `StreamGG_aarch64.dmg` |

Both are on the [latest release](https://github.com/TipGG-co/streamgg/releases/latest). They are not signed by a
certificate authority yet:

- **Windows:** SmartScreen may warn you. Choose **More info**, then **Run anyway**.
- **macOS:** the first time, open **System Settings › Privacy & Security** and choose **Open Anyway** next to
  StreamGG.

## Build from source

You need the stable [Rust toolchain](https://rustup.rs), plus the MSVC build tools and Git Bash on Windows or the
Xcode Command Line Tools on macOS.

```sh
git clone https://github.com/TipGG-co/streamgg.git
cd streamgg
scripts/fetch-ffmpeg.sh       # once; on Windows, from Git Bash
cargo run -p streamgg-app
```

A build of your own does not update itself. [CONTRIBUTING.md](CONTRIBUTING.md) covers tests and FFmpeg, and
[packaging/README.md](packaging/README.md) covers installers.

## Repository

| Path | Contents |
|---|---|
| `crates/streamgg-app/` | The app: windows, screens and services, on [GPUI](https://www.gpui.rs) |
| `crates/streamgg-engine/` | The media engine: capture, compositing, encoding, audio and outputs |
| `crates/streamgg-ffmpeg/` | FFmpeg behind a small C shim: muxing, RTMP(S) and reading media files |
| `integrations/streamdeck/` | The Stream Deck plugin |
| `packaging/`, `scripts/` | Installers, icons and build scripts |
| `vendor/` | Two patched GPUI crates ([why](vendor/PATCHES.md)) |

[ARCHITECTURE.md](ARCHITECTURE.md) explains how these fit together.

## Contributing

Bug reports, ideas and pull requests are welcome: start with [CONTRIBUTING.md](CONTRIBUTING.md). Report security
problems privately, as [SECURITY.md](SECURITY.md) describes.

## Licence

Copyright (C) 2026 TipGG

StreamGG Desktop is free software under the GNU General Public License, version 3 only: see
[LICENSE.md](LICENSE.md). It comes with no warranty. The crates in `vendor/` are Zed Industries' and stay under
Apache-2.0, the bundled fonts are under the SIL Open Font License 1.1, and FFmpeg is under the LGPL. The licence
does not cover the StreamGG and TipGG names and logos.

[BASEAGREEMENT.md](BASEAGREEMENT.md) brings together the licence, the terms of the online services, what data the
app sends, and the third-party components.
