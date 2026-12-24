# Live Latency & True SSE TTFT Benchmark for gemini-bridge
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\bench_ttft.ps1

param(
    [int]$Port = 14328,
    [string]$Model = 'gemini-web-auto'
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Net.Http

function Build-GatewayUri([string]$Path) {
    $ub = New-Object System.UriBuilder('http', '127.0.0.1', $Port, $Path)
    return $ub.Uri
}

$client = New-Object System.Net.Http.HttpClient
$client.Timeout = [TimeSpan]::FromSeconds(120)

Write-Host "=== Gemini Bridge Latency & True SSE TTFT Benchmark (Port $Port, Model $Model) ===" -ForegroundColor Cyan

$stRaw = $client.GetStringAsync((Build-GatewayUri '/api/status')).GetAwaiter().GetResult()
$st = $stRaw | ConvertFrom-Json
Write-Host ("Gateway Status : online | mode={0} | cdp_host={1} | standby_tabs={2} | max_conc={3}`n" -f `
    $st.stats.effective_mode, $st.stats.cdp_host_label, $st.stats.standby_tabs, $st.stats.max_concurrency) -ForegroundColor Green

# 1. OpenAI Sync (New Session - Standby Blank Tab Hit)
$sid1 = "bench_sync_" + [Guid]::NewGuid().ToString('N').Substring(0, 8)
$body1 = @{
    model = $Model
    session_id = $sid1
    stream = $false
    messages = @(@{ role = 'user'; content = 'Reply with exactly: HARNESS_OK' })
} | ConvertTo-Json -Depth 6 -Compress

$sw1 = [Diagnostics.Stopwatch]::StartNew()
$res1 = $client.PostAsync((Build-GatewayUri '/v1/chat/completions'), (New-Object System.Net.Http.StringContent($body1, [Text.Encoding]::UTF8, 'application/json'))).GetAwaiter().GetResult()
$txt1 = $res1.Content.ReadAsStringAsync().GetAwaiter().GetResult() | ConvertFrom-Json
$sw1.Stop()
Write-Host ("[1/4] OpenAI Sync (New Session, Standby Tab)  : {0} ms  -> {1}" -f $sw1.ElapsedMilliseconds, $txt1.choices[0].message.content.Trim())

# 2. OpenAI Sync (Warm Session Turn 2 - Incremental)
Start-Sleep -Milliseconds 420
$body2 = @{
    model = $Model
    session_id = $sid1
    stream = $false
    messages = @(
        @{ role = 'user'; content = 'Reply with exactly: HARNESS_OK' },
        @{ role = 'assistant'; content = 'HARNESS_OK' },
        @{ role = 'user'; content = 'Reply with exactly: WARM_TURN_OK' }
    )
} | ConvertTo-Json -Depth 6 -Compress

$sw2 = [Diagnostics.Stopwatch]::StartNew()
$res2 = $client.PostAsync((Build-GatewayUri '/v1/chat/completions'), (New-Object System.Net.Http.StringContent($body2, [Text.Encoding]::UTF8, 'application/json'))).GetAwaiter().GetResult()
$txt2 = $res2.Content.ReadAsStringAsync().GetAwaiter().GetResult() | ConvertFrom-Json
$sw2.Stop()
Write-Host ("[2/4] OpenAI Sync (Warm Session Turn 2)       : {0} ms  -> {1}" -f $sw2.ElapsedMilliseconds, $txt2.choices[0].message.content.Trim())

# Wait briefly for standby tab replenishment
for ($i = 0; $i -lt 15; $i++) {
    $s = ($client.GetStringAsync((Build-GatewayUri '/api/status')).GetAwaiter().GetResult() | ConvertFrom-Json)
    if ($s.stats.standby_tabs -ge 1) { break }
    Start-Sleep -Milliseconds 250
}

# 3. OpenAI True SSE Stream (/v1/chat/completions, stream=true)
$sid3 = "bench_sse_" + [Guid]::NewGuid().ToString('N').Substring(0, 8)
$body3 = @{
    model = $Model
    session_id = $sid3
    stream = $true
    messages = @(@{ role = 'user'; content = 'Give 4 concise bullet points on why Rust + Tokio excels at low-latency HTTP gateways.' })
} | ConvertTo-Json -Depth 6 -Compress

$req3 = New-Object System.Net.Http.HttpRequestMessage([System.Net.Http.HttpMethod]::Post, (Build-GatewayUri '/v1/chat/completions'))
$req3.Content = New-Object System.Net.Http.StringContent($body3, [Text.Encoding]::UTF8, 'application/json')
$sw3 = [Diagnostics.Stopwatch]::StartNew()
$res3 = $client.SendAsync($req3, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
$stream3 = $res3.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
$reader3 = New-Object System.IO.StreamReader($stream3, [Text.Encoding]::UTF8)

$ttft3 = $null
$chunks3 = 0
$chars3 = 0
while (-not $reader3.EndOfStream) {
    $line = $reader3.ReadLine()
    if ($line -like 'data:*') {
        $payload = $line.Substring(5).Trim()
        if ($payload -ne '[DONE]' -and $payload.Length -gt 0) {
            try {
                $obj = $payload | ConvertFrom-Json
                $piece = $obj.choices[0].delta.content
                if ($null -ne $piece -and $piece.Length -gt 0) {
                    $chunks3++
                    $chars3 += $piece.Length
                    if ($null -eq $ttft3) { $ttft3 = $sw3.ElapsedMilliseconds }
                }
            } catch {}
        }
    }
}
$sw3.Stop()
Write-Host ("[3/4] OpenAI True SSE Stream                  : TTFT = {0} ms | Total = {1} ms | Deltas = {2} chunks ({3} chars)" -f $ttft3, $sw3.ElapsedMilliseconds, $chunks3, $chars3)

# 4. Anthropic True SSE Stream (/v1/messages, stream=true)
for ($i = 0; $i -lt 15; $i++) {
    $s = ($client.GetStringAsync((Build-GatewayUri '/api/status')).GetAwaiter().GetResult() | ConvertFrom-Json)
    if ($s.stats.standby_tabs -ge 1) { break }
    Start-Sleep -Milliseconds 250
}
$body4 = @{
    model = $Model
    stream = $true
    messages = @(@{ role = 'user'; content = 'In 3 concise sentences, explain how MutationObserver reduces DOM polling latency.' })
} | ConvertTo-Json -Depth 6 -Compress

$req4 = New-Object System.Net.Http.HttpRequestMessage([System.Net.Http.HttpMethod]::Post, (Build-GatewayUri '/v1/messages'))
$req4.Content = New-Object System.Net.Http.StringContent($body4, [Text.Encoding]::UTF8, 'application/json')
$sw4 = [Diagnostics.Stopwatch]::StartNew()
$res4 = $client.SendAsync($req4, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
$stream4 = $res4.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
$reader4 = New-Object System.IO.StreamReader($stream4, [Text.Encoding]::UTF8)

$ttft4 = $null
$chunks4 = 0
$chars4 = 0
while (-not $reader4.EndOfStream) {
    $line = $reader4.ReadLine()
    if ($line -like 'data:*') {
        $payload = $line.Substring(5).Trim()
        if ($payload.Length -gt 0) {
            try {
                $obj = $payload | ConvertFrom-Json
                if ($obj.type -eq 'content_block_delta' -and $obj.delta.text) {
                    $chunks4++
                    $chars4 += $obj.delta.text.Length
                    if ($null -eq $ttft4) { $ttft4 = $sw4.ElapsedMilliseconds }
                }
            } catch {}
        }
    }
}
$sw4.Stop()
Write-Host ("[4/4] Anthropic True SSE Stream               : TTFT = {0} ms | Total = {1} ms | Deltas = {2} chunks ({3} chars)" -f $ttft4, $sw4.ElapsedMilliseconds, $chunks4, $chars4)
