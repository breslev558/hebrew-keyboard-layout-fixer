# 2.0.2 : deux appuis rapides sur Maj = correction (comme F10), actif par défaut, école comprise.
# Le programme est lancé avec KLF_TEST_DSHIFT=1 : les touches Maj injectées par CET essai avec la marque
# d'essai comptent comme tapées par l'utilisateur (une touche injectée sans marque n'est jamais regardée).
# Vérifie : un ancien settings.json (sans le réglage) passe au double Maj une fois, avec l'avis ;
# double Maj corrige « akuo » ; Maj tenue (majuscule) puis un appui, Maj + lettre, appuis lents : rien ;
# Maj 5 fois (raccourci des touches rémanentes) : une seule correction ; décoché : rien, et gardé.
$ErrorActionPreference = 'Stop'
Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class D {
  [DllImport("user32.dll")] public static extern IntPtr LoadKeyboardLayout(string id, uint flags);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr p);
  [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool f);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr FindWindowEx(IntPtr p, IntPtr a, string c, string t);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, StringBuilder l);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int x, int y, uint d, UIntPtr extra);
  public static readonly UIntPtr Mark = new UIntPtr(0x4B4C4654);
  public static bool Front(IntPtr h) {
    uint me = GetCurrentThreadId(), fg = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero);
    AttachThreadInput(me, fg, true); keybd_event(0x12, 0, 0, UIntPtr.Zero); keybd_event(0x12, 0, 2, UIntPtr.Zero);
    bool ok = SetForegroundWindow(h); AttachThreadInput(me, fg, false); return ok && GetForegroundWindow() == h;
  }
  public static void Key(byte vk) { keybd_event(vk, 0, 0, UIntPtr.Zero); keybd_event(vk, 0, 2, UIntPtr.Zero); }
  // marked keys: seen by the program as typed by the user (test builds only, KLF_TEST_DSHIFT=1)
  public static void Down(byte vk) { keybd_event(vk, 0, 0, Mark); }
  public static void Up(byte vk) { keybd_event(vk, 0, 2, Mark); }
  public static void Tap(byte vk, int ms) { Down(vk); System.Threading.Thread.Sleep(ms); Up(vk); }
}
'@
function Fail($m) { Write-Host "ECHEC : $m"; if (Test-Path $log) { Write-Host '--- debug.log'; Get-Content $log -Tail 25 }; exit 1 }
$dir = Join-Path $env:APPDATA 'KeyboardLayoutFixer'
$log = Join-Path $dir 'debug.log'
$exe = Join-Path $env:LOCALAPPDATA 'Programs\KeyboardLayoutFixer\KeyboardLayoutFixer.exe'
if (-not (Test-Path $exe)) { Fail "programme installé introuvable ($exe)" }
Get-Process KeyboardLayoutFixer -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1
$reglages = Join-Path $dir 'settings.json'
$avant = if (Test-Path $reglages) { [IO.File]::ReadAllBytes($reglages) } else { $null }
# un fichier d'une version d'avant 1.8.1 : sans DoubleShiftConvert, DoubleShiftDefaultDone ni TabsNoticeDone (lu « activé »,
# avis dû quand même) : l'avis « 6 onglets » d'abord, l'avis double Maj seul 15 s plus tard (jamais l'un sur l'autre)
'{ "WelcomeDone": true, "ShowBubble": false, "SwitchLanguageAfterConvert": false, "SettingsVersion": 4, "UiLanguage": "en" }' |
  Set-Content -Encoding UTF8 $reglages
