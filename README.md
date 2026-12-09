# Airway

A tray app for Fedora/GNOME that connects your Linux desktop to the AirPlay and Chromecast devices in your home.

- **Play desktop audio** on AirPlay speakers, Apple TVs and Chromecasts, one at a time or several at once.
- **Mirror your screen to an Apple TV**, with sound.
- **Receive AirPlay screen mirroring** from an iPad or iPhone, in a window on your desktop.

Airway is written in Rust. The AirPlay receiver is a from-scratch implementation of the protocol, apart from the FairPlay key unwrap (see [Licensing](#licensing)).

**Contents:** [Install](#install) · [Using Airway](#using-airway) · [Apple TVs](#apple-tvs) · [Troubleshooting](#troubleshooting) · [Reference](#reference) · [Development](#development) · [Licensing](#licensing)

## Install

### Flatpak (recommended, any distribution)

The easiest way to get everything working: the Flatpak brings its own video codecs (H.264, AAC, Intel GPU decoding), so there's nothing else to install, and it's the same on every distribution. To update, install the new release's `.flatpak` the same way.

**On Ubuntu and Debian**, install Flatpak first (Fedora already has it):

```sh
sudo apt install flatpak
```

Then, on any distribution:

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user https://github.com/brent-holden/airway/releases/download/v0.5.1/airway-0.5.1.flatpak
flatpak run io.github.brent_holden.Airway
```

**Upgrading from a Flatpak older than 0.4.2:** the app ID changed from `io.github.airway.Airway`. Copy your settings and pairings across, then remove the old app:

```sh
mkdir -p ~/.var/app/io.github.brent_holden.Airway
cp -a ~/.var/app/io.github.airway.Airway/{config,data} ~/.var/app/io.github.brent_holden.Airway/
flatpak uninstall --user io.github.airway.Airway
```

The sandboxed app can't change your firewall itself. **❗ Fix firewall…** opens a window with a command to paste into a terminal, with a **Copy command** button. The same command works with firewalld (Fedora) and ufw (Ubuntu, Debian).

On Ubuntu, Airway can't see ufw's rules from its sandbox, so it shows *⚠️ The firewall (ufw) may block Airway* until an Apple TV or Chromecast has actually streamed from your computer. ufw is off by default on Ubuntu; if you haven't turned it on, there's nothing to do.

### Fedora RPM

If you prefer a native package on Fedora:

```sh
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm   # recommended
sudo dnf install https://github.com/brent-holden/airway/releases/download/v0.5.1/airway-0.5.1-1.fc45.x86_64.rpm
```

**Enable [RPM Fusion](https://rpmfusion.org/Configuration) first (the first line) if you want screen mirroring.** Airway installs and plays audio without it, but Fedora's own video codecs aren't good enough for mirroring:

- **Mirroring from an iPad** shows a garbled picture. iOS sends H.264 High profile, which Fedora can't decode.
- **Mirroring to an Apple TV** works, but falls back to a slower, lower-quality software encoder that uses more CPU.

With RPM Fusion enabled, installing Airway pulls in the right codecs automatically. If you add RPM Fusion later, run `sudo dnf install libavcodec-freeworld gstreamer1-plugins-ugly`. See [Video codecs](#video-codecs) for GPU acceleration.

### First run

1. Launch **Airway** from the app grid.
2. On GNOME, the tray icon needs the *AppIndicator and KStatusNotifierItem Support* extension (`gnome-shell-extension-appindicator`).
3. Airway checks your firewall at startup. If anything is blocked, the top of the tray menu says so and offers **Fix firewall…**.

Other ways to install (from source, per-user, other Fedora versions) are under [Development](#development).

### Uninstalling

- **Flatpak:** Flatpak apps can't clean up the host firewall, so if you opened ports with the command from **❗ Fix firewall…**, remove them first, then the app and its data:

  ```sh
  sudo bash ~/.var/app/io.github.brent_holden.Airway/data/airway/airway-firewall disable
  flatpak uninstall --user --delete-data io.github.brent_holden.Airway
  ```
- **RPM:** `sudo dnf remove airway` also removes Airway's firewall rules.

Settings (pairings, passwords, receiver identity) for the RPM stay in `~/.config/airway` and `~/.local/share/airway`; delete those folders for a clean slate.

## Using Airway

Everything happens in the tray menu.

### What the icons mean

| icon | meaning |
|---|---|
| 🟢 | selected and working (for the receiver: listening) |
| 🟡 | connecting (for screen mirroring: until the TV has fetched the stream and started playing) |
| 🔴 | the last attempt failed; the reason is at the top of the menu, and clicking tries again |
| 🔢 | an Apple TV that hasn't been paired yet; click it, and type in the code the TV shows |
| 🔒 | needs an AirPlay password: a password-protected speaker, or an Apple TV with *Require Password* that hasn't been paired yet; click it to enter the password |
| 🛑 | at the top of the menu: the firewall blocks something; **Fix firewall…** opens the ports |
| ⚠️ | something else is wrong; the warning at the top of the menu and **Show details…** explain what |

Each destination also shows an AirPlay or Chromecast glyph on the right, which lights up when it's in use.

### Send audio to

Tick one or more destinations to play your desktop audio there. Tick **This computer** to bring it back.

- **Mix and match.** Any combination of AirPlay and Chromecast destinations works for multi-room.
- **Chromecasts stay in sync.** If your selection matches a Google Home speaker group, Airway casts to the group and Google keeps it in sync. For any other combination Airway keeps the speakers aligned itself, to within about 10 ms in testing.
- **AirPlay and Chromecast together can't be synced.** Their delays differ by seconds.
- **Expect some delay:** about 2 s to AirPlay and 3–5 s to Chromecast. Both protocols buffer by design, so this suits music better than video.

### Mirror screen to

Pick an Apple TV to send your screen, or a single window, to it along with your desktop sound. GNOME's sharing dialog asks what to share each time. There's a 2–4 s delay. Click the TV again to stop. See [Apple TVs](#apple-tvs) for first-time pairing.

### AirPlay receiver

Turn it on to let iPads and iPhones mirror to this computer: pick **Airway** under *Screen Mirroring* on the device. It's off by default, so nothing listens on the network until you turn it on.

While a device is mirroring, a window shows its screen:

- double-click, <kbd>F11</kbd> or the full-screen button toggles full screen; <kbd>Esc</kbd> leaves it
- closing the window disconnects the device

**Receiver PIN.** *Settings → Receiver PIN* makes iPads and iPhones enter a PIN (4–8 digits) before they can connect; iOS calls it "the AirPlay code". Each device asks once and is then remembered. Changing the PIN makes every device enter the new one.

### Settings

Rename the receiver, set the receiver PIN, open mirroring full screen, group destinations by type (by default they're one alphabetical list), remember the audio destination across restarts, start at login.

### Password-protected speakers

Speakers with an AirPlay password (an AirPort Express, or shairport-sync with a password) show 🔒. Click one, enter the password, and Airway checks it and remembers it.

## Apple TVs

Apple TVs on tvOS 27 refuse the older AirPlay protocol that Linux audio uses, but they accept a **paired** sender. Airway pairs once per Apple TV, and that pairing covers both audio and screen mirroring.

**To pair,** click an unpaired Apple TV (🔢 or 🔒) in either *Send audio to* or *Mirror screen to*:

- **Normally** the TV shows a 4-digit code. Type it into the window Airway opens.
- **If the Apple TV has *Require Password* on,** it shows no code: its AirPlay password *is* the pairing code, and Airway asks for the password instead. tvOS applies this setting to every Apple TV in the Home. Airway asks once per TV and never tries one TV's password on another.

After that, the Apple TV works like any other destination, including in multi-room audio.

Tested on tvOS 27.2.1 and 26.6.1, on four generations of Apple TV 4K.

## Troubleshooting

Airway checks for the most common problems itself and lists them at the top of the tray menu: firewall rules, VPN routes that would carry speaker traffic away from your LAN, and devices that refuse this computer. Start there, and use **Show details…** for an explanation.

| problem | what to do |
|---|---|
| An Apple device shows ⚠️ and its details say *403 Forbidden* | Devices on version 27 (tvOS, HomePod, macOS) refuse older-style AirPlay from non-Apple senders, whatever their *Allow Access* setting. Apple TVs work once paired (click them). HomePods and Macs on 27 need AirPlay 2 audio, which Airway doesn't support yet. On older versions, set *Allow Access* to *Anyone on the Same Network*. |
| 🛑 *Firewall blocks…* at the top of the menu | Click **❗ Fix firewall…**, or run `airway-firewall enable`. |
| ⚠️ *The firewall (ufw) may block Airway* | Airway can't read ufw's rules. If you've turned ufw on, click **❗ Fix firewall…**. The warning clears once a TV or Chromecast has streamed from this computer. |
| Mirrored video from an iPad is garbled or smeared | There's no High-profile H.264 decoder. Enable RPM Fusion and install `libavcodec-freeworld`; see [Video codecs](#video-codecs). |
| The iPad lists Airway but won't connect | Usually the firewall. iOS prefers IPv6, so your LAN's IPv6 prefixes must be allowed as well as IPv4 (`airway-firewall enable` does both). |
| The iPad doesn't list Airway at all | Check that the receiver is on (🟢), that `avahi-daemon` is running, and that the iPad is on the same network. |
| A Chromecast shows "Desktop audio" but nothing plays | It couldn't fetch the stream: check `airway-firewall status`. |
| An Apple TV says "too many attempts" while pairing | It's paused pairing after unfinished attempts. Wait a minute or two and try again. |

**Logs:** `journalctl --user -t airway -f`, or run `RUST_LOG=airway=debug airway` in a terminal.

## Reference

### Files

| file | contents |
|---|---|
| `~/.config/airway/config.json` | settings |
| `~/.config/airway/appletv-pairings.json` | Apple TV pairings (readable only by you) |
| `~/.config/airway/airplay-passwords.json` | AirPlay passwords (readable only by you) |
| `~/.local/share/airway/receiver-clients.json` | iPads and iPhones allowed past the receiver PIN |

A few advanced options exist only in `config.json`. Quit Airway before editing it.

| key | meaning |
|---|---|
| `width`, `height`, `max_fps` | display size offered to iPads (default 1920×1080, 60 fps) |
| `latency_ms` | jitter buffer for received video and audio (default 120) |

### Command line

`airway speakers` lists the AirPlay and Chromecast devices on the network.

### Ports and firewall

| port | use |
|---|---|
| 7000/tcp, 7100/tcp | receiver: control and mirrored video |
| 7011–7013/udp | receiver: timing, audio data, audio control |
| 8090/tcp | Chromecast audio stream (fetched by the Cast device) |
| 8091/tcp, 7014/udp | screen mirroring stream and timing for Apple TVs |
| 6001–6020/udp | AirPlay speakers' replies to the audio sender |
| 5353/udp | mDNS |

`airway-firewall enable` (also run by **Fix firewall…** and `install.sh`) uses firewalld when it's running, otherwise ufw.

**ufw** (Ubuntu, Debian): it adds `ufw allow` rules with the comment `airway`. The receiver ports are allowed only from your LAN's IPv4 subnet and IPv6 prefixes, and the other ports from private address ranges. This works whether ufw is on or off. `disable` removes exactly those rules.

**firewalld** (Fedora): it adds two firewalld services in the zone of your default-route interface:

- **`airway`** (receiver ports), allowed **only from your current LAN's IPv4 subnet and IPv6 prefixes**.
- **`airway-speakers`** (everything else), allowed from private address ranges, because speakers often sit on another VLAN. Airway only serves its streams to the devices it's playing to.

`airway-firewall status` shows the rules and `airway-firewall disable` removes them. Re-run `enable` if you move networks. On managed machines where the stock Fedora Workstation rule for ports 1025–65535 was removed, the iPad will *list* the receiver but can't connect until these ports are open.

### Video codecs

Screen mirroring needs H.264 in both directions, and stock Fedora's support is limited: its OpenH264 handles only the Baseline profile, and its Intel VA-API driver has H.264 removed. RPM Fusion fills the gaps. The RPM *recommends* these packages, so dnf installs them automatically when RPM Fusion is enabled:

| package (RPM Fusion) | what it's for | without it |
|---|---|---|
| `libavcodec-freeworld` | decoding an iPad's mirrored screen (`avdec_h264`) | garbled picture, and a warning in the tray |
| `gstreamer1-plugins-ugly` | encoding your screen for an Apple TV (`x264enc`) | Fedora's OpenH264 encoder: slower, lower quality |

GPU encoding and decoding are faster still and use far less CPU. They need RPM Fusion's nonfree repository:

```sh
sudo dnf install https://mirrors.rpmfusion.org/nonfree/fedora/rpmfusion-nonfree-release-$(rpm -E %fedora).noarch.rpm
sudo dnf swap libva-intel-media-driver intel-media-driver --allowerasing   # Intel
sudo dnf swap mesa-va-drivers mesa-va-drivers-freeworld --allowerasing     # AMD
```

For decoding, Airway prefers `vah264dec`, then `vaapih264dec`, `nvh264dec`, `avdec_h264` and finally `openh264dec`; the log says which it picked (`video decoder: …`). For encoding it prefers `vah264enc`, then `x264enc`, then `openh264enc`. The Flatpak includes all of these and needs nothing extra.

## Development

### Building and installing

| method | command |
|---|---|
| Per-user install from a checkout (opens the firewall for your LAN) | `scripts/install.sh` (`--no-firewall`, `--uninstall`) |
| SRPM and RPM in a clean mock chroot | `packaging/build-rpm.sh` (output in `dist/`; `--local` uses plain `rpmbuild`) |
| Flatpak bundle | `packaging/build-flatpak.sh` |
| Rebuild the release SRPM for another Fedora version | `mock --rebuild airway-*.src.rpm` |

- **Build dependencies:** `cargo`, `gcc`, `openssl-devel`, `gstreamer1-devel`, `gstreamer1-plugins-base-devel`, `gtk4-devel`. Packaging also needs `rpm-build`, `mock`, `cargo-rpm-macros` and `cargo-vendor-filterer`.
- **Runtime dependencies:** PipeWire with `pipewire-pulseaudio` and `pactl`, `avahi`, `gstreamer1-plugin-gtk4`, an AAC decoder (`fdkaacdec` or `avdec_aac`), and an H.264 High-profile decoder (see above).

### How it works

**Audio to AirPlay speakers.** PipeWire's `module-raop-discover` creates a sink for every AirPlay receiver. Airway lists them with `pw-dump` and routes audio with `pactl`: it sets the default sink, moves running streams over, and loads `module-combine-sink` for multi-room. Speakers with a password get their own sink, a `pw-cli` process that loads PipeWire's AirPlay module with `raop.password`.

**Apple TVs** (`src/airplay_video/`):

- **Pairing:** HomeKit-style (SRP-6a, Ed25519, X25519, ChaCha20-Poly1305), compatible with [pyatv](https://github.com/postlund/pyatv). Whether a TV needs its password as the pairing code comes from status flag `0x80` in its `/info`.
- **Audio:** AirPlay 2 realtime audio. Each TV gets a PipeWire null sink, whose monitor is streamed as ChaCha20-encrypted RTP.
- **Screen mirroring:** the screen or window is captured through the xdg-desktop-portal ScreenCast API, encoded to H.264 and AAC, and served as live HLS on port 8091. The TV is told to play it with the AirPlay 2 "play queue" flow that modern tvOS needs (a remote-control stream plus `/command` with `insertPlayQueueItem`), following [pyatv PR #2846](https://github.com/postlund/pyatv/pull/2846).
- **Window sharing:** GNOME sends a shared window inside a display-sized frame, with the window's rectangle as crop metadata. With fractional scaling that rectangle is at the monitor scale while the frame is drawn at the next whole scale, so Airway corrects it (by `ceil(scale) / scale`) and crops with `videocrop`.
- **Stalls:** Airway never pauses the TV, so if the TV reports *paused* after playback started, Airway asks it to play again.
- **Require Password:** the TV's Digest challenges are answered with the saved password.

**Chromecast** (`src/cast/`). Devices are found via `_googlecast._tcp`. Audio goes to a PipeWire null sink (`airway_cast`), which GStreamer encodes to MP3. The stream is served over HTTP on port 8090, at a random URL and only to the devices being cast to. A Cast v2 session (protobuf over TLS, port 8009) launches Google's Default Media Receiver and loads the stream.

- **Sync:** for speakers that aren't a Google Home group, each one reports its playback position every 2 s, and Airway skips MP3 frames in the feeds of speakers that are ahead.
- **VPN routes:** Cast sockets are bound to the interface the device was found on, so a VPN route covering the device's subnet can't break the connection.

**Receiver** (`src/receiver/`):

| file | role |
|---|---|
| `mdns.rs` | advertises `_airplay._tcp` and `_raop._tcp` through Avahi |
| `rtsp.rs` | `/info`, `/pair-setup`, `/pair-verify`, `/fp-setup`, `SETUP`, `TEARDOWN`, volume, etc.; RFC 2617 Digest for senders that use a password instead of the PIN |
| `pairing.rs` | legacy pairing: persistent Ed25519 identity, X25519 exchange, AES-CTR-wrapped signatures |
| `pin_pairing.rs` | receiver PIN: Apple's "AirPlay code" pairing (SRP-6a 2048-bit, then an AES-GCM key exchange) |
| `fairplay.rs` | FFI to the vendored FairPlay SAP code, which unwraps the session AES key |
| `mirror.rs` | the 128-byte-framed, AES-CTR-encrypted video stream; converts AVCC to Annex-B H.264 for GStreamer |
| `audio.rs` | RTP audio with AES-CBC payloads (AAC-ELD while mirroring, ALAC or AAC for audio-only) |
| `ntp.rs` | the timing requests iOS expects during a session |

Video is rendered with `gtk4paintablesink` (GL when available) in a GTK4 window.

### Testing

```sh
cargo test                                         # crypto, pairing, FairPlay shapes, H.264 framing
cargo run --example fake_ipad -- 127.0.0.1 10      # end-to-end against a running Airway
cargo run --example fake_ipad -- 127.0.0.1 10 1234 # ... with a receiver PIN
cargo run --example route_test -- <sinkA> <sinkB>  # audio routing using two local sinks
cargo run --example cast_test -- "Living Room speaker" 15  # live Cast session to a named device
cargo run --example multizone -- "Group name"      # members of a Cast speaker group
cargo run --example airplay_probe                  # which AirPlay speakers accept this computer
cargo run --example airplay_password_test          # password-protected AirPlay against a stand-in receiver
cargo run --example password_flag_probe            # which AirPlay devices have "Require Password" on
cargo run --example mirror_hls_test                # the screen-mirroring stream (test pattern) decodes over HTTP
cargo run --example mirror_keepalive_test          # a kept-alive connection can't outlive a mirroring session
cargo run --example window_capture_test            # frames GNOME delivers for a picked screen or window
cargo run --example window_mirror_test             # the real mirroring pipeline on a picked window, no TV
```

`fake_ipad` acts like an iPad: it runs the RTSP, pairing and FairPlay handshake, does SETUP, streams encrypted H.264 test video and AAC audio, and answers timing requests. Its one shortcut: there's no FairPlay *sender* outside Apple devices, so it derives the expected session key with the same FairPlay code instead of producing a genuine Apple `ekey`.

## Licensing

GPL-3.0-or-later. `native/playfair/` is the reverse-engineered FairPlay SAP implementation (GPL-3.0). `native/fairplay.c` and `native/fairplay_v2/` come from [UxPlay](https://github.com/FDH2/UxPlay) (LGPL-2.1+). Everything else is original to Airway.
