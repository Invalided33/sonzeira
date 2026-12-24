# Play a track with at least 40 s left before running this script.
# Uses only the Android emulator's simulated GSM modem.
param(
    [string]$Serial = "emulator-5554",
    [string]$Adb = "$env:ANDROID_HOME\platform-tools\adb.exe"
)

$ErrorActionPreference = "Stop"
if ($Serial -notmatch '^emulator-\d+$') {
    throw "This test requires an Android emulator serial."
}

function Invoke-EmulatorAdb {
    $lines = & $Adb -s $Serial @args
    if ($LASTEXITCODE -ne 0 -or ($lines -match '^KO:')) {
        throw "adb $args failed. $lines"
    }
    $lines
}

$appPid = (Invoke-EmulatorAdb shell pidof com.esound.rs)
if (!$appPid) { throw "Start Sonzeira and play a track first." }

function Get-PlaybackLog {
    (Invoke-EmulatorAdb logcat -d --pid=$appPid -v epoch) -match 'audio focus playing=|audio output \d+ started'
}

function Wait-PlaybackEvent([string]$Pattern, [string]$Previous) {
    $timeout = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $line = Get-PlaybackLog | Where-Object { $_ -match $Pattern } | Select-Object -Last 1
        if ($line -and $line -ne $Previous) {
            Write-Host $line
            return $line
        }
        Start-Sleep -Milliseconds 250
    } while ([DateTime]::UtcNow -lt $timeout)
    throw "Timed out waiting for $Pattern in process $appPid."
}

$number = "5550198"
$previousFrame = -1
# The last ring verifies that audio advanced after the answered call, even
# when the phone UI kept the Activity in the background.
foreach ($scenario in @("decline", "answer", "verify progress")) {
    Write-Host "Testing $scenario on $Serial with PID $appPid"
    $baseline = @(Get-PlaybackLog)
    $lastPause = $baseline -match 'playing=false' | Select-Object -Last 1
    $lastResume = $baseline -match 'playing=true' | Select-Object -Last 1
    $lastOutput = $baseline -match 'audio output' | Select-Object -Last 1
    Invoke-EmulatorAdb emu gsm call $number | Out-Null
    try {
        $paused = Wait-PlaybackEvent 'playing=false' $lastPause
        if ($scenario -eq "answer") {
            Invoke-EmulatorAdb emu gsm accept $number | Out-Null
        }
        Start-Sleep -Seconds 2
    } finally {
        Invoke-EmulatorAdb emu gsm cancel $number | Out-Null
    }
    $resumed = Wait-PlaybackEvent 'playing=true' $lastResume
    Wait-PlaybackEvent 'audio output' $lastOutput | Out-Null
    $before = [long]([regex]::Match($paused, 'frame=(\d+)').Groups[1].Value)
    $after = [long]([regex]::Match($resumed, 'frame=(\d+)').Groups[1].Value)
    if ($before -ne $after) { throw "Position changed during interruption ($before to $after)." }
    if ($previousFrame -ge 0 -and $before - $previousFrame -lt 48000) {
        throw "Less than one second of PCM consumed after resuming."
    }
    if ((Invoke-EmulatorAdb shell pidof com.esound.rs) -ne $appPid) {
        throw "App restarted during the test."
    }
    $previousFrame = $after
    Start-Sleep -Seconds 3
}
Write-Host "PASS. Same process, preserved positions, output reopened and PCM advanced."
