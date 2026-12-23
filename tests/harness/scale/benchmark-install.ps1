#requires -Version 7.2
<# Real current-user comparison. Use trusted local Release binaries only.
   The same CLI packages both pairs. Products have unique IDs, no shortcuts,
   a private installation root and a user sentinel. The normal uninstaller
   removes the registration after each successful install. Retain all evidence. #>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Before,
    [Parameter(Mandatory)][string]$After,
    [Parameter(Mandatory)][string]$Sample,
    [Parameter(Mandatory)][string]$OutputRoot,
    [switch]$LegacyPayload,
    [ValidateRange(1, 10)][int]$Repeats = 3,
    [ValidateRange(2, 10000)][int]$Files = 64,
    [ValidateRange(1, 256)][int]$MiB = 128
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tools = @{before = [IO.Path]::GetFullPath($Before); after = [IO.Path]::GetFullPath($After)}
. (Join-Path $PSScriptRoot '../run-rust-maintenance.ps1') -FunctionsOnly -OutputRoot $OutputRoot -Sample $Sample -Runtime (Join-Path $tools.after 'avelin-app.exe') -Cli (Join-Path $tools.after 'avelin-cli.exe') -RustWorker (Join-Path $tools.after 'avelin-engine.exe')
. (Join-Path $PSScriptRoot 'M0.Performance.ps1')

function Measure-Deployment([string]$Mode, [string]$Setup, [string]$Variant, [int]$Iteration) {
    $reportPath = Join-Path $script:CaseRoot "$Mode.report.json"
    $program = $Setup
    $arguments = @('--silent', '--operation', $Mode, '--install-dir', $script:InstallRoot, '--report', $reportPath)
    if ($Mode -ceq 'uninstall') {
        $program = $script:RuntimeBinary
        $arguments += @(UninstallArguments)
    }
    $options = @{
        Executable = $program
        Arguments = $arguments
        WorkingDirectory = $script:CaseRoot
        Environment = @{LOCALAPPDATA = $script:LocalRoot; TEMP = $script:TempRoot; TMP = $script:TempRoot}
        OutputPrefix = Join-Path $script:CaseRoot "observe-$Mode"
        SampleIntervalMs = 50
        TimeoutSeconds = 600
    }
    $sampled = Invoke-M0MeasuredProcess @options
    Require ($sampled.status -ceq 'EXITED' -and $sampled.exit_code -eq 0) "$Mode did not finish successfully. Inspect $script:CaseRoot"
    $task = Json $reportPath
    Require ($task.result -ceq 'Succeeded' -and $task.operation -ceq $Mode -and (SamePath $task.install_dir $script:InstallRoot)) "Unexpected $Mode result"
    $workers = @($sampled.observed_processes | Where-Object { $_.pid -eq $task.backend_pid -and $_.terminal_verified })
    [ordered]@{
        tool = $Variant
        iteration = $Iteration
        mode = $Mode
        ms = [Math]::Round($sampled.root_process_lifetime_ms, 2)
        backend_observed = ($workers.Count -eq 1)
        peak_bytes = $sampled.sampled_peak_family_working_set_bytes
        private_bytes = $sampled.sampled_peak_family_private_bytes
        cpu_ms = $sampled.observed_family_cpu_time_ms
        events = @($task.events).Count
        samples = $sampled.sample_count
    }
}

$results = [ordered]@{
    files = $Files
    large_mib = $MiB
    repeats = $Repeats
    tools = @{}
    cli_sha256 = Hash $script:CliBinary
    sample_sha256 = Hash $script:SampleBinary
    samples = @()
}
foreach ($variant in @('before','after')) {
    $results.tools[$variant] = @{
        runtime = Hash (Join-Path $tools[$variant] 'avelin-app.exe')
        worker = Hash (Join-Path $tools[$variant] 'avelin-engine.exe')
    }
}
Require ($results.tools.before.runtime -ne $results.tools.after.runtime -or $results.tools.before.worker -ne $results.tools.after.worker) 'Identical runtime and engine pairs'
$fixtureRoot = Join-Path $script:RunRoot 'fixture'
$null = & (Join-Path $PSScriptRoot 'New-M0ScaleFixture.ps1') -OutputRoot $fixtureRoot -EntryPath $script:SampleBinary -TotalFiles $Files -LargeFileMiB $MiB
$payload = Join-Path $fixtureRoot 'payload'
$inventory = @(Json (Join-Path $fixtureRoot 'inventory.json'))
$results.inventory_sha256 = Hash (Join-Path $fixtureRoot 'inventory.json')
for ($iteration = 0; $iteration -lt $Repeats; $iteration++) {
    $order = if ($iteration % 2 -eq 0) { 'before','after' } else { 'after','before' }
    foreach ($variant in $order) {
        $script:RuntimeBinary = Join-Path $tools[$variant] 'avelin-app.exe'
        $script:WorkerBinary = Join-Path $tools[$variant] 'avelin-engine.exe'
        NewCase "$iteration-$variant"
        $config = Join-Path $script:CaseRoot 'avelin.toml'
        WriteNew $config @"
schema_version = 1
[app]
id = "$($script:AppId)"
name = "Avelin performance fixture"
version = "1.0.0"
entry = "entry.exe"
[payload]
directory = '../fixture/payload'
[install]
directory_name = "AvelinBench"
desktop_shortcut = false
start_menu_shortcut = false
"@
        $setup = Join-Path $script:CaseRoot 'Setup.exe'
        $buildArgs = @('build','--config',$config,'--output',$setup,'--runtime',$script:RuntimeBinary,'--rust-worker',$script:WorkerBinary)
        if ($LegacyPayload) { $buildArgs += '--legacy-payload' }
        InvokeFixtureProcess $script:CliBinary $buildArgs 'build'
        $manifest = Json (Join-Path $script:CaseRoot 'Setup.manifest.json')
        Require ($manifest.app_id -ceq $script:AppId -and $manifest.files.Count -eq $Files) 'Unexpected package identity or count'
        $installed = Measure-Deployment 'install' $setup $variant $iteration
        VerifyVersion @{Manifest = $manifest}
        foreach ($file in $inventory) {
            $path = Inside (Join-Path $script:InstallRoot $file.path) $script:InstallRoot
            Require ((Hash $path) -ceq $file.sha256) 'Installed content differs from independent inventory'
        }
        $removed = Measure-Deployment 'uninstall' $setup $variant $iteration
        Require (-not (RegistrySnapshot).exists -and (Hash (Join-Path $script:InstallRoot 'user-sentinel.txt')) -ceq $script:SentinelHash) 'Uninstall changed user data or retained registration'
        foreach ($file in $inventory) {
            Require (-not (Test-Path -LiteralPath (Join-Path $script:InstallRoot $file.path))) 'Owned payload remained'
        }
        $results.samples += @($installed, $removed)
        Save (Join-Path $script:RunRoot 'results.json') $results
        Write-Output ($results.samples[-2..-1] | ConvertTo-Json -Compress)
    }
}
