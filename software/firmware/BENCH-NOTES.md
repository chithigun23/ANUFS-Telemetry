# Bench notes: first power-up session, 2026-11-03

What was tested on the real board, what was learned, how to rerun each test, and
what is left to do. Written at the end of the session so the work can be picked up
later without redoing the debugging. Everything marked "inference" or
"unverified" is exactly that.

Naming used throughout: **board IMU** is U3, the ASM330LHHX on SPI1. It is
independent of the GNSS system. **Quectel module IMU** would be an IMU inside the
LC29HEA modules U10 and U13; none was found (see open questions). The **SBG
Ellipse** is the car's own inertial unit on the CAN buses.

## 1. Temporary hardware change: REMOVE LATER

A patch wire is soldered from the `CORRECTION` net (U10 pin 18 to U13 pin 21;
a via about (50.7, 41.9) mm in the KiCad file) to **SW1 pin 1**, which is net
`SW_D` = MCU pin **PC3**. It is used by `gnss_sniff` to read the module-to-module
link. Remove it when the sniffing is finished, and before running `bringup`
(its button check reads PC3) or using SW1.

- The wire is receive-only; nothing in the firmware drives PC3 as an output.
- The link is 2.8 V logic, which PC3 reads as high. Do not connect anything that
  drives 5 V.
- Planned move: put the free end on the `HEADING` net (U13 pin 20 to U10 pin 19;
  vias at about (75.08, 40.86), (64.39, 38.58), (72.01, 39.62), (38.48, 41.15) mm)
  to see whether U13 is replying (see section 5).
- During the session a solder bridge between U10 pins 18 and 19 was made by
  accident and removed. Adjacent pins 17 to 20 on U10 and U13 are worth a
  continuity check if the heading stays broken.

## 2. How to build, flash and read a test program

The debug probe is the ST-Link of a 32L476GDISCOVERY on J12. **probe-rs cannot
flash reliably on this setup**; use CubeProgrammer to flash and probe-rs only to
read the log. All commands run in `software/firmware`.

```
cargo build --release --bin <name>
arm-none-eabi-objcopy -O ihex target/thumbv8m.main-none-eabihf/release/<name> <name>.hex
STM32_Programmer_CLI -c port=SWD freq=480 mode=UR reset=HWrst -e all -w <name>.hex -v -rst
probe-rs attach --chip STM32H523RC --speed 125 target/thumbv8m.main-none-eabihf/release/<name>
```

- Tools: `STM32_Programmer_CLI.exe` is in `C:\Program Files\STMicroelectronics\STM32Cube\STM32CubeProgrammer\bin`;
  `arm-none-eabi-objcopy.exe` is in STM32CubeIDE's `gnu-tools-for-stm32` folder.
- The ELF has no file extension, so CubeProgrammer refuses it ("invalid ELF");
  convert to HEX as above.
- If "Download verified successfully" does not appear, repeat. Retry at
  `freq=480` and `freq=100` alternately. Very slow speeds (24 kHz) corrupted
  writes more, not less.
- Image size matters on this link: about 22 KB verified every time, 44 to 64 KB
  often needed several tries.
- Every test program waits 6 s after boot so `probe-rs attach` can catch the whole
  log. Output is defmt over RTT.
- The board must be powered from USB-C or J1 (J12 has no 3.3 V pin).
- Windows Application Control blocks newly built build-script programs (error
  4551). Plain `cargo build --release` works because those are cached; do not add
  `--config profile...` flags or change Cargo profiles, and do not build into the
  long scratch path.

## 3. Test programs (`software/firmware/src/bin`)

| Program | What it does | Needs |
|---|---|---|
| `imu_capture` | Board IMU: WHO_AM_I, 832 samples to RAM, stats and CSV | nothing |
| `led_test` | LED animation (pre-existing, unchanged) | working I2C to U8/U9 |
| `led_diag` | LED bus diagnostic: pin levels and a bit-banged I2C scan | nothing |
| `can_test` | Both TCAN337 transceivers with no bus: pin-level and FDCAN normal mode | nothing |
| `gnss_test` | U10 stream, `$PAIR051`, `$PQTMTAR`, 45 s fix watch, both 1PPS, clock vs GNSS | antennas |
| `gnss_query` | Read-only queries to U10 (version, receiver mode, UART baud, TAR rate) | nothing |
| `gnss_rtcm` | Tries `$PAIR432,1` and `$PAIR436,1` and looks for RTCM3 on UART1 | antennas |
| `gnss_sniff` | Reads the module-to-module link on PC3 | **patch wire** |
| `gnss_baudtest` | Ring-buffered UART after a baud change away and back | nothing |
| `gnss_position` | Averages GGA fixes for 2 minutes, prints mean and spread. **Written, never run.** | antennas, board still |
| `bringup` | Full self-test (IMU settle fix added; never run as a whole) | SD cards, etc. |

`can_test.rs` replaced the old `can_gnss_test.rs`, whose GNSS half had a flawed
read method. `gnss_test` supersedes that half.

## 4. Results

**Board IMU (ASM330, U3): works.** WHO_AM_I 0x6B. 832 samples in 1.88 s, no read
errors, no gaps. At rest: acceleration (17, 22, 1014) mg, magnitude 1.014 g, noise
about 1 mg; gyro offset 0.5, -1.3, -0.4 dps; die temperature about 20.9 C.
- Measured output rate **441.7 Hz against 416 Hz configured** (6.2 percent high).
  Datasheet tolerance NOT checked.
