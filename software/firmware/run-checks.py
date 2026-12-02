#!/usr/bin/env python3
"""Run the checks of the board test procedure that a PC can judge.

Run from software/firmware. Standard library only.

    python run-checks.py dfu                        Is the board seen in USB DFU mode?
    python run-checks.py bringup                    Flash the self test, read its report
    python run-checks.py logger --erase-cards       Flash the logger, watch it start
    python run-checks.py logger --no-flash          Watch an already running logger
    python run-checks.py sd --slot 1 --drive 3      Read the SD1 card (administrator shell)
    python run-checks.py sd --slot 2 --image c2.img --blocks 62333952

Flashing goes through the ST-Link (default) or USB DFU (`--via dfu`). The board's
log is only readable through the ST-Link.

Results collect in results/latest.json, which the test page loads. With the NAS
share mapped, a copy is also written to X:\\telemetryTest\\results.
"""

import argparse
import csv
import datetime
import glob
import json
import os
import queue
import re
import shutil
import statistics
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
SOFTWARE = HERE.parent
CHIP = "STM32H523RC"
IMAGE_BYTES = 64 * 1024 * 1024
DEFAULT_PUBLISH = r"X:\telemetryTest\results"
PROGRAMMER_DEFAULT = (
    r"C:\Program Files\STMicroelectronics\STM32Cube\STM32CubeProgrammer\bin\STM32_Programmer_CLI.exe"
)
ANSI = re.compile(r"\x1b\[[0-9;]*m")


class CheckError(Exception):
    """Something stopped the check from running at all."""


def result(status, value="", note="", values=None):
    """One step. status is "pass", "fail" or "" (the script cannot decide)."""
    r = {"status": status, "value": value, "note": note}
    if values:
        r["values"] = values
    return r


# ------------------------------------------------------------------ tools


def programmer():
    path = os.environ.get("STM32_PROGRAMMER_CLI") or PROGRAMMER_DEFAULT
    if not Path(path).is_file():
        raise CheckError(f"STM32_Programmer_CLI not found at {path}; set STM32_PROGRAMMER_CLI")
    return path


def objcopy():
    path = os.environ.get("OBJCOPY") or shutil.which("arm-none-eabi-objcopy")
    if not path:
        found = glob.glob(r"C:\ST\**\arm-none-eabi-objcopy.exe", recursive=True)
        if found:
            path = max(found, key=os.path.getmtime)
    if not path:
        raise CheckError("arm-none-eabi-objcopy not found; set OBJCOPY")
    return path


def run(cmd, cwd=None):
    """Run a command and return (exit code, combined output without colour codes)."""
    p = subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    return p.returncode, ANSI.sub("", p.stdout.decode("utf-8", "replace"))


# ------------------------------------------------------------------ flashing


def elf_path(binary):
    target = Path(os.environ.get("CARGO_TARGET_DIR") or "target")
    if not target.is_absolute():
        target = HERE / target
    return target / "thumbv8m.main-none-eabihf" / "release" / binary


def build(binary, features):
    cmd = ["cargo", "build", "--release", "--bin", binary]
    if features:
        cmd += ["--features", features]
    print(f"Building {binary} ...")
    if subprocess.run(cmd, cwd=HERE).returncode != 0:
        raise CheckError("cargo build failed")
    elf = elf_path(binary)
    if not elf.is_file():
        raise CheckError(f"built image not found at {elf}")
    return elf


def dfu_present():
    code, out = run([programmer(), "-l", "usb"])
    if "DFU Interface" not in out:
        raise CheckError(f"could not list USB devices (exit {code})")
    return "No STM32 device in DFU mode" not in out, out


def flash(elf, via, tries):
    """Write and verify an image. Returns (ok, description)."""
    hex_file = HERE / f"{elf.name}.hex"
    code, out = run([objcopy(), "-O", "ihex", str(elf), str(hex_file)])
    if code != 0:
        raise CheckError(f"objcopy failed: {out.strip()}")
    for attempt in range(1, tries + 1):
        if via == "dfu":
            label = "USB DFU"
            cmd = [programmer(), "-c", "port=USB1", "-e", "all", "-w", str(hex_file), "-v", "-g", "0x08000000"]
        else:
            speed = (480, 100)[(attempt - 1) % 2]
            label = f"ST-Link at {speed} kHz"
            cmd = [
                programmer(), "-c", "port=SWD", f"freq={speed}", "mode=UR", "reset=HWrst",
                "-e", "all", "-w", str(hex_file), "-v", "-rst",
            ]
        print(f"Flash attempt {attempt} of {tries}: {label} ...")
        _, out = run(cmd)
        if "Download verified successfully" in out:
            return True, f"verified, {label}, attempt {attempt}"
        print("  not verified")
    return False, f"not verified after {tries} attempts"


