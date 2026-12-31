# Puts Pebble on this PC for this Windows user and starts it. Needs no administrator. "Install Pebble.cmd" runs it.
# Plain ASCII only: Windows PowerShell.
param([string]$From = $PSScriptRoot, [string]$To = "$env:LOCALAPPDATA\Programs\Pebble", [switch]$Quiet)
$ErrorActionPreference = 'Stop'
function Tell($text, $color = 'Gray') { if (-not $Quiet) { Write-Host "  $text" -ForegroundColor $color } }

$new = "$From\Pebble.exe"; $exe = "$To\Pebble.exe"; $old = "$To\Pebble.old.exe"
if (-not (Test-Path -LiteralPath $new)) { throw 'Pebble.exe is missing. Unpack the whole zip again. If it is still missing, the antivirus may have taken it.' }
if (-not [Environment]::Is64BitOperatingSystem -or [Environment]::OSVersion.Version.Build -lt 19041) { throw 'Pebble needs 64-bit Windows 10 or 11.' }

$running = [bool](Get-Process Pebble -ErrorAction SilentlyContinue)
New-Item -ItemType Directory -Force $To | Out-Null
# A program that runs cannot be overwritten, but it can be renamed.
if (Test-Path -LiteralPath $exe) { try { Move-Item -LiteralPath $exe $old -Force } catch { throw 'Pebble is open. Right-click its icon beside the clock, choose Quit, and run this again.' } }
try { Copy-Item -LiteralPath $new $exe } catch {
    # Without room, or stopped by the antivirus: the Pebble from before comes back.
    if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $exe -Force -ErrorAction SilentlyContinue; Copy-Item -LiteralPath $old $exe -ErrorAction SilentlyContinue }
    throw
}
foreach ($file in 'LICENSE', 'THIRD-PARTY-NOTICES.txt') { if (Test-Path -LiteralPath "$From\$file") { Copy-Item -LiteralPath "$From\$file" $To -Force } }
# Files from the internet carry a mark that keeps Windows from starting them.
Get-ChildItem -LiteralPath $To -File | Unblock-File
if ($Quiet) { return }

$shell = New-Object -ComObject WScript.Shell
foreach ($folder in 'Programs', 'Desktop') {
    $link = $shell.CreateShortcut("$([Environment]::GetFolderPath($folder))\Pebble.lnk")
    $link.TargetPath = $exe
    $link.WorkingDirectory = $To
    $link.Save()
}
Tell 'Pebble is installed. It is on your desktop and in the Start menu.' Green
if ($running) { Tell 'Pebble was open: quit it (right-click its icon beside the clock) and start it again.' Yellow } else { Start-Process $exe }
Tell 'The first start needs a few steps. "How to use.html" shows them one by one.'