- **Startup transient:** the first sample reads about -16 g on every axis and the
  gyro shows a hump up to about 500 dps for roughly 25 ms. Fixed by discarding 60 ms
  after init in `bringup.rs` and in the logger's `imu_task`. Replaying the real
  capture through `imu_static`: first 48 samples FAIL (0.812 g, spread 17 g, gyro
  offset 37 dps); after a 30 or 60 ms settle PASS.

**CAN transceivers U4 and U7: pass with no bus.** RXD follows TXD driven dominant
(5 of 5 pulses each); FDCAN normal mode shows only ACK errors (TEC 128, error
passive, no bit errors). FAULT pins (PB6, PB10) both read **low** with no bus;
polarity is unverified (no datasheet in the repo). J4/J5 and real bus levels
untested (needs J4 joined to J5 with 120 ohm).

**GNSS U10 (LC29HEA, firmware LC29HEANR11A04S_RSA dated 2025/04/02):**
- Clean NMEA at 460800 baud, 0 bad checksums, about 65 sentences per second.
  `$PAIR051` -> `PAIR051,100` (10 Hz). `$PAIR865,0,0` -> 460800; `$PAIR865,0,1` ->
  921600 (the module-to-module UART2).
- **Reset line (PC6 through Q2) is active high:** module silent while PC6 is high,
  talking about 100 ms after release.
- `$PQTMTAR` is **off after a power cycle** (rate 0, volatile). `$PQTMCFGMSGRATE,W,PQTMTAR,1,1`
  returns OK and U10 then reports about 10 per second on UART1, so the logger's
  design assumption is confirmed.
- With both antennas and partial sky: fix quality 1 with 7 to 8 satellites,
  strongest signal 32 to 36 dB-Hz. **1PPS from both modules gave 45 pulses in
  45 s; MCU clock -8 ppm** from the GNSS second (limit 200), so the crystal is fine.
- After the board was power-cycled (volatile settings lost, no backup power) the
  modules cold-started and had no fix for the first minutes, with 5 satellites
  tracked. Expect this after every power loss.
- `$PQTMTAR` content so far: quality 1, baseline 0.000, heading and pitch empty,
  16 to 18 satellites. **No heading solution yet.**
- `$PQTMCFGRCVRMODE,R` -> `OK,1`. Third-party docs list 1 as rover and 2 as base;
  what a working moving-base U10 should read is unknown. Do not change it.

**Module-to-module link, U10 TXD2 to U13 RXD1 (`CORRECTION`):** sniffed on PC3 at
921600 baud with 0 UART errors. Exactly 10 frames per second, all the same
proprietary frame: bytes `FB 53`, id `0x1D02` (bytes `02 1D`), length u16
little-endian, payload, 2-byte check. Payload lengths 416, 456 and 496 (steps of
40; inference: one 40-byte record per tracked signal). The payload appears to
start with a double holding GPS time of week and a u16 `0x098B` = 2443 (GPS week,
inference). It is **not RTCM3** (0 valid RTCM frames). So **U10's transmit side
of the link is healthy.** The `HEADING` net (U13 to U10) has not been observed.

**Raw observations for PPK:** `$PAIR432,1` and `$PAIR436,1` were refused
(`PAIR001,432,2`, `PAIR001,436,2`; accepted commands return 0) and no RTCM appears
on U10's UART1 in the current mode. Forum reports say RTCM output needs base mode
(`$PQTMCFGRCVRMODE,W,2`), which reportedly also stops NMEA; not tried. The `FB 53`
stream above does carry observation-like data but its format is undocumented.

**LED drivers U8/U9 (TLC59108): broken, hardware fault.** Both fail I2C init with
Timeout. `led_diag` shows SCL and RESET move their nets, but **SDA (PB4) driven low
still reads high** (open-drain and push-pull), so the SDA_LED net is stuck high
whatever PB4 does. Suspects: solder bridge SDA (pin 19) to 3.3 V (pin 20) on U8 or
U9, or an open joint on U6 pin 56. Meter checks, board unpowered: R25 pin 2 to R25
pin 1 (near 0 ohm means a bridge); U6 pin 56 to R25 pin 2 (should beep). `led_test`
pins match the netlist (SCL PA8, SDA PB4, RESET PB5, U8 0x40, U9 0x41) so the code is
not the cause.

**Location:** one standalone fix read about 35.27581 S, 149.12010 E, which
OpenStreetMap places inside the Ian Ross Building (ANU building 31), about 6 m from
its southern edge. Standalone (quality 1) with HDOP 1.28 gives a few metres
outdoors and 10 m or more indoors, so a neighbouring building cannot be ruled out.
`gnss_position` was written to average fixes but has not been run.

## 5. Lessons from the debugging

1. **Do not trust one result from a test you just wrote.** The "22 percent bad
   checksums" on U10 came from reading the UART with `read_until_idle`, which drops
   bytes at 460800 baud; with the ring buffer the logger uses it is 0 bad of 162.
2. **Order effects fooled a test.** In the baud-change test each step ran after the
   previous one, so the recovery looked like it came from `start_uart()` and
   `set_config()`. A control with nothing changed showed it recovers by itself: after
   `ring.set_baudrate()` away from 460800 and back, the first 2 s window holds only
   about 44 percent of the bytes (3225 of 7320, and 3339 of 7385 on a repeat), and
   the next window is complete. Anything that judges the first stretch after a baud
   change under-counts. The logger's `find_baud`/`configure_module` were changed to
   ignore 1.5 s after a baud change (see section 7).
