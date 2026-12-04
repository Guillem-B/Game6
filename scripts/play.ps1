# Starts the title with the settings this fork is played with (README.md, "How to run it").
#   scripts\play.ps1 -Exe <path of your own copy's executable>
# -Safe         without the newer, faster ways (the first thing to try when something is wrong)
# -RayTracing   the title's own ray-traced indirect light: lit interiors, about a third slower
# -Fsr4K        PC FidelityFX 4.1.2 at 3840x2160 (quality, balanced or performance)
# -Tuned        validated Etapas 1-11 settings (RDNA 4 memory trims, ports, ambient specular, panel, skip intro)
# -SkipIntro    presses Enter every 2 s from 8 s to 40 s (VICTORY_KEYS) to skip the intro
# -Build        target\diag (the default, the build all measurements are of) or target\release
# -Tag          optional label appended to run-*.log, summary-*.txt and metrics-*.csv filenames
# -More         other settings: -More @{VICTORY_PANEL='1'}
# Run it from a normal window, not as administrator: the driver then keeps its shader cache elsewhere.
param(
    [string]$Exe = "C:\Games\Xbox.Game6\game_scarlett_master.exe",
    [switch]$Safe,
    [switch]$RayTracing,
    [ValidateSet('quality', 'balanced', 'performance')][string]$Fsr4K,
    [switch]$Tuned,
    [switch]$SkipIntro,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [string]$Tag = '',
    [hashtable]$More = @{}
)
$settings = @{
    VICTORY_TEXTURE_NO_WAIT = '1'; VICTORY_RELAY = '2'; VICTORY_WIDE_BACK = '1'; VICTORY_CARD_REHASH_RUNS = '1'
    VICTORY_JOIN_COPIES = '1'; VICTORY_INDIRECT_WINDOW = '1'; VICTORY_RELAY_COPY = '1'; VICTORY_CARD_STEPS = '2'
    VICTORY_INDIRECT_BATCH = '2'; VICTORY_MAP_THREADS = '1'; VICTORY_TITLE_PRIORITIES = '0'; VICTORY_CARD_AWAKE = '1'
    VICTORY_SHOW_AFTER = '1'; VICTORY_AMBIENT = '0.8'; VICTORY_D3D12_DRED = 'light'
}
if ($Safe) {
    $settings.VICTORY_UNDER_WIDE = '0'; $settings.VICTORY_LAND_ECHO = '0'
} else {
    $settings.VICTORY_THIN = '1'; $settings.VICTORY_JOIN_PARTS = '8'; $settings.VICTORY_UPLOAD_AHEAD = '1'
}
if ($Fsr4K) { $settings.VICTORY_FSR_4K = $Fsr4K.ToLowerInvariant() }
$skipIntroKeys = '8:Enter,10:Enter,12:Enter,14:Enter,16:Enter,18:Enter,20:Enter,22:Enter,24:Enter,26:Enter,28:Enter,30:Enter,32:Enter,34:Enter,36:Enter,38:Enter,40:Enter'
if ($Tuned) {
    $tunedSettings = @{
        VICTORY_PANEL               = '1'
        VICTORY_RESIDENCY           = '1'
        VICTORY_KEEP_FREED          = '0'
        VICTORY_DSTORAGE_STAGING_MB = '128'
        VICTORY_CARD_BUFFERS_MIN_KB = '256'
        VICTORY_D3D12_DRED          = '0'
        VICTORY_PORT_DESCRIPTORS    = '1'
        VICTORY_PORT_CONSTANTS      = '1'
        VICTORY_PORT_GUARD          = '1'
        VICTORY_PORT_GUARD_PLAN     = '1'
        VICTORY_PORT_JOURNAL        = '1'
        VICTORY_ASK_FIRST           = '1'
        VICTORY_POOL_BEST_FIT       = '1'
        VICTORY_CARD_AWAKE          = '0'
        VICTORY_STORE_BESIDE        = '1'
        VICTORY_FILL_TITLE          = '1'
        VICTORY_PLACED_ORDER        = '1'
        VICTORY_WINDOWS_BAR_MB      = '3072'
        VICTORY_DSTORAGE_WORKERS    = '4'
        VICTORY_PIPELINE_WORKERS    = '4'
        VICTORY_THIN_THREADS        = '6'
        VICTORY_WIDE_THREADS        = '4'
        VICTORY_LAND_THREADS        = '2'
        VICTORY_UNDER_THREADS       = '2'
        VICTORY_WC_NO_BACK          = '1'
        VICTORY_WC_NO_BACK_MIN_KB   = '1024'
        VICTORY_LEAVE_OUT           = '02384a60fda6f2d0,731a39171b568298'
        VICTORY_SOFT_VIEWS          = 'copies'
        VICTORY_TABLED_REREAD       = '1'
        VICTORY_AMBIENT             = '0.8'
        VICTORY_KEYS                = $skipIntroKeys
    }
    foreach ($k in $tunedSettings.Keys) { $settings[$k] = $tunedSettings[$k] }
}
if ($RayTracing) {
    $settings.VICTORY_AMBIENT = '0'
    $settings.VICTORY_BVH_BUILDER = '1'
    $settings.VICTORY_MEMORY_CARD_MB = '2048'
    if (-not $settings.ContainsKey('VICTORY_VRAM_CAP_MB')) {
        $settings.VICTORY_VRAM_CAP_MB = '12400'
    }
    if (-not $settings.ContainsKey('VICTORY_WC_NO_BACK_MIN_KB')) {
        $settings.VICTORY_WC_NO_BACK_MIN_KB = '1024'
    }
    if (-not $settings.ContainsKey('VICTORY_POOL_BLOCK_MB')) {
        $settings.VICTORY_POOL_BLOCK_MB = '16'
    }
    if (-not $settings.ContainsKey('VICTORY_RIPE_BLOCKS')) {
        $settings.VICTORY_RIPE_BLOCKS = '4'
    }
}
if ($SkipIntro) { $settings.VICTORY_KEYS = $skipIntroKeys }
foreach ($k in $More.Keys) { $settings[$k] = $More[$k] }

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$victory = Join-Path $repoRoot "target\$Build\victory.exe"
if (-not (Test-Path $victory)) { Write-Host "No $victory. Build it first (README.md)."; exit 1 }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; exit 1 }

