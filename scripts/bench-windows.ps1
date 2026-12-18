# Windows speed test for DeskDive. Builds from this checkout and runs the
# offline benchmark: screen capture timing, MCP screenshot size and encode
# time, and the other offline checks in `deskdive bench`. Nothing is sent
# anywhere and no input is applied unless you pass -Gui.
#
# Run from the repository root in PowerShell:
#   powershell -ExecutionPolicy Bypass -File scripts\bench-windows.ps1
# Reports land in runs\windows-<date>-<time>\ inside the repository.
param(
    # Use an existing build in target\release instead of rebuilding.
    [switch]$NoBuild,
    # Also run OS-GUI-20, which moves the pointer and draws on the desktop.
    [switch]$Gui,
    # Override the report folder.
    [string]$Output
)
$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath 'Cargo.toml')) {
    throw 'Run this from the DeskDive repository root (the folder that holds Cargo.toml).'
}
if (-not $Output) {
    $Output = Join-Path 'runs' ('windows-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$exe = Join-Path 'target' 'release\deskdive.exe'

if (-not $NoBuild) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo was not found. Install Rust from https://rustup.rs, then open a new PowerShell window.'
    }
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw 'cargo build --release failed.' }
}
if (-not (Test-Path -LiteralPath $exe)) {
    throw "No build at $exe. Run without -NoBuild."
}
[IO.Directory]::CreateDirectory($Output) | Out-Null

# Hardware facts that explain the numbers. No computer name, user name or
# paths are recorded, so the folder can be shared in an issue as is.
Add-Type -AssemblyName System.Windows.Forms
$os = Get-CimInstance Win32_OperatingSystem
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$gpu = @(Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name })
$screens = @([System.Windows.Forms.Screen]::AllScreens | ForEach-Object {
    [ordered]@{ width = $_.Bounds.Width; height = $_.Bounds.Height; primary = $_.Primary }
})
$machine = [ordered]@{
    os = $os.Caption
    os_build = $os.BuildNumber
    cpu = $cpu.Name.Trim()
    logical_cores = $cpu.NumberOfLogicalProcessors
    memory_gb = [math]::Round($os.TotalVisibleMemorySize / 1MB, 1)
    gpus = $gpu
    screens = $screens
    deskdive_commit = (git rev-parse --short HEAD 2>$null)
}
$machine | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $Output 'machine.json') -Encoding UTF8

$benchArgs = @('bench', '--output', $Output)
if ($Gui) { $benchArgs += '--gui' }
& $exe @benchArgs
if ($LASTEXITCODE -ne 0) { throw "deskdive bench failed with exit code $LASTEXITCODE." }

$summary = Get-Content -LiteralPath (Join-Path $Output 'summary.json') -Raw | ConvertFrom-Json
$rows = $summary | Where-Object { $_.metric -in @('capture', 'mcp_screenshot', 'os_gui_20') -and $_.count -gt 0 }
Write-Output ''
Write-Output 'Key results (median of each group):'
$rows | Select-Object metric, profile,
    @{ n = 'p50 ms'; e = { if ($null -ne $_.p50_ms) { [math]::Round($_.p50_ms, 1) } } },
    @{ n = 'p95 ms'; e = { if ($null -ne $_.p95_ms) { [math]::Round($_.p95_ms, 1) } } },
    @{ n = 'p50 KB'; e = { if ($null -ne $_.p50_bytes) { [math]::Round($_.p50_bytes / 1KB, 0) } } } |
    Format-Table -AutoSize | Out-String | Write-Output
Write-Output "Full reports: $((Resolve-Path -LiteralPath $Output).Path)"