3. **Silent firmware settings are volatile.** `$PQTMTAR` and other changes made
   without `$PQTMSAVEPAR` vanish at power loss, and `V_BCKP` is on the same 3.3 V
   rail, so a power cycle also means a cold start (minutes without a fix).
4. **Check adjacent pins for bridges** on every fine-pitch part. Pins 19 and 20 of
   the TLC59108 are SDA and 3.3 V; pins 18 and 19 of the LC29H modules are two
   outputs/inputs of the module link.
5. **A flaky debug link looks like firmware bugs.** Corrupted flash verifies, "core
   ID" errors and mid-run SWD faults were the probe link, not the firmware. A wire
   fix (SWDIO) helped, but writes still fail often for larger images (section 2).
6. **Label every inertial source** (board IMU, Quectel module IMU, SBG Ellipse).
7. **The logger and the full `bringup` have never run as a whole.** Everything above
   came from small single-purpose programs.

## 6. What is left to do, in order

Hardware, needs you:
1. LED SDA fault: the meter checks in section 4. Then rerun `led_test`.
2. Heading: with the board off, check continuity on `CORRECTION` (U10 pin 18 to
   U13 pin 21), `HEADING` (U13 pin 20 to U10 pin 19), reset (U10 pin 17 to U13
   pin 8) and that none of U10 pins 17 to 20 touch each other. Then move the patch
   wire to the `HEADING` net and run `gnss_sniff` to see whether U13 answers. If
   the stream is silent, the problem is on U13's side (power, reset level at U13
   pin 8, firmware version, which is unknown).
3. CAN: join J4 to J5 (H to H, L to L, 120 ohm across) and rerun `can_test` to
   exercise the connectors and see whether the FAULT pins go high.
4. Fit SD cards, then run the SD tests in `bringup`.
5. Remove the patch wire when the sniffing is done.

Then, no hardware change:
6. After the modules have been powered for several minutes with sky view, rerun
   `gnss_test` to confirm both fix and both 1PPS are back after the power cycle.
7. Optionally run `gnss_position` (a few minutes, board still) for an averaged
   position.

Later, software:
8. Review and commit the working-tree changes (section 7).
9. Run the full `bringup`, then the logger.
10. PPK: either decode the `FB 53 / 0x1D02` observation stream (reverse
    engineering, unverified feasibility), ask Quectel how to get raw observations
    from the moving-base module without leaving NMEA mode, or use a separate
    receiver for PPK. Geoscience Australia base data (GNSS Data Centre) is free.
    Real-time RTK would need a correction source and a path into U10's UART1; none
    exists on the board.

## 7. State of the working tree (uncommitted)

Nothing was committed. Tracked files modified this session:

- `software/firmware/src/bin/bringup.rs`: 60 ms IMU settle before the static test;
  reset-polarity wording; and the section 8 changes (GNSS test on the DMA ring
  buffer with no baud change on the common path, `led.bus`, `can1.pins`/`can2.pins`,
  `gnss.u10.heading`, `imu.rate`, optional start delay). Builds; not run on hardware.
- `software/firmware/Cargo.toml`: new `attach-delay` feature (off by default) used
  by `bringup`.
- `software/firmware/src/main.rs`: 60 ms IMU settle in `imu_task`; **a real logic
  change** to `find_baud` and `configure_module` (`BAUD_SETTLE` of 1.5 s, `set_baud`,
  `pump`) so nothing is judged right after a baud change; status comment. **Not
  verified on hardware.** Review before committing.
- `software/firmware/src/board.rs`, `software/crates/tel-asm330/src/lib.rs`,
  `software/crates/tel-logfmt/src/records.rs`: comments only (measured 441.7 Hz
  against 416 Hz; `TAR_RATE` confirmed). These came from a subagent that was
  stopped part-way; check them.
- `hardware/ASSEMBLY.md`, `hardware/active_antenna_addition_BOM.md`: bench notes
  from the same subagent; check them.
- `site/` at the repository root (untracked): a 3D showcase website built from the
  real KiCad design. Run it with `site/start-site.cmd`; see `site/README.md`. Its
  status table is a snapshot of this bench session and needs updating as faults get
  fixed.
- Untracked new test programs listed in section 3. `software/firmware/README.md`
  was NOT updated; this file is the record for now.

The whole firmware crate builds with `cargo build --release`.

## 8. Changes to the real code from these lessons

**Update (done unattended after the board was disconnected):** bring-up items 1 to 6
below are now implemented in `src/bin/bringup.rs` (and `Cargo.toml` for item 6).
They build with no warnings (with and without `--features attach-delay`) but **have
not been run on the board**: the full `bringup` image is large and the probe was not
connected when this was written. Each new check is a copy of logic that was already
proven on hardware in the small test programs (`gnss_test`, `can_test`, `led_diag`,
`imu_capture`). The new check names are `led.bus`, `can1.pins`, `can2.pins`,
`gnss.u10.heading` and `imu.rate`. The things still to do are the logger review and
the host tool notes at the end of this section. The list below says what each change
is for.

