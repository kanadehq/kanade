#Requires -Version 7.0
#Requires -RunAsAdministrator
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Assert-Refused([string]$RunRoot) {
    try { & $cleanup -RunRoot $RunRoot }
    catch {
        if ($_.Exception.Message -eq 'Gate 4 failed: stage=cleanup reason=cleanup_failed') { return }
        throw
    }
    throw 'Cleanup accepted an unsafe scope.'
}

function Invoke-Sc([string[]]$Arguments) {
    & $sc @Arguments *> $null
    if ($LASTEXITCODE -ne 0) { throw 'Could not set up or clean up an SCM test fixture.' }
}

$cleanup = Join-Path $PSScriptRoot 'cleanup-gate4-windows.ps1'
$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'
$owner = [guid]::NewGuid().ToString('N')
$env:KANADE_GATE4_WINDOWS_OWNER = $owner
$attempt = [guid]::NewGuid().ToString('N')
$env:KANADE_GATE4_WINDOWS_ATTEMPT = $attempt
$root = & $cleanup -Provision
$prefix = [IO.Path]::GetFileName($root)
$name = "$prefix-$([guid]::NewGuid().ToString('N'))"
$key = "HKLM:\SYSTEM\CurrentControlSet\Services\$name"
$rendererKey = "HKCU:\SOFTWARE\$prefix-nats-render"
$ledger = Join-Path $root 'services.txt'
$link = Join-Path $root 'junction'
$marker = Join-Path $root 'tmp\must-survive'
$cacheRelative = 'tmp\gate4-agent-ABC123\data\client_cache'
$cache = Join-Path $root $cacheRelative
$cacheLink = Join-Path $cache 'junction'
$cacheOriginal = $null
$created = $false
try {
    & $cleanup -ValidateOnly -RunRoot $root
    [IO.File]::WriteAllText($marker, 'fixture')
    try {
        $env:KANADE_GATE4_WINDOWS_OWNER = [guid]::NewGuid().ToString('N')
        Assert-Refused $root
        if (-not [IO.File]::Exists($marker)) { throw 'Cleanup removed another run scope.' }
    } finally {
        $env:KANADE_GATE4_WINDOWS_OWNER = $owner
    }
    # The basename alone is not enough: only the exact ProgramData child is valid.
    Assert-Refused (Join-Path $root $prefix)
    Assert-Refused (Join-Path $root '..' $prefix)

    $protected = Get-Acl -LiteralPath $root
    $foreign = Get-Acl -LiteralPath $root
    $foreign.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        [Security.Principal.SecurityIdentifier]::new('S-1-1-0'), 'ReadAndExecute', 'Allow'))
    try {
        Set-Acl -LiteralPath $root -AclObject $foreign
        Assert-Refused $root
    } finally {
        Set-Acl -LiteralPath $root -AclObject $protected
    }

    $null = New-Item -ItemType Junction -Path $link -Target (Join-Path $root 'tmp')
    Assert-Refused $root
    if (-not [IO.File]::Exists($marker)) { throw 'Cleanup followed the junction.' }
    [IO.Directory]::Delete($link)

    [IO.File]::WriteAllLines($ledger, @('foreign-service-name', $name))
    Assert-Refused $root
    if (-not [IO.File]::Exists($marker)) { throw 'Cleanup removed a scope with an invalid ledger.' }
    [IO.File]::Delete($ledger)

    Invoke-Sc @('create', $name, 'binPath=', $sc)
    $created = $true
    Assert-Refused $root # no ledger entry
    if (-not (Test-Path -LiteralPath $key)) { throw 'Cleanup deleted an unregistered service.' }
    [IO.File]::WriteAllLines($ledger, @($name))
    Assert-Refused $root # a registered name is not enough: the executable is foreign
    if (-not (Test-Path -LiteralPath $key)) { throw 'Cleanup deleted a service with a foreign executable.' }
    Invoke-Sc @('delete', $name)
    $created = $false

    $bin = [IO.Directory]::CreateDirectory((Join-Path $root 'bin'))
    $exe = Join-Path $bin.FullName 'kanade-agent.exe'
    [IO.File]::Copy($sc, $exe) # never started; this just supplies an executable for the real SCM record
    Invoke-Sc @('create', $name, 'binPath=', $exe)
    $created = $true
    $null = New-Item -Path $rendererKey
    [IO.File]::WriteAllLines($ledger, @("$name`t$cacheRelative"))
    $null = [IO.Directory]::CreateDirectory((Join-Path $cache 'scripts'))
    [IO.File]::WriteAllText((Join-Path $cache 'scripts\fixture.json'), '{}')
    $cacheOriginal = Get-Acl -LiteralPath $cache
    $cachePrivate = Get-Acl -LiteralPath $cache
    $cachePrivate.SetSecurityDescriptorSddlForm('D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;S-1-5-18)', 'Access')
    $null = New-Item -ItemType Junction -Path $cacheLink -Target (Join-Path $root 'tmp')
    Set-Acl -LiteralPath $cache -AclObject $cachePrivate
    Assert-Refused $root
    if (Test-Path -LiteralPath $key) { throw 'Cleanup refused before reaching cache recovery.' }
    if ([IO.File]::ReadAllText($marker) -cne 'fixture') { throw 'Cleanup followed the protected cache junction.' }
    Set-Acl -LiteralPath $cache -AclObject $cacheOriginal
    [IO.Directory]::Delete($cacheLink)
    Set-Acl -LiteralPath $cache -AclObject $cachePrivate
    & $cleanup -RunRoot $root
    if ((Test-Path -LiteralPath $key) -or (Test-Path -LiteralPath $rendererKey) -or
        [IO.Directory]::Exists($root)) {
        throw 'Cleanup did not remove the owned service, renderer key and run root.'
    }
    $created = $false
    & $cleanup -RunRoot $root # independent always step may run after prior cleanup

    # Recreate each on-disk boundary reachable if provisioning is killed.
    $staging = "$root-staging-$owner"
    $claim = "$staging-claim-$attempt"
    foreach ($phase in 'before-receipt', 'partial-receipt', 'after-move') {
        $null = & $cleanup -Provision -RunRoot $root
        if ($phase -ne 'after-move') {
            [IO.Directory]::Move($root, $staging)
            [IO.Directory]::Delete((Join-Path $staging 'tmp'))
            $receipt = Join-Path $staging 'owner.txt'
            if ($phase -eq 'before-receipt') { [IO.File]::Delete($receipt) }
            else { [IO.File]::WriteAllText($receipt, $owner.Substring(0, 8)) }
            if ($phase -eq 'before-receipt') {
                # A different invocation with the same root and owner cannot
                # claim staging it found already present.
                try {
                    $env:KANADE_GATE4_WINDOWS_ATTEMPT = [guid]::NewGuid().ToString('N')
                    $refused = $false
                    try { $null = & $cleanup -Provision -RunRoot $root }
                    catch {
                        if ($_.Exception.Message -ne 'Gate 4 failed: stage=prepare_workspace reason=operation_failed') {
                            throw
                        }
                        $refused = $true
                    }
                    if (-not $refused) { throw 'Provisioning adopted existing staging.' }
                    & $cleanup -RunRoot $root -AfterProvisionFailure
                    & $cleanup -RunRoot $root
                    if (-not [IO.Directory]::Exists($staging) -or -not [IO.Directory]::Exists($claim)) {
                        throw 'Failed provisioning removed staging from another attempt.'
                    }
                } finally {
                    $env:KANADE_GATE4_WINDOWS_ATTEMPT = $attempt
                }
            }
            # The hosted always step has the reserved identity but no receipt.
            & $cleanup -RunRoot $root
        } else {
            & $cleanup -RunRoot $root -AfterProvisionFailure
        }
        if ([IO.Directory]::Exists($root) -or [IO.Directory]::Exists($staging) -or
            [IO.Directory]::Exists($claim)) {
            throw 'Interrupted provisioning left test state behind.'
        }
    }
} finally {
    if ($created -and (Test-Path -LiteralPath $key)) { Invoke-Sc @('delete', $name) }
    if ([IO.Directory]::Exists($root)) {
        if ($null -ne $cacheOriginal -and [IO.Directory]::Exists($cache)) {
            Set-Acl -LiteralPath $cache -AclObject $cacheOriginal
            if ([IO.Directory]::Exists($cacheLink)) { [IO.Directory]::Delete($cacheLink) }
        }
        if ([IO.Directory]::Exists($link)) { [IO.Directory]::Delete($link) }
        [IO.File]::Delete($ledger)
    }
    & $cleanup -RunRoot $root
}
