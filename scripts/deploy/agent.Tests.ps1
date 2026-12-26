# Exercises the CommandKeys public_key validation in agent.ps1 and the copy of
# it the backend ships. A mistyped key used to install fine and leave the agent
# with a ring it could not parse.
#
# The script itself needs admin and a service, so this pulls the function out
# with the PowerShell parser and runs it directly. Runs anywhere.
#
# Run with either shell: powershell -File ... / pwsh -File ...

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$agentPs1 = Join-Path $PSScriptRoot 'agent.ps1'
$assetPs1 = Join-Path (Join-Path (Join-Path (Join-Path $repo 'crates') 'kanade-backend') 'assets') 'deploy-agent.ps1'

$fail = 0
function Check($name, $ok, $detail = '') {
    if ($ok) { Write-Host "  PASS  $name" }
    else { Write-Host "  FAIL  $name $detail"; $script:fail++ }
}

function Import-ScriptFunctions($Path, [string[]]$Names) {
    $tokens = $null; $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile($Path, [ref]$tokens, [ref]$errors)
    foreach ($n in $Names) {
        $fn = $ast.FindAll({ param($a) $a -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $a.Name -eq $n }, $true) | Select-Object -First 1
        if (-not $fn) { throw "$n not found in $Path" }
        Invoke-Expression ($fn.Extent.Text -replace '^function\s+', 'function global:')
    }
}

Check 'the shipped deploy-agent.ps1 equals scripts/deploy/agent.ps1' `
    ([System.IO.File]::ReadAllText($assetPs1) -eq [System.IO.File]::ReadAllText($agentPs1))

function B64($n) { [Convert]::ToBase64String([byte[]](1..$n | ForEach-Object { $_ % 256 })) }
$good = B64 32

foreach ($p in @($agentPs1, $assetPs1)) {
    $leaf = Split-Path -Leaf $p
    Import-ScriptFunctions $p @('Assert-KanadeCommandKeys')

    $cases = @(
        @{ n = 'valid 32-byte key'; k = $good; ok = $true },
        @{ n = 'key with surrounding whitespace'; k = "  $good`n"; ok = $false },
        @{ n = 'key with interior whitespace'; k = ($good.Substring(0, 8) + ' ' + $good.Substring(8)); ok = $false },
        @{ n = 'key with missing padding'; k = $good.TrimEnd('='); ok = $false },
        @{ n = 'key with non-canonical trailing bits'; k = ($good.Substring(0, 42) + 'B='); ok = $false },
        @{ n = 'not Base64'; k = 'this is not base64!!'; ok = $false },
        @{ n = 'truncated Base64'; k = $good.Substring(0, $good.Length - 1); ok = $false },
        @{ n = '31 bytes'; k = (B64 31); ok = $false },
        @{ n = '33 bytes'; k = (B64 33); ok = $false },
        @{ n = '64 bytes'; k = (B64 64); ok = $false }
    )
    foreach ($c in $cases) {
        $threw = $false; $msg = ''
        try { Assert-KanadeCommandKeys -Entries @([pscustomobject]@{ kid = 'k1'; public_key = $c.k }) } catch { $threw = $true; $msg = $_.Exception.Message }
        Check "$leaf $($c.n)" ($threw -eq (-not $c.ok)) $msg
        if ($threw) { Check "$leaf $($c.n): error names the kid" $msg.Contains("'k1'") }
    }

    $threw = $false; $msg = ''
    try {
        Assert-KanadeCommandKeys -Entries @(
            [pscustomobject]@{ kid = 'good'; public_key = $good },
            [pscustomobject]@{ kid = 'bad'; public_key = (B64 31) })
    } catch { $threw = $true; $msg = $_.Exception.Message }
    Check "$leaf one bad entry among good ones is refused, by kid" ($threw -and $msg.Contains("'bad'") -and -not $msg.Contains("'good'"))

    # ConvertFrom-Json output, the shape the script really passes.
    $json = '[{"kid":"a","public_key":"' + $good + '"},{"kid":"b","public_key":"' + $good + '"}]'
    $parsed = ConvertFrom-Json -InputObject $json
    $threw = $false
    try { Assert-KanadeCommandKeys -Entries @($parsed) } catch { $threw = $true }
    Check "$leaf accepts a parsed two-key ring" (-not $threw)
}

# The call sites exist: the early check and the write path.
$src = [System.IO.File]::ReadAllText($agentPs1)
Check 'agent.ps1 validates before touching the machine' ($src.IndexOf('Assert-KanadeCommandKeys -Entries @($earlyEntries)') -ge 0 -and $src.IndexOf('Assert-KanadeCommandKeys -Entries @($earlyEntries)') -lt $src.IndexOf('$installerMutex = $null'))
Check 'agent.ps1 validates the existing registry ring for -RequireSignedCommands' ($src.Contains('Assert-KanadeCommandKeys -Entries @($validEntries)'))