**Bring-up self-test (`src/bin/bringup.rs`, `tel-selftest`):**
1. The GNSS test reads UART4 with `read_until_idle` (around lines 497 and 595). On
   the real module at 460800 baud that dropped bytes: 22 percent bad checksums,
   against 0 bad of 162 with the DMA ring buffer. `gnss_stream` fails above 5
   percent, so `gnss.u10.stream` would report a **false FAIL on a healthy
   module**. Switch to the ring buffer as `gnss_test.rs` does, and do not switch
   the baud rate away and back without settling 1.5 s.
2. Add the pin-level transceiver check from `can_test.rs`. Today `can.cross` is
   skipped with no bus and the internal loopback never touches the transceivers.
3. Add an LED bus pre-check from `led_diag.rs`: read SDA and SCL idle levels and
   confirm each can be pulled low. It would have found the stuck SDA line at once
   instead of a bare I2C timeout.
4. Heading: report separately whether `$PQTMTAR` is arriving and whether it holds a
   solution (baseline above 0 and a heading present). Enable `$PQTMTAR` (volatile)
   when its rate reads 0, since it is off after every power cycle.
5. Board IMU (ASM330, U3): print the measured output rate against the configured
   416 Hz as an info line.
6. Add a start delay (a feature flag is enough) so `probe-rs attach` after a
   CubeProgrammer flash catches the whole log. The image is about 133 KB and
   flashes poorly on this probe; consider cargo features per test group to build
   smaller images.

**What to expect the next time `bringup` runs on this board** (flash with
`cargo build --release --bin bringup --features attach-delay`, the CubeProgrammer
method in section 2, and `probe-rs attach`; the image is large, so expect several
flash retries). Based on the small tests, with the patch wire removed, the SDA fault
still present, and antennas connected:

| Check | Expected |
|---|---|
| `led.bus` | FAIL, "SDA (PB4) cannot be pulled low..." (the known hardware fault); the LED I2C checks are then skipped |
| `imu.whoami`, `imu.init`, `imu.static` | PASS (static now judges samples after the 60 ms settle) |
| `imu.rate` | Info, about 441 Hz against 416 configured |
| `can1.pins`, `can2.pins` | PASS with nothing on J4/J5 |
| `can1.loopback`, `can2.loopback` | PASS |
| `can.cross` | SKIP unless J4 is joined to J5 |
| `gnss.u10.stream`, `gnss.u10.tx` | PASS (0 bad checksums on the ring buffer) |
| `gnss.u10.heading` | Info (arrives, no heading solution) until the heading fault is fixed |
| `gnss.u10.reset` | PASS |
| `gnss.u10.pps`, `gnss.u13.pps`, `sys.clock` | PASS once there is a fix (minutes after a power cycle) |
| SD checks | FAIL or skip until cards are fitted |

If any of these differ, trust the small test program for that check and look at
what the new `bringup` code does differently.

**Logger (`src/main.rs`):** review the new `BAUD_SETTLE` logic (section 7). Checked
and fine as is: `tel-core` fusion copies a heading into a sample only when the
`$PQTMTAR` message carries one, so an empty heading is never logged as 0 degrees.

**Host tool (`tools/tel-decode`):** no change needed for today's findings. The CSV
export gates every heading column on the `HEADING_VALID` flag. Note the session
header records the configured IMU rate (416 Hz) while the real rate measured
441.7 Hz, so convert samples to time from timestamps or window sample counts. If
PPK is wanted later, the logger needs a new record type for raw GNSS bytes in
`tel-logfmt`, with decode support in `tel-decode`.

## 9. First full `bringup` run, 2026-11-05

Flashed with the section 2 method (first attempt verified, 403 KB hex), probe-rs attach for the log.

- **Crash found and fixed:** `sys.uid` (`embassy_stm32::uid::uid_hex()`) took a precise BusFault at
  0x08FFF80B on this chip and hard-faulted the whole run. The line was removed from
  `bringup.rs` (informational only). Cause of the fault not investigated. The logger reads the same
  UID at `main.rs` `card_cycle`, but only with the `auto-prepare` feature and an unmountable card,
  so it has not faulted there; it would on the same read.
- **False FAIL fixed:** `gnss.u10.reset` counted sentences already queued in the 4096-byte ring
  (57, about one full ring) as "talking with PC6 high". The check now drains the ring for 300 ms
  first. Rerun: silent while PC6 high, 145 sentences after release (PASS). The reset line is
  active high, as in section 4.
- **Result after both fixes: 12 passed, 3 failed, 2 skipped.** The failures are the known SDA fault
  (`led.bus`) and the two SD slots with no card fitted. Skips: `can.cross` (J4 not joined to J5) and `usb`.
- Everything else passed on the full image: IMU, both CAN transceivers and loopbacks, U10 stream
  and transmit path. No GNSS fix (indoors); heading still "arrives, no solution".
- **USB DFU: not working.** With BOOT0 held and reset tapped, VTOR read 0x0BF97000 (ROM bootloader
  running, version 0xE2) but the PC saw no STM32 BOOTLOADER device and no unknown-device entry, with
  two different cables. The fault is on the board's D+/D- path (J6, U11 or the PA11/PA12 joints). Not
  yet probed. U11 was found flipped earlier (VBUS clamped to 0.6 V) and reworked; check its joints.

