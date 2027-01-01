#Requires -Version 7.0
#Requires -RunAsAdministrator
[CmdletBinding(DefaultParameterSetName = 'Cleanup')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Provision')]
    [switch]$Provision,
    [Parameter(Mandatory, ParameterSetName = 'Cleanup')]
    [Parameter(Mandatory, ParameterSetName = 'Validate')]
    [Parameter(ParameterSetName = 'Provision')]
    [string]$RunRoot,
    [Parameter(Mandatory, ParameterSetName = 'Validate')]
    [switch]$ValidateOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-PathAttributes([string]$Path) {
    try { [IO.File]::GetAttributes($Path) }
    catch [IO.FileNotFoundException], [IO.DirectoryNotFoundException] { $null }
}

function Assert-PlainDirectory([string]$Path) {
    $attributes = Get-PathAttributes $Path
    if (-not ($attributes -band [IO.FileAttributes]::Directory) -or
        ($attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Expected a regular directory.'
    }
}

function Assert-ProtectedRoot([string]$Path) {
    Assert-PlainDirectory $Path
    $acl = [IO.FileSystemAclExtensions]::GetAccessControl([IO.DirectoryInfo]::new($Path))
    if (-not $acl.AreAccessRulesProtected -or
        $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trustedOwners) {
        throw 'Unprotected run root.'
    }
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.IdentityReference.Value -notin $trustedSids -or
            $rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow) {
            throw 'Unexpected run root access rule.'
        }
    }
}

function Assert-PlainTree([string]$Path) {
    # Do not ask a recursive provider to enumerate or delete an unchecked junction.
    foreach ($entry in [IO.DirectoryInfo]::new($Path).EnumerateFileSystemInfos()) {
        $attributes = $entry.Attributes
        if ($attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'Reparse point in run root.'
        }
        if ($attributes -band [IO.FileAttributes]::Directory) {
            Assert-PlainTree $entry.FullName
        }
    }
}

function Get-ScopedServiceNames {
    $services = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Services')
    try {
        foreach ($name in $services.GetSubKeyNames()) {
            if ($name.StartsWith("$prefix-", [StringComparison]::OrdinalIgnoreCase)) { $name }
        }
    } finally { $services.Dispose() }
}

