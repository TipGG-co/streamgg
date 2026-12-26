# Architecture

How StreamGG Desktop is put together, and why. For the patterns the app's code follows, with examples, see
[crates/streamgg-app/README.md](crates/streamgg-app/README.md).

## 1. The big picture

StreamGG is one native process. The UI, the services and the media engine share it, and there is no web view for
the app's own interface. Only VST3 plugins run elsewhere, each in a process of its own (4.2).

```text
┌────────────────────────── streamgg (one process) ───────────────────────────┐
│                                                                             │
│  streamgg-app                                                               │
│    screens ──── operations ───► EngineService ──┐      services             │
│       ▲                                         │      (settings, keychain, │
│       └── observe ── mirrors (state/) ◄── ChangeSet     TipGG, chat, …)     │
│                                                 │                           │
│  streamgg-engine                                ▼                           │
│    state model ──► render thread ──► encoders ──► hubs ──► outputs          │
│                    audio thread ──►                         │               │
│                                                             ▼               │
│  streamgg-ffmpeg                              MP4 and MOV files, RTMP(S)    │
└─────────────────────────────────────────────────────────────────────────────┘
```

Three ideas shape everything else:

1. **The engine is the source of truth.** The UI shows a copy of its state and never changes that copy itself.
2. **Frames stay on the GPU.** Video goes from capture to encoder without passing through the UI, and, with a
   hardware encoder, without a copy through system memory.
3. **You pay only for what is used.** A capture, a thread or a web page exists only while something needs it.

## 2. The crates

| Crate | Owns | May not |
|---|---|---|
| `streamgg-app` | Windows, screens, settings, accounts, chat, updates | Call the OS media APIs |
| `streamgg-engine` | Scenes, sources, audio, capture, encoding, outputs | Know about the UI |
| `streamgg-ffmpeg` | Every call to FFmpeg | Encode, or run on the render thread |

## 3. State: from a click to the screen

`Engine` (`crates/streamgg-engine/src/engine.rs`) owns the scenes, sources, canvases, audio channels and output
states. Every operation validates first, then changes the state, then reports what changed as one `ChangeSet`. A
failed operation changes nothing.

Adding a scene, for example:

1. The view calls `EngineService::global(cx).with(|engine| engine.create_scene(name))`.
2. The engine creates the scene and emits a `ChangeSet`.
3. `services/engine.rs` forwards the set to the UI thread, and saves the collection in the background shortly
   after.
4. `state::apply` hands the set to each mirror (`SceneMirror`, `OutputMirror`). A mirror that was touched
   notifies, and the views that observe it draw again.

A view therefore never updates itself after an operation; it only shows the error when there is one.

## 4. The media engine

`crates/streamgg-engine/src/media.rs` is the seam. What the platforms share is in the modules beside it. What
differs is in `media/win` and `media/mac`, which offer the same items with the same signatures.

