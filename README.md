# Hand2Note 5 (`bulochka-h5`)

Independent open-source, strictly local, offline poker analytics engine, stat compiler, popup & HUD workbench, sizing distribution explorer, 13x13 range matrix viewer, hand replayer, and Python research SDK.

> **Disclaimer:** This is an independent open-source project licensed under **AGPL-3.0**. It is **not** affiliated with, endorsed by, or developed by `hand2note.com` (the commercial Hand2Note 3/4 vendor). "Hand2Note 5" here is the desktop application name of this open-source workspace, featuring optional read-only compatibility with legacy Hand2Note 3 config directories (`Config/`) and PopupStudio `.json` / `.pdpack.json` formats.

---

## Quick Start for Analysts & AI Agents

- Read **[`docs/AGENT-RESEARCH-AND-STATS-GUIDE.md`](docs/AGENT-RESEARCH-AND-STATS-GUIDE.md)** first — it covers creating custom stats/popups via UI (`Popup Editor` & `Stat Builder`), Python SDK, and HTTP API, plus exact `query` / `filter` schemas, research report payloads, and custom Anti-Fraud profiles.
- **Installed MSI bundle (`%LOCALAPPDATA%\Programs\Hand2Note 5\`):** ships `Hand2Note 5.exe`, `pokerdesk.dll`, `bindings/python/pokerdesk.py`, and `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` ready for offline Python SDK scripts and local HTTP automation (install **Python 3.10+** if running custom `.py` research scripts; no separate CLI binary required).
- **Source builds (`cargo build --release -p pd-cli`):** also produce `target/release/pokerdesk.exe` for headless batch import/stats CLI commands.

---

## Core Architecture

- **Strict Offline Storage:** All hand histories, databases (`.pddb` memory-mapped segments + WAL SQLite metadata), popups, aliases, and computed results stay strictly on your local disk.
- **Rust + C11 Engine (`crates/`):**
  - `pd-model` & `pd-parsers`: Streaming multi-room hand history parsers + ZIP/7z/RAR archive support and exact cent/chip accounting quarantine (zero silent hand drops).
  - `pd-equity`: C11 7-card evaluator (`crates/pd-equity/csrc/equity_c11.c`, compiled with `-std=c11 -O3 -ffp-contract=off`, no `-ffast-math`), deterministic All-in EV, and PLO evaluation.
  - `pd-storage`, `pd-stats`, `pd-h2n`: Memory-mapped columnar store, canonical stat compiler, H2N3 config & PopupStudio importers, native `.xlsx` exporter.
  - `pd-antifraud`: Declarative multi-layer screening profiles with explainable evidence hands (`--` / `NO_DATA` instead of zero-imputation).
  - `pd-ffi` & `bindings/python`: C ABI shared library (`pokerdesk.dll`) and `ctypes` Python SDK.
  - `pd-server` & `pd-desktop`: Local HTTP/WebSocket API + native Windows WebView2 shell.
- **Frontend (`ui/`):** React + TypeScript UI (offline bundled Archivo fonts, zero external CDN requests) shipped alongside the native desktop binary in `ui/dist/`.
- **Native Windows Installer (`crates/pd-installer/`):** Declarative per-user WiX Toolset v5 `.msi` package (`Hand2Note5-Setup-<version>.msi`) installing to `%LOCALAPPDATA%\Programs\Hand2Note 5` without admin elevation.

---

## Network Privacy & Optional Services

- Core application, `.pddb` storage, stat compiler, popup evaluation, Anti-Fraud, and the offline Python SDK run **100% locally with zero telemetry**.
- Outbound HTTPS traffic happens only on explicit user action:
  - checking or downloading signed releases from `github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`, `bulochka.gg`, or `updates.bulochka.gg`;
  - connecting an optional [bulochka.gg](https://bulochka.gg) account for AI hand evaluation, study-set cloud sync, or publishing/liking popups in the free Community Popup Catalog (browsing and installing catalog popups works without an account, and presigned download URLs are fetched without forwarding bearer credentials).

---

## Memory Guidance for Very Large Databases (`v5.0.44`)

- Databases up to **50–100M hands** run smoothly on typical 16–32 GB RAM workstations.
- Starting in **`v5.0.44`**, segment compaction streams deduplication indexes directly to crash-safe temporary files on disk (`dedup.idx.tmp` / `dedup_masks.bin.tmp`) and bounds active database memory by keeping only the active database mounted in memory (`evict_idle_inactive_dbs`), significantly reducing peak RAM on 250M–800M+ hand collections without sacrificing popup speed (**>= 64 GB RAM** remains recommended for smooth multi-hundred-million-hand workflows).

---

## What's New in `v5.0.47`

- **13x13 Matrix & Categories EV Split:** `Action`, `Miss`, and `All` tabs in `CellInspectorDrawer` now compute separate mean EV values strictly from each slice (`action_ev_bb_mean`, `miss_ev_bb_mean`) while keeping the hand-strip `Net` column clean.
- **StatBuilder `OR` Sizing & Safeguards:** Combining primary (`min/max_size_bp`) and additional (`size_ranges_bp`) sizing ranges now compiles as `OR` instead of empty `AND`; clearing primary fields or adding `OR` ranges keeps the modal open, and stat-chip insertion after `Value(`/`Cases(`/`Opps(` avoids double-wrapping.
- **Startup, Database & Export Fixes:** Clean no-DB launches emit zero HTTP 400 calls/toasts, switching to an empty DB clears stale `Freezeout` format badges, post-rollback/compaction player counts reflect live hands (`count_live_players`), rollbacks/deletes use dark in-app modals, and web config export triggers an instant Blob download without blocking.
- **Popups, Editor, Catalog & Detached Popout:** Toggling `RU ↔ EN` no longer wipes evaluated popup stats or resets `Auto XX%` zoom labels; `+ Pair (Label+Stat)` in `PopupEditor` appends cleanly below without overwriting occupied cells and keeps matching left labels in sync; `PopupCatalogModal` filters trigger fresh queries; detached popup windows sync `page_id` / subject URL parameters via `history.replaceState`.
- **Reports, Replayer, AntiFraud & Polish:** `PotsReportPanel` hides tournament-only `Bust (MTT)` controls in Cash and aligns MTT header `Re-entry` / `Late reg` metrics; saved `ReportCanvas` tables display localized column headers, conditional `Δ`/`n/N` toggles, side-by-side desktop sidebar layout, and proper pluralization; `VisualTableReplayer` refines 9-max badge coordinates, binds `Eff. stack` to chip/bb units, and clarifies Step 0 center + total pot; `AntiFraud` reveals all 6 similarity axes directly with translated `account_change_candidate` signals; unified single-chevron `<PdSelect>` controls and calm neutral updater status when local builds are newer than the published release.

---

## What's New in `v5.0.46`

- **Pots, Positions & Stacks Report:** Fixed `EV bb` column header sorting (now sorts by `EV bb` instead of `EV Δ`), added an optional `EV Δ` column, and made the `Total` row clickable to inspect & sort hands across all positions.
- **Hand Replayer Start State:** Mandatory opening posts (antes, blinds, straddles, dead blinds, splash) now collapse into initial `Step 0 / N` at the left edge of the scrubber so replay starts cleanly at the first real decision.
- **Inline Raw Hand Toggle:** Added a one-click `Raw` toggle next to `Copy` inside `PlainHandCard` to inspect selectable raw hand history text inline and return to the structured card.
- **H2N3 `.alias` Import Improvements:** Added `.aliasl` support, preserved distinct aliases sharing the same internal ID, merged duplicate-name `.alias` files without overwrite loss, added fast fresh `Aliases/` scanning (`POST /api/aliases/scan-h2n`), mapped `PokerKing (62)` to WPN, and added trimmed case-insensitive within-room player matching.
- **Independent Detached Popup Windows:** Removed `Sync Tabs` / `BroadcastChannel` tab coupling so detached popup windows stay 100% independent.
- **Reliable UI Refresh After Updates:** Added strict `Cache-Control: no-store` headers on HTML/API responses, automatic WebView2 HTTP/bytecode cache invalidation on app version or `index.html` change (preserving `Local Storage`), and MSI `CompanionFile` + stale legacy asset cleanup on upgrades.

---

## What's New in `v5.0.45`

- **StatBuilder Sizing Ranges Preserved & Editable (`size_ranges_bp`):** Loading and saving custom stats in StatBuilder now preserves all multi-interval sizing rules (`size_ranges_bp`), renders and edits `OR` sizing ranges directly in the builder, and normalizes legacy sizing basis aliases cleanly.
- **StatBuilder Stale-Preview Guard & Label Lock:** Changing builder conditions or formulas after a preview now dims the prior card with a clear **Conditions changed** indicator, locks the card header to the previously evaluated stat name until recalculated, and offers a 1-click inline **Recalculate** action.
- **Popup Import Name-Conflict Policy:** Importing `.pdpack.json` packs or H2N3 / PopupStudio popups no longer silently overwrites same-named popups. `.pdpack.json` imports run a zero-write `dry_run` pre-check and pass through in 1 click when there are no collisions, or let you choose **Keep both `(2)`**, **Overwrite existing**, or **Skip conflicting** (configurable in Settings and `Импорт H2N3`).
- **Python SDK Global Alias Support (`config.sqlite`):** `PokerDesk.eval_stats`, `inspect_cell`, and `preview_stat` now resolve global aliases stored in `config.sqlite` across `alias_name`, `alias_id`, and `subject: {"kind": "alias", ...}` (with automatic fallback to legacy DB-local aliases), alongside new `list_aliases()` and `resolve_alias()` SDK helpers.

---

## What's New in `v5.0.44`

- **Free Community Popup Catalog:** Browse, search, filter by game format (`Cash`, `MTT`, `PLO`, `Spin`, `Other`) and table size (`HU`, `6-max`, `8-max`, `9-max`, `Any`), sort by installs/rating/newest, and install community popups (+ bundled custom stats) in 1 click directly from the Popups workspace via `bulochka.gg`. Includes gzipped single-popup publishing, SHA-256 download verification, collision-safe local naming, encrypted commercial H2N3 pack protection, explicit public author nickname prompting, idempotent likes, versioning (`PUT`), and author deletion.
- **Compaction Memory & Multi-DB Scaling:** Compaction streams deduplication entries and update masks directly to disk instead of buffering full tables in heap RAM, filters live-hand overlays cleanly, and evicts idle inactive `.pddb` handles when switching active databases.
- **Non-Intrusive `summary_dirty` Counter Refresh:** Databases whose player summaries need recomputation now display a calm inline **Refresh counters** action (`POST /api/databases/rebuild-summary`) instead of auto-stalling big databases or spamming error banners.
- **Offline Cloud Study-Set Delete Queue:** Deleting a synced study set while offline queues reliably in SQLite (`pending_study_set_deletes`) and reconciles cleanly on the next sync without reviving deleted sets.

---

### Previous Release (`v5.0.43`)

- **Security Hardening:** Strict localhost `Host` / `Origin` / `Sec-Fetch-Site` / `Referer` enforcement blocking cross-site browser requests and DNS rebinding, strict `https://bulochka.gg` API allowlist, offline bundled `Archivo 800` fonts, and bundled `AGPL-3.0` `LICENSE`.
- **Detached Popup Windows:** Pop out any player, alias, cohort, or pool popup into its own window for side-by-side comparison, complete with an independent subject picker and live `BroadcastChannel` **`Sync Tabs`** mode.
- **Strict Street-Order Quarantine & Math Fixes:** Malformed hand histories with out-of-order streets (e.g. Turn before Flop) or invalid boards now go directly to visible Quarantine; fixed ClubGG `Meta` street replay stops, batch `need_after_hero_fold` independence, `cashout_fee_units` imbalance masking, and multi-room archive framing (`Chico`, `WPTGlobal`, `Suprema`).
- **Aliases Bulk UX & Selective H2N3 Import:** Unified alias pane with `All` / `With hands` / `Empty` chips, Shift+click range checkboxes, sticky batch delete via dark confirmation modal, multi-line nick entry, and selective `.alias` preview before importing from Hand2Note 3.
- **Study Spots Folders & `bulochka.gg` Cloud Sync:** Nested folders with drag-and-drop, pinned **Single Evaluations**, and bidirectional cloud sync for `/evaluate` records and thematic study sets.
- **UI Polish & Full RU/EN Localization:** React `ErrorBoundary`, non-zero `--` honest missing-data rendering, responsive numeric inputs, and complete RU/EN translation sync across windows.

---

## Release Security & Verification

Official Windows installers are built publicly on GitHub Actions ([`.github/workflows/release-windows.yml`](.github/workflows/release-windows.yml)) with reproducible build path remapping, SLSA build provenance attestations, and offline Ed25519 manifest signing (`pd-sign`).

- **Auto-updater behavior:** The app checks `latest.json`, verifies the pinned Key ID, checks the Ed25519 signature (`h2n5-update-manifest-v1`), validates HTTPS download origins (`github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`, `bulochka.gg`, `updates.bulochka.gg`), and verifies the `.msi` SHA-256 digest before launching `msiexec`. Updates **never** download or install silently without an explicit click.
- **Pinned Offline Release Signing Key:**
  - Key ID: `c7ade72c`
  - Public Key (Base64): `s2JsC4gXSJ+0pIe0qwA5XxlDZwJvwXFbUEtZ/ILAs/8=`

### Verify an Official Release Locally

1. **Verify GitHub SLSA Build Provenance (requires [GitHub CLI `gh`](https://cli.github.com/)):**

```powershell
gh attestation verify Hand2Note5-Setup-<version>.msi --owner Atatapupu
```

2. **Verify the Offline Ed25519 Manifest Signature & Installer SHA-256:**

```powershell
# Download latest.json and Hand2Note5-Setup-<version>.msi from GitHub Releases
cargo run --manifest-path crates/pd-installer/Cargo.toml --bin pd-sign -- verify `
  --pubkey s2JsC4gXSJ+0pIe0qwA5XxlDZwJvwXFbUEtZ/ILAs/8= `
  --manifest latest.json `
  --msi Hand2Note5-Setup-<version>.msi
```

---

## Building from Source (Windows)

### Prerequisites

- **Rust** (`stable`, `x86_64-pc-windows-gnu` toolchain)
- **MinGW-w64 GCC** (POSIX UCRT, matching `pd-equity` C11 build)
- **Node.js** `20+` and `npm`
- **Python `3.10+`** (optional, for running custom `.py` research scripts via UI or SDK)
- **WiX Toolset CLI `v5.0.2`** (required only if packaging the `.msi` via `scripts/release.ps1`)
- **WebView2 Runtime** (preinstalled on Windows 10/11)

### Build UI, Run Tests & Run Desktop App

```powershell
# 1. Build frontend bundle
Push-Location ui
npm ci
npm run build
Pop-Location

# 2. Run Rust workspace tests
cargo test --workspace

# 3. Build Python FFI DLL, CLI binary (pokerdesk.exe) and native desktop executable
cargo build --release -p pd-ffi -p pd-cli
cargo build --release --manifest-path crates/pd-desktop/Cargo.toml

# 4. (Optional) Build declarative per-user .msi installer with WiX v5
.\scripts\release.ps1
```

---

## License

This project is licensed under the **GNU Affero General Public License v3.0 (AGPL-3.0)** — see [`LICENSE`](LICENSE) for details.
