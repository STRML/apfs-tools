#!/bin/bash
# Runs INSIDE a disposable macOS guest, as root. Never run on a machine you care about.
# usage: smbgate.sh <label> [diff]
# Restores enc-base.tar to an SMB share the guest serves to itself, writes the diff into the
# encrypted sparsebundle through the SMB mount, then runs Time Machine's own cycle.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
SH="/Volumes/My Shared Files/g1d"; L="$1"; DIFF="$2"; R="$SH/$L"; mkdir -p "$R"
T=/Users/admin/tmshare; D=/Users/admin/Data; PASS=gatepass; FAILS=0
fail() { FAILS=$((FAILS+1)); echo "  ASSERT FAILED: $1"; }
bundle() { ls -d $T/*.sparsebundle | head -1; }
quiet() {
  tmutil disable; tmutil stopbackup; sleep 4
  hdiutil info | awk '/tmshare|\.timemachine/{f=1} /^\/dev\/disk/&&f{print $1; f=0}' | while read d; do hdiutil detach "$d" -force >/dev/null 2>&1; done
  for m in /Volumes/.timemachine/10.99.0.1/*/tmshare /tmp/m; do umount -f "$m" 2>/dev/null; done
  [ "$(hdiutil info | grep -c tmshare)" = 0 ] || fail "image still attached"
}
attach() { # $1 rw|ro; over SMB; sets W C V
  mkdir -p /tmp/m; mount_smbfs //tmuser:tmpass@10.99.0.1/tmshare /tmp/m || fail smbmount
  o=; [ "$1" = ro ] && o=-readonly
  printf $PASS | hdiutil attach -nomount $o -stdinpass "$(ls -d /tmp/m/*.sparsebundle | head -1)" 2>/dev/null > /tmp/at.out || fail attach
  W=$(grep -m1 '^/dev/disk' /tmp/at.out | awk '{print $1}'); C=$(awk '/EF57347C/{print $1}' /tmp/at.out); V=$(awk '/41504653/{print $1}' /tmp/at.out)
}
detach() { hdiutil detach $W -force >/dev/null 2>&1 || fail detach; umount /tmp/m || fail smbumount; }
own_fsck() { # TM keeps only fsck's exit status; warnings can come with status 0
  quiet; attach ro
  /sbin/fsck_apfs -n /dev/r${C#/dev/} > "$R/$1.fsck" 2>&1; rc=$?
  bad=$(grep -vE 'warning: nx_block_count is [0-9]+, while device block count is [0-9]+$' "$R/$1.fsck" | grep -ciE 'warning|error|invalid|corrupt|orphan') # the fixture's container is smaller than its image
  echo "own fsck $1 rc=$rc snapshots=$(grep -c 'Checking snapshot' "$R/$1.fsck") problems=$bad"
  [ $rc -eq 0 ] && [ "$bad" -eq 0 ] || fail "own fsck $1"
  detach
}
tm_verify() {
  quiet; U0=$(hdiutil isencrypted "$(bundle)" 2>&1 | awk '/uuid/{print $2}'); P="$(bundle)/com.apple.TimeMachine.MachineID.plist"
  plutil -replace VerificationDate -date 2026-08-01T00:00:00Z "$P"; T0=$(date '+%Y-%m-%d %H:%M:%S')
  tmutil enable; tmutil verifybackups; rc=$?
  for i in $(seq 1 80); do sleep 3; [ $i -gt 4 ] && tmutil status | grep -q 'Running = 0' && break; done
  log show --start "$T0" --info --predicate 'subsystem == "com.apple.TimeMachine"' 2>/dev/null > "$R/$1.tm"
  grep -iE 'full health|fsck|state changed|declin|Deleting diskimage|Backup failed' "$R/$1.tm" | sed 's/.*TimeMachine://' | cut -c1-150
  S=$(plutil -extract VerificationState raw "$P"); DT=$(plutil -extract VerificationDate raw "$P")
  echo "tm verify $1 rc=$rc state=$S date=$DT"
  grep -q 'Launched: /sbin/fsck_apfs -n -x' "$R/$1.tm" && grep -q 'fsck succeeded' "$R/$1.tm" || fail "tm verify $1 ran no full check"
  [ "$S" = 1 ] && [ "${DT%%T*}" != 2026-08-01 ] || fail "tm verify $1 state"
  plutil -extract RecoveryBackupDeclinedDate raw "$P" >/dev/null 2>&1 && fail "recovery declined date set"
  [ "$(ls -d $T/*.sparsebundle | wc -l | tr -d ' ')" = 1 ] && [ "$(hdiutil isencrypted "$(bundle)" 2>&1 | awk '/uuid/{print $2}')" = "$U0" ] || fail "bundle replaced"
}
tm_backup() {
  T0=$(date '+%Y-%m-%d %H:%M:%S'); S0=$(date '+%Y-%m-%d-%H%M%S'); tmutil enable
  for try in 1 2 3; do # Time Machine cancels (704) a backup that meets its own unmount after a verification
    quiet; tmutil enable; sleep 5; tmutil startbackup --block >/dev/null 2>&1; sleep 5
    tmutil listbackups 2>/dev/null | sed -n 's#.*/\(20[0-9-]*\).backup$#\1#p' | sort | tail -1 > /tmp/newest; [[ "$(cat /tmp/newest)" > "$S0" ]] && break
  done; [ $try -gt 1 ] && echo "  backup $1 needed $try tries"
  log show --start "$T0" --info --predicate 'subsystem == "com.apple.TimeMachine"' 2>/dev/null > "$R/$1.tm"
  grep 'Backup failed' "$R/$1.tm" | grep -qv '(704)' && fail "backup $1: $(grep -m1 'Backup failed' "$R/$1.tm" | sed 's/.*Backup failed/Backup failed/')"
  for i in 1 2 3 4 5 6 7 8 9 10; do NEW=$(tmutil listbackups 2>/dev/null | sed -n 's#.*/\(20[0-9-]*\).backup$#\1#p' | sort | tail -1); [[ "$NEW" > "$S0" ]] && break; sleep 6; done
  echo "backup $1: newest $NEW, started $S0"; [[ "$NEW" > "$S0" ]] || fail "backup $1 not listed"
}
hashes() {
  quiet; attach ro; mkdir -p /tmp/live /tmp/ins; mount_apfs -o rdonly,nobrowse $V /tmp/live || fail mountlive
  LIST=$(diskutil apfs listSnapshots /tmp/live | sed -n 's/.*Name: *\(com[^ ]*\).*/\1/p'); for i in 1 2 3 4 5; do umount /tmp/live && break; sleep 3; done; : > "$R/$1.hash"
  for s in $LIST; do
    mount_apfs -o rdonly,nobrowse -s $s $V /tmp/ins || { fail "mount $s"; continue; }
    ( cd /tmp/ins && find . -type f ! -path './.Spotlight*' ! -path './.fseventsd*' -print0 | xargs -0 shasum ) | sed "s/^/$s /" | sort >> "$R/$1.hash"; umount /tmp/ins
  done
  detach; echo "hashes $1: $(echo "$LIST" | grep -c .) snapshots, $(wc -l < "$R/$1.hash" | tr -d ' ') files"
}
survivors() { # every snapshot still present must match its first hash
  n=0; for s in $(cut -d' ' -f1 "$R/$1.hash" | sort -u); do
    grep "^$s " "$R/edited.hash" > /tmp/a; [ -s /tmp/a ] || continue; n=$((n+1)); grep "^$s " "$R/$1.hash" | diff -q /tmp/a - >/dev/null || fail "$s changed at $1"; done
  echo "survivors $1: $n compared"; [ $n -gt 0 ] || fail "nothing compared"
}
quiet; rm -rf $T/*.sparsebundle; ( cd $T && tar xpf "$SH/enc-base.tar" ) ; chown -R tmuser:staff "$(bundle)"
if [ -n "$DIFF" ]; then
  attach rw
  perl -e 'use strict; open(my $d,"+<",$ARGV[0]) or die $!; binmode $d; open(my $f,"<",$ARGV[1]) or die $!; binmode $f; my($h,$b,$n)=("","",0);
    while(read($f,$h,8)==8){ read($f,$b,4096)==4096 or die "short"; sysseek($d,unpack("Q<",$h)*4096,0) or die $!; syswrite($d,$b)==4096 or die $!; $n++ } print "wrote $n blocks over SMB\n"' /dev/r${W#/dev/} "$SH/$DIFF" || fail write
  sync; detach
fi
own_fsck 0-edited
hashes edited
[ -n "$DIFF" ] && { grep vm.hds "$R/edited.hash" >/dev/null && fail "vm.hds still present"; diff "$SH/control/edited.hash" "$R/edited.hash" > "$R/vs-control.diff"; gone=$(grep -c '^<' "$R/vs-control.diff"); other=$(grep '^[<>]' "$R/vs-control.diff" | grep -vc vm.hds); echo "vs control: gone=$gone other=$other"; [ "$gone" -eq 5 ] && [ "$other" -eq 0 ] || fail contents; }
tm_verify 1-verify
echo "gate $L" > $D/keep/changing.txt; dd if=/dev/urandom of=$D/keep/blob9.bin bs=64k count=3 2>/dev/null; chown -R admin $D; tm_backup 2-backup
own_fsck 2-backup; tm_verify 2-verify
dd if=/dev/urandom of=$D/vm/vm.hds bs=1m count=24 2>/dev/null; tm_backup 3-vmchange
own_fsck 3-vmchange; tm_verify 3-verify
tm_backup 4-extra
B=$(tmutil listbackups -m 2>/dev/null | sort | sed -n 2p); F=$(find "$B" -path '*Data/keep/blob1.bin' 2>/dev/null | head -1); rm -rf /tmp/restored
tmutil restore "$F" /tmp/restored >/tmp/restore.log 2>&1; W1=$(grep 'Data/keep/blob1.bin' "$R/edited.hash" | head -1 | awk '{print $2}'); [ -n "$W1" ] && [ "$(shasum /tmp/restored | cut -d' ' -f1)" = "$W1" ] && echo "restore matches" || fail restore
for which in middle oldest; do
  i=1; [ $which = middle ] && i=2; TS=$(tmutil listbackups | sort | sed -n ${i}p | sed 's#.*/\(20[0-9-]*\).backup$#\1#'); MP=$(mount | sed -n 's#^/dev/[^ ]* on \(/Volumes/Backups of .*\) (apfs.*#\1#p' | head -1)
  tmutil delete -d "$MP" -t "$TS" > "$R/delete-$which.log" 2>&1; rc=$?; echo "thin $which $TS rc=$rc"; [ $rc -eq 0 ] || fail "thin $which"; sleep 20
done
own_fsck 5-thinned; tm_verify 5-verify
hashes final; survivors final
ls /Library/Logs/DiagnosticReports | grep -i panic && fail panic
[ $FAILS -eq 0 ] && echo "GATE PASS $L" || echo "GATE FAIL $L ($FAILS)"
