# Exercise the opt-in role-level users configuration in deploy-nats.ps1 against
# the files this repo ships, with a real nats-server parsing the result.
#
# No admin, no service: the helper functions are cut out of the deploy script
# (between the `nats-users` markers) and run on copies in a temp dir. The
# broker steps need `nats-server` in PATH (or NATS_SERVER_BIN); without it they
# are reported as SKIP locally and fail under CI.
#
#   pwsh scripts/deploy/nats-users.Tests.ps1

# Use -AclFixtures <existing scratch directory> to save the rendered configs
# for the pinned broker role-conformance test.
param([string]$AclFixtures)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$src = Join-Path $PSScriptRoot 'nats.ps1'
$text = [System.IO.File]::ReadAllText($src)

$start = $text.IndexOf('# >>> nats-users' + "`n")
$end = $text.IndexOf('# <<< nats-users' + "`n")
if ($start -lt 0 -or $end -lt 0) { throw 'nats-users markers not found in nats.ps1' }
Invoke-Expression $text.Substring($start, $end - $start)

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('nats-users-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
$fail = 0
function Check($name, $ok, $detail = '') {
    if ($ok) { Write-Host "  PASS  $name" }
    else { Write-Host "  FAIL  $name $detail"; $script:fail++ }
}
function Throws($block) { try { $null = & $block; $false } catch { $true } }

$natsServer = if ($env:NATS_SERVER_BIN) { $env:NATS_SERVER_BIN } else { (Get-Command nats-server -ErrorAction SilentlyContinue).Source }
if ($AclFixtures -and ($env:OS -ne 'Windows_NT' -or -not $natsServer)) {
    throw '-AclFixtures requires the Windows installer test with nats-server available.'
}
function Parse-Conf($path) {
    $out = & $natsServer -t -c $path 2>&1 | Out-String
    return @{ Ok = ($LASTEXITCODE -eq 0); Out = $out }
}
function Parse-Check($name, $path) {
    if (-not $natsServer) {
        if ($env:CI) { Check "$name (nats-server required under CI)" $false } else { Write-Host "  SKIP  $name (no nats-server)" }
        return
    }
    $r = Parse-Conf $path
    Check $name $r.Ok $r.Out
}

# bcrypt hashes of throwaway passwords, `$`, `.` and `/` included, as
# `nats server passwd` mints them.
$hashes = @{
    AGENT      = '$2a$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzoOi'
    BACKEND    = '$2a$04$tPooi64/C8SMMIZ9Dr0i9eAduFcR9jOZ/Wl.upFfo4KdDFRqVLIzO'
    BREAKGLASS = '$2a$04$JM0AX5q9kVFyZDkRC5R9AuazrRXX8UeHwH8o760Ku5LXkn0OyW9eG'
}
$template = [System.IO.File]::ReadAllText((Join-Path $repo 'configs/nats-server.users.conf'))
$tokenConfs = @{
    windows = Join-Path $repo 'configs/nats-server.conf'
    linux   = Join-Path $repo 'deploy/linux/nats-server.conf'
}

# 1. Substitution: every hash lands quoted, exactly once, nothing else moves.
$users = Format-NatsUsersConf -Template $template -Hashes $hashes
foreach ($role in $UsersRoles) {
    $h = $hashes[$role]
    Check "$role hash present, quoted, once" (([regex]::Matches($users, [regex]::Escape('password: "' + $h + '"'))).Count -eq 1)
}
Check 'no password reference left' (-not ($users -match '(?m)^\s*password:\s*\$KANADE_'))
$a = $template -split "`n"; $b = $users -split "`n"
$changed = @(0..($a.Count - 1) | Where-Object { $a[$_] -ne $b[$_] })
Check 'only the three password lines differ' ($a.Count -eq $b.Count -and $changed.Count -eq 3)
$uf = Join-Path $tmp 'users-only.conf'
[System.IO.File]::WriteAllText($uf, $users)
Parse-Check 'substituted users file parses on a real nats-server' $uf

$result = Throws { Resolve-NatsTrustAcl -InstalledUsers $uf -Users }
Check 'Throws: a resolver returning disabled does not satisfy rejection' ($result -is [bool] -and -not $result)
$result = Throws {}
Check 'Throws: no output does not satisfy rejection' ($result -is [bool] -and -not $result)
$result = Throws { 'first'; $true }
Check 'Throws: multiple outputs do not satisfy rejection' ($result -is [bool] -and -not $result)
$result = Throws { 'output before exception'; throw 'test exception' }
Check 'Throws: only the exception satisfies rejection, even after output' ($result -is [bool] -and $result)

# Exercise the production resolver, renderer and record lifecycle. The test
# registry key is disposable HKCU; it never opens the deployment key.
if ($env:OS -eq 'Windows_NT') {
    $root = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry64')
    $record = 'SOFTWARE\kanade-nats-test-' + [guid]::NewGuid().ToString('N')
    if ($env:KANADE_GATE4_WINDOWS_ROOT) {
        $scope = [IO.Path]::GetFileName($env:KANADE_GATE4_WINDOWS_ROOT)
        if ($scope -cnotmatch '^kanade-gate4-[0-9a-f]{32}\z') { throw 'Invalid Gate 4 fixture scope.' }
        # Independent cleanup derives this exact HKCU key if this process is killed.
        $record = "SOFTWARE\$scope-nats-render"
    }
    try {
        $installed = Join-Path $tmp 'acl-users.conf'
        foreach ($case in 'default', 'enabled', 'redeployed', 'disabled') {
            $requested = switch ($case) {
                enabled { 'enabled' }
                disabled { 'disabled' }
                default { '' }
            }
            $prior = Get-NatsTrustAclRecord $root $record
            $effective = Resolve-NatsTrustAcl -Requested $requested -Recorded $prior -InstalledUsers $installed -Users
            $rendered = Format-NatsUsersConf -Template $template -Hashes $hashes -PublisherTrustEnabled:($effective -eq 'enabled')
            $expected = if ($case -in 'enabled', 'redeployed') { $users.Replace($TrustMarker, '') } else { $users }
            Check "trust ACL ($case): only the two exact grants differ from the default" ($rendered -ceq $expected)
            [System.IO.File]::WriteAllText($installed, $rendered)
            Parse-Check "trust ACL ($case): rendered file parses" $installed
            if ($requested) { Set-NatsTrustAclRecord $root $record $effective }
            if ($case -eq 'enabled') {
                $prior = Get-NatsTrustAclRecord $root $record
                Check 'trust ACL: legacy grants block an unrecorded rewrite' (Throws {
                    Resolve-NatsTrustAcl -InstalledUsers $installed -Users
                })
                Check 'trust ACL: binary-only preserves a legacy config without adopting it' (
                    (Resolve-NatsTrustAcl -InstalledUsers $installed) -eq 'disabled')
                Check 'trust ACL: token switch requires explicit disable' (Throws {
                    Resolve-NatsTrustAcl -Recorded $prior -InstalledUsers $installed -Token
                })
                Check 'trust ACL: forced overwrite requires an auth mode' (Throws {
                    Resolve-NatsTrustAcl -Recorded $prior -InstalledUsers $installed -Force
                })
                Check 'trust ACL: explicit disable permits token switch' (
                    (Resolve-NatsTrustAcl -Requested disabled -Recorded $prior -InstalledUsers $installed -Token) -eq 'disabled')
            }
        }
        Check 'trust ACL: returning to users after disable stays disabled' (
            (Resolve-NatsTrustAcl -Recorded (Get-NatsTrustAclRecord $root $record) -InstalledUsers $installed -Users) -eq 'disabled')

        # Deployment artifact delivery: a separate record and exactly one grant.
        $delivered = Format-NatsUsersConf -Template $template -Hashes $hashes -DeploymentArtifactsEnabled
        Check 'delivery ACL: only the one exact grant differs from the default' ($delivered -ceq $users.Replace($DeliveryMarker, ''))
        $both = Format-NatsUsersConf -Template $template -Hashes $hashes -DeploymentArtifactsEnabled -PublisherTrustEnabled
        Check 'delivery ACL: combines with the publisher trust opt-in' ($both -ceq $users.Replace($DeliveryMarker, '').Replace($TrustMarker, ''))
        [System.IO.File]::WriteAllText($installed, $delivered)
        Parse-Check 'delivery ACL: rendered file parses' $installed
        Check 'delivery ACL: default is off' ((Resolve-NatsTrustAcl -InstalledUsers $uf -Users -Name $DeliveryValue) -eq 'disabled')
        Check 'delivery ACL: unrecorded manual grant blocks a rewrite' (Throws {
            Resolve-NatsTrustAcl -InstalledUsers $installed -Users -Name $DeliveryValue
        })
        Check 'delivery ACL: a publisher trust record is not a delivery record' (
            $null -ne (Get-NatsTrustAclRecord $root $record) -and $null -eq (Get-NatsTrustAclRecord $root $record $DeliveryValue))
        Set-NatsTrustAclRecord $root $record 'enabled' $DeliveryValue
        $prior = Get-NatsTrustAclRecord $root $record $DeliveryValue
        Check 'delivery ACL: the record is separate from publisher trust' (
            $prior -eq 'enabled' -and (Get-NatsTrustAclRecord $root $record) -eq 'disabled')
        Check 'delivery ACL: recorded enable survives a redeploy' (
            (Resolve-NatsTrustAcl -Recorded $prior -InstalledUsers $installed -Users -Name $DeliveryValue) -eq 'enabled')
        Check 'delivery ACL: token switch requires explicit disable' (Throws {
            Resolve-NatsTrustAcl -Recorded $prior -InstalledUsers $installed -Token -Name $DeliveryValue
        })
        Check 'delivery ACL: explicit disable permits token switch' (
            (Resolve-NatsTrustAcl -Requested disabled -Recorded $prior -InstalledUsers $installed -Token -Name $DeliveryValue) -eq 'disabled')
        Check 'delivery ACL: cannot be requested without an auth mode' (Throws {
            Resolve-NatsTrustAcl -Requested enabled -InstalledUsers $installed -Name $DeliveryValue
        })
        # Independence, both directions: each opt-in changes only its own
        # lines and its own record, and neither's grants count as the other's.
        $trustOnly = $users.Replace($TrustMarker, '')
        Check 'independence: publisher trust alone leaves the delivery grant commented' (
            (Format-NatsUsersConf -Template $template -Hashes $hashes -PublisherTrustEnabled) -ceq $trustOnly)
        $trustInstalled = Join-Path $tmp 'trust-only-users.conf'
        [System.IO.File]::WriteAllText($trustInstalled, $trustOnly)
        Check 'independence: installed publisher trust grants are not an unrecorded delivery grant' (
            (Resolve-NatsTrustAcl -InstalledUsers $trustInstalled -Users -Name $DeliveryValue) -eq 'disabled')
        Check 'independence: an installed delivery grant is not an unrecorded publisher trust grant' (
            (Resolve-NatsTrustAcl -InstalledUsers $installed -Users) -eq 'disabled')
        Set-NatsTrustAclRecord $root $record 'enabled'
        Check 'independence: changing the trust record leaves the delivery record' (
            (Get-NatsTrustAclRecord $root $record $DeliveryValue) -eq 'enabled')
        Set-NatsTrustAclRecord $root $record 'disabled' $DeliveryValue
        Check 'independence: changing the delivery record leaves the trust record' (
            (Get-NatsTrustAclRecord $root $record) -eq 'enabled')
        Set-NatsTrustAclRecord $root $record 'disabled'
        $key = $root.OpenSubKey($record, $true)
        try { $key.DeleteValue($DeliveryValue) } finally { $key.Dispose() }
        if ($natsServer) {
            # Exercise real install ordering with a disposable config and HKCU key.
            # Stub service and filesystem ACL calls, not rendering or persistence.
            $root.DeleteSubKeyTree($record, $false)
            & {
                $testDataRoot = Join-Path $tmp 'data-root'
                $source = New-Item -ItemType Directory -Path (Join-Path $tmp 'source')
                Copy-Item -LiteralPath $natsServer -Destination (Join-Path $source.FullName 'nats-server.exe')
                [System.IO.File]::WriteAllText((Join-Path $source.FullName $UsersConfName), $template)
                [System.IO.File]::WriteAllText((Join-Path $source.FullName 'nats-server.conf'),
                    "authorization {`n  token: `"fixture`"`n}`n")
                $deploy = [scriptblock]::Create($text.Replace('$env:ProgramFiles', '$testBinRoot').
                    Replace('$env:ProgramData', '$testDataRoot').
                    Replace("'LocalMachine', 'Registry64'", "'CurrentUser', 'Registry64'").
                    Replace("'SOFTWARE\Kanade\Nats'", '$record'))
                function Get-Service {}
                function New-Service {}
                function icacls { Set-Variable -Name LASTEXITCODE -Value 0 -Scope 1 }
                function sc.exe { Set-Variable -Name LASTEXITCODE -Value 0 -Scope 1 }
                function Start-Service { throw 'injected broker start failure' }
                $argsForUsers = @{
                    SourceDir = $source.FullName; UseNatsUsers = $true; NoFirewall = $true
                    AgentPasswordHash = $hashes.AGENT; BackendPasswordHash = $hashes.BACKEND
                    BreakglassPasswordHash = $hashes.BREAKGLASS
                }
                function Install-TestNats {
                    param([string]$PublisherTrustSync, [string]$DeploymentArtifacts, [switch]$NoStart)
                    # Keep config and registry across installs, but avoid writing over a recently run exe.
                    $testBinRoot = Join-Path $tmp "bin-root-$([guid]::NewGuid())"
                    & $deploy @argsForUsers @PSBoundParameters | Out-Null
                }
                $usersPath = Join-Path $testDataRoot "Kanade/config/$UsersConfName"
                foreach ($case in 'default', 'enabled', 'redeployed', 'disabled') {
                    $optIn = @{}
                    if ($case -in 'enabled', 'disabled') { $optIn.PublisherTrustSync = $case }
                    Install-TestNats @optIn -NoStart
                    $expected = if ($case -in 'enabled', 'redeployed') { $users.Replace($TrustMarker, '') } else { $users }
                    Check "trust ACL ($case): installer writes the expected users config" (
                        [System.IO.File]::ReadAllText($usersPath) -ceq $expected)
                    if ($AclFixtures) {
                        Copy-Item -LiteralPath $usersPath -Destination (Join-Path $AclFixtures "$case.conf")
                    }
                }
                Install-TestNats -PublisherTrustSync enabled -NoStart
                $failure = try { Install-TestNats -PublisherTrustSync disabled }
                           catch { $_.Exception.Message }
                Check 'trust ACL: disable installs the disabled config before the injected start failure' (
                    $failure -eq 'injected broker start failure' -and [System.IO.File]::ReadAllText($usersPath) -ceq $users)
                Install-TestNats -NoStart
                Check 'trust ACL: redeploy after a failed disable must not restore the grants' (
                    [System.IO.File]::ReadAllText($usersPath) -ceq $users)
                foreach ($case in 'default', 'enabled', 'redeployed', 'disabled') {
                    $optIn = @{}
                    if ($case -in 'enabled', 'disabled') { $optIn.DeploymentArtifacts = $case }
                    Install-TestNats @optIn -NoStart
                    $expected = if ($case -in 'enabled', 'redeployed') { $users.Replace($DeliveryMarker, '') } else { $users }
                    Check "delivery ACL ($case): installer writes the expected users config" (
                        [System.IO.File]::ReadAllText($usersPath) -ceq $expected)
                    if ($AclFixtures) {
                        Copy-Item -LiteralPath $usersPath -Destination (Join-Path $AclFixtures "deployment-$case.conf")
                    }
                }
                Install-TestNats -DeploymentArtifacts enabled -NoStart
                $failure = try { Install-TestNats -DeploymentArtifacts disabled }
                           catch { $_.Exception.Message }
                Check 'delivery ACL: disable installs the disabled config before the injected start failure' (
                    $failure -eq 'injected broker start failure' -and [System.IO.File]::ReadAllText($usersPath) -ceq $users)
                Install-TestNats -NoStart
                Check 'delivery ACL: redeploy after a failed disable must not restore the grant' (
                    [System.IO.File]::ReadAllText($usersPath) -ceq $users)
                # Independence through the installer, in both directions.
                Install-TestNats -PublisherTrustSync enabled -DeploymentArtifacts enabled -NoStart
                Check 'independence: the installer renders both opt-ins together' (
                    [System.IO.File]::ReadAllText($usersPath) -ceq $both)
                Install-TestNats -PublisherTrustSync disabled -NoStart
                Check 'independence: disabling publisher trust in the installer keeps the delivery grant' (
                    [System.IO.File]::ReadAllText($usersPath) -ceq $users.Replace($DeliveryMarker, ''))
                Install-TestNats -PublisherTrustSync enabled -NoStart
                Install-TestNats -DeploymentArtifacts disabled -NoStart
                Check 'independence: disabling delivery in the installer keeps the publisher trust grants' (
                    [System.IO.File]::ReadAllText($usersPath) -ceq $trustOnly)
                Install-TestNats -PublisherTrustSync disabled -NoStart
                Check 'independence: both disabled in the installer renders the default users ACL' (
                    [System.IO.File]::ReadAllText($usersPath) -ceq $users)
            }
        }
        Set-NatsTrustAclRecord $root $record 'malformed'
        Check 'trust ACL: malformed record is rejected' (Throws { Get-NatsTrustAclRecord $root $record })
    } finally {
        $root.DeleteSubKeyTree($record, $false)
        $root.Dispose()
    }
}
$infoMarker = $TrustMarker + $TrustInfo
foreach ($bad in @(
        $template.Replace($infoMarker, ''),
        $template.Replace($infoMarker, "$infoMarker`n            $infoMarker"),
        $template.Replace($infoMarker, '').Replace('      user: "breakglass"', "      user: `"breakglass`"`n            $infoMarker"))) {
    Check 'trust ACL: missing, duplicate or misplaced marker is rejected' (Throws {
        Format-NatsUsersConf -Template $bad -Hashes $hashes -PublisherTrustEnabled
    })
}
$deliveryLine = $DeliveryMarker + $DeliveryGet
foreach ($bad in @(
        $template.Replace($deliveryLine, ''),
        $template.Replace($deliveryLine, "$deliveryLine`n            $deliveryLine"),
        $template.Replace($deliveryLine, $DeliveryGet),
        $template.Replace($deliveryLine, '').Replace('      user: "breakglass"', "      user: `"breakglass`"`n            $deliveryLine"))) {
    Check 'delivery ACL: missing, duplicate, uncommented or misplaced marker is rejected' (Throws {
        Format-NatsUsersConf -Template $bad -Hashes $hashes
    })
}

# 2. Rejections, before anything is written.
foreach ($bad in @(
        @('plaintext', 'hunter2'),
        @('$2y$ prefix', '$2y$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzoOi'),
        @('too short', '$2a$04$abc'),
        @('embedded quote', '$2a$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzo"i'),
        @('backslash', '$2a$04$hp8sSRHivlHlui1HEcNGee1fLUvKMbC9H3KPoVYuIltSr90aCzo\i'),
        @('trailing newline', ($hashes.AGENT + "`n")))) {
    Check "refused: $($bad[0])" (-not (Test-NatsPasswordHash $bad[1]))
}
Check 'a real hash is accepted' (Test-NatsPasswordHash $hashes.AGENT)
$short = @{ AGENT = $hashes.AGENT; BACKEND = $hashes.BACKEND; BREAKGLASS = 'plain' }
Check 'Format throws on a bad hash' (Throws { Format-NatsUsersConf -Template $template -Hashes $short })
Check 'Format throws on a template with a missing reference' (Throws { Format-NatsUsersConf -Template 'x: 1' -Hashes $hashes })

# 3. Main config conversion on both shipped token configs, then the revert.
foreach ($k in $tokenConfs.Keys) {
    $orig = [System.IO.File]::ReadAllText($tokenConfs[$k])
    $c = Join-Path $tmp "$k.conf"
    [System.IO.File]::WriteAllText($c, $orig)
    Set-NatsServerUsersInclude -ConfigPath $c
    $conv = [System.IO.File]::ReadAllText($c)
    Check "${k}: include replaces the block" ($conv.Contains($UsersInclude) -and $conv -notmatch '(?m)^authorization')
    Check "${k}: header comment mentioning the block is untouched" ($conv.Contains('authorization { ... }') -or $k -eq 'linux')
    $ol = $orig -split "`n"; $cl = $conv -split "`n"
    $kept = @($cl | Where-Object { $_ -ne $UsersInclude })
    Check "${k}: every other line is byte-identical" (@($ol | Where-Object { $kept -contains $_ }).Count -ge $kept.Count)
    Set-NatsServerUsersInclude -ConfigPath $c
    Check "${k}: converting twice is a no-op" ([System.IO.File]::ReadAllText($c) -eq $conv)

    # a real broker parses the converted main file together with the substituted users file
    $dir = Join-Path $tmp "run-$k"
    New-Item -ItemType Directory -Path $dir | Out-Null
    $main = (($conv -split "`n") | Where-Object { $_ -notmatch '^\s*(store_dir|listen):' }) -join "`n"
    [System.IO.File]::WriteAllText((Join-Path $dir 'nats-server.conf'), $main)
    [System.IO.File]::WriteAllText((Join-Path $dir 'nats-server.users.conf'), $users)
    Parse-Check "${k}: converted config + users file parse on a real nats-server" (Join-Path $dir 'nats-server.conf')

    Restore-NatsServerTokenBlock -ConfigPath $c -SourceConfigPath $tokenConfs[$k]
    Check "${k}: revert restores the shipped config byte for byte" ([System.IO.File]::ReadAllText($c) -eq $orig)
}

# 4. CRLF survives the round trip, and a missing/duplicate block is refused.
$crlf = Join-Path $tmp 'crlf.conf'
$crlfText = "port: 4222`r`nauthorization {`r`n  token: `"old`"`r`n}`r`nhttp: `"127.0.0.1:8222`"`r`n"
[System.IO.File]::WriteAllText($crlf, $crlfText)
Set-NatsServerUsersInclude -ConfigPath $crlf
Check 'CRLF preserved around the include' ([System.IO.File]::ReadAllText($crlf) -eq "port: 4222`r`n$UsersInclude`r`nhttp: `"127.0.0.1:8222`"`r`n")
$src2 = Join-Path $tmp 'crlf-src.conf'
[System.IO.File]::WriteAllText($src2, $crlfText)
Restore-NatsServerTokenBlock -ConfigPath $crlf -SourceConfigPath $src2
Check 'CRLF revert is byte for byte' ([System.IO.File]::ReadAllText($crlf) -eq $crlfText)
$none = Join-Path $tmp 'none.conf'
[System.IO.File]::WriteAllText($none, "port: 4222`n")
Check 'no block to replace throws' (Throws { Set-NatsServerUsersInclude -ConfigPath $none })
$two = Join-Path $tmp 'two.conf'
[System.IO.File]::WriteAllText($two, "authorization {`n token: `"a`"`n}`nauthorization {`n token: `"b`"`n}`n")
Check 'two blocks throws' (Throws { Set-NatsServerUsersInclude -ConfigPath $two })

# 5. Default behaviour: the switches and hashes have no default, and the
#    opt-in code is reached only through them.
$ast = [System.Management.Automation.Language.Parser]::ParseFile($src, [ref]$null, [ref]$null)
$params = @{}
foreach ($p in $ast.ParamBlock.Parameters) { $params[$p.Name.VariablePath.UserPath] = $p }
foreach ($n in 'UseNatsUsers', 'UseNatsToken') {
    Check "-$n is a switch" ($params[$n].StaticType -eq [System.Management.Automation.SwitchParameter])
}
foreach ($n in 'AgentPasswordHash', 'BackendPasswordHash', 'BreakglassPasswordHash') {
    Check "-$n has no default" ($null -eq $params[$n].DefaultValue)
}
foreach ($n in 'SourceDir', 'ServiceName', 'ForceConfig', 'NoFirewall', 'Recreate', 'NoStart', 'NatsToken') {
    Check "existing -$n is still declared" ($params.ContainsKey($n))
}
$body = $text.Substring($end)
foreach ($call in 'Format-NatsUsersConf', 'Set-NatsServerUsersInclude', 'Restore-NatsServerTokenBlock') {
    $at = $body.IndexOf($call)
    $guard = $body.LastIndexOf('if ($UseNatsUsers)', $at)
    $guard2 = $body.LastIndexOf('elseif ($UseNatsToken)', $at)
    Check "$call is only reached behind a switch" ($at -ge 0 -and ($guard -ge 0 -or $guard2 -ge 0))
}

# Keep the PowerShell hash helper covered by the existing Integration harness.
& (Join-Path $repo 'scripts/ops/nats-password-hash.Tests.ps1')

Remove-Item -Recurse -Force $tmp
if ($fail -gt 0) { Write-Host "$fail check(s) failed"; exit 1 }
Write-Host 'all checks passed'
