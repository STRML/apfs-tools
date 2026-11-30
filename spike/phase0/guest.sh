#!/bin/bash
# Runs INSIDE a disposable macOS guest, as root. Never run on a machine you care about.
# usage: guest.sh <image-dir> <results-dir>
# Images: <fixture>__<case>.raw plus the unedited control <fixture>__noop.raw.
# A pass needs fsck exit 0, no warnings, and every snapshot actually checked.
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
IMG="$1"; OUT="$2"; mkdir -p "$OUT"
MNT=/tmp/spikemnt; LIVE=/tmp/spikelive; mkdir -p "$MNT" "$LIVE"
FSCK=/sbin/fsck_apfs; [ -x "$FSCK" ] || FSCK=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs

attach() { # sets CONT (container disk) and VOL (volume disk)
  hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$1" > "$OUT/attach.txt" 2>&1 || return 1
  WHOLE=$(awk 'NR==1{print $1}' "$OUT/attach.txt")
  CONT=$(awk '/EF57347C/{print $1}' "$OUT/attach.txt" | head -1)
  VOL=$(awk '/41504653/{print $1}' "$OUT/attach.txt" | head -1)
  [ -n "$CONT" ] && [ -n "$VOL" ]
}
live() { mount_apfs -o "$1",nobrowse "$VOL" "$LIVE" || { echo "FAIL mount live $1"; return 1; }; }
dead() { umount "$LIVE" 2>/dev/null || diskutil unmount force "$LIVE" >/dev/null; }
detach() { dead; hdiutil detach "$WHOLE" -force >/dev/null 2>&1; }

snaps() { diskutil apfs listSnapshots "$LIVE" 2>/dev/null | sed -n 's/.*Name: *\(com[^ ]*\).*/\1/p'; }

fsck() { # $1 label, $2 expected snapshot count
  "$FSCK" -n "/dev/r${CONT#/dev/}" > "$OUT/$1.fsck" 2>&1; rc=$?
  seen=$(grep -cE 'Checking snapshot [0-9]+ of' "$OUT/$1.fsck")
  bad=$(grep -ciE 'warning|error|invalid|corrupt|overalloc|underalloc' "$OUT/$1.fsck")
  [ $rc -eq 0 ] && [ "$bad" -eq 0 ] && [ "$seen" -eq "$2" ] && echo "PASS fsck $1 ($seen snapshots)" && return 0
  echo "FAIL fsck $1 rc=$rc warnings=$bad snapshots=$seen/$2"; return 1
}

hashes() { # writes "<snapshot-index> <sha> <path>" for every mounted snapshot
  i=0; live rdonly || return 1; list=$(snaps); dead
  for s in $list; do
    i=$((i+1))
    mount_apfs -o rdonly,nobrowse -s "$s" "$VOL" "$MNT" || { echo "FAIL mount $s"; return 1; }
    ( cd "$MNT" && find . -type f -print0 | sort -z | xargs -0 shasum -a 256 ) | sed "s/^/$i /"
    umount "$MNT"
  done
}

for f in "$IMG"/*__noop.raw "$IMG"/*.raw; do
  case "$f" in *__noop.raw) [ -f "$OUT/$(basename "$f" .raw).hash" ] && continue;; esac
  [ -n "$ONLY" ] && case "$f" in *$ONLY*) ;; *) continue;; esac
  base=$(basename "$f" .raw); fixture=${base%%__*}; kase=${base#*__}
  echo "== $base"; sync
  cp "$f" "/tmp/$base.raw"
  attach "/tmp/$base.raw" || { echo "FAIL attach $base"; continue; }
  live rdonly; n=$(snaps | grep -c .); dead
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
      live rw || break
      if [ $order = oldest ]; then s=$(snaps | head -1); else s=$(snaps | tail -1); fi
      diskutil apfs deleteSnapshot "$VOL" -name "$s" > "$OUT/$base.$order.del" 2>&1 || { echo "FAIL deleteSnapshot $s: $(tail -1 "$OUT/$base.$order.del")"; break; }
      left=$((left-1)); sleep 5; dead
      try=0
      while :; do
        r=$(fsck "$base.$order.$left" "$left") && break
        try=$((try+1)); [ $try -ge 2 ] && break
        live rw; sleep 15; dead
      done
      echo "$r (waits: $try)"
    done
    detach
  done
done
ls /Library/Logs/DiagnosticReports 2>/dev/null | grep -i panic && echo "FAIL panic log present"
echo DONE
