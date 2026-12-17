param(
    [switch]$BumpPatch,
    [switch]$SkipUi,
    [switch]$SkipCoreBuild,
    [switch]$LegacyExe
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
$mingw = $null
$existingWindres = Get-Command windres -ErrorAction SilentlyContinue
if ($existingWindres) {
    $mingw = Split-Path -Parent $existingWindres.Source
} else {
    $winLibsPkg = Get-ChildItem -Path (Join-Path $env:LOCALAPPDATA "Microsoft\WinGet\Packages\BrechtSanders.WinLibs*") -Directory -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1
    if ($winLibsPkg) {
        $cand = Join-Path $winLibsPkg.FullName "mingw64\bin"
        if (Test-Path (Join-Path $cand "windres.exe")) { $mingw = $cand }
    }
}
$pathAdditions = @($cargoBin)
if ($mingw) { $pathAdditions = @($mingw) + $pathAdditions }
$env:PATH = (($pathAdditions + $env:PATH) -join ";")
Set-Location $root

$verFile = Join-Path $root "VERSION"
if (-not (Test-Path $verFile)) {
    throw "VERSION file not found at $verFile"
}
$ver = (Get-Content $verFile -Raw).Trim()
if ($ver -notmatch '^(\d+)\.(\d+)\.(\d+)$') {
    throw "Invalid VERSION format '$ver' (expected X.Y.Z)"
}
if ($BumpPatch -and $SkipCoreBuild) {
    throw "Cannot combine -BumpPatch with -SkipCoreBuild (would pack stale Bulochka-h5.exe version into Setup!)"
}
if ($BumpPatch) {
    $ver = "{0}.{1}.{2}" -f $Matches[1], $Matches[2], ([int]$Matches[3] + 1)
    [System.IO.File]::WriteAllText($verFile, "$ver`n")
    Write-Host "BUMPED_VERSION=$ver"
}
Write-Host "RELEASE_VERSION=$ver"

# pd-desktop, pd-installer, pd-server, and pd-cli read root VERSION directly in build.rs;
# keep Cargo.toml/Cargo.lock versions unchanged across patch bumps so CI rust-cache stays warm.

if (-not $SkipUi) {
    Write-Host "=== 1. Build UI & sync dist\ui\dist ==="
    Push-Location (Join-Path $root "ui")
    npm run build
    if ($LASTEXITCODE -ne 0) { Pop-Location; exit $LASTEXITCODE }
    Pop-Location
    if (Test-Path "dist\ui\dist") { Remove-Item "dist\ui\dist" -Recurse -Force }
    New-Item -ItemType Directory -Path "dist\ui" -Force | Out-Null
    Copy-Item "ui\dist" "dist\ui\dist" -Recurse -Force
}

# Remap host workspace, cargo, rustup, and user-profile paths out of Rust panic/debug strings.
$userProfile = $env:USERPROFILE
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $userProfile ".cargo" }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $userProfile ".rustup" }
$remapArgs = @(
    "--remap-path-prefix=$userProfile=/user"
    "--remap-path-prefix=$($userProfile -replace '\\','/')=/user"
    "--remap-path-prefix=$rustupHome=/rustup"
    "--remap-path-prefix=$($rustupHome -replace '\\','/')=/rustup"
    "--remap-path-prefix=$cargoHome=/cargo"
    "--remap-path-prefix=$($cargoHome -replace '\\','/')=/cargo"
    "--remap-path-prefix=$root=/src"
    "--remap-path-prefix=$($root -replace '\\','/')=/src"
)
$env:RUSTFLAGS = $null
$env:CARGO_ENCODED_RUSTFLAGS = ($remapArgs -join [char]0x1F)

