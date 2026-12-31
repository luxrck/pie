# Run from the repository root after cargo build -p pie-cu. Requires an interactive desktop.
# -InputTests also exercises WinForms controls which can activate their own window.
param([string] $Binary = 'target/debug/pie-cu.exe', [switch] $InputTests)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public class PieTestWin {
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int n);
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int d, int flags);
    [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(long xy);
    [DllImport("user32.dll")] public static extern IntPtr SetFocus(IntPtr h);
}
'@

function New-TestWindow($name, $color) {
    $form = [System.Windows.Forms.Form]::new()
    $form.Text = $name
    $form.BackColor = $color
    $form.ShowInTaskbar = $false
    # SWP_NOACTIVATE and SW_SHOWNOACTIVATE
    [void][PieTestWin]::SetWindowPos($form.Handle, [IntPtr]::Zero, 120, 100, 400, 260, 16)
    [void][PieTestWin]::ShowWindow($form.Handle, 4)
    $form.Refresh()
    [System.Windows.Forms.Application]::DoEvents()
    return $form
}

function Assert-Frame($shot, $color) {
    if (!$shot.path) { throw "Missing frame $shot" }
    $bmp = [System.Drawing.Bitmap]::new($shot.path)
    try {
        if ($bmp.Width -ne 200 -or $bmp.Height -ne $shot.height -or
            $bmp.GetPixel($bmp.Width/2, $bmp.Height/2).Name -ne $color) {
            throw "Unexpected frame $shot"
        }
    } finally {
        $bmp.Dispose()
        Remove-Item -LiteralPath $shot.path
    }
}

function Pump-Messages {
    [System.Windows.Forms.Application]::DoEvents()
}

function Read-Reply {
    $line = $p.StandardOutput.ReadLineAsync()
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while (!$line.IsCompleted -and $timer.ElapsedMilliseconds -lt 10000) {
        Pump-Messages
        Start-Sleep -Milliseconds 5
    }
    Pump-Messages
    if (!$line.IsCompleted -or !$line.Result) { throw 'Missing attach reply' }
    return $line.Result | ConvertFrom-Json
}

function Send-Request($request) {
    $p.StandardInput.WriteLine(($request | ConvertTo-Json -Compress))
    Read-Reply
}

function Test-Observation {
    $check = [System.Windows.Forms.CheckBox]::new()
    $check.Checked = $true
    $bar = [System.Windows.Forms.TrackBar]::new()
    $bar.Value = 7
    $bar.Top = 38
    $combo = [System.Windows.Forms.ComboBox]::new()
    $combo.Top = 100
    $dialog = [System.Windows.Forms.Form]::new()
    try {
        $red.Controls.AddRange(@($check, $bar, $combo))
        $red.Refresh()
        $dialog.Text = 'Pie separate dialog'
        $dialog.Owner = $red
        $red.Enabled = $false
        [void][PieTestWin]::ShowWindow($dialog.Handle, 4)
        Pump-Messages
        $tree = Send-Request @{op='tree';depth=5}
        if ($tree.nodes[0].enabled -or ($tree.nodes | Where-Object name -eq $dialog.Text)) {
            throw "Owned dialog leaked into pinned window $tree"
        }
        foreach ($pair in @(@('UIACheckBox','checked'), @('UIAComboBox','collapsed'), @('UIASlider','[0-9]'))) {
            if (!($tree.nodes | Where-Object { $_.role -eq $pair[0] -and $_.value -match $pair[1] })) {
                throw "Missing control state $pair $tree"
            }
        }
    } finally {
        $dialog.Dispose()
        $red.Enabled = $true
        $check.Dispose()
        $bar.Dispose()
        $combo.Dispose()
        Pump-Messages
    }
    Write-Host 'Passed UIA states and dialog isolation'
}