$startTime = Get-Date
$stamp = $startTime.ToString('yyyyMMdd-HHmmss')
$nameParts = @($Build)
if ($Fsr4K)      { $nameParts += "fsr$($Fsr4K.ToLowerInvariant())" }
if ($Tuned)      { $nameParts += 'tuned' }
if ($RayTracing) { $nameParts += 'rt' }
if ($Safe)       { $nameParts += 'safe' }
if ($Tag)        { $nameParts += ($Tag -replace '[^a-zA-Z0-9._-]', '_') }
$runId = "$stamp-$($nameParts -join '-')"

$logFile     = Join-Path $repoRoot "run-$runId.log"
$summaryFile = Join-Path $repoRoot "summary-$runId.txt"
$csvFile     = Join-Path $repoRoot "metrics-$runId.csv"

# VICTORY_METRICS_CSV expects a file path, never '1'. Default to metrics-<runId>.csv in repo root.
if ($settings.ContainsKey('VICTORY_METRICS_CSV')) {
    $csvOpt = "$($settings.VICTORY_METRICS_CSV)".Trim().ToLowerInvariant()
    if ($csvOpt -in @('0', 'false', 'off', 'none')) {
        $settings.Remove('VICTORY_METRICS_CSV')
        if (Test-Path Env:VICTORY_METRICS_CSV) { Remove-Item Env:VICTORY_METRICS_CSV }
        $csvFile = $null
    } elseif ($csvOpt -in @('', '1', 'true', 'on')) {
        $settings.VICTORY_METRICS_CSV = $csvFile
    } else {
        $csvFile = $settings.VICTORY_METRICS_CSV
    }
} else {
    $settings.VICTORY_METRICS_CSV = $csvFile
}

# (Other settings left over in this window go; where your files are stays.)
$paths = 'VICTORY_CONFIG', 'VICTORY_GAME_DIR', 'VICTORY_CACHE_DIR', 'VICTORY_DATA_DIR', 'VICTORY_FIDELITYFX_DIR', 'VICTORY_METRICS_CSV'
$inherited = @(Get-ChildItem Env:VICTORY_* | Where-Object { $_.Name -notin $paths })
foreach ($entry in $inherited) { Remove-Item "Env:$($entry.Name)" }
foreach ($k in $settings.Keys) { Set-Item "Env:$k" $settings[$k] }
$discarded = $inherited | Where-Object {
    $_.Name -notin $More.Keys -and -not $_.Value.Equals([Environment]::GetEnvironmentVariable($_.Name))
} | Sort-Object Name
if ($discarded) {
    Write-Host "Discarded inherited values for $($discarded.Name -join ', '). Use -More to pass them explicitly."
}

$Exe = (Resolve-Path $Exe).Path
Write-Host "Log:     $logFile"
Write-Host "Summary: $summaryFile"
if ($csvFile) { Write-Host "Metrics: $csvFile" }

