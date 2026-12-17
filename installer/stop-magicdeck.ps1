$ErrorActionPreference = 'SilentlyContinue'
$rootRaw = $env:MD_INSTDIR
if ([string]::IsNullOrWhiteSpace($rootRaw)) {
    exit 0
}
$root = [IO.Path]::GetFullPath($rootRaw).TrimEnd('\') + '\'
$taskkill = Join-Path ([Environment]::GetFolderPath('System')) 'taskkill.exe'

function Get-InstdirPids([string]$name) {
    $ids = @()
    foreach ($p in [Diagnostics.Process]::GetProcessesByName($name)) {
        try {
            if ($p.Id -ne $PID -and $p.MainModule.FileName.StartsWith($root, [StringComparison]::OrdinalIgnoreCase) -and ($ids -notcontains $p.Id)) {
                $ids += $p.Id
            }
        } catch {}
    }
    foreach ($w in (Get-CimInstance Win32_Process -Filter ("Name='" + $name + ".exe'"))) {
        if ($w.ExecutablePath -and $w.ExecutablePath.StartsWith($root, [StringComparison]::OrdinalIgnoreCase) -and [int]$w.ProcessId -ne $PID -and ($ids -notcontains [int]$w.ProcessId)) {
            $ids += [int]$w.ProcessId
        }
    }
    return $ids
}

try {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class MdWinClose
{
    public delegate bool EnumProc(IntPtr h, IntPtr l);

    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EnumProc cb, IntPtr l);

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);

    [DllImport("user32.dll")]
    public static extern bool PostMessageW(IntPtr h, uint msg, IntPtr w, IntPtr l);

    public static void ClosePid(int targetPid)
    {
        EnumWindows((h, l) =>
        {
            uint p;
            GetWindowThreadProcessId(h, out p);
            if (p == (uint)targetPid)
            {
                PostMessageW(h, 0x0010, IntPtr.Zero, IntPtr.Zero);
            }
            return true;
        }, IntPtr.Zero);
    }
}
'@
} catch {}

function Stop-InstdirTarget([string]$name, [int]$waitMs) {
    $pids = @(Get-InstdirPids $name)
    if ($pids.Count -eq 0) {
        return
    }
    foreach ($id in $pids) {
        try { ([Diagnostics.Process]::GetProcessById($id)).CloseMainWindow() | Out-Null } catch {}
        try { [MdWinClose]::ClosePid($id) } catch {}
        & $taskkill /PID $id /T 2>$null | Out-Null
    }
    $steps = [Math]::Max(1, [int]($waitMs / 100))
    for ($i = 0; $i -lt $steps; $i++) {
        if (@(Get-InstdirPids $name).Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 100
    }
    $rem = @(Get-InstdirPids $name)
    foreach ($id in $rem) {
        & $taskkill /F /PID $id /T 2>$null | Out-Null
    }
    for ($i = 0; $i -lt 6; $i++) {
        if (@(Get-InstdirPids $name).Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 100
    }
}

Stop-InstdirTarget 'MagicDeck.UI' 800
Stop-InstdirTarget 'magic-deck' 1500
Stop-InstdirTarget 'MagicDeck' 2500

try {
    $muiPath = 'Software\Classes\Local Settings\Software\Microsoft\Windows\Shell\MuiCache'
    $muiKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($muiPath, $true)
    if ($null -ne $muiKey) {
        try {
            foreach ($valName in @($muiKey.GetValueNames())) {
                if ($valName -and $valName.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) {
                    $muiKey.DeleteValue($valName, $false)
                }
            }
        } finally {
            $muiKey.Dispose()
        }
    }
} catch {}
