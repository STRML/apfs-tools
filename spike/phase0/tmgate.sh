#!/bin/bash
# Runs INSIDE a disposable macOS guest, as root, with the edited Time Machine disk attached.
# usage: tmgate.sh <shared-dir> <label>; expects base.hash (from hashall.sh) in the shared dir.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
SH="$1"; L="$2"; D=/Users/admin/Data
FSCK=/sbin/fsck_apfs; [ -x $FSCK ] || FSCK=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs
VOL=$(diskutil list | awk '/TMDEST/{print $NF; exit}'); CONT=${VOL%s*}
check() {
  diskutil unmount force $VOL >/dev/null 2>&1; sleep 2
  $FSCK -n /dev/r$CONT > "$SH/$L.$1.fsck" 2>&1; rc=$?
  echo "fsck $1 rc=$rc snapshots=$(grep -c 'Checking snapshot' "$SH/$L.$1.fsck") problems=$(grep -ciE 'warning|error|invalid|corrupt' "$SH/$L.$1.fsck")"
  diskutil mount $VOL >/dev/null
}
tmutil disable; check 0-edited
/bin/bash "$SH/hashall.sh" "$SH/$L.edited.hash"
echo "vs baseline: gone=$(diff "$SH/base.hash" "$SH/$L.edited.hash" | grep -c '^<') new=$(diff "$SH/base.hash" "$SH/$L.edited.hash" | grep -c '^>') nonvm=$(diff "$SH/base.hash" "$SH/$L.edited.hash" | grep '^[<>]' | grep -vc vm.hds)"
echo "backups listed: $(tmutil listbackups | wc -l)"
tmutil listbackups -m >/dev/null 2>&1; B=$(tmutil listbackups -m | sort | sed -n 2p)
F=$(find "$B" -path '*Data/keep/blob2.bin' 2>/dev/null | head -1)
tmutil restore "$F" /tmp/restored.$L >/tmp/restore.log 2>&1; echo "restore rc=$? $(shasum /tmp/restored.$L 2>/dev/null | cut -c1-10) want $(grep 'Data/keep/blob2.bin' "$SH/base.hash" | head -1 | awk '{print substr($2,1,10)}')"
echo "vm.hds visible in old backup: $(find "$B" -name vm.hds 2>/dev/null | wc -l)"
echo "after gate" > $D/keep/changing.txt; dd if=/dev/urandom of=$D/keep/blob9.bin bs=64k count=3 2>/dev/null; chown -R admin $D
tmutil startbackup --block > "$SH/$L.backup.log" 2>&1; echo "next backup rc=$? $(tail -2 "$SH/$L.backup.log" | tr '\n' ' ')"
check 1-after-backup
dd if=/dev/urandom of=$D/vm/vm.hds bs=1m count=24 2>/dev/null; tmutil startbackup --block >> "$SH/$L.backup.log" 2>&1; echo "backup with vm change rc=$?"
check 2-after-vm-backup
MID=$(tmutil listbackups | sort | sed -n 2p | sed 's#.*/\(20[0-9-]*\).backup$#\1#')
tmutil delete -d /Volumes/TMDEST -t "$MID" > "$SH/$L.delete.log" 2>&1; echo "thin middle $MID rc=$?"; sleep 25
check 3-after-thin-middle
OLD=$(tmutil listbackups | sort | sed -n 1p | sed 's#.*/\(20[0-9-]*\).backup$#\1#')
tmutil delete -d /Volumes/TMDEST -t "$OLD" >> "$SH/$L.delete.log" 2>&1; echo "thin oldest $OLD rc=$?"; sleep 25
check 4-after-thin-oldest
/bin/bash "$SH/hashall.sh" "$SH/$L.final.hash"
echo "survivors of the original four vs edited: $(for s in $(cut -d' ' -f1 "$SH/$L.final.hash" | sort -u); do grep "^$s " "$SH/$L.edited.hash" > /tmp/a; [ -s /tmp/a ] || continue; grep "^$s " "$SH/$L.final.hash" | diff -q /tmp/a - >/dev/null && echo "$s same;" || echo "$s DIFFERENT;"; done | tr '\n' ' ')"
tmutil listbackups | wc -l; ls /Library/Logs/DiagnosticReports | grep -i panic && echo PANIC
echo GATE-DONE
