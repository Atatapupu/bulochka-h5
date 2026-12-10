# Local Documentation and Contribution Workflow

This workflow keeps generated documentation files out of Git, keeps production `ui/` dependencies cross-platform and minimal, and sends changes upstream through a fork and pull request rather than pushing directly to `main`.

## Prerequisites

- Rust stable with the `x86_64-pc-windows-gnu` toolchain.
- MinGW-w64 GCC (WinLibs POSIX + UCRT runtime); both `gcc` and `windres` must be available.
- Node.js 20+ (Node.js 22 matches CI) and `npm`.
- Git. GitHub CLI (`gh`) is optional and simplifies fork setup and pull requests.

`scripts\docs.ps1` automatically checks standard user install locations for Rustup (`$env:USERPROFILE\.cargo\bin`) and the WinLibs WinGet package when the active shell `PATH` has not been reloaded yet.

## Generate Local Source Documentation

From the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\docs.ps1 -Open
```

The script performs these steps:

1. Runs `cargo doc --workspace --lib --no-deps` for the main Rust library APIs without CLI/FFI output-name collisions.
2. Documents the standalone `crates/pd-desktop` and `crates/pd-installer` crates into `target/docs/desktop` and `target/docs/installer`.
3. Unless `-SkipUi` is passed, runs `npm ci` inside `ui/` (when `ui/node_modules` is missing or `-CleanInstall` is given) and runs `npx --yes typedoc@0.28.20 --options typedoc.json` on demand to generate TypeScript UI documentation into `target/docs/ui` without adding dev-only packages or OS-specific Rollup pins to `ui/package.json`.
4. Creates `target/docs/index.html` as a unified local entry point and verifies that the main output files exist.

Open `target/docs/index.html` in a browser (or pass `-Open`). All generated output lives under the ignored `target/` directory and must never be committed.

To regenerate only the UI docs locally:

```powershell
Push-Location ui
npx --yes typedoc@0.28.20 --options typedoc.json
Pop-Location
```

To skip TypeDoc and build Rust documentation only:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\docs.ps1 -SkipUi
```

Add or update Rust `///` / `//!` doc comments and TypeScript `/** ... */` doc comments alongside code changes, then regenerate and inspect the pages in a browser rather than relying solely on exit code `0`.

## Set Up a Fork Once

Contributors without write access to `Atatapupu/bulochka-h5` should work via a fork:

```powershell
gh auth login
gh repo fork Atatapupu/bulochka-h5 --clone=false
git remote rename origin upstream
git remote add origin https://github.com/<YOUR-GITHUB-LOGIN>/bulochka-h5.git
git remote -v
```

> **Note:** Upstream `main` is published cleanly from signed upstream releases; accepted pull requests are reviewed, verified end-to-end, and integrated into the next signed release (`v5.0.x`).

## Repeatable Change and Verification Cycle

1. Sync `main` from `upstream`:

   ```powershell
   git fetch upstream
   git switch main
   git merge --ff-only upstream/main
   git push origin main
   ```

2. Create a focused branch:

   ```powershell
   git switch -c feat/my-improvement
   ```

3. Make the change and update relevant doc comments. Keep generated artifacts, local databases, logs, credentials, `node_modules/`, and build outputs out of commits.

4. Run verification checks before opening a PR:

   ```powershell
   Push-Location ui
   npm ci
   npm run build
   Pop-Location
   cargo test --workspace -- --skip benchmark_100k_hands_single_player_under_50ms
   cargo test --manifest-path crates/pd-desktop/Cargo.toml
   cargo test --manifest-path crates/pd-installer/Cargo.toml
   powershell -ExecutionPolicy Bypass -File .\scripts\docs.ps1
   ```

5. Review and push to your fork, then open a PR against `Atatapupu/bulochka-h5`:

   ```powershell
   git status
   git diff --check
   git push -u origin feat/my-improvement
   gh pr create --repo Atatapupu/bulochka-h5 --base main --head <YOUR-GITHUB-LOGIN>:feat/my-improvement --fill
   ```
