#!/usr/bin/env python3
"""Read-only APFS node tool. Never writes to the image; 'rebuild' writes two local 4 KiB files.
usage: apfsnode.py inspect DEV OID [--offset BYTES]
       apfsnode.py rebuild DEV OID OUTDIR --entries N [--offset BYTES] [--span N] [--full]
N is fsck's key-count shortfall (bt_key_count actual minus expected).
DEV is a raw image or a container device attached -readonly -nomount. OID is the hex oid fsck prints."""
import bisect, os, struct, sys, time, unicodedata
from collections import Counter
BS = 4096; XMAX = (1 << 64) - 1; IDMASK = (1 << 60) - 1; DREC = 9; INODE = 3
U = lambda f, b, o: struct.unpack_from('<' + f, b, o)
def stop(msg): sys.exit('STOP: ' + msg)
def cks(b):
    a = c = 0
    for (w,) in struct.iter_unpack('<I', b[8:]): a = (a + w) % 0xffffffff; c = (c + a) % 0xffffffff
    x = 0xffffffff - ((a + c) % 0xffffffff); y = 0xffffffff - ((a + x) % 0xffffffff)
    return (y << 32) | x
def ok(b): return cks(b) == U('Q', b, 0)[0]
def kid(k): h, = U('Q', k, 0); return h & IDMASK, h >> 60
def crc32c(d):
    c = 0xffffffff
    for x in d:
        c ^= x
        for _ in range(8): c = (c >> 1) ^ (0x82f63b78 if c & 1 else 0)
    return c
def drec_key(dirid, raw):
    n = raw.rstrip(b'\0').decode(); h = crc32c(unicodedata.normalize('NFD', n).encode('utf-32-le')) & 0x3fffff
    return struct.pack('<QI', dirid | (DREC << 60), (h << 10) | len(raw)) + raw
def order(k):
    i, t = kid(k); return (i, t, U('I', k, 8)[0], k[12:]) if t == DREC else (i, t, 0, b'')
def xname(v):
    n, = U('H', v, 92); p = 96 + 4 * n
    for j in range(n):
        ty, _, sz = U('BBH', v, 96 + 4 * j)
        if ty == 4: return v[p:p + sz]
        p += (sz + 7) & ~7

