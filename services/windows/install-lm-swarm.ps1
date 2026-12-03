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
  The service runs as the virtual account NT SERVICE\<ServiceName>, not LocalSystem.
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

function ConvertTo-XmlText([string]$Value) {
  if ($null -eq $Value) { return "" }
  return ($Value -replace '&', '&amp;' -replace '<', '&lt;' -replace '>', '&gt;' -replace '"', '&quot;')
}

# A per-service virtual account. Windows creates NT SERVICE\<name> when the
# service is installed; it is not a shared LocalSystem identity.
$serviceAccount = "NT SERVICE\$ServiceName"
$id = ConvertTo-XmlText $ServiceName
$name = ConvertTo-XmlText $DisplayName
$executable = ConvertTo-XmlText (Join-Path $InstallDir "lm-swarm.exe")
$arguments = ConvertTo-XmlText "--config `"$ConfigPath`" --data-dir `"$DataDir`""
$workingDirectory = ConvertTo-XmlText $InstallDir
$logPath = ConvertTo-XmlText $DataDir
$account = ConvertTo-XmlText $serviceAccount

# WinSW XML configuration
$xml = @"
<service>
  <id>$id</id>
  <name>$name</name>
  <description>LM Studio native LAN AI swarm node daemon and OpenAI-compatible gateway.</description>
  <serviceaccount>
    <username>$account</username>
    <allowservicelogon>true</allowservicelogon>
  </serviceaccount>
  <executable>$executable</executable>
  <arguments>$arguments</arguments>
  <workingdirectory>$workingDirectory</workingdirectory>
  <logmode>rotate</logmode>
  <logpath>$logPath</logpath>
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

# The virtual account exists only after the service is registered. Grant it
# the install tree, the config, and the data directory it has to write.
& icacls.exe $InstallDir "/grant" "${serviceAccount}:(OI)(CI)RX"
if ($LASTEXITCODE -ne 0) { throw "icacls failed for $InstallDir with exit $LASTEXITCODE" }
& icacls.exe $DataDir "/grant" "${serviceAccount}:(OI)(CI)M"
if ($LASTEXITCODE -ne 0) { throw "icacls failed for $DataDir with exit $LASTEXITCODE" }
$configDir = Split-Path -Parent $ConfigPath
& icacls.exe $configDir "/grant" "${serviceAccount}:(OI)(CI)RX"
if ($LASTEXITCODE -ne 0) { throw "icacls failed for $configDir with exit $LASTEXITCODE" }
if (Test-Path -LiteralPath $ConfigPath) {
  & icacls.exe $ConfigPath "/grant" "${serviceAccount}:R"
  if ($LASTEXITCODE -ne 0) { throw "icacls failed for $ConfigPath with exit $LASTEXITCODE" }
}

& $serviceExe start
if ($LASTEXITCODE -ne 0) { throw "WinSW start failed with exit $LASTEXITCODE" }

Write-Host "Installed $ServiceName. Gateway: http://localhost:8080/v1" -ForegroundColor Green
Write-Host "Config: $ConfigPath" -ForegroundColor Green