if (-not $SkipCoreBuild) {
    Write-Host "=== 2. Build release pd-ffi, pd-cli & pd-desktop (v$ver) ==="
    cargo build --release -j 4 -p pd-ffi -p pd-cli
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo build --release -j 4 --manifest-path crates/pd-desktop/Cargo.toml
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    New-Item -ItemType Directory -Path "dist" -Force | Out-Null
    Copy-Item "target\release\pokerdesk.dll" "dist\pokerdesk.dll" -Force
    Copy-Item "target\release\pokerdesk.exe" "dist\pokerdesk.exe" -Force
    Copy-Item "crates\pd-desktop\target\release\Bulochka-h5.exe" "dist\Bulochka-h5.exe" -Force
    $wv2Dll = Get-ChildItem -Path "crates\pd-desktop\target\release\build" -Recurse -Filter "WebView2Loader.dll" -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match '\\out\\x64\\WebView2Loader\.dll$' } |
        Sort-Object LastWriteTime -Descending |
        Select-Object -First 1
    if ($wv2Dll) {
        Copy-Item $wv2Dll.FullName "dist\WebView2Loader.dll" -Force
        Write-Host "SYNCED_WV2_DLL=$($wv2Dll.FullName)"
    } elseif (-not (Test-Path "dist\WebView2Loader.dll")) {
        throw "WebView2Loader.dll not found in webview2-com-sys build output or dist\"
    }
}

# Sync root Bulochka-h5.exe, pokerdesk.dll, and WebView2Loader.dll (warn loudly if locked by an open window, never silently skip!)
$rootUpdated = $false
try {
    Copy-Item "dist\Bulochka-h5.exe" (Join-Path $root "Bulochka-h5.exe") -Force -ErrorAction Stop
    $rootUpdated = $true
} catch {
    Write-Warning "Root Bulochka-h5.exe is locked by a running instance (close it to update): $_"
}
Write-Host "ROOT_EXE_UPDATED=$rootUpdated"

$rootDllUpdated = $false
try {
    Copy-Item "dist\pokerdesk.dll" (Join-Path $root "pokerdesk.dll") -Force -ErrorAction Stop
    $rootDllUpdated = $true
} catch {
    Write-Warning "Root pokerdesk.dll is locked by a running instance (close it to update): $_"
}
Write-Host "ROOT_DLL_UPDATED=$rootDllUpdated"

try {
    Copy-Item "dist\WebView2Loader.dll" (Join-Path $root "WebView2Loader.dll") -Force -ErrorAction Stop
} catch {
    Write-Warning "Root WebView2Loader.dll is locked by a running instance (close it to update): $_"
}

