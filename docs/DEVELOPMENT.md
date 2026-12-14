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

## Reproducible Distribution QA (Isolated Temp Environment)

Verify built release binaries and the production `ui/dist` bundle against an isolated temporary database and config directory so user AppData (`%LOCALAPPDATA%\Hand2Note 5`) and saved user DBs remain completely untouched:

```powershell
# 1. Build UI and release binaries
npm --prefix ui run build
cargo build --release -p pd-cli -p pd-server -p pd-ffi --jobs 4
cargo build --release --manifest-path crates/pd-desktop/Cargo.toml --jobs 4

# 2. Create isolated temporary workspace
$TmpRoot = Join-Path $env:TEMP "pd_qa_$(Get-Random)"
$TempDb  = Join-Path $TmpRoot "qa.pddb"
$TempCfg = Join-Path $TmpRoot "cfg"
New-Item -ItemType Directory -Force -Path $TempCfg | Out-Null

# 3. Populate a fresh temporary .pddb database with sample hand histories (`import` creates .pddb if missing)
.\target\release\pokerdesk.exe import $TempDb "<path-to-sample-hands>" --threads 4

# 4. Bind a free dynamic loopback port (never hardcode a fixed port)
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
$listener.Start()
$QaPort = ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
$listener.Stop()

# 5. Launch isolated HTTP/UI server and verify health under try/finally (zero %LOCALAPPDATA% leakage)
$srv = Start-Process -FilePath ".\target\release\pokerdesk.exe" `
  -ArgumentList "serve", "`"$TempDb`"", "--port", "$QaPort", "--ui-dir", "ui\dist", "--config-dir", "`"$TempCfg`"" `
  -PassThru -WindowStyle Hidden
try {
  $deadline = (Get-Date).AddSeconds(20)
  $expectedDb = [IO.Path]::GetFullPath($TempDb)
  do {
    if ($srv.HasExited) { throw "pokerdesk serve exited early with code $($srv.ExitCode)" }
    try {
      $cand = Invoke-RestMethod "http://127.0.0.1:$QaPort/api/health" -TimeoutSec 2
      if ($cand.active_db_path -and [IO.Path]::GetFullPath($cand.active_db_path) -eq $expectedDb) {
        $health = $cand
      } else {
        $health = $null
        Start-Sleep -Milliseconds 150
      }
    } catch { $health = $null; Start-Sleep -Milliseconds 150 }
  } while (-not $health -and (Get-Date) -lt $deadline)
  if (-not $health) { throw "Timed out waiting for http://127.0.0.1:$QaPort/api/health ($expectedDb)" }
  $health | ConvertTo-Json -Depth 4
} finally {
  if ($srv -and -not $srv.HasExited) { Stop-Process -Id $srv.Id -Force }
  Remove-Item -Recurse -Force $TmpRoot -ErrorAction SilentlyContinue
}
```

When verifying the packaged Desktop launcher (`Bulochka-h5.exe`), ALSO isolate `$env:LOCALAPPDATA = $TmpRoot` (because `Bulochka-h5.exe --port $QaPort` still stores `config.sqlite`, `runtime-$QaPort.json`, and `WebView2-$QaPort` state under `%LOCALAPPDATA%\Hand2Note 5` otherwise — `runtime.json` is written only when `--port 0`!), pass `--port $QaPort --db $TempDb --ui-dir ui\dist --dll .\target\release\pokerdesk.dll`, wait on PID + `runtime-$QaPort.json` (confirming `$rt.pid -eq $proc.Id`) with `X-H2N5-Token` + `$health.active_db_path` match on `/api/*`, and restore `$env:LOCALAPPDATA` + stop the process inside `finally`.
