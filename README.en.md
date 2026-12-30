# ar4yCommander

<p align="center">
  <a href="README.md">RU Русский</a> &nbsp;•&nbsp; <b>GB English</b>
</p>

<p align="center">
  <strong>A native two-panel file manager for Linux, built with Rust and GTK 4.</strong>
</p>

<p align="center">
  <img src="docs/screenshots/hero.png" alt="ar4yCommander — a two-panel file manager for Linux">
</p>

ar4yCommander combines fast keyboard-driven file management with archives, a built-in
terminal, search, WDX/WCX/WLX/WFX plugins, SMB/SFTP/FTP/WebDAV/NFS/AFP network locations, and
desktop integration. At startup, the left panel opens the current working directory
and the right panel opens your home directory.

The project is distributed under the [MIT License](LICENSE). Third-party components
remain under their respective licenses.

## What's new in v0.3.10

- PR 17 stability and security fixes: bound command and plugin output, limit plugin packages and unpacked data, serialize plugin-registry changes, verify SHA-256 and signatures on the exact installed bytes, allow cancelling long-running commands, speed up panel refresh and cache sorting, and keep Tab from being captured outside the file list.

## Screenshots

| Thumbnails and color labels | Gallery |
| --- | --- |
| ![Full panel view with image thumbnails and color labels](docs/screenshots/thumbnails.png) | ![Gallery with a large preview and thumbnail strip](docs/screenshots/gallery.png) |

All demonstration paths and files are fictional. The full screenshot set and capture
guidelines are in [docs/screenshots/README.md](docs/screenshots/README.md).

## Features

### Files and archives

- Two independent panels, tabs, quick-access locations, workspaces, linked
  navigation, and keyboard-first operation.
- Background copy, move, delete, and archive queues with progress, conflict
  handling, pause/retry controls, and a detailed operation log.
- Local Undo/Redo for copy, move, folder creation, and rename operations.
- Preservation of permissions, timestamps, POSIX ACLs, `user.*` attributes,
  hard links inside the copied tree, comments, and ar4yCommander color labels when
  supported by the target filesystem.
- Browse and extract ZIP, TAR, TAR.GZ, and other libarchive-supported formats.
  Pack selected objects into ZIP or TAR.GZ with `Alt+F5`.
- Folder synchronization, folder comparison, disk-space analysis, and a backup
  command for the active folder.

### Search and command palette

- `Ctrl+F` filters the current directory.
- `Alt+F7` searches by mask, regular expression, text, HEX bytes, size, date,
  age, file type, and duplicate names or hashes.
- 103 built-in search templates adapted from Total Commander PowerUser v75,
  plus user templates.
- `Ctrl+K` opens the command palette for commands, open tabs, and folders.

### Network locations and KeePass

- SMB, SFTP, FTP/FTPS, WebDAV, NFS, and AFP through GIO/GVfs.
- Saved network connections, optional central-panel shortcuts, and a Synology NAS
  template.
- Optional built-in KeePass KDBX4 database, existing database/keyfile support,
  Secret Service fallback, automatic lookup for SMB/SFTP credentials, and safe
  backups of the database.
- Automatic discovery of `~/SynologyDrive` for quick access from history,
  favorites, and the command palette.

### Plugins, localization, and interface

- WDX, WCX, WLX, and WFX plugins for Linux, including Double Commander Lua WDX
  plugins (`.lua`).
- Up to 16 HTTPS JSON catalog sources, SHA-256 allowlists, pinned Ed25519 keys,
  signature verification before extraction, atomic rollback, and plugin
  enable/disable/update/remove actions.
- Built-in Russian, English, German, Spanish, French, and Ukrainian interfaces,
  plus validated external JSON language packs.
- Image thumbnails, a full-size gallery, eight preset color labels plus a custom
  GTK color, and labels stored in the `user.ar4ycommander.label` xattr.
- Built-in VTE terminal, system and light/dark themes, desktop notifications,
  and update checks from GitHub Releases.

## Installation on Linux

