# Airway

AirPlay and Chromecast for your Linux desktop. Airway is an app that lets you:

- **play your desktop audio** on AirPlay speakers, Apple TVs and Chromecasts, one at a time or several at once;
- **mirror your screen**, or a single window, **to an Apple TV or another computer running Airway**, with sound;
- **show an iPad or iPhone's screen** on your computer, and **play videos from iPhone and iPad apps** such as Plex;
- **play videos, music and photos from Android apps** on your computer, over DLNA.

Tested with Apple TVs on tvOS 26 and 27, and iOS 27.

<p align="center"><img src="docs/screenshot.png" width="600" alt="The Airway window: desktop audio playing on a Kitchen AirPlay speaker and a Nest Hub, a Living Room Apple TV ready to mirror to, and the receiver playing a video from an Android app"></p>

## Install

### Flatpak (recommended)

The Flatpak works on any distribution and brings its own video codecs, so there's nothing else to install. On Ubuntu or Debian, first run `sudo apt install flatpak`.

```sh
flatpak install --user https://brent-holden.github.io/airway/airway.flatpakref
```

This installs from Airway's own Flatpak repository (signed, hosted on GitHub Pages), so updates arrive with `flatpak update` and in GNOME Software. It also adds Flathub, for the GNOME runtime Airway runs on.