function Test-Background {
    # The covering form belongs to the same process. Don't click through it.
    $blocked = Send-Request @{action='click'; x=80; y=60}
    if ($blocked.error -ne 'point_obscured') { throw "Click through overlay $blocked" }
    $blue.Dispose()
    $assemblies = [System.Windows.Forms.Form].Assembly.Location, [System.Windows.Forms.Message].Assembly.Location
    Add-Type -ReferencedAssemblies ($assemblies | Select-Object -Unique) -TypeDefinition @'
using System;
using System.Windows.Forms;
public class PieInputFilter : IMessageFilter {
    public IntPtr Target;
    public string Events = "";
    public bool PreFilterMessage(ref Message msg) {
        if (msg.HWnd != Target) return false;
        switch (msg.Msg) {
            case 0x100: Events += "down" + msg.WParam + " "; return true;
            case 0x101: Events += "up" + msg.WParam + " "; return true;
            case 0x201: Events += "click" + msg.WParam + " "; return true;
            case 0x202: Events += "release" + msg.WParam + " "; return true;
        }
        return false;
    }
}
'@
    $filter = [PieInputFilter]::new()
    $filter.Target = $red.Handle
    [System.Windows.Forms.Application]::AddMessageFilter($filter)
    try {
        foreach ($modifier in 'alt','win') {
            $blocked = Send-Request @(
                @{action='click'; x=80; y=60}
                @{action='drag'; x1=80; y1=60; x2=90; y2=65; modifiers=@($modifier)}
            )
            if ($blocked.error -ne 'action[1]: background_modifier_unsupported' -or $filter.Events) {
                throw "Batch preflight failed $blocked $($filter.Events)"
            }
        }
        $combo = Send-Request @{action='click'; x=80; y=60; modifiers=@('ctrl','shift')}
        if ($combo.via -ne 'post_message' -or $filter.Events -ne 'click13 release12 ') {
            throw "Modifier delivery failed $combo $($filter.Events)"
        }
    } finally {
        [System.Windows.Forms.Application]::RemoveMessageFilter($filter)
    }

    $button = [System.Windows.Forms.Button]::new()
    $button.Text = 'PieInvoke'
    $button.Add_Click({ $red.Tag = 'pressed' })
    $red.Controls.Add($button)
    $button.Show()
    $red.Refresh()
    [System.Windows.Forms.Application]::DoEvents()
    $tree = Send-Request @{op='tree';depth=4}
    $node = $tree.nodes | Where-Object name -eq 'PieInvoke' | Select-Object -First 1
    if ($node.role -ne "UIAButton") { throw "Missing button $tree" }
    $reply = Send-Request @{action='press';node=$node.id}
    if ($reply.via -ne 'uia_background' -or $red.Tag -ne 'pressed') { throw "Press failed $reply" }
    $button.Dispose()
    $events = [System.Collections.Generic.List[string]]::new()
    $red.Add_MouseMove({ param($sender,$e) $events.Add("move $($e.Button)") })
    $red.Add_MouseDown({ param($sender,$e) $events.Add("down $($e.Button)") })
    $red.Add_MouseUp({ param($sender,$e) $events.Add("up $($e.Button)") })
    $red.Add_MouseWheel({ param($sender,$e) $events.Add("wheel $($e.Delta)") })
    $actions = @(
        @{action='move';x=80;y=60}
        @{action='click';x=80;y=60;button='right'}
        @{action='drag';x1=80;y1=60;x2=100;y2=65}
        @{action='scroll';x=80;y=60;dy=-2}
    )
    $results = Send-Request $actions
    if ($results.Count -ne 4 -or ($results | Where-Object via -ne 'post_message')) {
        throw "Pointer dispatch failed $results"
    }
    foreach ($event in 'move None','down Right','up Right','down Left','up Left','wheel -240') {
        if (!$events.Contains($event)) { throw "Missing event $event" }
    }
    $edit = [System.Windows.Forms.TextBox]::new()
    $red.Controls.Add($edit)
    $edit.Show()
    $red.Refresh()
    [System.Windows.Forms.Application]::DoEvents()
    $click = Send-Request @{action='click';x=15;y=20}
    if ($click.via -ne 'post_message') { throw "Edit click failed $click" }
    $tree = Send-Request @{op='tree';depth=4}
    $field = $tree.nodes | Where-Object role -eq 'UIATextField' | Select-Object -First 1
    if (!$field.focused) { throw "Missing edit focus $tree" }
    $press = Send-Request @{action='press';node=$field.id}
    if ($press.error -ne 'uia_press_unsupported') { throw "Unexpected Edit press result $press" }
    $text = 'Pie测试'
    $typed = Send-Request @{action='type';text=$text}
    if ($typed.via -ne 'post_message' -or $edit.Text -ne $text) { throw "Typing failed $typed" }
    $key = Send-Request @{action='key';key='backspace'}
    if ($key.via -ne 'post_message' -or $edit.Text -ne 'Pie测') { throw "Backspace failed $key" }
    $lines = "甲`n`n乙`r`n丙`r丁`n"
    $blocked = Send-Request @{action='type';text=$lines}
    if ($blocked.error -ne 'multiline_unsupported' -or $edit.Text -ne 'Pie测') { throw "Single-line guard failed $blocked" }
    $edit.PasswordChar = '*'
    $blocked = Send-Request @{action='type';text='denied'}
    if ($blocked.error -ne 'protected_node' -or $edit.Text -ne 'Pie测') { throw "Password guard failed $blocked" }
    $edit.Dispose()

    $multi = [System.Windows.Forms.TextBox]::new()
    $multi.Multiline = $true
    $multi.AcceptsReturn = $true
    $red.Controls.Add($multi)
    $multi.Show()
    Pump-Messages
    $null = Send-Request @{action='click';x=15;y=25}
    $typed = Send-Request @{action='type';text=$lines}
    if ($typed.via -ne 'post_message' -or $multi.Text -ne "甲`r`n`r`n乙`r`n丙`r`n丁`r`n") {
        throw "Multiline Edit failed $typed $($multi.Text | ConvertTo-Json -Compress)"
    }
    $multi.Dispose()

    $rich = [System.Windows.Forms.RichTextBox]::new()
    $red.Controls.Add($rich)
    $rich.Show()
    $red.Refresh()
    [System.Windows.Forms.Application]::DoEvents()
    $null = Send-Request @{action='click';x=15;y=25}
    $typed = Send-Request @{action='type';text=$text}
    if ($typed.via -ne 'post_message' -or $rich.Text -ne $text) { throw "RichEdit failed $typed" }
    $rich.Clear()
    $typed = Send-Request @{action='type';text=$lines}
    if ($typed.via -ne 'post_message' -or $rich.Text -ne "甲`n`n乙`n丙`n丁`n") {
        throw "Multiline RichEdit failed $typed $($rich.Text | ConvertTo-Json -Compress)"
    }

    # Two distinct fields rule out the single-editor fallback. Clear only the
    # fixture thread's focus, then send a separate request through this attach.
    $other = [System.Windows.Forms.TextBox]::new()
    $other.Top = 130
    $red.Controls.Add($other)
    $other.Show()
    $rich.Clear()
    Pump-Messages
    $null = Send-Request @{action='click';x=15;y=25}
    [void][PieTestWin]::SetFocus([IntPtr]::Zero)
    $null = Send-Request @{action='wait';ms=30}
    $null = Send-Request @{op='tree';depth=4}
    $typed = Send-Request @{action='type';text='pinned'}
    if ($typed.via -ne 'post_message' -or $rich.Text -ne 'pinned' -or $other.Text) {
        throw "Lost the clicked editor across requests $typed"
    }
    if (!$other.Focus()) { throw 'Cannot focus the second field' }
    $blocked = Send-Request @{action='type';text='wrong'}
    if ($blocked.error -ne 'focus_window_mismatch' -or $rich.Text -ne 'pinned' -or $other.Text) {
        throw "Redirected text after focus moved $blocked"
    }
    $other.Dispose()
    $rich.Dispose()

    $list = [System.Windows.Forms.ListBox]::new()
    $list.Items.AddRange([object[]]@('one','two','three'))
    $red.Controls.Add($list)
    $list.Show()
    $red.Refresh()
    [System.Windows.Forms.Application]::DoEvents()
    $null = Send-Request @{action='click';x=15;y=25}
    $list.SelectedIndex = 0
    $key = Send-Request @{action='key';key='down'}
    if ($key.via -ne 'post_message' -or $list.SelectedIndex -ne 1) { throw "List navigation failed $key" }
    $tree = Send-Request @{op='tree';depth=4}
    if (!($tree.nodes | Where-Object { $_.name -eq 'two' -and $_.value -eq 'selected' })) {
        throw "Missing list selection $tree"
    }
    $list.Dispose()
    Write-Host 'Passed background input'
}

