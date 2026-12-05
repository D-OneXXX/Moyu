# Contributing to Moyu

Thanks for helping improve Moyu. This project is a local-first desktop manga and PDF
reader: the library, progress, statistics and settings stay on the user's machine.

## Project scope

Moyu deliberately does **not** include:

- accounts, cloud libraries or server-side sync;
- bundled manga sources or DRM circumvention;
- background telemetry or silent uploads;
- automatic fetching or export of third-party cookies.

Network access should remain user-initiated. Features that need a network must explain the
request and stay within this boundary.

## Tech stack

- **Desktop shell:** Tauri 2 + Rust
- **Frontend:** React 19 + TypeScript + Vite
- **Database:** SQLite in WAL mode
- **PDF:** bundled PDF.js (no native PDF dependency)
- **UI:** Tailwind v4 + the project's capsule visual system

## Prerequisites

- Node.js **22+**
- Stable Rust
- Tauri 2 platform dependencies
- WebView2 on Windows

## Run locally

```bash
npm ci
npm run tauri dev
```

The first `tauri dev` run can take a while while Rust dependencies compile.

## Build a local package

```bash
npm run build:community
```

This produces an unsigned local bundle and does not create official update artifacts. Pass
Tauri bundle arguments after `--`, for example:

```bash
npm run build:community -- --bundles appimage
```

## Verification

Run the checks relevant to your change:

```bash
npx tsc --noEmit
cargo test --lib --manifest-path src-tauri/Cargo.toml
npm run test:governance
npm run test:release
node tests/qa/run-qa.mjs --suite=static
```

For frontend or mixed changes, also run the QA suites that match the affected surface. Do not
delete tests, lower assertions, or mark an unexecuted check as passing.

## Six languages and error codes

- User-visible strings live in `src/i18n/messages/*.ts`.
- Every new key must be added to **all six** locales: `zh-CN`, `zh-TW`, `en`, `es`, `ja`, `ko`.
- Do not hard-code Chinese or English text in components, dialogs, toasts or errors.
- Backend errors use stable kebab-case codes and must be localized in
  `src/features/errors/localize.ts`; add the code to the six dictionaries as well.
- Keep capsule containers protected against long Spanish / English words.

## UI conventions

- Capsules stay fully rounded; custom cards and panels use the existing card radius.
- Both light and dark themes must work, including system-following mode.
- Reuse the existing `src/components/ui/` primitives; do not fork a one-off variant.
- Skin layers only paint the canvas and frame; they must never cover content or intercept clicks.
- Reader pages and covers must not show third-party manga artwork in tests or screenshots.

## Privacy and security

- Never log or commit personal paths, book titles, cookies, tokens, request headers or full
  signed URLs.
- Session-level online headers are memory-only and must never be written to SQLite, logs or
  diagnostics.
- Do not add silent network calls, auto-restarts, forced mode changes or background uploads.
- Report vulnerabilities privately through
  [GitHub Security Advisories](https://github.com/D-OneXXX/Moyu/security/advisories/new),
  not a public issue. See [SECURITY.md](SECURITY.md).

## Pull requests

1. Open or pick an Issue first, then create a branch from `main`.
2. Keep the PR limited to one Issue; split unrelated refactors into separate PRs.
3. Link the Issue in the PR body and fill in the PR template.
4. Include the commands you ran and their results. Unrun checks must stay unchecked.
5. Do not push release tags or change release workflows as part of a normal PR; releases are
   handled separately by the maintainer.

## License

By contributing, you agree that your contribution is licensed under the project's
[MIT License](LICENSE). Third-party components keep their own licenses; see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [NOTICE.md](NOTICE.md), including the
UnRAR boundary described in [docs/licenses/unrar-rs.txt](docs/licenses/unrar-rs.txt).
