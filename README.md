# Airway

AirPlay and Chromecast for your Linux desktop. Airway is a tray app that lets you:

- **play your desktop audio** on AirPlay speakers, Apple TVs and Chromecasts, one at a time or several at once;
- **mirror your screen**, or a single window, **to an Apple TV or another computer running Airway**, with sound;
- **show an iPad or iPhone's screen** on your computer.

Tested with Apple TVs on tvOS 26 and 27, and iOS 27.

## Install

### Flatpak (recommended)

The Flatpak works on any distribution and brings its own video codecs, so there's nothing else to install. On Ubuntu or Debian, first run `sudo apt install flatpak`.

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
wget https://github.com/brent-holden/airway/releases/download/v0.7/airway-0.7.1.flatpak
flatpak install --user airway-0.7.1.flatpak
```

Flatpak can't install a bundle straight from a URL, so it's downloaded first. To update, do the same with the new release.

### Fedora RPM

```sh
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
sudo dnf install https://github.com/brent-holden/airway/releases/download/v0.7/airway-0.7.1-1.fc45.x86_64.rpm
```

The first line enables [RPM Fusion](https://rpmfusion.org/Configuration), which screen mirroring needs for its video codecs. Audio works without it.

### Ubuntu package

For Ubuntu 26.04 LTS and 26.10:

```sh
wget https://github.com/brent-holden/airway/releases/download/v0.7/airway_0.7.1-1~ubuntu26.04_amd64.deb
sudo apt install ./airway_0.7.1-1~ubuntu26.04_amd64.deb
```

Ubuntu's own codecs cover screen mirroring, so there's nothing else to add.

### First run

1. Launch **Airway** from the app grid. On GNOME, the tray icon needs the *AppIndicator and KStatusNotifierItem Support* extension (`gnome-shell-extension-appindicator`).
2. If the top of the tray menu shows 🛑 or ⚠️ warnings about the firewall, click **❗ Fix firewall…**. The RPM fixes it after asking for your password; the Flatpak shows a command to paste into a terminal.

## Using Airway

Everything happens in the tray menu.

| icon | meaning |
|---|---|
| 🟢 | working (for the receiver: listening) |
| 🟡 | connecting |
| 🔴 | the last attempt failed; the menu says why, and clicking tries again |
| 🔢 | an Apple TV to pair: click it and type the code the TV shows |
| 🔒 | needs a password: click it to enter it |
| 🛑 | the firewall blocks something: click **❗ Fix firewall…** |
| ⚠️ | something else needs attention: see **Show details…** |

**Send audio to.** Tick one or more speakers to play your desktop audio there, and **This computer** to bring it back. Chromecasts play in sync with each other; AirPlay and Chromecast together can't be synced. Expect about 2 s of delay to AirPlay and 3–5 s to Chromecast, so it suits music better than video.

**Mirror screen to.** Pick an Apple TV, or another computer running Airway with its receiver on, then choose your screen or a window in GNOME's sharing dialog. Your desktop sound goes with it. Click it again to stop. If the other computer has a receiver PIN, Airway asks for it once.

**AirPlay receiver.** Turn it on, then pick **Airway** under *Screen Mirroring* on your iPad or iPhone. Its screen appears in a window: double-click or press <kbd>F11</kbd> for full screen. To require a code, set **Settings → Receiver PIN**.

**Settings** also let you rename the receiver, group devices by type, remember where audio was playing, and start Airway at login. The device list refreshes itself every 30 seconds; **Refresh devices** does it straight away.

### Apple TVs

The first time you use an Apple TV, Airway pairs with it; one pairing covers audio and mirroring.

- **🔢** The TV shows a 4-digit code. Type it in.
- **🔒** The TV has *Require Password* on, so it shows no code: enter its AirPlay password instead.

## Troubleshooting

Airway checks for common problems itself and lists them at the top of the tray menu; **Show details…** explains each one.

| problem | what to do |
|---|---|
| 🛑 *Firewall blocks…* | Click **❗ Fix firewall…**. Re-run it if you move to another network. |
| No speakers or TVs show up | Usually the firewall blocking Bonjour (mDNS); the top of the menu says if so, and **❗ Fix firewall…** opens it. Devices appear within 30 seconds of it opening. Otherwise, check that this computer is on the same network as your devices (not a guest Wi-Fi). |
| ⚠️ *The firewall (ufw) may block Airway* (Ubuntu) | Airway can't read ufw's rules. If you've turned ufw on, click **❗ Fix firewall…**. The warning clears once a TV or Chromecast has streamed from your computer. |
| An Apple device says *403 Forbidden* | Apple devices on version 27 only accept paired senders. Apple TVs work once paired (click them); HomePods and Macs on 27 aren't supported yet. On older versions, set *Allow Access* to *Anyone on the Same Network*. |
| An iPad's mirrored screen is garbled | The RPM needs RPM Fusion's H.264 decoder: `sudo dnf install libavcodec-freeworld`. |
| The iPad doesn't list Airway | Check that the receiver is on (🟢) and the iPad is on the same network. |
| An Apple TV says "too many attempts" | Wait a minute or two and try pairing again. |
| Mirroring to another computer fails with a timeout | Its firewall blocks the receiver: on that computer, click **❗ Fix firewall…** in Airway. |

**Logs:** `journalctl --user -t airway -f`.

## Uninstalling

- **Flatpak:** if you opened the firewall with its command, close it first:

  ```sh
  sudo bash ~/.var/app/io.github.brent_holden.Airway/data/airway/airway-firewall disable
  flatpak uninstall --user --delete-data io.github.brent_holden.Airway
  ```
- **RPM:** `sudo dnf remove airway`; **Ubuntu package:** `sudo apt remove airway`. Either also removes Airway's firewall rules. Your settings stay in `~/.config/airway` and `~/.local/share/airway`.

## More

- [Reference](docs/REFERENCE.md): files, config options, ports, firewall rules, video codecs.
- [Development](docs/DEVELOPMENT.md): building, packaging, how Airway works, testing.

## License

GPL-3.0-or-later. The AirPlay receiver is written from scratch, apart from FairPlay key decryption: `native/playfair/` (GPL-3.0) and `native/fairplay.c` and `native/fairplay_v2/` from [UxPlay](https://github.com/FDH2/UxPlay) (LGPL-2.1+).