function Test-WpfInput {
    Add-Type -AssemblyName PresentationFramework
    $window = [System.Windows.Window]::new()
    $window.Title = 'Pie CU WPF input fixture'
    $window.Width = 320
    $window.Height = 160
    $panel = [System.Windows.Controls.StackPanel]::new()
    $edit = [System.Windows.Controls.TextBox]::new()
    $password = [System.Windows.Controls.PasswordBox]::new()
    [void]$panel.Children.Add($edit)
    [void]$panel.Children.Add($password)
    $window.Content = $panel
    $p = $null
    try {
        $window.Show()
        function Pump-Messages {
            $frame = [System.Windows.Threading.DispatcherFrame]::new()
            [void]$window.Dispatcher.BeginInvoke([System.Windows.Threading.DispatcherPriority]::Background,[Action]{ $frame.Continue = $false })
            [System.Windows.Threading.Dispatcher]::PushFrame($frame)
        }
        $hwnd = [System.Windows.Interop.WindowInteropHelper]::new($window).Handle
        $si.Arguments = "attach --window ${PID}:$($hwnd.ToInt64()) --idle-secs 10"
        $p = [System.Diagnostics.Process]::Start($si)
        if ((Read-Reply).event -ne 'attached') { throw 'WPF attach failed' }
        if (!$edit.Focus()) { throw 'WPF fixture could not focus its editor' }
        $typed = Send-Request @{action='type';text='Pie测试'}
        if ($typed.via -ne 'post_message' -or $edit.Text -ne 'Pie测试') { throw "WPF input failed $typed text=$($edit.Text)" }
        if (!$password.Focus()) { throw 'WPF fixture could not focus its password field' }
        $blocked = Send-Request @{action='type';text='denied'}
        if ($blocked.error -ne 'protected_node' -or $password.Password.Length) { throw "WPF password guard failed $blocked" }
        $null = Send-Request @{op='close'}
        Write-Host 'Passed WPF input'
    } finally {
        if ($p) { $p.StandardInput.Dispose(); $p.Dispose() }
        $window.Close()
    }
}

