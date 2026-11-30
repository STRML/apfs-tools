#!/bin/bash
# Runs INSIDE a disposable macOS guest, as root. Never run on a machine you care about.
# usage: guest.sh <image-dir> <results-dir>
# Images: <fixture>__<case>.raw plus the unedited control <fixture>__noop.raw.
# A pass needs fsck exit 0, no warnings, and every snapshot actually checked.
IMG="$1"; OUT="$2"; mkdir -p "$OUT"
MNT=/tmp/spikemnt; mkdir -p "$MNT"

attach() { # sets CONT (container disk) and VOL (volume disk)
  hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" > "$OUT/attach.txt" 2>&1 || return 1
  WHOLE=$(awk 'NR==1{print $1}' "$OUT/attach.txt")
  CONT=$(awk '/EF57347C/{print $1}' "$OUT/attach.txt" | head -1)
  VOL=$(awk '/41504653/{print $1}' "$OUT/attach.txt" | head -1)
  [ -n "$CONT" ] && [ -n "$VOL" ]
}
detach() { hdiutil detach "$WHOLE" -force >/dev/null 2>&1; }

snaps() { diskutil apfs listSnapshots "$VOL" | awk '/Name:/{print $2}'; }

fsck() { # $1 label, $2 expected snapshot count
  fsck_apfs -n "/dev/r${CONT#/dev/}" > "$OUT/$1.fsck" 2>&1; rc=$?
  seen=$(grep -cE 'Checking snapshot [0-9]+ of' "$OUT/$1.fsck")
  bad=$(grep -ciE 'warning|error|invalid|corrupt|overalloc|underalloc' "$OUT/$1.fsck")
  [ $rc -eq 0 ] && [ "$bad" -eq 0 ] && [ "$seen" -eq "$2" ] && echo "PASS fsck $1 ($seen snapshots)" && return 0
  echo "FAIL fsck $1 rc=$rc warnings=$bad snapshots=$seen/$2"; return 1
}

hashes() { # writes "<snapshot-index> <sha> <path>" for every mounted snapshot
  i=0
  for s in $(snaps); do
    i=$((i+1))
    mount_apfs -o rdonly,nobrowse -s "$s" "$VOL" "$MNT" || { echo "FAIL mount $s"; return 1; }
    ( cd "$MNT" && find . -type f -print0 | sort -z | xargs -0 shasum -a 256 ) | sed "s/^/$i /"
    umount "$MNT"
  done
}

for f in "$IMG"/*.raw; do
  base=$(basename "$f" .raw); fixture=${base%%__*}; kase=${base#*__}
  echo "== $base"; sync
  cp "$f" "/tmp/$base.raw"
  attach "/tmp/$base.raw" || { echo "FAIL attach $base"; continue; }
  n=$(snaps | grep -c .)
  fsck "$base" "$n"
  hashes > "$OUT/$base.hash" 2>&1 || echo "FAIL hashes $base"
  if [ "$kase" != noop ] && [ -f "$OUT/${fixture}__noop.hash" ]; then
    diff "$OUT/${fixture}__noop.hash" "$OUT/$base.hash" > "$OUT/$base.diff"
    echo "INFO diff $base: gone=$(grep -c '^<' "$OUT/$base.diff") new=$(grep -c '^>' "$OUT/$base.diff")"
  fi
  detach
  for order in oldest newest; do
    cp "$f" "/tmp/$base.$order.raw"; attach "/tmp/$base.$order.raw" || { echo "FAIL attach $order"; continue; }
    left=$n
    while [ "$left" -gt 0 ]; do
      if [ $order = oldest ]; then s=$(snaps | head -1); else s=$(snaps | tail -1); fi
      diskutil apfs deleteSnapshot "$VOL" -name "$s" > "$OUT/$base.$order.del" 2>&1 || { echo "FAIL deleteSnapshot $s"; break; }
      left=$((left-1)); sleep 5
      fsck "$base.$order.$left" "$left"
    done
    detach
  done
done
ls /Library/Logs/DiagnosticReports 2>/dev/null | grep -i panic && echo "FAIL panic log present"
echo DONE
