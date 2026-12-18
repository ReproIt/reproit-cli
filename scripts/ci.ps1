# Run the checks of the Windows CI job: build, clippy, tests, and install.ps1 against a local
# release mirror. It stops at the first failure. Needs rustup and uv (uv runs the mirror server).
# Run it from any folder: powershell -ExecutionPolicy Bypass -File scripts\ci.ps1
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$repo = Split-Path -Parent $PSScriptRoot

function Step([string]$name) {
    Write-Output "`n== $name"
}

# Native tools write progress to stderr. Windows PowerShell turns those lines into errors when
# stderr is redirected, so these functions judge a tool by its exit code only.
function Invoke-Checked([string]$exe, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    & $exe @arguments 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$exe $($arguments -join ' ') failed with exit code $LASTEXITCODE" }
}

function Get-UvPython {
    $ErrorActionPreference = 'Continue'
    $out = & uv run --no-project python -c 'import sys; print(sys.executable)' 2>$null
    if ($LASTEXITCODE -ne 0) { throw 'uv cannot find or install a Python' }
    return "$out".Trim()
}

# Runs install.ps1 in a new Windows PowerShell with the extra variables, and returns its exit code.
# The variables of this session stay as they were.
function Invoke-Installer([hashtable]$vars) {
    $ErrorActionPreference = 'Continue'
    $old = @{}
    foreach ($name in $vars.Keys) {
        $old[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $vars[$name], 'Process')
    }
    try {
        & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $repo 'install.ps1') 2>&1 |
            Out-Host
        return $LASTEXITCODE
    } finally {
        foreach ($name in $old.Keys) { [Environment]::SetEnvironmentVariable($name, $old[$name], 'Process') }
    }
}

# Writes a release of reproit.exe for $tag to the mirror. With $badSum, the checksum file names
# another digest.
function New-Release([string]$root, [string]$tag, [string]$exe, [switch]$badSum) {
    $name = "reproit-$tag-x86_64-pc-windows-msvc"
    $dir = Join-Path $root "download\$tag"
    New-Item -ItemType Directory -Force -Path (Join-Path $dir $name) | Out-Null
    Copy-Item -LiteralPath $exe -Destination (Join-Path $dir $name)
    $zip = Join-Path $dir "$name.zip"
    Compress-Archive -Path (Join-Path $dir $name) -DestinationPath $zip
    $hash = if ($badSum) { '0' * 64 } else { (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLower() }
    [IO.File]::WriteAllText("$zip.sha256", "$hash  $name.zip`n")
}

function Get-FreePort {
    $probe = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $probe.Start()
    try { return $probe.LocalEndpoint.Port } finally { $probe.Stop() }
}

function Wait-Server([string]$url) {
    for ($i = 0; $i -lt 100; $i++) {
        try { Invoke-WebRequest -UseBasicParsing -Uri $url | Out-Null; return } catch { Start-Sleep -Milliseconds 100 }
    }
    throw "the mirror server at $url did not start"
}

function Test-Installer([string]$exe) {
    $root = Join-Path ([IO.Path]::GetTempPath()) ("reproit-ci-" + [guid]::NewGuid())
    New-Release $root 'v0.0.0-ci' $exe
    New-Release $root 'v0.0.1-bad' $exe -badSum
    # The python that uv picks, started directly, so that stopping it stops the server.
    $python = Get-UvPython
    $port = Get-FreePort
    $server = Start-Process -FilePath $python -PassThru -WindowStyle Hidden -ArgumentList @(
        '-m', 'http.server', "$port", '--bind', '127.0.0.1', '--directory', $root)
    try {
        Wait-Server "http://127.0.0.1:$port/"
        $base = "http://127.0.0.1:$port/download"
        $good = Join-Path $root 'bin'
        $pathBefore = [Environment]::GetEnvironmentVariable('Path', 'User')
        $code = Invoke-Installer @{ REPROIT_DOWNLOAD_BASE = $base; REPROIT_VERSION = 'v0.0.0-ci'
            REPROIT_INSTALL_DIR = $good; REPROIT_NO_MODIFY_PATH = '1' }
        if ($code -ne 0) { throw "install.ps1 failed with exit code $code" }
        Invoke-Checked (Join-Path $good 'reproit.exe') @('--help')
        if ([Environment]::GetEnvironmentVariable('Path', 'User') -ne $pathBefore) {
            throw 'install.ps1 changed the user PATH with REPROIT_NO_MODIFY_PATH=1'
        }

        $bad = Join-Path $root 'bad-bin'
        $code = Invoke-Installer @{ REPROIT_DOWNLOAD_BASE = $base; REPROIT_VERSION = 'v0.0.1-bad'
            REPROIT_INSTALL_DIR = $bad; REPROIT_NO_MODIFY_PATH = '1' }
        if ($code -eq 0) { throw 'install.ps1 accepted a checksum mismatch' }
        if (Test-Path (Join-Path $bad 'reproit.exe')) { throw 'install.ps1 installed after a checksum mismatch' }

        # Only a throwaway CI machine checks the PATH change, so a local run leaves the PATH alone.
        if ($env:GITHUB_ACTIONS -eq 'true') { Test-PathChange $base $root }
    } finally {
        Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Test-PathChange([string]$base, [string]$root) {
    $dir = Join-Path $root 'path-bin'
    $code = Invoke-Installer @{ REPROIT_DOWNLOAD_BASE = $base; REPROIT_VERSION = 'v0.0.0-ci'
        REPROIT_INSTALL_DIR = $dir; REPROIT_NO_MODIFY_PATH = $null }
    if ($code -ne 0) { throw "install.ps1 failed with exit code $code" }
    $entries = [Environment]::GetEnvironmentVariable('Path', 'User') -split ';'
    if ($entries -notcontains $dir) { throw "install.ps1 did not add $dir to the user PATH" }
}

Push-Location $repo
try {
    Step 'rust: build, clippy, tests'
    Invoke-Checked cargo @('build', '--workspace', '--all-targets')
    Invoke-Checked cargo @('clippy', '--workspace', '--all-targets', '--', '-D', 'warnings')
    Invoke-Checked cargo @('test', '--workspace')

    Step 'install.ps1 against a local release mirror'
    # Cargo builds into CARGO_TARGET_DIR when it is set. A relative one starts at the repository.
    $target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    if (-not [IO.Path]::IsPathRooted($target)) { $target = Join-Path $repo $target }
    Test-Installer (Join-Path $target 'debug\reproit.exe')

    Step 'all checks passed'
} finally {
    Pop-Location
}
