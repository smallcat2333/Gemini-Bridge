# Stage 4 Acceptance Test Script for gemini-bridge.exe
# Verifies:
#   1. Concurrent dispatch of 2 independent tasks (Global Named Mutex queuing, `queued` event, no cross-talk)
#   2. Lossless Markdown code-block capture on both tasks
#   3. Clipboard preservation before and after runs
#   4. Timeout exit code = 2 and structured error JSON event

param(
    [string]$BinPath = ".\target\release\gemini-bridge.exe"
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $BinPath)) {
    Write-Host "Binary not found at $BinPath. Building release first..." -ForegroundColor Yellow
    cargo build --release
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$BinFull = (Resolve-Path $BinPath).Path
$TmpDir = Join-Path $env:TEMP ("gemini-bridge-stage4-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Path $TmpDir | Out-Null

Write-Host "=== Stage 4 Acceptance Verification ===" -ForegroundColor Cyan
Write-Host "Binary : $BinFull"
Write-Host "LogDir : $TmpDir"

# 1. Seed clipboard sentinel to verify ClipboardGuard restoration
$ClipboardSentinel = "GEMINI_BRIDGE_CLIPBOARD_SENTINEL_" + (Get-Date -Format "HHmmss")
Set-Clipboard -Value $ClipboardSentinel
Write-Host "`n[1/3] Launching 2 concurrent gemini-bridge.exe tasks..." -ForegroundColor Cyan

$OutA = Join-Path $TmpDir "task_a.stdout.jsonl"
$ErrA = Join-Path $TmpDir "task_a.stderr.log"
$OutB = Join-Path $TmpDir "task_b.stdout.jsonl"
$ErrB = Join-Path $TmpDir "task_b.stderr.log"

$PromptA = '请严格只输出一个 JSON 代码块，包含 {"task":"ALPHA","sum":3}，不要多写其他解释。'
$PromptB = '请严格只输出一个 JSON 代码块，包含 {"task":"BETA","sum":7}，不要多写其他解释。'
$PromptFileA = Join-Path $TmpDir "prompt_a.txt"
$PromptFileB = Join-Path $TmpDir "prompt_b.txt"
[System.IO.File]::WriteAllText($PromptFileA, $PromptA, [System.Text.UTF8Encoding]::new($false))
[System.IO.File]::WriteAllText($PromptFileB, $PromptB, [System.Text.UTF8Encoding]::new($false))

$ProcA = Start-Process -FilePath $BinFull `
    -ArgumentList @("run", "--new-chat", "--mode", "task", "--prompt-file", "`"$PromptFileA`"", "--format", "stream-json", "--timeout", "180") `
    -RedirectStandardOutput $OutA `
    -RedirectStandardError $ErrA `
    -NoNewWindow -PassThru

Start-Sleep -Milliseconds 350

$ProcB = Start-Process -FilePath $BinFull `
    -ArgumentList @("run", "--new-chat", "--mode", "task", "--prompt-file", "`"$PromptFileB`"", "--format", "stream-json", "--timeout", "180") `
    -RedirectStandardOutput $OutB `
    -RedirectStandardError $ErrB `
    -NoNewWindow -PassThru

$ProcA.WaitForExit()
$ProcB.WaitForExit()

$ExitA = $ProcA.ExitCode
$ExitB = $ProcB.ExitCode
$LinesA = @(Get-Content $OutA -Encoding utf8)
$LinesB = @(Get-Content $OutB -Encoding utf8)

Write-Host "`n--- Task A (exit=$ExitA) ---"
$LinesA | ForEach-Object { Write-Host "  $_" }
Write-Host "`n--- Task B (exit=$ExitB) ---"
$LinesB | ForEach-Object { Write-Host "  $_" }

$ParsedA = @($LinesA | Where-Object { $_.Trim() -ne "" } | ForEach-Object { $_ | ConvertFrom-Json })
$ParsedB = @($LinesB | Where-Object { $_.Trim() -ne "" } | ForEach-Object { $_ | ConvertFrom-Json })

$SawQueued = (@($ParsedA + $ParsedB | Where-Object { $_.type -eq "status" -and $_.state -eq "queued" })).Count -ge 1
$ResultA = ($ParsedA | Where-Object { $_.type -eq "result" } | Select-Object -Last 1).content
$ResultB = ($ParsedB | Where-Object { $_.type -eq "result" } | Select-Object -Last 1).content

$PassA = ($ExitA -eq 0) -and ($ResultA -match "ALPHA") -and ($ResultA -notmatch "BETA") -and ($ResultA -match '```')
$PassB = ($ExitB -eq 0) -and ($ResultB -match "BETA") -and ($ResultB -notmatch "ALPHA") -and ($ResultB -match '```')

# 2. Verify clipboard restoration
Write-Host "`n[2/3] Checking clipboard preservation..." -ForegroundColor Cyan
$ClipboardAfter = Get-Clipboard
$PassClipboard = ($ClipboardAfter -eq $ClipboardSentinel)
Write-Host "  Expected: $ClipboardSentinel"
Write-Host "  Actual  : $ClipboardAfter"

# 3. Verify timeout exit code = 2
Write-Host "`n[3/3] Testing forced timeout (--timeout 2)..." -ForegroundColor Cyan
$OutT = Join-Path $TmpDir "timeout.stdout.jsonl"
$ErrT = Join-Path $TmpDir "timeout.stderr.log"
$PromptFileT = Join-Path $TmpDir "prompt_t.txt"
[System.IO.File]::WriteAllText($PromptFileT, "请写一篇 500 字的 Rust 异步运行时原理解析。", [System.Text.UTF8Encoding]::new($false))
$ProcT = Start-Process -FilePath $BinFull `
    -ArgumentList @("run", "--new-chat", "--prompt-file", "`"$PromptFileT`"", "--format", "stream-json", "--timeout", "2") `
    -RedirectStandardOutput $OutT `
    -RedirectStandardError $ErrT `
    -NoNewWindow -PassThru
$ProcT.WaitForExit()

$ExitT = $ProcT.ExitCode
$LinesT = @(Get-Content $OutT -Encoding utf8)
Write-Host "--- Timeout Test (exit=$ExitT) ---"
$LinesT | ForEach-Object { Write-Host "  $_" }
$ParsedT = @($LinesT | Where-Object { $_.Trim() -ne "" } | ForEach-Object { $_ | ConvertFrom-Json })
$SawTimeoutError = ($ParsedT | Where-Object { $_.type -eq "error" -and $_.code -eq "TIMEOUT" }).Count -ge 1
$PassTimeout = ($ExitT -eq 2) -and $SawTimeoutError

# Summary
Write-Host "`n=== Stage 4 Acceptance Summary ===" -ForegroundColor Cyan
$Checks = @(
    [pscustomobject]@{ Check = "Concurrent Queueing (queued event)"; Pass = $SawQueued }
    [pscustomobject]@{ Check = "Task A Isolated Markdown Capture";   Pass = $PassA }
    [pscustomobject]@{ Check = "Task B Isolated Markdown Capture";   Pass = $PassB }
    [pscustomobject]@{ Check = "Clipboard Preserved";                Pass = $PassClipboard }
    [pscustomobject]@{ Check = "Timeout Exit Code 2 + TIMEOUT JSON"; Pass = $PassTimeout }
)
$Checks | Format-Table -AutoSize

if (($Checks | Where-Object { -not $_.Pass }).Count -gt 0) {
    Write-Host "Stage 4 verification FAILED. Logs kept at: $TmpDir" -ForegroundColor Red
    exit 1
} else {
    Write-Host "Stage 4 verification PASSED!" -ForegroundColor Green
    exit 0
}
