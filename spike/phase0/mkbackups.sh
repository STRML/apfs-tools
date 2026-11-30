export PATH=/usr/bin:/bin:/usr/sbin:/sbin
D=/Users/admin/Data
for p in /opt /Applications /Library /usr/local /System /Users/Shared /private/var /Users/admin/Library /Users/admin/actions-runner /Users/admin/.cache; do tmutil addexclusion -p "$p" 2>/dev/null; done
for p in /Users/admin/*  /Users/admin/.[a-zA-Z]*; do [ "$p" = "$D" ] || tmutil addexclusion -p "$p" 2>/dev/null; done
mkdir -p $D/vm $D/keep/deep/er
for i in 1 2 3 4; do
  [ $i -ne 3 ] && dd if=/dev/urandom of=$D/vm/vm.hds bs=1m count=24 2>/dev/null
  echo "gen $i" > $D/keep/changing.txt; date > $D/keep/deep/er/file$i.txt
  dd if=/dev/urandom of=$D/keep/blob$i.bin bs=64k count=3 2>/dev/null; chown -R admin $D; sync
  tmutil startbackup --block > /tmp/tmb$i.log 2>&1; echo "backup $i rc=$?"; tail -2 /tmp/tmb$i.log
  sleep 3
done
tmutil listbackups; diskutil apfs listSnapshots /Volumes/TMDEST | grep -E "Name|XID"; df -h /Volumes/TMDEST | tail -1
