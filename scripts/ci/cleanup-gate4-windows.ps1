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
    [switch]$ValidateOnly,
    [Parameter(ParameterSetName = 'Cleanup')]
    [switch]$AfterProvisionFailure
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

function Assert-PlainFile([string]$Path) {
    $attributes = Get-PathAttributes $Path
    if ($null -eq $attributes -or
        ($attributes -band ([IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint))) {
        throw 'Expected a regular file.'
    }
}

function Assert-PlainTree([string]$Path, $CachePaths = $null, $PrivateCaches = $null) {
    # Do not ask a recursive provider to enumerate or delete an unchecked junction.
    foreach ($entry in [IO.DirectoryInfo]::new($Path).EnumerateFileSystemInfos()) {
        $attributes = $entry.Attributes
        if ($attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'Reparse point in run root.'
        }
        if ($attributes -band [IO.FileAttributes]::Directory) {
            if ($null -ne $CachePaths -and $CachePaths.Contains($entry.FullName)) {
                if (-not ('Gate4CacheAccess' -as [type])) {
                    Add-Type -Path (Join-Path $PSScriptRoot 'cleanup-gate4-windows-cache.cs')
                }
                if ([Gate4CacheAccess]::IsSystemOnly($entry.FullName)) {
                    $PrivateCaches.Add($entry.FullName)
                    continue
                }
            }
            Assert-PlainTree $entry.FullName $CachePaths $PrivateCaches
        }
    }
}

function Assert-ProvisioningDirectory([string]$Path) {
    Assert-ProtectedRoot $Path
    Assert-PlainTree $Path
    # A scope not yet handed to a canary may only contain its receipt and
    # empty scratch directory. Never remove a service or an arbitrary tree here.
    foreach ($entry in [IO.DirectoryInfo]::new($Path).EnumerateFileSystemInfos()) {
        if ($entry.Name -ceq 'owner.txt' -and $entry -is [IO.FileInfo]) { continue }
        if ($entry.Name -ceq 'tmp' -and $entry -is [IO.DirectoryInfo] -and
            -not @($entry.EnumerateFileSystemInfos()).Count) { continue }
        throw 'Unexpected contents in provisioning directory.'
    }
}

function Remove-ProvisioningDirectory([string]$Path) {
    if ($null -eq (Get-PathAttributes $Path)) { return }
    Assert-ProvisioningDirectory $Path
    $tmp = Join-Path $Path 'tmp'
    if ([IO.Directory]::Exists($tmp)) { [IO.Directory]::Delete($tmp) }
    [IO.File]::Delete((Join-Path $Path 'owner.txt'))
    [IO.Directory]::Delete($Path)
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
    $process = $null
    try {
        while ($deadline.Elapsed.TotalMilliseconds -lt 35000) {
            $service = Get-OwnedService $Name
            if ($null -eq $service) { return }
            if ($null -eq $process -and $service.ProcessId) {
                try {
                    $process = [Diagnostics.Process]::GetProcessById($service.ProcessId)
                    # Subscribe before Stop. SCM clears the PID at Stopped, which
                    # the Backend reports before dropping its runtime.
                    $process.EnableRaisingEvents = $true
                } catch [ArgumentException] {
                    # The PID disappeared between the SCM query and opening it.
                    if ($null -ne $process) { $process.Dispose(); $process = $null }
                }
            }
            switch ($service.State) {
                'Stopped' {
                    if ($null -ne $process -and
                        -not $process.WaitForExit([Math]::Max(0, 35000 - $deadline.ElapsedMilliseconds))) {
                        throw 'Stopped service process did not exit.'
                    }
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
    } finally {
        if ($null -ne $process) { $process.Dispose() }
    }
}

$check = 'scope'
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
    # The independent cleaner knows this private name before any directory
    # exists. Only the fully provisioned directory is renamed to the run root.
    $staging = Join-Path $programData "$prefix-staging-$ownerToken"
    $attempt = $env:KANADE_GATE4_WINDOWS_ATTEMPT
    if ($attempt -cnotmatch '^[0-9a-f]{32}\z') { throw 'Missing or invalid provisioning identity.' }
    $claim = "$staging-claim-$attempt"

    $trustedSids = @('S-1-5-18', 'S-1-5-32-544') # SYSTEM and built-in Administrators
    $trustedOwners = $trustedSids
    # Same per-run key as the installer ACL renderer in nats-users.Tests.ps1.
    $rendererKey = "HKCU:\SOFTWARE\$prefix-nats-render"
    if ($Provision) {
        if ($null -ne (Get-PathAttributes $RunRoot) -or $null -ne (Get-PathAttributes $staging) -or
            $null -ne (Get-PathAttributes $claim) -or
            @(Get-ScopedServiceNames).Count -or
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
        # Only this invocation's claim authorizes cleanup of incomplete staging.
        # Record it after checking for a collision and before creating staging.
        [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($claim), $acl)
        Assert-ProtectedRoot $claim
        [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($staging), $acl)
        Assert-ProtectedRoot $staging
        $file = [IO.FileStream]::new((Join-Path $staging 'owner.txt'),
            [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
        try {
            $bytes = [Text.Encoding]::ASCII.GetBytes($ownerToken)
            $file.Write($bytes, 0, $bytes.Length)
            $file.Flush($true)
        } finally { $file.Dispose() }
        $null = [IO.Directory]::CreateDirectory((Join-Path $staging 'tmp'))
        [IO.Directory]::Move($staging, $RunRoot)
        $RunRoot
        return
    }
    $check = 'provisioning_claim'
    $claimed = -not $ValidateOnly -and $null -ne (Get-PathAttributes $claim)
    if ($claimed) {
        Assert-ProtectedRoot $claim
        Remove-ProvisioningDirectory $staging
    }
    if ($AfterProvisionFailure) {
        # A pre-existing root can be why provisioning failed. Only collect a
        # published root if the move completed and our full receipt is present.
        if (-not $claimed) { return }
        if ($null -ne (Get-PathAttributes $RunRoot)) {
            Assert-ProtectedRoot $RunRoot
            Assert-PlainTree $RunRoot
            if ([IO.File]::Exists($receipt) -and [IO.File]::ReadAllText($receipt) -ceq $ownerToken) {
                Assert-ProvisioningDirectory $RunRoot
                # Keep the receipt intact at the live name until the move succeeds.
                [IO.Directory]::Move($RunRoot, $staging)
                Remove-ProvisioningDirectory $staging
            }
        }
        [IO.Directory]::Delete($claim)
        return
    }
    if (-not $ValidateOnly -and $null -eq (Get-PathAttributes $RunRoot)) {
        if (@(Get-ScopedServiceNames).Count -or (Test-Path -LiteralPath $rendererKey)) {
            throw 'Run root missing with resources present.'
        }
        if ($claimed) { [IO.Directory]::Delete($claim) }
        return
    }
    $check = 'root_acl'
    Assert-ProtectedRoot $RunRoot
    $check = 'owner_receipt'
    Assert-PlainFile $receipt
    if ([IO.File]::ReadAllText($receipt) -cne $ownerToken) { throw 'Run ownership does not match.' }
    if ($ValidateOnly) {
        Assert-PlainTree $RunRoot
        Assert-PlainDirectory (Join-Path $RunRoot 'tmp')
        return
    }
    $check = 'service_ledger'
    $ledger = Join-Path $RunRoot 'services.txt'
    $names = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    $cachePaths = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    if ($null -ne (Get-PathAttributes $ledger)) {
        Assert-PlainFile $ledger
        foreach ($line in [IO.File]::ReadAllLines($ledger)) {
            if ($line -cnotmatch "^($prefix-[0-9a-f]{32})(?:`t(tmp\\gate4-agent-[A-Za-z0-9]{6}\\data\\client_cache))?\z") {
                throw 'Invalid service ledger entry.'
            }
            $null = $names.Add($Matches[1])
            if ($Matches[2]) { $null = $cachePaths.Add((Join-Path $RunRoot $Matches[2])) }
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
    $check = 'service_identity'
    foreach ($name in $names) { $null = Get-OwnedService $name }
    $privateCaches = [Collections.Generic.List[string]]::new()
    $check = 'root_tree'
    Assert-PlainTree $RunRoot $cachePaths $privateCaches
    $check = 'service_removal'
    foreach ($name in $names) { Remove-OwnedService $name }
    $check = 'service_registry'
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    while (@(Get-ScopedServiceNames).Count) {
        if ($deadline.Elapsed.TotalSeconds -ge 10) { throw 'SCM deletion timed out.' }
        Start-Sleep -Milliseconds 200
    }
    $check = 'root_tree'
    $privateCaches.Clear()
    Assert-PlainTree $RunRoot $cachePaths $privateCaches
    $check = 'agent_cache'
    foreach ($cache in $privateCaches) { [Gate4CacheAccess]::RestoreCleanupAccess($cache) }
    $check = 'root_tree'
    Assert-PlainTree $RunRoot
    $check = 'renderer_registry'
    if (Test-Path -LiteralPath $rendererKey) { Remove-Item -LiteralPath $rendererKey -Recurse }
    $check = 'root_removal'
    [IO.Directory]::Delete($RunRoot, $true)
    $check = 'claim_removal'
    if ($claimed) { [IO.Directory]::Delete($claim) }
} catch {
    # Native paths, SCM command lines and fixture content must not reach CI logs.
    if ($Provision -or $ValidateOnly) { throw 'Gate 4 failed: stage=prepare_workspace reason=operation_failed' }
    $cause = $_.Exception.GetBaseException()
    $detail = 'Gate 4 cleanup detail: check={0} hresult={1:X8}' -f $check, $cause.HResult
    if ($cause -is [ComponentModel.Win32Exception]) {
        $detail += ' win32_error={0}' -f $cause.NativeErrorCode
    }
    Write-Host $detail
    throw 'Gate 4 failed: stage=cleanup reason=cleanup_failed'
}