### Update, later on 2026-11-05: LED I2C fixed
The SDA net (SDA_LED) was shorted to 3.3 V. It was found by measuring TP2 against the right-hand pad of R25, which was still shorted with R25 lifted, so the bridge was in the U8/U9 area, not R25; it was cleared by reflowing and the short went away. R25 was lost on the way and refitted as 4.7k. (A suspicion that one driver was the wrong part came from reading the top markings: the TLC59108IPWR is marked Y59108 per TI's datasheet; the markings were not fully read.) The earlier idea of an open joint at U6 pin 56 could not have produced the symptom, because the MCU reads its own pad.
Result: `led.bus` PASS, `led.i2c` PASS (0x40 and 0x41 answer), `led.verify` PASS. `led.eflag`: bank U8 (LED pin 1) 00000, bank U9 (LED pin 3) 11111. Whether all five set bits mean open LEDs on the U9 colour is unverified; the colours that lit still need checking by eye. The probe dropped (USB error) during the SD stage of that run, so the rest of that log is missing.

## 10. Session 2026-12-02: self-test with 12 V, SD1 card fitted

Probe: a standalone ST-Link V2 (0483:3748, FW V2J46S7) on J12, not the Discovery one. With it
`probe-rs run` and `probe-rs download` worked first time at 950 kHz, and CubeProgrammer verified on
the first attempt, so the flashing problems of section 2 did not recur.

**Full `bringup` with a card in J3 only (J11 not soldered yet): 15 passed, 2 failed, 2 skipped.**
- **SD1 passes for the first time:** init (29918 MB), block 0 read, 16 blocks written, verified and
  restored (631 us per block). Card detect PC7 read 0 with the card in and 1 without, so for SD1
  **0 means card present**.
- `sd2.init` fails (CardNotFound): the slot is not soldered. Expected.
- Crystal, board IMU (441.6 Hz), CAN pins and loopbacks, GNSS stream, transmit and reset all pass.
- **`led.bus` fails again** (it passed after the 2026-11-05 repair).
- **GNSS sees 0 satellites** (strongest 0 dB-Hz over a 45 s `gnss_test`), against 5 to 16 on
  2026-11-03. Antenna connection or sky view not yet checked. No fix, so no PPS or clock check.

**LED bus details** (temporary test, removed afterwards). SCL (PA8) rises at once. SDA (PB4),
released open-drain with the pin registers confirmed, stays low. With the internal pull-up added it
rises in about 4 us, but then neither 0x40 nor 0x41 answers. So SDA behaves as if it has no 4.7k
pull-up and no connection to the drivers (inference). It also held a driven-high level against the
internal pull-down, which a simple open does not explain. Check with a meter, board unpowered: U6
pin 56 to the SDA end of R25 should beep; that end to TP2 should read about 4.7k.

**Logger, first run of the program** (`--no-default-features`, so it cannot format a card; the card
holds a filesystem and no log region). Ran 172 s with no watchdog reset: start-up with the crystal,
carried on without LED drivers, IMU configured, GNSS module found at 460800 baud, SD1 read and
refused ("no usable log region", retried once a second), SD2 absent handled. With no usable card
the supervisor stays in `NoCards`, so **GNSS configuration, sessions and card writes were not
exercised**. The default build would claim the whole card and needs a card that may be wiped.

The board was left holding `bringup` (built with `attach-delay`).

### 10.1 First logger runs with card writing, 2026-12-02
Default build (`auto-prepare`), SD1 card only (Chithi agreed to erase it), no antennas fitted.
- Run 1: card formatted ("no log region, formatting the whole card"), region found, GNSS configured
  ($PQTMTAR switched on live), `session 1 open` about 121 s after start (no-fix timeout). Logged about
  110 s with no session error and no watchdog reset.
- Run 2 (restart through the probe, not a power cut): `log region found, last session 1`, no second
  format, `session 2 open` after the same wait; about 70 s with no error.
- **Not yet verified:** the card contents (not read back with `tel-decode`), a real power cut,
  logging with a GNSS fix, SD2.
- The board was left holding the logger. It writes to whatever card is in J3, and will format a card
  that has no log region.

### 10.2 Same day, antennas fitted (indoors, stationary)
- **Real power cut:** the logger came back with `log region found, last session 2`, no reformat,
  and opened session 3. No errors over the following four minutes.
- **GNSS:** `gnss_test` saw 1 GPS satellite (19 to 23 dB-Hz), no fix, no PPS. Expected indoors.
- **Heading config:** Quectel moving-base application note v1.1 says no configuration is needed
  beyond enabling `$PQTMTAR`; the wiring matches its figure 1; antennas must be at least 0.2 m
  apart (up to 5 m), same plane, base (J7, U10) at the rear and rover (J8, U13) at the front.
- **Module link:** patch wire still fitted (assumed still on `CORRECTION`): 10 frames/s FB53 id
  0x1D02 with payload length 16 (416 to 496 on 2026-11-03 with satellites). The base is sending,
  with no observations in the frames, so heading cannot solve here. U13 to U10 (`HEADING`) still
  never observed: move the wire there and rerun `gnss_sniff`. Queries to U10 return no extra reply
  from U13.
- **LEDs: the drivers answer at a very slow clock.** New `led_blind` (SDA push-pull, about 1 kHz):
  U8 and U9 acknowledge every byte, and empty addresses 0x23 and 0x65 acknowledge none. At 50 kHz
  neither answered. So the drivers are powered and alive and the SDA path is marginal (bad joint or
  missing R25 pull-up; inference), not fully open. Meter checks above still apply.
  Whether the LEDs visibly light has not been confirmed by eye.
- The board was left running `led_blind`, **not the logger**. Reflash with `flash-logger.cmd`
  (the card already has a log region, so it will not be reformatted).

### 10.3 LEDs confirmed by eye
With `led_blind` the LEDs light and both colours cycle (seen by Chithi). **One LED does not show
green** (which one: not yet identified). Full drive was far too bright: `LED_LEVEL` in `board.rs`
lowered from 80 to 16 (affects the logger and LED tests). `led_blind` now steps LED1 to LED5 one at
a time on U8, then on U9, so the missing one can be picked out. Wiring: LEDn is channel n-1 on both
chips; U8 pins 6,7,9,10,11 go to LED1..LED5 pin 1, U9 pins 6,7,9,10,11 to LED1..LED5 pin 3.
Which driver is red (`RED_BANK`) is still to be read off the board.

**The LED with no green is LED3** (channel 2: pin 9 of whichever driver is green, to LED3 pin 1 if
that is U8 or pin 3 if U9). Not yet metered or reworked.

### 10.4 SD1 card read back, 2026-12-02
64 MiB image of the card (`results/card1.img`, taken on the PC), decoded with `tel-decode`.
This closes the "card contents not verified" item in 10.1.
- Log region 61272064 blocks from block 0, card id 0x48e33d4f. 2756 valid blocks, 0 damaged,
  0 foreign, 0 read errors, 0 undecodable records.
- Three sessions, all "not closed" (expected: nothing closes a session before power is lost):

  | Session | Blocks | Samples | Time since start | Ended by |
  |---|---|---|---|---|
  | 1 | 438 | 1161 | 121.3 to 237.3 s | probe restart |
  | 2 | 1644 | 4368 | 121.3 to 557.9 s | real power cut |
  | 3 | 674 | 1791 | 121.3 to 300.3 s | flashing another program |

- 10.00 samples/s in all three, largest gap 0.125 s, no overruns, no NMEA errors, one `boot` event
  each.
- Board IMU (ASM330, U3): accel mean about (-0.015, -0.013, 1.005) g in sessions 1 and 2 and
  (-0.114, -0.021, 0.999) g in session 3 (board tilted about 6.5 degrees; probably moved while the
  antennas went on). Gyro offset about (0.45, -1.21, -0.12) deg/s, 25.7 to 26.4 C, about 44.16 IMU
  readings per sample.
- No fix, heading, PPS lock or CAN frames in any session; position fields are empty.
- **Bug:** with no fix every sample is stamped 2080-01-06 and still flagged `utc_valid`.
  `src/main.rs` (`Message::Rmc`) feeds the RMC date and time to the clock without checking the
  sentence's valid flag. The module's no-fix date is probably the GPS epoch, 6 January 1980, read as
  2080 by the two-digit year (the raw sentence was not captured). Do not trust `utc` in these three
  sessions.
- **Fixed in code later the same day:** the clock now takes time only from an RMC with status `A`
  (`tel_core::time::rmc_unix_ms`, with a unit test; PC tests pass and all firmware programs build).
  With no fix, records will have `utc_valid=0` and an empty time.
- Flashed over J12 (`probe-rs download --verify`) and run for 175 s: boots, board IMU configured,
  GNSS module found, no panic. Card 1 did not initialise (retried once a second), so **no session
  was written and the date fix is not yet confirmed on hardware.** The board holds this logger.
- After the card was refitted and the board power cycled (probe attached without reset): `log region
  found, last session 3`, no reformat, `session 4 open` about 114 s later, no errors up to 150 s.
  Card 1 works again. **Still to check:** read session 4 back and confirm `utc_valid=0` with no fix.

### 10.5 USB-C, 2026-12-02
Chithi reports USB still does not work (which checks were tried, and what the PC showed, were not
recorded). Parked at their request. Section 9 has the 2026-11-05 findings. Flash and debug through
J12 in the meantime.

### 10.6 Race hardening: boot loader and golden image, 2026-12-02
Flash with `python flash.py` only (see README, "Boot loader and golden image"). **The board now
holds the boot loader, the main logger (CRC dfbc69b6) and the golden logger (CRC 70052609).**

Changes to the logger: logging starts as soon as a card is ready (no wait for a fix); LEDs moved
to the lowest priority so their marginal bus cannot stall anything; SD1 on its own executor with
retries and timeouts; empty or failed slots retried; silent GNSS or IMU restarted; larger queues;
reset cause logged; faults reset at once.

Results on the board (card in J3, probe on J12):

| Test | Result |
|---|---|
| Normal image | Main starts, session opens, "healthy for 60 s", crash count 0 |
| One bit flipped in main | Golden starts and logs (session 6) |
| One bit flipped in golden | Main starts and logs |
| Main panics at 20 s | Three tries, then golden (checked with watchdog reset, cause 273, and software reset, cause 276) |
| Main hangs at 20 s | Watchdog, three tries, then golden (cause 273) |
| Buffered CAN, internal loopback (`can_loop`) | Both controllers 1000/1000 single and 960/960 burst frames |
| PC tests, clippy | Pass |

**Not proven:** CAN from a real bus (bit rates are still 1 Mbit/s placeholders, CAN2 SIL polarity
unverified); a cold power-on start of this image; a card read-back of these sessions; heading and
RTK; SD2 (not soldered); the SD1 retry, GNSS restart, `$PQTMTAR` re-enable and IMU re-init paths
(nothing faulted to exercise them); USB; `run-checks.py logger` and `flash-logger.cmd` after
being pointed at `flash.py` (syntax checked only).

**Limits:** a crash loop that starts after 60 s of running does not fall back; a power cycle gives
a bad main image three more tries; the HAL's SD card init cannot be interrupted (only the watchdog
ends it); boot sector not write protected. Each restart opens a new session on the card.

