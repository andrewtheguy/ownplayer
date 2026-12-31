# The desktop client

`crates/ownplayer-desktop` is the player for macOS, Windows and Linux: a Rust
app with a [Slint](https://slint.dev) window. The iOS app is a separate SwiftUI
app in `../ownplayer-ios`.

It is a client of the JSON API like the web UI: it signs in by the server's URL
or over P2P (`crates/ownplayer-core`, linked directly, with mDNS), downloads an
episode whole before playing it, and holds the player session the way the other
clients do. Where the server has an uploads bucket, its Uploads page takes, plays
and deletes files of the user's own (see [Uploads](architecture.md#uploads)).

## Layout

It is five crates in `crates/`, so that a change builds again only what it
touches, here and from the [build cache](#what-a-change-builds):

| Crate | Path | What |
|---|---|---|
| `ownplayer-desktop` | `src/model.rs`, `src/model/` | What the screens show (`ViewState`) and what their controls do (`Command`); `uploads.rs` is the queue of files being sent |
| | `src/desktop.rs` | Start-up: the window on the main thread, everything else on one thread of its own; the system's dialog to choose files |
| | `src/macos.rs`, `windows.rs` | What each system asks of an app whose window may be closed: to quit, and to show it again |
| | `src/secrets.rs`, `paths.rs`, `instance.rs`, `logging.rs` | The key that seals the settings' secrets, the data directory, single instance, the log |
| | `linux/`, `windows/`, `icons/` | What the packages are made with |
| `ownplayer-desktop-window` | `src/lib.rs`, `ui/*.slint` | The window: it shows a `ViewState` (`src/view.rs`) and sends `Command`s (`src/command.rs`), and decides nothing |
| `ownplayer-desktop-client` | `src/api.rs`, `catalog.rs` | The API client and its types |
| | `src/auth.rs`, `p2p.rs` | Sign-in by URL or P2P, launch validation, the heartbeat |
| | `src/playback.rs`, `downloader.rs`, `stores.rs`, `scrubber.rs` | The player session, the progress queue, the one cached file, the chapter scrubber |
| | `src/settings.rs` | The settings file |
| `ownplayer-desktop-audio` | `src/audio.rs`, `player.rs` | Decoding (symphonia for AAC `.m4a` and for `.mp3`, libopus for Opus `.ogg`) and output (rodio, or a file) |
| | `src/audio/he_aac.rs`, `src/audio/he_aac/` | HE-AAC `.m4a`, which symphonia does not decode: how it is told from AAC, and the system's decoder on each platform |
| | `src/media_controls.rs` | Media keys and the system's Now Playing |
| `ownplayer-desktop-base` | `src/lib.rs`, `changes.rs`, `audio_player.rs`, `now_playing.rs` | What the others share: tasks of the app's thread, and the interfaces between the player and its users |

### What a change builds

Cargo builds a crate as a whole, and then every crate that depends on it. The
build cache of `../devtools` does the same for a crate with any file changed.

| A change in | Builds again |
|---|---|
| the model, start-up, packaging files, the version | `ownplayer-desktop` |
| the API, sign-in, the player session | `-client`, `ownplayer-desktop` |
| `ui/*.slint` | `-window`, `ownplayer-desktop` |
| decoding, the sound device, media keys | `-audio`, `ownplayer-desktop` |
| P2P (`ownplayer-core`) | it, `-client`, `ownplayer-desktop` |
| `-base` | all five |

`-client`, `-window` and `-audio` do not depend on each other. All but
`ownplayer-desktop` stay at version `0.0.0`, so a release does not build them
again. A change of `ui/*.slint` builds the model too, since a `ViewState` is made
of the types that Slint generates from `ui/state.slint`.

Many stations send HE-AAC: AAC at half the sample rate, often in mono, with a
little data in each packet that the treble (SBR) and the stereo (PS, in HE-AAC
v2) are made from. A file need not say that it is HE-AAC, so where it could be,
its first packets are looked at. symphonia reads the file, and the system
decodes it: AudioToolbox on a Mac, Media Foundation on Windows, FFmpeg's
libavcodec on Linux. All three give the same frames, so lengths, positions and
seeks are exact on each.

It plays on the system's default sound device, and follows it when that changes
or goes away, from headphones being taken off to another one chosen in the
system's settings. The system moves the open stream to the new device (on
Windows that is WASAPI's automatic stream routing), so it plays on without a
pause. Only when the stream itself ends, as when the last device goes away, does
`player.rs` open another, at the same position. With no device to open it tries
for five seconds, then pauses and says so; Play tries again. None of that is
held against the file: only one that cannot be decoded is unplayable.

For this it needs a fork of `cpal`, see `[patch.crates-io]` in the root
`Cargo.toml`.

Known limits:

- The "N" editions of Windows have no Media Foundation until the Media Feature
  Pack is installed. Without it the app plays everything but HE-AAC, and says
  why it does not play that.
- An MP3 whose encoder wrote no length (most write one) is read through once
  when it is opened, on the app's thread, which does nothing else meanwhile. One
  over 100 MB is not played instead, and the player says why; it can still be
  uploaded.
- An MP3 joined from several files as they are (`cat a.mp3 b.mp3`) ends after
  the first: that is the length its header states.

Everything but the window lives on one thread in `Rc`s (no locks). The window
thread sends `Command`s over a channel; the app thread answers with a whole
`ViewState`, of which the window applies what changed.

## Closing and quitting

The app is not ended by accident, in the way each system has for that:

- **On a Mac** closing the window only puts it away, as in other players: the
  app plays on, and a click on its Dock icon (or opening it again) brings the
  window back. Cmd+Q, and Quit in the menu or the Dock, end it.
- **On Windows** closing the window (its button, Alt+F4, the taskbar) puts it
  away too, as music players there do. The app has an icon in the notification
  area: a click on it, or starting the app again, brings the window back, and
  Quit in its menu ends the app. Windows 11 shows a new icon only behind
  the arrow until the user drags it out. If the icon cannot be made, closing the
  window ends the app; Slint does not tell when Windows itself then refuses it,
  and only the Task Manager ends the app in that case.
- **On Linux** closing the window ends the app: not every desktop has a place
  for such an icon.

While a file is being uploaded, quitting asks first on every system, as the upload
would be lost, and brings the window forward to ask. While something plays, only
Linux asks: elsewhere quitting is never what closing the window does, and
playback goes on from its saved position the next time. Logging out, restarting
and shutting down are not held up by a question, nor is an installer on Windows
that needs the app's files; what is being uploaded then is lost.

What the systems ask is answered in `src/macos.rs` and `src/windows.rs`, and the
icon is `ui/tray.slint`; when to ask the user is
`ViewState::confirm_close`, and what is `Action::AskQuit` in `src/model.rs`.

## Running it

```
cargo run -p ownplayer-desktop
```

against a server, for example `./scripts/dev-stack.sh --p2p`. On Linux it needs
`libasound2-dev`, `libavcodec-dev`, `libclang-dev`, `libfontconfig1-dev`,
`libpipewire-0.3-dev` and `libxkbcommon-dev` to build.

| Environment | |
|---|---|
| `OWNPLAYER_DATA_DIR` | Where settings, the cached episode and logs go, instead of the user's data directory |
| `OWNPLAYER_KEYCHAIN=mock` | Ask no keychain: secrets are sealed with a well-known key. Testing only |
| `OWNPLAYER_AUDIO_OUT` | Play into this file (f32le, 48 kHz, stereo) instead of the sound device |
| `OWNPLAYER_TEST_PORT` | With the `test-driver` feature: answer the scenario scripts on this port |
| `RUST_LOG` | The log filter; the log is `logs/ownplayer.log` in the data directory |

Launch arguments sign in without the form: `-auth.mode url -auth.host <url>
-auth.token <token>`, or `-auth.mode p2p -auth.p2p.serverID <id> -auth.token
<token>`. The token is the answer of `POST /api/v1/auth/login` with the site
password.

**They are for testing only, and isolate nothing.** They replace the stored
sign-in's values for one run, on top of whatever the data directory holds, and
none of that is tied to a server: the last episode, its downloaded file, the
queued progress and the stored player session. Pointed at another server than
the stored sign-in's, the app takes one server's audio for the other's (files
are named by episode ID) and sends it the other's queued progress. What the run
changes is stored as usual, and signing out removes the stored sign-in too. To
keep a run apart, give it an empty data directory with `OWNPLAYER_DATA_DIR`, as
the scenarios do. To change servers in normal use, sign out and in again:
signing out clears all of it.

The sign-in token and the P2P key are sealed in the settings file with a key
kept in the system's keychain ("OwnPlayer Safe Storage": the macOS Keychain, the
Windows Credential Manager, the Secret Service on Linux).

