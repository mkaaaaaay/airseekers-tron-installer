<p align="center">
  <img src="docs/logo.svg" alt="MowBite logo" width="96">
</p>

<h1 align="center">MowBite OS installer for the Airseekers Tron</h1>

<p align="center">
  Puts MowBite OS on an Airseekers Tron from a Windows or Linux PC over a USB cable.<br>
  With a full backup first, and a way back to the vendor system.
</p>

<p align="center">
  <img src="https://img.shields.io/badge/status-test%20version-d4ac4a" alt="Status: test version">
  <img src="https://img.shields.io/badge/PC-Windows%20%7C%20Linux-5b9df0" alt="PC: Windows or Linux">
  <a href="https://github.com/mkaaaaaay/airseekers-tron-installer/releases"><img src="https://img.shields.io/github/v/release/mkaaaaaay/airseekers-tron-installer?include_prereleases&label=release&color=5b9df0" alt="Newest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-AGPL--3.0-4cbf72" alt="License: AGPL-3.0"></a>
  <a href="https://discord.gg/VpPFRx9Ce4"><img src="https://img.shields.io/badge/Discord-MowBite-5865f2?logo=discord&logoColor=white" alt="MowBite Discord"></a>
</p>

<p align="center">
  <a href="#get-started"><b>Get started</b></a> ·
  <a href="#what-you-need"><b>What you need</b></a> ·
  <a href="#safety-and-your-data"><b>Safety</b></a> ·
  <a href="#repair-mowbite-os"><b>Repair</b></a> ·
  <a href="#back-to-the-vendor-system"><b>The way back</b></a> ·
  <a href="https://discord.gg/VpPFRx9Ce4"><b>Discord</b></a>
</p>

![Mowing, the setup and updates in the MowBite app](docs/screens.webp)

<p align="center">
  <a href="https://youtu.be/nUGaw1tlYOk"><img src="docs/video.webp" width="640" alt="MowBite in 83 seconds (YouTube)"></a><br>
  <sub>MowBite in 83 seconds, on YouTube</sub>
</p>

