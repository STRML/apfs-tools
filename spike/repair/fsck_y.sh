#!/bin/bash
# Runs INSIDE a disposable macOS guest, as root.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
D="/Volumes/My Shared Files/repair"; F=/sbin/fsck_apfs; [ -x $F ] || F=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs
at() { hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" > /tmp/at 2>&1 || { echo "FAIL attach"; cat /tmp/at; return 1; }; W=$(awk 'NR==1{print $1}' /tmp/at); C=$(awk '/EF57347C/{print $1}' /tmp/at | head -1); V=$(awk '/41504653/{print $1}' /tmp/at | head -1); }
hashes() { mkdir -p /tmp/l /tmp/s; mount_apfs -o rdonly,nobrowse $V /tmp/l || { echo "live mount FAIL"; return; }
  L=$(diskutil apfs listSnapshots /tmp/l | sed -n 's/.*Name: *\(com[^ ]*\).*/\1/p'); ( cd /tmp/l; find . -type f -print0 2>>"$D/$1.err" | xargs -0 shasum 2>>"$D/$1.err" | sed 's/^/live /' ) | sort > "$D/$1.hash"; umount /tmp/l
  for s in $L; do mount_apfs -o rdonly,nobrowse -s $s $V /tmp/s || { echo "MOUNTFAIL $s" >> "$D/$1.hash"; continue; }; ( cd /tmp/s; find . -type f -print0 2>>"$D/$1.err" | xargs -0 shasum 2>>"$D/$1.err" | sed "s/^/$s /" ) | sort >> "$D/$1.hash"; umount /tmp/s; done
  echo "$1 hashed: $(echo "$L" | grep -c .) snapshots, $(wc -l < "$D/$1.hash") files, read errors $(wc -l < "$D/$1.err" | tr -d ' ')"; }
for i in control drecleaf mixedleaf; do
  echo "== $i"; at "$D/$i.raw" || continue
  $F -n /dev/r${C#/dev/} > "$D/$i.1-n.log" 2>&1; echo "fsck -n before: rc=$? $(grep -ciE 'warning|error|invalid|corrupt' "$D/$i.1-n.log") problem lines"
  hashes $i.before
  if [ $i != control ]; then $F -y /dev/r${C#/dev/} > "$D/$i.2-y.log" 2>&1; echo "fsck -y: rc=$?"; tail -12 "$D/$i.2-y.log"
  $F -n /dev/r${C#/dev/} > "$D/$i.3-n.log" 2>&1; echo "fsck -n after: rc=$?"; tail -6 "$D/$i.3-n.log"; hashes $i.after; fi
  hdiutil detach $W -force >/dev/null 2>&1
done
ls /Library/Logs/DiagnosticReports | grep -i panic && echo PANIC; echo DONE
