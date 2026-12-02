#requires -runAsAdministrator
<#
.SYNOPSIS
  Install lm-swarm as a Windows background service using winsw.
.DESCRIPTION
  Requires the WinSW (Windows Service Wrapper) executable.
  Download: https://github.com/winsw/winsw/releases
.NOTES
  The daemon binds the gateway on gateway.bind_addr (default :8080) and UDP
  discovery on discovery.broadcast_port (default :9101). There is no :9100 listener.
  Ensure Windows Firewall allows inbound on those ports for the subnet.
#>

param(
  [string]$InstallDir = "C:\Program Files\lm-swarm",
  [string]$ServiceName = "lm-swarm",
  [string]$DisplayName = "LM Studio LAN AI Swarm",
  [string]$ConfigPath = "C:\ProgramData\lm-swarm\lm-swarm.toml",
  [string]$DataDir = "C:\ProgramData\lm-swarm\data",
  [string]$WinswExe = "$PSScriptRoot\winsw.exe"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path -LiteralPath $WinswExe)) {
  Write-Error @"
winsw.exe was not found at:
  $WinswExe
Download WinSW from https://github.com/winsw/winsw/releases and place winsw.exe next to this script.
This installer does not download it.
"@
}

$DaemonExe = Join-Path $InstallDir "lm-swarm.exe"
if (-not (Test-Path -LiteralPath $DaemonExe)) {
  Write-Error @"
lm-swarm.exe was not found at:
  $DaemonExe
Build it on Windows first (cargo build --release). A Windows build needs the Windows SDK, or lld-link from the Rust toolchain plus the SDK libraries. This script does not cross-compile.
"@
}

if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
  Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
}

# Create directories
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
New-Item -ItemType Directory -Path $DataDir -Force | Out-Null
New-Item -ItemType Directory -Path (Split-Path -Parent $ConfigPath) -Force | Out-Null

# Write default config if missing
if (-not (Test-Path $ConfigPath)) {
  & "$InstallDir\lm-swarm.exe" --init-config $ConfigPath
}

# WinSW XML configuration
$xml = @"
<service>
  <id>$ServiceName</id>
  <name>$DisplayName</name>
  <description>LM Studio native LAN AI swarm node daemon and OpenAI-compatible gateway.</description>
  <executable>$InstallDir\lm-swarm.exe</executable>
  <arguments>--config "$ConfigPath" --data-dir "$DataDir"</arguments>
  <workingdirectory>$InstallDir</workingdirectory>
  <logmode>rotate</logmode>
  <logpath>$DataDir</logpath>
  <logfilesize>10</logfilesize>
  <lognums>5</lognums>
  <startmode>Automatic</startmode>
</service>
"@

# WinSW loads the XML that shares its own file name. The daemon is already
# lm-swarm.exe, so the wrapper has to use a different name.
$serviceExe = Join-Path $InstallDir "lm-swarm-service.exe"
Copy-Item -LiteralPath $WinswExe -Destination $serviceExe -Force
$utf8 = New-Object System.Text.UTF8Encoding $false
[System.IO.File]::WriteAllText((Join-Path $InstallDir "lm-swarm-service.xml"), $xml.TrimStart(), $utf8)

if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
  & $serviceExe stop
  & $serviceExe uninstall
}

& $serviceExe install
if ($LASTEXITCODE -ne 0) { throw "WinSW install failed with exit $LASTEXITCODE" }
& $serviceExe start
if ($LASTEXITCODE -ne 0) { throw "WinSW start failed with exit $LASTEXITCODE" }

Write-Host "Installed $ServiceName. Gateway: http://localhost:8080/v1" -ForegroundColor Green
Write-Host "Config: $ConfigPath" -ForegroundColor Green
