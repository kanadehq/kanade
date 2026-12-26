#Requires -RunAsAdministrator
#Requires -Version 5.1

<#
.SYNOPSIS
  Install / update kanade-agent as a Windows service.

.DESCRIPTION
  Copies kanade-agent.exe into %ProgramFiles%\Kanade\ and agent.toml
  into %ProgramData%\Kanade\config\, ensures the runtime data / log
  dirs exist under %ProgramData%\Kanade\, and (re-)registers a
  Windows service that runs the agent against the installed config.
  Re-running upgrades the binary in place; existing agent.toml is
  preserved unless -ForceConfig is passed. The split follows the
  Windows convention used in the spec §2.11 layout (README "Production
  install layout"): Program Files is the read-only install root,
  ProgramData holds writable runtime state.

.PARAMETER SourceDir
  Directory holding kanade-agent.exe and agent.toml. Defaults to the
  directory this script lives in, so the common pattern is to drop
  exe + config + this script into one folder and run it.

.PARAMETER ServiceName
  Windows service name. Default: KanadeAgent.

.PARAMETER ForceConfig
  Overwrite the installed agent.toml with the one in -SourceDir. Off
  by default so config tweaks on the target machine survive upgrades.

.PARAMETER Recreate
  Drop the existing Windows service entirely (sc.exe delete + wait
  for SCM to acknowledge) before re-creating it. Useful for
  recovering from a half-installed service (e.g., one that was
  created without windows-service crate integration in v0.3.1 and
  now refuses to start). Implicitly stops the service first.

.PARAMETER NoStart
  Stage the install and register the service without starting it or checking
  the broker connection. This is not a verified running installation.

.PARAMETER NatsToken
  If set, write the NATS bearer token to
  HKLM\SOFTWARE\kanade\agent\NatsToken (REG_SZ) and harden the ACL
  on that key so only SYSTEM + Administrators can read it. The
  agent reads this at startup ahead of $env:KANADE_NATS_TOKEN.
  Required when the broker is started with `authorization { token: ... }`.

.PARAMETER NatsUser
  Optional per-role NATS user, written to HKLM\SOFTWARE\kanade\agent\NatsUser
  (REG_SZ) with the same hardened ACL as the token. Must be given together
  with -NatsPassword: a half pair is refused before anything is written,
  because the client treats a half pair as a configuration error too.

  This is the agent's own credential. There is deliberately no shared user,
  so it is never written under another role's key, and this script never
  provisions the backend's, a CLI's or the break-glass credential.

  The token is unaffected: a host given both keeps both, and the client
  chooses between them. Re-running without these leaves an existing pair
  untouched; passing new values replaces both halves together. Nothing here
  switches the broker from the shared token to users -- that is a separate
  broker-side change, and the user is inert until it happens.

.PARAMETER NatsPassword
  The password for -NatsUser, written to
  HKLM\SOFTWARE\kanade\agent\NatsPassword (REG_SZ, hardened ACL). Never
  echoed or logged by this script. Pass both -NatsUser and -NatsPassword, or
  neither.

.PARAMETER CommandKeys
  If set, write the command-signing keyring (#1165) to
  HKLM\SOFTWARE\kanade\agent\CommandKeys (REG_SZ) with the same
  hardened ACL. A JSON ARRAY of entries, each `{kid, public_key,
  label?, max_age_secs?}` -- include BOTH the backend key and the
  break-glass key; the value is replaced, not merged.

  Provisioned here rather than over NATS because the NATS route is
  circular: once agents reject unsigned commands, the command that
  would carry the keyring to a machine with an empty ring is itself
  rejected. Get the entries from `kanade-backend command-key-generate`
  (backend key) and `kanade command-key break-glass` (break-glass).

  These are PUBLIC keys, so the value is not a secret -- the ACL is
  there to stop tampering, not disclosure. Whoever can write this
  decides what the machine will execute.

.PARAMETER RequireSignedCommands
  If set, write RequireSignedCommands=1 to
  HKLM\SOFTWARE\kanade\agent\RequireSignedCommands (REG_SZ), the value
  `command_verify.rs::enforce_requested()` reads once at agent startup.
  Once set, the agent REFUSES any command it cannot verify against its
  CommandKeys ring instead of merely reporting it.

  Requires a non-empty keyring: pass -CommandKeys alongside this on a
  brand-new machine, or make sure CommandKeys is already provisioned
  on one being re-run, and every public_key must be Base64 for a 32-byte
  Ed25519 key. An enforcing agent with an empty ring REFUSES every command
  (it fails closed, see command_verify.rs), so this script refuses to
  install rather than write a value that would leave the host unable to run
  anything.

.EXAMPLE
  # Drop deploy-agent.ps1 + kanade-agent.exe + agent.toml in a folder,
  # then on the target:
  PS> .\deploy-agent.ps1

.EXAMPLE
  # Re-run after a binary update, forcing fresh config:
  PS> .\deploy-agent.ps1 -ForceConfig

.EXAMPLE
  # Provision a fleet-wide NATS token (production):
  PS> .\deploy-agent.ps1 -NatsToken '<your-fleet-token>'

.EXAMPLE
  # Kit a host with its per-role NATS user next to the token (the broker is
  # not switched to users by this; the client uses the user once it is):
  PS> .\deploy-agent.ps1 -NatsToken '<your-fleet-token>' -NatsUser '<agent-user>' -NatsPassword '<agent-password>'

.EXAMPLE
  # Kit a new machine with both the NATS token and the command-signing
  # keyring, so it starts out able to verify rather than needing someone
  # to remember a follow-up step:
  PS> .\deploy-agent.ps1 -NatsToken '<your-fleet-token>' -CommandKeys @'
  [{"kid":"backend-20260728","label":"backend","public_key":"..."},
   {"kid":"break-glass-20260730-1432","label":"break-glass","public_key":"...","max_age_secs":3600}]
  '@

.EXAMPLE
  # Kit a brand-new machine that should enforce signed commands from day
  # one, rather than leaving that as a manual post-install step:
  PS> .\deploy-agent.ps1 -NatsToken '<your-fleet-token>' -CommandKeys @'
  [{"kid":"backend-20260728","label":"backend","public_key":"..."}]
  '@ -RequireSignedCommands

.EXAMPLE
  # Recover from a stuck / broken service:
  PS> .\deploy-agent.ps1 -Recreate
#>

[CmdletBinding()]
param(
    [string]$SourceDir   = $PSScriptRoot,
    [string]$ServiceName = 'KanadeAgent',
    [switch]$ForceConfig,
    [switch]$Recreate,
    [switch]$NoStart,
    [switch]$RepairBroker,
    [string]$NatsToken   = '',
    [string]$NatsUser    = '',
    [string]$NatsPassword = '',
    [string]$CommandKeys = '',
    [switch]$RequireSignedCommands,
    [switch]$BrokerEditorUnavailable
)

$ErrorActionPreference = 'Stop'

if ($RepairBroker -and $NoStart) {
    throw 'Broker repair cannot be combined with -NoStart.'
}

# Write a secret value to HKLM\SOFTWARE\kanade\<subkey>\<value> and
# strip non-admin ACEs from the leaf key. Mirrors the helper in
# deploy-backend.ps1; here we only ever write NatsToken, but the
# generic shape keeps both scripts in sync. The path is what
# kanade-shared::secrets::read_hklm_value() reads at startup,
# preferred ahead of $env:KANADE_NATS_TOKEN.
#
# Implementation note: uses the pure .NET Microsoft.Win32.Registry
# API rather than the New-Item / Set-ItemProperty / Get-Acl / Set-Acl
# cmdlets. The cmdlet path auto-loads Microsoft.PowerShell.Management
# + Microsoft.PowerShell.Security on first use, and those module
# loads fail on some elevated / constrained-language pwsh sessions
# with a CouldNotAutoloadMatchingModule error. The .NET classes are
# always reachable from any PowerShell context.
function Set-KanadeRegistrySecrets {
    param(
        [Parameter(Mandatory)][string]$Subkey,
        # Value name -> value. Written through ONE open key so a pair lands
        # together; two separate calls could leave a half pair behind if the
        # second failed, and the client reads a half pair as an error.
        [Parameter(Mandatory)][System.Collections.IDictionary]$Values,
        # Overridable only so tests can aim at a scratch tree instead of the
        # real machine key.
        [string]$BasePath = 'SOFTWARE\kanade',
        [Microsoft.Win32.RegistryKey]$Root = [Microsoft.Win32.Registry]::LocalMachine
    )

    $subkeyPath = "$BasePath\$Subkey"
    $key = $Root.OpenSubKey($subkeyPath, $true)
    if (-not $key) {
        $key = $Root.CreateSubKey($subkeyPath)
    }
    # What each value held before, so a failure part-way can put it back. A
    # registry key has no multi-value transaction, and a pair with one new half
    # and one old (or one half missing) is a configuration error for the client.
    $previous = @{}
    foreach ($name in $Values.Keys) {
        $kind = $null
        $old = $key.GetValue($name, $null)
        if ($null -ne $old) { $kind = $key.GetValueKind($name) }
        $previous[$name] = @{ Value = $old; Kind = $kind }
    }
    try {
        foreach ($name in $Values.Keys) {
            $key.SetValue($name, [string]$Values[$name], [Microsoft.Win32.RegistryValueKind]::String)
        }

        $sec = $key.GetAccessControl()
        $sec.SetAccessRuleProtection($true, $false)
        @($sec.Access) | ForEach-Object { [void]$sec.RemoveAccessRule($_) }
        # SIDs (locale-agnostic): SYSTEM = S-1-5-18, Administrators = S-1-5-32-544
        foreach ($sid in 'S-1-5-18', 'S-1-5-32-544') {
            $sidObj = [System.Security.Principal.SecurityIdentifier]::new($sid)
            $rule = [System.Security.AccessControl.RegistryAccessRule]::new(
                $sidObj, 'FullControl', 'ContainerInherit', 'None', 'Allow')
            $sec.AddAccessRule($rule)
        }
        $key.SetAccessControl($sec)
    } catch {
        $failure = $_
        foreach ($name in $previous.Keys) {
            try {
                if ($null -eq $previous[$name].Value) { $key.DeleteValue($name, $false) }
                else { $key.SetValue($name, $previous[$name].Value, $previous[$name].Kind) }
            } catch { }
        }
        throw $failure
    } finally {
        $key.Close()
    }

    # Names only, never values.
    foreach ($name in $Values.Keys) {
        Write-Host "Wrote $name to HKLM:\$subkeyPath (SYSTEM + Administrators only)."
    }
}

function Set-KanadeRegistrySecret {
    param(
        [Parameter(Mandatory)][string]$Subkey,
        [Parameter(Mandatory)][string]$ValueName,
        [Parameter(Mandatory)][string]$Value
    )
    Set-KanadeRegistrySecrets -Subkey $Subkey -Values @{ $ValueName = $Value }
}

# Run the installed binary with the normal agent-role registry lookup, but no
# caller environment fallback for credentials missing from that registry key.
# Redirect both streams: even an older binary or a process-launch exception
# must not put raw diagnostic/configuration content in installer reports.
function Invoke-KanadeConnectionCheck {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [Parameter(Mandatory)][string]$ConfigPath
    )
    $process = $null
    try {
        $start = [System.Diagnostics.ProcessStartInfo]::new()
        $start.FileName = $ExePath
        $start.Arguments = "--check-connection --config `"$ConfigPath`""
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $start.RedirectStandardOutput = $true
        $start.RedirectStandardError = $true
        foreach ($name in 'KANADE_NATS_TOKEN', 'KANADE_NATS_USER', 'KANADE_NATS_PASSWORD') {
            $start.EnvironmentVariables.Remove($name)
        }
        $process = [System.Diagnostics.Process]::new()
        $process.StartInfo = $start
        if (-not $process.Start()) { return @{code=3; diagnostic='check_launch_failed'} }
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $process.WaitForExit()
        $null = $stdout.GetAwaiter().GetResult()
        $output = $stderr.GetAwaiter().GetResult()
        $diagnostic = $null
        if ($process.ExitCode -ne 0) {
            $match = [regex]::Match($output, '(?m)^install-diagnostic: (invalid_agent_config|invalid_broker_address|credential_configuration|broker_auth_rejected|broker_loopback|broker_timeout|broker_dns|broker_connection_refused|broker_tls|broker_transport|broker_protocol)\r?$')
            $diagnostic = if ($match.Success) { $match.Groups[1].Value } else { 'check_no_diagnostic' }
        }
        return @{code=$process.ExitCode; diagnostic=$diagnostic}
    } catch {
        return @{code=3; diagnostic='check_launch_failed'}
    } finally {
        if ($process) { $process.Dispose() }
    }
}

function Invoke-KanadeAgentStartAndCheck {
    param([string]$Name, [string]$ExePath, [string]$ConfigPath)

    Write-Host "Starting $Name"
    Start-Service -Name $Name
    (Get-Service -Name $Name).WaitForStatus('Running', '00:00:30')
    Write-Host "Checking the installed agent's broker connection"
    try { Add-Content -LiteralPath (Join-Path $PSScriptRoot 'install-stage') -Value 'connection_check' -ErrorAction Stop } catch { }
    $check = Invoke-KanadeConnectionCheck -ExePath $ExePath -ConfigPath $ConfigPath
    if ($check.code -ne 0) {
        $checkKind = switch ($check.code) {
            3 { 'configuration_error' }
            4 { 'authentication_failed' }
            default { 'connection_failed' }
        }
        try { Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install-diagnostic') -Value $check.diagnostic -Encoding ascii -ErrorAction Stop } catch { }
        try { Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install-error-kind') -Value $checkKind -Encoding ascii -ErrorAction Stop } catch { }
        try { Add-Content -LiteralPath (Join-Path $PSScriptRoot 'install.log') -Value ("install failed: " + $checkKind) -ErrorAction Stop } catch { }
        Write-Host "Agent connection check failed: $checkKind."
        return $check.code
    }
    Write-Host 'Authenticated broker connection succeeded (not backend registration).'
    return 0
}

function Assert-KanadeBrokerRepairService {
    param($Service, [string]$ExePath, [string]$ConfigPath)

    $canonical = "`"$ExePath`" --config `"$ConfigPath`""
    if ($Service.StartName -ne 'LocalSystem' -or $Service.ServiceType -ne 'Own Process' -or
        $Service.PathName -cne $canonical) {
        throw 'Broker repair requires the canonical KanadeAgent service registration.'
    }
}

function Assert-KanadeBrokerRepairPath {
    param([string]$Path)

    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSIsContainer) { throw 'Canonical agent file is missing.' }
    if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        throw 'The canonical agent file must not redirect to a different file.'
    }
    for ($parent = $item.Directory; $parent; $parent = $parent.Parent) {
        if ($parent.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            throw 'The canonical agent path must not redirect to a different location.'
        }
    }
}

