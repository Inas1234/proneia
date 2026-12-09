# Run one open-ended task under both loops (run-ahead, then --baseline) in
# fresh folders, -Runs times, and compare model calls, tokens, cost and time
# from each session log. One run is noisy (the model writes a different file
# every time), so the verdict uses the averages over all runs.
#
#   .\scripts\compare-loops.ps1
#   .\scripts\compare-loops.ps1 -Runs 5
#   .\scripts\compare-loops.ps1 -Model claude-code:sonnet -Prompt "..."
#
# Cost counts every turn's uncached input, cache reads, cache writes and output
# at the -Price* rates (USD per million tokens; defaults: Claude Sonnet 5.5).
#
# Model-written shell commands run auto-approved as you (no sandbox); only the
# working folder is the throwaway directory under -Root.
param(
    [string]$Model = "claude-oauth:sonnet",
    [string]$Prompt = "Build a small browser game website in this folder: one index.html with inline CSS and JavaScript, no external libraries. It should have a start screen, a playable Breakout game (paddle, ball, bricks), score and lives, and a restart button after game over. Finish when index.html exists and the game logic is complete.",
    [string]$Root = "D:\Programing\Test\loop-compare",
    [int]$Runs = 3,
    [double]$PriceInput = 2.0,
    [double]$PriceOutput = 10.0,
    [double]$PriceCacheRead = 0.10,
    [double]$PriceCacheWrite = 2.50,
    # Turn off the parallel `generate` step (writes [agent] generate = false).
    [switch]$NoGenerate
)

$exe = Join-Path $PSScriptRoot "..\target\debug\prometheus.exe"
if (-not (Test-Path $exe)) { throw "Build first: cargo build -p prometheus-cli ($exe not found)" }

function Measure-Arm([string]$arm, [int]$run) {
    $dir = Join-Path $Root $arm
    if (Test-Path $dir) { Remove-Item -Recurse -Force $dir }
    New-Item -ItemType Directory -Force $dir | Out-Null
    if ($NoGenerate) {
        New-Item -ItemType Directory -Force (Join-Path $dir ".prometheus") | Out-Null
        [IO.File]::WriteAllText((Join-Path $dir ".prometheus\config.toml"), "[agent]`ngenerate = false`n")
    }

    $cliArgs = @("-C", $dir, "-p", "--yolo", "--plain", "--model", $Model)
    if ($arm -eq "baseline") { $cliArgs += "--baseline" }
    $cliArgs += $Prompt

    Write-Host ""
    Write-Host "==================== $arm (run $run of $Runs) ====================" -ForegroundColor Yellow
    $sw = [Diagnostics.Stopwatch]::StartNew()
    & $exe @cliArgs | Out-Host
    $sw.Stop()

    $stats = $null
    $u = @{ in = 0; read = 0; write = 0; out = 0 }
    $sessions = Join-Path $dir ".prometheus\sessions"
    if (Test-Path $sessions) {
        $log = Get-ChildItem $sessions -Filter *.jsonl | Sort-Object LastWriteTime | Select-Object -Last 1
        # Keep every run's log for later reading (the folder is reused).
        $keep = Join-Path $Root "logs"
        New-Item -ItemType Directory -Force $keep | Out-Null
        Copy-Item $log.FullName (Join-Path $keep "$arm-$run.jsonl") -Force
        foreach ($line in Get-Content $log.FullName) {
            try { $o = $line | ConvertFrom-Json } catch { continue }
            if ($o.event -eq "stats_updated" -or $o.event -eq "task_finished") { $stats = $o.stats }
            if ($o.event -eq "turn_finished") {
                $u.in += [double]$o.usage.input_tokens
                $u.read += [double]$o.usage.cached_input_tokens
                $u.write += [double]$o.usage.cache_write_tokens
                $u.out += [double]$o.usage.output_tokens
            }
        }
    }
    if ($null -eq $stats) { Write-Warning "$arm : no stats found in the session log" }
    $cost = ($u.in * $PriceInput + $u.read * $PriceCacheRead + $u.write * $PriceCacheWrite + $u.out * $PriceOutput) / 1e6

    [pscustomobject]@{
        run        = $run
        loop       = $arm
        calls      = $stats.turns
        chains     = $stats.chains
        surprises  = $stats.surprise_chains
        steps      = $stats.steps_run
        in_tokens  = $u.in
        cache_read = $u.read
        cache_write = $u.write
        out_tokens = $u.out
        cost_usd   = [math]::Round($cost, 4)
        seconds    = [math]::Round($sw.Elapsed.TotalSeconds, 1)
        index_html = Test-Path (Join-Path $dir "index.html")
    }
}

$rows = @()
for ($run = 1; $run -le $Runs; $run++) {
    foreach ($arm in @("run-ahead", "baseline")) { $rows += Measure-Arm $arm $run }
}

Write-Host ""
$rows | Format-Table -AutoSize | Out-String -Width 400 | Write-Host

$failed = @($rows | Where-Object { $null -eq $_.calls -or $_.calls -eq 0 })
if ($failed.Count -gt 0) {
    Write-Host ("No comparison: {0} run(s) have no model calls in their session log (see the on-screen output above)." -f $failed.Count)
} else {
    $mean = {
        param($arm, $field)
        ($rows | Where-Object { $_.loop -eq $arm } | Measure-Object -Property $field -Average).Average
    }
    $pct = { param($a, $b) if ($b -gt 0) { "{0:+0;-0}%" -f (100 * ($a - $b) / $b) } else { "n/a" } }
    $fields = @("calls", "out_tokens", "cost_usd", "seconds")
    $avg = foreach ($arm in @("run-ahead", "baseline")) {
        $o = [ordered]@{ loop = "$arm (mean of $Runs)" }
        foreach ($f in $fields) { $o[$f] = [math]::Round((& $mean $arm $f), 4) }
        [pscustomobject]$o
    }
    $avg | Format-Table -AutoSize | Out-String -Width 400 | Write-Host
    $ra = $avg[0]; $bl = $avg[1]
    Write-Host ("run-ahead vs baseline (means):  calls {0}   output tokens {1}   cost {2}   time {3}" -f `
        (& $pct $ra.calls $bl.calls), (& $pct $ra.out_tokens $bl.out_tokens), (& $pct $ra.cost_usd $bl.cost_usd), (& $pct $ra.seconds $bl.seconds))
}
Write-Host "Open the last run's games: $Root\run-ahead\index.html  and  $Root\baseline\index.html"
