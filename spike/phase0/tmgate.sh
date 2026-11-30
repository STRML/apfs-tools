#!/bin/bash
# Runs INSIDE a disposable macOS guest, as root, with the edited Time Machine disk attached.
# usage: tmgate.sh <shared-dir> <label> <expected-gone>; expects base.hash (from hashall.sh) in the shared dir.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
SH="$1"; L="$2"; WANT="${3:-4}"; FAILS=0; fail() { FAILS=$((FAILS+1)); echo "  ASSERT FAILED: $1"; }; D=/Users/admin/Data
FSCK=/sbin/fsck_apfs; [ -x $FSCK ] || FSCK=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs
for t in 1 2 3 4 5 6 7 8 9 10 11 12; do VOL=$(diskutil list | awk '/TMDEST/{print $NF; exit}'); [ -n "$VOL" ] && mount | grep -q TMDEST && break; sleep 5; done
[ -n "$VOL" ] || { echo 'GATE FAIL no disk'; exit 1; }
CONT=${VOL%s*}
check() {
  diskutil unmount force $VOL >/dev/null 2>&1; sleep 2
  $FSCK -n /dev/r$CONT > "$SH/$L.$1.fsck" 2>&1; rc=$?
  echo "fsck $1 rc=$rc snapshots=$(grep -c 'Checking snapshot' "$SH/$L.$1.fsck") problems=$(grep -ciE 'warning|error|invalid|corrupt' "$SH/$L.$1.fsck")"
  [ $rc -eq 0 ] && [ "$(grep -ciE 'warning|error|invalid|corrupt' "$SH/$L.$1.fsck")" -eq 0 ] || fail "fsck $1"
  diskutil mount $VOL >/dev/null
}
cmp_survivors() {
  n=0
  for s in $(cut -d' ' -f1 "$1" | sort -u); do
    grep "^$s " "$SH/$L.edited.hash" > /tmp/a; [ -s /tmp/a ] || continue
    n=$((n+1)); grep "^$s " "$1" | diff -q /tmp/a - >/dev/null || fail "$2: $s changed"
  done
  echo "$2: $n original backups compared"
}
tmutil disable; check 0-edited
/bin/bash "$SH/hashall.sh" "$SH/$L.edited.hash"
gone=$(diff "$SH/base.hash" "$SH/$L.edited.hash" | grep -c '^<'); new=$(diff "$SH/base.hash" "$SH/$L.edited.hash" | grep -c '^>'); other=$(diff "$SH/base.hash" "$SH/$L.edited.hash" | grep '^[<>]' | grep -vc vm.hds)
echo "vs baseline: gone=$gone new=$new nonvm=$other"
[ "$gone" -eq "$WANT" ] && [ "$new" -eq 0 ] && [ "$other" -eq 0 ] && ! grep -q MOUNTFAIL "$SH/$L.edited.hash" || fail "contents after edit"
# Reuse every free block while all four originals exist, then rehash: a block
# freed too early would now be overwritten.
diskutil apfs addVolume $CONT APFS FILL >/dev/null 2>&1; sleep 3
dd if=/dev/urandom of=/Volumes/FILL/x bs=1m 2>/dev/null; sync
left=$(df -k /Volumes/FILL | tail -1 | awk '{print $4}'); echo "fill: $(du -sh /Volumes/FILL/x | cut -f1) written, $left KiB left"
[ "${left:-999999999}" -lt 204800 ] || fail "container not filled"
/bin/bash "$SH/hashall.sh" "$SH/$L.filled.hash"; cmp_survivors "$SH/$L.filled.hash" after-fill; [ $n -eq 4 ] || fail "fill compared $n"
diskutil apfs deleteVolume FILL >/dev/null 2>&1 || fail deleteVolume
check 0c-fill-removed
echo "backups listed: $(tmutil listbackups | wc -l)"
tmutil listbackups -m >/dev/null 2>&1; B=$(tmutil listbackups -m | sort | sed -n 2p)
F=$(find "$B" -path '*Data/keep/blob2.bin' 2>/dev/null | head -1)
tmutil restore "$F" /tmp/restored.$L >/tmp/restore.log 2>&1; echo "restore rc=$? $(shasum /tmp/restored.$L 2>/dev/null | cut -c1-10) want $(grep 'Data/keep/blob2.bin' "$SH/base.hash" | head -1 | awk '{print substr($2,1,10)}')"
[ "$(shasum /tmp/restored.$L 2>/dev/null | cut -c1-10)" = "$(grep 'Data/keep/blob2.bin' "$SH/base.hash" | head -1 | awk '{print substr($2,1,10)}')" ] || fail restore
echo "vm.hds visible in old backup: $(find "$B" -name vm.hds 2>/dev/null | wc -l)"
echo "after gate" > $D/keep/changing.txt; dd if=/dev/urandom of=$D/keep/blob9.bin bs=64k count=3 2>/dev/null; chown -R admin $D
tmutil startbackup --block > "$SH/$L.backup.log" 2>&1 || fail backup1; echo "next backup rc=$? $(tail -2 "$SH/$L.backup.log" | tr '\n' ' ')"
check 1-after-backup
dd if=/dev/urandom of=$D/vm/vm.hds bs=1m count=24 2>/dev/null; tmutil startbackup --block >> "$SH/$L.backup.log" 2>&1; echo "backup with vm change rc=$?"
check 2-after-vm-backup
MID=$(tmutil listbackups | sort | sed -n 2p | sed 's#.*/\(20[0-9-]*\).backup$#\1#')
tmutil delete -d /Volumes/TMDEST -t "$MID" > "$SH/$L.delete.log" 2>&1; rc=$?; [ $rc -eq 0 ] || fail thin-middle; echo "thin middle $MID rc=$rc"; sleep 25
check 3-after-thin-middle
OLD=$(tmutil listbackups | sort | sed -n 1p | sed 's#.*/\(20[0-9-]*\).backup$#\1#')
tmutil delete -d /Volumes/TMDEST -t "$OLD" >> "$SH/$L.delete.log" 2>&1; rc=$?; [ $rc -eq 0 ] || fail thin-oldest; echo "thin oldest $OLD rc=$rc"; sleep 25
check 4-after-thin-oldest
/bin/bash "$SH/hashall.sh" "$SH/$L.final.hash"
cmp_survivors "$SH/$L.final.hash" survivors
tmutil listbackups | wc -l; ls /Library/Logs/DiagnosticReports | grep -i panic && fail panic
[ $FAILS -eq 0 ] && echo "GATE PASS $L" || echo "GATE FAIL $L ($FAILS)"