## The window's look

One system, so that a screen added later looks like the others:

- **Tokens.** Text sizes (`Type`), gaps and paddings (`Space`), corners
  (`Radius`) and colours (`Colors`) are in `ui/theme.slint`. A screen uses
  those, not a literal: a literal size is the size of a thing (an icon, a
  bar), never a choice of look.
- **Parts.** Buttons, pills, banners, rows and cards are in
  `ui/widgets.slint`. Loading, failed and empty are one part, `StateView`,
  on every screen. A choice between a few is a `Segmented`.
- **Words.** Labels, headings and buttons are in sentence case ("Sign out",
  "Recently completed").
- **Dialogs.** The way out is first, what the dialog is for last, and a button
  that deletes or ends something is drawn as destructive (`Dialog::destructive`).
- **A place for everything.** The sidebar (`ui/shell.slint`) leads to the
  parts of the app, each a root with nothing to go back to: Home (what was
  listened to), Stations, and Uploads where the server has them. It is a rail
  of icons in a window under 760 px wide. The top bar says where the page
  shown is: its name, and before it the pages on the way from the root, each
  a way back (`Library::crumbs`). Where they do not all fit they are cut
  short, the first ones first, and never the page's name; under 580 px only
  the page just under this one is left. A page is named for what it shows
  ("December 2026", an episode's date), and a row says what it counts
  ("12 shows").
- **The whole width.** Every page fills the window beside the sidebar,
  however large it is. Only the text of a chapter's summary keeps to a width
  that reads well.
- **One player.** The player bar under every page is the one place that
  plays, pauses, skips, seeks along the whole track and claims playback
  (`TransportState`, made once in `src/model/panel.rs`). In a window too
  narrow for the timeline beside the buttons it is a row under them, so the
  position is read and set at every width. Beside the timeline the track's
  name has a fixed share of the bar and is cut short, so that a long one
  leaves the timeline its length. Now playing is a
  page between the top bar and the bar, not a screen of its own: it adds the
  chapters, their scrubber and their summaries, and has no play button. Back
  or Escape leaves it for the page under it.
- **Take over first.** Nothing is downloaded or played while another device
  may hold the player session. An episode picked without the session is only
  shown, and before a download the server is asked whether a session stored
  here still stands. Taking over plays only what the user had asked for: what
  was picked, or was playing when another device took over. What the last run
  left in the bar, or was paused, stays as it is, at the position the other
  device reached: the controls wait for that one. The button says which it
  will be ("Take over", "Take over and play", "Start playback"); the rule is
  `Playback::starts_on_claim`.
- **One track, shown one way.** An episode's page and Now playing show a
  track with the same parts (`ui/track.slint`): `TrackHeader` (station, name,
  title, when it aired, and its marks), `ChapterList` and `Summaries`. The
  chapters are buttons that seek only on Now playing, where the track is
  loaded. What can be done with the track is a row of buttons under the
  header; what a whole page is for (choosing files, on Uploads) is in the top
  bar.
- **"Playing here".** What this device is playing is marked with the one
  `PlayingHere` part, on a card, a row and an episode's page. It says
  "here" because the player session may be another device's: the mark is
  shown only while this app holds the session, and never for what another
  device plays.

## Keyboard

Every control has an `accessible-id`, an accessible label and a way to reach it
from the keyboard: Tab and Return, and for most a shortcut. Control is Command
on a Mac. Keep it so when adding a control: the tests find controls by id, and
the shortcuts live in one place, the `KeyBinding`s of `ui/app.slint`.

| Keys | |
|---|---|
| Ctrl+P | Play or pause, on any page |
| Ctrl+Right, Ctrl+Left | Forward 30 s, back 15 s, on any page |
| Ctrl+T | Take over playback on this device, as the bar's button says |
| Ctrl+E, Escape | Open or close Now playing; Escape closes it, or a dialog |
| Ctrl+], Ctrl+[ | Next, previous chapter, on Now playing |
| Ctrl+K | Mark as completed |
| Ctrl+B, Alt+Left | Back; from Now playing, to the page under it |
| Ctrl+0 | Home |
| Ctrl+S | Stations |
| Ctrl+R, F5 | Refresh; on Now playing, its chapters and summaries |
| Ctrl+Down, Ctrl+Up | Select a row |
| Ctrl+Return | Open the selected row, play the episode, or a dialog's first button |
| Ctrl+D | Favorite or unfavorite the selected show |
| Ctrl+U | Uploads |
| Ctrl+O | Choose files to upload, on the Uploads page |
| Ctrl+Shift+D | Delete the selected upload |
| Ctrl+I | Status |
| Ctrl+Shift+X | Sign out |
| Ctrl+1, Ctrl+2 | Sign in by URL, over P2P |

## Tests

```
cargo clippy -p 'ownplayer-desktop*' --all-targets --features test-driver -- -D warnings
cargo test -p 'ownplayer-desktop*'
./scripts/desktop/e2e.sh
```

- **Unit tests** run the logic against a fake server and a fake player, and
  the decoder and the real player against test media, playing into a file.
  `src/model/tests.rs` drives the screens' state as the window does.
- **The window's test** (`src/tests.rs` of `ownplayer-desktop-window`) runs the
  real window without a display (`i-slint-backend-testing`, pinned to the Slint
  version): what a `ViewState` shows, and what controls and shortcuts send.
- **The scenarios** (`scripts/desktop/scenario.py`) drive the real window
  against a real server and listen to what it plays: sign in, browse, play,
  scrub by chapter and along the timeline, lose the player session to another
  device and take it back, restart and resume, sign out; then Continue
  listening, favorites and completion; then uploads, but for the system's
  dialog to choose them, which a script cannot reach.
  A build with the `test-driver` feature answers them on a loopback port
  (`src/test_driver.rs`); a release has no such door.

`scripts/desktop/e2e.sh` builds the app, starts the dev stack, and runs the
scenarios by URL and over P2P; on Linux without a display it starts Xvfb. Only
one dev stack runs at a time, and only one run of the scenarios against it:
the server has one player session, which each run claims. On a
machine without the dev stack (a Mac or Windows VM), start the stack elsewhere
and run the scenarios there with its port forwarded:

```
./scripts/dev-stack.sh --p2p                       # prints the endpoint ID
ssh -f -N -R 8010:127.0.0.1:8010 <the machine>
# on that machine, from a desktop session:
python3 scripts/desktop/scenario.py all --app target/debug/ownplayer-desktop \
    --api http://localhost:8010 --mode p2p --server-id <endpoint ID> \
    --show Morning --day 2026-12-20 --chapters
```

`--show` and `--day` choose the episode it plays: that one has chapters in the
dev stack, and `--chapters` fails the run if it has none, so the chapter list
and its scrubber are not skipped unnoticed.

They delete every saved position, favorite and upload on the server they are
given: a dev stack only.

## Packages

The release workflow publishes `ownplayer-desktop-client-macos-arm64.dmg`,
`ownplayer-desktop-client-windows-amd64.msi` and
`ownplayer-desktop-client-<suite>-<arch>.deb` with the server, under the same version
(`[workspace.package]` in the root `Cargo.toml`). The first two are made with
[cargo-packager](https://github.com/crabnebula-dev/cargo-packager)
(`[package.metadata.packager]` in the crate's `Cargo.toml`), the `.deb` with
[cargo-deb](https://github.com/kornelski/cargo-deb) (`[package.metadata.deb]`).

### Linux

There is a `.deb` for Debian 13 (`trixie`) and one for Ubuntu 26.04
(`resolute`), each for `amd64` and `arm64`. Install it with apt, which brings
what it depends on; `dpkg -i` does not:

```
sudo apt install ./ownplayer-desktop-client-trixie-amd64.deb
```

The package is `ownplayer-desktop`, the program `ownplayer-desktop`, and the
application menu has it as OwnPlayer (`linux/ownplayer.desktop`). `sudo apt remove
ownplayer-desktop` removes it and leaves the data in `~/.local/share/ownplayer`.

- **Depends** names the libraries the app links (`$auto`), FFmpeg's libavcodec
  among them, whose version is the suite's own, and, by hand, those
  the crates under its window load by name when it starts: X11, Wayland, OpenGL,
  the keyboard and D-Bus. It runs on either kind of session. `ca-certificates` is
  there because the app cannot make an HTTPS client without them.
- **Recommends**, which apt installs too unless told not to, is what the app
  uses of the desktop: a Secret Service (`gnome-keyring`), without which the
  sign-in is not kept from one run to the next; a font for the shows' Chinese
  names; and the desktop portal or `zenity`, one of which shows the dialog to
  choose files to upload.

It plays to PipeWire, else to PulseAudio, and straight to ALSA where neither
runs. It needs no ALSA bridge such as `pipewire-alsa`.

Known limit: a PipeWire that has an input device but no output is still the one
it plays to, not PulseAudio or ALSA, so Play pauses again after a few seconds. A
desktop with `pipewire-pulse` always has an output, if only a dummy one.

It needs no GPU: without one, OpenGL is Mesa's, in software, which comes with the
package's dependencies. Where OpenGL does not work at all, the app does not start
unless `SLINT_BACKEND=winit-software` has Slint draw the window without it.

`./build-linux-debs.sh` builds the packages in Docker (or podman) into
`dist/linux`; see its `--help`. It installs each one on a clean image of its
suite and stops if the app names a library that is not there, so a new one
belongs in `depends`.

### Windows

The `.msi` is unsigned: SmartScreen says "unknown publisher" before it runs.

The app needs the Visual C++ runtime, which is not part of Windows, and the
`.msi` does not carry it. On a PC without the runtime, or with an older one than
the app was built with, a page of the installer asks the user to
[download it from Microsoft](https://aka.ms/vc14/vc_redist.x64.exe) and install
it (`windows/vc-runtime.wxs`). The installation goes on either way, but the app
does not start until the runtime is there. A silent installation (`msiexec /qn`)
does not ask. To build the `.msi`, on Windows, give the version of the Visual
C++ toolset that builds the app; the installer asks for a runtime at least as new:

```
$env:CARGO_PACKAGER_VC_VERSION = "14.51"
cargo packager --release -p ownplayer-desktop --formats wix
```

### macOS: signing and notarizing

The `.dmg` is signed with an Apple Developer ID, notarized by Apple and
stapled, both the image and the app inside it, so a downloaded copy opens
without a Gatekeeper warning. `build-macos-dmg.sh` does all of it (see its
`--help`), and the release workflow runs the same script. The app is signed
with the hardened runtime and no entitlements.

Locally, from a desktop session (over ssh the login keychain is locked), with
the Developer ID Application certificate in the keychain and the App Store
Connect API key stored once as a notarytool profile:

```
xcrun notarytool store-credentials <profile> --key AuthKey_XXXX.p8 --key-id <KEY_ID> --issuer <ISSUER_UUID>
./build-macos-dmg.sh --notary-profile <profile>
```

`--skip-notarize` signs only and `--unsigned` does neither; Gatekeeper blocks a
downloaded copy of either. The result is
`dist/macos/ownplayer-desktop-client-macos-arm64.dmg`.

The release workflow reads five organization secrets, shared with
`ownplayer-ios`. Its first job imports the certificate and has Apple check the
API key, so a missing or wrong one stops the run before anything is built:

| Secret | Value |
|---|---|
| `DEVELOPER_ID_CERT_P12` | base64 of the Developer ID Application identity, exported as a `.p12` with its private key |
| `DEVELOPER_ID_CERT_PASSWORD` | the password given to that export |
| `ASC_API_KEY_P8` | base64 of `AuthKey_XXXX.p8` |
| `ASC_API_KEY_ID` | the key's ID, the `XXXX` of the file name |
| `ASC_API_ISSUER_ID` | the issuer UUID shown above the keys in App Store Connect |

They are a signing identity and an API key: the workflow stays
`workflow_dispatch`-only, and the certificate goes into a keychain that lasts
for the job (`ci/gha/import-signing-key.sh`), only after everything has been
compiled.

A release made without GitHub Actions (`scripts/publish-release.sh`) cannot read
those secrets. It signs with the identity in macvm's login keychain and notarizes
with a notarytool profile stored there once, as above, under the name
`s3player-notary`, from a desktop session on macvm (its `macsandbox` tmux session
is one).

To check an image:

```
spctl -a -t open --context context:primary-signature -vv ownplayer-desktop-client-macos-arm64.dmg
xcrun stapler validate ownplayer-desktop-client-macos-arm64.dmg
```
