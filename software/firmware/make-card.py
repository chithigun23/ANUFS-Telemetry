"""Set up a microSD card that the logger writes to and a PC can still read. No administrator needed.

    1. In Windows Explorer, right-click the card, Format, File system FAT32, Start.
       THIS ERASES THE CARD: copy anything you want off it first.
    2. python make-card.py D:
    3. Put the card in the board.

This makes one file, TELEM.LOG, filled with zeros. The logger writes its log inside that file and
never changes the filesystem. To read the data later:

    cargo run --release -p tel-decode -- info D:\\TELEM.LOG          (from the `software` folder)
    cargo run --release -p tel-decode -- samples D:\\TELEM.LOG --session 1 -o run1.csv

When the file is full, logging stops. After copying the data off, run again with --replace.
"""
import argparse
import ctypes
import os
import shutil
import sys
from ctypes import wintypes

NAME = "TELEM.LOG"  # must match LOG_FILE_NAME in crates/tel-store/src/fat.rs
CHUNK = 4 * 1024 * 1024
LARGEST = 4 * 1024**3 - 64 * 1024  # FAT32 files stop just short of 4 GiB
DRIVE_REMOVABLE = 2


def drive_root(drive):
    letter = drive.rstrip("\\/")
    if len(letter) == 1:
        letter += ":"
    if len(letter) != 2 or letter[1] != ":" or not letter[0].isalpha():
        sys.exit(f"{drive!r} is not a drive letter: use for example D:")
    return letter.upper() + "\\"


def filesystem(root):
    name = ctypes.create_unicode_buffer(32)
    ok = ctypes.windll.kernel32.GetVolumeInformationW(root, None, 0, None, None, None, name, len(name))
    return name.value if ok else ""


def one_piece(path):
    """True if the file occupies a single run of clusters (what the logger requires)."""
    import msvcrt

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.DeviceIoControl.argtypes = [
        wintypes.HANDLE, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD,
        ctypes.c_void_p, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD), ctypes.c_void_p,
    ]
    start = ctypes.c_longlong(0)
    out = ctypes.create_string_buffer(64 * 1024)
    got = wintypes.DWORD()
    with open(path, "rb") as f:
        ok = kernel32.DeviceIoControl(
            msvcrt.get_osfhandle(f.fileno()),
            0x00090073,  # FSCTL_GET_RETRIEVAL_POINTERS
            ctypes.byref(start), ctypes.sizeof(start), out, len(out), ctypes.byref(got), None,
        )
    if not ok:
        error = ctypes.get_last_error()
        if error == 234:  # more extents than fit: certainly in pieces
            return False
        raise ctypes.WinError(error)
    # Neighbouring extents whose clusters follow on count as one piece.
    count = int.from_bytes(out.raw[0:4], "little")
    vcn = int.from_bytes(out.raw[8:16], "little")
    previous_end = None
    for i in range(count):
        at = 16 + i * 16
        next_vcn = int.from_bytes(out.raw[at : at + 8], "little")
        lcn = int.from_bytes(out.raw[at + 8 : at + 16], "little")
        if previous_end is not None and lcn != previous_end:
            return False
        previous_end = lcn + (next_vcn - vcn)
        vcn = next_vcn
    return True


def fill(path, size):
    zeros = bytes(CHUNK)
    with open(path, "xb", buffering=0) as f:
        done = 0
        while done < size:
            done += f.write(zeros[: min(CHUNK, size - done)])
            print(f"\r{done * 100 // size:3d} %  {done // 2**20} of {size // 2**20} MB", end="", flush=True)
        os.fsync(f.fileno())
    print()


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("drive", help="the card's drive letter, for example D:")
    ap.add_argument("--gb", type=float, default=2.0, help="size of the log file in GiB (default 2, most 3.9)")
    ap.add_argument("--replace", action="store_true", help="delete an existing TELEM.LOG and ITS LOGGED DATA")
    opts = ap.parse_args()

    root = drive_root(opts.drive)
    if ctypes.windll.kernel32.GetDriveTypeW(root) != DRIVE_REMOVABLE:
        sys.exit(f"{root} is not a removable drive")
    fs = filesystem(root)
    if fs != "FAT32":
        sys.exit(f"{root} is {fs or 'not formatted'}: format it as FAT32 first (this erases it)")

    path = os.path.join(root, NAME)
    if os.path.exists(path):
        if not opts.replace:
            sys.exit(f"{path} already exists. Copy its data off, then run again with --replace")
        os.remove(path)

    size = min(int(opts.gb * 1024**3), LARGEST) // 512 * 512
    free = shutil.disk_usage(root).free
    if size > free:
        sys.exit(f"only {free // 2**20} MB free on {root}")
    if size < 1024 * 1024:
        sys.exit("--gb is too small")

    print(f"writing {path}; this takes a few minutes, do not remove the card")
    fill(path, size)
    if not one_piece(path):
        os.remove(path)
        sys.exit("the file came out in pieces and was removed: format the card (FAT32) and run again")
    print("done. Eject the card, then put it in the board.")


if __name__ == "__main__":
    main()