Import-ScriptFunctions $agentPs1 @(
    'Assert-KanadeBrokerRepairService', 'Get-KanadeBrokerFallbackNames',
    'Assert-KanadeBrokerServiceEnvironment', 'Invoke-KanadeBrokerRepair'
)

function Expect-Refusal($name, [scriptblock]$action, $message) {
    $observed = ''
    try { & $action | Out-Null } catch { $observed = $_.Exception.Message }
    Check $name ($observed -eq $message) $observed
}

# Exercise argument validation without requiring elevation or installing anything.
$deploy = [scriptblock]::Create(($src -replace '(?m)^#Requires[^\r\n]*', ''))
$absentSource = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
Expect-Refusal 'repair refuses staging before checking the source or touching the service' {
    & $deploy -SourceDir $absentSource -RepairBroker -NoStart -ForceConfig -Recreate
} 'Broker repair cannot be combined with -NoStart.'

if ($env:OS -eq 'Windows_NT') {
    $source = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
    $null = New-Item -ItemType Directory -Path $source
    try {
        $null = New-Item -ItemType File -Path (Join-Path $source 'kanade-agent.exe'), (Join-Path $source 'agent.toml')
        function Assert-InstallerMutexHeld {
            # Mutex ownership is per thread; a probe on this thread could
            # reenter the installer's mutex and give the wrong result.
            $probe = [PowerShell]::Create()
            try {
                $null = $probe.AddScript({
                    $mutex = [System.Threading.Mutex]::OpenExisting('Global\KanadeAgentInstaller')
                    try {
                        $acquired = $mutex.WaitOne(0)
                        if ($acquired) { $mutex.ReleaseMutex() }
                        -not $acquired
                    } finally {
                        $mutex.Dispose()
                    }
                })
                $result = $probe.EndInvoke($probe.BeginInvoke())
                if ($probe.HadErrors -or $result.Count -ne 1 -or -not $result[0]) {
                    throw 'Service detection is not protected by the shared installer mutex.'
                }
            } finally {
                $probe.Dispose()
            }
        }
        function Get-CimInstance { [CmdletBinding()] param($ClassName, $Filter) Assert-InstallerMutexHeld }
        function Get-Service {
            [CmdletBinding()] param($Name)
            Assert-InstallerMutexHeld
            throw 'Reached fresh installation'
        }
        Expect-Refusal 'a legacy bundle holds the installer mutex through service detection and fresh fallback' {
            & $deploy -SourceDir $source -RepairBroker -BrokerEditorUnavailable
        } 'Reached fresh installation'
        Expect-Refusal 'standalone deployment holds the same mutex before it can stop a service' {
            & $deploy -SourceDir $source
        } 'Reached fresh installation'
        Expect-Refusal 'standalone staging serializes with managed service detection too' {
            & $deploy -SourceDir $source -NoStart
        } 'Reached fresh installation'
    } finally {
        Remove-Item Function:\Get-CimInstance, Function:\Get-Service
        Remove-Item -LiteralPath $source -Recurse -Force
    }
}

$canonicalExe = 'C:\Program Files\Kanade\kanade-agent.exe'
$canonicalConfig = 'C:\ProgramData\Kanade\config\agent.toml'
$registration = @{
    StartName = 'LocalSystem'; ServiceType = 'Own Process'; StartMode = 'Auto'
    PathName = "`"$canonicalExe`" --config `"$canonicalConfig`""
}
foreach ($case in @(
    @{ Name = 'a different account'; Field = 'StartName'; Value = 'NT AUTHORITY\LocalService' },
    @{ Name = 'an interactive service type'; Field = 'ServiceType'; Value = 'Interactive Process' },
    @{ Name = 'a different executable'; Field = 'PathName'; Value = $registration.PathName.Replace('kanade-agent.exe', 'other.exe') },
    @{ Name = 'a different config'; Field = 'PathName'; Value = $registration.PathName.Replace('agent.toml', 'other.toml') },
    @{ Name = 'additional arguments'; Field = 'PathName'; Value = ($registration.PathName + ' --foo') },
    @{ Name = 'incorrect option casing'; Field = 'PathName'; Value = $registration.PathName.Replace('--config', '--CONFIG') }
)) {
    $different = $registration.Clone()
    $different[$case.Field] = $case.Value
    Expect-Refusal "repair refuses $($case.Name)" {
        Assert-KanadeBrokerRepairService -Service $different -ExePath $canonicalExe -ConfigPath $canonicalConfig
    } 'Broker repair requires the canonical KanadeAgent service registration.'
}