Packages are published on [GitHub Releases](https://github.com/ar4y-dru/Ar4yCommand/releases).
Choose one package for your distribution and architecture. Verify downloads with
`SHA256SUMS`; the verification and provenance policy is described in
[docs/quality.md](docs/quality.md).

### Choose a package

The icons identify the distributions supported by each package. For most users,
`install.sh` is the easiest option: it detects the distribution and architecture
and selects the correct asset automatically.

| Package | Distributions | Architecture |
| --- | --- | --- |
| <img src="docs/icons/ubuntu.svg" width="20" height="20" alt="Ubuntu" title="Ubuntu"> <img src="docs/icons/linuxmint.svg" width="20" height="20" alt="Linux Mint" title="Linux Mint"> <img src="docs/icons/debian.svg" width="20" height="20" alt="Debian" title="Debian"> <img src="docs/icons/popos.svg" width="20" height="20" alt="Pop!_OS" title="Pop!_OS"> <img src="docs/icons/zorin.svg" width="20" height="20" alt="Zorin OS" title="Zorin OS"> **DEB · Ubuntu 24.04 / Debian 13**<br>`ar4ycommander_0.3.10_amd64.deb`<br>`ar4ycommander_0.3.10_arm64.deb` | Ubuntu 24.04, Linux Mint 22.x, Debian 13, LMDE 7, Pop!_OS 24.04, Zorin OS 18.x | x86-64, ARM64 |
| <img src="docs/icons/debian.svg" width="20" height="20" alt="Debian" title="Debian"> <img src="docs/icons/ubuntu.svg" width="20" height="20" alt="Ubuntu" title="Ubuntu"> <img src="docs/icons/linuxmint.svg" width="20" height="20" alt="Linux Mint" title="Linux Mint"> **DEB · Debian 12 ABI**<br>`ar4ycommander_0.3.10_debian12_amd64.deb`<br>`ar4ycommander_0.3.10_debian12_arm64.deb` | Debian 12, Ubuntu 22.04, Linux Mint 21.x, LMDE 6 | x86-64, ARM64 |
| <img src="docs/icons/fedora.svg" width="20" height="20" alt="Fedora" title="Fedora"> **RPM · Fedora 44**<br>`ar4ycommander-0.3.10-1.fc44.x86_64.rpm`<br>`ar4ycommander-0.3.10-1.fc44.aarch64.rpm` | Fedora 44 | x86-64, ARM64 |
| <img src="docs/icons/opensuse.svg" width="20" height="20" alt="openSUSE" title="openSUSE"> **RPM · openSUSE Leap 16**<br>`ar4ycommander-0.3.10-1.opensuse.leap.x86_64.rpm` | openSUSE Leap 16.0 | x86-64 |
| <img src="docs/icons/opensuse.svg" width="20" height="20" alt="openSUSE" title="openSUSE"> **RPM · openSUSE Tumbleweed**<br>`ar4ycommander-0.3.10-1.opensuse.tumbleweed.x86_64.rpm` | openSUSE Tumbleweed | x86-64 |
| <img src="docs/icons/archlinux.svg" width="20" height="20" alt="Arch Linux" title="Arch Linux"> <img src="docs/icons/manjaro.svg" width="20" height="20" alt="Manjaro" title="Manjaro"> <img src="docs/icons/endeavouros.svg" width="20" height="20" alt="EndeavourOS" title="EndeavourOS"> <img src="docs/icons/cachyos.svg" width="20" height="20" alt="CachyOS" title="CachyOS"> **Pacman**<br>`ar4ycommander-0.3.10-1-x86_64.pkg.tar.zst` | Arch Linux, Manjaro, EndeavourOS, CachyOS | x86-64 |
| <img src="docs/icons/flatpak.svg" width="20" height="20" alt="Flatpak" title="Flatpak"> <img src="docs/icons/linux.svg" width="20" height="20" alt="Linux" title="Linux"> **Flatpak bundle**<br>`com.ar4y.Ar4yCommander-x86_64.flatpak`<br>`com.ar4y.Ar4yCommander-aarch64.flatpak` | Distributions with Flatpak | x86-64, ARM64 |
| <img src="docs/icons/appimage.svg" width="20" height="20" alt="AppImage" title="AppImage"> <img src="docs/icons/linux.svg" width="20" height="20" alt="Linux" title="Linux"> **AppImage**<br>`ar4ycommander-0.3.10-x86_64.AppImage`<br>`ar4ycommander-0.3.10-aarch64.AppImage` | Distributions with FUSE or `--appimage-extract-and-run` | x86-64, ARM64 |
| <img src="docs/icons/linux.svg" width="20" height="20" alt="Linux" title="Linux"> **Linux binary**<br>`ar4ycommander-linux-x86_64` and `.tar.gz`<br>`ar4ycommander-linux-aarch64` and `.tar.gz` | Standalone executable and archive | x86-64, ARM64 |
| <img src="docs/icons/debian.svg" width="20" height="20" alt="Debian" title="Debian"> <img src="docs/icons/linux.svg" width="20" height="20" alt="Linux" title="Linux"> **Portable binary · Debian 12 ABI**<br>`ar4ycommander-debian12-x86_64.tar.gz`<br>`ar4ycommander-debian12-aarch64.tar.gz` | Systems with Debian 12 libraries | x86-64, ARM64 |
| <img src="docs/icons/linux.svg" width="20" height="20" alt="Linux" title="Linux"> **Source archive**<br>`ar4ycommander-0.3.10-source.tar.gz` | Build from source | Any |

### ⚡ Install script

> [!IMPORTANT]
> **Recommended method for most users**
>
> ```sh
> curl -fLO https://raw.githubusercontent.com/ar4y-dru/Ar4yCommand/main/install.sh
> sh install.sh
> ```
>
> The script detects the distribution and architecture, verifies SHA-256, and installs the matching package. Run it as your regular user. If Flatpak is required but not installed, the script offers to install it with `pacman`, `zypper`, `apt-get`, `dnf`, or `apk`.

To preview the selected asset without installing:

```sh
sh install.sh --version v0.3.10 --print-plan
```

Useful options:

- `--flatpak` forces the Flatpak bundle.
- `--appimage` downloads a portable AppImage without installing it.
- `--download-only` keeps the verified package in the current directory.
- `--from-build` installs a local release build into `~/.local` after `make build`.

### AppImage

```sh
sh install.sh --appimage --version v0.3.10
./ar4ycommander-0.3.10-$(uname -m).AppImage
```

The image is built on Debian 12 and uses system GTK 4, libsecret, and X11 libraries.
For network locations, install the appropriate GVfs modules. If FUSE is unavailable,
append `--appimage-extract-and-run`.

### Debian and Ubuntu

For Ubuntu 24.04 and Linux Mint 22.x:

```sh
sudo apt install ./ar4ycommander_0.3.10_amd64.deb
```

For Debian 12, Ubuntu 22.04, Linux Mint 21.x, or LMDE 6, use
`ar4ycommander_0.3.10_debian12_amd64.deb`. ARM64 variants use `_arm64.deb`.

### Arch Linux

```sh
sudo pacman -U ./ar4ycommander-0.3.10-1-x86_64.pkg.tar.zst
```

The release package is available for x86-64. On Arch ARM, use Flatpak or build from
source.

### Flatpak

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user ./com.ar4y.Ar4yCommander-x86_64.flatpak
flatpak run com.ar4y.Ar4yCommander
```

The bundle uses the GNOME Platform 51 runtime and is not currently published on
Flathub.

### Build from source

Requirements: Rust 1.88 or newer, GTK 4, VTE4, GLib, libsecret, libarchive,
`pkg-config`, `make`, and a C compiler.

Install distribution dependencies:

| Distribution | Command |
| --- | --- |
| Arch Linux and derivatives | `sudo pacman -S --needed base-devel git rust gtk4 vte4 pkgconf libarchive libsecret` |
| openSUSE Tumbleweed and Leap 16 | `sudo zypper install git cargo rust gcc make pkg-config gtk4-devel vte-devel libarchive13 libsecret-devel` |
| Fedora | `sudo dnf install git cargo rust gcc make pkgconf-pkg-config gtk4-devel vte291-gtk4-devel libarchive libsecret-devel` |
| Debian, Ubuntu, and derivatives | `sudo apt install git build-essential pkg-config libgtk-4-dev libvte-2.91-gtk4-dev libarchive-dev libsecret-1-dev` |

Build and run:

```sh
git clone --branch v0.3.10 --single-branch https://github.com/ar4y-dru/Ar4yCommand.git
cd Ar4yCommand
make build
./target/release/ar4ycommander
```

Install for the current user:

```sh
sh install.sh --from-build
```

For a system-wide installation, use `sudo make install`.

## Updates

Open **Settings → Main features → Program behavior** and enable
**Check for updates at startup**. To install without an additional prompt, enable
**Download and install automatically**. Both options are disabled by default.

Native DEB, RPM, and pacman installations use the system package manager through
Polkit; AppImage replaces the image in place; Flatpak downloads a verified bundle and
hands it to the system installer. The update log is written to
`~/.cache/ar4yCommander/update.log` without tokens or request parameters.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Tab` | Switch to the other panel |
| `Ctrl+F1` | Compact active-panel view |
| `Ctrl+F2` | Full active-panel view |
| `Ctrl+Q` | Close the main window |
| `Alt+1` … `Alt+6` | Quick-access locations |
| `Ctrl+L` | Enter a path or network address |
| `Enter` / double-click | Open a folder, archive, or file |
| `Alt+↑` | Go to the parent folder |
| `Ctrl+H` | Show or hide hidden objects |
| `Ctrl+R` | Refresh both panels |
| `Ctrl+K` | Open the command palette |
| `F3` | View the file or archive entry under the cursor |
| `F4` | Open a local file in the system text editor |
| `F5` | Copy to the other panel or extract from an archive |
| `F6` | Move to the other panel |
| `F7` | Create a folder |
| `F8` | Move selected objects to the trash |
| `Alt+F5` | Pack selected objects into ZIP or TAR.GZ |
| `Ctrl+M` | Batch rename |
| `Ctrl+Z` | Undo the last local file operation |
| `Ctrl+Shift+Z` or `Ctrl+Y` | Redo the last undone local operation |

## Security and quality

- Release assets are covered by `SHA256SUMS` and GitHub artifact attestations.
- Network passwords can be stored in the built-in KDBX4 database or Secret Service;
  the KeePass master password is kept in memory only and is never written to
  `settings.ini`, backups, or logs.
- Plugins run with the user's privileges. Signatures and checksums confirm
  integrity and origin, not the safety of plugin code.
- CI runs formatting, Clippy, unit and GUI tests, package installation checks, X11
  and Wayland smoke tests, checksum verification, and live package selection checks.

Verify a downloaded release:

```sh
sha256sum -c SHA256SUMS
gh attestation verify ar4ycommander_0.3.10_amd64.deb --repo ar4y-dru/Ar4yCommand
```

## Documentation and limitations

- [Plugin catalog format and security policy](docs/plugins.md)
- [External language pack format](docs/languages.md)
- [Release checks, checksums, provenance, and reproducibility](docs/quality.md)
- [Screenshots and capture guidelines](docs/screenshots/README.md)

Current limitations:

- The plugin manager recognizes and installs WDX, WCX, WLX, and WFX plugins.
  WDX provides property search, while WCX provides archive listing and
  extraction. WLX and WFX have isolated ABI workers, but an embedded GTK4 WLX
  viewer and a complete WFX virtual-filesystem UI are not implemented yet.
- Hardware KeePass keys and tokens are not supported.
- Live SMB/Synology verification through GVfs is opt-in and is not part of CI.
- Trash deletion never falls back to permanent deletion when the system trash is
  unavailable.
- Operations that replace an existing object and cross-filesystem `F6` moves are not
  added to the Undo history.

## License

[MIT](LICENSE)
