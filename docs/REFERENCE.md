# Airway reference

Details behind the [README](../README.md): where Airway keeps its data, the ports it uses, how it sets up the firewall, and which video codecs it relies on.

## Files

| file | contents |
|---|---|
| `~/.config/airway/config.json` | settings |
| `~/.config/airway/window.json` | the mirror window's size and the monitor it last went full screen on |
| `~/.config/airway/appletv-pairings.json` | Apple TV pairings (readable only by you) |
| `~/.config/airway/airplay-passwords.json` | AirPlay passwords (readable only by you) |
| `~/.local/share/airway/receiver-clients.json` | iPads and iPhones allowed past the receiver PIN |
| `~/.local/share/airway/receiver-allowed.json` | devices you chose **Always allow** for |
| `~/.local/share/airway/dlna-uuid` | the receiver's DLNA device id, so Android apps recognise it after a restart |

A few advanced options exist only in `config.json`. Quit Airway before editing it.

| key | meaning |
|---|---|
| `width`, `height`, `max_fps` | display size offered to iPads (default 1920×1080, 60 fps) |
| `volumes` | each speaker's remembered volume, by device id (edit or delete entries to reset) |
| `latency_ms` | jitter buffer for received video and audio (default 120) |

## Command line

`airway speakers` lists the AirPlay and Chromecast devices on the network.

For detailed logs, turn on **Settings → Detailed Logging**: Airway logs its debug messages too, and copies everything to `~/.cache/airway/airway-debug.log` (Flatpak: `~/.var/app/io.github.brent_holden.Airway/cache/airway/airway-debug.log`), started fresh each time and capped at 50 MB. Setting `RUST_LOG` (e.g. `RUST_LOG=airway=debug`) takes precedence over the setting.

## Ports and firewall

| port | use |
|---|---|
| 7000/tcp, 7100/tcp | receiver: control and mirrored video |
| 7011–7013/udp | receiver: timing, audio data, audio control |
| 7200/tcp, 1900/udp | receiver: DLNA control and discovery (SSDP), for Android apps |
| 8090/tcp | Chromecast audio stream (fetched by the Cast device) |
| 8091/tcp, 7014/udp | screen mirroring stream and timing for Apple TVs |
| 6001–6020/udp | AirPlay speakers' replies to the audio sender |
| 5353/udp | mDNS |

`airway-firewall enable` (also run by **Fix Firewall…** and `install.sh`) uses firewalld when it's running, otherwise ufw.

The Flatpak can't change the host firewall from its sandbox. Its **Fix Firewall…** saves a copy of this script in its data folder and shows the command to run it with `sudo`, with a **Copy command** button. It finds out which firewall the host uses from the host's `os-release`: Ubuntu and Debian mean ufw. ufw's rules can only be read as root, so on ufw systems Airway shows *may block* until a TV or Chromecast has streamed from the computer.

**ufw** (Ubuntu, Debian): it adds `ufw allow` rules with the comment `airway`. The receiver ports are allowed only from your LAN's IPv4 subnet and IPv6 prefixes, and the other ports from private address ranges. This works whether ufw is on or off. `disable` removes exactly those rules.

**firewalld** (Fedora): it adds two firewalld services in the zone of your default-route interface:

- **`airway`** (receiver ports), allowed **only from your current LAN's IPv4 subnet and IPv6 prefixes**.
- **`airway-speakers`** (everything else), allowed from private address ranges, because speakers often sit on another VLAN. Airway only serves its streams to the devices it's playing to.

`airway-firewall enable IFACE` sets up the network on IFACE instead of the default route's; Airway passes the network chosen in its settings. `airway-firewall status` shows the rules and `airway-firewall disable` removes them. Re-run `enable` if you move networks. On managed machines where the stock Fedora Workstation rule for ports 1025–65535 was removed, the iPad will *list* the receiver but can't connect until these ports are open.

## Video codecs

Screen mirroring needs H.264 in both directions, and stock Fedora's support is limited: its OpenH264 handles only the Baseline profile, and its Intel VA-API driver has H.264 removed. RPM Fusion fills the gaps. The RPM *recommends* these packages, so dnf installs them automatically when RPM Fusion is enabled:

| package (RPM Fusion) | what it's for | without it |
|---|---|---|
| `libavcodec-freeworld` | decoding an iPad's mirrored screen (`avdec_h264`) | garbled picture, and a warning in the window |
| `gstreamer1-plugins-ugly` | encoding your screen for an Apple TV (`x264enc`) | Fedora's OpenH264 encoder: slower, lower quality |

GPU encoding and decoding are faster still and use far less CPU. They need RPM Fusion's nonfree repository:

```sh
sudo dnf install https://mirrors.rpmfusion.org/nonfree/fedora/rpmfusion-nonfree-release-$(rpm -E %fedora).noarch.rpm
sudo dnf swap libva-intel-media-driver intel-media-driver --allowerasing   # Intel
sudo dnf swap mesa-va-drivers mesa-va-drivers-freeworld --allowerasing     # AMD
```

For decoding, Airway prefers `vah264dec`, then `vaapih264dec`, `nvh264dec`, `avdec_h264` and finally `openh264dec`; the log says which it picked (`video decoder: …`). For encoding it prefers `vah264enc`, then `x264enc`, then `openh264enc`. The Flatpak includes all of these and needs nothing extra.
