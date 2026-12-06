<div align="center">

[简体中文](README.md) · [English](README.en.md)

<img src="docs/assets/logo.png" width="88" alt="Moyu" />

# Moyu

**A local-first, high-performance desktop manga and PDF reader.**<br />
No account, no telemetry — with seamless LAN phone handoff and free-form framed skins.

[![Latest Release](https://img.shields.io/github/v/release/D-OneXXX/Moyu?style=flat-square&label=Latest%20Release&color=38A8F8)](https://github.com/D-OneXXX/Moyu/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-38A8F8?style=flat-square)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2B%20%7C%20Linux%20%7C%20macOS%2012%2B-0B111E?style=flat-square)](#download-and-install)
[![Tauri 2 + Rust](https://img.shields.io/badge/Built%20with-Tauri%202%20%2B%20Rust-0B111E?style=flat-square)](https://v2.tauri.app/)
[![i18n](https://img.shields.io/badge/i18n-6%20Languages-8B5CF6?style=flat-square)](#languages-and-appearance)

[**Download latest**](https://github.com/D-OneXXX/Moyu/releases/latest) · [Features](#features) · [LAN reading](#web-access) · [Build from source](#build)

</div>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/showcase/hero-desktop-dark.webp" />
  <img src="docs/assets/showcase/hero-desktop-light.webp" alt="Moyu library with favourites, coloured tag pills and reading-status filters" width="100%" />
</picture>

<p align="center"><sub>Screenshots use the repository's original demo artwork; no third-party manga is shown.</sub></p>

<a id="features"></a>

## Why Moyu?

<table>
<tr>
<td width="50%" valign="top">

### 📖 A serious reading engine

- **Single page, zero-gutter double page, and webtoon** layouts. Double-page mode adds wide-page solo handling, a solo cover page, and `P` to shift spread parity by ±1.
- Huge pages are **sliced before scaling** and streamed in bands, avoiding WebView texture-limit black or white blocks.
- **Offline PDF.js reading**: rendered on-device, no native PDF dependency, and embedded document scripts are never executed.
- Seamless **handoff to the next chapter or volume** at the last page.

</td>
<td width="50%" valign="top">

### 📱 LAN reading across devices (Web Access)

- Start the LAN service and **scan to read** on a phone or tablet. Choose certificate-free HTTP for speed or HTTPS with a local self-signed CA (HTTP is unencrypted; trusted networks only).
- Mobile **nine-grid touch HUD**, webtoon slicing, immersive PDF reading, and **CAS progress sync** that surfaces conflicts instead of overwriting them.
- Closing the main window can **keep Moyu in the system tray** and serving pages in the background.
- Device sessions live in memory only; stopping the service or quitting the app invalidates them all.

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🗂️ A library that keeps up

- Folders, ZIP, CBZ, and PDF. RAR / CBR files are **converted to stored CBZ** automatically; the original archive is preserved and re-scans reuse the result.
- Detects **GB18030 / Shift_JIS / UTF-8** archive name encodings and orders pages and chapters naturally.
- **Favourites-first**, coloured custom tags, and instant **unread / reading / finished** filters.
- **OPDS 1.2** remote libraries for self-hosted Komga, Kavita, and similar services.

</td>
<td width="50%" valign="top">

### 🎨 Framed skin workshop (`.moyuskin`)

- **Full-page canvas + inset viewport frame** with four pure-CSS presets: Default / Ink / Midnight / Pastel.
- Build a skin from one image, or import / export a local `.moyuskin` pack.
- The reader automatically drops to **zero-margin full screen**; skin layers never cover text or intercept clicks.

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🌐 Open web reading and a controlled in-app browser

- Public image pages, **two-level paginated galleries**, and Telegraph articles.
- **Public Telegram channels**: grouped albums, inline buttons, index summaries, and in-channel search.
- The controlled browser can collect full-page images, turn hand-picked images into a book, or queue multiple links for download.
- No manga sources are bundled. Network access happens only on explicit user action; access controls and CAPTCHAs are not bypassed.

</td>
<td width="50%" valign="top">

### 🔒 Local-first, defence in depth

- **Rust + Tauri 2 + SQLite WAL**, strict CSP, per-window capability isolation, and **zero telemetry**.
- Atomic `.mrbackup` backup and cross-version restore; a separate watchdog recovery window and safe mode.
- Updates are verified with the **Tauri Updater / Minisign** key; local CA private keys stay on-device and device sessions live in memory only.
- **Six languages**: 简体中文 / 繁體中文 / English / Español / 日本語 / 한국어, with light, dark, and system themes.

</td>
</tr>
</table>

## A closer look

| Framed skin workshop | Zero-gutter double-page reading |
| :---: | :---: |
| <img src="docs/assets/showcase/feature-skin-framed.webp" alt="Moyu framed skin workshop with the Midnight frame and the dark skin gallery" width="100%" /> | <img src="docs/assets/showcase/feature-reader-spread.webp" alt="Moyu zero-gutter double-page reader with a minimal HUD" width="100%" /> |
| A full-page canvas and inset viewport: skins never cover text or clicks. | A true zero-gutter spread: the illustration stays continuous across the gutter. |

| LAN phone handoff |
| :---: |
| <img src="docs/assets/showcase/feature-lan-mobile.webp" alt="Moyu LAN Web Reader with a phone library and nine-grid touch HUD" width="100%" /> |
| Scan on the same Wi-Fi, read on your phone, and keep progress in sync with the desktop. |

<a id="download"></a>
<a id="download-and-privacy"></a>
<a id="download-and-install"></a>

## Download and install

Get the latest build from [GitHub Releases](https://github.com/D-OneXXX/Moyu/releases/latest). Builds are provided for **Windows x64**, **Linux x86_64**, and **macOS 12+ (Apple Silicon / Intel)**.

> **Package rename and signing:** starting with `v1.0.0`, installers are named **Moyu** and use a new unified signing key for all three platforms. Users upgrading from `0.21.x` should download and install once from the Releases page; the existing library data is kept. The old `MangaReader` uninstall entry can be removed manually.

### Windows 10 / 11

- Download `Moyu_*_x64-setup.exe` (NSIS installer). In-place upgrades are supported.
- The installer is not Authenticode-signed, so SmartScreen may warn about an unknown publisher. Once you have confirmed the file came from this repository's Releases, choose “More info” → “Run anyway”. Update packages use a separate signature check.
- Every release ships a `SHA256SUMS.txt`. Download the installer and checksum file into the same folder, then run:

  ```powershell
  Get-FileHash .\Moyu_*_x64-setup.exe -Algorithm SHA256
  Get-Content .\SHA256SUMS.txt
  ```

  Compare the printed hash with the matching line in `SHA256SUMS.txt`; do not install on a mismatch.
- Default data: `%APPDATA%\com.local.manga-reader`; cache: `%LOCALAPPDATA%\com.local.manga-reader`.

### Linux

- **AppImage**, **`.deb`**, and **`.rpm`** packages, maintained on a long-term critical-fix channel.
- Install and upgrade `.deb` / `.rpm` packages with your package manager; AppImage can use the in-app updater.
- Some distributions need FUSE 2 to run AppImage: install `libfuse2` (or `libfuse2t64` on newer releases).
- Every release ships a `SHA256SUMS.txt` covering `.deb` / `.rpm` / `.AppImage` (signatures and `latest.json` are excluded). In the download folder run:

  ```bash
  sha256sum -c SHA256SUMS.txt
  ```

- Default data: `~/.local/share/com.local.manga-reader`; cache: `~/.cache/com.local.manga-reader`.

### macOS 12+

- `.dmg` builds are provided for **Apple Silicon (arm64)** and **Intel (x86_64)**. Open the disk image and drag **`Moyu.app`** into Applications.
- The app is not notarised with an Apple Developer ID, so Gatekeeper blocks the first launch. Allow it in either way:
  - Choose “Open Anyway” at the bottom of “System Settings → Privacy & Security”; or
  - Run:

    ```bash
    xattr -cr /Applications/Moyu.app
    open /Applications/Moyu.app
    ```

- Every release ships a `SHA256SUMS.txt` covering both architectures' `.dmg` and `.app.tar.gz`. In the download folder run:

  ```bash
  shasum -a 256 -c SHA256SUMS.txt
  ```

- In-app updates still verify Tauri updater signatures; the missing notarisation does not weaken update integrity checks.
- Default data: `~/Library/Application Support/com.local.manga-reader`; cache: `~/Library/Caches/com.local.manga-reader`.

<details>
<summary><b>Default data and skin pack locations (backup and troubleshooting)</b></summary>

| Content | Windows | Linux | macOS |
| --- | --- | --- | --- |
| Library database `library.db` | `%APPDATA%\com.local.manga-reader` | `~/.local/share/com.local.manga-reader` | `~/Library/Application Support/com.local.manga-reader` |
| Render / online cache | `%LOCALAPPDATA%\com.local.manga-reader` | `~/.cache/com.local.manga-reader` | `~/Library/Caches/com.local.manga-reader` |
| `.moyuskin` packs | `<data dir>\skins\<skin_id>\` | `<data dir>/skins/<skin_id>/` | `<data dir>/skins/<skin_id>/` |

`.mrbackup` contains a sanitised library snapshot, reading progress, statistics, and allowlisted preferences. It **never includes comic files, image caches, or online request headers**.

</details>

<a id="quickstart"></a>

## Quick start

1. Open Moyu and choose “Add folder” or “Add books” to import a manga folder, ZIP, CBZ, or PDF.
2. Double-click a cover to read. Switch between single, double, and webtoon modes at any time; press `P` to re-align a double-page spread.
3. In “Settings → Framed skin”, pick a preset or import your own `.moyuskin` pack.
4. For phone handoff, see the next section.

<a id="web-access"></a>

## LAN reading (Web Access)

1. Open “Settings → LAN reading” on the desktop and choose a transport:
   - **HTTP fast mode**: certificate-free; scan on the same Wi-Fi. Unencrypted, so use it only on a trusted LAN.
   - **HTTPS mode**: a local self-signed CA for encrypted transport, with the same device pairing.
2. Scan the QR code or open the shown LAN address on your phone or tablet.
3. Complete pairing and approve the device on the desktop.
4. Browse the library, read webtoons and PDFs on the phone, and keep progress in sync with the desktop. Conflicts are surfaced for you to choose, never overwritten silently.
5. After closing the main window, Moyu can stay in the system tray and keep serving pages. Stopping the service disconnects every device immediately.

> LAN sessions live in memory only. The app never uploads your library, reading content, or statistics.

<a id="development"></a>
<a id="build"></a>

## Build from source

Requirements: **Node.js 22+**, stable Rust, the Tauri 2 platform dependencies, WebView2 on Windows, and Xcode Command Line Tools on macOS.

```bash
npm ci
npm run tauri dev        # development window
npm run build:community  # unsigned local bundle (no official update artifacts)
```

Full verification:

```bash
npx tsc --noEmit
cargo test --lib --manifest-path src-tauri/Cargo.toml
node tests/qa/run-qa.mjs --suite=static
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for contribution rules and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the architecture overview.

<a id="languages-and-appearance"></a>

## Languages and appearance

- Complete interfaces in Simplified Chinese, Traditional Chinese, English, Spanish, Japanese, and Korean.
- Light, dark, and system-following themes in the Ice-blue Capsule visual system.
- Framed skins and themes are independent: skins own the canvas and frame, while content stays readable.
- See [docs/SKIN_GUIDE.md](docs/SKIN_GUIDE.md) for authoring and sharing `.moyuskin` packs (schema 1 is frozen).

## Security and privacy

- **Local-first by design**: no accounts, no cloud library, no background telemetry, and no upload of reading content.
- Network access happens only on explicit user action: web reading, the in-app browser, and manual update checks.
- Production builds use a strict CSP; the main, recovery, and browser windows have isolated capabilities.
- Report vulnerabilities through [GitHub private security advisories](https://github.com/D-OneXXX/Moyu/security/advisories/new), not a public issue.

See [SECURITY.md](SECURITY.md) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for details.

## License and credits

- Project-owned code and artwork are available under the [MIT License](LICENSE).
- Third-party dependencies, fonts, icons, and PDF.js notices are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [NOTICE.md](NOTICE.md).
- **UnRAR boundary**: the RAR extraction engine derives from UnRAR source and remains subject to its own terms, including the restriction on developing a RAR-compatible archiver or recreating the RAR compression algorithm. Full text: [docs/licenses/unrar-rs.txt](docs/licenses/unrar-rs.txt).
- Licence history for earlier releases: [docs/license-history.md](docs/license-history.md).

<div align="center"><sub>Moyu · Keep the manga you love in your own library.</sub></div>
