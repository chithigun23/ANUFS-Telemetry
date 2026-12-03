# Firmware crate

The MCU-side crate. It is built separately from the PC workspace (it is listed under `exclude` in `../Cargo.toml`) because it targets the chip.

```
rustup target add thumbv8m.main-none-eabihf
cargo build --release
```

Two programs are built from it:

| Program | Purpose | Status |
|---|---|---|
| `bringup` (`src/bin/bringup.rs`) | Checks every feature and device on a freshly assembled board | Ran once on the first board (BENCH-NOTES.md, section 9); SD slots not yet tested |
| `telemetry-firmware` (`src/main.rs`) | The logger the board exists for | Compiles; never run as a whole (see below) |

## Running the bring-up test

1. Assemble the board in the stages of `../../hardware/ASSEMBLY.md`.
2. Fit a card in each SD slot (the test saves and restores the blocks it uses, but use a card you can afford to lose), connect the GNSS antennas (ANN-MB5 on J7 and J8, with sky view if you want a fix), and put the board flat and still on the bench.
3. Connect the debug probe to J12 and power the board from USB-C or J1 (J12 has no 3.3 V pin).
4. Run:

```
cd software/firmware
cargo run --release --bin bringup
```

`probe-rs` flashes the board and prints the log (the chip name `STM32H523RC` is the one `probe-rs chip list` reports). Each check prints one line:

```
[PASS] imu.whoami - WHO_AM_I = 0x6b
[FAIL] gnss.u10.stream - no data at 460800 baud (check UART4, level shifter U12, module power)
```

Colours on the five status LEDs at the end: green = everything in that group passed, red = at least one check failed, dark = nothing ran. In order: 0 system (clock, buttons, watchdog), 1 GNSS, 2 SD1, 3 SD2, 4 sensors (IMU, LED drivers, CAN).

### What it checks

| Group | Check | Pass when |
|---|---|---|
| System | `sys.hse` | The 24 MHz crystal starts (tested before the HAL commits to it, so a bad crystal gives a report, not a hang) |
| System | `sys.clock` | The MCU clock agrees with the GNSS pulse-per-second to within 200 ppm (needs a fix) |
| System | `sys.switches` | Information only: levels of the SW1 and SW2 pins |
| Sensors | `led.i2c`, `led.verify` | Both TLC59108 answer at 0x40 and 0x41 and read back what was written |
| Sensors | colour test | Information: lights each driver bank in turn, then both, then each LED alone; **look at the board** to see which bank is red |
| Sensors | `imu.whoami`, `imu.init`, `imu.int1`, `imu.static` | WHO_AM_I is 0x6B, the registers read back, INT1 signals data ready, and at rest the acceleration magnitude is 0.85 to 1.15 g with small gyro offset and a plausible temperature |
| Sensors | `can1.loopback`, `can2.loopback` | 32 frames each come back intact through the controller's internal loopback |
| Sensors | `can.cross` | With J4 joined to J5 (CAN_H to CAN_H, CAN_L to CAN_L, 120 ohm across the pair), frames cross both ways through both transceivers. Skipped if nothing crosses |
| GNSS | `gnss.u10.stream` | NMEA arrives with under 5 % bad checksums (tries 460800, 115200, 9600 and 38400 baud) |
| GNSS | `gnss.u10.tx` | The module answers `$PAIR051`, which proves the MCU-to-module path |
| GNSS | `gnss.u10.reset` | The module goes silent while PC6 is held and talks again after release |
| GNSS | `gnss.u10.pps`, `gnss.u13.pps` | About one pulse per second over 12 s (information only without a fix) |
| SD1, SD2 | init, read, write | The card reports a plausible size, block 0 reads, and 16 blocks at the end of the card can be written, read back and then restored |
| System | `usb` | Skipped: not exercised by this program |

The thresholds are in `../crates/tel-selftest`, where they are unit tested on the PC (27 tests).

### Things the test cannot know yet

These come from the schematic, not from a working board, so a failure here may be the test and not the board:

- **Which LED driver pin is red.** `RED_BANK` in `bringup.rs` is a guess. If the final result colours look inverted, flip it.
- **Polarity of the GNSS reset line** (PC6 through Q2), the CAN silent pin (PA10), the transceiver fault pins and the SD card-detect switches. The test reports the levels it reads.
- **Whether `$PAIR051` is answered by U10 on UART1 at the module's default baud.** The test tries four rates.
- **The LED open-load flags.** They are printed, not judged.

## The logger

Plug and play: fit a microSD card in each slot **before** powering up, flash, and it runs with no PC involved.

```
python flash.py                 test, build, flash boot loader + main logger + golden logger
flash-logger.cmd                the same, double-clickable
python flash.py --new-golden    also replace the golden image (only after a build has proven itself)
```

**Do not use `cargo run` for the logger**: it writes the logger alone over the boot loader. The bench programs overwrite it too, so run `python flash.py` after using one. The board must be powered, with the probe on J12.

### Boot loader and golden image

| Flash | Size | What |
|---|---|---|
| `0x08000000` | 8K | Boot loader (`../boot`): checks both images, picks one, starts the watchdog. Never writes flash |
| `0x08002000` | 144K | Main logger |
| `0x08026000` | 104K | Golden logger: frozen copy (`golden/golden.bin`) with no LEDs, no second card, no GNSS writes or restarts, no buffered CAN, never formats a card |

Each image ends in a length and CRC-32 footer. The golden image runs when the main one fails its check, or has been reset by a panic, fault or watchdog three times without staying up for 60 s. A power cycle or new main firmware clears that count. Golden logs name the firmware `tel-gold`, and their boot event has 256 added to the reset cause. The rules are in `../crates/tel-boot` (unit tested).

Testing the fallback: `python flash.py --corrupt app`, `--corrupt golden`, `--crash-test`, `--hang-test`. All four were run on the board on 2026-12-02 and behaved as described. Reflash with plain `python flash.py` afterwards.

Limits: a crash loop that starts after more than 60 s of running does not trigger the fallback; a power cycle gives a bad main image three more tries; the boot sector is not write protected.

### What a card needs

**To read the card on a PC without administrator rights** (recommended): format it FAT32 in Explorer, then

```
python make-card.py D:
cargo run --release -p tel-decode -- info D:\TELEM.LOG       (from `software`, after a run)
```

This makes a 2 GiB `TELEM.LOG` (`--gb` up to 3.9). The logger writes inside that file and only ever reads the filesystem, so a power cut cannot damage it. The file must be in one piece, which `make-card.py` checks. When it is full, logging stops: copy the data off and run `make-card.py D: --replace`. If the file cannot be used, the card is left alone and its LED shows it unusable. Finding the file reads its whole FAT chain at each start, so a larger file starts a little later.

**A card without that file** is used as raw blocks only if there is nothing to lose: it is blank, it is an empty FAT32 card, or it already holds this logger's raw log. **A card with other files, or a filesystem that cannot be inspected (exFAT, NTFS, FAT16), is left untouched and nothing is recorded** (the LED blinks). New cards over 32 GB usually come as exFAT: set them up with `make-card.py` first. A raw card is read back with `tel-decode` (see `../README.md`), which needs administrator rights on Windows.

It only does this in one clear case: the card is mounted for the first time since power-up, the first block is not a log header, and none of blocks 0 to 3 carries log magic. It never formats on a read error (the card may hold a log that cannot be read at this moment), when the header describes a region of a different size, when a damaged header still has hint or data blocks behind it, or when a card is swapped while running. Those leave the slot unused and the LED off. **After swapping a card, reboot the logger** so the new card is looked at as a first mount. `tel-decode prepare` does the same job from a PC if you prefer to prepare cards yourself. Build with `--no-default-features` for a logger that never formats.

Insert both cards before power-up. A card put in later is not noticed while the other card is logging (the card-detect switches are not used).

### What you should see

