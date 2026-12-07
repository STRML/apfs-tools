#!/bin/bash
# INSIDE a disposable macOS guest, as root, from a terminal. usage: guest_repair.sh <bundle> <block> <old.bin> <new.bin>
# Asks for the image password twice, in hdiutil's own prompt. Writes one block, then starts a read-only fsck.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
D="$(cd "$(dirname "$0")" && pwd)"; BND="$1"; BLK="$2"; OLD="$D/$3"; NEW="$D/$4"
F=/sbin/fsck_apfs; [ -x $F ] || F=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs
[ -d "$BND" ] && [ -f "$OLD" ] && [ -f "$NEW" ] || { echo "STOP: missing input"; exit 1; }
att() { hdiutil attach -nomount $1 "$BND" > /tmp/at || { echo "STOP: attach failed"; exit 1; }; W=$(grep -m1 '^/dev/disk' /tmp/at | awk '{print $1}'); C=$(awk '/EF57347C/{print $1}' /tmp/at); [ -n "$W" ] && [ -n "$C" ] || { echo "STOP: no container"; hdiutil detach "$W"; exit 1; }; echo "attached $W $C $1"; }
echo "1/3 write attach: type the image password"; att ""
perl "$D/write1.pl" /dev/r${W#/dev/} "$BLK" "$OLD" "$NEW"; rc=$?; sync
hdiutil detach $W > /dev/null 2>&1 || hdiutil detach $W -force; echo "2/3 write rc=$rc, detached"
[ $rc -eq 0 ] || exit 1
echo "3/3 read-only attach for fsck: type the password again"; att -readonly
perl -e 'sysopen(my $d,$ARGV[0],0) or die; sysseek($d,$ARGV[1]*4096,0); sysread($d,my $x,4096); open(my $f,"<",$ARGV[2]); local $/; my $n=<$f>; print $x eq $n ? "block holds the rebuilt node after detach\n" : "STOP: block differs\n"' /dev/r${W#/dev/} "$BLK" "$NEW"
date +%s > "$D/fsck-start"; nohup /bin/bash -c "$F -n /dev/r${C#/dev/} > '$D/fsck-real.log' 2>&1; echo rc=\$? >> '$D/fsck-real.log'; date +%s > '$D/fsck-end'" > /dev/null 2>&1 &
disown; sleep 2; echo "fsck started in the background; this window can close"
