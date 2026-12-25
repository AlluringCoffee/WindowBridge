# Read-only environment discovery for WindowBridge (Windows side).
# Prints a Markdown section to stdout. Never changes system state.
# Compatible with Windows PowerShell 5.1.
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\discover.ps1

$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'

function Invoke-Section {
    param([string]$Title, [scriptblock]$Body)
    Write-Output ''
    Write-Output "### $Title"
    Write-Output ''
    try {
        & $Body
    } catch {
        Write-Output "- unavailable ($($_.Exception.Message))"
    }
}

function Get-ToolVersion {
    param([string]$Name, [string[]]$ExtraDirs = @())
    $exe = $null
    $cmd = Get-Command $Name -ErrorAction SilentlyContinue
    if ($cmd) { $exe = $cmd.Source }
    if (-not $exe) {
        foreach ($d in $ExtraDirs) {
            $p = Join-Path $d "$Name.exe"
            if (Test-Path -LiteralPath $p) { $exe = $p; break }
        }
    }
    if (-not $exe) { return 'not found' }
    $out = cmd /c "`"$exe`" --version 2>&1"
    $code = $LASTEXITCODE
    $first = @($out) | Select-Object -First 1
    if ($code -ne 0) { return "unavailable (exit ${code}: $first) at $exe" }
    return "$first  ($exe)"
}

# ---- Display / DPI P/Invoke helper (read-only queries) ----
if (-not ('WbDisplayProbe' -as [type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public class WbDisplayProbe {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct MONITORINFOEX {
        public int cbSize;
        public RECT rcMonitor;
        public RECT rcWork;
        public uint dwFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
        public string szDevice;
    }

    public class Info {
        public string Device;
        public RECT Bounds;
        public RECT Work;
        public bool Primary;
        public uint DpiX;
        public uint DpiY;
        public bool DpiOk;
    }

    public delegate bool MonitorEnumProc(IntPtr hMonitor, IntPtr hdc, ref RECT lprcMonitor, IntPtr dwData);

    [DllImport("user32.dll")]
    public static extern bool SetProcessDpiAwarenessContext(IntPtr value);

    [DllImport("user32.dll")]
    public static extern bool EnumDisplayMonitors(IntPtr hdc, IntPtr lprcClip, MonitorEnumProc lpfnEnum, IntPtr dwData);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern bool GetMonitorInfo(IntPtr hMonitor, ref MONITORINFOEX lpmi);

    [DllImport("shcore.dll")]
    public static extern int GetDpiForMonitor(IntPtr hmonitor, int dpiType, out uint dpiX, out uint dpiY);

    public static List<Info> Get() {
        var result = new List<Info>();
        try { SetProcessDpiAwarenessContext(new IntPtr(-4)); } catch { }
        MonitorEnumProc proc = delegate (IntPtr hMon, IntPtr hdc, ref RECT rc, IntPtr data) {
            var mi = new MONITORINFOEX();
            mi.cbSize = Marshal.SizeOf(typeof(MONITORINFOEX));
            var info = new Info();
            if (GetMonitorInfo(hMon, ref mi)) {
                info.Device = mi.szDevice;
                info.Bounds = mi.rcMonitor;
                info.Work = mi.rcWork;
                info.Primary = (mi.dwFlags & 1) != 0;
            }
            uint dx, dy;
            try {
                int hr = GetDpiForMonitor(hMon, 0, out dx, out dy);
                info.DpiX = dx; info.DpiY = dy; info.DpiOk = (hr == 0);
            } catch { info.DpiOk = false; }
            result.Add(info);
            return true;
        };
        EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, proc, IntPtr.Zero);
        GC.KeepAlive(proc);
        return result;
    }
}
"@
}

$hostName = [System.Net.Dns]::GetHostName()
$regCv = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'

Write-Output "## $hostName (Windows)"
Write-Output ''
Write-Output "- Hostname: $hostName"
Write-Output "- Generated: $((Get-Date).ToString('yyyy-MM-ddTHH:mm:ssK'))"

Invoke-Section 'OS' {
    $os = Get-CimInstance -ClassName Win32_OperatingSystem
    $cv = Get-ItemProperty -Path $regCv
    Write-Output "- OS: $($os.Caption)"
    Write-Output "- Display version: $($cv.DisplayVersion)"
    Write-Output "- Build: $($cv.CurrentBuild).$($cv.UBR)"
    $build = [int]$cv.CurrentBuild
    if ($build -ge 26100) {
        Write-Output "- WGC dirty-region API (24H2+, build >= 26100): available"
    } else {
        Write-Output "- WGC dirty-region API (24H2+, build >= 26100): not available"
    }
}

Invoke-Section 'CPU and memory' {
    $cpu = (Get-CimInstance -ClassName Win32_Processor | Select-Object -First 1).Name
    $ram = Get-CimInstance -ClassName Win32_ComputerSystem
    $gb = [math]::Round($ram.TotalPhysicalMemory / 1GB, 1)
    Write-Output "- CPU: $($cpu.Trim())"
    Write-Output "- RAM total: $gb GB"
}

Invoke-Section 'GPU' {
    if (-not (Get-Command nvidia-smi -ErrorAction SilentlyContinue)) {
        Write-Output '- nvidia-smi: not found (no NVIDIA driver tools)'
        return
    }
    $out = cmd /c 'nvidia-smi --query-gpu=name,driver_version,memory.total --format=csv,noheader 2>&1'
    $code = $LASTEXITCODE
    if ($code -ne 0) { Write-Output "- unavailable (nvidia-smi exit ${code}: $(@($out) -join ' '))"; return }
    foreach ($line in @($out)) { Write-Output "- GPU: $line" }
}

Invoke-Section 'Displays' {
    $mons = $null
    try { $mons = [WbDisplayProbe]::Get() } catch { $mons = $null }
    if ($mons -and $mons.Count -gt 0) {
        Write-Output '| Device | Bounds (physical px) | Work area | Primary | Effective DPI | Scale |'
        Write-Output '|---|---|---|---|---|---|'
        foreach ($m in $mons) {
            $b = $m.Bounds; $w = $m.Work
            $bounds = "{0},{1} {2}x{3}" -f $b.Left, $b.Top, ($b.Right - $b.Left), ($b.Bottom - $b.Top)
            $work = "{0},{1} {2}x{3}" -f $w.Left, $w.Top, ($w.Right - $w.Left), ($w.Bottom - $w.Top)
            if ($m.DpiOk) {
                $dpi = [string]$m.DpiX
                $scale = [string][math]::Round($m.DpiX / 96 * 100) + '%'
            } else {
                $dpi = 'unknown'; $scale = 'unknown'
            }
            $prim = if ($m.Primary) { 'yes' } else { 'no' }
            Write-Output "| $($m.Device) | $bounds | $work | $prim | $dpi | $scale |"
        }
    } else {
        Write-Output '- Monitor enumeration via user32 failed; falling back to registry.'
        $wm = Get-ItemProperty -Path 'HKCU:\Control Panel\Desktop\WindowMetrics' -ErrorAction Stop
        $applied = [int]$wm.AppliedDPI
        Write-Output "- Registry AppliedDPI: $applied (scale $([math]::Round($applied / 96 * 100))%)"
    }
}

Invoke-Section 'Network' {
    $ads = Get-NetAdapter | Where-Object { $_.Status -eq 'Up' }
    if (-not $ads) { Write-Output '- No adapters with status Up.' }
    foreach ($a in $ads) {
        $ips = (Get-NetIPAddress -InterfaceIndex $a.ifIndex -AddressFamily IPv4 -ErrorAction SilentlyContinue | ForEach-Object { $_.IPAddress }) -join ', '
        if (-not $ips) { $ips = 'none' }
        Write-Output "- $($a.Name): $($a.InterfaceDescription); link speed $($a.LinkSpeed); IPv4 $ips"
    }
    $profiles = Get-NetConnectionProfile -ErrorAction SilentlyContinue
    foreach ($p in $profiles) {
        Write-Output "- Connection profile '$($p.Name)' on $($p.InterfaceAlias): NetworkCategory $($p.NetworkCategory)"
    }
    if (-not $profiles) { Write-Output '- Connection profile: unavailable (no profile returned)' }
}

Invoke-Section 'Reachability to linux-ai' {
    try {
        $r = Test-Connection -ComputerName linux-ai -Count 4 -ErrorAction Stop
        $avg = ($r | Measure-Object -Property ResponseTime -Average).Average
        Write-Output ("- Ping linux-ai: average RTT {0:N1} ms over {1} replies" -f $avg, @($r).Count)
    } catch {
        Write-Output "- Ping linux-ai: unavailable ($($_.Exception.Message))"
    }
    if (-not (Get-Command ssh -ErrorAction SilentlyContinue)) {
        Write-Output '- SSH key auth to linux-ai: unavailable (ssh not found)'
    } else {
        $sshOut = cmd /c 'ssh -o BatchMode=yes -o ConnectTimeout=4 linux-ai true 2>&1'
        $sshCode = $LASTEXITCODE
        if ($sshCode -eq 0) {
            Write-Output '- SSH key auth to linux-ai: key auth OK'
        } else {
            Write-Output "- SSH key auth to linux-ai: failed (exit ${sshCode}):$(@($sshOut) -join ' ')"
        }
    }
}

Invoke-Section 'KVM (Barrier / Input Leap / Deskflow / Synergy)' {
    $procs = Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -match 'barrier|input-leap|deskflow|synergy' }
    if (-not $procs) { Write-Output '- No KVM processes running.' }
    foreach ($p in $procs) {
        $path = $null
        try { $path = $p.Path } catch { $path = $null }
        $ver = 'unknown'
        if ($path) {
            try { $ver = (Get-Item -LiteralPath $path).VersionInfo.FileVersion } catch { $ver = 'unknown' }
        } else { $path = 'path not accessible' }
        $role = switch -Regex ($p.ProcessName) {
            '^barriers$' { 'server'; break }
            '^barrierc$' { 'client'; break }
            default { 'unknown' }
        }
        Write-Output "- $($p.ProcessName) (pid $($p.Id)): role $role; version $ver; path $path"
    }

    $dirs = @("$env:LOCALAPPDATA\Barrier", "$env:APPDATA\Barrier", "$env:USERPROFILE\AppData\Local\Barrier", 'C:\ProgramData\Barrier') | Select-Object -Unique
    $files = @()
    foreach ($d in $dirs) {
        if (Test-Path -LiteralPath $d) {
            $files += Get-ChildItem -LiteralPath $d -Recurse -File -ErrorAction SilentlyContinue | Where-Object { $_.Extension -in '.conf', '.sgc' }
        }
    }
    if (-not $files) { Write-Output '- No Barrier config files (*.conf, *.sgc) found in the standard locations.' }
    foreach ($f in $files) {
        Write-Output "- Config file: $($f.FullName)"
        $lines = @(Get-Content -LiteralPath $f.FullName -ErrorAction SilentlyContinue)
        $start = -1
        for ($i = 0; $i -lt $lines.Count; $i++) {
            if ($lines[$i] -match '^\s*section:\s*links') { $start = $i; break }
        }
        if ($start -ge 0) {
            $block = @()
            for ($j = $start; $j -lt $lines.Count; $j++) {
                $block += $lines[$j]
                if ($j -gt $start -and $lines[$j] -match '^\s*end\s*$') { break }
            }
            Write-Output ''
            Write-Output '```'
            foreach ($l in $block) { Write-Output $l }
            Write-Output '```'
            Write-Output ''
        } else {
            Write-Output '  - no "section: links" block found'
        }
    }

    $reg = 'HKCU:\Software\Debauchee\Barrier'
    if (Test-Path -LiteralPath $reg) {
        Write-Output "- Registry $reg settings:"
        $item = Get-ItemProperty -LiteralPath $reg
        foreach ($prop in $item.PSObject.Properties) {
            if ($prop.Name -match '^PS') { continue }
            if ($prop.Name -match '(?i)key|cert|ssl|password|secret|token') { continue }
            if ($prop.Value -is [byte[]]) { continue }
            Write-Output "  - $($prop.Name) = $($prop.Value)"
        }
    } else {
        Write-Output "- Registry ${reg}: not present"
    }
}