| Job | Windows | macOS |
|---|---|---|
| Compositing | Direct3D 11 | Metal |
| Displays and windows | Windows Graphics Capture, Desktop Duplication for full-screen games | ScreenCaptureKit |
| Cameras | Media Foundation | AVFoundation |
| Browser sources | WebView2, off-screen | WKWebView, off-screen |
| Video encoding | Media Foundation (hardware, or Microsoft's software H.264) | VideoToolbox |
| Audio devices | WASAPI | CoreAudio |

On a system other than these two there is no backend, and media operations fail with an error.

### 4.1 Video

`compose.rs` turns the state model into a description of what to draw. The render thread (`render.rs`) is the one
place that draws. For each canvas frame it takes the newest picture of every visible source, runs that source's
filters, composes the scenes, presents the previews and hands the programme to the encoders. With no visible
preview and no running output, it sleeps.

### 4.2 Audio

Device callbacks write into lock-free rings (`audio/ring.rs`). The audio thread (`audio/mixer.rs`) works in blocks
of 1024 frames at 48 kHz. Per channel it applies the sync offset, filters, ducking, fader and balance, then sums
and limits a mix per track. Track 1 is what the stream hears.

The mixer works in the layout the outputs encode, fixed when the backend starts (`ChannelLayout`, stereo unless set
otherwise). `audio/layout.rs` maps every source into it as the sound enters the ring, and folds the monitor mix to
what the output device has. A layout the system's AAC encoder does not have becomes 5.1 (`ChannelLayout::encoded`).

A VST3 plugin is a filter like the others, but its code runs in a **host process** (`plugin.rs`): StreamGG's own
program, started again with an argument, that takes blocks on its standard input and gives them back on its
standard output. A plugin that crashes or hangs is bypassed and the stream goes on.

- The mixer never waits long: a plugin's channel is one block (21 ms) late, and a block that is not back in time is
  heard without the plugin.
- A host runs only while its channel is heard or its window is open. Its window belongs to the host process.
- What a plugin saves is kept in the filter's settings, in the scene collection.

### 4.3 Outputs

Streams, recordings and the replay buffer are all outputs, and follow one state machine (`src/outputs.rs`): idle,
starting, active, reconnecting, stopping.

- **Encoders are shared.** Outputs with the same settings use one encoder, so streaming and recording at the same
  quality encode once. The exception is a stream that may lower its bitrate when congested, which has its own.
- **A hub per encoder** hands out packets and waits for nobody.
- **Each stream destination has its own queue and thread**, so a slow server delays neither the other
  destinations nor the recording.

Matroska files are written by the engine itself (`mkv.rs`); MP4, MOV and RTMP(S) go through `streamgg-ffmpeg`.

## 5. The preview

The preview is a native surface that the engine draws into, placed beneath the UI's own content. GPUI leaves a
hole where it shows, and draws the selection box and guides above it. No video frame passes through the UI
renderer.

On macOS this uses GPUI's native views. On Windows it needs the two patched crates in `vendor/`; see
[vendor/PATCHES.md](vendor/PATCHES.md).

## 6. Services

`crates/streamgg-app/src/services/` holds what is neither UI nor media. Services run on a tokio runtime and on
threads of their own, and send events to the UI thread.

| Service | Role |
|---|---|
| `settings`, `db`, `library` | Settings, stream destinations and the clip library, in SQLite |
| `keychain` | Tokens and stream keys, in Windows Credential Manager or macOS Keychain |
| `tipgg_auth`, `tipgg_api`, `tipgg_realtime`, `tipgg_widgets` | Device pairing, API calls, live events and widget pages |
| `platforms`, `live_chat` | YouTube and Twitch set-up, broadcasts and chat |
| `hotkeys`, `decks` | Hotkeys, Stream Deck and MIDI |
| `updater` | Signed updates on a stable and a beta channel |
| `logging`, `session` | Log files with secrets masked, and noticing an unclean exit |

## 7. Trust boundaries

- **Secrets** are kept in the OS keychain only, never in SQLite, JSON or logs.
- **Remote text** (chat, tips, release notes) is shown as plain text and never parsed as markup.
- **Sign-in** happens in the system browser. The app receives a TipGG device token that can be revoked.
- **Tips** are only ever received, already confirmed by TipGG. The app cannot create one.
- **Plugins** are loaded only from the user's plugin folders (Settings › Audio), whatever a scene collection says,
  and never into StreamGG's own process. They still run with the user's rights: a host is not a sandbox.
- **Deep links** (`streamgg://`) can come from any program and are treated as untrusted.
- **Updates** are installed only when their signature matches the key built into the app and names the version.

## 8. Releases

Pushing a tag `vX.Y.Z` (stable) or `vX.Y.Z-beta.N` (beta) on a commit of `main` starts
`.github/workflows/release.yml`. It builds and signs the packages, publishes them on this repository's Releases
page, and updates the channel manifests (`stable.json` and `beta.json`, on the `channels` release) that installed
apps read. Version 0.3.3 and earlier read a feed that no longer exists and have to be updated by hand.

## 9. Known wrinkles

- Comments that say "ADR 00NN" refer to internal decision records that are not in this repository.
- Some source type names in scene collections come from OBS (`coreaudio_output_capture`, for example), because the
  file format is compatible with it. No OBS code is used.
- Hosted CI machines have no usable GPU encoder on Windows, so the engine's integration tests are only built
  there. Run them on a real desktop.

## 10. Where to start reading

| To understand | Read |
|---|---|
| Start-up and shutdown | `crates/streamgg-app/src/lib.rs` |
| Windows and navigation | `crates/streamgg-app/src/app/shell.rs`, `router.rs` |
| The state model | `crates/streamgg-engine/src/model.rs`, `engine.rs` |
| What a platform must provide | The comment at the top of `crates/streamgg-engine/src/media.rs` |
| Drawing | `crates/streamgg-engine/src/media/render.rs`, `compose.rs` |
| Outputs | `crates/streamgg-engine/src/media/outputs.rs` |
| VST3 plugins | `crates/streamgg-engine/src/media/plugin.rs`, then `plugin/host.rs` |
