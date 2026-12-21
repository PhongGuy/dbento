# Runs the per-user installer's "Add to PATH" step against the real HKCU\Environment on a
# Windows runner. Each scenario seeds the user Path, installs or uninstalls silently, then checks
# the value byte for byte, its registry kind and the marker; the runner's own Path and marker
# are put back after every scenario. Usage: windows-installer-path-test.ps1 -InstallerDir DIR
param([Parameter(Mandatory)][string]$InstallerDir)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$found = @(Get-ChildItem -LiteralPath $InstallerDir -Filter '*-setup.exe')
if ($found.Count -ne 1) { throw "expected one *-setup.exe in $InstallerDir, found $($found.Count)" }
$Installer = $found[0].FullName

$MarkerKey = 'Software\dbento\Dbento'
$MarkerName = 'PathEntry'
# /D= takes the rest of the command line unquoted, so install folders hold no spaces.
$Root = Join-Path ($env:RUNNER_TEMP ?? [IO.Path]::GetTempPath()) 'dbento-path'
if ($Root -match '[\s;%"]') { throw "the scenario folder $Root has a space, ';', '%' or a quote" }
$Seed = 'C:\Seed\One;%SystemRoot%\x'
# The switches hand_off_installer in crates/dbento-core/src/update/apply.rs runs the new
# installer with; scripts/tests/windows-installer-test.sh keeps the two in step.
$UpdaterArgs = @('/P', '/R')

function New-State($Value, [Microsoft.Win32.RegistryValueKind]$Kind = 'ExpandString') {
  [pscustomobject]@{ Value = $Value; Kind = $Kind }
}

# The user Path as stored, unexpanded, with its kind; $null when there is no Path value.
function Get-PathState {
  $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
  try {
    if ($key.GetValueNames() -notcontains 'Path') { return $null }
    New-State $key.GetValue('Path', $null, 'DoNotExpandEnvironmentNames') $key.GetValueKind('Path')
  } finally { $key.Dispose() }
}

function Set-PathState($State) {
  $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
  try {
    if ($null -ne $State) { $key.SetValue('Path', $State.Value, $State.Kind) }
    elseif ($key.GetValueNames() -contains 'Path') { $key.DeleteValue('Path') }
  } finally { $key.Dispose() }
}

function Get-Marker {
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($MarkerKey)
  if ($null -eq $key) { return $null }
  try { $key.GetValue($MarkerName) } finally { $key.Dispose() }
}

function Set-Marker($Value) {
  if ($null -eq $Value) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($MarkerKey, $true)
    if ($null -eq $key) { return }
  } else {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($MarkerKey)
  }
  try {
    if ($null -ne $Value) { $key.SetValue($MarkerName, $Value, 'String') }
    elseif ($key.GetValueNames() -contains $MarkerName) { $key.DeleteValue($MarkerName) }
  } finally { $key.Dispose() }
}

function Format-State($State) {
  if ($null -eq $State) { return 'absent' }
  "$($State.Kind) '$(@($State.Value) -join '|')'"
}

# Compares kind and value exactly, case included; a multi-string compares element by element.
function Test-SameState($A, $B) {
  if ($null -eq $A -or $null -eq $B) { return ($null -eq $A) -and ($null -eq $B) }
  ($A.Kind -eq $B.Kind) -and ((@($A.Value) -join "`n") -ceq (@($B.Value) -join "`n"))
}

function Assert-Path($Expected, [string]$When) {
  $now = Get-PathState
  if (-not (Test-SameState $now $Expected)) {
    throw "$When, the Path is $(Format-State $now), expected $(Format-State $Expected)"
  }
}

function Assert-Marker($Expected, [string]$When) {
  $now = Get-Marker
  if (($null -eq $now) -ne ($null -eq $Expected) -or ($null -ne $now -and $now -cne $Expected)) {
    throw "$When, the marker is '$now', expected '$Expected'"
  }
}

# Start-Process -Wait returns only when the installer itself exits, and NSIS reports success
# as 0 even when it declines to touch the Path.
function Invoke-Setup([string]$Exe, [string]$Arguments) {
  $process = Start-Process -FilePath $Exe -ArgumentList $Arguments -Wait -PassThru
  if ($process.ExitCode -ne 0) { throw "$Exe $Arguments exited with $($process.ExitCode)" }
}

