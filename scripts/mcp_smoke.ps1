# PixPilot MCP stdio smoke test.
#
# Launches "PixPilot.exe mcp --headless" and drives newline-delimited
# JSON-RPC 2.0 over stdin/stdout:
#   initialize -> notifications/initialized -> tools/list
#   -> tools/call status -> tools/call click (must be denied) -> disconnect
#
# A fresh PixPilot authorizes nothing, so the click MUST come back with
# isError = true. Every wait is bounded; the child process is always
# cleaned up. The script never sends real input: "click" is only a
# protocol message, and a correct disabled server refuses it.
#
#   pwsh scripts/mcp_smoke.ps1
#   pwsh scripts/mcp_smoke.ps1 -Exe target\release\PixPilot.exe -TimeoutSec 20
#
# Exit code 0 = pass, 1 = fail.
#Requires -Version 5.1
param(
    [string] $Exe = "target\release\PixPilot.exe",
    [string] $ServerArgs = "mcp --headless",
    [int]    $TimeoutSec = 20
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
if (-not [IO.Path]::IsPathRooted($Exe)) { $Exe = Join-Path $root $Exe }
if (-not (Test-Path $Exe)) { Write-Error "PixPilot exe not found: $Exe"; exit 1 }

$script:deadline = (Get-Date).AddSeconds($TimeoutSec)
$proc = $null
$step = 'start'

function Read-Reply([int] $Id) {
    # Read stdout lines until the JSON-RPC response for $Id shows up.
    # Notifications and server chatter in between are skipped.
    while ($true) {
        $left = [int]($script:deadline - (Get-Date)).TotalMilliseconds
        if ($left -le 0) { throw "timeout waiting for response id $Id" }
        $task = $proc.StandardOutput.ReadLineAsync()
        if (-not $task.Wait($left)) { throw "timeout waiting for response id $Id" }
        $line = $task.Result
        if ($null -eq $line) { throw "server closed stdout before response id $Id (EOF)" }
        if ($proc.HasExited) { throw "server exited with code $($proc.ExitCode) before response id $Id" }
        $line = $line.Trim()
        if ($line -eq '') { continue }
        # stdout is protocol only: anything that is not a JSON-RPC object
        # is a bug, not noise to skip.
        try { $m = $line | ConvertFrom-Json -ErrorAction Stop }
        catch { throw "invalid JSON on stdout: $($line.Substring(0, [Math]::Min(200, $line.Length)))" }
        if (($m.PSObject.Properties.Name -contains 'id') -and ($m.id -eq $Id)) { return $m }
        Write-Host "  (skip: $($line.Substring(0, [Math]::Min(120, $line.Length))))"
    }
}
function Send-Rpc($Obj) {
    $json = $Obj | ConvertTo-Json -Depth 10 -Compress
    $proc.StandardInput.WriteLine($json)
    $proc.StandardInput.Flush()
}
function Assert($Cond, $What) { if (-not $Cond) { throw "assert failed: $What" } }

try {
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    $psi.Arguments = $ServerArgs
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $enc = [Text.UTF8Encoding]::new($false)
    $psi.StandardOutputEncoding = $enc
    try { $psi.StandardInputEncoding = $enc; $psi.StandardErrorEncoding = $enc } catch { }
    $proc = [Diagnostics.Process]::Start($psi)

    $step = 'initialize'
    Send-Rpc @{ jsonrpc = '2.0'; id = 1; method = 'initialize'; params = @{
        protocolVersion = '2025-03-26'; capabilities = @{};
        clientInfo = @{ name = 'pixpilot-smoke'; version = '0.1.0' } } }
    $r = Read-Reply 1
    Assert ($null -ne $r.result) 'initialize returned no result'
    Assert ($null -eq $r.error) "initialize error: $($r.error | ConvertTo-Json -Compress)"
    Write-Host "PASS initialize (server: $($r.result.serverInfo.name) $($r.result.serverInfo.version))"
    Send-Rpc @{ jsonrpc = '2.0'; method = 'notifications/initialized' }

    $step = 'tools/list'
    Send-Rpc @{ jsonrpc = '2.0'; id = 2; method = 'tools/list'; params = @{} }
    $r = Read-Reply 2
    Assert ($null -ne $r.result -and $null -ne $r.result.tools) 'tools/list returned no tools'
    $names = @($r.result.tools | ForEach-Object { $_.name })
    foreach ($want in 'status', 'stop', 'windows', 'elements', 'move_mouse', 'click', 'drag', 'scroll', 'type_text', 'press_key',
        'clipboard_read', 'clipboard_write', 'clipboard_files', 'screenshot') {
        Assert ($names -contains $want) "tools/list missing tool '$want' (got: $($names -join ', '))"
    }
    Write-Host "PASS tools/list ($($names.Count) tools: $($names -join ', '))"

    $step = 'tools/call status'
    Send-Rpc @{ jsonrpc = '2.0'; id = 3; method = 'tools/call'; params = @{ name = 'status'; arguments = @{} } }
    $r = Read-Reply 3
    Assert ($null -eq $r.error) "status returned a protocol error: $($r.error | ConvertTo-Json -Compress)"
    Assert ($r.result.isError -ne $true) 'status answered isError=true'
    Assert ($r.result.structuredContent.state -eq 'disabled') 'fresh server must start disabled'
    Write-Host 'PASS tools/call status'

    $step = 'tools/call click denied'
    Send-Rpc @{ jsonrpc = '2.0'; id = 4; method = 'tools/call'; params = @{ name = 'click'; arguments = @{ x = 1; y = 1 } } }
    $r = Read-Reply 4
    Assert ($null -eq $r.error) "click returned a protocol error: $($r.error | ConvertTo-Json -Compress)"
    Assert ($r.result.isError -eq $true) 'click was NOT denied: a disabled server must answer isError=true'
    Write-Host 'PASS tools/call click denied (isError=true)'

    $probes = [ordered]@{
        press_key = @{ key = 'ctrl+a' }
        clipboard_read = @{}
        clipboard_write = @{ text = 'PixPilot smoke test' }
        clipboard_files = @{ paths = @($Exe) }
        screenshot = @{}
    }
    $id = 4
    foreach ($tool in $probes.Keys) {
        $step = "denied $tool"
        $id++
        Send-Rpc @{ jsonrpc = '2.0'; id = $id; method = 'tools/call'; params = @{ name = $tool; arguments = $probes[$tool] } }
        $r = Read-Reply $id
        Assert ($null -eq $r.error -and $r.result.isError -eq $true) "$tool was not refused"
        Assert ($null -eq $r.result.structuredContent -and $r.result.content[0].type -eq 'text') "$tool returned unexpected data"
        Write-Host "PASS $step"
    }

    $step = 'disconnect'
    $proc.StandardInput.Close()
    if (-not $proc.WaitForExit(10000)) { throw 'server did not exit on stdin EOF within 10 s' }
    if ($proc.ExitCode -ne 0) { throw "server exited with code $($proc.ExitCode)" }
    Write-Host "PASS disconnect (exit $($proc.ExitCode))"
    Write-Host 'SMOKE PASS'
    exit 0
}
catch {
    $err = $null
    try {
        if ($null -ne $proc) {
            if (-not $proc.HasExited) { $proc.Kill() }
            $t = $proc.StandardError.ReadToEndAsync()
            if ($t.Wait(2000)) { $err = $t.Result }
        }
    } catch { }
    Write-Error "SMOKE FAIL at step '$step': $_$(if ($err) { "`n--- stderr ---`n$err" })"
    exit 1
}
finally {
    try { if ($null -ne $proc -and -not $proc.HasExited) { $proc.Kill() } } catch { }
    try { if ($null -ne $proc) { $proc.Dispose() } } catch { }
}