Invoke-Section 'Toolchains' {
    $cargoBin = "$env:USERPROFILE\.cargo\bin"
    Write-Output "- rustc: $(Get-ToolVersion -Name 'rustc' -ExtraDirs @($cargoBin))"
    Write-Output "- cargo: $(Get-ToolVersion -Name 'cargo' -ExtraDirs @($cargoBin))"
    Write-Output "- rustup: $(Get-ToolVersion -Name 'rustup' -ExtraDirs @($cargoBin))"
    Write-Output "- git: $(Get-ToolVersion -Name 'git')"
    Write-Output "- python: $(Get-ToolVersion -Name 'python')"
    $vsw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vsw) {
        $vs = cmd /c "`"$vsw`" -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>nul"
        $vsPath = (@($vs) | Where-Object { $_ } | Select-Object -First 1)
        if ($vsPath) { Write-Output "- MSVC Build Tools (VC++ x86/x64): $vsPath" }
        else { Write-Output '- MSVC Build Tools (VC++ x86/x64): not found by vswhere' }
    } else {
        Write-Output '- MSVC Build Tools: unavailable (vswhere.exe not found)'
    }
}

Write-Output ''
Write-Output "_Generated $((Get-Date).ToString('yyyy-MM-ddTHH:mm:ssK')) by tools/discover.ps1_"