Each release also has a single-file bundle (`airway-X.Y.Z.flatpak`) on the [releases page](https://github.com/brent-holden/airway/releases), which can be installed with `flatpak install --user <file>`, but it doesn't update itself.

### Fedora RPM

```sh
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
sudo dnf install https://github.com/brent-holden/airway/releases/download/v0.20/airway-0.20.2-1.fc45.x86_64.rpm
```

The first line enables [RPM Fusion](https://rpmfusion.org/Configuration), which screen mirroring needs for its video codecs. Audio works without it.

### Ubuntu package

For Ubuntu 26.04 LTS and 26.10:

```sh
wget https://github.com/brent-holden/airway/releases/download/v0.20/airway_0.20.2-1ubuntu26.04_amd64.deb
sudo apt install ./airway_0.20.2-1ubuntu26.04_amd64.deb
```

Ubuntu's own codecs cover screen mirroring, so there's nothing else to add.

### First run

1. Launch **Airway** from the app grid. Its window opens.
2. If a bar across the top of the window says the firewall blocks something, click **Fix Firewall…** in it. The RPM fixes it after asking for your password; the Flatpak shows a command to paste into a terminal.

## Using Airway

Everything is in the Airway window: the **Devices** page has your speakers, screens to mirror to and the receiver; the **Settings** page has the rest. Problems show in a bar across the top, with the fix.

- **Closing the window** leaves Airway running in the background, still playing and receiving; open it again from the app grid. To quit, use **Quit** in the window's menu (☰). To have closing the window quit Airway instead, turn off **Settings → Keep Running When Closed**.
- **Starting.** Airway opens this window when it starts. Turn on **Settings → Start in the Tray** to have it start without the window instead, including at login with **Start Airway at Login**; click the tray icon or launch Airway again to open the window.
- **Tray icon** (optional): on GNOME with the *AppIndicator and KStatusNotifierItem Support* extension (`gnome-shell-extension-appindicator`), Airway also shows an icon in the top bar. It changes while audio or a screen is being sent; click it to open the window. Its menu has **Devices** and **Settings** (which open the window on that page), **Refresh Devices**, **About** and **Quit**.

Under each device, the window says what it's doing:

| it says | meaning |
|---|---|
| *Playing* (with a ✓) or *Mirroring* | working |
| *Connecting…* or *Starting…* (with a spinner) | on its way; the row ignores clicks until it's done |
| *Dropped out. Reconnecting…* | it stopped by itself; Airway is trying again (click it to stop that) |
| *Didn't work. Click to try again* | the last attempt failed; the reason is shown under the list |
| *Click to pair: type the code the TV shows* | an Apple TV to pair (see [Apple TVs](#apple-tvs)) |
| *Click to enter its password* | it needs its AirPlay password |
| *Refused: …* | the device turned this computer away (see [Troubleshooting](#troubleshooting)) |

Problems (a firewall blocking something, for example) show in a bar across the top, with **Fix Firewall…** or **Details…**.

**Send audio to.** Click one or more speakers to play your desktop audio there, and **This Computer** to bring it back. Each speaker you're sending to has its own volume slider, and Airway remembers each speaker's volume for next time; your keyboard's volume keys change the volume of everything you're sending to. If a speaker or Apple TV drops out by itself (it went to sleep, lost Wi-Fi), its row says *Reconnecting…* and Airway keeps trying for a few minutes, and plays to it again as soon as it's back. Chromecasts play in sync with each other. Several Apple TVs together aren't reliably in sync yet, and AirPlay and Chromecast together can't be synced. An Apple TV's slider sets the TV's own volume, the one its remote changes. Expect about 2 s of delay to AirPlay and 3–5 s to Chromecast, so it suits music better than video. **Settings → Low-Latency AirPlay 2 to Speakers** (experimental) streams to AirPlay speakers the way Airway streams to Apple TVs, with much less delay; a speaker that can't do it is sent audio the usual way.

HomePods and Macs on version 27 refuse the older AirPlay that PipeWire uses, so Airway always streams to them with AirPlay 2. They need their AirPlay access set to *Anyone on the Same Network*: for a HomePod, in the Home app under *Home Settings → Allow Speakers & TV Access*; for a Mac, in *System Settings → General → AirDrop & Handoff → AirPlay Receiver*.

**Mirror screen to.** Pick an Apple TV, or another computer running Airway with its receiver on, then choose your screen or a window in GNOME's sharing dialog. Your desktop sound goes with it. While mirroring, click **Mirror** on more TVs to show the same screen on them too (no second sharing dialog); each TV's **Stop** stops just that one. TVs buffer the stream separately, so they can be a fraction of a second apart. **Settings → Mirroring Quality** trades sharpness for smoothness and Wi-Fi load: *Lighter* (720p), *Standard* (1080p), *Smoother* (1080p at 60 fps) or *Sharpest* (4K, which needs a GPU video encoder and a fast network). If the other computer has a receiver PIN, Airway asks for it once.

**Receiver.** Turn on **Receive on This Computer**, then pick **Airway** under *Screen Mirroring* on your iPad or iPhone. Its screen appears in a window named after the device: double-click or press <kbd>F11</kbd> for full screen. The window keeps its size, and full screen opens on the monitor you last used it on. To keep it above other windows, press <kbd>Alt</kbd>+<kbd>Space</kbd> and choose *Always on Top*. The first time a new device tries to play here, Airway asks you in a notification: **Allow** (until Airway quits), **Always allow**, or **Deny**. To require a code on iPads and iPhones instead, set **Settings → Receiver PIN**. **Settings → Ask Before New Devices Play Here** turns the question off, and **Allowed Devices → Forget All** clears the always-allowed list.

**Videos from iPhone and iPad apps.** In an app that plays video, such as Plex, start a video, then pick **Airway** with the AirPlay button: in the app's player, or on the *Now Playing* tile in Control Center. The app hands the video itself to Airway, which plays it in the same window, named after your device; the phone becomes the remote (pause, seek, stop). Do this rather than mirroring your screen: while mirroring, many apps keep their video off the mirrored screen, so you'd hear the sound over a black window. For Plex, Airway asks the server to send the original video instead of converting it, so 4K and HDR films play without stopping to buffer; set Plex's video quality to *Original* (a lower quality still needs converting, which a server may not manage in real time).

**Android.** With the receiver on, Airway is also a DLNA media renderer: Android apps that send to DLNA or UPnP devices list it under the receiver's name. Videos open in the same window as mirroring, photos stay on screen until the app moves on (the next one replaces it in the same window), and music plays without a window. The app controls play, pause, seeking and volume; **Disconnect** in the window stops it.

To play videos, music and photos:

| app | notes |
|---|---|
| [BubbleUPnP](https://play.google.com/store/apps/details?id=com.bubblesoft.android.bubbleupnp) | your phone's own media, plus media from DLNA servers and cloud storage; the free version has limits, a paid license removes them |
| [Web Video Caster](https://play.google.com/store/apps/details?id=com.instantbits.cast.webvideo) | videos from web pages, opened in its built-in browser |
| [LocalCast](https://play.google.com/store/apps/details?id=de.stefanpledl.localcast) | your phone's videos, music and photos |

To mirror your phone's screen, use one of these. They record the screen and send it as a live video stream, so the picture lags a few seconds behind the phone. That's fine for showing photos or a video, but not for games. Neither has been tried with Airway yet:

| app | notes |
|---|---|
| [YAACC](https://f-droid.org/packages/de.yaacc/) | free and open source (F-Droid); its *live streaming* sends the screen and sound to a DLNA device; Android 10 or newer |
| [Screen Stream Mirroring](https://play.google.com/store/apps/details?id=com.mobzapp.screenstream.trial) | pick Airway under *Chromecast / UPnP / DLNA*; the free version has a time limit per session, *Pro* removes it |

- Android's own *Cast* button and screen mirroring use Google Cast, which only Google-certified devices can receive, so they won't list Airway. YouTube and Netflix also only cast that way.
- Android apps can't enter a receiver PIN, so they always get the *Allow* question instead, even when a PIN is set.

**Network.** Airway uses every network the computer is on, and treats the one with the default route as your home network. If that's the wrong one (for example a VPN, or a computer with both Wi-Fi and Ethernet), choose the right one in **Settings → Network**. The receiver then listens and advertises only there, only devices reached through it are listed, and **Fix Firewall…** sets up that network.

**Media controls and notifications.** While something plays on the receiver, it shows in GNOME's media controls (the clock menu and the lock screen): pause and play for media from Android apps, stop for everything. A notification says when a device starts playing here, with a **Disconnect** button.

**Settings** also let you rename the receiver, remember where audio was playing, and start Airway at login. The device list refreshes itself every 30 seconds; **Refresh Devices** in the tray menu does it straight away.

### Apple TVs

The first time you use an Apple TV, Airway pairs with it; one pairing covers audio and mirroring.

- **Click to pair:** the TV shows a 4-digit code. Type it in.
- **Click to enter its password:** the TV has *Require Password* on, so it shows no code; enter its AirPlay password instead.

## Troubleshooting

Airway checks for common problems itself and lists them at the top of the window; **Details…** explains each one.

| problem | what to do |
|---|---|
| *Firewall blocks…* (bar at the top) | Click **Fix Firewall…**. The receiver's rules only cover the network they were set up on, so after you move to another one, Airway notifies you and its **Fix Firewall…** button sets them up again. |
| Setting the firewall up before anything complains, or without the problem bar | **Settings → Troubleshooting → Fix Firewall Configuration**: **Fix Now** asks for your password and does it (RPM and .deb), or **Copy command** gives you the command to run in a terminal yourself (the Flatpak's only option, since its sandbox can't change the firewall). |
| No speakers or TVs show up | Usually the firewall blocking Bonjour (mDNS); the top of the window says if so, and **Fix Firewall…** opens it. Devices appear within 30 seconds of it opening. Otherwise, check that this computer is on the same network as your devices (not a guest Wi-Fi). |
| ⚠️ *The firewall (ufw) may block Airway* (Ubuntu) | Airway can't read ufw's rules. If you've turned ufw on, click **Fix Firewall…**. The warning clears once a TV or Chromecast has streamed from your computer. |
| An Apple device says *403 Forbidden* | Apple TVs on tvOS 27 only accept paired senders: click one to pair. HomePods and Macs are streamed with AirPlay 2, which needs their access setting at *Anyone on the Same Network* (see *Send audio to* above); with *Only People Sharing This Home* they refuse this computer. |
| An iPad's mirrored screen is garbled | The RPM needs RPM Fusion's H.264 decoder: `sudo dnf install libavcodec-freeworld`. |
| A video from an iPhone or iPad app is black while mirroring, but its sound plays (the app's controls show) | The app keeps its video off the mirrored screen (Plex does when you start a video while mirroring). Send the video itself instead: the AirPlay button in the app's player, or on the *Now Playing* tile in Control Center. Apps with protected video (the Apple TV app, Netflix) can't play on Airway either way. |
| A Plex video keeps pausing to buffer | The Plex server is converting it slower than real time (a 4K HDR film, say). Set Plex's video quality to *Original*, so the server sends the film as it is; Airway asks for that. |
| The iPad doesn't list Airway | Check that **Receive on This Computer** is on and the iPad is on the same network. |
| An Apple TV says *Playing* but stays silent | Its sound probably goes to a Bluetooth speaker or headphones (*Settings → Video and Audio → Audio Output* on the TV), which drops the low-latency audio Airway sends. Turn it on under **Settings → Apple TV Audio** in Airway: it then plays through the TV's video player, like mirroring's sound, with a few seconds more delay. |
| An Android app doesn't list Airway | Check that **Receive on This Computer** is on and the firewall allows the receiver (the top of the window says if not). Some apps only search when opened: reopen the app. |
| A device can't play after you clicked *Deny* | It isn't asked about again for a minute. Try again after that. |
| An Apple TV says "too many attempts" | Wait a minute or two and try pairing again. |
| Mirroring to another computer fails with a timeout | Its firewall blocks the receiver: on that computer, click **Fix Firewall…** in Airway. |
| Sharing just the Airway window in a video call (Google Meet in Chrome) shows only part of it | That's a GNOME/Chrome bug with fractional display scales such as 125%. Airway works around it since 0.19.3 by drawing its window at 2× and letting GNOME scale it down (text can look a touch softer at 125%); 100% and 200% are unaffected. To go back to GTK's exact fractional scaling, start Airway with `AIRWAY_FRACTIONAL_SCALING=1`. |

**Logs:** `journalctl --user -t airway -f`. When something goes wrong, turn on **Settings → Detailed Logging**, try again, and **Open** the log file under it: it has much more detail, ready to send with a bug report. Turn it off afterwards.

## Uninstalling

- **Flatpak:** if you opened the firewall with its command, close it first:

  ```sh
  sudo bash ~/.var/app/io.github.brent_holden.Airway/data/airway/airway-firewall disable
  flatpak uninstall --user --delete-data io.github.brent_holden.Airway
  flatpak remote-delete --user airway
  ```

  The last line removes Airway's Flatpak repository, which the install added.
- **RPM:** `sudo dnf remove airway`; **Ubuntu package:** `sudo apt remove airway`. Either also removes Airway's firewall rules. Your settings stay in `~/.config/airway` and `~/.local/share/airway`.

## More

- [Reference](docs/REFERENCE.md): files, config options, ports, firewall rules, video codecs.
- [Development](docs/DEVELOPMENT.md): building, packaging, how Airway works, testing.

## License

GPL-3.0-or-later. The AirPlay receiver is written from scratch, apart from FairPlay key decryption: `native/playfair/` (GPL-3.0) and `native/fairplay.c` and `native/fairplay_v2/` from [UxPlay](https://github.com/FDH2/UxPlay) (LGPL-2.1+).
