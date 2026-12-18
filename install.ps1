# Installs the reproit binary from GitHub Releases and verifies its SHA-256 checksum.
# Run it with: irm https://reproit.com/install.ps1 | iex
# Or from a downloaded copy: powershell -ExecutionPolicy Bypass -File install.ps1
# REPROIT_VERSION picks a release tag (default: the latest release).
# REPROIT_INSTALL_DIR picks the folder (default: $env:LOCALAPPDATA\reproit\bin).
# REPROIT_REPO picks the GitHub repository (default: ReproIt/reproit-cli).
# REPROIT_DOWNLOAD_BASE replaces the GitHub download URL, for a mirror.
# REPROIT_NO_MODIFY_PATH=1 leaves the user PATH as it is.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Fail([string]$message) {
    throw "reproit install: $message"
}

function Get-LatestTag([string]$repo) {
    # The latest/download redirect names the tag, which is part of the archive name.
    $request = [System.Net.HttpWebRequest]::Create("https://github.com/$repo/releases/latest")
    $request.AllowAutoRedirect = $false
    $response = $request.GetResponse()
    try {
        $location = $response.Headers['Location']
    } finally {
        $response.Close()
    }
    $tag = ($location -split '/')[-1]
    if ($tag -notmatch '^v') { Fail "cannot find the latest release of $repo" }
    return $tag
}

function Install-Reproit {
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
        Fail "no release build for $env:PROCESSOR_ARCHITECTURE Windows. Build from source: cargo build --release -p reproit-cli"
    }
    $repo = if ($env:REPROIT_REPO) { $env:REPROIT_REPO } else { 'ReproIt/reproit-cli' }
    $version = if ($env:REPROIT_VERSION) { $env:REPROIT_VERSION } else { 'latest' }
    $dir = if ($env:REPROIT_INSTALL_DIR) { $env:REPROIT_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'reproit\bin' }
    $base = if ($env:REPROIT_DOWNLOAD_BASE) { $env:REPROIT_DOWNLOAD_BASE } else { "https://github.com/$repo/releases/download" }

    if ($version -eq 'latest') { $version = Get-LatestTag $repo }
    $archive = "reproit-$version-x86_64-pc-windows-msvc.zip"
    $url = "$base/$version"

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("reproit-" + [guid]::NewGuid())
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        $zip = Join-Path $tmp $archive
        $sumFile = Join-Path $tmp "$archive.sha256"
        Write-Output "downloading $archive"
        Invoke-WebRequest -UseBasicParsing -Uri "$url/$archive" -OutFile $zip
        Invoke-WebRequest -UseBasicParsing -Uri "$url/$archive.sha256" -OutFile $sumFile

        $want = ((Get-Content -Raw -Path $sumFile).Trim() -split '\s+')[0].ToLowerInvariant()
        if ($want -notmatch '^[0-9a-f]{64}$') { Fail "$archive.sha256 has no SHA-256 digest" }
        $got = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLowerInvariant()
        if ($got -ne $want) { Fail "checksum mismatch for ${archive}: got $got, expected $want" }

        Expand-Archive -Path $zip -DestinationPath $tmp -Force
        $exe = Join-Path $tmp "reproit-$version-x86_64-pc-windows-msvc\reproit.exe"
        if (-not (Test-Path -LiteralPath $exe)) { Fail "$archive has no reproit.exe" }
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Copy-Item -LiteralPath $exe -Destination (Join-Path $dir 'reproit.exe') -Force
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force
    }
    Write-Output "installed reproit $version to $(Join-Path $dir 'reproit.exe') (SHA-256 verified)"
    if ($env:REPROIT_NO_MODIFY_PATH -ne '1') { Add-ToUserPath $dir }
}

# Adds $dir to the user PATH unless an entry already names it. A new terminal sees the change.
function Add-ToUserPath([string]$dir) {
    $wanted = $dir.TrimEnd('\')
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @($current -split ';' | Where-Object { $_ })
    if ($entries | Where-Object { $_.TrimEnd('\') -ieq $wanted }) { return }
    $updated = (@($entries) + $wanted) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $updated, 'User')
    Write-Output "added $dir to your user PATH. Open a new terminal to use reproit."
}

try {
    Install-Reproit
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