**Before racing:**
- [ ] See both CAN buses in a decoded log. 1 Mbit/s on both is accepted as the assumption (Chithi, 2026-12-04); not checked on a real bus.
- [x] Power cycle the board once and confirm this image starts cold (10.7).
- [x] Read the card back after a run and check the data (10.7).
- [x] Do a run outdoors and confirm positions in the log (10.17).

### 10.7 Card read back, 2026-12-03
`results/card2.img`, first 256 MiB of the card, taken as administrator.
- 22 sessions, 12655 blocks, 0 damaged, 0 foreign, 0 read errors.
- Sessions 4 to 6, 10, 20 to 22 exported: about 10 samples/s, largest gap 0.3 s (at start), no
  card faults, overruns or NMEA errors, board IMU 1.005 g. No fix indoors, and no sample carries
  a date or `utc_valid`, so the 2080 date fix is confirmed.
- Sessions 7 to 18 match the crash and hang tests: three short sessions, then a golden one.
- Sessions 21 and 22 booted from power-on (reset cause 24) with the main logger.
- Session 22 has occasional 0.16 s sample intervals (no data lost; cause not looked at).

### 10.8 Cards readable without administrator, 2026-12-03 (TELEM.LOG NOT yet run on the board)
A FAT32 card with a `TELEM.LOG` file (`make-card.py`) is now logged to inside that file
(`tel_store::fat`, read only on the filesystem). Raw cards work as before. PC tests (363) and
clippy pass, both images build (app 136 KB of 144 KB; golden 94 KB of 104 KB, which now drops
library and panic text from its debug output).
Flashed with `python flash.py --new-golden` (app CRC b11191c8, golden CRC 8e25ef49). With a raw
card in SD1: the main image logged sessions 24 to 28 and reached "healthy for 60 s"; with
`--corrupt app` the new golden image took over (reset cause 276), opened session 27 and reached
"healthy for 60 s". Normal image restored afterwards.
**Still to do:** log into a `make-card.py` card with the main image and with `--corrupt app`, check
the file on a PC, and time the extra start delay.