function Get-OwnedService([string]$Name) {
    $service = Get-CimInstance -ClassName Win32_Service -Filter "Name = '$Name'" -OperationTimeoutSec 5
    if ($null -eq $service) { return }
    # SCM may quote the executable; no parsing of arbitrary shell command lines.
    if ($service.PathName -notmatch '^\s*(?:"([^"\r\n]+)"|([^\s"\r\n]+))(?:[ \t].*)?$') {
        throw 'Unexpected service executable.'
    }
    $exe = if ($Matches[1]) { $Matches[1] } else { $Matches[2] }
    if (-not $allowedExecutables.Contains($exe)) {
        throw 'Foreign service executable.'
    }
    Assert-PlainDirectory ([IO.Path]::GetDirectoryName($exe))
    $attributes = Get-PathAttributes $exe
    if ($null -eq $attributes -or ($attributes -band ([IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint))) {
        throw 'Expected a regular service executable.'
    }
    $service
}

function Remove-OwnedService([string]$Name) {
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    $stopRequested = $false
    while ($deadline.Elapsed.TotalSeconds -lt 35) {
        $service = Get-OwnedService $Name
        if ($null -eq $service) { return }
        switch ($service.State) {
            'Stopped' {
                $result = Invoke-CimMethod -InputObject $service -MethodName Delete -OperationTimeoutSec 5
                if ($result.ReturnValue -notin 0, 16) { throw 'SCM refused service deletion.' }
                return
            }
            { $_ -in 'Start Pending', 'Stop Pending' } {}
            default {
                if (-not $stopRequested) {
                    $result = Invoke-CimMethod -InputObject $service -MethodName StopService -OperationTimeoutSec 5
                    if ($result.ReturnValue -notin 0, 6) { throw 'SCM refused service stop.' }
                    $stopRequested = $true
                }
            }
        }
        Start-Sleep -Milliseconds 200
    }
    throw 'SCM stop timed out.'
}

try {
    $programData = [Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData)
    for ($parent = [IO.DirectoryInfo]::new($programData); $null -ne $parent; $parent = $parent.Parent) {
        Assert-PlainDirectory $parent.FullName
    }
    if ($Provision -and -not $RunRoot) {
        $RunRoot = Join-Path $programData "kanade-gate4-$([guid]::NewGuid().ToString('N'))"
    }
    $prefix = [IO.Path]::GetFileName($RunRoot)
    if ($prefix -cnotmatch '^kanade-gate4-[0-9a-f]{32}\z' -or
        -not $RunRoot.Equals((Join-Path $programData $prefix), [StringComparison]::OrdinalIgnoreCase)) {
        throw 'Unexpected run root location.'
    }

    $ownerToken = $env:KANADE_GATE4_WINDOWS_OWNER
    if ($ownerToken -cnotmatch '^[0-9a-f]{32}\z') { throw 'Missing or invalid run ownership token.' }
    $receipt = Join-Path $RunRoot 'owner.txt'

    $trustedSids = @('S-1-5-18', 'S-1-5-32-544') # SYSTEM and built-in Administrators
    $trustedOwners = $trustedSids
    # Same per-run key as the installer ACL renderer in nats-users.Tests.ps1.
    $rendererKey = "HKCU:\SOFTWARE\$prefix-nats-render"
    if ($Provision) {
        if ($null -ne (Get-PathAttributes $RunRoot) -or @(Get-ScopedServiceNames).Count -or
            (Test-Path -LiteralPath $rendererKey)) {
            throw 'Run scope already exists.'
        }
        $acl = [Security.AccessControl.DirectorySecurity]::new()
        $acl.SetAccessRuleProtection($true, $false)
        $acl.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
        foreach ($sid in $trustedSids) {
            $rule = [Security.AccessControl.FileSystemAccessRule]::new(
                [Security.Principal.SecurityIdentifier]::new($sid), 'FullControl',
                'ContainerInherit, ObjectInherit', 'None', 'Allow')
            $acl.AddAccessRule($rule)
        }
        # Supply the DACL to the create call rather than opening a window with
        # the inherited ProgramData permissions before a separate ACL update.
        [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($RunRoot), $acl)
        Assert-ProtectedRoot $RunRoot
        $file = [IO.FileStream]::new($receipt, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
        try {
            $bytes = [Text.Encoding]::ASCII.GetBytes($ownerToken)
            $file.Write($bytes, 0, $bytes.Length)
            $file.Flush($true)
        } finally { $file.Dispose() }
        try {
            $null = [IO.Directory]::CreateDirectory((Join-Path $RunRoot 'tmp'))
        } catch {
            # No canary has started; undo just the scope whose receipt we wrote.
            [IO.Directory]::Delete($RunRoot, $true)
            throw
        }
        $RunRoot
        return
    }
    if (-not $ValidateOnly -and $null -eq (Get-PathAttributes $RunRoot)) {
        if (@(Get-ScopedServiceNames).Count -or (Test-Path -LiteralPath $rendererKey)) {
            throw 'Run root missing with resources present.'
        }
        return
    }
    Assert-ProtectedRoot $RunRoot
    Assert-PlainTree $RunRoot
    if ([IO.File]::ReadAllText($receipt) -cne $ownerToken) { throw 'Run ownership does not match.' }
    if ($ValidateOnly) {
        Assert-PlainDirectory (Join-Path $RunRoot 'tmp')
        return
    }
    $ledger = Join-Path $RunRoot 'services.txt'
    $names = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    if ($null -ne (Get-PathAttributes $ledger)) {
        foreach ($name in [IO.File]::ReadLines($ledger)) {
            if ($name -cnotmatch "^$prefix-[0-9a-f]{32}\z") { throw 'Invalid service ledger entry.' }
            $null = $names.Add($name)
        }
    }
    foreach ($name in Get-ScopedServiceNames) {
        if (-not $names.Contains($name)) { throw 'Service missing from ledger.' }
    }
    $allowedExecutables = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($exe in 'kanade-agent.exe', 'kanade-backend.exe') {
        $null = $allowedExecutables.Add((Join-Path $RunRoot "bin\$exe"))
    }
    # Validate the entire ledger before sending any SCM mutating request.
    foreach ($name in $names) { $null = Get-OwnedService $name }
    foreach ($name in $names) { Remove-OwnedService $name }
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    while (@(Get-ScopedServiceNames).Count) {
        if ($deadline.Elapsed.TotalSeconds -ge 10) { throw 'SCM deletion timed out.' }
        Start-Sleep -Milliseconds 200
    }
    Assert-PlainTree $RunRoot
    if (Test-Path -LiteralPath $rendererKey) { Remove-Item -LiteralPath $rendererKey -Recurse }
    [IO.Directory]::Delete($RunRoot, $true)
} catch {
    # Native paths, SCM command lines and fixture content must not reach CI logs.
    if ($Provision -or $ValidateOnly) { throw 'Gate 4 failed: stage=prepare_workspace reason=operation_failed' }
    throw 'Gate 4 failed: stage=cleanup reason=cleanup_failed'
}
