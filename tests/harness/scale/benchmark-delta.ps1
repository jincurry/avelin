#requires -Version 7.2
<# Compare trusted Windows Release kits. Exercise CLI publication, byte-exact
   reconstruction and silent deployment. The current-user fixture creates no
   shortcuts, uses a unique registration, and uninstalls after verification.
   Use -BaselineDelta when both kits support P002 and delta reconstruction.
   -SmallFiles adds unchanged files to the five standard payload entries. #>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Before,
    [Parameter(Mandatory)][string]$After,
    [Parameter(Mandatory)][string]$Sample,
    [Parameter(Mandatory)][string]$OutputRoot,
    [ValidateRange(1,10)][int]$Repeats = 1,
    [ValidateRange(1,64)][int]$MiB = 16,
    [switch]$BaselineDelta,
    [ValidateRange(0,9995)][int]$SmallFiles = 0
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tools = @{before = [IO.Path]::GetFullPath($Before); after = [IO.Path]::GetFullPath($After)}
$operationTimeout = if ($SmallFiles) { 1800 } else { 180 }
. (Join-Path $PSScriptRoot '../run-rust-maintenance.ps1') -FunctionsOnly -OutputRoot $OutputRoot -Sample $Sample -Runtime (Join-Path $tools.after 'avelin-app.exe') -Cli (Join-Path $tools.after 'avelin-cli.exe') -RustWorker (Join-Path $tools.after 'avelin-engine.exe') -TimeoutSeconds $operationTimeout
. (Join-Path $PSScriptRoot 'M0.Performance.ps1')

function Measure-FixtureStep([string]$Program, [string[]]$Parameters, [string]$Step, [switch]$PassThru) {
    $p = @{
        Executable = $Program
        Arguments = $Parameters
        WorkingDirectory = $script:CaseRoot
        Environment = @{LOCALAPPDATA = $script:LocalRoot; TEMP = $script:TempRoot; TMP = $script:TempRoot}
        OutputPrefix = Join-Path $script:CaseRoot $Step
        SampleIntervalMs = 50
        TimeoutSeconds = [Math]::Max(300, $operationTimeout)
    }
    $s = Invoke-M0MeasuredProcess @p
    Require ($s.status -ceq 'EXITED' -and $s.exit_code -eq 0) "Failed $Step under $script:CaseRoot"
    $script:row.steps[$Step] = @{
        ms = [math]::Round($s.root_process_lifetime_ms, 2)
        peak_bytes = $s.sampled_peak_family_working_set_bytes
        cpu_ms = $s.observed_family_cpu_time_ms
    }
    if ($PassThru) { return $s }
}

function Get-BackendStartDelay([object]$Observation, [int]$BackendPid) {
    $setup = @($Observation.observed_processes | Where-Object {
        $_.pid -eq $Observation.pid -and $_.process_identity -ceq $Observation.root_process_identity -and $_.terminal_verified
    })
    $worker = @($Observation.observed_processes | Where-Object { $_.pid -eq $BackendPid -and $_.terminal_verified })
    # A brief process may fall between samples. Never substitute zero, a
    # polling timestamp or another process when the identity is ambiguous.
    if ($setup.Count -ne 1 -or $worker.Count -ne 1 -or $BackendPid -eq $Observation.pid) { return $null }
    $ticks = $worker[0].start_ticks - $setup[0].start_ticks
    if ($ticks -lt 0 -or $worker[0].start_ticks -gt $setup[0].exit_ticks) { return $null }
    return [math]::Round($ticks / [TimeSpan]::TicksPerMillisecond, 2)
}