### 10.9 GNSS lock light, 2026-12-03 (red and green both confirmed by eye)
The logger now lights only LED2: red with no fix, green with a fix, at `LED_LEVEL` 16. It drives
the TLC59108s blind at about 1 kHz, as `led_blind` did, because the drivers do not answer normal
I2C. Seen red with no fix on the main image, so `RED_BANK` is right. Green seen with a fix the same day. The
golden image leaves the LEDs alone.

### 10.10 Satellites heard live, 2026-12-03
Read from the GNSS receive buffer in RAM over SWD (`probe-rs read`, board kept running): 10
satellites with signal (18 to 36 dB-Hz; GPS, GLONASS, BeiDou, QZSS), 0 used, no fix, no elevations
yet. So the antenna path of the logging module receives; the signals are still weak for a fix.

### 10.11 Antennas outdoors: first fix and first heading, 2026-12-03
Live reads from RAM over SWD, board running. Fix quality 1 (standalone), 14 rising to 38
satellites used, lock flag set. `$PQTMTAR` reported a heading for the first time, quality 5 (RTK
float, never 4): accuracy figure fell from about 59 deg to 1.3 deg over about 7 minutes, reported
baseline settled near 1.5 m, heading about 292 to 296 deg. **Not checked** against the real
antenna spacing or direction. Early values (baseline 0.6 to 3.5 m, pitch up to 83 deg) were wrong
while marked valid, so filter logged heading on `heading_quality` and `acc_heading`.
Race images reflashed afterwards (app CRC b11191c8, golden 8e25ef49, same as 10.8); session 31
reached "healthy for 60 s" and had a fix again.
Later check after the reflash: still float, reported baseline drifting 0.98 to 0.50 m and heading
317 to 338 deg over 2 minutes with about 39 satellites. Heading is output but NOT usable yet.
Chithi: for these readings the antennas were about 20 cm apart, in a temporary spot and not fixed
down. The reported 0.5 to 3.5 m baseline is therefore wrong. Retest heading once they are mounted.

### 10.12 Heading with antennas 60 cm apart, 2026-12-03
About 6.5 minutes of live reads, 36 to 41 satellites used, position fix held. `$PQTMTAR` stayed
quality 5 (float) throughout; reported baseline 0.33 to 3.96 m against 0.60 m actual, ending near
1.15 m; pitch -65 to +35 deg; heading wandered between 106 and 279 deg. **Heading does not work.**

### 10.13 Card read back after the race images, 2026-12-03
`results/card3.img` (first 256 MiB). 31 sessions, 21461 blocks, 0 damaged, 0 read errors. Sessions
23 to 31 (main and golden): no card faults or overruns, largest gap 0.3 s, board IMU about 1.005 g,
no CAN frames (nothing connected). Session 31 ran 1104 s with a fix (36 to 42 satellites,
stationary scatter 95 % within 2.6 m).