$n0 = @(Get-Content $log -ErrorAction SilentlyContinue).Count
function Journal { $l = @(Get-Content $log -ErrorAction SilentlyContinue); if ($l.Count -lt $script:n0) { $script:n0 = 0 }; $l | Select-Object -Skip $script:n0 }
$env:KLF_TEST_DSHIFT = '1'
Start-Process $exe
Remove-Item Env:KLF_TEST_DSHIFT
$t = 0; while (-not (Journal | Where-Object { $_ -match 'Hotkey registered: F10' })) { Start-Sleep 1; if (++$t -gt 30) { Fail 'programme non démarré après 30 s' } }
$t = 0; while (-not (Journal | Where-Object { $_ -match 'Notice shown: double Shift' })) { Start-Sleep 1; if (++$t -gt 30) { Fail 'avis « double Maj » non montré dans les 30 s (utilisateur d''une ancienne version)' } }
$j = Journal
$r = @()
if (-not ($j -match 'Double Shift: on by default from 2.0.2')) { Fail 'double Maj pas activé une fois au démarrage (ancien réglage)' }
function Heure($motif) { $l = $j | Where-Object { $_ -match $motif } | Select-Object -First 1; if (-not $l) { Fail "ligne « $motif » absente du journal" }; [datetime]::ParseExact(($l -split '\]')[0].TrimStart('['), 'yyyy-MM-dd HH:mm:ss.fff', $null) }
$ecart = ((Heure 'Notice shown: double Shift') - (Heure 'Notice shown: the settings are now in 6 tabs')).TotalSeconds
if ($ecart -lt 14) { Fail "avis double Maj trop tôt après l'avis 6 onglets ($ecart s) : il le remplacerait" }
$r += "OK    double Maj : avis 6 onglets puis avis double Maj seul, $([math]::Round($ecart)) s plus tard"
$js = Get-Content $reglages -Raw
if ($js -notmatch '"DoubleShiftConvert":\s*true' -or $js -notmatch '"DoubleShiftDefaultDone":\s*true') { Fail "settings.json pas mis à jour : $js" }
$r += 'OK    double Maj : activé une fois pour un ancien réglage, avis montré, retenu dans settings.json'

# Bloc-notes, clavier anglais, « akuo »
[void][D]::LoadKeyboardLayout('0000040d', 0); [void][D]::LoadKeyboardLayout('00000409', 1)
$n = Start-Process notepad -PassThru
$t = 0; while ($n.MainWindowHandle -eq 0) { Start-Sleep -Milliseconds 300; $n.Refresh(); if (++$t -gt 50) { Fail 'Bloc-notes introuvable' } }
$h = $n.MainWindowHandle
$t = 0; while (-not [D]::Front($h)) { Start-Sleep -Milliseconds 300; if (++$t -gt 20) { Fail 'le Bloc-notes ne passe pas au premier plan' } }
[void][D]::PostMessage($h, 0x0050, [IntPtr]::Zero, [D]::LoadKeyboardLayout('00000409', 0)); Start-Sleep 1
$edit = [D]::FindWindowEx($h, [IntPtr]::Zero, 'Edit', $null)
if ($edit -eq [IntPtr]::Zero) { $edit = [D]::FindWindowEx($h, [IntPtr]::Zero, 'RichEditD2DPT', $null) }
if ($edit -eq [IntPtr]::Zero) { Fail "contrôle d'édition du Bloc-notes introuvable" }
function Texte { $sb = New-Object System.Text.StringBuilder 256; [void][D]::SendMessage($edit, 0x000D, [IntPtr]256, $sb); $sb.ToString() }
function Akuo {
  for ($e = 1; $e -le 3; $e++) {
    [void][D]::SendMessage($edit, 0x000C, [IntPtr]::Zero, [IntPtr]::Zero); Start-Sleep -Milliseconds 400
    foreach ($vk in 0x41, 0x4B, 0x55, 0x4F) { [D]::Key([byte]$vk); Start-Sleep -Milliseconds 120 }
    Start-Sleep -Milliseconds 400
    if ((Texte) -eq 'akuo') { return }
  }
  Fail "impossible de taper « akuo »"
}
function Presses { @(Journal | Where-Object { $_ -match 'Double Shift pressed' }).Count }
$shalom = [string][char]0x05E9 + [char]0x05DC + [char]0x05D5 + [char]0x05DD