$cu = (Resolve-Path $Binary).Path
$red = New-TestWindow 'pie-test-red' 'Red'
try {
    $blue = New-TestWindow 'pie-test-blue' 'Blue'
    $id = "${PID}:$($red.Handle.ToInt64())"
    Start-Sleep -Milliseconds 350
    if ([PieTestWin]::WindowFromPoint(([long]230 -shl 32) + 320) -ne $blue.Handle) {
        throw 'The blue test window must cover the red one'
    }
    Assert-Frame (& $cu screenshot --window $id --width 200 | ConvertFrom-Json) 'ffff0000'
    $si = [System.Diagnostics.ProcessStartInfo]::new($cu, "attach --window $id --width 200 --idle-secs 6")
    $si.StandardInputEncoding = [System.Text.UTF8Encoding]::new($false)
    $si.UseShellExecute = $false
    $si.RedirectStandardInput = $true
    $si.RedirectStandardOutput = $true
    foreach ($mode in 'close', 'resize', 'destroy') {
        $p = [System.Diagnostics.Process]::Start($si)
        try {
            if ((Read-Reply).event -ne 'attached') { throw 'Attach failed' }
            switch ($mode) {
                'close' {
                    $first = Send-Request @{op='screenshot'}
                    Assert-Frame $first 'ffff0000'
                    Test-Observation
                    if ($InputTests) { Test-Background }
                    [void][PieTestWin]::ShowWindow($red.Handle, 7)
                    [System.Windows.Forms.Application]::DoEvents()
                    $paused = Send-Request @{op='screenshot'}
                    if ($paused.error -ne 'window_minimized') { throw "Minimized capture returned stale data $paused" }
                    $red.BackColor = 'Lime'
                    [void][PieTestWin]::ShowWindow($red.Handle, 4)
                    $red.Refresh()
                    [System.Windows.Forms.Application]::DoEvents()
                    Start-Sleep -Milliseconds 350
                    $next = Send-Request @{op='screenshot'; after=$first.seq; wait_ms=1500}
                    Assert-Frame $next 'ff00ff00'
                    if ($next.seq -le $first.seq) { throw 'Stale sequence number' }
                    $timeout = Send-Request @{op='screenshot'; after=99999999; wait_ms=80}
                    if ($timeout.error -ne 'frame_timeout') { throw 'Missing frame timeout' }
                    $red.Left += 40
                    $moved = Send-Request @{op='screenshot'}
                    Assert-Frame $moved 'ff00ff00'
                    if ($moved.bounds.x -eq $next.bounds.x) { throw 'Stale origin' }
                    $end = Send-Request @{op='close'}
                    if ($end.reason -ne 'close') { throw "Close failed $end" }
                }
                'resize' {
                    $red.Width += 40
                    $end = Read-Reply
                    if ($end.reason -ne 'stale_frame') { throw "Resize failed $end" }
                }
                'destroy' {
                    $red.Dispose()
                    $end = Read-Reply
                    if ($end.reason -notin 'window_not_found','stream_stopped') { throw "Destroy failed $end" }
                }
            }
            if ($end.event -ne 'detached' -or !$p.WaitForExit(5000) -or $p.ExitCode) {
                throw "Detach failed $end"
            }
            Write-Host "Passed $mode"
        } finally {
            $p.StandardInput.Dispose()
            $p.Dispose()
        }
    }
} finally {
    if ($blue) { $blue.Dispose() }
    $red.Dispose()
}
if ($InputTests) { Test-WpfInput }
