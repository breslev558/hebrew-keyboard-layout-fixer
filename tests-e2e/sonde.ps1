# 2.0.1 : la sonde des crochets bas niveau (fausses alertes « crochet retiré par Windows »).
# Le programme est lancé avec KLF_TEST_PROBE=1 : il envoie, sans soupçon, une sonde par forme de
# l'événement souris (mouvement 0,0, molette 0, déplacement absolu sur le pointeur, molette horizontale 0),
# toujours avec le relâchement de la touche inutilisée 0xE8, et écrit les crochets qui l'ont vue.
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
Add-Type -AssemblyName System.Windows.Forms
$pointeur = [System.Windows.Forms.Cursor]::Position   # la sonde ne doit jamais le déplacer
$env:KLF_TEST_PROBE = '1'
Start-Process $exe
Remove-Item Env:KLF_TEST_PROBE
# une sonde par forme de l'événement souris (toutes les 5 s) : 4 lignes attendues
$lignes = @(); $t = 0
while ($lignes.Count -lt 4) {
  Start-Sleep 1
  $lignes = @(Journal | Where-Object { $_ -match 'Hook probe test, mouse form \d' })
  if (++$t -gt 60) { Fail "seulement $($lignes.Count) ligne(s) « Hook probe test » après 60 s" }
}
$r = @(); $utilisee = $null
foreach ($l in $lignes) {
  [void]($l -match 'mouse form (\d) \(([^)]*)\): expected 0x([0-9a-f]+), seen 0x([0-9a-f]+)')
  $nom = $Matches[2]; $attendu = [Convert]::ToInt32($Matches[3], 16); $vu = [Convert]::ToInt32($Matches[4], 16)
  $tous = (($vu -band $attendu) -eq $attendu)
  $r += "MESURE sonde, forme $($Matches[1]) ($nom) : attendu $attendu, vu $vu, $(if ($tous) { 'vue par tous les crochets' } else { 'PAS vue par tous' })"
  if ($nom -match 'the form used') { $utilisee = @{ attendu = $attendu; vu = $vu; tous = $tous; nom = $nom } }
}
$r | ForEach-Object { Write-Host "       $_" }
$apres = [System.Windows.Forms.Cursor]::Position
if ($apres -ne $pointeur) { Fail "la sonde a déplacé le pointeur ($pointeur -> $apres)" }
$r += "OK    sonde : pointeur resté en place ($apres)"
if (-not $utilisee) { Fail 'la forme utilisée n''a pas été essayée' }
if (($utilisee.attendu -band 3) -ne 3) { Fail "les crochets Verr. Maj/clics ne sont pas installés (attendu $($utilisee.attendu))" }
if (-not $utilisee.tous) { Fail "la forme utilisée ($($utilisee.nom)) n'est pas vue par tous les crochets (attendu $($utilisee.attendu), vu $($utilisee.vu))" }
$r += "OK    sonde : la forme utilisée ($($utilisee.nom)) est vue par tous les crochets installés"
if (($utilisee.attendu -band 12) -eq 12) { $r += 'OK    sonde : crochets de la frappe sondés aussi' } else { $r += "MESURE sonde : crochets de la frappe non installés" }
Start-Sleep 6
$j = Journal
if ($j -match 'removed by Windows|missing: installed again') { Fail 'une réinstallation a suivi la sonde' }
$r += 'OK    sonde : aucune réinstallation après la sonde'
Get-Process KeyboardLayoutFixer -ErrorAction SilentlyContinue | Stop-Process -Force; Start-Sleep 1
if ($avant) { [IO.File]::WriteAllBytes($reglages, $avant) } else { Remove-Item $reglages -ErrorAction SilentlyContinue }
Start-Process $exe
$r
exit 0