$desired = @{ NatsToken = 'example-token'; NatsUser = ''; NatsPassword = '' }
$fallback = @(Get-KanadeBrokerFallbackNames -Installed $desired -Expected $desired)
Check 'token-only repair must rule out both user fallbacks' `
    (($fallback -join ',') -ceq 'KANADE_NATS_USER,KANADE_NATS_PASSWORD')
Expect-Refusal 'a service credential fallback is not proof, even when empty and differently cased' {
    Assert-KanadeBrokerServiceEnvironment -Environment @('kanade_nats_password=') -Fallbacks $fallback
} 'Service environment supplies an unprovisioned NATS credential.'
Expect-Refusal 'an extra installed user is not an exact credential match' {
    Get-KanadeBrokerFallbackNames -Installed @{ NatsToken = $desired.NatsToken; NatsUser = 'old-user' } -Expected $desired
} 'The installed NATS credentials do not match this installer.'
Expect-Refusal 'a token differing only in case is not a match' {
    Get-KanadeBrokerFallbackNames -Installed @{ NatsToken = 'Example-token' } -Expected $desired
} 'The installed NATS credentials do not match this installer.'

# Exercise retry ordering without registry or SCM mutations. The first check
# fails after the edit; the second still restarts and checks the unchanged URL.
& {
    $script:repairTestState = @{ Config = 'loopback'; Stops = 0; Starts = 0; Rejected = $false; SupportsCheck = $true }
    $stages = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
    $null = New-Item -ItemType Directory -Path $stages
    $PSScriptRoot = $stages
    try {
        function Assert-KanadeBrokerRepairPath($Path) {}
        function Assert-KanadeBrokerRepairProvisioning($Expected, $RequestedKeys, $RequireSigned) {
            if ($script:repairTestState.Rejected) { throw 'signing mismatch' }
        }
        function Test-KanadeConnectionCheckSupport($ExePath) {
            if ($ExePath -ne $canonicalExe) { throw 'Wrong binary for capability check' }
            return $script:repairTestState.SupportsCheck
        }
        function Invoke-KanadeBrokerEditor($ExePath, $ConfigPath, $SourceConfigPath) {
            if ($ExePath -ne 'bundled.exe' -or $ConfigPath -ne $canonicalConfig -or $SourceConfigPath -ne 'incoming.toml') {
                throw 'Wrong editor or config paths'
            }
            $script:repairTestState.Config = 'destination'
            return $true
        }
        function Get-Service($Name) {
            $controller = [pscustomobject]@{ Status = 'Running' }
            $controller | Add-Member -MemberType ScriptMethod -Name WaitForStatus -Value { param($Status, $Timeout) }
            return $controller
        }
        function Stop-Service($InputObject) { $script:repairTestState.Stops++ }
        function Invoke-KanadeAgentStartAndCheck($Name, $ExePath, $ConfigPath) {
            if ($ExePath -ne $canonicalExe -or $ConfigPath -ne $canonicalConfig) { throw 'Wrong installed paths' }
            $script:repairTestState.Starts++
            if ($script:repairTestState.Starts -eq 1) { return 5 }
            return 0
        }
        $argsForRepair = @{
            Service = $registration; ExePath = $canonicalExe; ConfigPath = $canonicalConfig
            EditorPath = 'bundled.exe'; SourceConfigPath = 'incoming.toml'; Expected = $desired
        }
        $blocked = Invoke-KanadeBrokerRepair @argsForRepair -EditorUnavailable
        Check 'a legacy bundle refuses repair without editing or stopping the service' `
            ($blocked -eq 3 -and $script:repairTestState.Config -eq 'loopback' -and $script:repairTestState.Stops -eq 0)
        $registration.StartMode = 'Disabled'
        $blocked = Invoke-KanadeBrokerRepair @argsForRepair
        Check 'disabled running service is neither edited, stopped nor started' `
            ($blocked -eq 3 -and $script:repairTestState.Config -eq 'loopback' -and
             $script:repairTestState.Stops -eq 0 -and $script:repairTestState.Starts -eq 0)
        $registration.StartMode = 'Auto'
        $script:repairTestState.SupportsCheck = $false
        $blocked = Invoke-KanadeBrokerRepair @argsForRepair
        Check 'an installed agent without the checker is not edited or stopped' `
            ($blocked -eq 3 -and $script:repairTestState.Config -eq 'loopback' -and $script:repairTestState.Stops -eq 0)
        $script:repairTestState.SupportsCheck = $true
        $script:repairTestState.Rejected = $true
        $blocked = Invoke-KanadeBrokerRepair @argsForRepair
        Check 'provisioning mismatch neither edits the config nor stops the service' `
            ($blocked -eq 3 -and $script:repairTestState.Config -eq 'loopback' -and $script:repairTestState.Stops -eq 0)
        $script:repairTestState.Rejected = $false
        $failed = Invoke-KanadeBrokerRepair @argsForRepair
        Check 'failed connection preserves the repaired config and diagnostic exit code' `
            ($failed -eq 5 -and $script:repairTestState.Config -eq 'destination')
        $retried = Invoke-KanadeBrokerRepair @argsForRepair
        Check 'retry still stops, starts, and validates the existing service' `
            ($retried -eq 0 -and $script:repairTestState.Stops -eq 2 -and $script:repairTestState.Starts -eq 2)
    } finally {
        Remove-Item -LiteralPath $stages -Recurse -Force
        Remove-Variable repairTestState -Scope Script
    }
}

if ($fail) { Write-Host "$fail check(s) failed"; exit 1 }
Write-Host 'all checks passed'
