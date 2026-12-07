#!/usr/bin/env python3
"""How much Time Machine space one file costs.

Mounts every APFS Time Machine backup snapshot read-only (mount_apfs -s, no sudo),
reads the file in each, and counts stored copies. Time Machine writes every changed
version as a new file on the backup volume and leaves unchanged files in place, so a
stored copy is an inode on the backup volume; the script checks that every snapshot
sharing an inode agrees on its mtime and size. The allocated total sums the largest
allocation seen per inode; clone sharing between inodes is not deduplicated, so it is
an upper bound.

The source volume is followed by identity: each <date>.backup/<folder> carries
com.apple.backupd.SnapshotVolumeUUID, and com.apple.TimeMachine.inheritance.plist maps
each older volume UUID to the one that replaced it (a rename or a new Mac).

Every read is structured (plistlib, os.lstat, getxattr) and failures are errno values,
never message text. Design: docs/plans/2026-11-29-feat_tm-file-versions-redesign.md

exit: 0 ok, 1 setup failure, 2 file in no snapshot, 3 some snapshots unreadable or inconsistent
"""
import argparse
import contextlib
import ctypes
import ctypes.util
import errno
import os
import plistlib
import signal
import stat
import subprocess
import sys
import tempfile
import time
from xml.parsers.expat import ExpatError

UUID_XATTR = "com.apple.backupd.SnapshotVolumeUUID"
INHERITANCE = "com.apple.TimeMachine.inheritance.plist"
PREFIX, SUFFIX = "com.apple.TimeMachine.", ".backup"
ENOATTR = 93
UNMOUNT_TRIES = 10
TIMEOUT_S = 120
PLIST_ERRORS = (plistlib.InvalidFileException, ExpatError, ValueError, OSError, KeyError, TypeError)

_libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
_libc.getxattr.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p,
                           ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int]
_libc.getxattr.restype = ctypes.c_ssize_t


class Setup(Exception):
    """A failure before any snapshot can be measured: exit 1."""


class Unreadable(Exception):
    """A snapshot that cannot be measured: recorded, and the run exits 3."""


class StuckMount(Exception):
    """A snapshot that will not unmount: the run stops with exit 3."""


SIGNALS = {signal.SIGTERM, signal.SIGHUP}


def text(raw):
    return raw.decode("utf-8", errors="replace").strip()


def getxattr(path, name):
    p, n = os.fsencode(path), name.encode()
    size = _libc.getxattr(p, n, None, 0, 0, 0)
    if size >= 0:
        buf = ctypes.create_string_buffer(size)
        size = _libc.getxattr(p, n, buf, size, 0, 0)
    if size < 0:
        e = ctypes.get_errno()
        raise OSError(e, os.strerror(e), path)
    return buf.raw[:size].rstrip(b"\0").decode()  # UnicodeDecodeError is handled by callers


def run(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, timeout=TIMEOUT_S)
    except subprocess.TimeoutExpired:
        raise Unreadable("{} timed out after {} s".format(cmd[0], TIMEOUT_S))
    except OSError as exc:
        raise Unreadable("cannot run {}: {}".format(cmd[0], exc.strerror))


def diskutil_plist(args):
    try:
        res = run(["diskutil"] + args)
    except Unreadable as exc:
        raise Setup(str(exc))
    if res.returncode != 0:
        why = text(res.stderr) or text(res.stdout) or "exit {}".format(res.returncode)
        raise Setup("diskutil {} failed: {}".format(" ".join(args), why))
    try:
        return plistlib.loads(res.stdout)
    except PLIST_ERRORS as exc:
        raise Setup("cannot parse diskutil {}: {}".format(" ".join(args), exc))


def default_device():
    tree = diskutil_plist(["apfs", "list", "-plist"])
    devs = [v["DeviceIdentifier"] for c in tree.get("Containers", []) for v in c.get("Volumes", [])
            if "Backup" in v.get("Roles", [])]
    if len(devs) != 1:
        raise Setup("found {} APFS Backup volumes ({}); pass --disk".format(len(devs), ", ".join(devs) or "none"))
    return devs[0]


def list_snapshots(dev):
    try:
        snaps = diskutil_plist(["apfs", "listSnapshots", "-plist", dev])["Snapshots"]
        tm = [s for s in snaps
              if s["SnapshotName"].startswith(PREFIX) and s["SnapshotName"].endswith(SUFFIX)]
        names = [s["SnapshotName"] for s in sorted(tm, key=lambda s: s["SnapshotXID"])]
    except (KeyError, TypeError) as exc:
        raise Setup("unexpected diskutil snapshot list: {}".format(exc))
    if not names:
        raise Setup("no Time Machine snapshots on {}".format(dev))
    return names