function New-MixedSetup([string]$Version) {
    $setup = Join-Path $script:CaseRoot "$Version.exe"
    $config = Join-Path $script:CaseRoot "$Version.toml"
    WriteNew $config @"
schema_version = 1
[app]
id = "$script:AppId"
name = "Avelin delta fixture"
version = "$Version"
entry = "app.exe"
[payload]
directory = "payload"
[install]
directory_name = "AvelinDeltaFixture"
desktop_shortcut = false
start_menu_shortcut = false
"@
    Measure-FixtureStep $script:CliBinary @('build','--config',$config,'--output',$setup,'--runtime',$script:RuntimeBinary,'--rust-worker',$script:WorkerBinary) "build-$Version"
    $manifest = Json ([IO.Path]::ChangeExtension($setup,'manifest.json'))
    Require ($manifest.app_id -ceq $script:AppId -and $manifest.app_version -ceq $Version) 'Manifest identity differs'
    Require (@($manifest.files).Count -eq 5 + $SmallFiles) 'Unexpected payload file count'
    foreach ($file in $manifest.files) {
        Require ((Hash (Inside (Join-Path $script:CaseRoot "payload/$($file.path)") $script:CaseRoot)) -ceq $file.sha256) 'Bad source digest'
    }
    @{ Setup=$setup; Manifest=$manifest }
}

