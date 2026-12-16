<#
  Verifies that standalone `srt-<ver>-win32-<arch>.exe` and
  `srt-win-<ver>-win32-<arch>.exe` actually sandbox on Windows before a
  JetBrains release is published.

  Covers:
    1. Co-located `srt.exe` -> `srt-win.exe` discovery inside a PRIVATE
       directory under `%USERPROFILE%\.junie-pi\runtime\...\bin` whose
       DACL grants access ONLY to the current user, SYSTEM, and
       Administrators (neither `Users`, `Everyone`, nor `srt-sandbox`).
    2. `windows-status --json` exit codes (3 when uninstalled, 0 when
       installed, 1 when `srt-win.exe` is missing).
    3. `windows-install --no-wfp --skip-profile-grant` (no WFP filters,
       no profile read grant), recording `wfp_mode = "none"`.
    4. Fail-closed refusal when `network.unrestricted` is `false` on a
       `--no-wfp` install.
    5. Two-hop execution as `srt-sandbox` from the private `%USERPROFILE%`
       directory via `%ProgramData%\sandbox-runtime-runner`, enforcing
       `allowWrite` / `denyRead` / ambient write-deny / staged-runner
       immutability while allowing direct unrestricted network access.
    6. `--bin-shell` with Git `bash.exe` (multiline commands, single &
       double quotes, unexpanded globs, piped stdin, CWD preservation,
       and non-zero exit codes), plus `cmd` and `powershell`.
    7. `network.unrestricted: true` when WFP IS installed on the machine
       (local HTTP/SOCKS proxy in allow-all passthrough mode so WFP does
       not blackhole egress).
    8. Clean teardown via `windows-uninstall`.
#>
param(
  [Parameter(Mandatory = $true)]
  [string]$SrtAsset,
  [Parameter(Mandatory = $true)]
  [string]$SrtWinAsset
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

function Pass([string]$Msg) { Write-Host "ok   - $Msg" }
function Fail([string]$Msg) { Write-Error "FAIL - $Msg"; exit 1 }
function Write-Utf8NoBom([string]$Path, [string]$Content) {
  [System.IO.File]::WriteAllText($Path, $Content, [System.Text.UTF8Encoding]::new($false))
}

if (-not (Test-Path $SrtAsset)) { Fail "$SrtAsset not found" }
if (-not (Test-Path $SrtWinAsset)) { Fail "$SrtWinAsset not found" }

$SourceSrt = (Resolve-Path $SrtAsset).Path
$SourceSrtWin = (Resolve-Path $SrtWinAsset).Path

# Locate Git bash.exe for --bin-shell verification.
$GitBashCandidates = @(
  'C:\Program Files\Git\bin\bash.exe',
  'C:\Program Files\Git\usr\bin\bash.exe',
  'C:\Program Files (x86)\Git\bin\bash.exe'
)
$GitCmd = Get-Command 'git.exe' -ErrorAction SilentlyContinue
if ($GitCmd) {
  $GitRoot = Split-Path (Split-Path $GitCmd.Source -Parent) -Parent
  $GitBashCandidates += (Join-Path $GitRoot 'bin\bash.exe')
  $GitBashCandidates += (Join-Path $GitRoot 'usr\bin\bash.exe')
}
$GitBash = $GitBashCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $GitBash) { Fail "Git bash.exe not found in: $($GitBashCandidates -join ', ')" }
Pass "located Git bash.exe at $GitBash"

$CurrentSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$RunId = "$PID-$([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())"
$PrivateRoot = Join-Path $env:USERPROFILE ".junie-pi-smoke-$RunId"
$BinDir = Join-Path $PrivateRoot 'runtime\deadbeef\bin'
$WorkRoot = Join-Path $env:SystemDrive "srt-jb-smoke-$RunId"
$ProjectDir = Join-Path $WorkRoot 'project with spaces'
$SecretDir = Join-Path $ProjectDir 'secret'
$OutsideDir = Join-Path $WorkRoot 'outside'
$HttpServerProc = $null

