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