class Image:
    def __init__(s, dev, off):
        s.fd = os.open(dev, os.O_RDONLY); s.off = off; s.oc = {}; s.skipped = []
        sb = s.rd(0)
        if sb[32:36] != b'NXSB': stop('no NXSB at this offset; pass --offset')
        if U('I', sb, 36)[0] != BS: stop('block size is not 4096')
        base, = U('Q', sb, 112); n = U('I', sb, 104)[0] & 0x7fffffff; best = None
        for i in range(n):
            b = s.rd(base + i)
            if b[32:36] == b'NXSB' and ok(b) and (not best or U('Q', b, 16)[0] > best[0]): best = (U('Q', b, 16)[0], b)
        if not best: stop('no valid checkpoint')
        s.xid, s.nx = best
        fs = [x for x in struct.unpack_from('<100Q', s.nx, 184) if x]
        if len(fs) != 1: stop('%d volumes in the container; this tool handles one' % len(fs))
        s.vs = s.rd(s.olook(s.omroot(U('Q', s.nx, 160)[0]), fs[0], XMAX)[1])
        if not U('Q', s.vs, 264)[0] & 1: stop('volume is natively encrypted')
        s.vom = s.omroot(U('Q', s.vs, 128)[0]); s.root, = U('Q', s.vs, 136)
    def rd(s, b, n=1): return os.pread(s.fd, BS * n, b * BS + s.off)
    def omroot(s, p): return U('Q', s.rd(p), 48)[0]
    def onode(s, p):
        if p not in s.oc:
            b = s.rd(p)
            if not ok(b): stop('object map node %d is damaged; out of scope' % p)
            fl, lv, nk = U('HHI', b, 32); to, tl = U('HH', b, 40); ks = 56 + to + tl; end = BS - 40 if fl & 1 else BS; e = []
            for i in range(nk):
                k, v = U('HH', b, 56 + to + 4 * i); e.append((U('QQ', b, ks + k), U('IIQ', b, end - v) if lv == 0 else U('Q', b, end - v)))
            s.oc[p] = (lv, e, [k for k, _ in e])
        return s.oc[p]
    def olook(s, p, oid, x):
        while True:
            lv, e, ks = s.onode(p); i = bisect.bisect_right(ks, (oid, x)) - 1
            if i < 0: return None
            if lv == 0: return (e[i][0][1], e[i][1][2], e[i][1][0]) if e[i][0][0] == oid else None
            p = e[i][1][0]
    def maps(s, oid):
        out = []; x = XMAX
        while True:
            m = s.olook(s.vom, oid, x)
            if not m: return out
            out.append(m)
            if m[0] == 0: return out
            x = m[0] - 1
    def ent(s, b):
        fl, lv, nk = U('HHI', b, 32); to, tl = U('HH', b, 40); ks = 56 + to + tl; end = BS - 40 if fl & 1 else BS; out = []
        for i in range(nk):
            k, kl, v, vl = U('HHHH', b, 56 + to + 8 * i); out.append((b[ks + k:ks + k + kl], b[end - v:end - v + (vl if lv == 0 else 8)] if v != 0xffff else b''))
        return lv, out
    def node(s, oid, x):
        m = s.olook(s.vom, oid, x)
        if not m: return None
        b = s.rd(m[1])
        if not ok(b): s.skipped.append(hex(oid)); return None
        return s.ent(b)
    def walk(s, lo, hi, x=XMAX, oid=None):
        r = s.node(oid or s.root, x)
        if r is None: return
        lv, e = r
        for i, (k, v) in enumerate(e):
            a = kid(k)[0]
            if lv == 0:
                if lo <= a <= hi: yield k, v
            elif a <= hi and (kid(e[i + 1][0])[0] if i + 1 < len(e) else IDMASK) >= lo: yield from s.walk(lo, hi, x, U('Q', v, 0)[0])
    def inode(s, o, x=XMAX):
        for k, v in s.walk(o, o, x):
            if kid(k)[1] == INODE: return v
    def pnodes(s, p):
        b = s.rd(p)
        if not ok(b): stop('snapshot metadata node %d is damaged' % p)
        lv, e = s.ent(b)
        for k, v in e:
            if lv: yield from s.pnodes(U('Q', v, 0)[0])
            else: yield k, v
    def snaps(s): return sorted((kid(k)[0], U('Q', v, 0)[0]) for k, v in s.pnodes(U('Q', s.vs, 152)[0]) if kid(k)[1] == 1)
    def parent(s, bad):
        lo = [(s.root, None)]; 
        while lo:
            nxt = []
            for oid, _ in lo:
                r = s.node(oid, XMAX)
                if r is None: continue
                lv, e = r
                for i, (k, v) in enumerate(e):
                    if not lv: break
                    if U('Q', v, 0)[0] == bad: return lv, oid, k, (e[i + 1][0] if i + 1 < len(e) else None)
                    if lv > 1: nxt.append((U('Q', v, 0)[0], None))
            lo = nxt
        return None
    def alloc(s):
        base, = U('Q', s.nx, 112); cnt = U('I', s.nx, 104)[0] & 0x7fffffff; xi, xl = U('II', s.nx, 136); sm = None
        for i in range(xl - 1):
            m = s.rd(base + (xi + i) % cnt); n, = U('I', m, 36)
            for j in range(n):
                t, _, sz, _, _, _, pd = U('IIIIQQQ', m, 40 + 40 * j)
                if t & 0xffff == 5: sm = s.rd(pd, sz // BS)
        bpc, cpc, cpb = U('III', sm, 36); _, cabs = U('II', sm, 64); ao, = U('I', sm, 80)
        def bit(b):
            ch = b // bpc; ci = ch // cpc
            cp = U('Q', s.rd(U('Q', sm, ao + 8 * (ci // cpb))[0]), 40 + 8 * (ci % cpb))[0] if cabs else U('Q', sm, ao + 8 * ci)[0]
            _, ad, n, _, bm = U('QQIIQ', s.rd(cp), 40 + 32 * (ch % cpc))
            if not ad <= b < ad + n: stop('chunk lookup failed')
            r = s.rd(bm) if bm else bytes(BS); return (r[(b - ad) // 8] >> ((b - ad) % 8)) & 1
        return bit

def inspect(im, bad):
    ms = im.maps(bad); sn = im.snaps(); print('checkpoint xid', im.xid, '| mappings (xid, paddr, flags):', ms)
    if not ms: stop('oid not in the object map')
    bit = im.alloc()
    for n, (xid, pa, _) in enumerate(ms):
        top = ms[n - 1][0] if n else XMAX
        b = im.rd(pa); print('paddr', pa, 'checksum', 'OK' if ok(b) else 'BAD', 'allocated', bit(pa), '| snapshots using it', [x for x, _ in sn if xid <= x < top], 'live', n == 0)
        if ok(b): continue
        for d in range(-12, 13):
            q = im.rd(pa + d); g = ok(q) and q != bytes(BS)
            print('  %+3d %s alloc %d%s' % (d, 'valid xid %d' % U('Q', q, 16)[0] if g else 'no valid header', bit(pa + d), time.strftime(' VOLUME SUPERBLOCK %F %T', time.localtime(U('Q', q, 256)[0] / 1e9)) if g and q[32:36] == b'APSB' else ''))
    p = im.parent(bad)
    if not p: stop('no live parent points at it: the node is not in the live tree, or the damage is above a leaf')
    lv, po, k, nk = p; print('parent', hex(po), 'level', lv, '| slot key', kid(k), k[12:80], '| next key', kid(nk) if nk else None, (nk or b'')[12:80])
    if lv == 1 and kid(k)[1] == DREC: print('SHAPE: directory-entry leaf in folder', kid(k)[0], '-> try rebuild')
    else: print('SHAPE: not a directory-entry leaf -> rebuild does not handle it')

def rebuild(im, bad, out, span, full, entries):
    ms = im.maps(bad)
    if not ms: stop('oid not in the object map')
    xid, pa, flags = ms[0]; raw = im.rd(pa)
    if flags: stop('mapping flags %#x' % flags)
    if ok(raw): stop('the node at block %d has a valid checksum; nothing to repair' % pa)
    p = im.parent(bad)
    if not p or p[0] != 1 or kid(p[2])[1] != DREC: stop('not a directory-entry leaf')
    _, _, pk, nk = p; d = kid(pk)[0]
    di = im.inode(d)
    if di is None: stop('folder inode %d is gone too' % d)
    want = U('i', di, 56)[0]; have = {}; foreign = []
    for k, v in im.walk(d, d):
        if kid(k)[1] == DREC: have[k] = v
    miss = want - len(have); print('folder', d, 'children', want, 'surviving entries', len(have), 'missing', miss)
    if miss < 1: stop('no entry is missing')
    if miss != entries: stop('fsck is short %d keys but the folder is short %d entries: the leaf held other records too' % (entries, miss))
    for k, v in have.items():
        if len(v) != 18: stop('a surviving entry has extra fields (hard link?)')
        if drec_key(d, k[12:]) != k: stop('name hash does not match surviving entries (case-insensitive volume?)')
    named = {U('Q', v, 0)[0] for v in have.values()}; found = {}
    def add(o, v):
        if v is None or o in named or U('Q', v, 0)[0] != d: return
        n = xname(v)
        if n and order(pk) <= order(drec_key(d, n)) and (nk is None or order(drec_key(d, n)) < order(nk)): found[o] = v
    for k, v in im.walk(d, d + span):
        if kid(k)[1] == INODE: add(kid(k)[0], v)
    if len(found) < miss:
        older = [x for x, _ in im.snaps() if x < xid][::-1]
        for f in named:
            for x in older[:3]:
                o = im.inode(f, x)
                if o is None or U('Q', o, 0)[0] == d: continue
                for k, v in im.walk(U('Q', o, 0)[0], U('Q', o, 0)[0], x):
                    if kid(k)[1] == DREC and order(pk) <= order(drec_key(d, k[12:])) and (nk is None or order(drec_key(d, k[12:])) < order(nk)): add(U('Q', v, 0)[0], im.inode(U('Q', v, 0)[0]))
                break
            if len(found) >= miss: break
    if len(found) < miss and full:
        for k, v in im.walk(0, IDMASK):
            if kid(k)[1] == INODE: add(kid(k)[0], v)
    if len(found) != miss: stop('found %d of %d missing entries; try --span or --full' % (len(found), miss))
    dt = {0o040000: 4, 0o100000: 8, 0o120000: 10}; items = []
    for o, v in found.items():
        if U('i', v, 56)[0] != 1 and U('H', v, 80)[0] & 0o170000 != 0o040000: stop('inode %d has more than one link' % o)
        t = dt.get(U('H', v, 80)[0] & 0o170000)
        if t is None: stop('inode %d has an unhandled file type' % o)
        items.append((drec_key(d, xname(v)), o, t))
    items.sort(key=lambda i: order(i[0]))
    if items[0][0] != pk: stop('the first rebuilt key is not the parent slot key')
    date = Counter(U('Q', v, 8)[0] for v in have.values()).most_common(1)
    date = date[0][0] if date else 0
    if not date: stop('no sibling to take date_added from')
    ks = toc = vals = b''
    for k, o, t in items:
        v = struct.pack('<QQH', o, date, t); toc += struct.pack('<HHHH', len(ks), len(k), len(vals) + len(v), len(v)); ks += k; vals = v + vals
    tl = max(64, (len(items) + 7) // 8 * 64); free = BS - 56 - tl - len(ks) - len(vals)
    if free < 0: stop('entries do not fit one node')
    body = bytearray(BS); struct.pack_into('<QQII', body, 8, bad, xid, 3, 14); struct.pack_into('<HHI', body, 32, 2, 0, len(items))
    struct.pack_into('<HHHHHHHH', body, 40, 0, tl, len(ks), free, 0xffff, 0, 0xffff, 0)
    body[56:56 + len(toc)] = toc; body[56 + tl:56 + tl + len(ks)] = ks; body[BS - len(vals):] = vals
    struct.pack_into('<Q', body, 0, cks(bytes(body)))
    if [k for k, _ in im.ent(bytes(body))[1]] != [k for k, _, _ in items] or not ok(bytes(body)): stop('self-check failed')
    os.makedirs(out, exist_ok=True)
    for n, b in (('old.bin', raw), ('new.bin', bytes(body))): open(os.path.join(out, n), 'wb').write(b)
    print('rebuilt', len(items), 'entries:'); [print('  inode', o, k[12:].rstrip(b'\0').decode()) for k, o, t in items]
    print('date_added is a guess, copied from siblings:', date)
    print('BLOCK', pa, '(container block) OID', hex(bad), 'XID', xid, '| old.bin and new.bin in', out, '| other damaged nodes seen:', sorted(set(im.skipped) - {hex(bad)}))

def main(a):
    opt = {'--offset': 0, '--span': 5000, '--entries': 0}; pos = []; full = False; i = 0
    while i < len(a):
        if a[i] == '--full': full = True
        elif a[i] in opt: opt[a[i]] = int(a[i + 1]); i += 1
        else: pos.append(a[i])
        i += 1
    if len(pos) < 3 or pos[0] not in ('inspect', 'rebuild') or (pos[0] == 'rebuild' and len(pos) != 4): sys.exit(__doc__)
    im = Image(pos[1], opt['--offset']); bad = int(pos[2], 16)
    inspect(im, bad) if pos[0] == 'inspect' else rebuild(im, bad, pos[3], opt['--span'], full, opt['--entries'])
if __name__ == '__main__': main(sys.argv[1:])