The installer puts [MowBite OS](https://github.com/mkaaaaaay/mowbite-os) on an Airseekers Tron and takes it back to
the vendor system whenever you want. Before it writes anything it reads a full backup of the mower's flash, and that
backup is what the way back uses.

After the installation the mower runs the [MowBite app](https://github.com/mkaaaaaay/mowbite): open it in the browser
on a phone or computer, or use the Android app. The mower works on its own in your home network, without a cloud and
without an account.

> [!WARNING]
> **Test version.** The installer is at an early stage and things still change. Use it only if you are fine with a
> test, and keep the backup it makes. The way back to the vendor system uses it.

The MowBite OS installer is a community project and not affiliated with Airseekers. Questions, test reports and news:
the [MowBite Discord](https://discord.gg/VpPFRx9Ce4).

## Contents

- [What it does](#what-it-does)
- [What you need](#what-you-need)
- [Get started](#get-started)
- [Safety and your data](#safety-and-your-data)
- [Check the mower on the network](#check-the-mower-on-the-network)
- [Repair MowBite OS](#repair-mowbite-os)
- [Back to the vendor system](#back-to-the-vendor-system)
- [The MowBite project](#the-mowbite-project)
- [Build](#build)
- [License](#license)

## What it does

| | |
| --- | --- |
| **Backup first** | Reads the whole flash of the mower before anything else. The system and every area the mower starts from are read a second time and compared by sha256. |
| **Checks before writing** | Partition table, vendor version, kernel, the parts MowBite OS needs from the vendor system and the firmware of the boards. A check that fails ends the run before the first write. |
| **Tells which Tron you have** | Vendor version, GPS board, battery board and modem, and whether corrections over the internet (NTRIP) work with them. "Back up and check only" shows it without writing anything. |
| **One write** | MowBite OS goes into the system partition only. It is read back and compared before the mower restarts. The loader is never written. |
| **Signed files** | Downloads the newest release from [mowbite-releases](https://github.com/mkaaaaaay/mowbite-releases) and checks every file against keys built into the installer. |
| **First start without the internet** | The mower joins your Wi-Fi and installs the OS, the planner and the app from what the installer gave it. |
| **A dry run** | Back up and check only (`check`) makes the backup and runs every check, then ends without writing anything to the mower. |
| **Goes on after a stop** | Start it again with the same folders and it goes on where it was. A backup that was started is resumed, never replaced. |
| **Repair** | `repair` writes MowBite OS again when it no longer starts, from the backup folder it was installed with. Map and settings stay. |
| **A look at the mower** | `status` looks for the mower on your network and tells whether MowBite OS, the planner and the app are there and run, and what to do if not. It needs no cable and changes nothing. |
| **The way back** | `back` writes the vendor system from your backup, after checking that the backup belongs to this mower. |
| **In the browser** | Started without arguments it shows its steps on a page in your browser. Commands in a terminal work as well. |

## What you need

- A PC with Windows 10 or 11 (x64) or Linux (x86_64), with internet for the download. macOS is not supported.
- The Tron on vendor software 1.3.32, 1.3.33 or 1.3.6. The installer checks the mower before it writes anything and warns on a
  version it does not know.
- Free space: about 25 GB for the backup and 3 GB for work files. Work files take 17 GB on a disk with exFAT, and
  on Linux with NTFS. Both can be on an external disk, but not on one with FAT32.
- A USB-C data cable.
- The Tron with its battery at least half full, off its charging station.
- The name and key of your Wi-Fi. It has to be the network your PC is on, since the installer looks for the mower
  there after the write: no guest Wi-Fi. WPA2 or WPA3 with a key of 8 to 63 plain characters; hidden networks
  work, open ones do not.
- On Linux the installer sets up USB access to the Tron itself and asks once for your password (pkexec). Without
  pkexec, put this udev rule in `/etc/udev/rules.d/70-mowbite-tron.rules`:

  ```
  SUBSYSTEM=="usb", ATTR{idVendor}=="2207", ATTR{idProduct}=="350b", MODE="0660", TAG+="uaccess"
  ```

## Get started

![Connect, back up, check, write, first start](docs/install.svg)

![The installer page: choose a goal, backup, the question before writing, done](docs/page.webp)

1. **Download** the installer for your PC from the
   [releases](https://github.com/mkaaaaaay/airseekers-tron-installer/releases) of this repo.
   On Windows keep `mowbite-usb-driver.exe` and `libwdi.dll` next to `mowbite-installer.exe`.
   Edge holds each of the three back, as few people download them: in its download list choose "..." next to the
   file, "Keep", then the arrow beside "Delete" and "Keep anyway".
2. **Start it** without arguments. It opens its page in your browser, in English or German as your PC is set.
   The page runs on your own PC only and ends with the installer.
   - Windows may warn about an unknown app, as the files are not code-signed yet: choose "More info", then "Run
     anyway". The warning comes once more when the installer sets up the USB driver. If the firewall asks, allow
     the installer on private networks, it looks for the mower there.
   - On Linux make the file executable and start it in a terminal: `chmod +x mowbite-installer`, then
     `./mowbite-installer`.
3. **Choose what it should do** and the backup folder: install MowBite OS, back up and check only (writes nothing to
   the mower, at the end you can install right away), repair MowBite OS, or write the vendor system back. To install
   or repair it also asks for the name and key of your Wi-Fi: the key goes only to the mower and stays in the backup
   folder no longer than until the mower is completely written. "Check the mower on the network" is for later and
   needs neither cable nor folder.
4. **Connect the Tron** when the page asks for it.
   1. Battery in, Tron off and not on its charging station.
   2. Take off the upper camera unit. A USB-C socket sits behind it.
   3. Connect the cable from this socket to the PC.
   4. Hold button B and switch the Tron on. Let go when the installer sees the Tron.
5. **Let it run.** From there it runs by itself and keeps the PC awake; leave the lid of a laptop open. Before it
   writes, the page shows what the checks found and asks you. The backup alone takes about 30 to 55 minutes, plan for one to two hours in all. If it
   stops, start it again with the same folder.
6. **Open the app** with the button at the end. Should the installer not find the mower on your network, the page
   tells what to check and offers to write again with another Wi-Fi. Then unplug the cable and put the camera unit
   back on. Map, RTK and the safety measurement follow in the setup of the
   MowBite app. Until then the mower only takes remote control and the blade stays locked.

<details>
<summary><b>In a terminal instead</b></summary>

With a command the installer runs in text mode, with the same steps and questions:

```
mowbite-installer check <backup folder>
mowbite-installer install <backup folder> [--work <folder>]
mowbite-installer repair <backup folder> [--work <folder>]
mowbite-installer back <backup folder>
mowbite-installer status [<backup folder>|<name or address>]
```

`check` makes the backup and runs every check, then ends. `install` with the same backup folder goes on from that
backup. `status` ends with 0 when it found a mower and nothing is broken.

</details>

The installer downloads the release files into `<backup folder>/release`. To use files you already have, give their
folder after the backup folder in text mode. At its start it also asks GitHub for its own newest version and tells you
when there is a newer one, unless you give it the files.

On Windows the installer sets up `usbscan`, a driver Windows brings along, once for the Tron. Windows shows a prompt
for permission. WinUSB does not do: its start hangs the boot ROM of the Tron. The step uses
[libwdi](https://github.com/pbatard/libwdi) like Zadig does.

<details>
<summary><b>What a run does, step by step</b></summary>

1. **Gets the release**: downloads the newest signed release from
   [mowbite-releases](https://github.com/mkaaaaaay/mowbite-releases) into the backup folder (about 220 MB), unless
   you give it a release folder. It takes the newest stable release, or the newest preview while there is no stable
   one. The download goes through the proxy set on the PC, and where a virus scanner or a company network reads the
   connection, the certificates the PC trusts count. Then checks the PC: room for the backup and the work files.
2. **Finds the Tron** in its USB mode. On Windows it sets up the USB driver once, if the Tron has none yet.
3. **Backs it up**: the whole flash once, the system and every boot area a second time, compared by sha256. A backup
   that was started is resumed, never replaced.
4. **Checks the mower** before anything is written: partition table, vendor version, kernel, the parts MowBite OS
   needs from the vendor system and the firmware the vendor system puts on the boards. An unknown vendor version or
   board firmware gets a clear warning first, and so does a GPS board that takes corrections only from the base station. Firmware older than MowBite OS knows stops the run, update the vendor
   system in the Airseekers app first.
5. **Writes MowBite OS** into the system partition only, reads it back and restarts the mower when both match. The
   loader is never written. If an update in the app has put the kernel of MowBite on the mower, a repair first puts
   the original kernel from your backup back.
6. **First start**: the mower joins your Wi-Fi and installs the OS, the planner and the app from what the installer
   gave it, without the internet. The installer finds it in your network and confirms the start. Without that the
   mower goes back into USB mode after a while, and the installer offers to start it again without a new write. If the
   Wi-Fi does not work, the mower opens a setup Wi-Fi of its own. Its name and key are on a sheet in the backup folder.
   Installed from a preview, the mower is offered previews as updates too. Change that in the app under Settings ›
   Software and data › Updates.
7. **Hands over to the app**: map, RTK and the safety measurement follow in the setup of the MowBite app.

</details>

## Safety and your data

![The start areas stay as in the backup, MowBite OS goes into the system partition, everything else is only read](docs/flash.svg)

The installer never writes the loader, so the USB mode it uses stays reachable. The kernel areas only ever get back
what your backup holds, when an update in the app has put the kernel of MowBite there. The backup holds the start
areas and the system area twice. The worst case is an area written only in part, for example when the cable comes off
while writing: start the installer again with the same backup folder, it offers to write again or to go back.

- **Keep the backup to yourself.** It holds the whole flash of your mower with its keys and your Wi-Fi. Do not share
  it, and keep it until you are sure you will not go back.
- The installer writes only after the backup and all checks passed. A check that fails ends the run before the first
  write.
- It never sends a drive or blade command. The new system starts with the hardware off until the setup in the app.
- Everything it installs is checked against keys built into the installer. Unsigned or changed files are refused.
- Nothing of the vendor is downloaded or shared: the parts the new system needs come from your own backup.
- Until the login is set up in the app, anyone in your network can control the mower over its MQTT broker. Keep the
  mower in a network you trust and never open its ports to the internet.

A robot mower has a turning blade and drives by itself. Read
[Safety](https://github.com/mkaaaaaay/mowbite-os#safety) of MowBite OS before the first drive.

## Check the mower on the network

Choose "Check the mower on the network" on the page to see how a mower with MowBite OS is doing, after the
installation or any time later, or in a terminal:

```
mowbite-installer status
```

It finds the mower in your home network by itself; if not, give its name or address. It lists what is wrong first, each
with what to do, then the versions on the mower. It only reads. When the mower asks for a login, it shows how MowBite
OS is doing only in the app.

## Repair MowBite OS

If MowBite OS no longer starts or its system is damaged, write it again. Choose "Repair MowBite OS" on the page and
the backup folder it was installed with, or in a terminal:

```
mowbite-installer repair <backup folder>
```

It needs no new backup, runs the checks and writes the system partition with the newest release. Connect the Tron as
for the installation.

- **Stays**, as it lies on another partition: map, dock, RTK, schedule, notifications, measurements and the finished
  steps of the setup.
- **Set again in the app**: switch the hardware on, further Wi-Fi networks, SSH and automatic updates.
- **Not mended**: wrong settings and a damaged data partition.

## Back to the vendor system

Choose "Write the original system back" on the page, or in a terminal:

```
mowbite-installer back <backup folder>
```

It writes the system partition from your backup, and the kernel areas if an update changed them, after checking that
the backup belongs to this mower. Connect the Tron as for the installation. Writing the vendor system back has been
tested on a mower from Linux and from Windows 11 in a virtual machine.

To install MowBite OS again later, choose a new, empty backup folder: once the vendor system has started, this backup
no longer matches the mower.

## The MowBite project

- [MowBite](https://github.com/mkaaaaaay/mowbite): the app on the mower, with live dashboard, map editor, recording
  areas by driving, schedule and history. Also on
  [Google Play](https://play.google.com/store/apps/details?id=io.github.mkaaaaaay.mowbite).
- [MowBite OS](https://github.com/mkaaaaaay/mowbite-os): the software that runs the mower: positioning, mowing,
  docking and updates.
- [MowBite Planner](https://github.com/mkaaaaaay/mowbite-planner): the mowing planner, it keeps the whole mower away
  from edges and obstacles, not just its middle.
- [mowbite-releases](https://github.com/mkaaaaaay/mowbite-releases): the signed release files of MowBite OS this
  installer puts on the mower.
- [MowBite for Home Assistant](https://github.com/mkaaaaaay/mowbite-ha): Home Assistant integration for OpenMower
  mowers, with the MowBite card and map.
- [MowBite Updater](https://github.com/mkaaaaaay/mowbite-updater): keeps OpenMower, MowBite and the planner up to
  date on OpenMower mowers.
- [MowBite for the Airseekers Tron](https://mowbite.com/airseekers-tron/): the web page with links to MowBite OS, the
  installer, the releases and the Discord.
- [MowBite Discord](https://discord.gg/VpPFRx9Ce4): questions, test reports and news.

## Build

Rust 1.92 or newer, the tests also need ssh-keygen (OpenSSH) and mke2fs (e2fsprogs):

```
cargo build --release
cargo test
```

The Windows helper for the USB driver is built by the GitHub workflow in
[build.yaml](.github/workflows/build.yaml) with MSYS2: libwdi as a DLL of its own and `windows/usb-driver.c`.

## License

Copyright 2026 mkay

[GNU Affero General Public License v3.0](https://www.gnu.org/licenses/agpl-3.0.html) (AGPL-3.0-only), see
[LICENSE](LICENSE). You may use, change and pass on the installer, also commercially, as long as what you pass on
or offer over a network stays under the same license with its source. For terms other than the AGPL a separate
license is available from the licensor, for contact see the profile of [mkaaaaaay](https://github.com/mkaaaaaay).
With a contribution you give the licensor the right to use it under any terms as well, commercial ones too, and you
confirm that you may do so. The installer comes without any warranty.

- The Windows helper uses [libwdi](https://github.com/pbatard/libwdi) under the GNU LGPL 3, see
  [windows/THIRD-PARTY.txt](windows/THIRD-PARTY.txt).