Found:
- **Heading did reach fixed** (corrects 10.11 and 10.12): quality 4 for 198 s of session 31 while
  the antennas sat about 20 cm apart: baseline median 0.254 m (5 to 95 %: 0.242 to 0.280), heading
  238 to 253 deg (5 to 95 %). It took about 6 minutes to fix and ended when the antennas were moved
  to 60 cm; no fix again in the remaining 9 minutes of the session.
- **Rows are not one per GNSS fix.** A row is written after 15 ms of quiet on the link and stamped
  with that time. Session 31: 10471 rows for 10979 fix intervals, 11 % of spacings over 150 ms, 231
  pairs under 50 ms apart; about 6 % of positions have no row of their own. Not fixed.
- UTC steps once shortly after start or first fix (2.1 s in session 29, 0.56 s in session 31), then
  drifts about 20 ms in 18 minutes.

### 10.14 Cold start, LED light, TELEM.LOG on the board, 2026-12-03
- A power-on boot (reset cause 24) runs the main image normally: crystal ok, GNSS configured,
  healthy for 60 s, "card 1: logging into TELEM.LOG (2048 MB)", session 2 open. The card has not
  been read back yet, and golden has not been tried on it.
- Chithi: after a cold start without the ST-Link LED2 stays dark; once lit with the ST-Link on it
  stays lit after unplugging. TP1 and TP2 read correctly. So 5 V is present without the probe and
  the firmware runs; inference: LED writes only get through with the probe attached (known marginal
  SDA joint). The drivers hold their last state, so a lit LED2 can be stale. Do not rely on it.
- Code review (Opus, read only) done before the final push; findings not yet acted on.

### 10.15 Review fixes and one row per fix, 2026-12-03
New main image (CRC 565fc44f): rows grouped by the sentence time field (`tel_core::epoch`) and
timed from the pulse when locked; UTC only when locked; a card with other files is not touched;
CAN1 in bus monitoring mode; LED2 blinks when nothing is recording. PC tests and clippy pass.
- `$PQTMTAR` does not carry the GGA time while the rover has no GNSS time (it counts from the
  rover's start), so it is matched by time when possible, else by order.
- Golden NOT rebuilt (CRC 8e25ef49): it has the previous row timing and acknowledges on CAN1.
- On the board with the `TELEM.LOG` card: main logged session 3; with `--corrupt app` golden
  logged session 4; main restored, session 5, healthy for 60 s.
**Not proven:** rows on real data with a fix (needs a 20 minute outdoor run, then check one row per
fix, no pairs under 50 ms, UTC steps of 100 ms), reading `TELEM.LOG` back on the PC, the blinking
light, a refused card.

### 10.16 TELEM.LOG read back and indoor row check, 2026-12-03
`D:\TELEM.LOG` read without administrator: sessions 1 to 5, 3621 blocks, 0 damaged. Indoors, no
fix. New main image: session 5, 2380 rows in 238 s (10.00/s), spacing 77 to 123 ms after the first
10 s, no pairs; session 3, 803 rows, one 199 ms gap and one 13 ms pair near 14 s. No card faults
or overruns; golden (session 4) logged too. Still unproven with a fix: pulse timing, UTC,
position and heading grouping.

### 10.17 Outdoor stationary run with the new image, 2026-12-03
Session 6 read from a card copy: power-on boot (cause 24), 1606 s, 16036 rows, 0 damaged blocks,
no card faults, overruns or NMEA errors. First fix at 38 s, UTC and pulse lock at 42 s, then fix to
the end with up to 38 satellites.

| Check | Result |
|---|---|
| Rows while pulse locked | 100 ms apart, no pairs; 21 single missing rows of 15620 (two bursts, near 13.6 and 19.1 min, cause unknown) |
| UTC | steps of 100 ms (200 ms at the 21 gaps), never backwards |
| Position (uncorrected, stationary) | median 3 m, worst 11 m from the median |
| Heading | float only for the first 13 min, then mostly fixed. Fixed baseline wandered 0.27 to 0.45 m and heading about +/-10 deg: do not trust without checking against the real antenna spacing |
| IMU per row | covers the time between row writes, not exactly 100 ms: about 1 row a second spans 170 ms or more, 59 rows have no IMU values (the samples are in a neighbouring row) |

### 10.18 Golden rebuilt from the race code and recovery retested, 2026-12-04
`python flash.py --new-golden` at 551c959: main CRC 565fc44f (unchanged), golden CRC 42631cd4
(95152 of 106480 bytes), so golden now has the one-row-per-fix logic and listen-only CAN1. Probe
connected, **no SD card in either slot**.

| Test | Result |
|---|---|
| Normal image | Main starts, "healthy for 60 s", crash count 0 |
| One bit flipped in main | Golden starts (cause 276), healthy 60 s |
| Main panics at 20 s | Golden after 3 strikes (cause 273), healthy |
| Main hangs at 20 s | Golden after 3 strikes (cause 273), healthy |
| One bit flipped in golden | Main starts, healthy 60 s |
| Normal images restored | VTOR 0x08002000, strikes 0, healthy 60 s |
| PC tests, clippy | 374 pass, clean |

Card fitted afterwards: golden (one bit flipped in main) found `TELEM.LOG`, opened session 8 and
was healthy at 60 s; the restored main image then found session 8 on the card and opened session 9.
Not read back on the PC. Golden never configures the GNSS module, so after a module power cycle it
logs no heading (`$PQTMTAR` stays off).
