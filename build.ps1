param(
    [switch]$DebugBuild,
    [switch]$KeepGateway,
    [switch]$RestartGateway,
    [switch]$NoLaunch,
    [switch]$Remote,
    [switch]$Local,
    [string]$RemoteHost
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$profileDir = if ($DebugBuild) { 'debug' } else { 'release' }
$label = $profileDir.ToUpperInvariant()

$targetRoot = [IO.Path]::GetFullPath((Join-Path $root 'target'))
$targetRootPrefix = $targetRoot.TrimEnd('\') + '\'

# 持久化独立构建目录（位于 target\build-stage）：
# 编译全程不触碰运行中的 target\release（或 debug），不影响现有工作中的
# gemini-bridge.exe / gemini-bridge-harness.exe，同时保留 Cargo 增量缓存。
$stageTargetRoot = Join-Path $targetRoot 'build-stage'
$stageDir = Join-Path $stageTargetRoot $profileDir
$runDir = Join-Path $targetRoot $profileDir

$stageBridge = Join-Path $stageDir 'gemini-bridge.exe'
$stageHarness = Join-Path $stageDir 'gemini-bridge-harness.exe'
$runBridge = Join-Path $runDir 'gemini-bridge.exe'
$runHarness = Join-Path $runDir 'gemini-bridge-harness.exe'
$stamp = [Guid]::NewGuid().ToString('N').Substring(0, 8)

function Get-RepoProcesses {
    param([Parameter(Mandatory)] [string]$ProcessName)
    $matched = @()
    foreach ($proc in @(Get-Process -Name $ProcessName -ErrorAction SilentlyContinue)) {
        $procPath = $null
        try { $procPath = $proc.Path } catch { continue }
        if ([string]::IsNullOrWhiteSpace($procPath)) { continue }
        $full = [IO.Path]::GetFullPath($procPath)
        if ($full.StartsWith($targetRootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
            $matched += $proc
        }
    }
    return $matched
}

function Remove-StaleSwapFiles {
    param([Parameter(Mandatory)] [string]$Directory)
    if (-not (Test-Path -LiteralPath $Directory)) { return }
    foreach ($pattern in @('*.gb-build-*.old', '.gb-build-*.tmp')) {
        foreach ($item in @(Get-ChildItem -LiteralPath $Directory -Filter $pattern -File -ErrorAction SilentlyContinue)) {
            try { [IO.File]::Delete($item.FullName) } catch {}
        }
    }
}

function Install-StagedBinary {
    param(
        [Parameter(Mandatory)] [string]$StagedPath,
        [Parameter(Mandatory)] [string]$DestPath
    )
    $lastError = $null
    for ($attempt = 1; $attempt -le 25; $attempt++) {
        try {
            if ([IO.File]::Exists($DestPath)) {
                try {
                    [IO.File]::Replace($StagedPath, $DestPath, [System.Management.Automation.Language.NullString]::Value)
                    return
                } catch {
                    # 利用 NTFS 允许重命名已映射 exe 的特性无缝换轨，不中断正在运行的进程
                    $parked = "$DestPath.gb-build-$stamp-$attempt.old"
                    [IO.File]::Move($DestPath, $parked)
                    try {
                        [IO.File]::Move($StagedPath, $DestPath)
                    } catch {
                        if ([IO.File]::Exists($parked) -and -not [IO.File]::Exists($DestPath)) {
                            try { [IO.File]::Move($parked, $DestPath) } catch {}
                        }
                        throw
                    }
                    try { [IO.File]::Delete($parked) } catch {}
                    return
                }
            } else {
                [IO.File]::Move($StagedPath, $DestPath)
                return
            }
        } catch {
            $lastError = $_
            Start-Sleep -Milliseconds 200
        }
    }
    throw "替换运行产物失败：$DestPath（$($lastError.Exception.Message)）"
}

Remove-StaleSwapFiles -Directory $runDir

# 1. 在独立持久化目录编译 gemini-bridge 与 Tauri Harness，全程不中断现有运行实例
$rbuildCfgPath = if ((Test-Path Env:RBUILD_CONFIG) -and $env:RBUILD_CONFIG) { $env:RBUILD_CONFIG } else { Join-Path $HOME '.config\remote-build\config.json' }
$rbuildCfg = $null
if (Test-Path -LiteralPath $rbuildCfgPath) {
    try { $rbuildCfg = Get-Content -LiteralPath $rbuildCfgPath -Raw -Encoding UTF8 | ConvertFrom-Json } catch { $rbuildCfg = $null }
}
$useRemote = $false
if ($Remote) {
    $useRemote = $true
} elseif (-not $Local -and ($env:RBUILD_IN_REMOTE -ne '1') -and $rbuildCfg -and $rbuildCfg.PSObject.Properties['autoRemote'] -and $rbuildCfg.autoRemote) {
    $useRemote = $true
    Write-Host '[autoRemote] 自动分流至远程构建机（传 -Local 可强制本机编译）' -ForegroundColor DarkCyan
}

$buildSw = [Diagnostics.Stopwatch]::StartNew()

if ($useRemote) {
    if (-not $rbuildCfg) {
        Write-Error "未找到远程构建配置：$rbuildCfgPath（请先配置 ~/.config/remote-build/config.json）"
        exit 1
    }
    $rbuildPy = $rbuildCfg.enginePath
    if ([string]::IsNullOrWhiteSpace($rbuildPy) -or -not (Test-Path -LiteralPath $rbuildPy)) {
        Write-Error "未找到远程构建引擎：$rbuildPy"
        exit 1
    }
    $relArg = if ($DebugBuild) { '' } else { '--release ' }
    $remotePwsh = "cargo build ${relArg}--bin gemini-bridge --manifest-path Cargo.toml; if (`$LASTEXITCODE -ne 0) { exit `$LASTEXITCODE }; cargo build ${relArg}--bin gemini-bridge-harness --manifest-path harness/src-tauri/Cargo.toml; exit `$LASTEXITCODE"
    $rbuildArgs = @($rbuildPy)
    if ($RemoteHost) { $rbuildArgs += @('--host', $RemoteHost) }
    $rbuildArgs += @(
        'exec', '--cwd', $root, '--slot', 'release-stage',
        '--pull', "{TARGET_DIR}\$profileDir\gemini-bridge.exe=$stageBridge",
        '--pull', "{TARGET_DIR}\$profileDir\gemini-bridge-harness.exe=$stageHarness",
        '--pwsh', $remotePwsh
    )
    Write-Host "== 远程构建模式：gemini-bridge + gemini-bridge-harness ($label) ==" -ForegroundColor Cyan
    & python @rbuildArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} else {
    $sandboxCargoArgs = @()
    if ($env:GEMINI_WORKSPACE_DIR) {
        $sandboxCargoArgs += @('--offline', '--config', "build.rustc-wrapper=''")
    }

    $bridgeArgs = @('build')
    if (-not $DebugBuild) { $bridgeArgs += '--release' }
    $bridgeArgs += @(
        '--target-dir', $stageTargetRoot,
        '--bin', 'gemini-bridge',
        '--manifest-path', (Join-Path $root 'Cargo.toml')
    ) + $sandboxCargoArgs
    Write-Host "[1/2] Building gemini-bridge ($label) into target\build-stage ..." -ForegroundColor Cyan
    & cargo @bridgeArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $harnessArgs = @('build')
    if (-not $DebugBuild) { $harnessArgs += '--release' }
    $harnessArgs += @(
        '--target-dir', $stageTargetRoot,
        '--bin', 'gemini-bridge-harness',
        '--manifest-path', (Join-Path $root 'harness\src-tauri\Cargo.toml')
    ) + $sandboxCargoArgs
    Write-Host "[2/2] Building gemini-bridge-harness ($label) into target\build-stage ..." -ForegroundColor Cyan
    & cargo @harnessArgs
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$buildSw.Stop()

foreach ($artifact in @($stageBridge, $stageHarness)) {
    if (-not [IO.File]::Exists($artifact)) {
        Write-Error "配套产物缺失，未启动：$artifact"
        exit 1
    }
}

# 2. 预拷贝到运行目录的临时文件，把切换窗口压到 1 秒内
[void][IO.Directory]::CreateDirectory($runDir)
$stagedBridge = Join-Path $runDir ".gb-build-gemini-bridge.$stamp.tmp"
$stagedHarness = Join-Path $runDir ".gb-build-gemini-bridge-harness.$stamp.tmp"

$swapSw = $null
try {
    [IO.File]::Copy($stageBridge, $stagedBridge, $true)
    [IO.File]::Copy($stageHarness, $stagedHarness, $true)

    # 3. 秒级无缝换轨（仅在编译全部成功后才结束旧进程，编译失败不影响现有运行实例）：
    # - 默认同时结束之前的 gemini-bridge.exe 与 gemini-bridge-harness.exe，避免新版 Harness 连到旧版网关；
    # - 如需保留旧网关继续跑长任务，可传 -KeepGateway。
    $swapSw = [Diagnostics.Stopwatch]::StartNew()

    $shouldStopGateway = (-not $KeepGateway) -or $RestartGateway
    if ($shouldStopGateway) {
        $runningBridge = @(Get-Process -Name 'gemini-bridge' -ErrorAction SilentlyContinue)
        if ($runningBridge.Count -gt 0) {
            $bpids = @($runningBridge | ForEach-Object Id)
            foreach ($proc in $runningBridge) {
                $p = ''
                try { $p = $proc.Path } catch {}
                Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
                Write-Host "已关闭旧网关实例 PID=$($proc.Id)（$p）"
            }
            Wait-Process -Id $bpids -Timeout 5 -ErrorAction SilentlyContinue
        }
    }

    $runningHarness = @(Get-Process -Name 'gemini-bridge-harness' -ErrorAction SilentlyContinue)
    if ($runningHarness.Count -gt 0) {
        $hpids = @($runningHarness | ForEach-Object Id)
        foreach ($proc in $runningHarness) {
            $p = ''
            try { $p = $proc.Path } catch {}
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            Write-Host "已关闭旧 Harness 实例 PID=$($proc.Id)（$p）"
        }
        Wait-Process -Id $hpids -Timeout 5 -ErrorAction SilentlyContinue
    }

    Install-StagedBinary -StagedPath $stagedBridge -DestPath $runBridge
    Install-StagedBinary -StagedPath $stagedHarness -DestPath $runHarness

    $proc = $null
    if (-not $NoLaunch) {
        $start = New-Object System.Diagnostics.ProcessStartInfo
        $start.FileName = $runHarness
        $start.WorkingDirectory = $runDir
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $proc = [System.Diagnostics.Process]::Start($start)
    }
    $swapSw.Stop()

    Remove-StaleSwapFiles -Directory $runDir

    Write-Host "$label READY: $runHarness" -ForegroundColor Green
    Write-Host "BRIDGE : $runBridge"
    if ($proc) {
        Write-Host ("STARTED PID={0}（编译 {1:F1}s，切换 {2:F1}s）" -f $proc.Id, $buildSw.Elapsed.TotalSeconds, $swapSw.Elapsed.TotalSeconds)
    } else {
        Write-Host ("BUILD SWAPPED（编译 {0:F1}s，切换 {1:F1}s，已跳过启动）" -f $buildSw.Elapsed.TotalSeconds, $swapSw.Elapsed.TotalSeconds)
    }
} finally {
    foreach ($tmp in @($stagedBridge, $stagedHarness)) {
        if ([IO.File]::Exists($tmp)) {
            try { [IO.File]::Delete($tmp) } catch {}
        }
    }
}