Push-Location $repoRoot   # victory.toml is looked for here
$exitCode = $null
try {
    & $victory run $Exe --execute 2>&1 | ForEach-Object { "$_" } | Tee-Object -FilePath $logFile
    $exitCode = $LASTEXITCODE
} finally {
    Pop-Location
    if (Test-Path $logFile) {
        $endTime = Get-Date
        $duration = [math]::Round(($endTime - $startTime).TotalSeconds, 1)
        $ansiRegex = '\x1b\[[0-9;]*m'

        $summary = [System.Collections.Generic.List[string]]::new()
        $summary.Add("=== RUN SUMMARY ($runId) ===")
        $summary.Add("Start:    $($startTime.ToString('yyyy-MM-dd HH:mm:ss'))")
        $summary.Add("End:      $($endTime.ToString('yyyy-MM-dd HH:mm:ss')) (${duration}s)")
        $summary.Add("ExitCode: $(if ($null -ne $exitCode) { $exitCode } else { 'unknown' })")
        $summary.Add("Build:    $Build | Fsr4K: $(if ($Fsr4K) { $Fsr4K } else { 'off' }) | Tuned: $Tuned | RT: $RayTracing | Safe: $Safe")
        $summary.Add("Exe:      $Exe")
        $summary.Add("LogFile:  $logFile")
        if ($csvFile) { $summary.Add("CsvFile:  $csvFile") }
        $summary.Add("")
        $summary.Add("=== ACTIVE VICTORY_* SETTINGS ===")
        foreach ($k in ($settings.Keys | Sort-Object)) {
            $summary.Add("  $k=$($settings[$k])")
        }

        $sections = @(
            @{ Title = 'SPREAD / FPS';            Pattern = 'real frame times since the last line';                                   Tail = 10 }
            @{ Title = 'GPU BUSY';                Pattern = "the card's clock per frame";                                             Tail = 10 }
            @{ Title = 'SUBMIT PROFILE';          Pattern = 'submit profile per frame';                                               Tail = 10 }
            @{ Title = 'FRONT COPY PROFILE';      Pattern = 'front copy profile per frame';                                           Tail = 10 }
            @{ Title = 'BIND PROFILE & THIN';     Pattern = 'bind profile per frame|list calls translated by threads of ours';        Tail = 12 }
            @{ Title = 'THIN & INDIRECT OPS';     Pattern = 'thin top ops per frame|indirect profile per frame';                      Tail = 8 }
            @{ Title = 'ASYNC SUBMIT & BEHIND';   Pattern = 'submissions prepared by a thread|behind profile per frame';              Tail = 8 }
            @{ Title = 'RT STAMPS';               Pattern = 'rt stamps per frame';                                                    Tail = 10 }
            @{ Title = 'MEMORY / VRAM / SHARED';  Pattern = 'title memory by address:|shared breakdown|vram_used_mb|pool_free_mb|vram_breakdown';    Tail = 10 }
            @{ Title = 'DIAG 22.7';               Pattern = 'diag_22_7:';                                                             Tail = 10 }
            @{ Title = 'BINK';                    Pattern = 'SKIP_BINK|\.bk2|\.bik';                                                  Tail = 15 }
            @{ Title = 'HOST SUMMARY & DROPS';    Pattern = 'textures picked by index|dropped .* indirect';                           Tail = 6 }
            @{ Title = 'HERO LEAD & ERRORS';      Pattern = 'HERO LEAD| ERROR |FATAL|0x887A|0x8007';                                  Tail = 10 }
        )

        foreach ($sec in $sections) {
            $matches = @(Select-String -Path $logFile -Pattern $sec.Pattern)
            $summary.Add("")
            $summary.Add("=== $($sec.Title) (matches: $($matches.Count)) ===")
            if ($matches.Count -gt 0) {
                foreach ($m in ($matches | Select-Object -Last $sec.Tail)) {
                    $summary.Add(($m.Line -replace $ansiRegex, ''))
                }
            } else {
                $summary.Add("(nenhuma linha encontrada)")
            }
        }

        $alertPatterns = @(
            @{ Label = 'LOST WRITE';      Pattern = 'LOST WRITE' }
            @{ Label = 'being made (>0)'; Pattern = '[1-9]\d*\s+being made' }
            @{ Label = 'uav_null (>0)';   Pattern = 'uav_null\s*[:=]\s*[1-9]|buffer views left null[^:]*:\s*[1-9]' }
            @{ Label = 'panic/TDR';       Pattern = 'panicked|DEVICE_REMOVED|DEVICE_HUNG|DRED' }
        )
        $summary.Add("")
        $summary.Add("=== ALERTS ===")
        foreach ($a in $alertPatterns) {
            $hits = @(Select-String -Path $logFile -Pattern $a.Pattern)
            $summary.Add("  $($a.Label): $($hits.Count)")
            if ($hits.Count -gt 0) {
                foreach ($h in ($hits | Select-Object -Last 5)) {
                    $summary.Add("    $($h.Line -replace $ansiRegex, '')")
                }
            }
        }

        if ($csvFile -and (Test-Path $csvFile)) {
            $summary.Add("")
            $summary.Add("=== METRICS CSV (HEADER + LAST 5 ROWS) ===")
            $csvHeader = Get-Content -Path $csvFile -TotalCount 1
            if ($csvHeader) { $summary.Add($csvHeader) }
            foreach ($row in (Get-Content -Path $csvFile -Tail 5)) {
                if ($row -ne $csvHeader) { $summary.Add($row) }
            }
        }

        Set-Content -Path $summaryFile -Value $summary -Encoding UTF8
        Write-Host "`nSummary saved to: $summaryFile"
    }
}