# PixPilot opt-in local end-to-end window smoke test.
#
# Exercises the REAL consent path against the actual PixPilot.exe:
#   1. Creates a unique, harmless WinForms test window (editable text +
#      mouse event counters) on a dedicated STA thread.
#   2. Launches "PixPilot.exe mcp" with redirected stdio, initializes
#      MCP, verifies the disabled state refuses input.
#   3. Uses UIAutomation scoped to the launched PixPilot process's main
#      window (UIA patterns only, no OS keystrokes, no desktop clicks,
#      no WebView debugging) to pick the test window in the picker and
#      confirm the real consent dialog. The selected target must match
#      the unique title; anything ambiguous aborts the test.
#   4. Once status reports active with the exact authorized title and
#      the foreground window is the test-owned handle, drives click,
#      type_text (harmless marker) and drag over stdio MCP, checking the
#      observed counters / received text.
#   5. Calls stop and verifies input is refused again.
#
# Every wait is bounded; only test-owned resources are cleaned up. No
# window titles or typed text are printed.
#
#   powershell.exe -File scripts/window_smoke.ps1 -Exe C:\abs\path\PixPilot.exe
#
# Exit code 0 = pass, 1 = fail.
#Requires -Version 5.1
param(
    [Parameter(Mandatory = $true)]
    [string] $Exe,
    [int]    $TimeoutSec = 120
)
$ErrorActionPreference = 'Stop'
if (-not [IO.Path]::IsPathRooted($Exe)) {
    $Exe = Join-Path (Split-Path $PSScriptRoot -Parent) $Exe
}
if (-not (Test-Path $Exe)) { Write-Error "PixPilot exe not found: $Exe"; exit 1 }

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes

# ---------- test-owned target window (STA thread) ----------
$marker = "PP-SMOKE-$([Guid]::NewGuid().ToString('N').Substring(0, 12))"
$title  = "PixPilot smoke target $marker"

Add-Type -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Forms;

public static class SmokeTarget {
    public static IntPtr Hwnd = IntPtr.Zero;
    public static int Downs, Ups, Moves, Wheels;
    public static readonly ManualResetEventSlim Ready = new ManualResetEventSlim(false);
    static Form form; static TextBox box;

    public static Thread Start(string title) {
        var thread = new Thread(() => Run(title));
        thread.SetApartmentState(ApartmentState.STA);
        thread.IsBackground = true;
        thread.Start();
        return thread;
    }
    static void Run(string title) {
        var f = new Form {
            Text = title, StartPosition = FormStartPosition.Manual,
            Location = new Point(120, 120), ClientSize = new Size(520, 380),
        };
        var b = new TextBox { Multiline = true, Dock = DockStyle.Fill, ScrollBars = ScrollBars.Vertical };
        f.Controls.Add(b);
        b.MouseDown += (s, e) => Interlocked.Increment(ref Downs);
        b.MouseUp   += (s, e) => Interlocked.Increment(ref Ups);
        b.MouseMove += (s, e) => Interlocked.Increment(ref Moves);
        b.MouseWheel += (s, e) => Interlocked.Increment(ref Wheels);
        form = f; box = b;
        f.Shown += (s, e) => { Hwnd = f.Handle; b.Focus(); Ready.Set(); };
        Application.Run(f);
    }

    public static int[] Counters() { return new[] { Downs, Ups, Moves }; }
    public static bool HasText(string want) {
        return (bool)box.Invoke(new Func<bool>(() => box.Text.Contains(want)));
    }
    public static void Close() {
        try {
            if (form != null && form.IsHandleCreated)
                form.BeginInvoke((Action)(() => form.Close()));
        } catch { }
    }
}

