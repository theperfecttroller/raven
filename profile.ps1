# Read-only sampling of a running Raven and its FFmpeg children. No screen capture.
param(
    [ValidateRange(2, 600)][int]$Samples = 15,
    [ValidateRange(1, 60)][int]$IntervalSeconds = 2,
    [int]$RavenId = 0
)
$ErrorActionPreference = 'Stop'
$raven = @(Get-Process -Name raven | Where-Object { !$RavenId -or $_.Id -eq $RavenId })
if ($raven.Count -ne 1) { throw 'Select one running Raven with -RavenId.' }
$root = $raven[0].Id
$clock = [Diagnostics.Stopwatch]::StartNew()
$history = @{}
for ($i = 0; $i -lt $Samples; $i++) {
    if ($i) { Start-Sleep -Seconds $IntervalSeconds }
    $processes = Get-CimInstance Win32_Process -Filter "ProcessId=$root OR (ParentProcessId=$root AND Name='ffmpeg.exe')" -Property Name,ProcessId,CreationDate,WorkingSetSize,KernelModeTime,UserModeTime,WriteTransferCount
    $t = $clock.Elapsed.TotalSeconds
    if ($processes.ProcessId -notcontains $root) { throw 'Raven exited during profiling.' }
    $gpu = Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -Filter "Name LIKE '%engtype_VideoEncode%'" -ErrorAction SilentlyContinue
    foreach ($p in $processes) {
        $key = "$($p.ProcessId)-$($p.CreationDate.Ticks)"
        $enc = @($gpu | Where-Object { $_.Name -like "pid_$($p.ProcessId)_*" })
        $sample = [pscustomobject]@{
            Time = $t
            Process = "$($p.Name) $($p.ProcessId)"
            CPU = ($p.KernelModeTime + $p.UserModeTime) / 1e7
            Memory = $p.WorkingSetSize / 1MB
            Writes = $p.WriteTransferCount / 1MB
            Encode = if ($enc.Count) { ($enc | Measure-Object UtilizationPercentage -Maximum).Maximum }
        }
        if (!$history.ContainsKey($key)) { $history[$key] = [Collections.Generic.List[object]]::new() }
        $history[$key].Add($sample)
    }
}
foreach ($series in $history.Values) {
    if ($series.Count -lt 2) { continue }
    $elapsed = $series[-1].Time - $series[0].Time
    $mem = $series | Measure-Object Memory -Average -Maximum
    $gpuSamples = @($series | Where-Object { $null -ne $_.Encode })
    # WriteTransferCount includes pipes and other I/O. It does not measure SSD wear.
    [pscustomobject]@{
        Process = $series[0].Process
        Seconds = [math]::Round($elapsed, 1)
        CPUPercent = [math]::Round(100 * ($series[-1].CPU - $series[0].CPU) / $elapsed / [Environment]::ProcessorCount, 2)
        AvgMiB = [math]::Round($mem.Average, 1)
        PeakMiB = [math]::Round($mem.Maximum, 1)
        WriteMiBPerSec = [math]::Round(($series[-1].Writes - $series[0].Writes) / $elapsed, 2)
        EncodePercent = if ($gpuSamples.Count) { [math]::Round(($gpuSamples | Measure-Object Encode -Average).Average, 1) }
    }
}