def logger_elf():
    """The main logger as flash.py links it (needed to decode its log)."""
    return HERE / "target" / "slot-app" / "thumbv8m.main-none-eabihf" / "release" / "telemetry-firmware"


def flash_logger(via):
    """The logger goes on with the boot loader and golden image, never on its own."""
    cmd = [sys.executable, str(HERE / "flash.py")]
    if via == "dfu":
        cmd.append("--no-flash")
    if subprocess.run(cmd, cwd=HERE).returncode != 0:
        return False, "flash.py failed"
    if via != "dfu":
        return True, "verified by flash.py"
    image = str(HERE / "target" / "image.bin")
    _, out = run([programmer(), "-c", "port=USB1", "-w", image, "0x08000000", "-v", "-g", "0x08000000"])
    return "Download verified successfully" in out, "USB DFU, image.bin"


# ------------------------------------------------------------------ reading the log


def capture(elf, speed, timeout, done, linger):
    """Attach to the running board and collect log lines.

    Stops `linger` seconds after `done(lines)` first returns True, or at `timeout`.
    """
    cmd = ["probe-rs", "attach", "--chip", CHIP, "--speed", str(speed), str(elf)]
    try:
        p = subprocess.Popen(cmd, cwd=HERE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    except FileNotFoundError:
        raise CheckError("probe-rs not found on PATH")
    q = queue.Queue()

    def reader():
        for raw in iter(p.stdout.readline, b""):
            q.put(ANSI.sub("", raw.decode("utf-8", "replace")).rstrip())
        q.put(None)

    threading.Thread(target=reader, daemon=True).start()
    lines, end = [], time.monotonic() + timeout
    finished = False
    try:
        while time.monotonic() < end:
            try:
                line = q.get(timeout=0.25)
            except queue.Empty:
                continue
            if line is None:
                print(f"probe-rs stopped (exit {p.wait()})")
                break
            print("  " + line)
            lines.append(line)
            if not finished and done(lines):
                finished, end = True, min(end, time.monotonic() + linger)
    except KeyboardInterrupt:
        print("Stopped by you; judging what was captured.")
    finally:
        if p.poll() is None:
            p.kill()
    return lines


# ------------------------------------------------------------------ self test report

CHECK = re.compile(r"\[(PASS|FAIL|SKIP|INFO)\] ([a-z0-9_.]+)(?: - (.*))?")
SUMMARY = re.compile(r"SUMMARY: (\d+) passed, (\d+) failed, (\d+) skipped")


def parse_bringup(lines):
    checks, summary = {}, None
    for line in lines:
        m = CHECK.search(line)
        if m:
            tag, name, detail = m.group(1), m.group(2), (m.group(3) or "").strip()
            # A name can be reported twice; a failure must not be hidden by a later line.
            if name not in checks or checks[name][0] != "FAIL":
                checks[name] = (tag, detail)
        m = SUMMARY.search(line)
        if m:
            summary = tuple(int(x) for x in m.groups())
    return checks, summary


def group_step(checks, required, may_skip=()):
    failed = [n for n in required + list(may_skip) if checks.get(n, ("",))[0] == "FAIL"]
    if failed:
        return result("fail", ", ".join(failed), "; ".join(f"{n}: {checks[n][1]}" for n in failed))
    open_ = [f"{n} {checks.get(n, ('not seen',))[0]}" for n in required if checks.get(n, ("",))[0] != "PASS"]
    if open_:
        return result("", "", "Not decided: " + ", ".join(open_))
    skipped = [n for n in may_skip if checks.get(n, ("",))[0] != "PASS"]
    note = f"Not run: {', '.join(skipped)}" if skipped else ""
    return result("pass", f"{len(required)} checks passed", note)


def judge_bringup(lines):
    checks, summary = parse_bringup(lines)
    steps = {
        "3.3": group_step(checks, ["sd1.init", "sd1.read", "sd1.write"]),
        "3.4": group_step(checks, ["sd2.init", "sd2.read", "sd2.write"]),
        "3.5": group_step(checks, ["imu.whoami", "imu.init", "imu.static"]),
        "3.6": group_step(checks, ["gnss.u10.stream", "gnss.u10.tx", "gnss.u10.reset"]),
        "3.7": group_step(checks, ["gnss.u10.pps", "gnss.u13.pps", "sys.clock"]),
        "3.8": group_step(checks, ["can1.pins", "can2.pins", "can1.loopback", "can2.loopback"], ["can.cross"]),
    }
    if summary:
        passed, failed, skipped = summary
        bad = [n for n, (tag, _) in checks.items() if tag == "FAIL"]
        steps["3.9"] = result(
            "pass" if failed == 0 else "fail",
            f"{passed} pass, {failed} fail, {skipped} skip",
            "Failed: " + ", ".join(bad) if bad else "",
        )
    else:
        steps["3.9"] = result("", "", "The summary line was not captured")
    return steps


# ------------------------------------------------------------------ logger start-up


def judge_logger(lines, restarted=False):
    """`restarted` is for a log read without flashing, where step 4.7 can be judged."""
    text = "\n".join(lines)
    wanted = {
        "GNSS configured": r"GNSS: configured for 100 ms fixes",
        "IMU configured": r"IMU: configured",
        "card 1 session": r"card 1: session \d+ open",
        "card 2 session": r"card 2: session \d+ open",
    }
    bad = re.findall(
        r"card [12]: (?:did not initialise|no usable log region|could not write the log header|session ended)[^\n]*"
        r"|GNSS: configuration failed[^\n]*|LED drivers did not answer",
        text,
    )
    if re.search(wanted["GNSS configured"], text):  # a later try worked
        bad = [b for b in bad if not b.startswith("GNSS")]
    seen = [k for k, rx in wanted.items() if re.search(rx, text)]
    missing = [k for k in wanted if k not in seen]
    steps = {}
    if not missing and not bad:
        steps["4.3"] = result("pass", "all start-up lines seen")
    elif bad:
        steps["4.3"] = result("fail", bad[0], "; ".join(bad))
    else:
        steps["4.3"] = result("", "", "Not seen (early lines can be missed): " + ", ".join(missing))
    resumed = re.findall(r"card ([12]): log region found, last session (\d+)", text)
    if restarted and "formatting the whole card" not in text and{c for c, n in resumed if int(n) >= 1} == {"1", "2"}:
        steps["4.7"] = result(
            "pass", ", ".join(f"card {c} resumed after session {n}" for c, n in resumed), "Check the LEDs too"
        )
    return steps


# ------------------------------------------------------------------ SD cards


def disk_info(number):
    """Size in 512 byte blocks and a description of a physical disk. Windows only."""
    cmd = [
        "powershell", "-NoProfile", "-Command",
        f"Get-Disk -Number {int(number)} | Select-Object Size,BusType,FriendlyName,IsBoot,IsSystem | ConvertTo-Json",
    ]
    code, out = run(cmd)
    try:
        d = json.loads(out)
    except ValueError:
        raise CheckError(f"Get-Disk failed for disk {number} (exit {code}): {out.strip()[:300]}")
    if d.get("IsBoot") or d.get("IsSystem"):
        raise CheckError(f"disk {number} ({d.get('FriendlyName')}) is a system disk, not a card")
    return int(d["Size"]) // 512, f"{d.get('FriendlyName')} ({d.get('BusType')})"


def read_card(number, dest):
    """Copy the start of a physical disk to a file. Opens the disk read only."""
    try:
        with open(rf"\\.\PhysicalDrive{int(number)}", "rb", buffering=0) as src, open(dest, "wb") as out:
            for _ in range(IMAGE_BYTES // (1 << 20)):
                chunk = src.read(1 << 20)
                if not chunk:
                    break
                out.write(chunk)
    except PermissionError:
        raise CheckError("access denied: run this from an administrator PowerShell")
    return dest


def decode(args):
    return run(["cargo", "run", "-q", "--release", "-p", "tel-decode", "--"] + args, cwd=SOFTWARE)


INFO_DAMAGE = re.compile(r"damaged blocks (\d+)\s+foreign (\d+)\s+read errors (\d+)")
INFO_SESSION = re.compile(r"session\s+(\d+)\s+blocks\s+\d+ .*?(closed cleanly|NOT closed)")


def card_info(image, blocks):
    code, out = decode(["info", str(image), "--blocks", str(blocks)])
    m = re.search(r"header says the region has (\d+) blocks", out)
    if m:
        blocks = int(m.group(1))
        code, out = decode(["info", str(image), "--blocks", str(blocks)])
    if code != 0:
        raise CheckError(f"tel-decode could not read the card: {out.strip()[-400:]}")
    d = INFO_DAMAGE.search(out)
    if not d:
        raise CheckError(f"unexpected tel-decode output:\n{out}")
    sessions = {}
    for number, state in INFO_SESSION.findall(out):
        sessions[int(number)] = state  # a later run of the same session wins
    return blocks, sessions, tuple(int(x) for x in d.groups()), out


def samples(image, blocks, session, dest):
    code, out = decode(
        ["samples", str(image), "--blocks", str(blocks), "--session", str(session), "-o", str(dest.resolve())]
    )
    if code != 0:
        raise CheckError(f"tel-decode export failed: {out.strip()[-400:]}")
    with open(dest, newline="", encoding="utf-8") as f:
        return list(csv.DictReader(f))


def column(rows, name):
    return [float(r[name]) for r in rows if r.get(name)]


def timing(rows):
    t = column(rows, "t_s")
    if len(t) < 2:
        return 0.0, 0.0, 0.0
    span = t[-1] - t[0]
    gap = max(b - a for a, b in zip(t, t[1:]))
    return span, (len(t) - 1) / span if span > 0 else 0.0, gap


def summarise_card(slot, sessions, damage, run1, run2, numbers):
    """The facts about one card, kept so the two cards can be judged together."""
    span1, rate1, gap1 = timing(run1)
    span2, _, _ = timing(run2)
    ax, ay, az = (column(run1, f"accel_mean_{a}_g") for a in "xyz")
    card = {
        "slot": slot,
        "sessions": numbers,
        "states": [sessions[n] for n in numbers],
        "damage": damage,
        "rows": len(run1),
        "span1": span1,
        "rate1": rate1,
        "gap1": gap1,
        "span2": span2,
        "can": bool(1.0 in column(run1, "can1_alive") and 1.0 in column(run1, "can2_alive")),
        "flat": None,
        "tilt": [],
        "fix": None,
    }
    if az:
        early = slice(0, max(1, int(rate1 * 120)))  # flat for the first minutes of run 1
        card["flat"] = [statistics.median(v[early]) for v in (ax, ay, az)]
        card["tilt"] = [name for name, v in (("x", ax), ("y", ay)) if any(abs(s) > 0.8 for s in v)]
    lat, lon = column(run1, "lat_deg"), column(run1, "lon_deg")
    if lat and lon:
        card["fix"] = [round(statistics.median(lat), 5), round(statistics.median(lon), 5), len(lat)]
    return card


def compare_cards(a, b):
    """Rows of the two cards at the same time stamp must carry the same data."""
    skip = {"session", "flags", "card_fault", "overrun", "overruns"}
    other = {r["t_s"]: r for r in b}
    common = [(r, other[r["t_s"]]) for r in a if r["t_s"] in other]
    shorter = min(len(a), len(b))
    if not shorter:
        return result("fail", "no samples to compare")
    different = sum(1 for x, y in common if any(x[k] != y.get(k) for k in x if k not in skip))
    value = f"{len(common)} of {shorter} time stamps shared, {different} differ"
    return result("pass" if different == 0 and len(common) >= 0.95 * shorter else "fail", value)


def judge_sd(cards, rows):
    """cards: {slot: summary}. rows: {slot: run 1 samples}."""

    def per_card(fn):
        values, states = {}, []
        for slot, c in sorted(cards.items()):
            state, text = fn(c)
            values[f"sd{slot}"] = text
            states.append(state)
        if "fail" in states:
            status = "fail"
        elif len(cards) == 2 and all(s == "pass" for s in states):
            status = "pass"
        else:
            status = ""
        note = "" if len(cards) == 2 else "Only one card read so far"
        return result(status, "", note, values)

    def damage(c):
        d, f, e = c["damage"]
        return ("pass" if d == f == e == 0 else "fail"), f"{d} damaged, {f} foreign, {e} errors"

    def rate(c):
        good = c["rate1"] >= 5 and c["gap1"] <= 1.0
        return ("pass" if good else "fail"), f"{c['rows']} rows, {c['rate1']:.1f}/s, max gap {c['gap1']:.2f} s"

    def flat(c):
        if not c["flat"]:
            return "fail", "no valid IMU data"
        x, y, z = c["flat"]
        good = 0.9 <= abs(z) <= 1.1 and abs(x) <= 0.15 and abs(y) <= 0.15
        return ("pass" if good else "fail"), f"x {x:+.3f}, y {y:+.3f}, z {z:+.3f} g"

    def tilt(c):
        seen = c["tilt"]
        return ("pass" if len(seen) == 2 else ""), "1 g seen on: " + (", ".join(seen) or "neither x nor y")

    def fix(c):
        if not c["fix"]:
            return "", "no fix"
        lat, lon, n = c["fix"]
        return "pass", f"{lat}, {lon} ({n} rows)"

    def can(c):
        return ("pass", "both buses alive") if c["can"] else ("", "no live bus seen")

    steps = {
        "5.1": per_card(lambda c: ("pass", "sessions " + " and ".join(map(str, c["sessions"])))),
        "5.2": per_card(damage),
        # Power was pulled, so an open end is expected. A clean close is left for you to explain.
        "5.3": per_card(lambda c: ("pass" if c["states"][0] == "NOT closed" else "", ", ".join(c["states"]))),
        "5.4": per_card(rate),
        "5.5": per_card(flat),
        "5.6": per_card(tilt),
        "5.7": per_card(fix),
        "5.8": per_card(can),
    }
    if steps["5.7"]["status"] == "pass":
        steps["5.7"]["note"] = "Confirm the position matches where the board was"
    if len(cards) == 2:
        steps["5.9"] = compare_cards(rows[1], rows[2])
        one, two = cards[1]["span2"], cards[2]["span2"]
        steps["5.10"] = result("pass" if one > two + 1 else "fail", f"run 2: SD1 {one:.0f} s, SD2 {two:.0f} s")
    return steps


def sd_stage(opts, out_dir):
    slot = opts.slot
    if opts.drive is not None:
        blocks, name = disk_info(opts.drive)
        print(f"Reading disk {opts.drive}: {name}, {blocks} blocks (read only)")
        image = read_card(opts.drive, out_dir / f"card{slot}.img")
    else:
        image = Path(opts.image).resolve()
        if not image.is_file():
            raise CheckError(f"no such image: {image}")
        blocks = opts.blocks or image.stat().st_size // 512
    blocks, sessions, damage, report = card_info(image, blocks)
    print(report)
    if len(sessions) < 2:
        raise CheckError(f"the card holds {len(sessions)} session(s); Phase 4 should leave two")
    numbers = opts.sessions or sorted(sessions)[-2:]
    if any(n not in sessions for n in numbers):
        raise CheckError(f"sessions {numbers} are not all on the card: {sorted(sessions)}")
    run1 = samples(image, blocks, numbers[0], out_dir / f"card{slot}_run1.csv")
    run2 = samples(image, blocks, numbers[1], out_dir / f"card{slot}_run2.csv")
    card = summarise_card(slot, sessions, damage, run1, run2, list(numbers))
    (out_dir / f"card{slot}.json").write_text(json.dumps(card, indent=1), encoding="utf-8")

    cards, rows = {}, {}
    for s in (1, 2):
        summary = out_dir / f"card{s}.json"
        table = out_dir / f"card{s}_run1.csv"
        if summary.is_file() and table.is_file():
            cards[s] = json.loads(summary.read_text(encoding="utf-8"))
            with open(table, newline="", encoding="utf-8") as f:
                rows[s] = list(csv.DictReader(f))
    return judge_sd(cards, rows)


# ------------------------------------------------------------------ results


def git_commit():
    try:
        code, out = run(["git", "rev-parse", "--short", "HEAD"], cwd=HERE)
    except FileNotFoundError:
        return ""
    return out.strip() if code == 0 else ""


def save(steps, opts, out_dir):
    path = out_dir / "latest.json"
    data = {"schema": 1, "steps": {}}
    if path.is_file() and not opts.fresh:
        data = json.loads(path.read_text(encoding="utf-8"))
    now = datetime.datetime.now().astimezone().isoformat(timespec="seconds")
    for key, step in steps.items():
        step["time"] = now
        data["steps"][key] = step
    data["generated"] = now
    data["firmware"] = git_commit()
    path.write_text(json.dumps(data, indent=1), encoding="utf-8")
    print(f"\nResults ({path}):")
    for key in sorted(steps, key=lambda k: [int(x) for x in k.split(".")]):
        s = steps[key]
        text = s["value"] or " | ".join(f"{k.upper()}: {v}" for k, v in s.get("values", {}).items())
        print(f"  {key:5} {(s['status'] or 'open').upper():5} {text}  {s['note']}")
    publish = Path(opts.publish) if opts.publish else Path(DEFAULT_PUBLISH)
    if publish.is_dir():
        shutil.copyfile(path, publish / "latest.json")
        print(f"Copied to {publish}")
    elif opts.publish:
        raise CheckError(f"publish folder {publish} does not exist")
    else:
        print(f"{publish} is not available; load latest.json into the test page with 'Import file'.")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default=str(HERE / "results"), help="results folder (default: results)")
    ap.add_argument("--publish", help="folder that gets a copy of latest.json")
    ap.add_argument("--fresh", action="store_true", help="forget results from earlier runs")
    sub = ap.add_subparsers(dest="stage", required=True)
    sub.add_parser("dfu", help="check USB DFU")
    for name, timeout in (("bringup", 240), ("logger", 180)):
        p = sub.add_parser(name)
        p.add_argument("--via", choices=("stlink", "dfu"), default="stlink", help="how to flash")
        p.add_argument("--no-flash", action="store_true", help="only read the log of the running program")
        p.add_argument("--tries", type=int, default=8)
        p.add_argument("--speed", type=int, default=125, help="probe speed in kHz for reading the log")
        p.add_argument("--timeout", type=int, default=timeout, help="seconds to read the log")
        if name == "logger":
            p.add_argument("--erase-cards", action="store_true", help="confirm that both cards may be taken over")
    p = sub.add_parser("sd", help="read one logger card")
    p.add_argument("--slot", type=int, choices=(1, 2), required=True)
    src = p.add_mutually_exclusive_group(required=True)
    src.add_argument("--drive", type=int, help="Windows disk number from Get-Disk")
    src.add_argument("--image", help="image file made earlier")
    p.add_argument("--blocks", type=int, help="card size in blocks, for --image")
    p.add_argument("--sessions", type=int, nargs=2, help="run 1 and run 2 (default: the last two)")
    opts = ap.parse_args(argv)

    out_dir = Path(opts.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    if opts.stage == "dfu":
        present, text = dfu_present()
        print(text)
        steps = {
            "3.10": result("pass", "DFU device found")
            if present
            else result("fail", "no DFU device", "Hold SW4 (BOOT0), tap SW3 (reset), then run again")
        }
    elif opts.stage == "sd":
        steps = sd_stage(opts, out_dir)
    else:
        logger = opts.stage == "logger"
        binary = "telemetry-firmware" if logger else "bringup"
        if logger and not opts.no_flash and not opts.erase_cards:
            raise CheckError("flashing the logger takes over both cards; add --erase-cards once they are backed up")
        elf = logger_elf() if logger else build(binary, "attach-delay")
        steps = {}
        flashed = True
        if not opts.no_flash:
            flashed, how = flash_logger(opts.via) if logger else flash(elf, opts.via, opts.tries)
            key = "4.1" if logger else "3.1"
            steps[key] = result("pass" if flashed else "fail", how)
        if flashed and opts.via == "dfu" and not opts.no_flash:
            print("Flashed over USB. Release BOOT0 and reset the board if it did not start.")
            print("The log needs the ST-Link, so read the LEDs for the results.")
        elif flashed:
            if logger:
                done = lambda ls: all(any(re.search(rf"card {n}: session \d+ open", x) for x in ls) for n in (1, 2))
                lines = capture(elf, opts.speed, opts.timeout, done, 10)
            else:
                done = lambda ls: any(SUMMARY.search(x) for x in ls)
                lines = capture(elf, opts.speed, opts.timeout, done, 3)
            stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
            (out_dir / f"{binary}-{stamp}.log").write_text("\n".join(lines), encoding="utf-8")
            steps.update(judge_logger(lines, opts.no_flash) if logger else judge_bringup(lines))
    save(steps, opts, out_dir)
    return 1 if any(s["status"] == "fail" for s in steps.values()) else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except CheckError as e:
        print(f"error: {e}", file=sys.stderr)
        sys.exit(2)
