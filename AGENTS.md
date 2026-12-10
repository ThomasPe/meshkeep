# Working on Meshkeep (for coding agents and humans)

Read `docs/README.md` first; the spec (`docs/spec/`) and the decisions (`docs/decisions/`)
are binding. This file is the operating manual.

## Stack

- **Shell:** Tauri 2 (`src-tauri/`), Rust 2021. Commands are thin wrappers over the engine.
- **Engine:** `crates/engine` (`meshkeep-engine`), shell-agnostic. Scanner, sidecars, SQLite
  index with FTS5, watcher, hashing, 3MF inspection, thumbnail cache bookkeeping, favorites
  (`collections.json`), rename and trash-delete, AI metadata suggestions (`ai.rs`: provider
  trait, Anthropic, OpenAI and Gemini clients over reqwest, mock, response cache). No Tauri
  imports allowed here.
- **Frontend:** React 19 + TypeScript + Vite 7, Tailwind CSS 4, shadcn-style components in
  `src/components/ui` (copied source, Radix primitives), TanStack Query + Virtual, zustand,
  i18next, Three.js. Visual direction D "Gallery" (ADR-0002); tokens in `src/styles/globals.css`.
- **Tests:** `cargo test` (engine), Vitest (`tests/unit`), Playwright UI tests in browser
  mode against the mock backend (`tests/ui`), WebdriverIO E2E against the real app in test
  mode (`tests/e2e`).

## Commands

```bash
npm ci                      # .npmrc sets legacy-peer-deps (npm 10 peer-resolution bug)
npm run tauri:dev           # app with hot reload
npm run dev                 # frontend only, browser mode with the mock backend (http://localhost:1420)
cargo test                  # engine + shell crates
npm run typecheck && npm run lint && npm test
npx vite build && npm run test:ui          # Playwright UI tests (needs `npx playwright install chromium` once)
npm run tauri:build:e2e && npm run test:e2e   # real-app E2E (Windows/macOS/Linux+Xvfb)
npm run tauri:build:store && ./msix/build-msix.ps1 && ./msix/sideload-test.ps1   # Windows: MSIX round trip
```

Build flavors are cargo features on `src-tauri`: none (dev), `e2e` (WebDriver plugins +
test seams), `updater` (private builds; `tauri.updater.conf.json` = stable channel,
`tauri.updater.dev.conf.json` = dev channel), `store` (Microsoft Store, never with the
updater). Every push to `main` publishes self-updating dev builds for Windows and macOS
(unsigned, Apple Silicon) to the `dev` pre-release (`dev-channel.yml`, one feed per
platform, newest push wins); working branches run CI only and reach testers when they are
merged. `docs/store/README.md` has the whole pipeline.

## Rules that are not negotiable (from the spec)

1. **Scanning never writes.** `project.yaml` is created on the user's first edit only.
2. **Sidecar writes are atomic and conflict-checked.** Pass the `sidecar_stamp` you read;
   handle `sidecar_conflict` in the UI (reload or overwrite, user's choice; `useSidecarSave`
   and `SidecarConflictDialog` do it for every save path). Reload reads the project from
   its folder (`reload_project`), not from the index, which may be behind the file. Every file the engine owns is
   written through `fsutil::write_atomic` (temp file, flushed to disk, renamed). The stamp's
   `mtime_unix_nanos` is a decimal string on the wire: as a JSON number it exceeds 2^53 and
   JavaScript rounds it, which made every second save conflict.
3. **Offline roots keep their projects.** Never delete index rows because a path is missing.
4. **The frontend never touches the file system.** Everything goes through engine commands
   with explicit capabilities; no `fs` plugin exposure.
5. **Every user-facing string goes through `t()`**, and `de.json` mirrors `en.json`
   (a unit test enforces parity; the lint rule `meshkeep/no-literal-text` rejects literal
   text and labels in `.tsx`). What the engine reports to the user comes with a code or a
   kind the window has words for (`AppError.code`, `LibraryRoot.last_error_kind`), not only
   an English message.
6. **Heavy work stays off the UI thread:** geometry parsing and thumbnail rendering in Web
   Workers (main-thread fallback only where a webview has no WebGL in workers), hashing and
   scanning in Rust. Render the viewport on demand, not in a free-running loop.
7. **Stable selectors:** interactive elements that tests touch carry `data-testid`.
8. **Deletes go to the OS trash** (`trash` crate), never `remove_dir_all`, and only after a
   confirmation in the UI. Tests inject a plain remover via `Engine::set_deleter`.
9. **Imports write only after confirmation.** `analyze_import` is read-only; `execute_import`
   validates every target (name rules, collisions) before the first byte is written.
   `_Inbox` and `_Originals` below a root belong to the app and are never projects.