$results = [ordered]@{ samples=@(); mib=$MiB; small_files=$SmallFiles; repeats=$Repeats; baseline_delta=[bool]$BaselineDelta; sample_sha256=Hash $script:SampleBinary }
for ($iteration=0; $iteration -lt $Repeats; $iteration++) {
    $order = if ($iteration % 2 -eq 0) { 'before','after' } else { 'after','before' }
    foreach ($variant in $order) {
        $useDelta = $BaselineDelta -or $variant -ceq 'after'
        $script:RuntimeBinary = Join-Path $tools[$variant] 'avelin-app.exe'
        $script:WorkerBinary = Join-Path $tools[$variant] 'avelin-engine.exe'
        $script:CliBinary = Join-Path $tools[$variant] 'avelin-cli.exe'
        NewCase "$iteration-$variant"
        $script:row = [ordered]@{ variant=$variant; iteration=$iteration; steps=@{}; cli_sha256=Hash $script:CliBinary; worker_sha256=Hash $script:WorkerBinary; runtime_sha256=Hash $script:RuntimeBinary }
        $payload = Join-Path $script:CaseRoot 'payload'
        $null = [IO.Directory]::CreateDirectory($payload)
        [IO.File]::Copy($script:SampleBinary,(Join-Path $payload 'app.exe'))
        # Distinct 64-byte files span multiple subdirectories to exercise
        # parallel upgrade inspection while keeping chunk deduplication fixed.
        for ($i = 0; $i -lt $SmallFiles; $i++) {
            if ($i % 100 -eq 0) {
                $group = Join-Path $payload ('small/{0:d2}' -f [int][Math]::Floor($i / 100))
                $null = [IO.Directory]::CreateDirectory($group)
            }
            $content = ('asset-{0:d4}' -f $i).PadRight(64, '.')
            [IO.File]::WriteAllBytes((Join-Path $group "$i.bin"), $script:Utf8.GetBytes($content))
        }
        $data = [byte[]]::new($MiB * 1MB)
        [IO.File]::WriteAllBytes((Join-Path $payload 'compressible.bin'), $data)
        [Random]::new(1042).NextBytes($data)
        foreach ($name in 'random.bin','duplicate.bin') { [IO.File]::WriteAllBytes((Join-Path $payload $name), $data) }
        [Random]::new(2183).NextBytes($data)
        $changed = Join-Path $payload 'changed.bin'
        [IO.File]::WriteAllBytes($changed,$data)
        $a = New-MixedSetup '1.0.0'
        $data[$data.Length / 2] = $data[$data.Length / 2] -bxor 1
        [IO.File]::WriteAllBytes($changed,$data)
        $b = New-MixedSetup '2.0.0'
        $script:row.setup_bytes = (Get-Item -LiteralPath $b.Setup).Length
        $script:row.setup_sha256 = Hash $b.Setup
        if ($useDelta) {
            $script:row.payload = (Json (Join-Path $script:CaseRoot 'build-2.0.0.stdout.log')).payload
            Require ($script:row.payload.version -eq 2 -and $script:row.payload.deduplicated_bytes -eq $MiB*1MB -and $script:row.payload.raw_blocks -gt 0 -and $script:row.payload.compressed_blocks -gt 0) 'Expected mixed P002 payload'
            $patch = Join-Path $script:CaseRoot 'patch.avdelta'
            $feed = Join-Path $script:CaseRoot 'feed.json'
            $rebuilt = Join-Path $script:CaseRoot 'reconstructed.exe'
            Measure-FixtureStep $script:CliBinary @('update-feed','--setup',$b.Setup,'--setup-url','https://example.org/v2.exe','--output',$feed,'--delta-from',$a.Setup,'--delta-url','https://example.org/patch.avdelta','--delta-output',$patch) 'delta'
            $script:row.patch_bytes = (Get-Item -LiteralPath $patch).Length
            Require ((Json $feed).delta.sha256 -ceq (Hash $patch)) 'Patch digest mismatch'
            Measure-FixtureStep $script:CliBinary @('update-apply','--setup',$a.Setup,'--feed',$feed,'--patch',$patch,'--output',$rebuilt) 'apply'
            Require ((Hash $rebuilt) -ceq $script:row.setup_sha256) 'Reassembled Setup differs'
            $b.Setup = $rebuilt
        }
        $installed = Operation $a 'install' 'install'
        VerifyVersion $a $installed.task_id
        $untouched = Join-Path $script:InstallRoot 'duplicate.bin'
        [IO.File]::SetLastWriteTimeUtc($untouched,[DateTime]::new(2001,2,3,4,5,6,[DateTimeKind]::Utc))
        $stamp = [IO.File]::GetLastWriteTimeUtc($untouched)
        $report = Join-Path $script:CaseRoot 'upgrade.report.json'
        $observation = Measure-FixtureStep $b.Setup @('--silent','--operation','upgrade','--install-dir',$script:InstallRoot,'--report',$report) 'upgrade' -PassThru
        $task = Json $report
        Require ($task.result -ceq 'Succeeded') 'Upgrade failed'
        $script:row.setup_to_backend_ms = Get-BackendStartDelay $observation $task.backend_pid
        if ($task.PSObject.Properties.Name -ccontains 'startup_ms') { $script:row.startup_ms = $task.startup_ms }
        VerifyVersion $b $task.task_id
        if ($useDelta) {
            $expectedBytes = (Get-Item -LiteralPath $script:SampleBinary).Length + 3 * $MiB * 1MB + 64 * $SmallFiles
            Require ($task.upgrade.reused_files -eq 4 + $SmallFiles -and $task.upgrade.reused_bytes -eq $expectedBytes -and $task.upgrade.reused_runtime -and $stamp -eq [IO.File]::GetLastWriteTimeUtc($untouched)) 'Upgrade reuse count, size or file timestamp differs'
            $script:row.reused_files = $task.upgrade.reused_files
            $script:row.reused_runtime = $task.upgrade.reused_runtime
            $script:row.reused_bytes = $task.upgrade.reused_bytes
        }
        $removed = Operation $b 'uninstall' 'uninstall'
        Require ($removed.result -ceq 'Succeeded' -and -not (RegistrySnapshot).exists -and (Hash (Join-Path $script:InstallRoot 'user-sentinel.txt')) -ceq $script:SentinelHash) 'Uninstall did not restore fixture'
        if ($SmallFiles) {
            Require (@([IO.Directory]::GetFileSystemEntries($script:InstallRoot)).Count -eq 1) 'Uninstall left files or directories beside the user sentinel'
        }
        $results.samples += $script:row
        Save (Join-Path $script:RunRoot 'results.json') $results
        Write-Host "$variant $iteration verified"
    }
}