function Invoke-Native {
  param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string[]]$ArgList = @(),
    [string]$WorkingDirectory = $PWD.Path,
    [string]$StdinText = $null
  )
  $psi = [System.Diagnostics.ProcessStartInfo]::new()
  $psi.FileName = $Exe
  foreach ($a in $ArgList) { $psi.ArgumentList.Add($a) }
  $psi.WorkingDirectory = $WorkingDirectory
  $psi.RedirectStandardOutput = $true
  $psi.RedirectStandardError = $true
  $psi.RedirectStandardInput = ($null -ne $StdinText)
  $psi.UseShellExecute = $false
  $psi.CreateNoWindow = $true
  $p = [System.Diagnostics.Process]::Start($psi)
  if ($null -ne $StdinText) {
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $bytes = $utf8NoBom.GetBytes($StdinText)
    $p.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
    $p.StandardInput.BaseStream.Flush()
    $p.StandardInput.Close()
  }
  $stdoutTask = $p.StandardOutput.ReadToEndAsync()
  $stderrTask = $p.StandardError.ReadToEndAsync()
  if (-not $p.WaitForExit(120000)) {
    try { $p.Kill($true) } catch {}
    Fail "Timed out running: $Exe $($ArgList -join ' ')"
  }
  [PSCustomObject]@{
    ExitCode = $p.ExitCode
    Stdout   = $stdoutTask.GetAwaiter().GetResult()
    Stderr   = $stderrTask.GetAwaiter().GetResult()
  }
}