def mount_state(point):
    """True if something is mounted on point, False if not, None if that cannot be determined."""
    try:
        return os.lstat(point).st_dev != os.lstat(os.path.dirname(point)).st_dev
    except OSError:
        return None


class Mounter:
    """One mount point; whether it is mounted is always asked of the OS, never tracked."""

    def __init__(self, dev):
        self.dev = dev
        self.point = tempfile.mkdtemp(prefix="tm-file-versions-")

    @contextlib.contextmanager
    def snapshot(self, name):
        try:
            res = run(["mount_apfs", "-o", "rdonly,nobrowse", "-s", name, "/dev/" + self.dev, self.point])
            if res.returncode != 0:
                raise Unreadable("mount failed: " + (text(res.stderr) or "exit {}".format(res.returncode)))
            yield self.point
        finally:
            self.unmount()

    def unmount(self):
        """Unmount if mounted, with SIGTERM/SIGHUP held off so the retries cannot be cut short."""
        old = signal.pthread_sigmask(signal.SIG_BLOCK, SIGNALS)
        try:
            for _ in range(UNMOUNT_TRIES):
                if mount_state(self.point) is False:
                    return
                try:
                    run(["umount", self.point])
                except Unreadable:
                    pass
                if mount_state(self.point) is False:
                    return
                time.sleep(1)
            raise StuckMount("could not unmount {}; it is still mounted and the run stopped".format(self.point))
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, old)

    def close(self):
        if mount_state(self.point) is False:
            os.rmdir(self.point)
        else:
            print("WARNING: {} may still be mounted; left in place".format(self.point), file=sys.stderr)


def backup_root(point, name):
    return os.path.join(point, name[len(PREFIX):])


def volume_folders(root):
    """{folder: volume UUID} for every directory in root that carries one."""
    try:
        entries = sorted(os.listdir(root))
    except OSError as exc:
        raise Unreadable("cannot list {}: {}".format(root, exc.strerror))
    found = {}
    for e in entries:
        path = os.path.join(root, e)
        try:
            mode = os.lstat(path).st_mode
        except OSError as exc:
            raise Unreadable("cannot lstat {}: {}".format(path, exc.strerror))
        if not stat.S_ISDIR(mode):
            continue
        try:
            found[path] = getxattr(path, UUID_XATTR)
        except UnicodeDecodeError:
            raise Unreadable("{} on {} is not UTF-8".format(UUID_XATTR, path))
        except OSError as exc:
            if exc.errno != ENOATTR:
                raise Unreadable("cannot read {} on {}: {}".format(UUID_XATTR, path, exc.strerror))
    return found


def lineage_from(newest_uuid, inheritance):
    """The newest volume UUID plus every older UUID that leads to it through inheritance (old -> new)."""
    if not isinstance(inheritance, dict) or not all(
            isinstance(k, str) and isinstance(v, str) for k, v in inheritance.items()):
        raise Setup("{} is not a dict of volume UUID strings".format(INHERITANCE))
    lineage = {newest_uuid}
    grew = True
    while grew:
        grew = False
        for old, new in inheritance.items():
            if new in lineage and old not in lineage:
                lineage.add(old)
                grew = True
    return lineage


def lineage_folder(root, lineage):
    hits = [f for f, u in volume_folders(root).items() if u in lineage]
    if len(hits) != 1:
        raise Unreadable("{} folders of the source volume lineage in {}".format(len(hits), root))
    return hits[0]


def read_inheritance(point):
    path = os.path.join(point, INHERITANCE)
    try:
        with open(path, "rb") as f:
            return plistlib.load(f)
    except FileNotFoundError:
        print("note: no {}; following only the newest volume".format(INHERITANCE), file=sys.stderr)
        return {}
    except PLIST_ERRORS as exc:
        raise Setup("cannot read {}: {}".format(path, exc))


def resolve_lineage(point, newest, want_uuid):
    try:
        vols = volume_folders(backup_root(point, newest))
        if not want_uuid:
            if len(vols) != 1:
                raise Setup("the newest backup holds {} volumes; pass --volume-uuid".format(len(vols)))
            want_uuid = next(iter(vols.values()))
    except Unreadable as exc:
        raise Setup("newest snapshot {}: {}".format(newest, exc))
    return lineage_from(want_uuid, read_inheritance(point))


def target_parts(target):
    """The target's components; it must name a file by plain names (no '', '.', '..' or trailing '/')."""
    parts = target.lstrip("/").split("/")
    if not target.lstrip("/") or any(p in ("", ".", "..") for p in parts):
        raise Setup("the path must be plain names separated by '/', e.g. Users/sam/file: {!r}".format(target))
    return parts


