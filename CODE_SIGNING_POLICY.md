# Code Signing Policy

## Program Attribution & Current Status

**Current status:** Bulochka-h5 is applying to the SignPath Foundation open-source code signing program. Authenticode signing via SignPath is **pending program approval**; until approval is granted and active in CI, official Windows releases are verified via GitHub SLSA build provenance attestations and offline Ed25519 manifest signing (`pd-sign`).

Free code signing provided by [SignPath.io](https://signpath.io), certificate by [SignPath Foundation](https://signpath.org).

---

## Signing Scope & Exclusions

### Planned Signed Artifacts (built from this repository)

Once SignPath Foundation signing is active, the following artifacts produced by the official release pipeline will be signed:

- `Bulochka-h5-Setup-<version>.msi` — primary per-user Windows installer
- `Hand2Note5-Setup-<version>.msi` — legacy upgrade-bridge copy of the identical installer
- `Bulochka-h5.exe` — native Windows desktop launcher
- `pokerdesk.dll` — core analytics engine library
- `pokerdesk.exe` — headless CLI binary (when distributed)

### Excluded Artifacts

- **Third-party binaries:** `WebView2Loader.dll` retains Microsoft's original Authenticode signature and is never re-signed.
- **User data:** local `.pddb` databases, SQLite metadata, popups, and hand histories are never sent to SignPath or signed.
- **Unreviewed builds:** pull-request builds, forks, and non-release branches are never signed.

---

## Build Provenance & Release Process

1. All official release binaries and `.msi` installers are built exclusively on GitHub-hosted `windows-latest` runners via [`.github/workflows/release-windows.yml`](.github/workflows/release-windows.yml) with reproducible build path remapping.
2. Unsigned build outputs are uploaded with `actions/upload-artifact`, verified by automated PE import/manifest checks and WiX validation (`wix msi validate`), and attested with SLSA build provenance (`actions/attest-build-provenance`).
3. Release update manifests (`latest.json`) are signed offline with the pinned Ed25519 release key (Key ID `c7ade72c`, public key `s2JsC4gXSJ+0pIe0qwA5XxlDZwJvwXFbUEtZ/ILAs/8=`).
4. Upon SignPath approval, release artifacts will be submitted directly from GitHub Actions via `signpath/github-action-submit-signing-request`, and every production signing request will require manual approval from a designated Approver before publication.

---

## Team Roles & Security

| Role | Members | Responsibilities |
| --- | --- | --- |
| **Authors / Committers** | [@Atatapupu](https://github.com/Atatapupu) | Maintain source code and build workflows in version control. |
| **Reviewers** | [@Atatapupu](https://github.com/Atatapupu) | Review all external pull requests before merge; PR workflows never access signing credentials. |
| **Approvers** | [@Atatapupu](https://github.com/Atatapupu) | Manually review and approve every production release signing request in SignPath. |

- Multi-Factor Authentication (MFA / 2FA) is mandatory on GitHub and SignPath.io for all team members with repository or signing access.

---

## Privacy Policy & Network Behavior

The core Bulochka-h5 application, `.pddb` storage engine, stat compiler, popup evaluation, Anti-Fraud engine, and offline Python SDK operate **100% locally with zero telemetry, zero crash reporting, and zero tracking**.

> This program will not transfer any user information to other networked systems unless specifically requested by the user or the person installing or operating it.

Optional network features (transparent disclosure):

1. **Update check (`Settings -> Auto-check for updates`, toggleable off, or manual button):** performs a read-only HTTPS GET of `latest.json` from GitHub Releases (`github.com` / `objects.githubusercontent.com` / `release-assets.githubusercontent.com`, or optional `bulochka.gg` / `updates.bulochka.gg` fallback) and sends no personal data, account IDs, or hand histories. Installer downloads and MSI execution happen strictly on explicit user click after pinned Ed25519 signature and SHA-256 verification.
2. **Optional [bulochka.gg](https://bulochka.gg) services:** AI hand evaluation, study-set cloud sync, and publishing/liking popups in the Community Popup Catalog run only when the user explicitly requests them. Browsing and installing public catalog popups works without an account, and presigned download URLs are fetched without forwarding bearer credentials.

### Clean Installation & Uninstallation

- The `.msi` installer installs per-user into `%LOCALAPPDATA%\Programs\Bulochka-h5` without administrator elevation and makes no hidden system changes.
- Users can repair or cleanly uninstall Bulochka-h5 at any time via Windows **Installed Apps** or by running the `.msi` Maintenance dialog. Uninstallation removes application binaries and shortcuts while preserving user databases and settings.

---

## Local Verification

Once Authenticode signing is active, verify the embedded signature in PowerShell:

```powershell
Get-AuthenticodeSignature .\Bulochka-h5-Setup-<version>.msi | Format-List Status, SignerCertificate
```

Current verification (available for all releases):

```powershell
# 1. Verify GitHub SLSA build provenance
gh attestation verify Bulochka-h5-Setup-<version>.msi --owner Atatapupu

# 2. Verify offline Ed25519 manifest signature and MSI SHA-256
cargo run --manifest-path crates/pd-installer/Cargo.toml --bin pd-sign -- verify `
  --pubkey s2JsC4gXSJ+0pIe0qwA5XxlDZwJvwXFbUEtZ/ILAs/8= `
  --manifest latest.json `
  --msi Bulochka-h5-Setup-<version>.msi
```

---

## License

Bulochka-h5 is licensed under the **GNU Affero General Public License v3.0 (AGPL-3.0)** — see [`LICENSE`](LICENSE). It is OSI-approved open source with no commercial dual-licensing and no proprietary code.