if ($LegacyExe) {
    Write-Host "=== 3. Build pd-pack & UninstallHand2Note5 (v$ver, Legacy EXE) ==="
    cargo build --release -j 4 --manifest-path crates/pd-installer/Cargo.toml --bin pd-pack --bin UninstallHand2Note5
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "=== 4. Pack clean payload.pdpk.zst ==="
    $packBin = "crates\pd-installer\target\release\pd-pack.exe"
    $uninstBin = "crates\pd-installer\target\release\UninstallHand2Note5.exe"
    $payloadOut = "crates\pd-installer\payload.pdpk.zst"
    & $packBin $root $uninstBin $payloadOut 19
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "=== 5. Build Bulochka-h5-Setup-$ver.exe ==="
    cargo build --release -j 4 --manifest-path crates/pd-installer/Cargo.toml --bin Hand2Note5Setup
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $setupOut = Join-Path $root "dist\Bulochka-h5-Setup-$ver.exe"
    Copy-Item "crates\pd-installer\target\release\Hand2Note5Setup.exe" $setupOut -Force
    $sizeMb = [Math]::Round((Get-Item $setupOut).Length / 1MB, 2)
    $sha = (Get-FileHash $setupOut -Algorithm SHA256).Hash
    $appVi = (Get-Item "dist\Bulochka-h5.exe").VersionInfo
    $setupVi = (Get-Item $setupOut).VersionInfo
    Write-Host "INSTALLER_PATH=$setupOut"
    Write-Host "INSTALLER_SIZE_MB=$sizeMb"
    Write-Host "INSTALLER_SHA256=$sha"
    Write-Host "APP_FILE_VERSION=$($appVi.FileVersion) PRODUCT_VERSION=$($appVi.ProductVersion)"
    Write-Host "SETUP_FILE_VERSION=$($setupVi.FileVersion) PRODUCT_VERSION=$($setupVi.ProductVersion)"
    if ($appVi.ProductVersion -ne $ver) {
        throw "Version mismatch: dist\Bulochka-h5.exe ProductVersion='$($appVi.ProductVersion)' != expected '$ver'"
    }
    if ($setupVi.ProductVersion -ne $ver) {
        throw "Version mismatch: $setupOut ProductVersion='$($setupVi.ProductVersion)' != expected '$ver'"
    }

    Write-Host "=== 6. Clean Silent Install / Uninstall QA (Legacy EXE) ==="
    $qaDir = Join-Path $env:TEMP "h2n5_qa_$ver"
    if (Test-Path $qaDir) { Remove-Item $qaDir -Recurse -Force }
    $pInst = Start-Process -FilePath $setupOut -ArgumentList "--silent","--dir",$qaDir,"--no-shortcuts","--no-registry","--no-launch" -Wait -PassThru
    Write-Host "CLEAN_INSTALL_EXIT=$($pInst.ExitCode)"
    if ($pInst.ExitCode -ne 0) { exit $pInst.ExitCode }
    $appExists = Test-Path (Join-Path $qaDir "Bulochka-h5.exe")
    $uninstPath = Join-Path $qaDir "Uninstall Bulochka-h5.exe"
    $uninstExists = Test-Path $uninstPath
    Write-Host "INSTALLED_APP_EXISTS=$appExists UNINST_EXISTS=$uninstExists"
    if ($uninstExists) {
        $pUn = Start-Process -FilePath $uninstPath -ArgumentList "--silent","--no-registry" -Wait -PassThru
        Write-Host "UNINSTALL_EXIT=$($pUn.ExitCode)"
        if ($pUn.ExitCode -ne 0) { exit $pUn.ExitCode }
        # Wait up to 4s for self-delete background worker to clean up Uninstall exe & empty folder
        for ($i = 0; $i -lt 16; $i++) {
            if (-not (Test-Path $qaDir)) { break }
            Start-Sleep -Milliseconds 250
        }
    }
    $afterExists = Test-Path (Join-Path $qaDir "Bulochka-h5.exe")
    $afterUninstExists = Test-Path $uninstPath
    $afterDirExists = Test-Path $qaDir
    Write-Host "AFTER_UNINSTALL_APP_EXISTS=$afterExists UNINST_EXISTS=$afterUninstExists DIR_EXISTS=$afterDirExists"
    if ($afterExists -or $afterUninstExists -or $afterDirExists) {
        if (Test-Path $qaDir) { Remove-Item $qaDir -Recurse -Force -ErrorAction SilentlyContinue }
        throw "Clean uninstall QA failed: leftover files remained in $qaDir"
    }
    Write-Host "RELEASE_DONE=True VERSION=$ver"
    exit 0
}

