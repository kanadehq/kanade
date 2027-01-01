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
$root = & $cleanup -Provision
$prefix = [IO.Path]::GetFileName($root)
$name = "$prefix-$([guid]::NewGuid().ToString('N'))"
$key = "HKLM:\SYSTEM\CurrentControlSet\Services\$name"
$rendererKey = "HKCU:\SOFTWARE\$prefix-nats-render"
$ledger = Join-Path $root 'services.txt'
$link = Join-Path $root 'junction'
$marker = Join-Path $root 'tmp\must-survive'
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
    & $cleanup -RunRoot $root
    if ((Test-Path -LiteralPath $key) -or (Test-Path -LiteralPath $rendererKey) -or
        [IO.Directory]::Exists($root)) {
        throw 'Cleanup did not remove the owned service, renderer key and run root.'
    }
    $created = $false
    & $cleanup -RunRoot $root # independent always step may run after prior cleanup
} finally {
    if ($created -and (Test-Path -LiteralPath $key)) { Invoke-Sc @('delete', $name) }
    if ([IO.Directory]::Exists($root)) {
        if ([IO.Directory]::Exists($link)) { [IO.Directory]::Delete($link) }
        [IO.File]::Delete($ledger)
        & $cleanup -RunRoot $root
    }
}