try {
  # Clean slate in case anything was left on the runner.
  & $SourceSrtWin uninstall 2>&1 | Out-Null

  New-Item -ItemType Directory -Force -Path $BinDir, $ProjectDir, $SecretDir, $OutsideDir | Out-Null

  # Lock down $PrivateRoot under %USERPROFILE% so ONLY SYSTEM, Administrators,
  # and the current user have access (NO Users / Everyone / srt-sandbox!).
  & icacls.exe $PrivateRoot /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "*${CurrentSid}:(OI)(CI)F" | Out-Null
  if ($LASTEXITCODE -ne 0) { Fail "icacls lockdown on $PrivateRoot failed ($LASTEXITCODE)" }
  Pass "locked down private runtime folder $PrivateRoot under %USERPROFILE%"

  $SrtExe = Join-Path $BinDir 'srt.exe'
  Copy-Item $SourceSrt $SrtExe -Force

  # 1. --version works standalone
  $ver = Invoke-Native -Exe $SrtExe -ArgList @('--version') -WorkingDirectory $OutsideDir
  if ($ver.ExitCode -ne 0 -or [string]::IsNullOrWhiteSpace($ver.Stdout)) {
    Fail "--version failed (exit=$($ver.ExitCode)): $($ver.Stderr)"
  }
  Pass "--version prints $($ver.Stdout.Trim())"

  # 2. Without co-located srt-win.exe, standalone srt.exe fails closed naming co-located path
  $missing = Invoke-Native -Exe $SrtExe -ArgList @('windows-status', '--json') -WorkingDirectory $OutsideDir
  if ($missing.ExitCode -ne 1 -or $missing.Stderr -notmatch 'srt-win\.exe not found') {
    Fail "expected exit 1 with srt-win.exe not found when helper missing; got exit=$($missing.ExitCode) stderr=$($missing.Stderr)"
  }
  Pass "missing co-located srt-win.exe fails closed with exit 1"

  # Stage srt-win.exe beside srt.exe inside the private %USERPROFILE% folder
  $SrtWinExe = Join-Path $BinDir 'srt-win.exe'
  Copy-Item $SourceSrtWin $SrtWinExe -Force

  # 3. Pre-install windows-status --json exits 3 and resolves co-located srt-win.exe
  $pre = Invoke-Native -Exe $SrtExe -ArgList @('windows-status', '--json') -WorkingDirectory $OutsideDir
  if ($pre.ExitCode -ne 3) {
    Fail "expected pre-install windows-status exit 3, got $($pre.ExitCode): $($pre.Stdout) $($pre.Stderr)"
  }
  $preJson = $pre.Stdout | ConvertFrom-Json
  if ($preJson.installed -ne $false -or $preJson.srtWinExe.ToLowerInvariant() -ne $SrtWinExe.ToLowerInvariant()) {
    Fail "unexpected pre-install status JSON: $($pre.Stdout)"
  }
  Pass "pre-install windows-status --json exits 3 and discovers co-located srt-win.exe"

  # 4. Install with --no-wfp --skip-profile-grant (NO WFP, NO profile read grant)
  $inst = Invoke-Native -Exe $SrtExe -ArgList @('windows-install', '--no-wfp', '--skip-profile-grant') -WorkingDirectory $OutsideDir
  if ($inst.ExitCode -ne 0) {
    Fail "windows-install --no-wfp --skip-profile-grant failed (exit=$($inst.ExitCode)): $($inst.Stdout) $($inst.Stderr)"
  }
  $st = Invoke-Native -Exe $SrtExe -ArgList @('windows-status', '--json') -WorkingDirectory $OutsideDir
  if ($st.ExitCode -ne 0) {
    Fail "post-install windows-status --json failed (exit=$($st.ExitCode)): $($st.Stdout) $($st.Stderr)"
  }
  $stJson = $st.Stdout | ConvertFrom-Json
  if (-not $stJson.installed -or $stJson.wfpMode -ne 'none' -or -not $stJson.readyForUnrestricted -or $stJson.readyForRestrictedNetwork -or $stJson.wfp.filters -ne 0) {
    Fail "unexpected --no-wfp status JSON: $($st.Stdout)"
  }
  Pass "windows-install --no-wfp --skip-profile-grant succeeded (wfpMode=none, filters=0, profileGrant=none)"

  # Start a local HTTP server on 127.0.0.1 outside the 60080-60089 proxy range
  $ServerScript = Join-Path $WorkRoot 'http-fixture.mjs'
  Write-Utf8NoBom $ServerScript @'
import http from 'node:http';
import fs from 'node:fs';
const portFile = process.argv[2];
const srv = http.createServer((req, res) => {
  res.writeHead(200, { 'content-type': 'text/plain' });
  res.end('local-http-ok');
});
srv.listen(0, '127.0.0.1', () => {
  fs.writeFileSync(portFile, String(srv.address().port));
});
'@
  $PortFile = Join-Path $WorkRoot 'http-port.txt'
  $JsRunner = if (Get-Command 'bun.exe' -ErrorAction SilentlyContinue) { (Get-Command 'bun.exe').Source } else { 'node' }
  $HttpServerProc = Start-Process -FilePath $JsRunner -ArgumentList @($ServerScript, $PortFile) -PassThru -WindowStyle Hidden
  for ($i = 0; $i -lt 100 -and -not (Test-Path $PortFile); $i++) { Start-Sleep -Milliseconds 100 }
  if (-not (Test-Path $PortFile)) { Fail "local HTTP fixture server did not start" }
  $HttpPort = [int](Get-Content $PortFile -Raw).Trim()
  Pass "started local HTTP fixture server on 127.0.0.1:$HttpPort"

  # Prepare filesystem fixtures
  Set-Content -Path (Join-Path $SecretDir 'secret.txt') -Value 'top-secret' -NoNewline
  Set-Content -Path (Join-Path $ProjectDir 'alpha.txt') -Value 'a' -NoNewline
  Set-Content -Path (Join-Path $ProjectDir 'beta.txt') -Value 'b' -NoNewline
  $PrivateSecret = Join-Path $PrivateRoot 'private-probe.txt'
  Set-Content -Path $PrivateSecret -Value 'private-userprofile-data' -NoNewline

  $RestrictedSettings = Join-Path $WorkRoot 'settings-restricted.json'
  Write-Utf8NoBom $RestrictedSettings (@{
    network    = @{ allowedDomains = @('example.com'); deniedDomains = @(); unrestricted = $false }
    filesystem = @{ denyRead = @($SecretDir); allowWrite = @($ProjectDir); denyWrite = @() }
  } | ConvertTo-Json -Depth 5)

  $UnrestrictedSettings = Join-Path $WorkRoot 'settings-unrestricted.json'
  Write-Utf8NoBom $UnrestrictedSettings (@{
    network    = @{ allowedDomains = @(); deniedDomains = @(); unrestricted = $true }
    filesystem = @{ denyRead = @($SecretDir); allowWrite = @($ProjectDir); denyWrite = @() }
  } | ConvertTo-Json -Depth 5)

  # 5. Fail closed when network.unrestricted is false on a --no-wfp machine
  $LeakMarker = Join-Path $ProjectDir 'should-not-exist.txt'
  $failClosed = Invoke-Native -Exe $SrtExe -ArgList @('--settings', $RestrictedSettings, '-c', "echo leak > `"$LeakMarker`"") -WorkingDirectory $ProjectDir
  if ($failClosed.ExitCode -eq 0 -or (Test-Path $LeakMarker) -or $failClosed.Stderr -notmatch '--no-wfp') {
    Fail "expected fail-closed refusal when unrestricted=false on --no-wfp; exit=$($failClosed.ExitCode) stderr=$($failClosed.Stderr)"
  }
  Pass "network.unrestricted=false fails closed on --no-wfp install without executing command"

  # 6. Two-hop execution from private %USERPROFILE% folder WITHOUT profile read grant + Git bash.exe --bin-shell
  $ProjectPosix = $ProjectDir.Replace('\', '/')
  $OutsidePosix = $OutsideDir.Replace('\', '/')
  $SecretPosix = (Join-Path $SecretDir 'secret.txt').Replace('\', '/')
  $PrivatePosix = $PrivateSecret.Replace('\', '/')
  $StagedRootPosix = (Join-Path $env:ProgramData 'sandbox-runtime-runner').Replace('\', '/')

  $BashScript = @"
set -euo pipefail
read -r line1
rest=`$(cat)
lit='single "quoted" * ? [a]'
pwd_win=`$(pwd -W)
echo "WHO=`$USERNAME"
echo "HTTP_PROXY_VAL=`${http_proxy:-}`${HTTP_PROXY:-}"
echo "LINE1=`$line1"
echo "REST=`$rest"
echo "LIT=`$lit"
echo "PWD=`$pwd_win"
printf 'allowed-ok' > "$ProjectPosix/written.txt"
if printf 'nope' > "$OutsidePosix/blocked.txt" 2>/dev/null; then
  echo "OUTSIDE_WRITE_ALLOWED"
  exit 91
fi
if cat "$SecretPosix" >/dev/null 2>&1; then
  echo "SECRET_READ_ALLOWED"
  exit 92
fi
if cat "$PrivatePosix" >/dev/null 2>&1; then
  echo "PRIVATE_PROFILE_READ_ALLOWED"
  exit 93
fi
if printf 'tamper' > "$StagedRootPosix/tamper.txt" 2>/dev/null; then
  echo "RUNNER_STORE_WRITE_ALLOWED"
  exit 94
fi
http_resp=`$(curl -fsS --max-time 10 "http://127.0.0.1:${HttpPort}/ping")
echo "HTTP=`$http_resp"
exit 42
"@

  $execRes = Invoke-Native `
    -Exe $SrtExe `
    -ArgList @('--settings', $UnrestrictedSettings, '--bin-shell', $GitBash, '-c', $BashScript) `
    -WorkingDirectory $ProjectDir `
    -StdinText "piped-first`npiped-second`n"

  if ($execRes.ExitCode -ne 42) {
    Fail "expected Git bash exit code 42, got $($execRes.ExitCode)`nSTDOUT:`n$($execRes.Stdout)`nSTDERR:`n$($execRes.Stderr)"
  }
  if ($execRes.Stdout -notmatch 'WHO=srt-sandbox') { Fail "child did not run as srt-sandbox: $($execRes.Stdout)" }
  if ($execRes.Stdout -notmatch 'HTTP_PROXY_VAL=\r?\n') { Fail "unexpected proxy env in --no-wfp mode: $($execRes.Stdout)" }
  if ($execRes.Stdout -notmatch 'LINE1=piped-first') { Fail "piped stdin line 1 missing: $($execRes.Stdout)" }
  if ($execRes.Stdout -notmatch 'REST=piped-second') { Fail "piped stdin line 2 missing: $($execRes.Stdout)" }
  if (-not $execRes.Stdout.Contains('LIT=single "quoted" * ? [a]')) { Fail "quotes/globs mangled in bash -c: $($execRes.Stdout)" }
  if ($execRes.Stdout -notmatch 'HTTP=local-http-ok') { Fail "direct HTTP failed in unrestricted mode: $($execRes.Stdout)" }
  $gotPwd = (($execRes.Stdout -split "`r?`n") | Where-Object { $_ -like 'PWD=*' } | Select-Object -First 1) -replace '^PWD=', ''
  if ($gotPwd.Replace('\', '/').TrimEnd('/').ToLowerInvariant() -ne $ProjectPosix.TrimEnd('/').ToLowerInvariant()) {
    Fail "CWD not preserved: expected '$ProjectPosix', got '$gotPwd'"
  }
  if ((Get-Content (Join-Path $ProjectDir 'written.txt') -Raw) -ne 'allowed-ok') {
    Fail "allowWrite file was not written"
  }
  if (Test-Path (Join-Path $OutsideDir 'blocked.txt')) {
    Fail "write outside allowWrite succeeded!"
  }
  Pass "two-hop execution from private %USERPROFILE% folder + Git bash.exe (multiline, quotes, globs, stdin, cwd, exit 42, fs isolation, direct network)"

  # 6b. Launching when caller CWD itself is the ungranted private %USERPROFILE% folder also succeeds
  $privCwdRes = Invoke-Native `
    -Exe $SrtExe `
    -ArgList @('--settings', $UnrestrictedSettings, '--bin-shell', 'cmd', '-c', 'echo from-private-cwd') `
    -WorkingDirectory $PrivateRoot
  if ($privCwdRes.ExitCode -ne 0 -or $privCwdRes.Stdout -notmatch 'from-private-cwd') {
    Fail "execution from ungranted private %USERPROFILE% CWD failed (exit=$($privCwdRes.ExitCode)): $($privCwdRes.Stderr)"
  }
  Pass "execution from ungranted private %USERPROFILE% working directory succeeds"

  # 6c. --bin-shell powershell
  $psRes = Invoke-Native `
    -Exe $SrtExe `
    -ArgList @('--settings', $UnrestrictedSettings, '--bin-shell', 'powershell', '-c', 'Write-Output "ps-ok-$env:USERNAME"') `
    -WorkingDirectory $ProjectDir
  if ($psRes.ExitCode -ne 0 -or $psRes.Stdout -notmatch 'ps-ok-srt-sandbox') {
    Fail "--bin-shell powershell failed (exit=$($psRes.ExitCode)): $($psRes.Stdout) $($psRes.Stderr)"
  }
  Pass "--bin-shell powershell executes cleanly as srt-sandbox"

  # 7. Upgrade to full WFP install (`windows-install --force --skip-profile-grant`) and verify
  #    `network.unrestricted: true` STILL succeeds via allow-all local proxy passthrough!
  $wfpInst = Invoke-Native -Exe $SrtExe -ArgList @('windows-install', '--force', '--skip-profile-grant') -WorkingDirectory $OutsideDir
  if ($wfpInst.ExitCode -ne 0) {
    Fail "windows-install --force (with WFP) failed (exit=$($wfpInst.ExitCode)): $($wfpInst.Stdout) $($wfpInst.Stderr)"
  }
  $wfpSt = Invoke-Native -Exe $SrtExe -ArgList @('windows-status', '--json') -WorkingDirectory $OutsideDir
  $wfpStJson = $wfpSt.Stdout | ConvertFrom-Json
  if ($wfpSt.ExitCode -ne 0 -or $wfpStJson.wfpMode -ne 'wfp' -or -not $wfpStJson.readyForRestrictedNetwork -or $wfpStJson.wfp.state -ne 'installed') {
    Fail "unexpected WFP status JSON: $($wfpSt.Stdout)"
  }
  Pass "upgraded install to WFP mode (wfpMode=wfp, state=installed)"

  $wfpUnrestricted = Invoke-Native `
    -Exe $SrtExe `
    -ArgList @('--settings', $UnrestrictedSettings, '--bin-shell', $GitBash, '-c', "test -n `"`${http_proxy:-}`" && curl -fsS --noproxy '' --max-time 10 http://127.0.0.1:${HttpPort}/ping") `
    -WorkingDirectory $ProjectDir
  if ($wfpUnrestricted.ExitCode -ne 0 -or $wfpUnrestricted.Stdout -notmatch 'local-http-ok') {
    Fail "network.unrestricted=true on WFP-installed machine failed (exit=$($wfpUnrestricted.ExitCode)): $($wfpUnrestricted.Stdout) $($wfpUnrestricted.Stderr)"
  }
  Pass "network.unrestricted=true succeeds on WFP-installed machine via allow-all local proxy passthrough"

  # 8. Switch back with --no-wfp --force --elevate --skip-profile-grant, then windows-uninstall
  $reNoWfp = Invoke-Native -Exe $SrtExe -ArgList @('windows-install', '--no-wfp', '--force', '--elevate', '--skip-profile-grant') -WorkingDirectory $OutsideDir
  if ($reNoWfp.ExitCode -ne 0) {
    Fail "windows-install --no-wfp --force --elevate failed (exit=$($reNoWfp.ExitCode)): $($reNoWfp.Stderr)"
  }
  $uninst = Invoke-Native -Exe $SrtExe -ArgList @('windows-uninstall') -WorkingDirectory $OutsideDir
  if ($uninst.ExitCode -ne 0) {
    Fail "windows-uninstall failed (exit=$($uninst.ExitCode)): $($uninst.Stdout) $($uninst.Stderr)"
  }
  $postUninst = Invoke-Native -Exe $SrtExe -ArgList @('windows-status', '--json') -WorkingDirectory $OutsideDir
  if ($postUninst.ExitCode -ne 3) {
    Fail "expected windows-status exit 3 after uninstall, got $($postUninst.ExitCode): $($postUninst.Stdout)"
  }
  Pass "windows-uninstall removed srt-sandbox and setup state cleanly (windows-status exits 3)"

  Write-Host "All Windows smoke tests passed for $SourceSrt and $SourceSrtWin"
} finally {
  if ($HttpServerProc -and -not $HttpServerProc.HasExited) {
    try { Stop-Process -Id $HttpServerProc.Id -Force -ErrorAction SilentlyContinue } catch {}
  }
  & $SourceSrtWin uninstall 2>&1 | Out-Null
  Remove-Item $PrivateRoot -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item $WorkRoot -Recurse -Force -ErrorAction SilentlyContinue
}