function Get-KanadeRepairRegistryString {
    param([Microsoft.Win32.RegistryKey]$Key, [string]$Name)

    if (-not $Key) { return }
    $value = $Key.GetValue($Name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    if ($null -ne $value -and $Key.GetValueKind($Name) -ne 'String') {
        throw 'Unexpected agent registry value type.'
    }
    $value
}

function Get-KanadeBrokerFallbackNames {
    param([hashtable]$Installed, [hashtable]$Expected)

    if (-not ($Expected.NatsToken -or ($Expected.NatsUser -and $Expected.NatsPassword))) {
        throw 'Broker repair requires explicitly provisioned NATS credentials.'
    }
    foreach ($name in 'NatsToken', 'NatsUser', 'NatsPassword') {
        if (-not [string]::Equals([string]$Installed[$name], [string]$Expected[$name], [StringComparison]::Ordinal)) {
            throw 'The installed NATS credentials do not match this installer.'
        }
        if (-not $Expected[$name]) { 'KANADE_NATS_' + $name.Substring(4).ToUpperInvariant() }
    }
}

function Assert-KanadeBrokerServiceEnvironment {
    param([string[]]$Environment, [string[]]$Fallbacks)

    foreach ($entry in $Environment) {
        if (($entry -split '=', 2)[0] -in $Fallbacks) {
            throw 'Service environment supplies an unprovisioned NATS credential.'
        }
    }
}

function Assert-KanadeBrokerRepairProvisioning {
    param([hashtable]$Expected, [string]$RequestedKeys, [bool]$RequireSigned)

    $root = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
        [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
    $agent = $null
    $service = $null
    try {
        $agent = $root.OpenSubKey('SOFTWARE\kanade\agent')
        $installed = @{}
        foreach ($name in $Expected.Keys) {
            $installed[$name] = Get-KanadeRepairRegistryString -Key $agent -Name $name
        }
        $fallbacks = @(Get-KanadeBrokerFallbackNames -Installed $installed -Expected $Expected)
        if ($fallbacks.Count) {
            $service = $root.OpenSubKey('SYSTEM\CurrentControlSet\Services\KanadeAgent')
            if (-not $service) { throw 'Service registration is unavailable.' }
            $environment = $service.GetValue('Environment', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            if ($null -ne $environment -and $service.GetValueKind('Environment') -ne 'MultiString') {
                throw 'Unexpected service environment type.'
            }
            Assert-KanadeBrokerServiceEnvironment -Environment $environment -Fallbacks $fallbacks
            foreach ($name in $fallbacks) {
                foreach ($path in @(
                    'HKEY_LOCAL_MACHINE\SYSTEM\CurrentControlSet\Control\Session Manager\Environment',
                    'HKEY_USERS\S-1-5-18\Environment', 'HKEY_USERS\S-1-5-18\Volatile Environment',
                    'HKEY_USERS\.DEFAULT\Environment', 'HKEY_USERS\.DEFAULT\Volatile Environment'
                )) {
                    if ($null -ne [Microsoft.Win32.Registry]::GetValue($path, $name, $null)) {
                        throw 'System environment supplies an unprovisioned NATS credential.'
                    }
                }
            }
        }

        if ($RequestedKeys -or $RequireSigned) {
            $ring = Get-KanadeRepairRegistryString -Key $agent -Name 'CommandKeys'
            if ($RequestedKeys -and $ring -cne $RequestedKeys.Trim()) {
                throw 'The installed command-signing keyring does not match this installer.'
            }
            Assert-KanadeCommandKeyring -Json $ring
        }
        if ($RequireSigned) {
            $enforce = Get-KanadeRepairRegistryString -Key $agent -Name 'RequireSignedCommands'
            if (-not $enforce -or $enforce.Trim() -notin @('1', 'true', 'yes')) {
                throw 'The installed agent does not require signed commands.'
            }
        }
    } finally {
        if ($service) { $service.Dispose() }
        if ($agent) { $agent.Dispose() }
        $root.Dispose()
    }
}

# Use the bundled editor even when the installed binary predates broker repair.
# Its output is private: diagnostics from this operation are fixed installer codes.
function Invoke-KanadeBrokerEditor {
    param([string]$ExePath, [string]$ConfigPath, [string]$SourceConfigPath)

    try {
        & $ExePath --config $ConfigPath --install-broker-from $SourceConfigPath *> $null
        return ($LASTEXITCODE -eq 0)
    } catch {
        return $false
    }
}

function Test-KanadeConnectionCheckSupport {
    param([string]$ExePath)

    # Inspect help without contacting the broker or using the service credentials.
    try {
        $agentHelp = & $ExePath --help 2>$null
        return ($LASTEXITCODE -eq 0 -and [bool]($agentHelp -cmatch '^\s+--check-connection(\s|$)'))
    } catch {
        return $false
    }
}

function Invoke-KanadeBrokerRepair {
    param($Service, [string]$ExePath, [string]$ConfigPath, [string]$EditorPath,
          [string]$SourceConfigPath, [hashtable]$Expected, [string]$RequestedKeys, [bool]$RequireSigned,
          [switch]$EditorUnavailable)

    if ($EditorUnavailable) {
        Write-Host 'This bundle has no broker editor. Publish a newer agent and generate a new installer. Nothing was changed.'
        return 3
    }

    if ($Service.StartMode -eq 'Disabled') {
        Write-Host 'The installed KanadeAgent service is disabled. Enable it before retrying broker repair. Nothing was changed.'
        return 3
    }

    try {
        Assert-KanadeBrokerRepairService -Service $Service -ExePath $ExePath -ConfigPath $ConfigPath
        Assert-KanadeBrokerRepairPath -Path $ExePath
        Assert-KanadeBrokerRepairPath -Path $ConfigPath
        Assert-KanadeBrokerRepairProvisioning -Expected $Expected -RequestedKeys $RequestedKeys -RequireSigned $RequireSigned
    } catch {
        Write-Host 'Broker repair requires the existing canonical service, config and matching provisioned credentials and signing settings. Nothing was changed.'
        return 3
    }

    if (-not (Test-KanadeConnectionCheckSupport -ExePath $ExePath)) {
        Write-Host 'The installed agent cannot run the connection check. Upgrade it using your normal deployment procedure before retrying. Nothing was changed.'
        return 3
    }

    if (-not (Invoke-KanadeBrokerEditor -ExePath $EditorPath -ConfigPath $ConfigPath -SourceConfigPath $SourceConfigPath)) {
        Write-Host 'Broker repair refused or could not edit the installed agent config.'
        return 3
    }

    # A retry must restart even when the URL already matches: the previous
    # installer may have exited after the edit but before the service start.
    try { Add-Content -LiteralPath (Join-Path $PSScriptRoot 'install-stage') -Value 'service_start' -ErrorAction Stop } catch { }
    $svc = Get-Service -Name 'KanadeAgent'
    if ($svc.Status -ne 'Stopped') {
        Stop-Service -InputObject $svc
        $svc.WaitForStatus('Stopped', '00:00:30')
    }
    Invoke-KanadeAgentStartAndCheck -Name 'KanadeAgent' -ExePath $ExePath -ConfigPath $ConfigPath
}

# Both halves of the per-role NATS user or neither. Called before anything on
# the machine is touched, so a half pair fails the run with the old install
# still in place. The message names the parameters, never the values.
function Assert-KanadeNatsUserPair {
    param([string]$User, [string]$Password)
    $hasUser = -not [string]::IsNullOrEmpty($User)
    $hasPass = -not [string]::IsNullOrEmpty($Password)
    if ($hasUser -ne $hasPass) {
        throw '-NatsUser and -NatsPassword must be given together (or neither). A half pair is a configuration error for the client, so nothing was changed.'
    }
}

# Every CommandKeys entry's public_key must be standard Base64 for exactly 32
# bytes -- what the agent's `parse_keyring` decodes. A mistyped key otherwise
# installs fine and leaves the agent with a ring it cannot parse, so refuse
# here, before anything on the machine is touched. Names the kid, never echoes
# the key material beyond the length.
function Assert-KanadeCommandKeys {
    param([object[]]$Entries)
    foreach ($e in $Entries) {
        $bytes = $null
        $raw = [string]$e.public_key
        try {
            $bytes = [Convert]::FromBase64String($raw)
        } catch {
            throw "CommandKeys entry '$($e.kid)' has a public_key that is not valid Base64. Nothing was changed."
        }
        # The value is stored verbatim and the agent's strict standard-Base64
        # decoder reads it as-is. .NET also accepts surrounding or interior
        # whitespace and non-canonical trailing bits, which the agent rejects,
        # so require the string to be exactly the canonical encoding of what it
        # decodes to.
        if ([Convert]::ToBase64String($bytes) -cne $raw) {
            throw "CommandKeys entry '$($e.kid)' has a public_key that is not canonical standard Base64 (no whitespace, correct padding). Nothing was changed."
        }
        if ($bytes.Length -ne 32) {
            throw "CommandKeys entry '$($e.kid)' has a public_key that decodes to $($bytes.Length) bytes; an Ed25519 public key is exactly 32. Nothing was changed."
        }
    }
}

function Assert-KanadeCommandKeyring {
    param([string]$Json)

    $trimmed = $Json.Trim()
    if (-not $trimmed.StartsWith('[')) {
        throw 'CommandKeys must be a JSON ARRAY of entries, even for a single key.'
    }
    try {
        # Assign before wrapping to enumerate arrays correctly in PowerShell 5.1.
        $parsed = ConvertFrom-Json -InputObject $trimmed
    } catch {
        throw 'CommandKeys is not valid JSON.'
    }
    $entries = @($parsed)
    if (-not $entries.Count) {
        throw 'CommandKeys is an empty array — that provisions no keys at all. Omit the parameter if that is what you meant.'
    }
    foreach ($e in $entries) {
        if ($e.kid -isnot [string] -or $e.public_key -isnot [string]) {
            throw "Every CommandKeys entry needs STRING 'kid' and 'public_key' (quote them)."
        }
        if ([string]::IsNullOrWhiteSpace($e.kid) -or [string]::IsNullOrWhiteSpace($e.public_key)) {
            throw "Every CommandKeys entry needs a non-empty 'kid' and 'public_key'."
        }
        if ($null -ne $e.label -and $e.label -isnot [string]) {
            throw "CommandKeys entry '$($e.kid)' has a non-string 'label'."
        }
        if ($null -ne $e.max_age_secs -and $e.max_age_secs -isnot [int] -and $e.max_age_secs -isnot [long]) {
            throw "CommandKeys entry '$($e.kid)' has a non-numeric 'max_age_secs' (do not quote it)."
        }
        if ($null -ne $e.max_age_secs -and $e.max_age_secs -le 0) {
            throw "CommandKeys entry '$($e.kid)' needs a positive 'max_age_secs'."
        }
        if ($e.PSObject.Properties['audit_every_use'] -and $e.audit_every_use -isnot [bool]) {
            throw "CommandKeys entry '$($e.kid)' has a non-boolean 'audit_every_use'."
        }
    }
    Assert-KanadeCommandKeys -Entries $entries

    $dupes = @($entries | Group-Object -Property kid | Where-Object { $_.Count -gt 1 })
    if ($dupes.Count) {
        throw "CommandKeys lists these ids more than once: $($dupes.Name -join ', '). Two different keys must never share an id."
    }
}

Assert-KanadeNatsUserPair -User $NatsUser -Password $NatsPassword

# Key material is checked this early too, so a mistyped public_key fails the run
# with the old install still in place. The fuller shape checks further down stay
# where they are; this only looks at entries that parse far enough to have a
# string public_key.
if ($CommandKeys -and $CommandKeys.Trim().StartsWith('[')) {
    $earlyParsed = $null
    try { $earlyParsed = ConvertFrom-Json -InputObject $CommandKeys.Trim() } catch { }
    $earlyEntries = @($earlyParsed) | Where-Object { $_ -and ($_.public_key -is [string]) }
    if ($earlyEntries) { Assert-KanadeCommandKeys -Entries @($earlyEntries) }
}

$binDir    = Join-Path $env:ProgramFiles 'Kanade'
$dataRoot  = Join-Path $env:ProgramData  'Kanade'
$configDir = Join-Path $dataRoot 'config'
$dataDir   = Join-Path $dataRoot 'data'
$logsDir   = Join-Path $dataRoot 'logs'

$exeName    = 'kanade-agent.exe'
$configName = 'agent.toml'
$exeSrc     = Join-Path $SourceDir $exeName
$configSrc  = Join-Path $SourceDir $configName
$exeDst     = Join-Path $binDir    $exeName
$configDst  = Join-Path $configDir $configName

if (-not (Test-Path $exeSrc)) {
    throw [System.IO.FileNotFoundException]::new("Required agent binary is missing")
}
if (-not (Test-Path $configSrc)) {
    throw [System.IO.FileNotFoundException]::new("Required agent config is missing")
}

$installerMutex = $null
$ownsInstallerMutex = $false
try {
if ($RepairBroker) {
    $installerMutex = [System.Threading.Mutex]::new($false, 'Global\KanadeAgentInstaller')
    try {
        $ownsInstallerMutex = $installerMutex.WaitOne([TimeSpan]::FromSeconds(30))
    } catch [System.Threading.AbandonedMutexException] {
        $ownsInstallerMutex = $true
    }
    if (-not $ownsInstallerMutex) { throw 'Another Kanade agent installer is running.' }

    if (-not $NoStart) {
        if ($ServiceName -ne 'KanadeAgent' -or $ForceConfig -or $Recreate) {
            throw 'Broker repair requires the default service and cannot be combined with -ForceConfig or -Recreate.'
        }
        # Query SCM through Win32_Service, including for a stopped service.
        # Query errors must not be treated as permission to reinstall.
        $managed = Get-CimInstance -ClassName Win32_Service -Filter "Name = 'KanadeAgent'" -ErrorAction Stop
        if ($managed) {
            # The archive's child may inherit caller environment overrides;
            # use system locations, not the caller's ProgramFiles/ProgramData.
            $native = [Microsoft.Win32.RegistryKey]::OpenBaseKey(
                [Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
            try {
                $windows = $native.OpenSubKey('SOFTWARE\Microsoft\Windows\CurrentVersion')
                try { $programFiles = $windows.GetValue('ProgramFilesDir') }
                finally { $windows.Dispose() }
            } finally { $native.Dispose() }
            $programData = [Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData)
            $repairExe = Join-Path $programFiles "Kanade\$exeName"
            $repairConfig = Join-Path $programData "Kanade\config\$configName"
            $code = Invoke-KanadeBrokerRepair -Service $managed -ExePath $repairExe -ConfigPath $repairConfig `
                -EditorPath $exeSrc -SourceConfigPath $configSrc `
                -Expected @{ NatsToken = $NatsToken; NatsUser = $NatsUser; NatsPassword = $NatsPassword } `
                -RequestedKeys $CommandKeys -RequireSigned ([bool]$RequireSignedCommands) -EditorUnavailable:$BrokerEditorUnavailable
            if ($code -eq 3) {
                try { Set-Content -LiteralPath (Join-Path $PSScriptRoot 'install-error-kind') -Value 'configuration_error' -Encoding ascii -ErrorAction Stop } catch { }
            }
            exit $code
        }
    }
}

# Stop the existing service first so the on-disk exe isn't locked.
$svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($svc -and $svc.Status -ne 'Stopped') {
    Write-Host "Stopping $ServiceName..."
    Stop-Service -Name $ServiceName -Force
    $svc.WaitForStatus('Stopped', '00:00:30')
}

# -Recreate: drop the existing service entirely so the New-Service
# path below runs even when a previous (broken) registration is
# already there. Useful for recovering from a stuck "service exists
# but won't start" state — Stop-Service + sc.exe delete + wait for
# SCM to actually remove the entry before continuing.
if ($Recreate -and $svc) {
    Write-Host "Removing existing $ServiceName (-Recreate)"
    & sc.exe delete $ServiceName | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "sc.exe delete failed (exit $LASTEXITCODE)" }
    $deadline = (Get-Date).AddSeconds(30)
    while ((Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        throw "Timed out waiting for $ServiceName to be removed from SCM"
    }
    $svc = $null
}

foreach ($d in @($binDir, $configDir, $dataDir, $logsDir)) {
    if (-not (Test-Path $d)) {
        New-Item -ItemType Directory -Path $d -Force | Out-Null
    }
}

Write-Host "Installing $exeName -> $exeDst"
try { Add-Content -LiteralPath (Join-Path $PSScriptRoot 'install-stage') -Value 'placement' -ErrorAction Stop } catch { }
Copy-Item -Path $exeSrc -Destination $exeDst -Force

if ($ForceConfig -or -not (Test-Path $configDst)) {
    $verb = if (Test-Path $configDst) { 'Overwriting' } else { 'Seeding' }
    Write-Host "$verb $configName -> $configDst"
    Copy-Item -Path $configSrc -Destination $configDst -Force
} else {
    Write-Host "Keeping existing $configDst (pass -ForceConfig to overwrite)."
}

if ($NatsToken) {
    Set-KanadeRegistrySecret -Subkey 'agent' -ValueName 'NatsToken' -Value $NatsToken
}
# The agent's own user, under the agent key only. Absent parameters write
# nothing, so a re-run without them never deletes a pair already there.
if ($NatsUser) {
    Set-KanadeRegistrySecrets -Subkey 'agent' -Values @{ NatsUser = $NatsUser; NatsPassword = $NatsPassword }
}

# #1165: the command-signing keyring, provisioned here for the same reason
# the NATS token is. Bootstrapping it over NATS instead is circular -- once
# agents reject unsigned commands, the command that would carry the keyring
# to a machine with an empty ring is itself rejected. A machine that cannot
# be handed a NATS token cannot join the fleet at all, so this channel is
# already the fleet's trust bootstrap; the keyring belongs beside it.
#
# Rotation does NOT come through here: the `provision-command-keys` job
# updates a ring that already exists. This is the entry that makes a newly
# kitted machine start out trusted rather than needing someone to remember.
if ($CommandKeys) {
    Assert-KanadeCommandKeyring -Json $CommandKeys
    Set-KanadeRegistrySecret -Subkey 'agent' -ValueName 'CommandKeys' -Value $CommandKeys.Trim()

    # Read back rather than echoing the input: the point is what this machine
    # actually holds, and a report that repeats its argument proves nothing.
    # Closed in a finally, matching Set-KanadeRegistrySecret above. Leaking it
    # is harmless while this is the last thing the script does with the key,
    # but the shape gets copied.
    $rk = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SOFTWARE\kanade\agent')
    try {
        $written = $rk.GetValue('CommandKeys')
    } finally {
        $rk.Close()
    }
    # Same 5.1 trap as above — assign, then enumerate.
    $readBack = ConvertFrom-Json -InputObject $written
    $kids = @($readBack) | ForEach-Object { $_.kid }
    Write-Host "CommandKeys provisioned. kids: $($kids -join ', ')"
}

# #1155/#1165 day-1 enforcement: RequireSignedCommands=1 tells the agent to
# REFUSE unverified commands instead of just reporting them. This is the
# value `command_verify.rs::enforce_requested()` reads once at startup.
#
# With an empty ring the agent refuses EVERY command (it fails closed), so
# writing the value without a usable ring would leave the machine unable to
# run anything until someone re-provisions it locally. So this checks for a
# ring rather than trusting the operator remembered one: either -CommandKeys was passed alongside
# this run, or one is already sitting in the registry from an earlier run.
if ($RequireSignedCommands) {
    # -CommandKeys, if passed, was already validated non-empty above (the
    # empty-array throw earlier in this script) -- so a $CommandKeys value
    # reaching here always means at least one entry. The registry fallback
    # below cannot make the same assumption: a value that merely EXISTS is
    # not the same as one that holds a key. `[]`, whitespace, or corrupt
    # JSON left over from some other tooling would pass a whitespace check
    # while still leaving the agent with an empty ring -- exactly the
    # silently-inert state this guard exists to catch.
    $hasRing = [bool]$CommandKeys
    if (-not $hasRing) {
        $existingKeysKey = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SOFTWARE\kanade\agent')
        if ($existingKeysKey) {
            try {
                $existing = $existingKeysKey.GetValue('CommandKeys')
            } finally {
                $existingKeysKey.Close()
            }
            if (-not [string]::IsNullOrWhiteSpace($existing)) {
                try {
                    $existingParsed = ConvertFrom-Json -InputObject $existing
                } catch {
                    throw "-RequireSignedCommands was passed, and this machine has a CommandKeys registry value, but it is not valid JSON: $($_.Exception.Message). Fix or re-provision it with -CommandKeys before enabling enforcement."
                }
                # Count is not enough: `[null]` or `[{}]` parse as one
                # element but hold no usable key, so the agent's own
                # `parse_keyring` (String kid + public_key required) rejects
                # them and starts with an empty ring anyway -- same
                # silently-inert outcome the whole guard exists to prevent.
                # Only count entries that actually look like a KeyEntry, the
                # same shape check the -CommandKeys write path above applies.
                $validEntries = @($existingParsed) | Where-Object {
                    $_ -and
                    ($_.kid -is [string]) -and (-not [string]::IsNullOrWhiteSpace($_.kid)) -and
                    ($_.public_key -is [string]) -and (-not [string]::IsNullOrWhiteSpace($_.public_key))
                }
                $hasRing = @($validEntries).Count -gt 0
                # A key that is present but not a real 32-byte Ed25519 key leaves
                # the agent with an empty ring, which with enforcement on
                # refuses every command. Refuse before writing the flag.
                if ($hasRing) { Assert-KanadeCommandKeys -Entries @($validEntries) }
            }
        }
    }
    if (-not $hasRing) {
        throw "-RequireSignedCommands was passed but this machine has no CommandKeys (neither -CommandKeys nor a non-empty existing registry value). Enforcing with an empty ring makes the agent refuse every command, so this refuses rather than writing that value. Pass -CommandKeys too."
    }
    Set-KanadeRegistrySecret -Subkey 'agent' -ValueName 'RequireSignedCommands' -Value '1'
    Write-Host 'RequireSignedCommands provisioned. This agent will refuse unverified commands.'
}

# Service binPath = quoted exe + --config flag pointing at the
# installed toml. New-Service handles the embedded-quote +
# space-in-path mess that `sc.exe create` chokes on (exit 1639
# = ERROR_INVALID_COMMAND_LINE) when called through PowerShell
# without the --% stop-parsing token.
$binPath = "`"$exeDst`" --config `"$configDst`""
if (-not $svc) {
    Write-Host "Creating service $ServiceName"
    $null = New-Service `
        -Name           $ServiceName `
        -BinaryPathName $binPath `
        -StartupType    Automatic `
        -DisplayName    'Kanade Agent' `
        -Description    'Kanade endpoint management agent (kanadehq/kanade).'
} else {
    Write-Host "Updating $ServiceName configuration"
    # Existing service: binPath rarely needs changing (the exe path
    # is stable across upgrades since we always write to
    # %ProgramFiles%\Kanade\kanade-agent.exe), so only reconfirm
    # the start type. Operator with a custom binPath can adjust
    # manually via `sc.exe config`.
    Set-Service -Name $ServiceName -StartupType Automatic
}

# Failure recovery — restart on any non-clean-stop exit.
#
# This is what makes the agent's self-update path work: when
# self_update.rs swaps the binary into place it calls
# std::process::exit(64), and SCM has to interpret that exit as a
# recoverable failure for the configured restart action to fire.
#
#   actions= restart/5000/restart/15000/restart/60000
#     1st failure: wait 5s then restart
#     2nd failure: 15s
#     3rd failure: 60s
#   reset= 86400
#     Reset the failure counter after 24h of clean uptime.
#   failureflag <svc> 1   (= bFailureActionsOnNonCrashFailures)
#     Trigger the actions on ANY non-stop exit, not just crashes.
#     Without this, exit(64) is silently treated as a normal exit
#     and the service stays stopped after self-update.
Write-Host "Configuring failure recovery on $ServiceName"
& sc.exe failure $ServiceName reset= 86400 actions= restart/5000/restart/15000/restart/60000 | Out-Null
if ($LASTEXITCODE -ne 0) { throw "sc.exe failure failed (exit $LASTEXITCODE)" }
& sc.exe failureflag $ServiceName 1 | Out-Null
if ($LASTEXITCODE -ne 0) { throw "sc.exe failureflag failed (exit $LASTEXITCODE)" }

if (-not $NoStart) {
    try { Add-Content -LiteralPath (Join-Path $PSScriptRoot 'install-stage') -Value 'service_start' -ErrorAction Stop } catch { }
    $checkCode = Invoke-KanadeAgentStartAndCheck -Name $ServiceName -ExePath $exeDst -ConfigPath $configDst
    if ($checkCode) { exit $checkCode }
} else {
    Write-Host 'Staging only (-NoStart): service start and connection check skipped.'
}

Write-Host ''
Write-Host "Installed bin: $exeDst"
Write-Host "Runtime root:  $dataRoot"
& $exeDst --version
} finally {
    if ($ownsInstallerMutex) { $installerMutex.ReleaseMutex() }
    if ($installerMutex) { $installerMutex.Dispose() }
}
