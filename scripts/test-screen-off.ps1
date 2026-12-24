# Start a full track with at least 30 seconds left, on an emulator only.
param(
    [string]$Serial = "emulator-5554",
    [string]$Adb = "$env:ANDROID_HOME\platform-tools\adb.exe"
)

$ErrorActionPreference = "Stop"
if ($Serial -notmatch '^emulator-\d+$') { throw "Requires an emulator." }

function Invoke-EsoundDevice {
    $result = & $Adb -s $Serial @args
    if ($LASTEXITCODE -ne 0) { throw "adb $args failed." }
    $result
}

$appProcess = Invoke-EsoundDevice shell pidof com.esound.rs
if (!$appProcess) { throw "Start playback first." }

function Get-EsoundPosition {
    # Force publication of actual consumed PCM, independent of the system's
    # extrapolated MediaSession clock and the activity's render loop.
    Invoke-EsoundDevice shell cmd media_session dispatch pause
    Start-Sleep -Milliseconds 650
    $dump = (Invoke-EsoundDevice shell dumpsys media_session) -join "`n"
    $pattern = "(?s)ownerPid=$appProcess,.*?state=PlaybackState \{state=(?:PAUSED\()?2\)?, position=(\d+)"
    $match = [regex]::Match($dump, $pattern)
    if (!$match.Success) { throw "No paused session for PID $appProcess." }
    Invoke-EsoundDevice shell cmd media_session dispatch play
    return [long]$match.Groups[1].Value
}

function Assert-EsoundProgress([long]$Before, [long]$After, [string]$Scenario) {
    Write-Host "$Scenario in process $appProcess, position $Before ms to $After ms."
    if ($After - $Before -lt 3000) { throw "Insufficient PCM progress." }
    if ((Invoke-EsoundDevice shell pidof com.esound.rs) -ne $appProcess) {
        throw "Process restarted."
    }
}

$start = Get-EsoundPosition
Invoke-EsoundDevice shell input keyevent KEYCODE_HOME
Start-Sleep -Seconds 5
$homePosition = Get-EsoundPosition
Assert-EsoundProgress $start $homePosition "Home"
try {
    Invoke-EsoundDevice shell input keyevent KEYCODE_SLEEP
    Start-Sleep -Seconds 6
    $power = Invoke-EsoundDevice shell dumpsys power
    if (!($power -match 'mWakefulness=Asleep')) { throw "Screen still on." }
    $off = Get-EsoundPosition
    Assert-EsoundProgress $homePosition $off "Display OFF"
} finally {
    Invoke-EsoundDevice shell input keyevent KEYCODE_WAKEUP
    Invoke-EsoundDevice shell input keyevent 82
}
Write-Host "PASS. Background and screen-off playback, pause and resume."
