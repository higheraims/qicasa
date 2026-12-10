# Build qicasa for Windows and package it: a portable zip and an Inno Setup
# installer, both written to dist\. Compatible with Windows PowerShell 5.1.
#
#   scripts\package-windows.ps1 [-SkipBuild] [-Version 1.2.3]
param(
    [switch]$SkipBuild,
    [string]$Version
)

$ErrorActionPreference = 'Stop'

$Root   = Split-Path -Parent $PSScriptRoot
$Target = 'x86_64-pc-windows-msvc'
$Dist   = Join-Path $Root 'dist'
$Stage  = Join-Path $Dist 'stage'

# Version: from the root Cargo.toml [workspace.package] unless given.
if (-not $Version) {
    $inSection = $false
    foreach ($line in Get-Content (Join-Path $Root 'Cargo.toml')) {
        if ($line -match '^\s*\[(.+)\]\s*$') {
            $inSection = ($Matches[1] -eq 'workspace.package')
        } elseif ($inSection -and $line -match '^\s*version\s*=\s*"([^"]+)"') {
            $Version = $Matches[1]
            break
        }
    }
    if (-not $Version) { throw 'Could not read version from [workspace.package] in Cargo.toml.' }
}
Write-Host "Packaging qicasa $Version"

if (-not $SkipBuild) {
    Push-Location $Root
    try {
        & cargo build --release -p qicasa --target $Target
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit code $LASTEXITCODE)." }
    } finally {
        Pop-Location
    }
}

# CI keeps build output in a persistent CARGO_TARGET_DIR; honour it.
$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Root 'target' }
$Exe = Join-Path $TargetDir "$Target\release\qicasa.exe"
if (-not (Test-Path $Exe)) { throw "Missing $Exe. Run without -SkipBuild." }

# Fresh staging dir.
if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null

Copy-Item $Exe $Stage
Copy-Item (Join-Path $Root 'LICENSE') $Stage
Copy-Item (Join-Path $Root 'NOTICE') $Stage

# The exe imports the Visual C++ runtime (VCRUNTIME140*.dll, MSVCP140*.dll).
# Rather than require users to install the redistributable, ship the DLLs
# app-locally next to the exe; Microsoft permits this for these files. They
# come from the Visual Studio redist folder on the build machine. If they are
# not found we only warn: the package still builds but needs the system
# redistributable installed.
function Find-CrtDir {
    $pf86 = ${env:ProgramFiles(x86)}
    if (-not $pf86) { return $null }
    $vswhere = Join-Path $pf86 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path $vswhere)) { return $null }
    $installs = & $vswhere -products '*' -latest -property installationPath
    if ($LASTEXITCODE -ne 0 -or -not $installs) { return $null }
    foreach ($inst in @($installs)) {
        $redist = Join-Path $inst 'VC\Redist\MSVC'
        if (-not (Test-Path $redist)) { continue }
        # Newest version first; take the first with an x64 CRT folder.
        $versions = Get-ChildItem $redist -Directory | Sort-Object Name -Descending
        foreach ($v in $versions) {
            $x64 = Join-Path $v.FullName 'x64'
            if (-not (Test-Path $x64)) { continue }
            $crt = Get-ChildItem $x64 -Directory -Filter 'Microsoft.VC*.CRT' |
                Sort-Object Name -Descending | Select-Object -First 1
            if ($crt) { return $crt.FullName }
        }
    }
    return $null
}

$crtDir = Find-CrtDir
$missing = $true
if ($crtDir) {
    $missing = $false
    foreach ($dll in 'vcruntime140.dll', 'vcruntime140_1.dll', 'msvcp140.dll', 'msvcp140_1.dll') {
        $src = Join-Path $crtDir $dll
        if (Test-Path $src) {
            Copy-Item $src $Stage
            Write-Host "Bundled $dll from $crtDir"
        } else {
            $missing = $true
        }
    }
}
if ($missing) {
    Write-Warning 'Could not find the VC++ runtime DLLs (vcruntime140*.dll, msvcp140*.dll; via vswhere, VC\Redist\MSVC\<ver>\x64\Microsoft.VC*.CRT). The package will NOT bundle the VC++ runtime; users may need the Microsoft Visual C++ Redistributable.'
}

# ONNX Runtime: Microsoft's official build, loaded at run time from beside the
# exe (core/Cargo.toml says why). scripts/fetch-onnxruntime.sh downloads it.
# Its MIT licence and third-party notices go with it.
$Ort = Join-Path $Root 'third_party\onnxruntime'
if (-not (Test-Path (Join-Path $Ort 'onnxruntime.dll'))) {
    throw "Missing $Ort\onnxruntime.dll. Run scripts/fetch-onnxruntime.sh first."
}
Copy-Item (Join-Path $Ort 'onnxruntime.dll') $Stage
$OrtLicences = Join-Path $Stage 'licenses\onnxruntime'
New-Item -ItemType Directory -Force -Path $OrtLicences | Out-Null
Copy-Item (Join-Path $Ort 'LICENSE') $OrtLicences
Copy-Item (Join-Path $Ort 'ThirdPartyNotices.txt') $OrtLicences
Write-Host "Bundled ONNX Runtime $((Get-Content (Join-Path $Ort 'VERSION')).Trim())"

$readme = @'
qicasa - a local-first photo library manager.

Run qicasa.exe. Your library data is kept in %APPDATA%\qicasa and its
cache in %LOCALAPPDATA%\qicasa. Uninstalling or deleting this folder does
not remove them.

LICENSE is the GPL-3.0 licence; NOTICE lists third-party terms.
licenses\onnxruntime holds the licence and notices for onnxruntime.dll.
'@
Set-Content -Path (Join-Path $Stage 'README.txt') -Value $readme -Encoding ASCII

# Portable zip.
$Zip = Join-Path $Dist "qicasa-$Version-windows-x64.zip"
if (Test-Path $Zip) { Remove-Item -Force $Zip }
Compress-Archive -Path (Join-Path $Stage '*') -DestinationPath $Zip
Write-Host "Wrote $Zip"

# Installer via Inno Setup.
$iscc = $null
$cmd = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
if ($cmd) { $iscc = $cmd.Source }
if (-not $iscc) {
    $candidates = @()
    if (${env:ProgramFiles(x86)}) { $candidates += (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe') }
    if ($env:ProgramFiles)        { $candidates += (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe') }
    foreach ($c in $candidates) { if (Test-Path $c) { $iscc = $c; break } }
}
if (-not $iscc) {
    throw 'Inno Setup 6 (ISCC.exe) not found on PATH or in Program Files. Install it and retry.'
}

$Iss = Join-Path $Root 'packaging\windows\qicasa.iss'
& $iscc "/DAppVersion=$Version" "/DStageDir=$Stage" "/DOutDir=$Dist" $Iss
if ($LASTEXITCODE -ne 0) { throw "ISCC failed (exit code $LASTEXITCODE)." }

Write-Host "Wrote $(Join-Path $Dist "qicasa-$Version-windows-x64-setup.exe")"