Only **LED2** is lit: red without a GNSS fix, green with one. **Solid means a session is being recorded; blinking means nothing is being written.** Dark means no power, or the golden logger. The other LEDs stay off. The drivers are written blind at about 1 kHz because of the poor SDA connection, and on the first board writes do not get through without the ST-Link attached, so the LED can be stale: do not rely on it until that joint is fixed.

The table below is the five-colour scheme `tel-core` computes; the logger no longer shows it:

| LED | Meaning |
|---|---|
| 1 system | Red: starting up. Blinking red: no usable card. Blinking amber: setting up the GNSS module. Steady amber: waiting for a fix, or logging without one. Green: logging with a fix. |
| 2 GNSS | Red: module not configured. Blinking amber: searching. Steady amber: fix. Green: RTK fixed with a heading. |
| 3 SD1 | Off: no card or not mountable. Blinking amber: card present, not mounted. Green: card ready. Red: write fault. |
| 4 SD2 | Same as SD1 |
| 5 sensors | Green: IMU and both CAN buses delivering. Amber: IMU only (a CAN bus is silent). Red: no IMU data. |

Expect a delay before logging starts. After a power cycle the GNSS modules cold-start (they have no backup power), which can take minutes with a clear sky. The logger waits up to two minutes for a fix, then starts anyway with every sample flagged `NO_FIX_START`. IMU and CAN data from the wait are not recorded. Indoors it will always start by timeout.

What it does, in order:

1. Checks the crystal (falls back to the internal oscillator and says so), starts the LED drivers, and starts both executors.
2. Each card task initialises its card and looks for a log region. The supervisor waits for both reports.
3. The GNSS task finds the baud rate the module is using (460800 first, then 115200, 9600, 38400) and streams NMEA while it waits. When the supervisor asks, it checks the module settings (10 Hz, 460800 baud, `$PQTMTAR` on). On the real module only `$PQTMTAR` is ever wrong (it is off after every power cycle), and the logger switches it on live with one command, with no restart; this was confirmed on the board. If the interval or baud rate is also wrong it runs the full apply sequence (power down, set, save, power up), restarts the module through PC6 and verifies; that path has not run on hardware. If configuration fails the module is restarted so it is not left powered down, logging still starts and every sample is flagged `NO_FIX_START`.
4. When there is a fix (or after two minutes without one) the supervisor opens a session on each good card: a session header, a boot event, then records.
5. Records: one `Sample` per GNSS epoch (position, speed, heading, IMU window means and peaks, flags, counters), the newest SBG signals, raw CAN frames from both buses in batches, and events. Both cards get every record. Without GNSS data a sample is still written five times a second so the IMU and CAN are not lost.
6. The watchdog (3 s) is fed by the supervisor only while GNSS, IMU, the logger and the supervisor have all reported in recently.

Task layout:

| Executor | Tasks |
|---|---|
| High priority (interrupt `UART5`, below the peripheral interrupts) | PPS capture (TIM1), GNSS (UART4 with DMA ring buffer), IMU (SPI1, data-ready on PC4), CAN1, CAN2, SD1 (SDMMC1), supervisor and watchdog |
| Thread mode (lowest) | SD2 (SPI mode, blocking) |

SD2's driver blocks the CPU during a transfer, which is why it sits below everything else: the UART ring buffer, the CAN FIFOs and the watchdog all keep being served while it waits.

The numbers to confirm on the bench, all in `src/board.rs`: `CAN1_BITRATE` and `CAN2_BITRATE` (both 1 Mbit/s placeholders, so CAN data is only decoded once they match the car; the controllers never transmit, so a wrong rate cannot disturb a bus) and `RED_BANK`. The rover (U13) is not connected to the MCU's serial port: its heading reaches the MCU through U10, so `$PQTMTAR` is enabled on U10. That U10 reports `$PQTMTAR` on UART1 was confirmed on the board, but it carries no heading solution yet (see `BENCH-NOTES.md`), so heading columns stay empty until the module link is fixed.

### What is verified and what is not

