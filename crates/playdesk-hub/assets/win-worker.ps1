param(
    [Parameter(Mandatory=$true)][string]$HubUrl,
    [Parameter(Mandatory=$true)][string]$Token,
    [string]$WorkerName = "Windows Worker ($env:COMPUTERNAME)",
    [string]$WorkerId = ("win-" + $env:COMPUTERNAME.ToLower()),
    [string]$WorkDir = (Join-Path $env:LOCALAPPDATA "playdesk-worker"),
    [string]$BuildScript = "scripts\windows.ps1"
)
[Console]::OutputEncoding = [Text.UTF8Encoding]::new()
$ErrorActionPreference = "Continue"

New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $WorkDir "target-win"
}

$Headers = @{ Authorization = "Bearer $Token" }

function Send-Heartbeat([string]$Status, $CurrentJob) {
    $os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue
    $cpu = Get-CimInstance Win32_Processor -ErrorAction SilentlyContinue | Select-Object -First 1
    $driveName = (Split-Path -Qualifier $WorkDir).TrimEnd(":")
    $drv = Get-PSDrive $driveName -ErrorAction SilentlyContinue
    $rustv = (& rustc --version 2>$null)
    $memTotal = if ($os) { [math]::Round($os.TotalVisibleMemorySize / 1MB, 1) } else { $null }
    $memUsed = if ($os) { [math]::Round(($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / 1MB, 1) } else { $null }
    $diskFree = if ($drv) { [math]::Round($drv.Free / 1GB, 1) } else { $null }
    $body = @{
        id = $WorkerId
        name = $WorkerName
        os = "windows"
        arch = if ([Environment]::Is64BitOperatingSystem) { "x86_64" } else { "x86" }
        hostname = $env:COMPUTERNAME
        capabilities = @("windows")
        status = $Status
        current_job = $CurrentJob
        telemetry = @{
            os_version = if ($os) { $os.Caption } else { "Windows" }
            chip = if ($cpu) { $cpu.Name.Trim() } else { "x86_64" }
            mem_total_gb = $memTotal
            mem_used_gb = $memUsed
            disk_free_gb = $diskFree
            rust_version = if ($rustv) { "$rustv" } else { $null }
        }
    } | ConvertTo-Json -Depth 5 -Compress
    try {
        Invoke-RestMethod -Uri "$HubUrl/api/worker/heartbeat" -Method Post -Headers $Headers `
            -ContentType "application/json; charset=utf-8" `
            -Body ([Text.Encoding]::UTF8.GetBytes($body)) -TimeoutSec 8 | Out-Null
    } catch {}
}

function Send-Log([string]$JobId, [string[]]$Lines, [string]$Summary = $null) {
    $obj = @{ lines = $Lines }
    if ($Summary) { $obj.summary = $Summary }
    $json = $obj | ConvertTo-Json -Depth 4 -Compress
    try {
        Invoke-RestMethod -Uri "$HubUrl/api/worker/jobs/$JobId/log" -Method Post -Headers $Headers `
            -ContentType "application/json; charset=utf-8" `
            -Body ([Text.Encoding]::UTF8.GetBytes($json)) -TimeoutSec 15 | Out-Null
    } catch {}
}

function Quote-WinArg([string]$Arg) {
    if ($Arg -match '[\s"]') {
        return '"' + ($Arg -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
    }
    return $Arg
}

function Invoke-WithHeartbeat([string]$JobId, [string]$Exe, [string[]]$ArgsList, [string]$WorkDirPath) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.Arguments = (($ArgsList | ForEach-Object { Quote-WinArg $_ }) -join " ")
    $psi.WorkingDirectory = $WorkDirPath
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    # Read Handle eagerly so ExitCode is always populated on Windows PowerShell 5.1.
    $null = $proc.Handle

    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $lastHb = Get-Date
    while (-not $proc.WaitForExit(1000)) {
        if (((Get-Date) - $lastHb).TotalSeconds -ge 15) {
            Send-Heartbeat "busy" $JobId
            $lastHb = Get-Date
        }
    }
    $proc.WaitForExit()
    $exitCode = [int]$proc.ExitCode
    $stdoutText = $outTask.GetAwaiter().GetResult()
    $stderrText = $errTask.GetAwaiter().GetResult()
    $allLines = @()
    if ($stdoutText) { $allLines += ($stdoutText -split "`r?`n") }
    if ($stderrText) { $allLines += ($stderrText -split "`r?`n") }
    $allLines = @($allLines | Where-Object { $_ -ne "" })
    if ($allLines.Count -gt 0) {
        Send-Log $JobId ($allLines | Select-Object -Last 200)
    }
    $proc.Dispose()
    return $exitCode
}

function Run-WindowsBuild([string]$JobId) {
    Send-Log $JobId @("==> Syncing source snapshot from hub...") "Downloading source..."
    $tmp = Join-Path $env:TEMP "playdesk-win-$JobId"
    $srcDir = Join-Path $tmp "src"
    $outDir = Join-Path $tmp "out"
    New-Item -ItemType Directory -Force -Path $srcDir, $outDir | Out-Null
    $tgz = Join-Path $tmp "source.tar.gz"
    try {
        Invoke-WebRequest -Uri "$HubUrl/api/source/repo.tar.gz" -Headers $Headers -OutFile $tgz -TimeoutSec 120 -UseBasicParsing
        # -m: files count as changed now. With the hub's times, cargo can take an edited file for an old one
        # (edited during the last build, or the clocks differ) and hand back the previous program
        & tar -xmzf $tgz -C $srcDir
        $env:PLAYDESK_OUT_DIR = $outDir
        $env:PLAYDESK_JOB_ID = $JobId

        $scriptPath = Join-Path $srcDir $BuildScript
        if (Test-Path $scriptPath) {
            Send-Log $JobId @("==> Running repository build script: $BuildScript") "Building Windows target..."
            $rc = Invoke-WithHeartbeat $JobId "powershell" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $scriptPath) $srcDir
        } else {
            Send-Log $JobId @("==> No $BuildScript found; running default 'cargo build --release'") "Running cargo build --release..."
            $rc = Invoke-WithHeartbeat $JobId "cargo" @("build", "--release") $srcDir
            if ($rc -eq 0) {
                Get-ChildItem (Join-Path $env:CARGO_TARGET_DIR "release") -Filter "*.exe" -ErrorAction SilentlyContinue |
                    ForEach-Object { Copy-Item $_.FullName $outDir }
            }
        }

        if ($rc -ne 0) {
            return @{ code = $rc; summary = "Windows build failed (exit $rc)" }
        }

        $uploaded = 0
        Get-ChildItem $outDir -File -ErrorAction SilentlyContinue | ForEach-Object {
            $kind = if ($_.Extension.ToLower() -eq ".png") { "screenshot" } else { "artifact" }
            Send-Log $JobId @("==> Uploading $($_.Name) ($kind)...") "Uploading $($_.Name)..."
            $bytes = [IO.File]::ReadAllBytes($_.FullName)
            $uri = "$HubUrl/api/worker/jobs/$JobId/artifact?name=$([Uri]::EscapeDataString($_.Name))&kind=$kind"
            $res = Invoke-RestMethod -Uri $uri -Method Post -Headers $Headers -ContentType "application/octet-stream" -Body $bytes -TimeoutSec 180
            Send-Log $JobId @("Uploaded: $($res.name) ($($res.size) bytes)")
            $uploaded++
        }
        return @{ code = 0; summary = "Windows build succeeded ($uploaded file(s) uploaded)" }
    } catch {
        Send-Log $JobId @("[win-worker error] $_")
        return @{ code = 1; summary = "Worker error: $_" }
    } finally {
        Remove-Item -Recurse -Force -Path $tmp -ErrorAction SilentlyContinue
    }
}

$lastHb = [DateTime]::MinValue
while ($true) {
    if (((Get-Date) - $lastHb).TotalSeconds -ge 8) {
        Send-Heartbeat "idle" $null
        $lastHb = Get-Date
    }
    try {
        $poll = Invoke-RestMethod -Uri "$HubUrl/api/worker/poll?worker_id=$WorkerId" -Headers $Headers -TimeoutSec 25
        if ($poll -and $poll.job) {
            $jid = $poll.job.id
            Send-Heartbeat "busy" $jid
            $res = Run-WindowsBuild $jid
            $doneBody = @{ exit_code = $res.code; summary = $res.summary } | ConvertTo-Json -Compress
            Invoke-RestMethod -Uri "$HubUrl/api/worker/jobs/$jid/complete" -Method Post -Headers $Headers `
                -ContentType "application/json; charset=utf-8" `
                -Body ([Text.Encoding]::UTF8.GetBytes($doneBody)) -TimeoutSec 15 | Out-Null
            Send-Heartbeat "idle" $null
            $lastHb = Get-Date
        }
    } catch {
        Start-Sleep -Seconds 5
    }
}
