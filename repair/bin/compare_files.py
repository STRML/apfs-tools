#!/usr/bin/env python3
"""Compare backed-up file contents with the Mac's files, read-only.
usage: compare_files.py DEV SNAPSHOT_XID LO_INODE HI_INODE [MAX_MB] [--offset BYTES]
Only files of 8 KiB to 32 MiB whose size and mtime still match are compared."""
import os, sys, time
from collections import Counter
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import apfsnode as a
args = [x for x in sys.argv[1:]]; off = 0
if '--offset' in args: i = args.index('--offset'); off = int(args[i + 1]); del args[i:i + 2]
if len(args) < 4: sys.exit(__doc__)
xid, lo, hi = map(int, args[1:4]); cap = (int(args[4]) if len(args) > 4 else 400) << 20
im = a.Image(args[0], off); U = a.U; ROOT = '/System/Volumes/Data/'; cache = {}; res = Counter(); diffs = []; used = 0; t0 = time.time()
def ino(o):
    if o not in cache: cache[o] = im.inode(o, xid)
    return cache[o]
def path(o):
    parts = []
    while o != 2:
        v = ino(o)
        if v is None or len(parts) > 60 or not a.xname(v): return None
        parts.append(a.xname(v).rstrip(b'\0').decode('utf8', 'replace')); o = U('Q', v, 0)[0]
    return parts[::-1]
def size(v):
    n, = U('H', v, 92); p = 96 + 4 * n
    for j in range(n):
        t, _, s = U('BBH', v, 96 + 4 * j)
        if t == 8: return U('Q', v, p)[0]
        p += (s + 7) & ~7
def finish(o, v, ex):
    global used
    if not ex: return 'no extents'
    sz = size(v)
    if sz is None or not 8192 <= sz <= 32 << 20: return 'size skipped'
    pp = path(o)
    if not pp or len(pp) < 3: return 'no path'
    hp = ROOT + '/'.join(pp[2:])
    try: s = os.lstat(hp)
    except OSError: return 'not on the Mac now'
    if s.st_size != sz or abs(s.st_mtime_ns - U('Q', v, 24)[0]) > 2 * 10**9: return 'changed since'
    buf = bytearray(sz)
    for l, ln, pb in ex:
        if l >= sz or not pb: continue
        m = min(ln, sz - l); buf[l:l + m] = b''.join(im.rd(pb + i, 256) for i in range(0, (ln + 4095) // 4096, 256))[:m]
    used += sz
    try: h = open(hp, 'rb').read()
    except OSError: return 'unreadable on the Mac'
    if bytes(buf) == h: return 'equal'
    diffs.append('/'.join(pp[2:])); return 'DIFFERENT'
cur = None; ex = []; last = lo
for k, v in im.walk(lo, hi, xid):
    o, t = a.kid(k)
    if t == a.INODE:
        if cur: res[finish(*cur, ex)] += 1
        ex = []; cur = (o, v) if U('H', v, 80)[0] & 0o170000 == 0o100000 else None; last = o
        if used > cap: break
    elif t == 8 and cur and o == cur[0]: ex.append((U('Q', k, 8)[0], U('Q', v, 0)[0] & ((1 << 56) - 1), U('Q', v, 8)[0]))
else:
    if cur: res[finish(*cur, ex)] += 1
print('inodes', lo, 'to', last, dict(res), 'MB', used >> 20, int(time.time() - t0), 's | damaged nodes skipped', sorted(set(im.skipped)))
for d in diffs: print('DIFFERENT', d)
