#requires -runAsAdministrator
<#
.SYNOPSIS
  Install lm-swarm as a Windows background service using winsw.
.DESCRIPTION
  Requires the WinSW (Windows Service Wrapper) executable.
  Download: https://github.com/winsw/winsw/releases
  By default binds the gateway on 0.0.0.0:8080 (allow_plaintext_lan = true)
  and configures Windows Defender Firewall for Tailscale (100.64.0.0/10) and
  the local subnet. Pass -Loopback to bind 127.0.0.1:8080 instead.
.PARAMETER Loopback
  Bind gateway to 127.0.0.1:8080 with allow_plaintext_lan = false and skip firewall rules.
.PARAMETER Seed
  Optional seed peer(s) (`host:port` or `ip:port`) added to discovery.manual_peers.
.PARAMETER GatewayKey
  Optional gateway API key written to auth.gateway_api_key.
.PARAMETER AdminKey
  Optional admin API key written to auth.admin_api_key.
.PARAMETER InferenceUrl
  Optional local OpenAI-compatible inference base URL written to node.inference_url (e.g. http://127.0.0.1:1234/v1).
.PARAMETER DisableNicPowerSave
  Disable Windows power-saving sleep on active physical network adapters.
.NOTES
  The daemon binds the gateway on gateway.bind_addr (default 0.0.0.0:8080) and UDP
  discovery on discovery.broadcast_port (default :9101). There is no :9100 listener.
  The service runs as the virtual account NT SERVICE\<ServiceName>, not LocalSystem.
#>

param(
  [string]$InstallDir = "C:\Program Files\lm-swarm",
  [string]$ServiceName = "lm-swarm",
  [string]$DisplayName = "LM Studio LAN AI Swarm",
  [string]$ConfigPath = "C:\ProgramData\lm-swarm\lm-swarm.toml",
  [string]$DataDir = "C:\ProgramData\lm-swarm\data",
  [string]$WinswExe = "$PSScriptRoot\winsw.exe",
  [switch]$Loopback,
  [string[]]$Seed = @(),
  [string]$GatewayKey = "",
  [string]$AdminKey = "",
  [string]$InferenceUrl = "",
  [switch]$DisableNicPowerSave
)

$ErrorActionPreference = "Stop"

function ConvertTo-NormalizedPeer([string]$Value) {
  if ($null -eq $Value) { return "" }
  $v = $Value.Trim()
  $v = $v -replace '^(?i)https?://', ''
  $v = $v.TrimEnd('/')
  return $v.Trim()
}

function ConvertTo-TomlString([string]$Value) {
  if ($null -eq $Value) { return '""' }
  $escaped = $Value.Replace('\', '\\').Replace('"', '\"')
  return '"' + $escaped + '"'
}

function Get-QuotedItems([string]$Raw) {
  $items = New-Object System.Collections.Generic.List[string]
  if ([string]::IsNullOrEmpty($Raw)) { return $items }
  $inQuote = $false
  $escaped = $false
  $sb = New-Object System.Text.StringBuilder
  for ($i = 0; $i -lt $Raw.Length; $i++) {
    $ch = $Raw[$i]
    if (-not $inQuote) {
      if ($ch -eq '"') {
        $inQuote = $true
        $sb.Clear() | Out-Null
      } elseif ($ch -eq '#') {
        break
      }
    } else {
      if ($escaped) {
        $sb.Append($ch) | Out-Null
        $escaped = $false
      } elseif ($ch -eq '\') {
        $escaped = $true
      } elseif ($ch -eq '"') {
        $inQuote = $false
        $items.Add($sb.ToString())
      } else {
        $sb.Append($ch) | Out-Null
      }
    }
  }
  return $items
}

function Format-ManualPeersLine([string]$ExistingRaw, [string[]]$NewSeeds) {
  $merged = New-Object System.Collections.Generic.List[string]
  $seen = New-Object 'System.Collections.Generic.HashSet[string]'
  foreach ($item in (Get-QuotedItems $ExistingRaw)) {
    if (-not [string]::IsNullOrWhiteSpace($item) -and $seen.Add($item)) {
      $merged.Add($item)
    }
  }
  foreach ($s in $NewSeeds) {
    if (-not [string]::IsNullOrWhiteSpace($s) -and $seen.Add($s)) {
      $merged.Add($s)
    }
  }
  $quoted = @()
  foreach ($m in $merged) {
    $quoted += (ConvertTo-TomlString $m)
  }
  return "manual_peers = [" + ($quoted -join ", ") + "]"
}

function Update-TomlConfig {
  param(
    [string]$Path,
    [bool]$ApplyBind,
    [string]$BindAddr,
    [string]$AllowLan,
    [string[]]$NormalizedSeeds,
    [string]$GwKey,
    [string]$AdmKey,
    [string]$InfUrl
  )

  $hasSeeds = ($NormalizedSeeds.Count -gt 0)
  $hasGwKey = (-not [string]::IsNullOrEmpty($GwKey))
  $hasAdmKey = (-not [string]::IsNullOrEmpty($AdmKey))
  $hasInfUrl = (-not [string]::IsNullOrEmpty($InfUrl))

  if (-not $ApplyBind -and -not $hasSeeds -and -not $hasGwKey -and -not $hasAdmKey -and -not $hasInfUrl) {
    return
  }

  $utf8 = New-Object System.Text.UTF8Encoding $false
  $lines = [System.IO.File]::ReadAllLines($Path, $utf8)
  $out = New-Object System.Collections.Generic.List[string]

  $section = ""
  $wroteBind = $false
  $wroteLan = $false
  $wrotePeers = $false
  $wroteGw = $false
  $wroteAdm = $false
  $wroteInf = $false
  $inPeersMultiline = $false
  $peersBuf = ""

  foreach ($line in $lines) {
    if ($inPeersMultiline) {
      $peersBuf = $peersBuf + " " + $line
      if ($line -match '\]') {
        $inPeersMultiline = $false
        $out.Add((Format-ManualPeersLine $peersBuf $NormalizedSeeds))
        $wrotePeers = $true
        $peersBuf = ""
      }
      continue
    }

    if ($line -match '^\s*\[([a-zA-Z0-9_.-]+)\]\s*(?:#.*)?$') {
      if ($section -eq "node" -and $hasInfUrl -and -not $wroteInf) {
        $out.Add("inference_url = " + (ConvertTo-TomlString $InfUrl)); $wroteInf = $true
      } elseif ($section -eq "gateway" -and $ApplyBind) {
        if (-not $wroteBind) { $out.Add("bind_addr = " + (ConvertTo-TomlString $BindAddr)); $wroteBind = $true }
        if (-not $wroteLan) { $out.Add("allow_plaintext_lan = " + $AllowLan); $wroteLan = $true }
      } elseif ($section -eq "discovery" -and $hasSeeds -and -not $wrotePeers) {
        $out.Add((Format-ManualPeersLine "" $NormalizedSeeds))
        $wrotePeers = $true
      } elseif ($section -eq "auth") {
        if ($hasGwKey -and -not $wroteGw) { $out.Add("gateway_api_key = " + (ConvertTo-TomlString $GwKey)); $wroteGw = $true }
        if ($hasAdmKey -and -not $wroteAdm) { $out.Add("admin_api_key = " + (ConvertTo-TomlString $AdmKey)); $wroteAdm = $true }
      }
      $section = $Matches[1]
      $out.Add($line)
      continue
    }

    if ($section -eq "node" -and $hasInfUrl) {
      if ($line -match '^\s*inference_url\s*=') {
        $out.Add("inference_url = " + (ConvertTo-TomlString $InfUrl))
        $wroteInf = $true
        continue
      }
    }

    if ($section -eq "node" -and $hasInfUrl -and -not $wroteInf) {
    $out.Add("inference_url = " + (ConvertTo-TomlString $InfUrl)); $wroteInf = $true
  } elseif ($section -eq "gateway" -and $ApplyBind) {
      if ($line -match '^\s*bind_addr\s*=') {
        $out.Add("bind_addr = " + (ConvertTo-TomlString $BindAddr))
        $wroteBind = $true
        continue
      }
      if ($line -match '^\s*allow_plaintext_lan\s*=') {
        $out.Add("allow_plaintext_lan = " + $AllowLan)
        $wroteLan = $true
        continue
      }
    }

    if ($section -eq "discovery" -and $hasSeeds) {
      if ($line -match '^\s*manual_peers\s*=') {
        if ($line -match '\]') {
          $out.Add((Format-ManualPeersLine $line $NormalizedSeeds))
          $wrotePeers = $true
        } else {
          $inPeersMultiline = $true
          $peersBuf = $line
        }
        continue
      }
    }

    if ($section -eq "auth") {
      if ($hasGwKey -and $line -match '^\s*gateway_api_key\s*=') {
        $out.Add("gateway_api_key = " + (ConvertTo-TomlString $GwKey))
        $wroteGw = $true
        continue
      }
      if ($hasAdmKey -and $line -match '^\s*admin_api_key\s*=') {
        $out.Add("admin_api_key = " + (ConvertTo-TomlString $AdmKey))
        $wroteAdm = $true
        continue
      }
    }

    $out.Add($line)
  }

  if ($section -eq "node" -and $hasInfUrl -and -not $wroteInf) {
    $out.Add("inference_url = " + (ConvertTo-TomlString $InfUrl)); $wroteInf = $true
  } elseif ($section -eq "gateway" -and $ApplyBind) {
    if (-not $wroteBind) { $out.Add("bind_addr = " + (ConvertTo-TomlString $BindAddr)); $wroteBind = $true }
    if (-not $wroteLan) { $out.Add("allow_plaintext_lan = " + $AllowLan); $wroteLan = $true }
  } elseif ($section -eq "discovery" -and $hasSeeds -and -not $wrotePeers) {
    $out.Add((Format-ManualPeersLine "" $NormalizedSeeds))
    $wrotePeers = $true
  } elseif ($section -eq "auth") {
    if ($hasGwKey -and -not $wroteGw) { $out.Add("gateway_api_key = " + (ConvertTo-TomlString $GwKey)); $wroteGw = $true }
    if ($hasAdmKey -and -not $wroteAdm) { $out.Add("admin_api_key = " + (ConvertTo-TomlString $AdmKey)); $wroteAdm = $true }
  }

  if ($hasInfUrl -and -not $wroteInf) {
    $out.Add("")
    $out.Add("[node]")
    $out.Add("inference_url = " + (ConvertTo-TomlString $InfUrl))
  }
  if ($ApplyBind -and (-not $wroteBind -or -not $wroteLan)) {
    $out.Add("")
    $out.Add("[gateway]")
    if (-not $wroteBind) { $out.Add("bind_addr = " + (ConvertTo-TomlString $BindAddr)) }
    if (-not $wroteLan) { $out.Add("allow_plaintext_lan = " + $AllowLan) }
  }
  if ($hasSeeds -and -not $wrotePeers) {
    $out.Add("")
    $out.Add("[discovery]")
    $out.Add((Format-ManualPeersLine "" $NormalizedSeeds))
  }
  if (($hasGwKey -and -not $wroteGw) -or ($hasAdmKey -and -not $wroteAdm)) {
    $out.Add("")
    $out.Add("[auth]")
    if ($hasGwKey -and -not $wroteGw) { $out.Add("gateway_api_key = " + (ConvertTo-TomlString $GwKey)) }
    if ($hasAdmKey -and -not $wroteAdm) { $out.Add("admin_api_key = " + (ConvertTo-TomlString $AdmKey)) }
  }

  [System.IO.File]::WriteAllLines($Path, $out.ToArray(), $utf8)
}

function Get-GatewayPort([string]$Path) {
  $port = 8080
  if (-not (Test-Path -LiteralPath $Path)) { return $port }
  $inGateway = $false
  foreach ($line in (Get-Content -LiteralPath $Path)) {
    if ($line -match '^\s*\[([a-zA-Z0-9_.-]+)\]') {
      $inGateway = ($Matches[1] -eq "gateway")
      continue
    }
    if ($inGateway -and $line -match '^\s*bind_addr\s*=\s*"[^"]*:(\d+)"') {
      $port = [int]$Matches[1]
      break
    }
  }
  return $port
}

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
$createdConfig = $false
if (-not (Test-Path -LiteralPath $ConfigPath)) {
  & "$InstallDir\lm-swarm.exe" --init-config $ConfigPath
  if ($LASTEXITCODE -ne 0) { throw "lm-swarm --init-config failed with exit $LASTEXITCODE" }
  $createdConfig = $true
}

$normalizedSeeds = New-Object System.Collections.Generic.List[string]
foreach ($seedArg in $Seed) {
  foreach ($part in ($seedArg -split ',')) {
    $norm = ConvertTo-NormalizedPeer $part
    if (-not [string]::IsNullOrEmpty($norm)) {
      $normalizedSeeds.Add($norm)
    }
  }
}

$applyBind = $false
$bindAddr = "0.0.0.0:8080"
$allowLan = "true"
if ($Loopback) {
  $applyBind = $true
  $bindAddr = "127.0.0.1:8080"
  $allowLan = "false"
} elseif ($createdConfig) {
  $applyBind = $true
}

Update-TomlConfig -Path $ConfigPath -ApplyBind $applyBind -BindAddr $bindAddr -AllowLan $allowLan -NormalizedSeeds $normalizedSeeds.ToArray() -GwKey $GatewayKey -AdmKey $AdminKey -InfUrl $InferenceUrl

# Configure Windows Defender Firewall (idempotent) when not in -Loopback mode
if (-not $Loopback) {
  $gatewayPort = Get-GatewayPort $ConfigPath
  $fwProfiles = Get-NetFirewallProfile -ErrorAction SilentlyContinue
  if ($fwProfiles) {
    foreach ($prof in $fwProfiles) {
      if ("$($prof.AllowInboundRules)" -ne "True") {
        Set-NetFirewallProfile -Name $prof.Name -AllowInboundRules True
      }
    }
  }

  $tsRuleName = "lm-swarm-gateway-tailscale"
  if (Get-NetFirewallRule -Name $tsRuleName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -Name $tsRuleName
  }
  New-NetFirewallRule `
    -Name $tsRuleName `
    -DisplayName "LM Swarm Gateway (Tailscale TCP $gatewayPort)" `
    -Direction Inbound `
    -Action Allow `
    -Protocol TCP `
    -LocalPort $gatewayPort `
    -RemoteAddress "100.64.0.0/10" `
    -Profile Any `
    -Enabled True | Out-Null

  $lanRuleName = "lm-swarm-gateway-lan"
  if (Get-NetFirewallRule -Name $lanRuleName -ErrorAction SilentlyContinue) {
    Remove-NetFirewallRule -Name $lanRuleName
  }
  New-NetFirewallRule `
    -Name $lanRuleName `
    -DisplayName "LM Swarm Gateway (LAN TCP $gatewayPort)" `
    -Direction Inbound `
    -Action Allow `
    -Protocol TCP `
    -LocalPort $gatewayPort `
    -RemoteAddress LocalSubnet `
    -Profile Private `
    -Enabled True | Out-Null
}

function Disable-PhysicalNicPowerSave {
  if (-not (Get-Command Get-NetAdapter -ErrorAction SilentlyContinue)) {
    Write-Warning "Get-NetAdapter is unavailable; skipped NIC power-save changes"
    return
  }
  $adapters = @(Get-NetAdapter -Physical -ErrorAction SilentlyContinue | Where-Object { $_.Status -eq "Up" })
  foreach ($adapter in $adapters) {
    if (-not (Get-Command Disable-NetAdapterPowerManagement -ErrorAction SilentlyContinue)) {
      Write-Warning "Disable-NetAdapterPowerManagement is unavailable"
      return
    }
    try {
      Disable-NetAdapterPowerManagement -Name $adapter.Name -ErrorAction Stop
      Write-Host "[lm-swarm-install] disabled power saving on $($adapter.Name)"
    } catch {
      Write-Warning "Could not disable power saving on $($adapter.Name): $($_.Exception.Message)"
    }
  }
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

# Delayed auto-start lets Tailscale and physical adapters come up first.
& sc.exe config $ServiceName start= delayed-auto
if ($LASTEXITCODE -ne 0) { throw "sc.exe config delayed-auto failed with exit $LASTEXITCODE" }
& sc.exe failure $ServiceName reset= 86400 actions= restart/3000/restart/3000/restart/3000
if ($LASTEXITCODE -ne 0) { throw "sc.exe failure config failed with exit $LASTEXITCODE" }

if ($DisableNicPowerSave) {
  Disable-PhysicalNicPowerSave
}

& $serviceExe start
if ($LASTEXITCODE -ne 0) { throw "WinSW start failed with exit $LASTEXITCODE" }

$displayHost = if ($Loopback) { "127.0.0.1" } else { "localhost" }
$displayPort = Get-GatewayPort $ConfigPath
Write-Host "Installed $ServiceName. Gateway: http://${displayHost}:${displayPort}/v1" -ForegroundColor Green
Write-Host "Config: $ConfigPath" -ForegroundColor Green
