#!/usr/bin/env python3
"""usage: selftest.py RAW_IMAGE [--offset BYTES]   Uses clones of a small undamaged image; never writes to it."""
import os, subprocess, sys, tempfile
BIN = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'bin')
sys.path.insert(0, BIN)
import apfsnode as a
src = sys.argv[1]; off = int(sys.argv[3]) if len(sys.argv) > 3 else 0
tool = os.path.join(BIN, 'apfsnode.py'); tmp = tempfile.mkdtemp(prefix='apfsrepair.')
im = a.Image(src, off); leaves = []
def scan(oid):
    lv, e = im.node(oid, a.XMAX)
    if lv: [scan(a.U('Q', v, 0)[0]) for _, v in e]
    else: leaves.append((oid, {a.kid(k)[1] for k, _ in e}, {a.kid(k)[0] for k, _ in e}, e))
scan(im.root); fails = 0
def check(n, c):
    global fails; fails += not c; print('PASS' if c else 'FAIL', n)
def damage(oid, name):
    dst = os.path.join(tmp, name); subprocess.run(['cp', '-c', src, dst], check=True)
    with open(dst, 'r+b') as f: f.seek(off + im.maps(oid)[0][1] * a.BS); f.write(os.urandom(a.BS))
    return dst
def run(img, oid, n): return subprocess.run([sys.executable, '-I', tool, 'rebuild', img, hex(oid), os.path.join(tmp, 'out'), '--offset', str(off), '--entries', str(n)], capture_output=True, text=True)
pure = [l for l in leaves if l[1] == {a.DREC} and len(l[2]) == 1]; mixed = [l for l in leaves if {a.DREC, a.INODE} <= l[1]]
check('image has a single-folder leaf and a mixed leaf', bool(pure and mixed))
oid, _, _, e = min(pure, key=lambda l: len(l[3])); img = damage(oid, 'pure.raw')
r = run(img, oid, len(e)); print(r.stdout, r.stderr); check('single-folder leaf rebuilds', r.returncode == 0)
if r.returncode == 0:
    new = open(os.path.join(tmp, 'out', 'new.bin'), 'rb').read(); got = im.ent(new)[1]
    check('keys, file ids and types equal the original', [(k, v[:8], v[16:]) for k, v in got] == [(k, v[:8], v[16:]) for k, v in e])
check('wrong entry count is refused', run(img, oid, len(e) + 1).returncode != 0)
check('undamaged node is refused', run(src, oid, len(e)).returncode != 0)
m = max(mixed, key=lambda l: len(l[3])); check('mixed leaf is refused', run(damage(m[0], 'mixed.raw'), m[0], len(m[3])).returncode != 0)
subprocess.run(['rm', '-rf', tmp]); print('failures', fails); sys.exit(bool(fails))