Write-Host "=== 3. Build pd-pack (v$ver) ==="
cargo build --release -j 4 --manifest-path crates/pd-installer/Cargo.toml --bin pd-pack
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "=== 4. Stage clean MSI payload & declarative AppFiles.wxs ==="
$packBin = Join-Path $root "crates\pd-installer\target\release\pd-pack.exe"
$stageDir = Join-Path $root "crates\pd-installer\msi_stage"
$icoOut = Join-Path $root "crates\pd-installer\hand2note5.ico"
$appFilesWxs = Join-Path $root "crates\pd-installer\AppFiles.wxs"
$mainWxs = Join-Path $root "crates\pd-installer\msi\Hand2Note5.wxs"
& $packBin --msi-stage $root $stageDir $icoOut $appFilesWxs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "=== 5. Build Bulochka-h5-Setup-$ver.msi (WiX v5) ==="
$wixItem = Get-ChildItem -Path (Join-Path $root ".tools\wix-5.0.2") -Recurse -Filter "wix.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
if ($wixItem) {
    $wixExe = $wixItem.FullName
} else {
    $wixCmd = Get-Command wix -ErrorAction SilentlyContinue
    if (-not $wixCmd) {
        throw "WiX v5 CLI (wix.exe) not found in .tools\wix-5.0.2 or PATH"
    }
    $wixExe = $wixCmd.Source
}
$env:DOTNET_ROLL_FORWARD = "Major"
$msiOut = Join-Path $root "dist\Bulochka-h5-Setup-$ver.msi"
& $wixExe build -arch x64 -pdbtype none `
    -d "AppVersion=$ver" `
    -d "StageDir=$stageDir" `
    -d "IconPath=$icoOut" `
    -o $msiOut $mainWxs $appFilesWxs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$sizeMb = [Math]::Round((Get-Item $msiOut).Length / 1MB, 2)
$sha = (Get-FileHash $msiOut -Algorithm SHA256).Hash
$appVi = (Get-Item (Join-Path $root "dist\Bulochka-h5.exe")).VersionInfo
Write-Host "INSTALLER_PATH=$msiOut"
Write-Host "INSTALLER_SIZE_MB=$sizeMb"
Write-Host "INSTALLER_SHA256=$sha"
Write-Host "APP_FILE_VERSION=$($appVi.FileVersion) PRODUCT_VERSION=$($appVi.ProductVersion)"
if ($appVi.ProductVersion -ne $ver) {
    throw "Version mismatch: dist\Bulochka-h5.exe ProductVersion='$($appVi.ProductVersion)' != expected '$ver'"
}

Write-Host "=== 6. Validate ICEs & Audit MSI Tables ==="
$valOut = & $wixExe msi validate -sice ICE91 $msiOut 2>&1
if ($valOut) { $valOut | ForEach-Object { Write-Host $_ } }
if ($LASTEXITCODE -ne 0) {
    throw "wix msi validate failed with exit code $LASTEXITCODE"
}
# Keep legacy filename copy so <= v5.0.63 updater clients can upgrade seamlessly.
$bridgeMsi = Join-Path $root "dist\Hand2Note5-Setup-$ver.msi"
Copy-Item $msiOut $bridgeMsi -Force
Write-Host "BRIDGE_MSI_PATH=$bridgeMsi"

function Invoke-MsiQuery($db, [string]$sql) {
    $view = $db.GetType().InvokeMember("OpenView", "InvokeMethod", $null, $db, ([object[]]@([string]$sql)))
    $view.GetType().InvokeMember("Execute", "InvokeMethod", $null, $view, $null) | Out-Null
    $rows = @()
    while ($true) {
        $rec = $view.GetType().InvokeMember("Fetch", "InvokeMethod", $null, $view, $null)
        if ($null -eq $rec) { break }
        $fc = $rec.GetType().InvokeMember("FieldCount", "GetProperty", $null, $rec, $null)
        $vals = @()
        for ($i = 1; $i -le $fc; $i++) {
            $vals += $rec.GetType().InvokeMember("StringData", "GetProperty", $null, $rec, ([object[]]@([int]$i)))
        }
        $rows += ,$vals
        [Runtime.InteropServices.Marshal]::ReleaseComObject($rec) | Out-Null
    }
    $view.GetType().InvokeMember("Close", "InvokeMethod", $null, $view, $null) | Out-Null
    [Runtime.InteropServices.Marshal]::ReleaseComObject($view) | Out-Null
    return ,$rows
}