Proven on the real board by the small test programs (details in `BENCH-NOTES.md`): the crystal and PLL, the IMU (and the 60 ms start-up settle the logger now applies), the GNSS receive path at 460800 baud on the DMA ring buffer, the module reset line (active high), the live `$PQTMTAR` write, both 1PPS inputs, both CAN transceivers (pin level and FDCAN, with no bus), and the LED drivers once the SDA short was cleared.

Proven only on the PC (340 tests, clippy clean, chip build clean): the block log format and crash recovery, the storage driver, the supervisor, fusion, the clock, NMEA and CAN decoding, the GNSS configure sequence, and the whole pipeline from NMEA bytes to two cards and back through `tel-decode`.

**Not yet run on hardware, in order of risk:**

1. Both SD slots: SDMMC1 initialisation and 4-bit transfers at 25 MHz, SPI-mode SD2 and its blocking writes, and the whole-card format. The first board run lost the probe during the SD stage, so nothing is known.
2. The logger as one program: the executor split, interrupt priorities, queue sizes under real CAN traffic and the watchdog with real timing.
3. The full GNSS apply sequence (only needed if the module's interval or baud rate is ever wrong).
4. The LED colours (`RED_BANK`), and CAN decoding (the bit rates are placeholders until the MoTeC configuration is known).

When the logger is first run, watch the RTT log (`probe-rs attach`, see `BENCH-NOTES.md`): it prints one line per stage (`card 1: log region found`, `GNSS: $PQTMTAR output switched on`, `card 1: session 1 open`).

Known limits of this version:

- The card-detect switches are not used; a card that is removed shows up as a failed write, and a card fitted after power-up is not noticed while another card is logging.
- The card id given to a freshly formatted card is a hash of the card serial (slot 1 only), the capacity and the boot clock. On slot 2 there is no serial, so two identical cards formatted in the same boot could in principle get ids that collide; the id is only used to tell cards apart on a PC.
- The GNSS configuration is tried at most twice per boot (with a module restart in between). If both fail, logging carries on with whatever the module provides and `$PQTMTAR` heading may be missing.
- A card that is formatted by the board has no filesystem. It cannot be read by a PC without `tel-decode`.
- The second GNSS module's PPS (PA3) is not captured; only U10's drives the clock.
- No USB console yet.
- CAN receive timestamps are taken when the frame is read, not from the controller's hardware timestamp.
- A full card ends the session and is reported as a card fault.

## Automatic checks (`run-checks.py`)

Runs the parts of the board test procedure that a PC can judge and writes `results/latest.json`, which the tickable test page on the internal website loads (`/telemetryTest/`). Needs Python 3, the tools above and probe-rs. Run from this folder:

```
python run-checks.py dfu                        is the board seen in USB DFU mode?
python run-checks.py bringup                    flash the self-test by ST-Link, read its report
python run-checks.py logger --erase-cards       flash the logger (takes over both cards), watch it start
python run-checks.py logger --no-flash          read the running logger, after a power cycle
python run-checks.py sd --slot 1 --drive N      judge a card's log (administrator shell, read only)
python run-checks.py sd --slot 2 --drive N      the second card also compares the two
```

A step it cannot decide from the evidence is left open. The log parsers and the card stage have been run on the PC (simulated log lines and card images); nothing has been run against the board or a real card.

## What is in `src/`

- `src/board.rs`: clock setup and the board constants above, shared by both programs.
- `src/shared.rs`: the record queues, the supervisor event queue and the small amount of state tasks share.
- `src/sd.rs`: the two `BlockDevice` adapters the log uses.
  - `Sd1`: SDMMC1 4-bit (slot J3), over the `embassy-stm32` storage device.
  - `Sd2`: SPI mode (slot J11) over the `embedded-sdmmc` driver. The card must see at least 74 clocks at 400 kHz or less with chip select high before the first command, and the SPI clock can be raised after the card is initialised (`Sd2::with_spi`). Both programs do both steps.
- `src/bin/bringup.rs`: the self-test described above.
- `src/main.rs`: the logger.
