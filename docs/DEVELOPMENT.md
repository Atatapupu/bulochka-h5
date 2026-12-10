# Local documentation and contribution workflow

This workflow keeps generated files out of Git, makes documentation reproducible from locked dependencies, and sends changes to the upstream developer through a pull request instead of pushing directly to `main`.

## Prerequisites

- Rust stable with the `x86_64-pc-windows-gnu` toolchain.
- MinGW-w64 GCC with POSIX threads and the UCRT runtime; both `gcc` and `windres` must be available.
- Node.js 20+ (Node.js 22 matches CI) and npm.
- Git. GitHub CLI (`gh`) is optional but simplifies forks and pull requests.

The documentation script also looks in the standard user installations of Rustup and the WinLibs WinGet package when the current terminal has not reloaded its `PATH` yet.

## Generate local source documentation

From the repository root:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\docs.ps1 -Open
```

The script performs these steps:

1. Runs `cargo doc --workspace --lib --no-deps` for the main Rust library APIs without the CLI/FFI output-name collision.
2. Documents the standalone `pd-desktop` and `pd-installer` crates.
3. Runs `npm ci` from `ui/package-lock.json` and generates TypeDoc documentation for every module under `ui/src`.
4. Creates `target/docs/index.html` as the local entry point and verifies that the principal output files exist.

Open `target/docs/index.html` directly in a browser, or omit `-Open` when running unattended. Core Rust output is in `target/doc/`; standalone desktop/installer output is in `target/docs/desktop/` and `target/docs/installer/`; UI output is in `target/docs/ui/`. All generated documentation is under the ignored `target/` directory and must not be committed.

To generate only UI documentation after installing dependencies:

```powershell
Push-Location ui
npm ci
npm run docs
Pop-Location
```

Add or update Rust `///` / `//!` comments and TypeScript `/** ... */` comments alongside code changes, then regenerate the documentation. Review the generated pages rather than relying only on a successful generator exit code.

## Set up a fork once

A GitHub account with only read access to `Atatapupu/bulochka-h5` cannot push branches there. Create a fork and use two remotes:

```powershell
gh auth login
gh repo fork Atatapupu/bulochka-h5 --clone=false
git remote rename origin upstream
git remote add origin https://github.com/<YOUR-GITHUB-LOGIN>/bulochka-h5.git
git remote -v
```

Use `upstream` for the original repository and `origin` for your writable fork. If you already cloned your fork, add the original repository as `upstream` instead.

## Repeatable change-and-review cycle

1. Sync the default branch without rewriting published history:

   ```powershell
   git fetch upstream
   git switch main
   git merge --ff-only upstream/main
   git push origin main
   ```

2. Create a focused branch:

   ```powershell
   git switch -c docs/my-improvement
   ```

3. Make the change and update relevant source comments and Markdown documentation. Keep generated files, local databases, logs, credentials, `node_modules/`, and build output out of the commit.

4. Run the checks that cover the change:

   ```powershell
   Push-Location ui
   npm ci
   npm run build
   Pop-Location
   cargo fmt --all -- --check
   cargo test --workspace
   powershell -ExecutionPolicy Bypass -File .\scripts\docs.ps1
   ```

   Add the standalone desktop/installer build commands from the main README when changing those crates. If a pre-existing check fails, record the exact failure separately instead of hiding it or fixing unrelated code in the same pull request.

5. Review exactly what will be submitted:

   ```powershell
   git status
   git diff
   git diff --check
   ```

6. Commit only intended files and push the branch to your fork:

   ```powershell
   git add README.md docs/DEVELOPMENT.md scripts/docs.ps1 ui/package.json ui/package-lock.json ui/typedoc.json
   git commit -m "docs: add local source documentation workflow"
   git push -u origin docs/my-improvement
   ```

   Replace the example file list and branch name with those for your change; do not copy them mechanically.

7. Open a pull request against the upstream default branch:

   ```powershell
   gh pr create --repo Atatapupu/bulochka-h5 --base main --head <YOUR-GITHUB-LOGIN>:docs/my-improvement --fill
   ```

   Describe the motivation, changed behavior, commands actually run, and any remaining limitations. Wait for upstream review and apply follow-up commits on the same branch. A new push updates the same pull request.

For subsequent updates while a pull request is open, fetch `upstream`, rebase or merge only according to the upstream maintainer's preference, rerun the relevant checks, and push again. Avoid force-pushing unless the maintainer expects a rebased branch; use `--force-with-lease`, never `--force`, when it is required.