function Install([string]$Dir, [string[]]$Switches = @('/S')) {
  Invoke-Setup $Installer ((@($Switches) + '/NS' + "/D=$Dir") -join ' ')
}

# _?= runs the uninstaller in place instead of from a temp copy, so the wait is real.
function Uninstall([string]$Dir) {
  Invoke-Setup (Join-Path $Dir 'uninstall.exe') "/S _?=$Dir"
}

$script:Count = 0
function New-InstallDir {
  $script:Count++
  Join-Path $Root "$script:Count"
}

$Failures = [Collections.Generic.List[string]]::new()
$RunnerPath = Get-PathState
$RunnerMarker = Get-Marker

function Scenario([string]$Name, [scriptblock]$Body) {
  Write-Host "== $Name"
  try {
    Set-Marker $null
    & $Body
    Write-Host "ok"
  } catch {
    $Failures.Add("${Name}: $_")
    Write-Host "FAIL: ${Name}: $_"
  } finally {
    Set-PathState $RunnerPath
    Set-Marker $RunnerMarker
  }
}

try {
  Scenario 'without /ADDTOPATH the Path is untouched' {
    $dir = New-InstallDir
    Set-PathState (New-State $Seed)
    Install $dir
    Assert-Path (New-State $Seed) 'after a silent install without the switch'
    Assert-Marker $null 'after a silent install without the switch'
  }

  Scenario '/ADDTOPATH appends the folder as REG_EXPAND_SZ and keeps %VAR% literal' {
    $dir = New-InstallDir
    Set-PathState (New-State $Seed)
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path (New-State "$Seed;$dir") 'after /ADDTOPATH'
    if (-not (Get-PathState).Value.Contains('%SystemRoot%\x')) { throw 'the %SystemRoot%\x entry was expanded' }
    Assert-Marker ";$dir" 'after /ADDTOPATH'
  }

  Scenario 'a second /ADDTOPATH install changes nothing' {
    $dir = New-InstallDir
    Set-PathState (New-State $Seed)
    Install $dir '/S', '/ADDTOPATH'
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path (New-State "$Seed;$dir") 'after the second install'
    Assert-Marker ";$dir" 'after the second install'
  }

  Scenario 'uninstall restores the original Path exactly and drops the marker' {
    $dir = New-InstallDir
    Set-PathState (New-State $Seed)
    Install $dir '/S', '/ADDTOPATH'
    Uninstall $dir
    Assert-Path (New-State $Seed) 'after uninstall'
    Assert-Marker $null 'after uninstall'
  }

  Scenario 'a Path ending in a separator gets no new one and keeps its own on uninstall' {
    $dir = New-InstallDir
    Set-PathState (New-State 'C:\Seed\One;')
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path (New-State "C:\Seed\One;$dir") 'after /ADDTOPATH'
    Assert-Marker $dir 'after /ADDTOPATH'
    Uninstall $dir
    Assert-Path (New-State 'C:\Seed\One;') 'after uninstall'
  }

  Scenario 'a separator the install added goes with the entry on uninstall' {
    $dir = New-InstallDir
    Set-PathState (New-State 'C:\Seed\One')
    Install $dir '/S', '/ADDTOPATH'
    Assert-Marker ";$dir" 'after /ADDTOPATH'
    Uninstall $dir
    Assert-Path (New-State 'C:\Seed\One') 'after uninstall'
  }

  Scenario 'an entry added by hand after ours survives uninstall' {
    $dir = New-InstallDir
    Set-PathState (New-State 'C:\Seed\One')
    Install $dir '/S', '/ADDTOPATH'
    Set-PathState (New-State "$((Get-PathState).Value);X")
    Uninstall $dir
    Assert-Path (New-State 'C:\Seed\One;X') 'after uninstall'
  }

  # As Path entries, a ';' would split into two and a '%' would expand, so neither is added.
  foreach ($odd in 'a%b', 'a;b') {
    Scenario "an install folder holding '$odd' is refused" {
      $dir = Join-Path (New-InstallDir) $odd
      Set-PathState (New-State $Seed)
      Install $dir '/S', '/ADDTOPATH'
      Assert-Path (New-State $Seed) 'after /ADDTOPATH'
      Assert-Marker $null 'after /ADDTOPATH'
      Uninstall $dir
      Assert-Path (New-State $Seed) 'after uninstall'
    }
  }

  Scenario 'an entry already there in another case with a trailing \ is left alone' {
    $dir = New-InstallDir
    $before = New-State "C:\Seed\One;$($dir.ToUpperInvariant())\"
    Set-PathState $before
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path $before 'after /ADDTOPATH'
    Assert-Marker $null 'after /ADDTOPATH'
    Uninstall $dir
    Assert-Path $before 'after uninstall'
  }

  # 1500 is past what NSIS can read at all, so the registry probe alone keeps it safe.
  foreach ($length in 1000, 1023, 1500) {
    Scenario "a $length-character Path is left unchanged and the install succeeds" {
      $dir = New-InstallDir
      if ($length + 1 + $dir.Length -le 1022) { throw "the folder $dir is too short to push the Path past the limit" }
      $before = New-State ('C:\' + ('p' * ($length - 3)))
      Set-PathState $before
      Install $dir '/S', '/ADDTOPATH'
      Assert-Path $before 'after /ADDTOPATH'
      Assert-Marker $null 'after /ADDTOPATH'
    }
  }

  Scenario 'an absent Path is created, then deleted by uninstall' {
    $dir = New-InstallDir
    Set-PathState $null
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path (New-State $dir) 'after /ADDTOPATH'
    Assert-Marker $dir 'after /ADDTOPATH'
    Uninstall $dir
    Assert-Path $null 'after uninstall'
  }

  Scenario 'a REG_SZ Path becomes REG_EXPAND_SZ' {
    $dir = New-InstallDir
    Set-PathState (New-State $Seed 'String')
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path (New-State "$Seed;$dir") 'after /ADDTOPATH'
  }

  Scenario 'a REG_DWORD Path is left untouched' {
    $dir = New-InstallDir
    $before = New-State 1 'DWord'
    Set-PathState $before
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path $before 'after /ADDTOPATH'
    Assert-Marker $null 'after /ADDTOPATH'
  }

  Scenario 'a REG_MULTI_SZ Path is left untouched' {
    $dir = New-InstallDir
    $before = New-State ([string[]]@('C:\Seed\One', 'C:\Seed\Two')) 'MultiString'
    Set-PathState $before
    Install $dir '/S', '/ADDTOPATH'
    Assert-Path $before 'after /ADDTOPATH'
    Assert-Marker $null 'after /ADDTOPATH'
  }

  Scenario '/P /ADDTOPATH with the entry already there is a no-op' {
    $dir = New-InstallDir
    Set-PathState (New-State $Seed)
    Install $dir '/S', '/ADDTOPATH'
    $after = Get-PathState
    Install $dir '/P', '/ADDTOPATH'
    Assert-Path $after 'after the passive install'
    Assert-Marker ";$dir" 'after the passive install'
  }

  # The updater's passive install skips the reinstall page, so the old uninstaller never runs.
  Scenario 'an in-app update keeps the PATH entry and the marker' {
    $dir = New-InstallDir
    Set-PathState (New-State 'C:\Seed\One')
    Install $dir '/S', '/ADDTOPATH'
    $after = Get-PathState
    Invoke-Setup $Installer ((@($UpdaterArgs) + "/D=$dir") -join ' ')
    Assert-Path $after 'after the update'
    Assert-Marker ";$dir" 'after the update'
    Uninstall $dir
    Assert-Path (New-State 'C:\Seed\One') 'after uninstall'
  }

  Scenario 'installing to A and then to B leaves only B' {
    $a = New-InstallDir
    $b = New-InstallDir
    Set-PathState (New-State $Seed)
    Install $a '/S', '/ADDTOPATH'
    Install $b '/S', '/ADDTOPATH'
    Assert-Path (New-State "$Seed;$b") 'after the install to B'
    Assert-Marker ";$b" 'after the install to B'
    Uninstall $b
    Assert-Path (New-State $Seed) 'after uninstalling B'
  }
} finally {
  Set-PathState $RunnerPath
  Set-Marker $RunnerMarker
  Remove-Item -LiteralPath $Root -Recurse -Force -ErrorAction SilentlyContinue
}

if ($Failures.Count -gt 0) {
  Write-Host "$($Failures.Count) scenario(s) failed:"
  $Failures | ForEach-Object { Write-Host "  $_" }
  exit 1
}
Write-Host 'every PATH scenario passed'
