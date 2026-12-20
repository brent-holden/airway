# Developing Airway

Building, packaging, how Airway works inside, and how to test it. For using Airway, see the [README](../README.md).

## Building and installing

| method | command |
|---|---|
| Per-user install from a checkout (opens the firewall for your LAN) | `scripts/install.sh` (`--no-firewall`, `--uninstall`) |
| SRPM and RPM in a clean mock chroot | `packaging/build-rpm.sh` (output in `dist/`; `--local` uses plain `rpmbuild`) |
| Flatpak bundle | `packaging/build-flatpak.sh` |
| Publish the Flatpak to the update repository on GitHub Pages (after `build-flatpak.sh`) | `packaging/publish-flatpak-repo.sh` |
| Ubuntu `.deb` (built and unit-tested in an Ubuntu container, needs podman) | `packaging/build-deb.sh` (`UBUNTU=26.10` for another release) |
| Rebuild the release SRPM for another Fedora version | `mock --rebuild airway-*.src.rpm` |

- **Version:** a local build shows `X.Y.Z-dev` (About, `airway --version`, the detailed log), so it's easy to tell from a release. The release builds (RPM spec, Flatpak manifest, `build-deb.sh`) set `AIRWAY_RELEASE=1`, which drops the `-dev`; `build.rs` turns it into `airway::VERSION`.
- **Flatpak repository:** an OSTree repo on the orphan branch `gh-pages`, served at `https://brent-holden.github.io/airway/repo/`, with `airway.flatpakrepo` and `airway.flatpakref` next to it. The site's front page is the landing page in `site/index.html`, which the script copies in. `publish-flatpak-repo.sh` signs it with a dedicated GPG key in `~/.local/share/airway-release/gnupg` (back that directory up: installs only accept updates signed with that key), keeps the last three builds, and force-pushes the branch as a single commit.
- **Every release needs the Ubuntu `.deb`:** attach `airway_<version>-1ubuntu26.04_amd64.deb` (from `packaging/build-deb.sh`) to the GitHub release. The FlatPark package pins that file: its resolver picks the newest Ubuntu amd64 `.deb` in the latest release, and a release without one leaves FlatPark users on the previous version. The Fedora RPM can't stand in, because it links OpenSSL 4 and the Flatpak runtime ships OpenSSL 3.
- **Build dependencies:** `cargo`, `gcc`, `openssl-devel`, `gstreamer1-devel`, `gstreamer1-plugins-base-devel`, `gtk4-devel`, `libadwaita-devel` (1.6 or newer). Packaging also needs `rpm-build`, `mock`, `cargo-rpm-macros` and `cargo-vendor-filterer`.
- **Rust:** 1.93 or newer (`rust-version` in `Cargo.toml`, Ubuntu 26.04 LTS's version; dependencies are kept compatible with it).
- **Runtime dependencies:** PipeWire with `pipewire-pulseaudio` and `pactl`, `avahi`, `gstreamer1-plugin-gtk4`, an AAC decoder (`fdkaacdec` or `avdec_aac`), and an H.264 High-profile decoder (see [Video codecs](REFERENCE.md#video-codecs)).

## How it works

**Audio to AirPlay speakers.** PipeWire's `module-raop-discover` creates a sink for every AirPlay receiver. Airway lists them with `pw-dump` and routes audio with `pactl`: it sets the default sink, moves running streams over, and loads `module-combine-sink` for multi-room. Speakers with a password get their own sink, a `pw-cli` process that loads PipeWire's AirPlay module with `raop.password`.

**Apple TVs** (`src/airplay_video/`):

- **Pairing:** HomeKit-style (SRP-6a, Ed25519, X25519, ChaCha20-Poly1305), compatible with [pyatv](https://github.com/postlund/pyatv). Whether a TV needs its password as the pairing code comes from status flag `0x80` in its `/info`.
- **Audio:** AirPlay 2 realtime audio. Each TV gets a PipeWire null sink, whose monitor is streamed as ChaCha20-encrypted RTP. The TVs sync their clocks to Airway's timing server (UDP 7014), and sync packets once a second say which RTP time plays at which NTP time. Every stream's sample counter is placed on the wall clock (anchored when its first audio arrives, smoothed, and pulled back past 10 ms of drift), so several TVs fed the same audio play it at the same moment. Volume is the TV's own: `SET_PARAMETER volume` (-30 to 0 dB, -144 muted).
- **Audio through the video player** (Settings → Apple TV Audio): for a TV whose sound goes to a Bluetooth speaker, which drops AirPlay 2 realtime audio, Airway serves it the Chromecast MP3 stream and starts it with the same play-queue request as mirroring (`PlaySession`). `CastManager` keeps the stream up while such TVs use it.
- **Screen mirroring:** the screen or window is captured through the xdg-desktop-portal ScreenCast API, encoded to H.264 and AAC, and served as live HLS on port 8091. The TV is told to play it with the AirPlay 2 "play queue" flow that modern tvOS needs (a remote-control stream plus `/command` with `insertPlayQueueItem`), following [pyatv PR #2846](https://github.com/postlund/pyatv/pull/2846).
- **Several TVs:** one capture and HLS stream serves every TV being mirrored to; the stream server allows each TV's address and counts what each fetched, and each TV's session is confirmed, ticked and stopped on its own. The capture stops with the last TV.
- **Window sharing:** GNOME sends a shared window inside a display-sized frame, with the window's rectangle as crop metadata. With fractional scaling that rectangle is at the monitor scale while the frame is drawn at the next whole scale, so Airway corrects it (by `ceil(scale) / scale`) and crops with `videocrop`.
- **Stalls:** Airway never pauses the TV, so if the TV reports *paused* after playback started, Airway asks it to play again.
- **Require Password:** the TV's Digest challenges are answered with the saved password.

**AirPlay 2 to speakers.** HomePods and Macs on version 27 answer PipeWire's RAOP with 403, so they're streamed with the same AirPlay 2 realtime audio as Apple TVs (`Ap2Sink`), after *transient* pairing instead of a saved one: `/pair-setup` with `X-Apple-HKP: 4`, flag `0x10` in M1, the fixed code 3939, and no M5/M6; the SRP session key is the shared secret for the control and event channel keys. The **Low-latency AirPlay 2** setting does the same for every AirPlay speaker, falling back to the PipeWire sink when a speaker can't.

**Mirroring to another Airway** (`UrlSession` in `src/airplay_video/session.rs`, `play` in `src/receiver/rtsp.rs`). Airway's receiver presents itself as an Apple TV 3, so senders treat `AppleTV2,*`/`AppleTV3,*` devices as URL receivers: the same live HLS stream as for an Apple TV, sent with the original AirPlay video request, `POST /play` (`Content-Location: <url>`), then `GET /playback-info` as a heartbeat and `POST /stop`. No pairing; a receiver PIN is checked as an RFC 2617 Digest password. The receiver plays the URL with `playbin` in the mirror window. Its `/info` includes an `airway` key with its version. If a device's IPv6 address doesn't answer, the sender looks up its IPv4 address over mDNS.

**Chromecast** (`src/cast/`). Devices are found via `_googlecast._tcp`. Audio goes to a PipeWire null sink (`airway_cast`), which GStreamer encodes to MP3. The stream is served over HTTP on port 8090, at a random URL and only to the devices being cast to. A Cast v2 session (protobuf over TLS, port 8009) launches Google's Default Media Receiver and loads the stream.

- **Sync:** for speakers that aren't a Google Home group, each one reports its playback position every 2 s, and Airway skips MP3 frames in the feeds of speakers that are ahead.
- **VPN routes:** Cast sockets are bound to the interface the device was found on, so a VPN route covering the device's subnet can't break the connection.

**Receiver** (`src/receiver/`):

| file | role |
|---|---|
| `mdns.rs` | advertises `_airplay._tcp` and `_raop._tcp` through Avahi |
| `rtsp.rs` | `/info`, `/pair-setup`, `/pair-verify`, `/fp-setup`, `SETUP`, `TEARDOWN`, volume, etc.; RFC 2617 Digest for senders that use a password instead of the PIN; AirPlay video (`/play`, `/playback-info`, `/rate`, `/scrub`, …) |
| `pairing.rs` | legacy pairing: persistent Ed25519 identity, X25519 exchange, AES-CTR-wrapped signatures |
| `pin_pairing.rs` | receiver PIN: Apple's "AirPlay code" pairing (SRP-6a 2048-bit, then an AES-GCM key exchange) |
| `fairplay.rs` | FFI to the vendored FairPlay SAP code, which unwraps the session AES key |
| `mirror.rs` | the 128-byte-framed, AES-CTR-encrypted video stream; converts AVCC to Annex-B H.264 for GStreamer |
| `audio.rs` | RTP audio with AES-CBC payloads (AAC-ELD while mirroring, ALAC or AAC for audio-only) |
| `ntp.rs` | the timing requests iOS expects during a session |

**AirPlay video from apps** (`src/receiver/rtsp.rs`). Feature bits 0 (video) and 4 (HLS) make an app such as Plex hand its video over instead of only mirroring the screen (which it blacks out). The phone keeps its RTSP session (SETUP/RECORD) and, on other connections, asks `GET /server-info`, opens the event channel (`POST /reverse`, answered `101 Switching Protocols`), then sends `POST /play` with the stream URL and `Start-Position` (seconds), `setProperty`/`getProperty`, and polls `GET /playback-info`. Details that matter:

- Connections from one device share the `Floor` (grouped by address), so the `/play` connection doesn't kick the phone's own RTSP session; the phone gives up when that session ends.
- A device that is mirroring keeps sending its screen while the video it handed over plays, and drops the video if its mirror stream ends. So while `Shared::videos` lists the device, its mirror stream carries on without a window (still decrypting, to keep the cipher in step), and reopens the window, starting with the last SPS/PPS, once the video ends.
- `/playback-info` reports the player's real duration, position and loaded/seekable ranges, and the rate the sender last asked for; a zero duration made iOS stop. `/rate` pauses and plays, `/scrub` seeks, `/action` `playlistRemove` and `/stop` end playback.
- `/server-info` gets an empty reply: describing the receiver there (the FairPlay video bit in particular) makes iOS start a FairPlay v2 handshake (`/fp-setup2`) instead of sending `/play`.
- Receiver windows (mirroring and video) are titled after the device, `<name> (AirPlay)`. `/play` doesn't name it, so the name comes from its SETUP (or `X-Apple-Client-Name`), kept per address in `Shared::names`.
- Plex asks its server for H.264/AAC with direct streaming off, so the server re-encodes; a 4K HDR HEVC film came at a third of real time. When an HEVC decoder is installed, Airway adds HEVC to the request's transcode target and allows direct streaming (`plex_passthrough`): the server copies the video and converts only the audio.
- A stream that fails before its first frame is opened again in a new player, up to 3 times (`retry_failed_stream`, checked on each request; the sender polls `/playback-info` every second): a Plex server only starts the stream when the video is handed over, so the first pieces fetched may not be video yet ("Could not determine type of stream"), and a failed `playbin3` shows nothing when restarted.
- Started while mirroring, Plex video often stays blank: iPadOS switches the mirror stream to 1920×1080 "external display" mode for a second and then sends empty frames, whatever the advertised features (tested with and without bits 0 and 4; without them the AirPlay button doesn't hand videos over at all). Handing the video over with the app's AirPlay button is the dependable path.
- The URL plays with `playbin3`, whose `hlsdemux2` reads ahead steadily (playbin's `hlsdemux` ran dry between Plex's segments), and the window pauses while the buffer refills (`buffering_step`): without that the clock runs on, every frame is late, and the picture freezes. GTK converts HDR to the display.

**Reconnecting** (`controller/reconnect.rs`). A destination that drops out by itself (a Cast session ending for a reason other than another sender or the device's own stop button, an Apple TV session dying, a device leaving the network, a video-player session ending) is noted; every tick, those back on the network are retried after 5, 10, 20, 40, 60 and 60 s, for up to 10 minutes. A Chromecast counts as back once it plays again. Picking or stopping speakers, or starting mirroring, cancels it.

**Volume memory.** `Config::volumes` keeps each speaker's level by a stable id (Cast id; AirPlay device id from its RAOP name, else its name), saved on every change and restored when the speaker is picked again.

**Chosen network** (`net::chosen_iface`). With an interface picked in Settings, the receiver's sockets (AirPlay, DLNA, SSDP) are bound to it with `SO_BINDTODEVICE`, Avahi publishes and browses on its index only, devices not reached through it are hidden, and the firewall checks and helper use it instead of the default route's interface.

**Window and tray** (`src/app_window.rs`, `src/tray.rs`). The window is built from libadwaita: a header bar with a view switcher for the *Devices* and *Settings* pages (`AdwPreferencesPage`s), and an `AdwBanner` for problems. Airway is a single-instance GTK application: launching it again activates the running instance, which opens its window. Everything is in the window; the optional tray icon only shows status and opens the window (its menu is *Devices* and *Settings*, which open the window on that page, *Refresh Devices*, *About* and *Quit*). Closing the window hides it, and the controller quits unless *Keep Running When Closed* is on. The controller pushes its `View` to the tray and, when it changed, to the window, which rebuilds a page only when something on it changed (`View::devices_page_differs`, `settings_page_differs`) and otherwise just moves the volume sliders. Per-speaker volume is the device's own for Apple TVs and AirPlay 2 speakers (`SET_PARAMETER volume`) and Chromecasts (Cast `SET_VOLUME`), and the PipeWire sink volume for other AirPlay speakers (PipeWire passes it on). Apple TVs playing through their video player share the Chromecast stream, so they have no slider. It opens its window when it starts unless *Start in the tray* is on (or it's run with `--background`); the start-at-login entry runs plain `airway`, so the setting applies at login too. Starting hidden without a tray host sends a notification instead.

Video is rendered with `gtk4paintablesink` (GL when available) in a GTK4 window.

**Allow this device** (`src/receiver/access.rs`). A device that didn't enter the receiver PIN is checked against the allowed lists before it may play: AirPlay at `SETUP` (keyed by the plist's `deviceID`), another Airway at `POST /play`, and a DLNA controller at `SetAVTransportURI`/`Play` (keyed by MAC address from `/proc/net/arp`, else IP address). An unknown device sends the controller a `Prompt`. The controller shows a critical-urgency notification with Deny / Allow / Always allow, or the `allow_device` dialog if notifications don't work. The request waits up to 30 s for the answer; a Deny is remembered for a minute.

**DLNA renderer** (`src/dlna/`), for Android apps. It starts and stops with the receiver. DLNA has no authentication of its own, so DLNA controllers always need the user's OK, even when a receiver PIN is set.

| file | role |
|---|---|
| `ssdp.rs` | answers `M-SEARCH` and multicasts `NOTIFY ssdp:alive`/`byebye` on UDP 1900 (shared with other UPnP software through `SO_REUSEPORT`), on multicast-capable LAN interfaces only |
| `mod.rs` | HTTP on TCP 7200: the device description, SOAP control for AVTransport, RenderingControl and ConnectionManager, and GENA events (`LastChange`) |
| `xml.rs` | the descriptions, SOAP envelopes, and parsing of SOAP arguments and DIDL-Lite metadata |

- **Playback:** `SetAVTransportURI` + `Play` asks the GTK thread for `VideoWindow::open_media`, which plays a video with `playbin` in the mirror window, holds a photo on screen with `uridecodebin ! imagefreeze`, or plays music with a window-less `playbin`. The renderer controls the returned pipeline directly: pause, seek, position and volume. Whether something is a video, a song or a photo comes from the DIDL class, then its MIME type, then the file extension.
- **Next track:** at end of stream, a URI queued with `SetNextAVTransportURI` plays on its own.
- **Sharing the screen with AirPlay:** a `Floor` in `src/receiver/mod.rs` holds whoever is using the receiver. Claiming it kicks the previous holder, and **Disconnect** kicks whoever has it. Every window has an owner, and `CloseVideo` only closes its owner's window, so a session that ends late can't close the next one's window.
- **Safety:** only `http(s)://` URIs are played, never local files. Event callbacks have to point back at the subscriber's own address (CVE-2020-12695).

## Testing

**Before merging or releasing, run `scripts/ci.sh`** (about two minutes). It runs everything automated, and CI runs the same script:

| check | what it covers |
|---|---|
| build, clippy (warnings are errors), `cargo test` | compiles every target; unit tests for crypto, pairing, protocols, the receiver's screen sharing, buffering, Plex request rewriting, routing, settings, window logic, the version label |
| `dlna_test` | the DLNA renderer end to end, as an Android app drives it |
| `mpris_test` | the media-controls player, on a private session bus |
| `ios_scenarios` | the AirPlay receiver driven like real iPhones and iPads (below), twice: without and with a receiver PIN |
| `window_tests` | the real video window (`src/video.rs`) in a headless compositor (below), with and without OpenGL (`GDK_DISABLE=gl`: the other sink path, taken on machines without GL) |

Receiver tests run in a private network namespace when `unshare` allows it, so they work beside a running Airway, and keep the receiver's data in a temporary directory.

**`ios_scenarios`** runs the receiver in-process with a headless stand-in for its windows (`examples/common/headless_ui.rs`, decoding with the H.264 decoder the app would pick) and drives it with a fake iOS device (`examples/common/ios.rs`). Each scenario is behaviour seen on real hardware, and checks the receiver's side (windows, titles, frames decoded and their size, sessions kept or ended):

| scenario | checks |
|---|---|
| `mirror_basic` | an iPad mirrors: a window named after it shows its screen at its size, and closes after TEARDOWN |
| `mirror_rotation` | a new codec packet mid-stream (rotation): the picture keeps decoding at the new size |
| `mirror_vanishes` | the device goes away without TEARDOWN: the window closes, and it can mirror again |
| `second_device` | another device (over `::1`) mirrors: the first one's session ends |
| `airplay_button` | Plex's AirPlay button (no mirroring): `/server-info` empty, `/reverse` 101, the video plays with its real duration from the start position, pause, seek, `playlistRemove`; the phone's session survives |
| `handover_while_mirroring` | the same while the iPad keeps mirroring: the mirror stream survives and its window comes back (the 0.20.0 regression) |
| `failed_start` | the first stream request gets junk (a Plex server starting up): the receiver reopens the stream |
| `plex_hls` | a Plex-style HLS URL: the receiver asks for direct streaming (and HEVC when it can decode it), and plays it |
| `another_airway` | another computer mirrors here, using Airway's own sender code (`UrlSession`) |
| `pin_refused` | with a PIN, a device without it or with a wrong one can't mirror |

The fake device does what iOS did where it mattered: it pair-verifies every connection, keeps mirroring during a handover, and sends SPS/PPS only in the codec packet. Its one shortcut: there's no FairPlay *sender* outside Apple devices, so it derives the expected session key with the same FairPlay code instead of producing a genuine Apple `ekey`. Every scenario was checked to fail with its bug put back; a new scenario should be too (break the code, see it fail, restore). `cargo run --example ios_scenarios -- <name>` runs the scenarios whose name contains `<name>`.

**`window_tests`** (`scripts/headless-session.sh cargo run --example window_tests`; add `env GDK_DISABLE=gl` before `cargo` for the path without OpenGL) opens the real window under a headless mutter and checks what's drawn and how it plays: a rotation (the picture's size follows, not black), an HLS stream, a server slower than the video (it pauses to buffer rather than dropping frames as late), and a stream failing before its first frame (reported, for the session to reopen).

**Release packages:** `scripts/package-smoke.sh dist <version>` after building them installs the RPM in a clean Fedora container and the .deb in a clean Ubuntu one, and runs the Flatpak bundle in its runtime: each must report exactly `airway <version>` (never `-dev`) and carry its desktop file, metainfo (listing the release), icons and firewall services.

**Release checklist:**
1. `scripts/ci.sh` passes.
2. The local build (`X.Y.Z-dev`) is tested on real devices for what changed; the fakes don't know every iOS quirk, and anything new found there becomes a scenario.
3. Build the packages (`build-rpm.sh`, `build-flatpak.sh`, `build-deb.sh`) from a clean worktree of the release tag.
4. `scripts/package-smoke.sh dist <version>` passes, then publish (`publish-flatpak-repo.sh`, the GitHub release).

Manual tools, for real devices and one-off checks:

```sh
cargo run --example receiver_harness -- 30 [PIN] &   # the receiver alone, headless (AIRWAY_HARNESS_IFACE=lo beside a running Airway)
cargo run --example fake_ipad -- 127.0.0.1 10 [PIN]  # mirror to a running Airway (or the harness); FAKE_IPAD_VIDEO=1 also hands a video over
cargo run --example route_test -- <sinkA> <sinkB>    # audio routing using two local sinks
cargo run --example cast_test -- "Living Room speaker" 15  # live Cast session to a named device
cargo run --example multizone -- "Group name"        # members of a Cast speaker group
cargo run --example cast_tls_probe -- <ip>           # just the Cast TLS handshake with a device
cargo run --example airplay_probe                    # which AirPlay speakers accept this computer
cargo run --example airplay_password_test            # password-protected AirPlay against a stand-in receiver
cargo run --example password_flag_probe              # which AirPlay devices have "Require Password" on
cargo run --example mirror_hls_test                  # the screen-mirroring stream (test pattern) decodes over HTTP
cargo run --example mirror_keepalive_test            # a kept-alive connection can't outlive a mirroring session
cargo run --example url_mirror_test -- 127.0.0.1:7000 10 [PIN]  # mirroring to an Airway receiver with real screen capture
cargo run --example window_capture_test              # frames GNOME delivers for a picked screen or window
cargo run --example window_mirror_test               # the real mirroring pipeline on a picked window, no TV
cargo run --example app_window_shot -- out.png        # renders the Airway window with sample devices (in scripts/headless-session.sh)
scripts/readme-screenshot.sh                         # remakes docs/screenshot.png, the README picture, from the same made-up devices
```
