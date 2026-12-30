[CmdletBinding()]
param(
    [string]$Version = "latest",
    [string]$InstallDir = "$env:LOCALAPPDATA\Programs\chrome-lens-ocr",
    [switch]$InstallService,
    [switch]$SetupShareX,
    [string]$LocalExe = ""
)

$ErrorActionPreference = "Stop"

$Repo = "bropines/chrome-lens-rs"
$ExeName = "chrome_lens_ocr.exe"
$TargetExe = Join-Path $InstallDir $ExeName
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("chrome-lens-ocr-install-" + [System.Guid]::NewGuid().ToString("N"))

function Add-ToUserPath {
    param([string]$Directory)
    $current = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($null -eq $current) { $current = "" }
    $entries = $current -split ";" | Where-Object { $_ -ne "" }
    $normalized = $Directory.TrimEnd("\")
    foreach ($entry in $entries) {
        if ($entry.TrimEnd("\") -ieq $normalized) {
            return $false
        }
    }
    $updated = if ($entries.Count -gt 0) { ($entries + $Directory) -join ";" } else { $Directory }
    [Environment]::SetEnvironmentVariable("Path", $updated, "User")
    if (-not (($env:Path -split ";") | Where-Object { $_.TrimEnd("\") -ieq $normalized })) {
        $env:Path = "$env:Path;$Directory"
    }
    return $true
}

function Stop-RunningDaemon {
    $procs = Get-Process -Name "chrome_lens_ocr" -ErrorAction SilentlyContinue
    if ($procs) {
        Write-Host "Stopping running chrome_lens_ocr process(es)..."
        $procs | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 500
    }
}

try {
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    New-Item -ItemType Directory -Force -Path $TempDir | Out-Null

    $SourceExe = $null

    if ($LocalExe -ne "") {
        $resolved = Resolve-Path -LiteralPath $LocalExe -ErrorAction Stop
        $SourceExe = $resolved.Path
        Write-Host "Installing from local binary: $SourceExe"
    } else {
        $ReleaseApi = if ($Version -eq "latest") {
            "https://api.github.com/repos/$Repo/releases/latest"
        } else {
            $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
            "https://api.github.com/repos/$Repo/releases/tags/$tag"
        }

        Write-Host "Fetching release metadata from $ReleaseApi..."
        $headers = @{ "User-Agent" = "chrome-lens-ocr-installer" }
        $release = Invoke-RestMethod -Uri $ReleaseApi -Headers $headers

        $asset = $release.assets | Where-Object {
            $_.name -match "x86_64-pc-windows-msvc.*\.zip$"
        } | Select-Object -First 1

        if (-not $asset) {
            throw "Could not find a Windows x86_64 zip asset in release $($release.tag_name)."
        }

        $zipPath = Join-Path $TempDir $asset.name
        Write-Host "Downloading $($asset.name)..."
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $zipPath -Headers $headers

        $shaAsset = $release.assets | Where-Object {
            $_.name -eq "$($asset.name).sha256"
        } | Select-Object -First 1

        if ($shaAsset) {
            $shaPath = Join-Path $TempDir $shaAsset.name
            Invoke-WebRequest -Uri $shaAsset.browser_download_url -OutFile $shaPath -Headers $headers
            $expected = ((Get-Content -LiteralPath $shaPath -Raw).Trim() -split "\s+")[0].ToLowerInvariant()
            $sha256 = [System.Security.Cryptography.SHA256]::Create()
            $stream = [System.IO.File]::OpenRead($zipPath)
            try {
                $actual = ([System.BitConverter]::ToString($sha256.ComputeHash($stream))).Replace("-", "").ToLowerInvariant()
            } finally {
                $stream.Dispose()
                $sha256.Dispose()
            }
            if ($actual -ne $expected) {
                throw "SHA-256 verification failed! Expected $expected, got $actual."
            }
            Write-Host "SHA-256 checksum verified."
        } else {
            Write-Warning "No .sha256 checksum asset found for $($asset.name); skipping checksum verification."
        }

        $extractDir = Join-Path $TempDir "extract"
        if (Test-Path -LiteralPath $extractDir) { Remove-Item -LiteralPath $extractDir -Recurse -Force }
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $extractDir)
        $found = Get-ChildItem -Path $extractDir -Filter $ExeName -Recurse | Select-Object -First 1
        if (-not $found) {
            throw "Archive did not contain $ExeName."
        }
        $SourceExe = $found.FullName
    }

    Stop-RunningDaemon

    # Stage in the same directory so Move-Item is atomic on the same volume.
    $StagedExe = Join-Path $InstallDir "$ExeName.new"
    Copy-Item -LiteralPath $SourceExe -Destination $StagedExe -Force

    if (Test-Path -LiteralPath $TargetExe) {
        $OldExe = Join-Path $InstallDir "$ExeName.old"
        Remove-Item -LiteralPath $OldExe -Force -ErrorAction SilentlyContinue
        Move-Item -LiteralPath $TargetExe -Destination $OldExe -Force
        try {
            Move-Item -LiteralPath $StagedExe -Destination $TargetExe -Force
            Remove-Item -LiteralPath $OldExe -Force -ErrorAction SilentlyContinue
        } catch {
            Move-Item -LiteralPath $OldExe -Destination $TargetExe -Force -ErrorAction SilentlyContinue
            throw
        }
    } else {
        Move-Item -LiteralPath $StagedExe -Destination $TargetExe -Force
    }

    Write-Host "Installed $ExeName to $TargetExe"

    if (Add-ToUserPath -Directory $InstallDir) {
        Write-Host "Added $InstallDir to your User PATH (restart open terminals to pick it up)."
    }

    if ($InstallService) {
        Write-Host "Installing login autostart service..."
        & $TargetExe service install
        if ($LASTEXITCODE -ne 0) {
            throw "chrome_lens_ocr service install exited with code $LASTEXITCODE"
        }
    }

    if ($SetupShareX) {
        Write-Host "Configuring ShareX custom uploader..."
        & $TargetExe sharex --mode uploader
        if ($LASTEXITCODE -ne 0) {
            throw "chrome_lens_ocr sharex --mode uploader exited with code $LASTEXITCODE"
        }
    }

    Write-Host "Done."
} finally {
    Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
}
