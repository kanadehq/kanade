# Share diagnostic state with the helpers without touching the caller's script scope.
$installReport = @{stage='platform'; seq=0; uploadFailed=$false; localLogged=$false; errorKind='command_failed'; phaseLines=0}
$code = 0
$tmp = $null
function Report-Install([string]$outcome, [int]$exitCode) {
    $installReport.seq++
    $event = @{seq=$installReport.seq; stage=$installReport.stage; outcome=$outcome; exit_code=$exitCode}
    if ($outcome -eq 'failed') {
        $event.error_kind = $installReport.errorKind
        if ($installReport.stage -eq 'connection_check') {
            try {
                $diagnostic = Get-Content -LiteralPath (Join-Path $tmp 'install-diagnostic') -TotalCount 1 -ErrorAction Stop
                if ($diagnostic -cmatch '^(invalid_agent_config|invalid_broker_address|credential_configuration|broker_auth_rejected|broker_loopback|broker_timeout|broker_dns|broker_connection_refused|broker_tls|broker_transport|broker_protocol|check_launch_failed|check_no_diagnostic)$') {
                    $event.diagnostic = $Matches[1]
                }
            } catch { }
        }
    }
    $body = $event | ConvertTo-Json -Compress
    $installReport.localLogged = $false
    try {
        if ($tmp -and (Test-Path -LiteralPath $tmp)) {
            Add-Content -LiteralPath (Join-Path $tmp 'progress.jsonl') -Value $body -ErrorAction Stop
            $installReport.localLogged = $true
        }
    } catch { }
    if (!$installReport.localLogged -and $outcome -ne 'progress') { Write-Host "Safe final event: $body" }
    if ('@@KEY@@' -eq '') { $installReport.uploadFailed = $true; return }
    try {
        Invoke-WebRequest -UseBasicParsing -Uri @@URL@@ -Method Post -Headers @{'X-Install-Key'='@@KEY@@'} -ContentType 'application/json' -Body $body -TimeoutSec 3 | Out-Null
    } catch { $installReport.uploadFailed = $true }
}
if ('@@KEY@@' -eq '') { Write-Host 'Backend installation logging unavailable; diagnostics remain local.' }
Write-Host 'Installation attempt @@ID@@'
Report-Install progress 0
function Read-InstallStage {
    try {
        $lines = (Get-Content -LiteralPath (Join-Path $tmp 'install-stage') -Raw -ErrorAction Stop).Replace("`r", '').Split("`n")
        # The final split element may still be an incomplete child write.
        while ($installReport.phaseLines -lt $lines.Length - 1) {
            $next = $lines[$installReport.phaseLines]
            $installReport.phaseLines++
            if ($next -in @('placement', 'service_start', 'connection_check')) {
                $installReport.stage = $next
                Report-Install progress 0
            }
        }
    } catch { }
}
function Wait-Install($process) {
    while (!$process.HasExited) {
        Read-InstallStage
        Start-Sleep -Milliseconds 500
        $process.Refresh()
    }
    $process.WaitForExit()
    Read-InstallStage
}

function Read-InstallErrorKind {
    try {
        $kind = Get-Content -LiteralPath (Join-Path $tmp 'install-error-kind') -Tail 1 -ErrorAction Stop
        foreach ($allowedKind in @('permission_denied','file_not_found','invalid_archive','io_error','service_error','elevation_cancelled','http_error','command_failed','configuration_error','authentication_failed','connection_failed')) {
            if ($kind -eq $allowedKind) {
                # Get-Content strings carry provider metadata. Windows PowerShell
                # serializes it, so retain only the matching literal from this list.
                $installReport.errorKind = $allowedKind
                break
            }
        }
    } catch { }
}
