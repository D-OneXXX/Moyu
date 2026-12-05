# Security Policy

## Supported versions

Security fixes are applied to the latest published Moyu release.

- **Windows** follows the regular GitHub Releases channel.
- **Linux** follows the long-term critical-fix channel for high-severity security and
  crash-level issues.

Older releases may continue to work, but they do not receive security updates.

## Reporting a vulnerability

Please use GitHub’s private vulnerability reporting:

**https://github.com/D-OneXXX/Moyu/security/advisories/new**

Do not open a public issue for a vulnerability, and do not publish proof-of-concept details
before a fix is available.

A useful report includes:

- Moyu version (shown in **Settings → About & maintenance**).
- Operating system and package type (NSIS, deb, rpm, or AppImage).
- A clear description of the impact and affected component.
- Minimal reproduction steps.
- Whether the issue requires a malicious local file, a malicious remote URL, or user action.

Please remove the following before submitting:

- Personal directory paths and book titles.
- Cookies, authorization headers, tokens, or session values.
- Full URLs that contain private query parameters.
- Contents of your library or diagnostic snapshots that are not necessary to explain the issue.
- Third-party manga pages or other copyrighted artwork.

## Local security model

Moyu is local-first: there is no account system, no cloud library, no background telemetry,
and no upload of reading content, library records or statistics.

- **CSP and capabilities.** Production builds use a strict Content Security Policy. The main,
  recovery and embedded browser windows receive separate Tauri capability sets; the browser
  window accepts only `http` / `https` navigation and must not return to the application’s
  local origin.
- **Updates.** Update checks are manual. Release artifacts and manifests are verified with the
  configured Tauri Updater key (Minisign-format signature). The app does not silently restart
  or overwrite a running binary in memory. Linux `.deb` / `.rpm` installs are updated through
  the system package manager; AppImage can use the in-app updater. The Windows installer is
  not Authenticode-signed, so Windows may show a SmartScreen warning.
- **LAN reading (Web Access).** The LAN service is started explicitly by the user, and both
  transports require device pairing. HTTP mode is unencrypted and intended only for trusted
  networks; HTTPS mode adds a local CA and encrypted transport. Pairing, session tokens and
  device sessions live in memory only and are cleared when the service stops or the app exits.
  The root CA is generated on-device; leaf private keys are memory-only and never persisted or
  logged. An optional root-key backup is passphrase-protected with Argon2id and AEAD.
- **Database and backups.** Library data lives in local SQLite with WAL, foreign keys and a busy
  timeout. `.mrbackup` contains a sanitized database snapshot and allowlisted preferences; it
  excludes image caches, online headers, proxies, cookies, filter events and internal version
  markers.
- **Online reading.** Online requests are initiated by the user. Redirects and resolved hosts
  are checked against loopback, private, link-local and cloud-metadata ranges in release builds.
  The app does not programmatically read, export or upload third-party cookies; any authorized
  login state stays inside the assisted browser’s isolated WebView profile, which the user can
  clear from the app.

## Scope

Reports are especially useful for:

- The updater, release signature verification, and update staging.
- Archive parsing, path handling, and local file deletion boundaries.
- Online fetching, redirect handling, and SSRF protections.
- The embedded browser window and navigation restrictions.
- Session-header handling, LAN pairing and diagnostic/log redaction.
- Capability permissions, CSP regressions, and backup/restore boundaries.

Reports are reviewed on a best-effort basis. This policy does not create a service-level
agreement or authorize testing against systems or data you do not own.

## Thank you

Good-faith reports help keep local-first reading safe. Please include only the minimum data
needed to reproduce the issue.
