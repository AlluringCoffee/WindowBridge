# WPF test window for M5 acceptance: a Canvas with a TextBox and a Button that report through the title.
# Usage: powershell -STA -NoProfile -File tools/m5_wpf.ps1 -Title WB-M5-WPF-123456 [-X 100 -Y 100]
param([string]$Title = "WB-M5-WPF", [int]$X = 200, [int]$Y = 200)
Add-Type -AssemblyName PresentationFramework
$base = $Title
$win = New-Object System.Windows.Window
$win.Title = $base
$win.Width = 600; $win.Height = 400
$win.WindowStartupLocation = 'Manual'; $win.Left = $X; $win.Top = $Y
$win.ShowActivated = $false
$win.ResizeMode = 'NoResize'
$canvas = New-Object System.Windows.Controls.Canvas
$win.Content = $canvas
$btn = New-Object System.Windows.Controls.Button
$btn.Content = 'Click me'; $btn.Width = 200; $btn.Height = 40
[System.Windows.Controls.Canvas]::SetLeft($btn, 20); [System.Windows.Controls.Canvas]::SetTop($btn, 20)
$canvas.Children.Add($btn) | Out-Null
$tb = New-Object System.Windows.Controls.TextBox
$tb.Width = 300; $tb.Height = 30; $tb.FontSize = 18
[System.Windows.Controls.Canvas]::SetLeft($tb, 20); [System.Windows.Controls.Canvas]::SetTop($tb, 90)
$canvas.Children.Add($tb) | Out-Null
$script:n = 0
$btn.Add_Click({ $script:n++; $win.Title = "WB-WPF-CLICK#$($script:n)" })
$tb.Add_TextChanged({ $win.Title = "WB-WPF-TYPED:" + $tb.Text })
$win.ShowDialog() | Out-Null
