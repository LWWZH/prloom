<#
.SYNOPSIS
    Install the latest Prloom release binary on Windows.

.DESCRIPTION
    Downloads prloom-x86_64-pc-windows-msvc.zip from the GitHub Release,
    verifies its SHA-256 against the release's checksums.txt, extracts
    prloom.exe to %LOCALAPPDATA%\Programs\Prloom, and adds that directory
    to the user PATH if missing. Never prompts and never needs admin.
    Safe to re-run: the same version is overwritten.

.PARAMETER Version
    Release tag to install (default: $env:PRLOOM_VERSION, else latest).

.PARAMETER InstallDir
    Install directory (default: $env:PRLOOM_INSTALL_DIR, else
    %LOCALAPPDATA%\Programs\Prloom).

.PARAMETER BaseUrl
    Release download base URL (default: $env:PRLOOM_BASE_URL, else the
    GitHub Release download URL). Used by tests.

.EXAMPLE
    irm https://raw.githubusercontent.com/LWWZH/prloom/main/scripts/install.ps1 | iex
#>
[CmdletBinding()]
param(
    [string]$Version = $env:PRLOOM_VERSION,
    [string]$InstallDir = $env:PRLOOM_INSTALL_DIR,
    [string]$BaseUrl = $env:PRLOOM_BASE_URL
)

# Everything below runs in an inner scope so that invoking this script via
# `irm ... | iex` does not leak variables or preference settings (e.g.
# $ErrorActionPreference) into the caller's interactive session.
& {

    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    }
    catch {
        # PowerShell 7 handles TLS negotiation itself; nothing to configure.
    }

    $repoUrl = 'https://github.com/LWWZH/prloom'
    $target = 'x86_64-pc-windows-msvc'
    $asset = "prloom-$target.zip"

    # --- Platform -------------------------------------------------------------

    # PROCESSOR_ARCHITEW6432 covers 32-bit PowerShell on 64-bit Windows,
    # where PROCESSOR_ARCHITECTURE reports 'x86' for the host process.
    if ('AMD64' -notin @($env:PROCESSOR_ARCHITECTURE, $env:PROCESSOR_ARCHITEW6432)) {
        throw "No prebuilt Prloom binary for architecture '$env:PROCESSOR_ARCHITECTURE' (only Windows x86_64 is supported). Try: cargo install prloom"
    }

    if ([string]::IsNullOrWhiteSpace($InstallDir)) {
        if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
            throw 'LOCALAPPDATA is not set; pass -InstallDir to choose an install directory.'
        }
        $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\Prloom'
    }
    $InstallDir = $InstallDir.TrimEnd('\')

    # --- Resolve download location --------------------------------------------

    if ([string]::IsNullOrWhiteSpace($BaseUrl)) {
        if (-not [string]::IsNullOrWhiteSpace($Version)) {
            if ($Version -match '[/\\]' -or $Version -match '\.\.') {
                throw "Invalid version: $Version"
            }
            $BaseUrl = "$repoUrl/releases/download/$Version"
        }
        else {
            $BaseUrl = "$repoUrl/releases/latest/download"
        }
    }
    $BaseUrl = $BaseUrl.TrimEnd('/')

    # --- Download, verify, install --------------------------------------------

    $tmpDir = Join-Path $env:TEMP ("prloom-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force $tmpDir | Out-Null

    try {
        $archivePath = Join-Path $tmpDir $asset
        $checksumsPath = Join-Path $tmpDir 'checksums.txt'

        Write-Host "Downloading $asset..."
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/$asset" -OutFile $archivePath
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/checksums.txt" -OutFile $checksumsPath

        $expected = $null
        foreach ($line in Get-Content -LiteralPath $checksumsPath) {
            $parts = @($line.Trim() -split '\s+' | Where-Object { $_ -ne '' })
            if ($parts.Count -ge 2 -and $parts[1].TrimStart('*') -eq $asset) {
                $expected = $parts[0]
                break
            }
        }
        if (-not $expected) {
            throw "$asset is not listed in checksums.txt; refusing to install an unverified download."
        }

        $actual = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $expected.ToLowerInvariant()) {
            throw "Checksum mismatch for ${asset}: expected $($expected.ToLowerInvariant()), got $actual. Refusing to install."
        }
        Write-Host 'Checksum verified.'

        $extractDir = Join-Path $tmpDir 'extract'
        Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir -Force
        $binary = Join-Path $extractDir "prloom-$target\prloom.exe"
        if (-not (Test-Path -LiteralPath $binary)) {
            throw "Unexpected archive layout: $binary not found."
        }

        # Verify the binary runs before replacing anything at the destination.
        $versionOutput = & $binary --version
        if ($LASTEXITCODE -ne 0) {
            throw "The downloaded binary does not run on this machine. Nothing was installed; try: cargo install prloom"
        }

        New-Item -ItemType Directory -Force $InstallDir | Out-Null
        $dest = Join-Path $InstallDir 'prloom.exe'
        $tmpDest = Join-Path $InstallDir (".prloom.exe.new-" + [Guid]::NewGuid().ToString('N'))
        Copy-Item -LiteralPath $binary -Destination $tmpDest -Force
        try {
            Move-Item -LiteralPath $tmpDest -Destination $dest -Force
        }
        catch {
            Remove-Item -LiteralPath $tmpDest -Force -ErrorAction SilentlyContinue
            throw "Could not install $dest (is Prloom currently running? Close it and re-run). Original error: $($_.Exception.Message)"
        }

        # User PATH (never the machine PATH: no admin needed). Read and write
        # the raw registry value so existing %VAR% tokens and the
        # REG_EXPAND_SZ type are preserved; only the duplicate check expands.
        $regKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        if (-not $regKey) {
            $regKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        }
        try {
            $rawUserPath = [string]$regKey.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $expandedEntries = @()
            if ($rawUserPath) {
                $expandedEntries = @($rawUserPath -split ';' | Where-Object { $_ -ne '' } | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') })
            }
            if ($expandedEntries -notcontains $InstallDir) {
                if ([string]::IsNullOrEmpty($rawUserPath)) {
                    $newRawPath = $InstallDir
                }
                else {
                    $newRawPath = $rawUserPath.TrimEnd(';') + ';' + $InstallDir
                }
                $regKey.SetValue('Path', $newRawPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                Write-Host "Added $InstallDir to your user PATH (open a new terminal to use it)."
            }
        }
        finally {
            $regKey.Close()
        }
        $sessionEntries = @($env:Path -split ';' | Where-Object { $_ -ne '' } | ForEach-Object { $_.TrimEnd('\') })
        if ($sessionEntries -notcontains $InstallDir) {
            $env:Path = $env:Path.TrimEnd(';') + ';' + $InstallDir
        }

        Write-Host "Installed $versionOutput to $dest"
    }
    finally {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }

}
