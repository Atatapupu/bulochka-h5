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
- **Frontend (`ui/`):** React + TypeScript UI embedded cleanly into the desktop binary.
- **Native Windows Installer (`crates/pd-installer/`):** Declarative per-user WiX Toolset v5 `.msi` package (`Hand2Note5-Setup-<version>.msi`) installing to `%LOCALAPPDATA%\Programs\Hand2Note 5` without admin elevation.

---

## Release Security & Verification

Official Windows installers are built publicly on GitHub Actions ([`.github/workflows/release-windows.yml`](.github/workflows/release-windows.yml)) with reproducible build path remapping, SLSA build provenance attestations, and offline Ed25519 manifest signing (`pd-sign`).

- **Auto-updater behavior:** The app checks `latest.json`, verifies the pinned Key ID, checks the Ed25519 signature (`h2n5-update-manifest-v1`), validates HTTPS download origins (`github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`, `bulochka.gg`), and verifies the `.msi` SHA-256 digest before launching `msiexec`. Updates **never** download or install silently without an explicit click.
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
