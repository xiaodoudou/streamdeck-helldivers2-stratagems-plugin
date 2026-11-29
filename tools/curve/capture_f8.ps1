param([int]$Minutes = 40)
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class K {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern short GetAsyncKeyState(int vk);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
}
'@
[K]::SetProcessDPIAware() | Out-Null
$dir = Join-Path (Split-Path -Parent $MyInvocation.MyCommand.Path) 'curve'
New-Item -ItemType Directory -Force $dir | Out-Null
$settings = Get-ChildItem "$env:APPDATA\Arrowhead\Helldivers2\saves\*_user_settings.config" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
$game = (Get-Process helldivers2 -ErrorAction Stop).Id
$end = (Get-Date).AddMinutes($Minutes)
Write-Host "press F8 in game to capture (until $($end.ToString('HH:mm')))"
$was = $false
while ((Get-Date) -lt $end) {
    $down = ([K]::GetAsyncKeyState(0x77) -band 0x8000) -ne 0
    if ($down -and -not $was) {
        $fg = 0
        [K]::GetWindowThreadProcessId([K]::GetForegroundWindow(), [ref]$fg) | Out-Null
        if ($fg -eq $game) {
            $text = Get-Content $settings.FullName -Raw
            $curve = [double]([regex]::Match($text, 'hud_curve = ([0-9.]+)').Groups[1].Value)
            $scale = [double]([regex]::Match($text, 'hud_scale = ([0-9.]+)').Groups[1].Value)
            $name = 'c{0:0.00}_s{1:0.00}_{2:HHmmss}.png' -f $curve, $scale, (Get-Date)
            $bmp = New-Object System.Drawing.Bitmap 2560, 1440
            $g = [System.Drawing.Graphics]::FromImage($bmp)
            $g.CopyFromScreen(0, 0, 0, 0, $bmp.Size)
            $bmp.Save((Join-Path $dir $name), [System.Drawing.Imaging.ImageFormat]::Png)
            $g.Dispose(); $bmp.Dispose()
            [console]::beep(1200, 120)
            Write-Host ("{0:HH:mm:ss} saved {1}" -f (Get-Date), $name)
        }
    }
    $was = $down
    Start-Sleep -Milliseconds 40
}
Write-Host 'done'
