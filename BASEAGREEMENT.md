# StreamGG Desktop: licence, terms and privacy

Contents:

1. [Software licence](#1-software-licence)
2. [Online services](#2-online-services)
3. [Privacy](#3-privacy)
4. [Third-party components](#4-third-party-components)
5. [Names and logos](#5-names-and-logos)

This document brings together what applies to StreamGG Desktop. It adds no restriction to the rights the GNU General
Public License gives you. Where the two differ, the licence decides.

## 1. Software licence

Copyright (C) 2026 TipGG

StreamGG Desktop is free software: you can redistribute it and/or modify it under the terms of the GNU General
Public License, version 3 only, as published by the Free Software Foundation. The full text is in
[LICENSE.md](LICENSE.md).

StreamGG Desktop is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the
implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the licence for details.

Versions 0.3.3 and earlier were released under the licence that came with them.

## 2. Online services

You can use StreamGG without a TipGG account. When you connect it to an online service, that service's own terms
apply between you and its provider. The software licence does not cover those services.

- **TipGG** (sign-in, tips, widgets, overlays and chat relay): [terms](https://tipgg.co/terms) and
  [privacy policy](https://tipgg.co/privacy).
- **YouTube, Twitch, TikTok, Restream and other destinations:** the terms and content rules of each platform.

You are responsible for what you stream and record, including the right to use the music, games, pictures and people
in it.

## 3. Privacy

StreamGG Desktop has no telemetry, analytics or advertising. It does not send crash reports.

**What stays on your computer**

- Scenes, settings, recordings, clips and log files.
- Stream keys and sign-in tokens, in Windows Credential Manager or macOS Keychain.

Log files have secrets masked. They leave your computer only if you export and share them yourself.

**What the app sends, and when**

| When you | It connects to | It sends |
|---|---|---|
| Go live | The streaming servers you chose | Your stream and its key |
| Sign in to TipGG | TipGG | Your device token, and the requests that load your profile, tips and widgets |
| Use a linked YouTube or Twitch account | That platform, with access lent by TipGG | Requests about your channel, broadcast and chat |
| Connect the TipGG chat widget and go live | TipGG | Chat messages from your stream, to show in the widget |
| Add a browser source or TipGG widget | The website it shows | What a web browser would send |
| Run the upload speed test | Cloudflare's speed test | Test data with no content |
| Check for updates | GitHub | A request for the update file |

As with any connection, each of these services sees your IP address.

A changed version of StreamGG made by someone else may behave differently.

## 4. Third-party components

StreamGG includes software by others, under their own licences:

- **FFmpeg**, under the GNU Lesser General Public License, version 2.1 or later. It is dynamically linked, so you can
  replace it with your own build.
- **GPUI crates by Zed Industries**, under the Apache License 2.0. Two of them are patched; see
  [vendor/PATCHES.md](vendor/PATCHES.md).
- **Plus Jakarta Sans, Unbounded and JetBrains Mono**, under the SIL Open Font License 1.1.
- **Rust crates**, each listed with its licence in `THIRD-PARTY-NOTICES.txt`.

The complete list and the licence texts come with every installer: in the `licenses` folder beside `streamgg.exe` on
Windows, and in `StreamGG.app/Contents/Resources/licenses` on macOS.

## 5. Names and logos

The software licence does not give you the right to use the StreamGG and TipGG names and logos as your own. You may
say truthfully that your work is based on StreamGG. If you publish a changed version, give it another name and icon,
so that people can tell the two apart.