# 1. double Maj : corrigé
Akuo; Start-Sleep 1
$sw = [Diagnostics.Stopwatch]::StartNew()
[D]::Tap(0xA0, 60); Start-Sleep -Milliseconds 120; [D]::Tap(0xA0, 60)
while ($sw.ElapsedMilliseconds -lt 4000 -and (Texte) -ne $shalom) { Start-Sleep -Milliseconds 20 }
$ms = $sw.ElapsedMilliseconds
if ((Texte) -ne $shalom) { Fail "double Maj : attendu « שלום », obtenu « $(Texte) »" }
$r += "OK    double Maj : akuo corrigé en $ms ms"
Start-Sleep 2

# 2. Maj tenue (une majuscule) puis un appui : rien
Akuo; Start-Sleep 1; $p0 = Presses
[D]::Tap(0xA0, 600); Start-Sleep -Milliseconds 120; [D]::Tap(0xA0, 60); Start-Sleep 2
if ((Presses) -ne $p0 -or (Texte) -ne 'akuo') { Fail 'Maj tenue puis un appui : une correction a eu lieu' }
$r += 'OK    double Maj : Maj tenue (majuscule) puis un appui, rien'

# 3. Maj, une lettre, Maj : rien
$p0 = Presses
[D]::Tap(0xA0, 60); Start-Sleep -Milliseconds 60; [D]::Tap(0x42, 40); Start-Sleep -Milliseconds 60; [D]::Tap(0xA0, 60); Start-Sleep 2
if ((Presses) -ne $p0) { Fail 'Maj, lettre, Maj : une correction a eu lieu' }
$r += 'OK    double Maj : Maj + lettre + Maj, rien'

# 4. trop lent (plus de 400 ms entre les deux) : rien
$p0 = Presses
[D]::Tap(0xA0, 60); Start-Sleep -Milliseconds 700; [D]::Tap(0xA0, 60); Start-Sleep 2
if ((Presses) -ne $p0) { Fail 'deux appuis lents : une correction a eu lieu' }
$r += 'OK    double Maj : deux appuis lents, rien'

# 5. Maj 5 fois de suite (raccourci des touches rémanentes) : une seule correction
Start-Sleep 2; $p0 = Presses
for ($i = 0; $i -lt 5; $i++) { [D]::Tap(0xA0, 50); Start-Sleep -Milliseconds 100 }
Start-Sleep 2
if ((Presses) - $p0 -ne 1) { Fail "Maj 5 fois : $((Presses) - $p0) corrections (attendu 1)" }
$r += 'OK    double Maj : Maj 5 fois de suite, une seule correction'

# 6. réglage décoché : rien (le choix de l'utilisateur après l'avis est gardé au redémarrage)
Get-Process KeyboardLayoutFixer -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1
$js = (Get-Content $reglages -Raw) -replace '"DoubleShiftConvert":\s*true', '"DoubleShiftConvert": false'
Set-Content -Encoding UTF8 $reglages $js
$env:KLF_TEST_DSHIFT = '1'; Start-Process $exe; Remove-Item Env:KLF_TEST_DSHIFT; Start-Sleep 4
$t = 0; while (-not [D]::Front($h)) { Start-Sleep -Milliseconds 300; if (++$t -gt 20) { Fail 'Bloc-notes pas au premier plan' } }
Akuo; Start-Sleep 1; $p0 = Presses
[D]::Tap(0xA0, 60); Start-Sleep -Milliseconds 120; [D]::Tap(0xA0, 60); Start-Sleep 2
if ((Presses) -ne $p0 -or (Texte) -ne 'akuo') { Fail 'double Maj décoché : une correction a eu lieu' }
if ((Get-Content $reglages -Raw) -notmatch '"DoubleShiftConvert":\s*false') { Fail 'le choix « décoché » n''a pas été gardé au redémarrage' }
$r += 'OK    double Maj : décoché après l''avis, gardé au redémarrage, rien'

Stop-Process -Id $n.Id -Force -ErrorAction SilentlyContinue
Get-Process KeyboardLayoutFixer -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1
if ($avant) { [IO.File]::WriteAllBytes($reglages, $avant) } else { Remove-Item $reglages -ErrorAction SilentlyContinue }
Start-Process $exe
$r
exit 0
