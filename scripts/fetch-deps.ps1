<#
.SYNOPSIS
  Downloads the playback binaries a Windows build bundles (mpv.exe, ffmpeg.exe,
  yt-dlp.exe) into src-tauri/deps.

.DESCRIPTION
  Fixed versions from GitHub releases, each checked against the SHA256 digest
  GitHub publishes for the release asset. Bump a version by updating its URL
  and digest together:

    gh api repos/<owner>/<repo>/releases/tags/<tag> --jq '.assets[] | {name, digest}'

  mpv comes out of our own v1.6.0 installer: the project that builds it
  (https://github.com/zhongfly/mpv-winbuild, here 2026-09-30, mpv commit
  3186d369f9) deletes its releases after a few weeks, and a build pinned to
  one stops working. To bump it, take a current release from there once; the
  next installer then serves as the source. Unpacking it needs 7-Zip.

  Used by the release workflow and for local builds. Existing files are only
  replaced with -Force.
#>
param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$deps = Join-Path $PSScriptRoot "..\src-tauri\deps"
$work = Join-Path ([System.IO.Path]::GetTempPath()) "streameo-deps-$PID"

$downloads = @(
    @{
        Name   = "yt-dlp.exe"
        Url    = "https://github.com/yt-dlp/yt-dlp/releases/download/2026.08.19/yt-dlp.exe"
        Sha256 = "66674953fe251b89f4d08c5f0e35e0728679bd67ab3d7d05c0562af101dd3e7a"
        Inner  = $null
    },
    @{
        Name   = "ffmpeg.exe"
        Url    = "https://github.com/GyanD/codexffmpeg/releases/download/9.0.2/ffmpeg-9.0.2-essentials_build.zip"
        Sha256 = "60f467265b1e312373dbcd92200c2618a74850f98d3d078e94296bb3fa2047ba"
        Inner  = "ffmpeg.exe"
    },
    @{
        Name   = "mpv.exe"
        Url    = "https://github.com/kaveyro/streameoIPTV/releases/download/v1.6.0/streameoIPTV_1.6.0_x64-setup.exe"
        Sha256 = "41e755d12517e8a80c0090f97438ad201084c697fcc02d02656542891e358cfb"
        Inner  = "mpv.exe"
    }
)

function Expand-Download([string]$archive, [string]$target) {
    New-Item -ItemType Directory -Force $target | Out-Null
    if ($archive.EndsWith(".zip")) {
        Expand-Archive -LiteralPath $archive -DestinationPath $target -Force
        return
    }
    $sevenZip = (Get-Command 7z -ErrorAction SilentlyContinue).Source
    if (-not $sevenZip) {
        $installed = Join-Path $env:ProgramFiles "7-Zip\7z.exe"
        if (Test-Path $installed) { $sevenZip = $installed }
    }
    if ($sevenZip) {
        & $sevenZip x $archive "-o$target" -y | Out-Null
    } elseif ($archive.EndsWith(".exe")) {
        throw "7-Zip is needed to unpack $archive (https://www.7-zip.org)"
    } else {
        # Windows' bsdtar reads 7z archives too.
        tar -xf $archive -C $target
    }
    if ($LASTEXITCODE -ne 0) { throw "could not unpack $archive" }
}

New-Item -ItemType Directory -Force $deps | Out-Null
New-Item -ItemType Directory -Force $work | Out-Null
try {
    foreach ($d in $downloads) {
        $dest = Join-Path $deps $d.Name
        if ((Test-Path $dest) -and -not $Force) {
            Write-Host "$($d.Name): already there (use -Force to replace)"
            continue
        }
        $file = Join-Path $work ([System.IO.Path]::GetFileName($d.Url))
        Write-Host "$($d.Name): downloading $($d.Url)"
        Invoke-WebRequest -Uri $d.Url -OutFile $file -UseBasicParsing
        $hash = (Get-FileHash -Algorithm SHA256 $file).Hash.ToLowerInvariant()
        if ($hash -ne $d.Sha256) {
            throw "$($d.Name): SHA256 mismatch (expected $($d.Sha256), got $hash)"
        }
        if ($d.Inner) {
            $unpacked = Join-Path $work ($d.Name + "-unpacked")
            Expand-Download $file $unpacked
            $found = Get-ChildItem -Path $unpacked -Recurse -Filter $d.Inner | Select-Object -First 1
            if (-not $found) { throw "$($d.Inner) not found in $($d.Url)" }
            Copy-Item $found.FullName $dest -Force
        } else {
            Copy-Item $file $dest -Force
        }
        Write-Host "$($d.Name): ok"
    }
} finally {
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
