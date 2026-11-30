import struct
import unicodedata as u
from pathlib import Path

assert u.unidata_version == "16.0.0"

canonical = []
folded = []
classes = []
for cp in range(0x110000):
    ch = chr(cp)
    if 0xD800 <= cp <= 0xDFFF:
        continue
    if cc := u.combining(ch):
        classes.append(struct.pack("<IB", cp, cc))
    if 0xAC00 <= cp <= 0xD7A3 or cp == 0x2FA1D:
        continue
    nfd = u.normalize("NFD", ch)
    casefold = u.normalize("NFD", nfd.casefold())
    if nfd != ch:
        canonical.append((cp, nfd))
    if casefold != nfd:
        folded.append((cp, casefold))


def table(mappings):
    entries = []
    names = bytearray()
    for cp, name in mappings:
        encoded = name.encode("utf-8")
        entries.append(struct.pack("<IHB", cp, len(names), len(encoded)))
        names += encoded
    return struct.pack("<II", len(entries), len(names)) + b"".join(entries) + names


data = table(canonical) + table(folded) + b"".join(classes)
Path(__file__).resolve().parents[1].joinpath("src/unicode16.bin").write_bytes(data)
