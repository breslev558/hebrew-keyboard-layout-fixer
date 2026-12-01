# 2.0.1 : la sonde des crochets bas niveau (fausses alertes « crochet retiré par Windows »).
# Le programme est lancé avec KLF_TEST_PROBE=1 : il envoie UNE sonde sans soupçon (mouvement de souris
# de 0 pixel + relâchement de la touche inutilisée 0xE8, marqués) et écrit les crochets qui l'ont vue.
# Chaque crochet installé doit l'avoir vue (sinon, sur un vrai PC, chaque sonde « confirmerait » une
# perte) ; aucune réinstallation ne doit suivre ; la sonde n'est jamais une touche de l'utilisateur.
$ErrorActionPreference = 'Stop'
function Fail($m) { Write-Host "ECHEC : $m"; if (Test-Path $log) { Write-Host '--- debug.log'; Get-Content $log -Tail 30 }; exit 1 }
$log = Join-Path $env:APPDATA 'KeyboardLayoutFixer\debug.log'
$exe = Join-Path $env:LOCALAPPDATA 'Programs\KeyboardLayoutFixer\KeyboardLayoutFixer.exe'
if (-not (Test-Path $exe)) { Fail "programme installé introuvable ($exe)" }
Get-Process KeyboardLayoutFixer -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1
$reglages = Join-Path $env:APPDATA 'KeyboardLayoutFixer\settings.json'
$avant = if (Test-Path $reglages) { [IO.File]::ReadAllBytes($reglages) } else { $null }   # remis à la fin
# crochets de la correction pendant la frappe aussi (option), pour que les 4 crochets soient sondés
'{ "WelcomeDone": true, "ShowBubble": false, "SettingsVersion": 4, "UiLanguage": "en", "TypingSuggestions": true }' |
  Set-Content -Encoding UTF8 (Join-Path $env:APPDATA 'KeyboardLayoutFixer\settings.json')
$n0 = @(Get-Content $log -ErrorAction SilentlyContinue).Count
# (le journal tourne à 256 Ko : moins de lignes qu'au départ = nouveau fichier, relu depuis le début)
function Journal { $l = @(Get-Content $log -ErrorAction SilentlyContinue); if ($l.Count -lt $n0) { $script:n0 = 0 }; $l | Select-Object -Skip $script:n0 }
$env:KLF_TEST_PROBE = '1'
Start-Process $exe
Remove-Item Env:KLF_TEST_PROBE
$ligne = $null; $t = 0
while (-not $ligne) {
  Start-Sleep 1
  $ligne = Journal | Where-Object { $_ -match 'Hook probe test: expected 0x([0-9a-f]+), seen 0x([0-9a-f]+)' } | Select-Object -First 1
  if (++$t -gt 30) { Fail 'aucune ligne « Hook probe test » après 30 s' }
}
Write-Host "       $(($ligne -split '\] ', 2)[1])"
[void]($ligne -match 'expected 0x([0-9a-f]+), seen 0x([0-9a-f]+)')
$attendu = [Convert]::ToInt32($Matches[1], 16); $vu = [Convert]::ToInt32($Matches[2], 16)
if (($attendu -band 3) -ne 3) { Fail "les crochets Verr. Maj/clics ne sont pas installés (attendu $attendu)" }
if (($vu -band $attendu) -ne $attendu) { Fail "un crochet n'a pas vu la sonde (attendu $attendu, vu $vu) : la souris 0,0 ou la touche 0xE8 n'arrive pas" }
$r = @("OK    sonde : vue par tous les crochets installés (attendu $attendu, vu $vu)")
if (($attendu -band 12) -eq 12) { $r += 'OK    sonde : crochets de la frappe sondés aussi' } else { $r += "MESURE sonde : crochets de la frappe non installés (attendu $attendu)" }
Start-Sleep 6
$j = Journal
if ($j -match 'removed by Windows|missing: installed again') { Fail 'une réinstallation a suivi la sonde' }
$r += 'OK    sonde : aucune réinstallation après la sonde'
Get-Process KeyboardLayoutFixer -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1
if ($avant) { [IO.File]::WriteAllBytes($reglages, $avant) } else { Remove-Item $reglages -ErrorAction SilentlyContinue }
Start-Process $exe
$r
exit 0