$wi = New-Object -ComObject WindowsInstaller.Installer
$db = $null
try {
    $db = $wi.GetType().InvokeMember("OpenDatabase", "InvokeMethod", $null, $wi, ([object[]]@([string]$msiOut, [int]0)))
    $props = @{}
    foreach ($r in (Invoke-MsiQuery $db "SELECT Property, Value FROM Property")) {
        $props[$r[0]] = $r[1]
    }
    if ($props["ProductVersion"] -ne $ver) {
        throw "MSI ProductVersion='$($props['ProductVersion'])' != expected '$ver'"
    }
    if ($props["ProductName"] -ne "Bulochka-h5") {
        throw "MSI ProductName='$($props['ProductName'])' != 'Bulochka-h5'"
    }
    if ($props.ContainsKey("ALLUSERS")) {
        throw "MSI ALLUSERS is set ('$($props['ALLUSERS'])'); expected pure per-user MSI"
    }

    $binState = $db.GetType().InvokeMember("TablePersistent", "GetProperty", $null, $db, ([object[]]@("Binary")))
    if ($binState -eq 1) {
        $binRows = Invoke-MsiQuery $db "SELECT Name FROM Binary"
        foreach ($r in $binRows) {
            if ($r[0] -ne "AppIcon.ico") {
                throw "Unexpected Binary row in MSI (no embedded DLLs/EXEs allowed): '$($r[0])'"
            }
        }
        Write-Host "MSI_BINARY_ROWS=$($binRows.Count)"
    } else {
        Write-Host "MSI_BINARY_TABLE=Absent (0 embedded DLLs/EXEs)"
    }

    $caState = $db.GetType().InvokeMember("TablePersistent", "GetProperty", $null, $db, ([object[]]@("CustomAction")))
    if ($caState -eq 1) {
        $caRows = Invoke-MsiQuery $db "SELECT Action, Type, Source, Target FROM CustomAction"
        foreach ($r in $caRows) {
            $caAction = [string]$r[0]
            $caType = [int]$r[1]
            $baseType = $caType -band 0x3F
            Write-Host "MSI_CA_ROW=$caAction | Type=$caType (base=$baseType) | Source=$($r[2]) | Target=$($r[3])"
            if ($baseType -notin @(19, 35, 51)) {
                throw "Disallowed executable/script CustomAction '$caAction' (Type=$caType, base=$baseType) in MSI"
            }
        }
    } else {
        Write-Host "MSI_CUSTOMACTION_TABLE=Absent (0 custom actions)"
    }

    $fileRows = Invoke-MsiQuery $db "SELECT File, FileName FROM File"
    $fileNames = @()
    foreach ($r in $fileRows) {
        $rawName = [string]$r[1]
        $longName = if ($rawName.Contains("|")) { $rawName.Split("|", 2)[1] } else { $rawName }
        $fileNames += $longName
    }
    foreach ($req in @("Bulochka-h5.exe", "pokerdesk.dll", "WebView2Loader.dll", "index.html", "pokerdesk.py", "__init__.py", "AGENT-RESEARCH-AND-STATS-GUIDE.md")) {
        if ($fileNames -notcontains $req) {
            throw "Required file '$req' missing from MSI File table"
        }
    }
    foreach ($fn in $fileNames) {
        $low = $fn.ToLowerInvariant()
        if ($low -eq "uninstall hand2note 5.exe" -or $low -eq "uninstall bulochka-h5.exe" -or $low.EndsWith(".pddb") -or $low.EndsWith(".sqlite") -or $low.EndsWith(".pdb")) {
            throw "Forbidden file '$fn' found inside MSI File table"
        }
    }
    Write-Host "MSI_FILE_COUNT=$($fileNames.Count)"

    $seqRows = Invoke-MsiQuery $db "SELECT Action, Sequence FROM InstallExecuteSequence WHERE Action='InstallFiles' OR Action='RemoveExistingProducts'"
    $seqMap = @{}
    foreach ($r in $seqRows) {
        $seqMap[[string]$r[0]] = [int]$r[1]
    }
    if (-not $seqMap.ContainsKey("InstallFiles") -or -not $seqMap.ContainsKey("RemoveExistingProducts")) {
        throw "MSI InstallExecuteSequence missing InstallFiles or RemoveExistingProducts"
    }
    if ($seqMap["RemoveExistingProducts"] -le $seqMap["InstallFiles"]) {
        throw "MSI RemoveExistingProducts ($($seqMap['RemoveExistingProducts'])) must run AFTER InstallFiles ($($seqMap['InstallFiles'])) (Schedule='afterInstallExecute')"
    }
    Write-Host "MSI_UPGRADE_SCHEDULE=afterInstallExecute ($($seqMap['RemoveExistingProducts']) > $($seqMap['InstallFiles']))"

    $dlgState = $db.GetType().InvokeMember("TablePersistent", "GetProperty", $null, $db, ([object[]]@("Dialog")))
    if ($dlgState -ne 1) {
        throw "MSI Dialog table is missing (expected zero-DLL Maintenance/RM UI)"
    }
    $dlgNames = @()
    foreach ($r in (Invoke-MsiQuery $db "SELECT Dialog FROM Dialog")) {
        $dlgNames += [string]$r[0]
    }
    foreach ($reqDlg in @("MaintenanceDlg", "ProgressDlg", "CancelDlg", "MsiRMFilesInUse", "FilesInUse", "ExitDialog", "FatalError", "UserExit", "ErrorDlg")) {
        if ($dlgNames -notcontains $reqDlg) {
            throw "Required UI dialog '$reqDlg' missing from MSI Dialog table"
        }
    }
    $evtRows = Invoke-MsiQuery $db "SELECT Control_, Event, Argument FROM ControlEvent WHERE Dialog_='MaintenanceDlg'"
    $hasMode = $false
    $hasReinstall = $false
    foreach ($r in $evtRows) {
        if ([string]$r[0] -eq "RepairButton" -and [string]$r[1] -eq "[REINSTALLMODE]" -and [string]$r[2] -eq "amus") { $hasMode = $true }
        if ([string]$r[0] -eq "RepairButton" -and [string]$r[1] -eq "[REINSTALL]" -and [string]$r[2] -eq "ALL") { $hasReinstall = $true }
    }
    if (-not ($hasMode -and $hasReinstall)) {
        throw "MaintenanceDlg.RepairButton missing [REINSTALLMODE]=amus / [REINSTALL]=ALL events"
    }
    Write-Host "MSI_UI_DIALOGS_OK=True"
} finally {
    if ($null -ne $db) {
        [Runtime.InteropServices.Marshal]::ReleaseComObject($db) | Out-Null
    }
    [Runtime.InteropServices.Marshal]::ReleaseComObject($wi) | Out-Null
    [GC]::Collect()
    [GC]::WaitForPendingFinalizers()
}
Write-Host "MSI_AUDIT_OK=True"

