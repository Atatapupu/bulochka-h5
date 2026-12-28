# Bulochka-h5 (`bulochka-h5`)

[![Listed on Rustyard](https://rustyard.store/badge.svg)](https://rustyard.store/apps/bulochka-h5/)

Independent open-source, strictly local, offline poker analytics engine, stat compiler, popup & HUD workbench, sizing distribution explorer, 13x13 range matrix viewer, hand replayer, and Python research SDK.

> **Disclaimer:** This is an independent open-source project licensed under **AGPL-3.0**. It is **not** affiliated with, endorsed by, or developed by `hand2note.com` (the commercial Hand2Note 3/4 vendor). Bulochka-h5 features optional read-only compatibility with legacy Hand2Note 3 config directories (`Config/`) and PopupStudio `.json` / `.pdpack.json` formats.

---

## Quick Start for Analysts & AI Agents

- Read **[`docs/AGENT-RESEARCH-AND-STATS-GUIDE.md`](docs/AGENT-RESEARCH-AND-STATS-GUIDE.md)** first — it covers creating custom stats/popups via UI (`Popup Editor` & `Stat Builder`), Python SDK, and HTTP API, plus exact `query` / `filter` schemas, research report payloads, and custom Anti-Fraud profiles.
- **Installed MSI bundle (`%LOCALAPPDATA%\Programs\Bulochka-h5\`):** ships `Bulochka-h5.exe`, `pokerdesk.dll`, `bindings/python/pokerdesk.py`, and `docs/AGENT-RESEARCH-AND-STATS-GUIDE.md` ready for offline Python SDK scripts and local HTTP automation (install **Python 3.10+** if running custom `.py` research scripts; no separate CLI binary required).
- **Source builds (`cargo build --release -p pd-cli`):** also produce `target/release/pokerdesk.exe` for headless batch import/stats CLI commands.
- **Contributors:** see **[`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md)** for reproducible local Rust/TypeScript source documentation (`scripts/docs.ps1`), verification commands, and the fork → branch → pull request workflow.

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
- **Native Windows Installer (`crates/pd-installer/`):** Declarative per-user WiX Toolset v5 `.msi` package (`Bulochka-h5-Setup-<version>.msi`) installing to `%LOCALAPPDATA%\Programs\Bulochka-h5` without admin elevation.

---

## Network Privacy & Optional Services

- Core application, `.pddb` storage, stat compiler, popup evaluation, Anti-Fraud, and the offline Python SDK run **100% locally with zero telemetry**.
- Outbound HTTPS traffic happens only on explicit user action:
  - checking for signed releases (on request, or on startup if you agreed to it) or downloading them from `github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`, `bulochka.gg`, or `updates.bulochka.gg`;
  - connecting an optional [bulochka.gg](https://bulochka.gg) account for AI hand evaluation, study-set cloud sync, or publishing/liking popups in the free Community Popup Catalog (browsing and installing catalog popups works without an account, and presigned download URLs are fetched without forwarding bearer credentials).

---

## Memory Guidance for Very Large Databases

- Databases up to **50–100M hands** run smoothly on typical 16–32 GB RAM workstations.
- Segment compaction streams deduplication indexes directly to crash-safe temporary files on disk (`dedup.idx.tmp` / `dedup_masks.bin.tmp`) and bounds active memory by keeping only the active database mounted (`evict_idle_inactive_dbs`), significantly reducing peak RAM on 250M–800M+ hand collections without sacrificing popup speed (**>= 64 GB RAM** remains recommended for smooth multi-hundred-million-hand workflows).

---

## Key Capabilities & Releases

For per-version release notes and signed Windows `.msi` downloads, see **[GitHub Releases](https://github.com/Atatapupu/bulochka-h5/releases)**.

- **Popups, WYSIWYG Editor & Community Catalog:** Fast native popup engine with full Hand2Note 3 `Config/` and `.pdpack.json` compatibility, detached independent popup windows, RU/EN UI without state wipe, collision-safe `.pdpack.json` imports, and a free Community Popup Catalog (gzipped sharing, SHA-256 verification, search/filter, likes).
- **Pots, Positions & Stacks, My Spots & Hand Strength:** Breakdown report across positions, effective/own stacks, pot sizes, pot types, MTT entries (`Bust`, `Re-entry`, `Late reg`), persistent **My Spots** with nested folders and custom line conditions (`spot_stat_spec`), and 1-click **Hand Strength** (`Final / Flop / Turn / River`) drilldown into the replayer.
- **StatBuilder & Exact Sizing/Texture Compiler:** Visual and `expression` stat builder with `size_ranges_bp` `OR` intervals, live `Action / Miss` EV split (`13x13` matrix + hand strip), stale-preview lock guards, positive virtual `board_textures` tags (`unpaired`, `not_monotone`, `no_flush_draw`, `no_straight_draw`, `turn_blank`, `river_blank`), and axis-aware `OR` grouping under default `AND`.
- **Game-Isolated Hand Replayer & Honest Quarantine:** Visual table replayer with collapsed Step 0 opening posts, inline `Raw` hand toggle, strict game-type isolation (`NLH / PLO4 / PLO5 / PLO6`) for live stat tooltips, multi-room parsers (PokerStars, 888poker + BLAST, GG, iPoker, Winamax, WPN, CoinPoker, Chico, ClubGG, Suprema, PartyPoker, PPPoker, Pokerdom, XPoker, VBet, AutopilotPoker), and zero silent hand drops.
- **Anti-Fraud & Spin/BLAST Analytics:** Explainable JSON profiles (`reduce -> prove -> veto`, `--` / `NO_DATA` without zero-imputation), 6-axis player similarity, behavioral detectors (`coseat`, `temporal_handoff`, `h2h_transfer_anomaly`, `softplay_signal`) with CSR single-target scan, and dedicated Spin/BLAST `1-bb` bucket reporting (`cEV/game`, entropy).
- **Python SDK & Agent Automation:** Direct `ctypes` access via `bindings/python/pokerdesk.py` + `pokerdesk.dll` with global `config.sqlite` alias resolution, CSR-filtered `scan_hands_raw(player_id=...)`, `--no-raw` `#Game No` sidecar IDs (`room_hand_id_num`), nested research folders, and `save_research_run` interactive dashboards.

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
gh attestation verify Bulochka-h5-Setup-<version>.msi --owner Atatapupu
```

2. **Verify the Offline Ed25519 Manifest Signature & Installer SHA-256:**

```powershell
# Download latest.json and Bulochka-h5-Setup-<version>.msi from GitHub Releases
cargo run --manifest-path crates/pd-installer/Cargo.toml --bin pd-sign -- verify `
  --pubkey s2JsC4gXSJ+0pIe0qwA5XxlDZwJvwXFbUEtZ/ILAs/8= `
  --manifest latest.json `
  --msi Bulochka-h5-Setup-<version>.msi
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

### Air-Gapped Offline Edition (`Bulochka-h5 Offline`)

For corporate or air-gapped workstations that require full local analytics (popups, stat builder, research reports, Anti-Fraud, hand replayer, config export, and Python SDK) with **zero outbound internet, updater, catalog, or cloud account code compiled in**:

```powershell
# 1. Build offline UI (aliases cloud/update/catalog modules out of the bundle)
Push-Location ui
$env:VITE_OFFLINE_EDITION = '1'
npx vite build --outDir dist-offline
Remove-Item Env:VITE_OFFLINE_EDITION
Pop-Location

# 2. Build offline FFI DLL, CLI, and native desktop launcher
cargo build --release --no-default-features --features desktop-server -p pd-ffi
cargo build --release --no-default-features -p pd-cli
cargo build --release --manifest-path crates/pd-desktop/Cargo.toml --features offline

# 3. Copy the offline UI bundle to dist/ui/dist (or pass --ui-dir ui/dist-offline)
New-Item -ItemType Directory -Force -Path dist/ui | Out-Null
if (Test-Path dist/ui/dist) { Remove-Item dist/ui/dist -Recurse -Force }
Copy-Item ui/dist-offline dist/ui/dist -Recurse -Force
```

On GitHub Actions, trigger **[`.github/workflows/build-offline-msi.yml`](.github/workflows/build-offline-msi.yml)** (`workflow_dispatch` or an `offline-v*` tag) to audit the dependency graph (`0` `reqwest`/`rustls`/`ed25519`), verify `Bulochka-h5.exe` (`ws2_32.dll` and `ShellExecuteW` absent), scan all staged files with `pd-pack --msi-stage ... --offline`, and produce `Bulochka-h5-Offline-Setup-<version>.msi` + `SHA256SUMS-Offline.txt`.

---

## License

This project is licensed under the **GNU Affero General Public License v3.0 (AGPL-3.0)** — see [`LICENSE`](LICENSE) for details.
