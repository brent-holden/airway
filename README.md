# Airway

A tray daemon for Fedora/GNOME that does three things:

1. **Sends your desktop audio to AirPlay speakers**: Apple TVs, HomePods, AirPlay speakers and Macs.
2. **Sends your desktop audio to Chromecasts**: Chromecast, Google/Nest speakers and displays, and Cast speaker groups.
3. **Acts as an AirPlay screen-mirroring receiver.** Pick it in *Screen Mirroring* on an iPad or iPhone and the screen (with audio) appears in a window.

Pick any mix of AirPlay and Chromecast destinations for multi-room. Each one shows its AirPlay or Chromecast icon in the tray menu.

Written in Rust. The receiver is a from-scratch implementation of the AirPlay mirroring protocol, except for the FairPlay key unwrap (see [Licensing](#licensing)).

## Install

**Fedora, prebuilt (recommended):** grab the RPM from the [latest release](https://github.com/brent-holden/airway/releases/latest):

```sh
sudo dnf install https://github.com/brent-holden/airway/releases/download/v0.1.0/airway-0.1.0-1.fc45.x86_64.rpm
airway-firewall enable          # open the ports for your local network (uses sudo)
```

For mirroring you also need a High-profile H.264 decoder (see below). Each release also has the source RPM, which you can rebuild for other Fedora versions with `rpmbuild --rebuild` or `mock --rebuild`.

**RPM from source:**

```sh
packaging/build-rpm.sh          # builds dist/airway-*.src.rpm and the binary RPM in a clean mock chroot
sudo dnf install dist/airway-0.1.0-*.x86_64.rpm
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
Runtime dependencies: PipeWire (with `pipewire-pulseaudio`), `avahi`, `avahi-tools`, `gstreamer1-plugin-gtk4`, an AAC decoder (`fdkaacdec` or `avdec_aac`), and **an H.264 decoder that supports the High profile**.

### H.264 decoder (required for mirroring)

iOS mirrors in H.264 *High* profile. Stock Fedora can't decode that: its only H.264 decoder is OpenH264, which is Baseline-only, and Fedora's Intel VA-API driver has H.264 removed. With only OpenH264 the picture is garbled, and Airway shows a warning in the tray. Fix it with RPM Fusion:

```sh
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm \
                 https://mirrors.rpmfusion.org/nonfree/fedora/rpmfusion-nonfree-release-$(rpm -E %fedora).noarch.rpm
sudo dnf swap libva-intel-media-driver intel-media-driver --allowerasing   # Intel GPU decode (vah264dec)
sudo dnf install libavcodec-freeworld gstreamer1-plugin-libav              # software fallback (avdec_h264)
```

AMD GPUs need `mesa-va-drivers-freeworld` instead of the Intel driver. Airway prefers decoders in this order: `vah264dec`, `vaapih264dec`, `nvh264dec`, `avdec_h264`, then `openh264dec`. The log shows which one it picked (`video decoder: …`).

## Using it

Tray menu:

- **Send audio to**: tick one or more AirPlay or Chromecast destinations. Ticking several creates a PipeWire combine-sink. *This computer* puts audio back where it was. Expect latency of about 2 s to AirPlay and 3–5 s to Chromecast; both protocols buffer by design, so this suits music better than video. If someone else starts casting to a Chromecast you're using, Airway drops it and notes why in the menu.
- **AirPlay receiver**: toggles the receiver. While an iPad is mirroring, a window opens:
  - double-click or <kbd>F11</kbd> toggles fullscreen
  - <kbd>Esc</kbd> leaves fullscreen
  - closing the window disconnects the iPad
- **Settings**: fullscreen by default, remember the audio destination across restarts, start at login.

CLI: `airway speakers` lists the AirPlay and Chromecast devices on the network.

Config lives in `~/.config/airway/config.json`:

| key | meaning |
|---|---|
| `receiver_name` | name shown on the iPad |
| `width`, `height`, `max_fps` | display size advertised to the sender |
| `latency_ms` | jitter buffer for mirrored video and audio |

Restart Airway after editing it.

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
| 7000/tcp | RTSP control |
| 7100/tcp | mirror video |
| 6000–6001/udp | audio |
| 7011/udp | timing |
| 8090/tcp | Chromecast audio stream (fetched by the Cast device) |
| 5353/udp | mDNS |

`airway-firewall enable` (also run by `install.sh`) uses two firewalld services, `airway` and `airway-cast`. It allows the receiver ports **only from your current LAN's IPv4 subnet and IPv6 prefixes**, in the zone of your default-route interface. The Chromecast stream port is allowed from private address ranges, because Cast devices often sit on another VLAN of the home network; Airway itself only serves the stream to devices it's casting to. Run `airway-firewall status` to inspect the rules and `airway-firewall disable` to remove them. If you move networks, re-run `enable`.

On machines whose firewall rejects high ports by default, which includes managed builds where the stock Fedora Workstation 1025–65535 rule was removed, the iPad will *list* the receiver but fail to connect until those ports are open.

## Testing

```sh
cargo test                                        # crypto, pairing, FairPlay shapes, H.264 framing
cargo run --example fake_ipad -- 127.0.0.1 10     # end-to-end against a running Airway
cargo run --example route_test -- <sinkA> <sinkB> # audio routing using two local sinks
cargo run --example cast_test -- "Living Room speaker" 15  # live Cast session to a named device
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
