# Airway

A tray daemon for Fedora/GNOME that does three things:

1. **Sends your desktop audio to AirPlay speakers**: Apple TVs, HomePods, AirPlay speakers and Macs.
2. **Sends your desktop audio to Chromecasts**: Chromecast, Google/Nest speakers and displays, and Cast speaker groups.
3. **Acts as an AirPlay screen-mirroring receiver.** Pick it in *Screen Mirroring* on an iPad or iPhone and the screen (with audio) appears in a window.

Pick any mix of AirPlay and Chromecast destinations for multi-room. Each one shows its AirPlay or Chromecast icon in the tray menu.

Written in Rust. The receiver is a from-scratch implementation of the AirPlay mirroring protocol, except for the FairPlay key unwrap (see [Licensing](#licensing)).

## Install

**Fedora, prebuilt (recommended):** grab the RPM from the [latest release](https://github.com/brent-holden/airway/releases/latest). It depends on [RPM Fusion](https://rpmfusion.org/Configuration) for H.264 decoding (see below), so enable that first:

```sh
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
sudo dnf install https://github.com/brent-holden/airway/releases/download/v0.4.2/airway-0.4.2-1.fc45.x86_64.rpm
```

Airway checks your firewall on startup. If something is blocked, the tray menu says so and offers **Fix firewall…**. Each release also has the source RPM, which you can rebuild for other Fedora versions with `rpmbuild --rebuild` or `mock --rebuild`.

**Flatpak (any distro):** no RPM Fusion needed. The GNOME runtime's codec extension provides H.264 and AAC, and its Intel VA-API extension provides GPU decoding.

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user https://github.com/brent-holden/airway/releases/download/v0.4.2/airway-0.4.2.flatpak
flatpak run io.github.airway.Airway
```

In the sandbox Airway uses Avahi and firewalld over D-Bus. It can't change the host firewall, so when something is blocked, **Show details…** gives a one-line command to paste into a terminal (with a **Copy command** button). Build it yourself with `packaging/build-flatpak.sh`.

**RPM from source:**

```sh
packaging/build-rpm.sh          # builds dist/airway-*.src.rpm and the binary RPM in a clean mock chroot
sudo dnf install dist/airway-0.4.2-*.x86_64.rpm
airway-firewall enable          # open the ports for your local network (uses sudo)
```

`packaging/build-rpm.sh --local` uses plain `rpmbuild` instead of mock. Building needs `rpm-build`, `mock`, `cargo-rpm-macros` and `cargo-vendor-filterer`.

**From a checkout, per-user:**

```sh
scripts/install.sh              # build, install to ~/.local, open firewall for your LAN only
scripts/install.sh --no-firewall
scripts/install.sh --uninstall
```

Then launch **Airway** from the app grid. On GNOME the tray icon needs the *AppIndicator and KStatusNotifierItem Support* extension (`gnome-shell-extension-appindicator`).

Build dependencies: `cargo`, `gcc`, `openssl-devel`, `gstreamer1-devel`, `gstreamer1-plugins-base-devel`, `gtk4-devel`.
Runtime dependencies: PipeWire (with `pipewire-pulseaudio` and `pactl`), `avahi`, `gstreamer1-plugin-gtk4`, an AAC decoder (`fdkaacdec` or `avdec_aac`), and **an H.264 decoder that supports the High profile**.

### H.264 decoder (required for mirroring)

iOS mirrors in H.264 *High* profile. Stock Fedora can't decode that: its only H.264 decoder is OpenH264, which is Baseline-only, and Fedora's Intel VA-API driver has H.264 removed. With only OpenH264 the picture is garbled, and Airway shows a warning in the tray. Fix it with RPM Fusion:

```sh
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm \
                 https://mirrors.rpmfusion.org/nonfree/fedora/rpmfusion-nonfree-release-$(rpm -E %fedora).noarch.rpm
sudo dnf swap libva-intel-media-driver intel-media-driver --allowerasing   # Intel GPU decode (vah264dec)
sudo dnf install libavcodec-freeworld gstreamer1-plugin-libav              # software fallback (avdec_h264)
```

The RPM requires `libavcodec-freeworld` (or RPM Fusion's `ffmpeg-libs`) and `gstreamer1-plugin-libav`, which gives `avdec_h264`. GPU decoding is optional but lighter. AMD GPUs need `mesa-va-drivers-freeworld` instead of the Intel driver. Airway prefers decoders in this order: `vah264dec`, `vaapih264dec`, `nvh264dec`, `avdec_h264`, then `openh264dec`. The log shows which one it picked (`video decoder: …`).

## Screen mirroring and audio to Apple TVs

Apple TVs on tvOS 27 refuse older-style AirPlay from a Linux computer, but accept a **paired** AirPlay 2 sender. Click a 🔢 Apple TV in **Send audio to** or **Mirror screen to**. The TV shows a 4-digit code (or, with **Require Password** on, Airway asks for the password), you type it in once, and Airway remembers the pairing (in `~/.config/airway/appletv-pairings.json`, readable only by you).

- **Audio** uses AirPlay 2: Airway creates a PipeWire output for the Apple TV and streams it as encrypted RTP. It works in multi-room like any other speaker.
- **Mirror screen to** opens GNOME's screen-sharing picker. Your screen (or one window) and your desktop sound go to the TV, with about 2–4 s of delay, as a live HLS stream that the Apple TV plays. Click the TV again to stop. Tested on tvOS 27.2. Modern tvOS needs the AirPlay 2 "play queue" flow (a remote-control stream plus `/command` with `insertPlayQueueItem`), following [pyatv PR #2846](https://github.com/postlund/pyatv/pull/2846).

If the Apple TV has **Require Password** on (tvOS applies it to every Apple TV in the Home), the TV shows no code: the AirPlay password *is* the pairing code. Airway sees this in the TV's advertisement and asks for the password instead of a PIN, pairs with it, and remembers both. Each new TV asks once; a password saved for one TV is never tried on another.

Pairing is HomeKit-style (SRP-6a, Ed25519, X25519, ChaCha20-Poly1305), compatible with [pyatv](https://github.com/postlund/pyatv). Tested on tvOS 27.2.1 (Apple TV 4K) and tvOS 26.6.1. Firewall: Apple TVs fetch the stream on TCP 8091 and send timing on UDP 7014 (`airway-firewall enable` allows both).

## Receiver PIN

**Settings → Receiver PIN** makes iPads and iPhones ask for a PIN (4–8 digits) before they can mirror to this computer. iOS asks for "the AirPlay code"; enter the PIN from Airway's settings. Each device is asked once and then remembered. Change the PIN or turn it off in the same place; it takes effect immediately, and changing it makes every device enter the new one.

Under the hood this is Apple's "AirPlay code" pairing (SRP-6a with the 2048-bit group, then an AES-GCM key exchange). Paired devices are remembered by key in `~/.local/share/airway/receiver-clients.json`. Senders that use AirPlay passwords instead are checked with RFC 2617 Digest.

## Password-protected AirPlay speakers

Speakers with an AirPlay password (AirPort Express, shairport-sync with a password) show 🔒 until you click them. Airway then asks for the password, checks it against the speaker, and saves it in `~/.config/airway/airplay-passwords.json` (readable only by you). From then on Airway plays to that speaker through its own password-enabled PipeWire sink, a `pw-cli` process that loads PipeWire's AirPlay module with `raop.password`. On-screen PIN verification (tvOS *device verification*) isn't supported by PipeWire's sender.

## Apple devices refusing AirPlay (403)

Apple devices on **version 27** (tvOS, HomePod and macOS 27, released September 2026) refuse older-style AirPlay (RAOP) from non-Apple senders with `403 Forbidden`, whatever their *Allow Access* setting says. PipeWire's AirPlay output speaks exactly that, so these devices show ⚠️ or 🔒 in the menu:

- **Apple TVs:** every Apple TV shows 🔢 until it's paired. Click it in either section to **pair** with the 4-digit code the TV shows (once). That one pairing covers both audio and screen mirroring over AirPlay 2, which tvOS 27 still accepts; if the TV has an AirPlay password, Airway asks for it afterwards.
- **HomePods and Macs on 27** need AirPlay 2 support for audio, which isn't in Airway yet.
- **On older versions**, 403 means the device's access setting excludes this computer. Choose *Anyone on the Same Network* (Apple TV: Settings → AirPlay and HomeKit → Allow Access; HomePod: Home app → Home Settings → Speakers & TV; Mac: System Settings → General → AirDrop & Handoff → AirPlay Receiver).

## Self-diagnosis

Airway checks for the problems that most often make AirPlay and Chromecast "just not work", and lists them at the top of the tray menu:

- **Firewall.** It reads firewalld's zone, services, ports, rich rules and policies (no root needed) and works out whether each port it needs is reachable from the right addresses. **Fix firewall…** runs `airway-firewall enable` through the standard password prompt (pkexec). **Show details…** explains each problem and gives the manual commands.
- **VPN routes.** It flags speakers that the kernel would reach through a VPN tunnel (e.g. a Tailscale subnet route covering your speakers' VLAN) instead of the LAN.
- **Speaker access.** It flags AirPlay devices that refuse this computer (see above).

## Using it

Tray menu:

Selected destinations get a 🟢 on the left (🟡 while connecting), and their AirPlay or Chromecast glyph on the right turns blue or teal. 🔢 means a PIN is needed: click it to pair an Apple TV with the code it shows (or its password, if it requires one). 🔒 means an AirPlay password is needed: click it to enter it. ⚠️ means something else is wrong; the warning at the top of the menu and **Show details…** explain what.

- **Send audio to**: tick one or more AirPlay or Chromecast destinations. Several Chromecasts play in sync. If the ones you tick make up a whole Google Home speaker group, Airway casts to the group, which Google keeps in sync itself. Any other combination is synchronised by Airway: each speaker reports its playback position every 2 seconds, Airway works out each speaker's delay, and it brings the slower ones in line by skipping MP3 frames in their feed, which makes them jump ahead without stalling. In testing, two Nest Hubs that started a second apart stayed within about 10 ms of each other. Mixing AirPlay and Chromecast can't be synced; their latencies differ by seconds. Ticking several creates a PipeWire combine-sink. *This computer* puts audio back where it was. Expect latency of about 2 s to AirPlay and 3–5 s to Chromecast; both protocols buffer by design, so this suits music better than video. If someone else starts casting to a Chromecast you're using, Airway drops it and notes why in the menu.
- **AirPlay receiver**: off by default, so nothing listens on the network until you turn it on. 🟢 means it's listening. While an iPad is mirroring, a window opens:
  - double-click, <kbd>F11</kbd> or the full-screen button (it appears when you move the mouse) toggles full screen
  - <kbd>Esc</kbd> leaves full screen; the mouse pointer hides itself in full screen
  - closing the window disconnects the iPad
- **Settings**: rename the receiver, receiver PIN, fullscreen by default, group speakers by type, remember the audio destination across restarts, start at login.

CLI: `airway speakers` lists the AirPlay and Chromecast devices on the network.

Everything above is set from the menu. A few advanced options are only in `~/.config/airway/config.json`; quit Airway before editing it:

| key | meaning |
|---|---|
| `width`, `height`, `max_fps` | display size advertised to iPads (default 1920×1080, 60 fps) |
| `latency_ms` | jitter buffer for mirrored video and audio (default 120) |

## How it works

**Audio out.** PipeWire already implements AirPlay (RAOP) sending. `module-raop-discover` creates a sink for every receiver on the network. Airway makes sure that module is loaded, lists the sinks with `pw-dump`, and routes audio with `pactl`: it sets the default sink, moves the live streams over, and loads `module-combine-sink` for multi-room.

**Chromecast** (`src/cast/`). Devices are found via `_googlecast._tcp`. Audio goes into a PipeWire null sink (`airway_cast`); GStreamer records its monitor and encodes it to MP3. The stream is served over HTTP on port 8090, only to the devices being cast to and at a random URL. A Cast v2 session (protobuf over TLS to port 8009) launches Google's Default Media Receiver and loads the stream. All Chromecasts share one encoder. Cast sockets are bound to the interface the device was discovered on, so a VPN route covering the device's subnet (e.g. a Tailscale subnet route) can't break the connection.

**Receiver** (`src/receiver/`):

| file | role |
|---|---|
| `mdns.rs` | advertises `_airplay._tcp` and `_raop._tcp` through Avahi |
| `rtsp.rs` | handles `/info`, `/pair-setup`, `/pair-verify`, `/fp-setup`, `SETUP`, `TEARDOWN`, volume, etc. |
| `pairing.rs` | legacy pairing: persistent Ed25519 identity, X25519 exchange, AES-CTR-wrapped signatures |
| `fairplay.rs` | FFI to the vendored FairPlay SAP code, which unwraps the session AES key |
| `mirror.rs` | 128-byte-framed TCP stream. Payloads are AES-CTR encrypted (key and IV are SHA-512 of the session key and `streamConnectionID`). Converts AVCC to Annex-B H.264 and feeds GStreamer |
| `audio.rs` | RTP audio with AES-CBC payloads (AAC-ELD while mirroring, ALAC or AAC for audio-only) played through GStreamer, timestamps taken from RTP |
| `ntp.rs` | the timing requests iOS expects during a session |

Video is rendered with `gtk4paintablesink` (GL when available) in a GTK4 window.

### Ports and firewall

| port | use |
|---|---|
| 7000/tcp | receiver: RTSP control |
| 7100/tcp | receiver: mirror video |
| 7011–7013/udp | receiver: timing, audio data, audio control |
| 8090/tcp | Chromecast audio stream (fetched by the Cast device) |
| 8091/tcp, 7014/udp | screen mirroring stream and timing for Apple TVs |
| 6001–6020/udp | AirPlay speakers' timing/resend replies to PipeWire's AirPlay sender |
| 5353/udp | mDNS |

`airway-firewall enable` (also run by `install.sh` and the tray's **Fix firewall…**) uses two firewalld services, `airway` (receiver) and `airway-speakers`. It allows the receiver ports **only from your current LAN's IPv4 subnet and IPv6 prefixes**, in the zone of your default-route interface. The speaker ports are allowed from private address ranges, because speakers often sit on another VLAN of the home network; Airway itself only serves the Chromecast stream to devices it's casting to. Run `airway-firewall status` to inspect the rules and `airway-firewall disable` to remove them. If you move networks, re-run `enable`.

On machines whose firewall rejects high ports by default, which includes managed builds where the stock Fedora Workstation 1025–65535 rule was removed, the iPad will *list* the receiver but fail to connect until those ports are open.

## Testing

```sh
cargo test                                        # crypto, pairing, FairPlay shapes, H.264 framing
cargo run --example fake_ipad -- 127.0.0.1 10     # end-to-end against a running Airway
cargo run --example route_test -- <sinkA> <sinkB> # audio routing using two local sinks
cargo run --example cast_test -- "Living Room speaker" 15  # live Cast session to a named device
cargo run --example airplay_probe                  # which AirPlay speakers accept this computer
cargo run --example multizone -- "Group name"      # members of a Cast speaker group
cargo run --example airplay_password_test          # password-protected AirPlay against a stand-in receiver
cargo run --example mirror_hls_test                # screen-mirroring stream (test pattern) decodes over HTTP
cargo run --example mirror_keepalive_test          # a kept-alive connection can't outlive a mirroring session
cargo run --example password_flag_probe            # which AirPlay devices advertise "Require Password"
cargo run --example fake_ipad -- 127.0.0.1 10 1234 # receiver with a PIN
```

`fake_ipad` acts like an iPad. It runs the RTSP, pairing and FairPlay handshake, does SETUP, then streams encrypted H.264 test video and AAC audio, and answers timing requests. Its one shortcut: there's no Apple FairPlay *sender* outside Apple devices, so it derives the expected session key with the same FairPlay code rather than producing a genuine Apple `ekey`.

## Troubleshooting

- **iPad doesn't list Airway**: check that `avahi-daemon` is running and that the tray shows no ⚠. Also check that the iPad and this computer are on the same subnet.
- **Video is garbled or smeared**: no High-profile H.264 decoder; see above.
- **iPad lists Airway but fails to connect**: firewall. iOS prefers IPv6, so the LAN's IPv6 prefixes must be allowed as well as IPv4 (`install.sh` does both). Run `sudo firewall-cmd --list-all-zones | grep airway`.
- **Chromecast shows "Desktop audio" but nothing plays**: the device couldn't fetch the stream. Check `airway-firewall status` for the `airway-cast` rules.
- **Logs**: `journalctl --user -t airway -f`, or run `RUST_LOG=airway=debug airway` in a terminal.

## Licensing

GPL-3.0-or-later. `native/playfair/` is the reverse-engineered FairPlay SAP implementation (GPL-3.0). `native/fairplay.c` and `native/fairplay_v2/` come from [UxPlay](https://github.com/FDH2/UxPlay) (LGPL-2.1+). Everything else is original to Airway.