public static class Fg {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
'@

# ---------- shared state ----------
$script:deadline = (Get-Date).AddSeconds($TimeoutSec)
$proc = $null
$uiThread = $null
$step = 'start'

function Assert($Cond, $What) { if (-not $Cond) { throw "assert failed: $What" } }

function Wait-Until([scriptblock] $Probe, [int] $Ms, [string] $What) {
    $end = (Get-Date).AddMilliseconds($Ms)
    if ($end -gt $script:deadline) { $end = $script:deadline }
    while ((Get-Date) -lt $end) {
        $v = & $Probe
        if ($v) { return $v }
        Start-Sleep -Milliseconds 150
    }
    throw "timeout waiting for: $What"
}

# ---------- MCP stdio helpers ----------
function Send-Rpc($Obj) {
    $proc.StandardInput.WriteLine(($Obj | ConvertTo-Json -Depth 10 -Compress))
    $proc.StandardInput.Flush()
}
function Read-Reply([int] $Id) {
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
        try { $m = $line | ConvertFrom-Json -ErrorAction Stop }
        catch { throw "invalid JSON on stdout: $($line.Substring(0, [Math]::Min(200, $line.Length)))" }
        if (($m.PSObject.Properties.Name -contains 'id') -and ($m.id -eq $Id)) { return $m }
        Write-Host "  (skip: $($line.Substring(0, [Math]::Min(120, $line.Length))))"
    }
}
$script:rpcId = 0
function Call-Tool([string] $Name, [hashtable] $Arguments = @{}) {
    $script:rpcId += 1
    Send-Rpc @{ jsonrpc = '2.0'; id = $script:rpcId; method = 'tools/call'
                params = @{ name = $Name; arguments = $Arguments } }
    Read-Reply $script:rpcId
}

# ---------- UIA helpers (scoped to the launched PixPilot process) ----------
function Uia-Root {
    Wait-Until { $proc.Refresh(); $proc.MainWindowHandle -ne [IntPtr]::Zero } 20000 'PixPilot main window' | Out-Null
    [System.Windows.Automation.AutomationElement]::FromHandle($proc.MainWindowHandle)
}
function Uia-FindAll($Root, $Type) {
    $cond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::ControlTypeProperty, $Type)
    @($Root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond) |
        ForEach-Object { $_ })
}
function Uia-ByName($Root, $Type, [string] $Exact) {
    @(Uia-FindAll $Root $Type | Where-Object { $_.Current.Name -ceq $Exact })
}
function Uia-ContainingMarker($Root, $Type) {
    @(Uia-FindAll $Root $Type | Where-Object { $_.Current.Name -like "*$marker*" })
}
function Uia-Invoke($El) {
    $El.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
}
function Require-Foreground {
    if ([Fg]::GetForegroundWindow() -ne [SmokeTarget]::Hwnd) {
        throw 'foreground window is not the test-owned window; refusing to send input'
    }
}

