#!/bin/bash
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
D="/Volumes/My Shared Files/repair"; i=$1
sed -n '/^at()/p;/^hashes()/,/^  echo/p' "$D/repair.sh" > /tmp/lib.sh; . /tmp/lib.sh; F=/sbin/fsck_apfs; [ -x $F ] || F=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs
at "$D/$i.raw" || exit 1
$F -n /dev/r${C#/dev/} > "$D/$i.1-n.log" 2>&1; echo "fsck -n: rc=$? problem lines $(grep -ciE 'warning|error|invalid|corrupt' "$D/$i.1-n.log") snapshots $(grep -c 'Checking snapshot' "$D/$i.1-n.log")"
tail -4 "$D/$i.1-n.log"; hashes $i.before; diff "$D/control.before.hash" "$D/$i.before.hash" > "$D/$i.diff"; echo "hash diff lines vs control: $(wc -l < "$D/$i.diff")"
hdiutil detach $W -force >/dev/null 2>&1; echo DONE
