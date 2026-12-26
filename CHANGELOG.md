# Changelog

Versions follow [SemVer](https://semver.org). A tag `vX.Y.Z` is a stable release and `vX.Y.Z-beta.N` a beta;
the release workflow publishes the installers to
[Releases](https://github.com/TipGG-co/streamgg/releases) and uses the version's
section below as the release notes, shown as plain text in Settings › Updates. Releases up to 0.3.3 are no longer
available for download, and those versions have to be updated by hand.

## [Unreleased]

- A game source lists the games that are open instead of every window. "Show everything that is open" brings the rest
  back, for a game that is not recognised.
- VST3 plugins: add the effects you have installed to any mixer channel, in the Mixer's audio filters. Each plugin
  opens its own window, its settings are saved with the scene collection, and one that crashes or hangs is bypassed
  while the stream goes on. Plugins are loaded only from the folders in Settings › Audio. VST2 and Audio Units are
  not supported.
- Tips: replay the last alert, skip the one on screen, pause or resume all alerts, and skip the Mediashare video, from
  the Tips tab while you are live, from Tip control, and with hotkeys or a control deck. The hotkeys (Alt+R, Alt+S,
  Alt+P and Alt+Backspace unless you changed them) work while you are live and signed in to TipGG.
- Right-click a source to fit, center, rotate, flip, layer, shape or crop it. Cropping is done on the canvas, with
  handles, or by dragging a handle with Option or Alt.
- Source properties and Advanced filters are dialogs with a live preview of the source, Cancel and Apply. Cameras offer
  their resolutions, frame rates and formats and can stay active across scenes; game, window and display captures have
  a "Capture cursor" checkbox. The resolution and frame rate that suit your canvas best are marked as recommended.
- Shapes: a rounded rectangle can have its own radius at each corner, and the edges of any shape can be feathered.
- Go Live: turn each destination on or off and send it the horizontal canvas, the vertical canvas or both. Both on one
  platform needs a second stream key.
- Studio: Dual output and Studio mode are switches, the canvas view is an icon selector, and the Sources dock has
  separate buttons for a source and a folder.
- Add a source: a grid of tiles with icons, and a panel that says what each source is for. App audio is greyed out on
  Windows 10, where it never worked.
- Settings › Audio › Channels works and offers mono, stereo, 2.1, 4.0, 4.1, 5.1 and 7.1, after a restart. Many platforms
  expect stereo.
- Studio: Get ready is a list of setup cards for the upload speed, microphone, camera, screen or game, destination and
  TipGG, each with a button that adds or fixes it. Close it and a "Setup 2/6" tab beside the canvas opens it again.
- Settings › About StreamGG shows the version, the licence and links to the website, what's new and problem reports.
- The pointer setting of display and game captures on Windows is no longer overridden by another key.
- Mixer: the headphones button of a channel no longer takes it off the stream; you and your viewers both hear it.
  A channel set to Headphones only now says OFF STREAM in the mixer.
- Mixer: Desktop Audio, Mic/Aux and Mic/Aux 2 can be removed in the channel's panel, which also turns the device off
  in Settings › Audio.
- Studio: the Mixer dock shows its channels as rows or as columns, like OBS' vertical mixer. The button is in the
  dock's heading, and the choice is kept.
- Mixer: a scrollbar under the channels shows when there are more than fit, and the mouse wheel over a fader changes
  only the volume.
- Mixer: the notes shown while you listen to the stream mix sit in a line under the channels, not in its narrow column.
- First run and new scene collections add Desktop Audio, unless it is off in Settings, so the game is heard.
- Saving another audio setting no longer brings back Desktop Audio, nor deletes a microphone imported from OBS.

## [0.4.1]

- HEVC recordings in MP4 and MOV, and clips trimmed from them, open in QuickTime and other Apple players again.

## [0.4.0]

- StreamGG is now open source, under the GNU General Public License, version 3. The source code and new releases
  are at github.com/TipGG-co/streamgg.
- Ten more languages: Malay, Filipino, Vietnamese, Thai, Brazilian Portuguese, Spanish, Japanese, Korean, and
  Simplified and Traditional Chinese. Choose one in Settings › General.
- Studio: the view controls sit in a bar over the canvas, the docks can be resized, and the side panel folds away.
- A muted microphone that hears your voice while you are live or recording is shown under the header, with an
  Unmute button.
- Refresh page, in the menu of a browser source or TipGG widget, loads the page again.
- Signing in to TipGG also connects your Live Chat widget.
- A dialog lists the Studio's keyboard shortcuts, and the Live page has a screenshot button.

## [0.3.3]

- Recording: pause and resume, split recordings by time or size, and MP4 and MOV files are finished as regular
  files. A recording cut short by a crash is repaired at the next start.
- Screenshots of the programme from a header button or a hotkey, saved in the recording folder.
- Scene items can have rounded corners, a circle shape and a border.
- The vertical canvas can show the programme over a blurred copy, or split it with a camera below.
- Text sources can read their text from a file, and draw an outline and a drop shadow.
- With a stream delay, stopping the stream still sends what the delay holds; Stop now ends it at once.
- Mixer: a Listen button plays the stream mix on the monitor device, and channels reorder by drag or Alt+arrow
  keys. Every mix goes through a limiter instead of clipping.
- Game audio is lowered while a TipGG alert plays, the alert volume and "Hear alerts in my headphones" settings
  work, noise suppression strength is honoured, and sync offsets can be negative.
- The status bar warns of a muted microphone picking up your voice while live or recording, and of low disk space.
- Outputs encode at the output size you choose, scaled with the chosen filter.
- Tray icon and launch at login, in Settings › General.
- A Twitch account linked in TipGG sets up its stream key by itself; TikTok leads you to LIVE Center for its key.
- The YouTube broadcast description is a multi-line field.
- Security fixes for collection import, Stream Deck pairing and the macOS administrator update; updated
  dependencies.

## [0.3.2]

- Studio: Delete and Backspace remove the selected source, new Colour sources fill the canvas, and the selection
  no longer paints a filled box.
- More filters: Apply LUT, chroma key, colour correction, crop, image mask and sharpen; crop settings now apply.
- Clips: the editor shows stills, scrubs, trims and exports without re-encoding; library cards show a still.
- Closing the Settings or Mixer window while live no longer asks to quit; closing the main window does.
- Auto setup says when the platform's limit decides the bitrate, and no longer picks 1080p60 below YouTube's
  minimum.
- While live, the header shows only the LIVE badge and viewers; the status bar keeps the rest.
- The FPS readout no longer wobbles around the target.
- Icon-only buttons, such as a recording's Delete, are no longer blank.

## [0.3.1]

- StreamGG is now a native app: one process with native windows instead of a web view, so it starts faster
  and uses less memory while you stream or record.
- The studio's fonts are built in, and Settings uses the same icons as the studio.
- Escape closes the Settings, Mixer, Chat and Tips windows, and cancels a question in Settings.
- Hotkeys can use the keys of the numeric keypad.
- The meters stop working while their window is minimised or hidden, and start again when it shows.
- The TipGG sign-in code says when it expires, and dates and times are in your own time zone.
- On macOS, StreamGG asks for the camera or microphone when you add a source that needs it, change its device,
  build a starting layout, or start the app with such a source in your scenes.
- Opening StreamGG a second time brings the running window forward only for your own launches: other programs
  and web pages can no longer bring it in front of a game.
- Installing an update on macOS no longer freezes StreamGG while the administrator password is asked for.
- Updates no longer put back desktop and Start menu shortcuts you deleted (Windows).
- StreamGG.exe has its icon and version information again (Windows).
- Quitting StreamGG right after it starts no longer leaves it running without a window (Windows).
- The app is smaller, and the licences of the software it includes ship with it, in its `licenses` folder.
- Go Live can create and manage the YouTube broadcast, and the Studio shows its chat.
- New Text and Colour sources, a stinger transition, global audio sources and alignment guides on the canvas.
- Drag to reorder scenes and sources on the Scenes screen; fader keys set the gain in 1 dB or 0.1 dB steps.
- Windows: a game in exclusive full screen can be captured.
- macOS: streaming over RTMPS works again.
- StreamGG follows the system's reduce motion setting.

## [0.2.1]

- Mixer: one place for volume and mute, and every audio filter setting has a slider. Open a channel's filters
  and add new ones from there.
- A Music source is audio only: it has no position or handles on the canvas.
- Windows: a captured window is shown without its title bar and borders.
- Get ready is left out once every check passes; the test alert and the tip page are under Tips.

## [0.2.0]

- Restream as a stream destination, and a choice of ingest server for every YouTube destination.
- When a connection is congested, the stream lowers its bitrate instead of dropping frames, and the status bar
  shows why frames were lost.
- A stream that cannot connect says why and what to try.
- Start a stream while a recording runs; Go Live stays in the header.
- Auto setup plans for the platforms you stream to, with 480p30 on slow connections.
- Window and game captures can capture the application's audio, on Windows and macOS.
- Chat and Tips panels can be detached into windows of their own.
- Canvas: click a source to select and move it in one press, plus Center on canvas and Fit to canvas.
- Easier-to-read mixer with precise controls.
- First run takes a new streamer to a tip alert on the canvas; the TipGG pairing code shows under the header chip.
- Studio mode reopens at launch if you left it on.
- StreamGG writes a log file, and crash reports include the logs.
- Smoother preview on macOS; Windows recordings keep every frame; camera and media play at their own pace.
- Fixes: imported OBS cameras keep their size, Windows hardware encoder bitrate, hidden browser sources come back,
  child windows open centred on Windows, the scene collection is saved when the app quits.

## [0.1.1]

- Settings and the Mixer open in windows of their own, which you can move and resize.
- Cameras keep running while the StreamGG window is minimised.

## [0.1.0-beta.4]

- New Media, Image and Music sources, with a file picker.
- Drag folders and sources between folders in the Sources dock.
- New TipGG widget sources take the widget's own size.

## [0.1.0-beta.3]

- First run connects to TipGG and places your TipGG widgets in the scene.
- Windows: a game source captures the game's window.
- macOS: releases are signed with a fixed StreamGG certificate, so Screen Recording and camera permissions stay
  granted after updates. Because the signature changed, macOS asks for these permissions once more after this
  update.
- The macOS installer window has a StreamGG background.

## [0.1.0-beta.2]

- Browser sources: draw web pages in a scene, off-screen in WKWebView on macOS and WebView2 on Windows.
- TipGG widgets as browser sources, with their overlay pages served by the app.
- Windows: the preview shows through WebView2, and the first camera opens by default.
- Auto-setup picks the encoder and bitrate for this machine.
- The Windows installer uses the GG icon.

## [0.1.0-beta.1]

First beta of StreamGG Desktop.

- Scenes and sources, capture, hardware encoding, going live, recording and clips on StreamGG's own media engine.
- TipGG sign-in by device pairing, TipGG widgets and overlays, live chat relay.
- macOS 13+ on Apple Silicon (.dmg) and Windows 10 22H2+ / 11 x64 (.exe installer).
- Installers are not code signed yet: on macOS open the app with right-click › Open the first time, on Windows
  choose More info › Run anyway.
