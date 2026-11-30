export PATH=/usr/bin:/bin:/usr/sbin:/sbin
# usage: hashall.sh <outfile>; hashes every snapshot of TMDEST from a live read-only mount
M=/tmp/ins; mkdir -p $M; : > "$1"
VOL=$(diskutil list | awk '/TMDEST/{print $NF; exit}'); diskutil mount $VOL >/dev/null 2>&1
MP=$(mount | awk -v v=/dev/$VOL '$1==v{print $3; exit}')
LIST=$(diskutil apfs listSnapshots "$MP" | sed -n 's/.*Name: *\(com[^ ]*\).*/\1/p')
for s in $LIST; do
  ok=0; for t in 1 2 3 4 5 6; do mount_apfs -o rdonly,nobrowse -s $s /dev/$VOL $M 2>/dev/null && ok=1 && break; sleep 5; done
  [ $ok = 1 ] || { echo "MOUNTFAIL $s" >> "$1"; continue; }
  ( cd $M && find . -type f ! -path './.Spotlight*' ! -path './.fseventsd*' -print0 | xargs -0 shasum ) | sed "s/^/$s /" | sort >> "$1"
  umount $M
done
wc -l "$1"
