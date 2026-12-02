<#
Flash through the ST-Link. For the logger this runs flash.py (tests, then boot loader, main and
golden images). Other programs go through STM32CubeProgrammer and OVERWRITE the boot loader:
run this again without -Bin afterwards.

Run from anywhere:   powershell -ExecutionPolicy Bypass -File flash-logger.ps1
Or double-click:     flash-logger.cmd

Why not `cargo run`: on the bench setup probe-rs could not write the large image reliably, and
CubeProgrammer could (BENCH-NOTES.md, section 2). Each attempt verifies the write; the script
retries, alternating the SWD clock, until "Download verified successfully" appears.

Before running: board powered from J1 or USB-C, probe on J12 (SWDIO, SWCLK, NRST, GND), one
microSD card in each slot. The logger formats a card that has no log region (see README.md).

Optional parameters:
  -Bin <name>   program to flash (default telemetry-firmware, the logger; "bringup" for the self-test)
  -Tries <n>    attempts before giving up (default 8)
#>
param(
    [string]$Bin = "telemetry-firmware",
    [int]$Tries = 8
)

$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot

# The logger is never written on its own: that would erase the boot loader and the golden image.
if ($Bin -eq "telemetry-firmware") {
    $ErrorActionPreference = "Continue"
    & python (Join-Path $PSScriptRoot "flash.py")
    exit $LASTEXITCODE
}

# --- tools -------------------------------------------------------------------------------------
$programmer = $env:STM32_PROGRAMMER_CLI
if (-not $programmer) {
    $programmer = "C:\Program Files\STMicroelectronics\STM32Cube\STM32CubeProgrammer\bin\STM32_Programmer_CLI.exe"
}
if (-not (Test-Path -LiteralPath $programmer)) {
    throw "STM32_Programmer_CLI.exe not found at '$programmer'. Install STM32CubeProgrammer or set STM32_PROGRAMMER_CLI."
}

$objcopy = $env:OBJCOPY
if (-not $objcopy) {
    $onPath = Get-Command arm-none-eabi-objcopy -ErrorAction SilentlyContinue
    if ($onPath) {
        $objcopy = $onPath.Source
    } else {
        # The copy that ships with STM32CubeIDE; take the newest one.
        $found = Get-ChildItem -Path "C:\ST" -Filter "arm-none-eabi-objcopy.exe" -Recurse -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if ($found) { $objcopy = $found.FullName }
    }
}
if (-not $objcopy -or -not (Test-Path -LiteralPath $objcopy)) {
    throw "arm-none-eabi-objcopy not found. Install the Arm GNU toolchain or STM32CubeIDE, or set OBJCOPY."
}

# --- build -------------------------------------------------------------------------------------
Write-Host "Building $Bin ..."
& cargo build --release --bin $Bin
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

$targetDir = $env:CARGO_TARGET_DIR
if (-not $targetDir) { $targetDir = Join-Path $PSScriptRoot "target" }
elseif (-not [System.IO.Path]::IsPathRooted($targetDir)) { $targetDir = Join-Path $PSScriptRoot $targetDir }
$elf = Join-Path $targetDir "thumbv8m.main-none-eabihf\release\$Bin"
if (-not (Test-Path -LiteralPath $elf)) { throw "Built image not found at '$elf'" }
$hex = Join-Path $PSScriptRoot "$Bin.hex"
& $objcopy -O ihex $elf $hex
if ($LASTEXITCODE -ne 0) { throw "objcopy failed" }
Write-Host ("Image: {0} ({1:N0} bytes of hex)" -f $hex, (Get-Item -LiteralPath $hex).Length)

# --- flash -------------------------------------------------------------------------------------
$speeds = @(480, 100)
for ($i = 1; $i -le $Tries; $i++) {
    $freq = $speeds[($i - 1) % $speeds.Count]
    Write-Host "Flash attempt $i of $Tries at $freq kHz ..."
    # Windows PowerShell 5.1 turns anything a native program writes to stderr into an error record,
    # which "Stop" would treat as fatal and end the retry loop. Relax it for this call only.
    $ErrorActionPreference = "Continue"
    $out = & $programmer -c port=SWD freq=$freq mode=UR reset=HWrst -e all -w $hex -v -rst 2>&1 | Out-String
    $ErrorActionPreference = "Stop"
    if ($out -match "Download verified successfully") {
        Write-Host ""
        Write-Host "Flashed and verified. The board has been reset and is running $Bin."
        Write-Host "Insert the cards before power-up. See README.md for the LED meanings and what to expect."
        exit 0
    }
    Write-Host "  not verified, retrying"
}
Write-Host ""
Write-Host "Could not flash after $Tries attempts. Check the SWD wires (especially GND and SWDIO), the board power and the probe USB cable, then run again."
exit 1