try {
    # ---- 1. test-owned window ----
    $step = 'test window'
    $uiThread = [SmokeTarget]::Start($title)
    Wait-Until { [SmokeTarget]::Ready.IsSet -and [SmokeTarget]::Hwnd -ne [IntPtr]::Zero } 15000 'test window handle' | Out-Null
    Write-Host 'PASS test window created'

    # ---- 2. launch PixPilot mcp ----
    $step = 'launch'
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    $psi.Arguments = 'mcp'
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
    Send-Rpc @{ jsonrpc = '2.0'; id = 99; method = 'initialize'; params = @{
        protocolVersion = '2025-03-26'; capabilities = @{};
        clientInfo = @{ name = 'pixpilot-window-smoke'; version = '0.1.0' } } }
    $r = Read-Reply 99
    Assert ($null -ne $r.result -and $null -eq $r.error) 'initialize failed'
    Send-Rpc @{ jsonrpc = '2.0'; method = 'notifications/initialized' }
    Write-Host 'PASS initialize'

    $step = 'verify disabled'
    $r = Call-Tool 'status'
    Assert ($r.result.structuredContent.state -eq 'disabled') 'status is not disabled on a fresh session'
    $r = Call-Tool 'click' @{ x = 1; y = 1 }
    Assert ($null -eq $r.error -and $r.result.isError -eq $true) 'click was not refused while disabled'
    Write-Host 'PASS disabled refusal'

    # ---- 3. real consent via UIA on the PixPilot window ----
    $step = 'consent ui'
    $root = Uia-Root
    # WebView2 may expose a control before its accessible name is ready.
    $combo = Wait-Until {
        $matchesByName = @(Uia-FindAll $root ([System.Windows.Automation.ControlType]::ComboBox) |
            Where-Object { $_.Current.IsEnabled -and $_.Current.Name -in @('Target window', "Fen$([char]0xea)tre cible") })
        if ($matchesByName.Count -eq 1) { $matchesByName[0] }
    } 15000 'named target window picker'
    $fr = $combo.Current.Name -eq "Fen$([char]0xea)tre cible"
    Assert ($combo.Current.Name -eq 'Target window' -or $fr) `
        "unexpected combo box (name not printed); aborting"
    Write-Host 'PASS picker found'

    $step = 'select target'
    # Prefer selecting an offscreen list item directly; fall back to
    # expanding the popup. Everything stays inside the PixPilot process.
    $item = @(Uia-ContainingMarker $combo ([System.Windows.Automation.ControlType]::ListItem))
    if ($item.Count -eq 0) {
        try { $combo.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern).Expand() } catch { }
        $item = Wait-Until {
            $m = @(Uia-ContainingMarker $root ([System.Windows.Automation.ControlType]::ListItem))
            if ($m.Count) { $m } else { $null }
        } 10000 'our unique window in the picker list'
    }
    Assert ($item.Count -eq 1) 'ambiguous picker: more than one entry matches the marker'
    $selected = $false
    try {
        $item[0].GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern).Select()
        $selected = $true
    } catch {
        try { Uia-Invoke $item[0]; $selected = $true } catch { }
    }
    Assert $selected 'could not select the test window entry'
    # Verify the picker now shows our unique title before granting.
    Wait-Until {
        $value = $combo.GetCurrentPropertyValue([System.Windows.Automation.ValuePattern]::ValueProperty)
        ($value -like "*$marker*") -or ($combo.Current.Name -like "*$marker*")
    } 5000 'picker shows selected target' | Out-Null
    try { $combo.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern).Collapse() } catch { }
    Write-Host 'PASS target selected'

    $step = 'grant button'
    $action = if ($fr) { "Autoriser le contr$([char]0xf4)le" } else { 'Grant control' }
    $grant = Wait-Until {
        $b = @(Uia-ByName $root ([System.Windows.Automation.ControlType]::Button) "$action$([char]0x2026)")
        if ($b.Count -and $b[0].Current.IsEnabled) { $b[0] } else { $null }
    } 10000 'enabled Grant control button'
    Uia-Invoke $grant

    $step = 'consent dialog'
    # The real consent dialog: a checkbox plus the exact confirm button,
    # and a scope line naming the selected window. All three must appear,
    # and the scope must contain our unique marker.
    $chk = Wait-Until {
        @(Uia-FindAll $root ([System.Windows.Automation.ControlType]::CheckBox))[0]
    } 10000 'consent checkbox'
    $scope = @(Uia-ContainingMarker $root ([System.Windows.Automation.ControlType]::Text))
    Assert ($scope.Count -ge 1) 'consent dialog does not name the selected window'
    $confirm = if ($fr) { 'Autoriser' } else { 'Grant control' }
    $ok = @(Uia-ByName $root ([System.Windows.Automation.ControlType]::Button) $confirm)
    Assert ($ok.Count -eq 1) 'consent confirm button missing or ambiguous'
    $chk.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Toggle()
    Wait-Until { $chk.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern).Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On } 5000 'checked consent box' | Out-Null
    Wait-Until { $ok[0].Current.IsEnabled } 5000 'enabled confirm button' | Out-Null
    Uia-Invoke $ok[0]
    Write-Host 'PASS consent confirmed'

    # ---- 4. active session ----
    $step = 'verify active'
    Wait-Until { (Call-Tool 'status').result.structuredContent.state -eq 'active' } 10000 'active session' | Out-Null
    $st = (Call-Tool 'status').result.structuredContent
    Assert ($st.state -eq 'active') 'status did not turn active'
    Assert ($st.scope -eq 'window') 'grant must be limited to the test window'
    Assert ($st.window.title -ceq $title) 'authorized window title is not our unique test window; aborting'
    Assert ($st.window.id.Split('.')[0] -eq [SmokeTarget]::Hwnd.ToInt64().ToString('x')) 'incorrect target HWND'
    Wait-Until { [Fg]::GetForegroundWindow() -eq [SmokeTarget]::Hwnd } 10000 'test window foreground' | Out-Null
    Write-Host 'PASS session active on test window'

    $step = 'move_mouse'
    Require-Foreground
    $r = Call-Tool 'move_mouse' @{ x = -1; y = 10 }
    Assert ($r.result.isError -eq $true) 'out-of-bounds move was not refused'
    Require-Foreground
    $r = Call-Tool 'move_mouse' @{ x = 42; y = 42 }
    Assert ($r.result.structuredContent.ok -eq $true) 'move_mouse failed'
    Write-Host 'PASS move and bounds check'

    $step = 'click'
    Require-Foreground
    $r = Call-Tool 'click' @{ x = 80; y = 60 }
    Assert ($null -eq $r.error -and $r.result.isError -ne $true) "click failed"
    Wait-Until { ($c = [SmokeTarget]::Counters()) -and $c[0] -ge 1 -and $c[1] -ge 1 } 8000 'mouse down/up counters' | Out-Null
    Write-Host 'PASS click observed'

    $step = 'window scope isolation'
    Require-Foreground
    $r = Call-Tool 'press_key' @{ key = 'ctrl+a' }
    Assert ($r.result.isError -eq $true) 'window mode accepted a desktop shortcut'
    Write-Host 'PASS desktop shortcut refused in window mode'

    $step = 'type_text'
    Require-Foreground
    $r = Call-Tool 'type_text' @{ text = 'PP-OK-7' }
    Assert ($null -eq $r.error -and $r.result.isError -ne $true) "type_text failed"
    Wait-Until { [SmokeTarget]::HasText('PP-OK-7') } 8000 'typed marker received' | Out-Null
    Write-Host 'PASS type_text observed'

    $step = 'press_key'
    Require-Foreground
    $r = Call-Tool 'press_key' @{ key = 'backspace' }
    Assert ($r.result.structuredContent.ok -eq $true) 'press_key failed'
    Wait-Until { [SmokeTarget]::HasText('PP-OK-') -and ![SmokeTarget]::HasText('PP-OK-7') } 3000 'backspace' | Out-Null
    Write-Host 'PASS key observed'

    $step = 'scroll'
    Require-Foreground
    $r = Call-Tool 'scroll' @{ x = 70; y = 45; steps = -1 }
    Assert ($r.result.structuredContent.ok -eq $true) 'scroll failed'
    Wait-Until { [SmokeTarget]::Wheels -gt 0 } 3000 'mouse wheel event' | Out-Null
    Write-Host 'PASS scroll observed'

    $step = 'drag'
    Require-Foreground
    $before = [SmokeTarget]::Counters()
    $r = Call-Tool 'drag' @{ x1 = 40; y1 = 40; x2 = 260; y2 = 120 }
    Assert ($null -eq $r.error -and $r.result.isError -ne $true) "drag failed"
    Wait-Until {
        $c = [SmokeTarget]::Counters()
        $c[0] -ge $before[0] + 1 -and $c[1] -ge $before[1] + 1 -and $c[2] -gt $before[2]
    } 8000 'drag counters' | Out-Null
    Write-Host 'PASS drag observed'

    $step = 'stop'
    $r = Call-Tool 'stop'
    Assert ($r.result.structuredContent.state -eq 'disabled') 'stop did not end the session'
    $r = Call-Tool 'click' @{ x = 80; y = 60 }
    Assert ($null -eq $r.error -and $r.result.isError -eq $true) 'click was not refused after stop'
    Write-Host 'PASS stop + refusal'

    $step = 'disconnect'
    $proc.StandardInput.Close()
    if (-not $proc.WaitForExit(15000)) { throw 'server did not exit on stdin EOF within 15 s' }
    Assert ($proc.ExitCode -eq 0) 'nonzero server exit'
    Write-Host "PASS disconnect (exit $($proc.ExitCode))"
    Write-Host 'WINDOW SMOKE PASS'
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
    Write-Error "WINDOW SMOKE FAIL at step '$step': $_$(if ($err) { "`n--- stderr ---`n$err" })"
    exit 1
}
finally {
    try { if ($null -ne $proc -and -not $proc.HasExited) { $proc.Kill() } } catch { }
    try { if ($null -ne $proc) { $proc.Dispose() } } catch { }
    try { [SmokeTarget]::Close() } catch { }
    if ($null -ne $uiThread) { [void]$uiThread.Join(3000) }
}
