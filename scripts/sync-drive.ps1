param(
    [string]$DriveRoot = "C:\Games\Drive.Game6"
)

$repoRoot = (Get-Location).Path
$srcDest  = Join-Path $DriveRoot "src"
$outDest  = Join-Path $DriveRoot "_gemini_out"

New-Item -ItemType Directory -Path $srcDest, $outDest -Force | Out-Null

$excludeDirs  = @(".git", "target", ".vs", ".vscode", "logs", "cache", "data", "third_party")
$excludeFiles = @("*.pdb", "*.exe", "*.dll", "*.lib", "*.rlib", "*.log", "analise_*.txt", "auditoria_*.txt", "diffs_*.txt", "conflitos_*.txt")

robocopy $repoRoot $srcDest /MIR /R:1 /W:1 /NP /NFL /NDL /XD $excludeDirs /XF $excludeFiles | Out-Null
if ($LASTEXITCODE -ge 8) {
    Write-Error "Robocopy falhou com código $LASTEXITCODE"
    exit $LASTEXITCODE
}

$lastLog = Get-ChildItem -Path $repoRoot -Recurse -Filter "*.log" -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending |
    Select-Object -First 1

if ($lastLog) {
    Copy-Item $lastLog.FullName (Join-Path $srcDest "latest_run.log") -Force
}

Write-Host "Espelho atualizado em $srcDest" -ForegroundColor Green