Write-Host "=== 7. Clean Silent MSI QA ==="
$existingInstallDir = Join-Path $env:LOCALAPPDATA "Programs\Bulochka-h5"
$existingExe = Join-Path $existingInstallDir "Bulochka-h5.exe"
if (-not (Test-Path $existingExe)) {
    $legacyInstallDir = Join-Path $env:LOCALAPPDATA "Programs\Hand2Note 5"
    $legacyExePath = Join-Path $legacyInstallDir "Hand2Note 5.exe"
    if (Test-Path $legacyExePath) {
        $existingInstallDir = $legacyInstallDir
        $existingExe = $legacyExePath
    }
}
$existingDirBefore = Test-Path $existingInstallDir
$existingExeInfoBefore = if (Test-Path $existingExe) { Get-Item $existingExe } else { $null }
$deskLnk = Join-Path $env:USERPROFILE "Desktop\Bulochka-h5.lnk"
$legacyDeskLnk = Join-Path $env:USERPROFILE "Desktop\Hand2Note 5.lnk"
$smDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Bulochka-h5"
$legacySmDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\Hand2Note 5"
$deskExistedBefore = (Test-Path $deskLnk) -or (Test-Path $legacyDeskLnk)
$smExistedBefore = (Test-Path $smDir) -or (Test-Path $legacySmDir)