def lstat_walk(folder, parts):
    """lstat the target one component at a time; no symlink may be followed."""
    path, st = folder, None
    for i, part in enumerate(parts):
        path = os.path.join(path, part)
        try:
            st = os.lstat(path)
        except OSError as exc:
            if exc.errno in (errno.ENOENT, errno.ENOTDIR):
                return None
            raise Unreadable("lstat failed: {}".format(errno.errorcode.get(exc.errno, exc.errno)))
        if stat.S_ISLNK(st.st_mode):
            raise Unreadable("symlink at {}".format("/".join(parts[:i + 1])))
    if st is None or not stat.S_ISREG(st.st_mode):
        raise Unreadable("target is not a regular file")
    return st


def measure(point, name, lineage, parts):
    """(ino, mtime_ns, size, allocated) or None when absent; raises Unreadable."""
    st = lstat_walk(lineage_folder(backup_root(point, name), lineage), parts)
    if st is None:
        return None
    return st.st_ino, st.st_mtime_ns, st.st_size, st.st_blocks * 512


def summarize(records):
    """Print totals; return the inodes whose snapshots disagree on mtime or size."""
    copies, seen, inconsistent = {}, {}, set()
    for ino, mtime, size, alloc in records:
        if seen.setdefault(ino, (mtime, size)) != (mtime, size):
            inconsistent.add(ino)
        n, _, a = copies.get(ino, (0, 0, 0))
        copies[ino] = (n + 1, size, max(a, alloc))
    gib = 2 ** 30
    logical = sum(s for _, s, _ in copies.values())
    allocated = sum(a for _, _, a in copies.values())
    single = [a for n, _, a in copies.values() if n == 1]
    print("stored copies (inodes): {}   logical total: {:.1f} GiB   allocated total: {:.1f} GiB".format(
        len(copies), logical / gib, allocated / gib))
    print("copies held by a single snapshot: {} ({:.1f} GiB allocated)".format(len(single), sum(single) / gib))
    return inconsistent


def _exit_on_signal(signum, _frame):
    raise SystemExit(128 + signum)


def collect(dev, snaps, target, want_uuid):
    """Newest first; the lineage comes from the newest snapshot's own mount."""
    mounter = Mounter(dev)
    records, absent, unreadable, lineage = [], 0, [], None
    try:
        for name in reversed(snaps):
            try:
                with mounter.snapshot(name) as point:
                    if lineage is None:
                        lineage = resolve_lineage(point, name, want_uuid)
                    rec = measure(point, name, lineage, target)
            except Unreadable as exc:
                if lineage is None:
                    raise Setup("newest snapshot {}: {}".format(name, exc))
                unreadable.append((name, str(exc)))
                continue
            if rec is None:
                absent += 1
            else:
                records.append(rec)
    finally:
        mounter.close()
    return records, absent, unreadable, lineage


def main():
    ap = argparse.ArgumentParser(description="How much Time Machine space one file costs (read-only).")
    ap.add_argument("path", help="path inside the source volume, e.g. Users/sam/Parallels/disk.hdd/...hds")
    ap.add_argument("--volume-uuid", help="source volume UUID; needed only when the newest backup holds several")
    ap.add_argument("--disk", help="APFS backup volume device, e.g. disk23s1 (default: the one Backup volume)")
    args = ap.parse_args()
    signal.signal(signal.SIGTERM, _exit_on_signal)
    signal.signal(signal.SIGHUP, _exit_on_signal)

    parts = target_parts(args.path)
    dev = args.disk or default_device()
    snaps = list_snapshots(dev)
    records, absent, unreadable, lineage = collect(dev, snaps, parts, args.volume_uuid)

    print("snapshots: {}   holding the file: {}   absent: {}   unreadable: {}".format(
        len(snaps), len(records), absent, len(unreadable)))
    print("source volume lineage: {}".format(" ".join(sorted(lineage))))
    for name, why in unreadable:
        print("  unreadable {}: {}".format(name[len(PREFIX):-len(SUFFIX)], why), file=sys.stderr)
    inconsistent = summarize(records) if records else set()
    if not records:
        print("the file is in no readable snapshot (check the path and --volume-uuid)", file=sys.stderr)
    if inconsistent:
        print("WARNING: {} inodes changed mtime or size between snapshots (in-place rewrite); "
              "the copy count is a lower bound".format(len(inconsistent)), file=sys.stderr)
    if unreadable:
        print("WARNING: {} snapshots could not be read; totals are partial".format(len(unreadable)), file=sys.stderr)
    if unreadable or inconsistent:
        return 3
    return 0 if records else 2


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Setup as exc:
        sys.exit(str(exc))
    except StuckMount as exc:
        print(str(exc), file=sys.stderr)
        sys.exit(3)