10. **Thumbnails are a cache, never library content.** PNGs live in `<data dir>/thumbs/`,
   keyed per project + source file, invalidated by source size/mtime (see
   `docs/spec/02-domain-model.md`). The frontend reads them through `read_thumbnail` only.
11. **AI assistance is opt-in and never writes** (ADR-0003). No request leaves the machine
   without a key; the key lives in the OS credential store (`src-tauri/src/keys.rs`, one
   entry per provider, and a call only ever gets the configured provider's), never in
   `settings.json`, logs or the feedback excerpt. Only the thumbnail PNG, file names and sizes,
   README/license text (files named `README`, `LICENSE`, `LICENCE` or `COPYING`, alone or
   with a language or a license's name after it, as in `README.de.md` and `LICENSE-MIT`; no
   other text file), the current sidecar and the library's tag vocabulary are sent, never model
   geometry and not where the project lies in the library; `AiSent` reports all of it and
   the dialog lists it. The engine
   validates the JSON answer; the user ticks fields in a dialog and the result goes through
   the normal sidecar save with its stamp. Answers are a cache (`<data dir>/ai-cache/`).
   The MCP tool `suggest_metadata` is the same call for an agent, behind its own switch
   (`allow_ai`); it returns the proposal and writes nothing.

## Definition of done for a backlog item

A feature is done when its acceptance criteria are verified by an automated test at the
right level, and all of these pass locally:

- `cargo fmt --all --check && cargo clippy -p meshkeep-engine --all-targets -- -D warnings && cargo test`
- `npm run typecheck && npm run lint && npm test && npx vite build && npm run test:ui`
- For anything touching the shell or disk behaviour: `npm run test:e2e` against a fresh
  e2e build (CI runs it on Windows; locally on Linux use `xvfb-run`).

Add or extend tests in the same change. Prefer the cheapest level that proves the
behaviour: engine unit test > UI test in browser mode > real-app E2E.

## Logging and diagnostics

`tauri-plugin-log` writes `meshkeep.log` to the app log dir (5 MB, three generations) and
stdout; engine code logs through `tracing` (the `log` bridge is on). `src-tauri/src/diag.rs`
logs panics before the default hook. The engine is shared as `SharedEngine`
(`crates/engine/src/lock.rs`): `lock()` works like a mutex but warns, with the caller's
location, when a wait or a hold exceeds a second. Keep heavy work out of the lock, and keep
sync commands on `#[tauri::command(async)]` so the window thread never waits for it. A scan
the shell starts on its own (at start, after a missing folder) goes through
`SharedEngine::scan_root`, which reads the disk without the lock. MCP
write tools log one line each (`crates/engine/src/mcp.rs`). The Settings Diagnostics card
exports a zip (`crates/engine/src/diagnostics.rs`: logs, redacted `settings.json` and
`roots.json`, environment, data-dir listing); secrets are redacted by key name and user
folders become `~`. The spec allows no telemetry or crash upload, so this package is the
only way evidence travels. In test mode `MESHKEEP_PICK_SAVE_DIR` answers its folder picker.

## Command-line modes

`meshkeep --mcp [url] [token]` runs no window: it is the stdio MCP bridge that forwards
each line on stdin to the running app's endpoint (default `http://127.0.0.1:7340/mcp`)
and prints the answer (ADR-0004). Nothing but protocol lines may go to stdout in that
mode; a long tool's progress reaches the client as `notifications/progress` lines, which
the endpoint streams to the bridge as server-sent events (a tool that takes long reports
through the `Progress` it is handed in `mcp.rs`). In an MSIX install clients start it through the app execution alias `meshkeep.exe`
(`msix/AppxManifest.xml`), the only path that survives a Store update; Settings picks the
command with `mcp_bridge::client_command`. The endpoint itself lives in
`src-tauri/src/mcp_host.rs`; the tools in
`crates/engine/src/mcp.rs`, where every new tool needs a test and, if it writes, the
`allow_writes` gate (deleting tools the `allow_deletes` gate on top, trash only, with
`dry_run`). A writing tool belongs in `is_write_tool`: that is what gates it and what puts
its calls into the journal the window shows (`audit.rs`, `<data dir>/mcp-audit.jsonl`);
it reports what it changed through `changes` and names the projects in its result. Library conventions (`crates/engine/src/conventions.rs`) are per root in
`.meshkeep/conventions.yaml`; a rule the engine enforces belongs in `check_conventions`.

A project file is not always a file on disk: in a packed project (LIB-9) it is an entry of
the project's zip. Code that needs a file's bytes goes through `Engine::locate` (then
`Located::read`, `read_head`, `sha256` or `materialize`); `resolve_file` is only for
operations that need a real path and refuses packed entries.

## Test mode (real app)

`--test-mode` or `MESHKEEP_TEST_MODE=1` isolates app data (`MESHKEEP_DATA_DIR` or a temp
dir), seeds and scans `MESHKEEP_FIXTURE_ROOT` if set, and lets `MESHKEEP_PICK_FOLDER`
answer the native folder picker and `MESHKEEP_PICK_FILES` (`;`-separated) the import
picker. `MESHKEEP_AI_MOCK` (`ok`, `unauthorized`, `rate_limited`, `invalid`, `unavailable`) swaps the
hosted AI client for canned answers; the key gate stays, and the key is held in memory for the
process. The single-instance guard is off in test mode unless `MESHKEEP_SINGLE_INSTANCE=1`
(the E2E suite sets it, to test the guard); the e2e build has its own identifier
(`src-tauri/tauri.e2e.conf.json`), so an installed Meshkeep and a test run do not end each
other. `fixtures/import` holds a bundle zip and a loose STL for import tests.
`fixtures/library` is the deterministic sample library:
tiny ASCII STLs, an OBJ, a PrusaSlicer-style 3MF with an embedded preview, one proper
sidecar, one malformed sidecar, one nested sidecar, an attachment, ignored files.
Browser mode (`npm run dev`, Playwright) uses the mock backend, which synthesizes STL, OBJ,
3MF and image bytes so parsers, viewer and the thumbnail pipeline run for real there too;
`?ai=unauthorized|rate_limited|invalid|unavailable` makes its AI calls fail that way. `?showcase=en|de`
swaps the test library for the sample library of the Store and website screenshots.

## Conventions

- Rust: `rustfmt` defaults, clippy clean, `thiserror` enums, no `unwrap` outside tests
  except on mutex locks. Return typed errors; the shell maps them to `AppError { code }`.
- TypeScript: strict, no `any`, named exports, components in PascalCase files, hooks in
  `use*`. Types in `src/lib/types.ts` mirror the Rust structs field by field, by hand: a
  change to a struct or a command updates both sides in the same commit. Generating them
  from Rust is planned as a change of its own (#109), not as part of a feature.
- Tooling: Claude Code is the primary agent, Copilot secondary; both follow this file.
  Package manager is npm (lockfile committed).
- Commits: imperative subject, body explains why.
- Do not add dependencies without a line in the PR description saying why.
- License: PolyForm Noncommercial 1.0.0 (`LICENSE`, required notice in `NOTICE`); the Store build ships under the
  copyright holder's own terms. New dependencies must be permissively licensed (MIT,
  Apache-2.0, BSD, ISC, MPL-2.0 file-level); no GPL/AGPL/LGPL-static, no "noncommercial"
  third-party code. External contributions fall under the grant in `CONTRIBUTING.md`.

## Where things are

| Area | Path |
|---|---|
| Spec, backlog, ADRs | `docs/` |
| Engine | `crates/engine/src/{scan,sidecar,index,watch,roots,collections,settings,import,threemf,thumbs,engine}.rs` |
| Import staging, inbox, collections UI | `src/features/import/`, `src/features/library/{InboxView,CollectionDialogs}.tsx` |
| MCP server | `crates/engine/src/{mcp,audit}.rs`, `src-tauri/src/{mcp_host,mcp_bridge}.rs`, `McpCard` and `McpAuditCard` in `src/features/settings/McpSection.tsx` |
| AI assistance | `crates/engine/src/ai.rs`, `src-tauri/src/keys.rs`, `src/features/library/SuggestDialog.tsx`, `AiCard` in `src/features/settings/AiSection.tsx` |
| MSIX packaging, Store docs | `msix/`, `docs/store/` |
| Icon drawings and generator (`npm run icons`) | `src/assets/brand/`, `scripts/generate-icons.mjs` |
| Store and website screenshots (`npm run screenshots`), showcase library | `scripts/store-screenshots.mjs`, `src/lib/backend/showcase.ts`, `docs/store/screenshots/` |
| Settings screen | `src/features/settings/SettingsPage.tsx` (navigation of areas), one `*Section.tsx` per area; the areas and their addresses (`#/settings/<area>`) are `SETTINGS_SECTIONS` in `src/lib/router.ts`. A new card goes into the area it belongs to; a link to a setting names its area (`navigate({ page: 'settings', section })`) |
| Shell commands and events | `src-tauri/src/{commands,state}.rs` |
| Backend facade (Tauri vs mock) | `src/lib/backend/` |
| Mesh parsers (STL, OBJ, 3MF) and workers | `src/lib/mesh/`, `src/workers/{mesh,thumb}-worker.ts` |
| Thumbnail pipeline (queue, renderer, object-URL cache) | `src/lib/thumbs/` |
| Screens | `src/features/{welcome,library,project,settings}` |
| Design tokens | `src/styles/globals.css` |
| i18n | `src/i18n/{en,de}.json` |
| Tests | `tests/{unit,ui,e2e}`, `crates/engine/tests` |
| CI | `.github/workflows/ci.yml` |
