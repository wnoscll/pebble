# Builds what others get into dist: both apps without the paths of this computer
# in them, the licences, the checksums, the zip for friends and update.json, which
# tells every Pebble about the new version. See mobile/README.md for signing.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

function Assert-Success($what) { if ($LASTEXITCODE -ne 0) { throw "$what failed." } }

$dist = Join-Path $PSScriptRoot 'dist'
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot 'target' }
$target = [IO.Path]::GetFullPath($target)
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }

# Both compilers write the paths of source files into the program. For Rust the
# last match wins; the C compiler builds the cryptography.
$oldRust, $oldC = $env:CARGO_ENCODED_RUSTFLAGS, $env:CFLAGS
$env:CFLAGS = "/experimental:deterministic /pathmap:$env:USERPROFILE=home"
# A new Windows does not have Microsoft's C runtime, so the program contains it.
$env:CARGO_ENCODED_RUSTFLAGS = @(
    '-Ctarget-feature=+crt-static'
    "--remap-path-prefix=$PSScriptRoot=pebble"
    "--remap-path-prefix=$target=target"
    "--remap-path-prefix=$cargo=cargo"
) -join [char]0x1f
try {
    cargo build --release --locked --target-dir $target
    Assert-Success 'The Windows app'
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS, $env:CFLAGS = $oldRust, $oldC
}
node mobile/android/build.mjs
Assert-Success 'The Android app'

if (Test-Path $dist) { Remove-Item $dist -Recurse -Force }
New-Item -ItemType Directory $dist | Out-Null
Copy-Item (Join-Path $target 'release\pebble.exe') (Join-Path $dist 'Pebble.exe')
Copy-Item 'mobile\android\Pebble.apk', 'LICENSE', 'THIRD-PARTY-NOTICES.txt' $dist

# Without the zeros, text in UTF-16 reads like any other.
$text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes((Join-Path $dist 'Pebble.exe'))).Replace("`0", '')
foreach ($private in $env:USERPROFILE, $env:USERPROFILE.Replace('\', '/'), $PSScriptRoot) {
    if ($text.IndexOf($private, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
        Remove-Item $dist -Recurse -Force
        throw "Pebble.exe contains the path $private."
    }
}

node release.mjs sign
Assert-Success 'The note for updates'

# The zip for friends: an installer, a guide with its pictures inside, and Pebble.
$pack = Join-Path $dist 'Pebble'
$files = New-Item -ItemType Directory (Join-Path $pack 'files')
Copy-Item 'send\Install Pebble.cmd' $pack
Copy-Item 'send\setup.ps1', 'LICENSE', 'THIRD-PARTY-NOTICES.txt', (Join-Path $dist 'Pebble.exe') $files
$guide = [regex]::Replace([IO.File]::ReadAllText("$PSScriptRoot\send\How to use.html"), 'src="pictures/([\w-]+\.png)"', {
    param($m) 'src="data:image/png;base64,' + [Convert]::ToBase64String([IO.File]::ReadAllBytes("$PSScriptRoot\docs\$($m.Groups[1].Value)")) + '"'
})
if ($guide -match 'src="pictures') { throw 'A picture of the guide was not put in.' }
[IO.File]::WriteAllText((Join-Path $pack 'How to use.html'), $guide)
Compress-Archive $pack (Join-Path $dist 'Pebble.zip')
Remove-Item $pack -Recurse -Force

$sums = Get-ChildItem $dist | Get-FileHash -Algorithm SHA256 | ForEach-Object { "$($_.Hash.ToLower())  $(Split-Path $_.Path -Leaf)" }
[IO.File]::WriteAllText((Join-Path $dist 'SHA256SUMS.txt'), ($sums -join "`n") + "`n")
Write-Host "Done: $dist"
