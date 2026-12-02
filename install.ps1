$ErrorActionPreference = "Stop"

$Repo = if ($env:REMOTE_AGENTS_REPO) { $env:REMOTE_AGENTS_REPO } else { "rootagi/remote-agents" }
$Version = if ($env:REMOTE_AGENTS_VERSION) { $env:REMOTE_AGENTS_VERSION } else { "latest" }
$InstallRoot = if ($env:REMOTE_AGENTS_PREFIX) { $env:REMOTE_AGENTS_PREFIX } else { Join-Path $env:LOCALAPPDATA "remote-agents" }
$BinDir = Join-Path $InstallRoot "bin"
$ShareDir = Join-Path $InstallRoot "share\remote-agents"

$Arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    "X64"   { "x86_64" }
    "Arm64" { throw "Prebuilt Windows archives are currently published for x86_64 only. On Windows Arm64, build from source with: cargo build --release --bins" }
    default { throw "Unsupported Windows architecture: $_" }
}

$Archive = "remote-agents-windows-$Arch.zip"
$BaseUrl = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download"
} else {
    "https://github.com/$Repo/releases/download/$Version"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("remote-agents-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ArchivePath = Join-Path $TmpDir $Archive
    $SumsPath = Join-Path $TmpDir "SHA256SUMS"

    Write-Host "Downloading $Archive from $BaseUrl..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS" -OutFile $SumsPath -UseBasicParsing

    $ExpectedLine = Get-Content $SumsPath | Where-Object { $_ -match "\s+\*?$([regex]::Escape($Archive))$" } | Select-Object -First 1
    if (-not $ExpectedLine) {
        throw "Checksum entry for $Archive not found in SHA256SUMS"
    }
    $ExpectedSha = ($ExpectedLine -split "\s+")[0].ToLowerInvariant()
    $ActualSha = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualSha -ne $ExpectedSha) {
        throw "SHA-256 mismatch for $Archive (expected $ExpectedSha, got $ActualSha)"
    }

    $ExtractDir = Join-Path $TmpDir "extract"
    Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force

    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
    New-Item -ItemType Directory -Path $ShareDir -Force | Out-Null

    Copy-Item (Join-Path $ExtractDir "remote-agents.exe") (Join-Path $BinDir "remote-agents.exe") -Force
    $BundledShare = Join-Path $ExtractDir "share\remote-agents"
    if (Test-Path $BundledShare) {
        Get-ChildItem -Path $BundledShare -Filter "remote-agentsd-linux-*" | ForEach-Object {
            Copy-Item $_.FullName (Join-Path $ShareDir $_.Name) -Force
        }
    }

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not ($UserPath -split ";" | Where-Object { $_ -eq $BinDir })) {
        [Environment]::SetEnvironmentVariable("Path", "$BinDir;$UserPath", "User")
        Write-Host "Added $BinDir to your user PATH (restart your terminal to pick it up)."
    }

    Write-Host ""
    Write-Host "Installed remote-agents.exe -> $BinDir\remote-agents.exe"
    Write-Host "Installed static Linux daemons -> $ShareDir\"
}
finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
