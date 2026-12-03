"""Build, check and flash the race firmware: boot loader, main logger and golden logger.

    python flash.py                 test, build, flash the main logger and the saved golden one
    python flash.py --new-golden    also replace the saved golden image with a fresh build
    python flash.py --no-flash      build image.bin only

Nothing is flashed unless the PC tests pass and every image checks out. The golden image in
`golden/` is a frozen file: it only changes with --new-golden, which is for after a build has
proven itself on the bench.

For testing the fallback only:
    --corrupt app|golden     flip one bit in that slot after its checksum was taken
    --crash-test             build a main logger that panics 20 s after start
    --hang-test              build a main logger that hangs 20 s after start
"""
import argparse
import hashlib
import os
import shutil
import struct
import subprocess
import sys
import zlib
from pathlib import Path

FIRMWARE = Path(__file__).resolve().parent
SOFTWARE = FIRMWARE.parent
GOLDEN = FIRMWARE / "golden"
TARGET = "thumbv8m.main-none-eabihf"
CHIP = "STM32H523RC"

# Must match crates/tel-boot/src/lib.rs.
BOOT_BASE, BOOT_LEN = 0x08000000, 0x2000
APP_BASE, APP_LEN = 0x08002000, 0x24000
GOLDEN_BASE, GOLDEN_LEN = 0x08026000, 0x1A000
FOOTER_LEN, MAGIC = 16, 0x314D4C54


def attempt(args, cwd, env=None):
    print(">", " ".join(str(a) for a in args), flush=True)
    return subprocess.run([str(a) for a in args], cwd=cwd, env={**os.environ, **(env or {})}).returncode


def run(args, cwd, env=None):
    code = attempt(args, cwd, env)
    if code:
        sys.exit(f"FAILED (exit {code}): nothing was flashed")


def objcopy():
    found = shutil.which("arm-none-eabi-objcopy")
    if found:
        return found
    for p in Path("C:/ST").glob("STM32CubeIDE_*/STM32CubeIDE/plugins/*gnu-tools*/tools/bin/arm-none-eabi-objcopy.exe"):
        return p
    sys.exit("arm-none-eabi-objcopy not found")


def binary(elf):
    out = elf.with_suffix(".bin")
    run([objcopy(), "-O", "binary", elf, out], FIRMWARE)
    return out.read_bytes()


def build_boot():
    run(["cargo", "build", "--release"], SOFTWARE / "boot")
    return binary(SOFTWARE / "boot" / "target" / TARGET / "release" / "tel-bootloader")


def build_logger(slot, extra_features=()):
    target = FIRMWARE / "target" / f"slot-{slot}"
    cmd = ["cargo", "build", "--release", "--bin", "telemetry-firmware", "--target-dir", target]
    env = {"TEL_SLOT": slot}
    features = list(extra_features)
    if slot == "golden":
        # No default features: the golden logger can never format a card.
        cmd.append("--no-default-features")
        features.append("golden")
        env["CARGO_PROFILE_RELEASE_OPT_LEVEL"] = "z"
        # Only the logger's own messages: library and panic text output does not fit the slot.
        env["DEFMT_LOG"] = "off,telemetry_firmware=info"
    if features:
        cmd += ["--features", ",".join(features)]
    run(cmd, FIRMWARE, env)
    return binary(target / TARGET / "release" / "telemetry-firmware")


def check_vectors(image, base, length, name):
    sp, reset = struct.unpack_from("<II", image)
    if not (0x20000000 < sp <= 0x20044000 and reset & 1 and base <= (reset & ~1) < base + length):
        sys.exit(f"{name}: vector table is wrong for its slot (sp {sp:#x}, reset {reset:#x})")


def slot_bytes(image, base, length, name):
    if len(image) > length - FOOTER_LEN:
        sys.exit(f"{name}: {len(image)} bytes do not fit the {length - FOOTER_LEN} byte slot")
    check_vectors(image, base, length, name)
    crc = zlib.crc32(image)
    footer = struct.pack("<IIII", MAGIC, len(image), crc, len(image) ^ 0xFFFFFFFF)
    print(f"{name}: {len(image)} bytes of {length - FOOTER_LEN}, CRC {crc:08x}")
    return image + b"\xff" * (length - FOOTER_LEN - len(image)) + footer


def golden_image(replace):
    saved, digest = GOLDEN / "golden.bin", GOLDEN / "golden.sha256"
    if replace:
        image = build_logger("golden")
        GOLDEN.mkdir(exist_ok=True)
        saved.write_bytes(image)
        digest.write_text(hashlib.sha256(image).hexdigest() + "\n")
        print("saved a new golden image")
    if not saved.exists():
        sys.exit("no golden image yet: run once with --new-golden")
    image = saved.read_bytes()
    if hashlib.sha256(image).hexdigest() != digest.read_text().strip():
        sys.exit("golden.bin does not match golden.sha256: restore it from git")
    return image


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--new-golden", action="store_true")
    ap.add_argument("--no-flash", action="store_true")
    ap.add_argument("--skip-tests", action="store_true")
    ap.add_argument("--corrupt", choices=("app", "golden"))
    ap.add_argument("--crash-test", action="store_true")
    ap.add_argument("--hang-test", action="store_true")
    ap.add_argument("--speed", default="950", help="SWD clock in kHz")
    opts = ap.parse_args()

    if not opts.skip_tests:
        run(["cargo", "test", "--quiet"], SOFTWARE)

    boot = build_boot()
    check_vectors(boot, BOOT_BASE, BOOT_LEN, "boot loader")
    if len(boot) > BOOT_LEN:
        sys.exit("boot loader does not fit its sector")
    faults = [name for name, on in (("crash-test", opts.crash_test), ("hang-test", opts.hang_test)) if on]
    app = build_logger("app", faults)
    golden = golden_image(opts.new_golden)

    image = bytearray(b"\xff" * (256 * 1024))
    image[: len(boot)] = boot
    for name, data, base, length in (("app", app, APP_BASE, APP_LEN), ("golden", golden, GOLDEN_BASE, GOLDEN_LEN)):
        at = base - BOOT_BASE
        image[at : at + length] = slot_bytes(data, base, length, name)
        if opts.corrupt == name:
            image[at + len(data) // 2] ^= 0x01
            print(f"TEST: corrupted one bit of the {name} slot")

    out = FIRMWARE / "target" / "image.bin"
    out.write_bytes(image)
    print("wrote", out)
    if opts.no_flash:
        return
    # The bench wiring has needed retries before, at slower SWD clocks.
    for speed in (opts.speed, "480", "100"):
        probe = ["--chip", CHIP, "--speed", speed]
        write = ["probe-rs", "download", *probe, "--binary-format", "bin", "--base-address", "0x08000000", "--verify", out]
        if attempt(write, FIRMWARE) == 0 and attempt(["probe-rs", "reset", *probe], FIRMWARE) == 0:
            break
        print("not verified, retrying")
    else:
        sys.exit("FAILED: the board is NOT flashed correctly. Check the probe wiring and power, then run again.")
    print("flashed and verified")
    if opts.corrupt or opts.crash_test or opts.hang_test:
        print("THIS IS A TEST IMAGE. Run `python flash.py` again before using the board.")


if __name__ == "__main__":
    main()