$upgradeCode = "{C7E6A3D2-4F9B-48C1-9D3A-7E2B51F08A45}"
$installedRelated = @()
$wiCheck = $null
try {
    $wiCheck = New-Object -ComObject WindowsInstaller.Installer
    $relEnum = $wiCheck.RelatedProducts($upgradeCode)
    foreach ($pc in $relEnum) { $installedRelated += [string]$pc }
} catch {
    $installedRelated = @()
} finally {
    if ($null -ne $wiCheck) { [Runtime.InteropServices.Marshal]::ReleaseComObject($wiCheck) | Out-Null }
}

$qaDir = Join-Path $env:TEMP "h2n5_msi_qa_$ver"
$qaInstallLog = Join-Path $env:TEMP "h2n5_msi_install_$ver.log"
$qaRepairLog = Join-Path $env:TEMP "h2n5_msi_repair_$ver.log"
$qaUninstallLog = Join-Path $env:TEMP "h2n5_msi_uninstall_$ver.log"
if (Test-Path $qaDir) { Remove-Item $qaDir -Recurse -Force }

if ($installedRelated.Count -gt 0) {
    Write-Host "MSI_QA_MODE=AdminExtract (preserved live MSI install: $($installedRelated -join ','))"
    $pAdmin = Start-Process -FilePath "msiexec.exe" -ArgumentList "/a", "`"$msiOut`"", "TARGETDIR=`"$qaDir`"", "/qn", "/l*v", "`"$qaInstallLog`"" -Wait -PassThru
    Write-Host "MSI_ADMIN_EXTRACT_EXIT=$($pAdmin.ExitCode)"
    if ($pAdmin.ExitCode -ne 0) { throw "msiexec admin extract failed ($($pAdmin.ExitCode)); see $qaInstallLog" }

    $extractedExe = Get-ChildItem $qaDir -Recurse -Filter "Bulochka-h5.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $extractedExe) {
        throw "MSI admin extract verification failed: Bulochka-h5.exe missing under $qaDir"
    }
    $extractedRoot = $extractedExe.DirectoryName
    foreach ($rel in @("Bulochka-h5.exe", "pokerdesk.dll", "WebView2Loader.dll", "ui\dist\index.html", "bindings\python\pokerdesk.py", "docs\AGENT-RESEARCH-AND-STATS-GUIDE.md")) {
        $fp = Join-Path $extractedRoot $rel
        if (-not (Test-Path $fp)) {
            throw "MSI admin extract verification failed: missing $fp"
        }
    }
    $qaExeVer = $extractedExe.VersionInfo.ProductVersion
    if ($qaExeVer -ne $ver) {
        throw "Extracted QA Bulochka-h5.exe ProductVersion='$qaExeVer' != '$ver'"
    }
    Remove-Item $qaDir -Recurse -Force
    if (Test-Path $qaDir) {
        throw "Clean QA cleanup failed: leftover files remained in $qaDir"
    }
} else {
    Write-Host "MSI_QA_MODE=FullInstallRepairUninstall"
    $pInst = Start-Process -FilePath "msiexec.exe" -ArgumentList "/i", "`"$msiOut`"", "INSTALLFOLDER=`"$qaDir`"", "CREATE_DESKTOP_SHORTCUT=0", "CREATE_STARTMENU_SHORTCUT=0", "/qn", "/l*v", "`"$qaInstallLog`"" -Wait -PassThru
    Write-Host "MSI_INSTALL_EXIT=$($pInst.ExitCode)"
    if ($pInst.ExitCode -ne 0) { throw "msiexec install failed ($($pInst.ExitCode)); see $qaInstallLog" }

    foreach ($rel in @("Bulochka-h5.exe", "pokerdesk.dll", "WebView2Loader.dll", "ui\dist\index.html", "bindings\python\pokerdesk.py", "docs\AGENT-RESEARCH-AND-STATS-GUIDE.md")) {
        $fp = Join-Path $qaDir $rel
        if (-not (Test-Path $fp)) {
            throw "MSI install verification failed: missing $fp"
        }
    }
    $qaExeVer = (Get-Item (Join-Path $qaDir "Bulochka-h5.exe")).VersionInfo.ProductVersion
    if ($qaExeVer -ne $ver) {
        throw "Installed QA Bulochka-h5.exe ProductVersion='$qaExeVer' != '$ver'"
    }
    if ((-not $deskExistedBefore) -and (Test-Path $deskLnk)) {
        throw "Desktop shortcut was created despite CREATE_DESKTOP_SHORTCUT=0"
    }
    if ((-not $smExistedBefore) -and (Test-Path $smDir)) {
        throw "Start Menu folder was created despite CREATE_STARTMENU_SHORTCUT=0"
    }

    $pRep = Start-Process -FilePath "msiexec.exe" -ArgumentList "/i", "`"$msiOut`"", "REINSTALL=ALL", "REINSTALLMODE=vomus", "INSTALLFOLDER=`"$qaDir`"", "CREATE_DESKTOP_SHORTCUT=0", "CREATE_STARTMENU_SHORTCUT=0", "/qn", "/l*v", "`"$qaRepairLog`"" -Wait -PassThru
    Write-Host "MSI_REPAIR_EXIT=$($pRep.ExitCode)"
    if ($pRep.ExitCode -ne 0) { throw "msiexec repair failed ($($pRep.ExitCode)); see $qaRepairLog" }
    if (-not (Test-Path (Join-Path $qaDir "Bulochka-h5.exe"))) {
        throw "Bulochka-h5.exe missing after MSI repair"
    }

    $pUn = Start-Process -FilePath "msiexec.exe" -ArgumentList "/x", "`"$msiOut`"", "/qn", "/l*v", "`"$qaUninstallLog`"" -Wait -PassThru
    Write-Host "MSI_UNINSTALL_EXIT=$($pUn.ExitCode)"
    if ($pUn.ExitCode -ne 0) { throw "msiexec uninstall failed ($($pUn.ExitCode)); see $qaUninstallLog" }

    if (Test-Path $qaDir) {
        throw "Clean MSI uninstall failed: leftover files remained in $qaDir"
    }
    $savedFolderVal = (Get-ItemProperty "HKCU:\Software\Hand2Note5\Installer" -Name "InstallFolder" -ErrorAction SilentlyContinue).InstallFolder
    if ($savedFolderVal -and $savedFolderVal.TrimEnd('\') -eq $qaDir.TrimEnd('\')) {
        throw "HKCU InstallFolder still points at QA directory '$savedFolderVal' after uninstall"
    }
}

if ($existingDirBefore -and (-not (Test-Path $existingInstallDir))) {
    throw "QA unexpectedly removed existing $existingInstallDir"
}
if ($null -ne $existingExeInfoBefore) {
    if (-not (Test-Path $existingExe)) {
        throw "QA removed existing $existingExe"
    }
    $existingExeAfter = Get-Item $existingExe
    if ($existingExeAfter.Length -ne $existingExeInfoBefore.Length -or $existingExeAfter.LastWriteTimeUtc -ne $existingExeInfoBefore.LastWriteTimeUtc) {
        throw "QA modified existing $existingExe"
    }
}
Write-Host "MSI_QA_LEFT_NO_RESIDUE=True"
Write-Host "RELEASE_DONE=True VERSION=$ver"
