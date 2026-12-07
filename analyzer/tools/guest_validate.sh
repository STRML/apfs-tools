#!/bin/bash
# Runs INSIDE a disposable macOS Tart guest as root to create real Time Machine APFS fixtures
# and run the full validation gauntlet (fsck_apfs, SHA-256, 100% fill, restore, new backups,
# snapshot thinning in multiple orders).
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin

FSCK=/sbin/fsck_apfs
[ -x "$FSCK" ] || FSCK=/System/Library/Filesystems/apfs.fs/Contents/Resources/fsck_apfs

attach_raw() {
  local raw="$1"
  local out
  out=$(hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$raw")
  WHOLE=$(echo "$out" | awk 'NR==1{print $1}')
  # Synthesized APFS container & volume
  sleep 2
  PART=$(echo "$out" | awk '/EF57347C|Apple_APFS/{print $1; exit}')
  if [ -n "$PART" ]; then
    CONT=$(diskutil apfs list | awk -v p="$(basename "$PART")" '/Container disk/{for(i=1;i<=NF;i++) if($i ~ /^disk[0-9]+$/) c=$i} $0 ~ p {print "/dev/" c; exit}')
    [ -n "$CONT" ] || CONT="$PART"
  else
    CONT="$WHOLE"
  fi
  VOL=$(diskutil list "$CONT" | awk '/APFS Volume/{print "/dev/" $NF; exit}')
}

hash_tm() {
  local vol="$1" out="$2"
  rm -f "$out"
  mkdir -p /tmp/snapmnt
  local snaps
  snaps=$(diskutil apfs listSnapshots "$vol" | awk '/Name:/{print $2}' | sort)
  for s in $snaps; do
    umount -f /tmp/snapmnt >/dev/null 2>&1 || true
    if ! mount_apfs -o rdonly,nobrowse -s "$s" "$vol" /tmp/snapmnt 2>/dev/null; then
      echo "$s MOUNTFAIL" >> "$out"
      continue
    fi
    (cd /tmp/snapmnt && find . -type f -path '*/Data/Users/admin/Data/*' | sort | while read -r f; do
      h=$(shasum -a 256 "$f" | awk '{print $1}')
      echo "$s $h $f"
    done) >> "$out"
    umount -f /tmp/snapmnt >/dev/null 2>&1 || true
  done
}

cmd="${1:-}"
case "$cmd" in
  make-tm)
    SH="$2"
    LOCAL=/tmp/tm_base.raw
    rm -f "$LOCAL" "$SH/tm_base.raw" "$SH/tm_base.hash"
    mkfile 512m "$LOCAL"
    WHOLE=$(hdiutil attach -nomount -imagekey diskimage-class=CRawDiskImage "$LOCAL" | awk 'NR==1{print $1}')
    diskutil eraseDisk "Case-sensitive APFS" TMDEST GPT "$WHOLE" >/dev/null
    sleep 2
    VOL=$(diskutil list | awk '/TMDEST/{print "/dev/" $NF; exit}')
    echo "Formatted TM dest: $VOL (whole $WHOLE)"
    tmutil setdestination -p /Volumes/TMDEST >/dev/null

    D=/Users/admin/Data
    rm -rf "$D"
    for p in /opt /Applications /Library /usr/local /System /Users/Shared /private/var /Users/admin/Library /Users/admin/actions-runner /Users/admin/.cache; do
      tmutil addexclusion -p "$p" 2>/dev/null || true
    done
    for p in /Users/admin/* /Users/admin/.[a-zA-Z]*; do
      [ -e "$p" ] || continue
      [ "$p" = "$D" ] || tmutil addexclusion -p "$p" 2>/dev/null || true
    done

    mkdir -p "$D/vm" "$D/.tart/cache/base" "$D/.tart/vms/dev" "$D/keep/deep/er"
    dd if=/dev/urandom of="$D/.tart/cache/base/disk.img" bs=1m count=16 2>/dev/null
    cp -c "$D/.tart/cache/base/disk.img" "$D/.tart/vms/dev/disk.img"
    printf '{"arch":"arm64","cpu":4}\n' > "$D/.tart/vms/dev/config.json"
    ln -s ../../cache/base/disk.img "$D/.tart/vms/dev/base.link"
    xattr -w com.example.tart "tart-vm-meta" "$D/.tart/vms/dev/config.json"

    for i in 1 2 3 4; do
      if [ "$i" -ne 3 ]; then
        dd if=/dev/urandom of="$D/vm/vm.hds" bs=1m count=16 2>/dev/null
      fi
      if [ "$i" -eq 2 ] || [ "$i" -eq 4 ]; then
        dd if=/dev/urandom of="$D/.tart/vms/dev/disk.img" bs=1m count=4 seek=2 conv=notrunc 2>/dev/null
      fi
      echo "gen $i" > "$D/keep/changing.txt"
      date > "$D/keep/deep/er/file$i.txt"
      dd if=/dev/urandom of="$D/keep/blob$i.bin" bs=64k count=3 2>/dev/null
      chown -R admin "$D"
      sync
      tmutil startbackup --block > "$SH/mkbackup$i.log" 2>&1
      echo "backup $i done"
      sleep 2
    done

    tmutil listbackups
    diskutil apfs listSnapshots /Volumes/TMDEST | grep -E "Name|XID"
    hash_tm "$VOL" "$SH/tm_base.hash"
    echo "Baseline hashed $(wc -l < "$SH/tm_base.hash") entries"

    hdiutil detach -force "$WHOLE" >/dev/null
    sleep 2
    cp "$LOCAL" "$SH/tm_base.raw"
    echo "READY: $SH/tm_base.raw ($(ls -lh "$SH/tm_base.raw" | awk '{print $5}'))"
    ;;

  verify-tm)
    SH="$2"
    RAW="$3"
    LABEL="$4"
    GONE_RE="$5"
    FAILS=0
    fail() { FAILS=$((FAILS+1)); echo "  ASSERT FAILED: $1"; }

    LOCAL="/tmp/verify_${LABEL}.raw"
    cp "$RAW" "$LOCAL"
    attach_raw "$LOCAL"
    echo "Attached: WHOLE=$WHOLE CONT=$CONT VOL=$VOL"

    run_fsck() {
      local tag="$1"
      diskutil unmount force "$VOL" >/dev/null 2>&1 || true
      sleep 1
      local rc=0
      "$FSCK" -n "/dev/r$(basename "$CONT")" > "$SH/$LABEL.$tag.fsck" 2>&1 || rc=$?
      local snaps probs
      snaps=$(grep -c 'Checking snapshot' "$SH/$LABEL.$tag.fsck" || true)
      probs=$(grep -ciE 'warning|error|invalid|corrupt|overalloc|underalloc' "$SH/$LABEL.$tag.fsck" || true)
      echo "fsck $tag: rc=$rc snapshots=$snaps problems=$probs"
      if [ "$rc" -ne 0 ] || [ "$probs" -ne 0 ]; then
        cat "$SH/$LABEL.$tag.fsck"
        fail "fsck $tag"
      fi
      diskutil mount "$VOL" >/dev/null
    }

    cmp_survivors() {
      local hfile="$1" tag="$2"
      local n=0
      for s in $(awk '{print $1}' "$hfile" | sort -u); do
        grep "^$s " "$SH/$LABEL.edited.hash" > /tmp/a || true
        [ -s /tmp/a ] || continue
        n=$((n+1))
        grep "^$s " "$hfile" | diff -q /tmp/a - >/dev/null || fail "$tag: snapshot $s changed"
      done
      echo "$tag: $n original backups identical"
    }

    tmutil disable || true
    run_fsck 0-edited
    hash_tm "$VOL" "$SH/$LABEL.edited.hash"

    gone=$(diff "$SH/tm_base.hash" "$SH/$LABEL.edited.hash" | grep -c '^<' || true)
    added=$(diff "$SH/tm_base.hash" "$SH/$LABEL.edited.hash" | grep -c '^>' || true)
    unexpected=$(diff "$SH/tm_base.hash" "$SH/$LABEL.edited.hash" | grep '^[<>]' | grep -Ev "$GONE_RE" | wc -l | tr -d ' ')
    echo "vs baseline: gone=$gone added=$added unexpected=$unexpected"
    [ "$gone" -gt 0 ] && [ "$added" -eq 0 ] && [ "$unexpected" -eq 0 ] && ! grep -q MOUNTFAIL "$SH/$LABEL.edited.hash" || fail "post-edit diff mismatch"

    # Fill entire container free space while all 4 edited snapshots exist, then re-hash!
    diskutil apfs addVolume "$(basename "$CONT")" APFS FILL >/dev/null
    sleep 2
    dd if=/dev/urandom of=/Volumes/FILL/fill.bin bs=1m 2>/dev/null || true
    sync
    left=$(df -k /Volumes/FILL | tail -1 | awk '{print $4}')
    echo "fill test: wrote $(du -sh /Volumes/FILL/fill.bin | awk '{print $1}'), ${left} KiB free"
    [ "${left:-999999999}" -lt 65536 ] || fail "container did not fill"
    hash_tm "$VOL" "$SH/$LABEL.filled.hash"
    cmp_survivors "$SH/$LABEL.filled.hash" after-fill
    diskutil apfs deleteVolume FILL >/dev/null || fail "deleteVolume FILL"
    run_fsck 1-after-fill

    # Restore a surviving file from an old edited snapshot via tmutil restore.
    tmutil setdestination -p /Volumes/TMDEST >/dev/null
    B=$(tmutil listbackups -m | sort | sed -n 2p)
    F=$(find "$B" -path '*Data/keep/blob2.bin' 2>/dev/null | head -1)
    rm -f "/tmp/restored.$LABEL"
    tmutil restore "$F" "/tmp/restored.$LABEL" >/tmp/restore.log 2>&1 || fail "tmutil restore"
    got_h=$(shasum -a 256 "/tmp/restored.$LABEL" | awk '{print $1}')
    want_h=$(grep 'Data/keep/blob2.bin' "$SH/tm_base.hash" | head -1 | awk '{print $2}')
    echo "tmutil restore: got=${got_h:0:12} want=${want_h:0:12}"
    [ "$got_h" = "$want_h" ] || fail "restore SHA-256 mismatch"

    # Run a fresh incremental Time Machine backup on top of the pruned volume!
    D=/Users/admin/Data
    echo "after prune" > "$D/keep/changing.txt"
    dd if=/dev/urandom of="$D/keep/blob9.bin" bs=64k count=3 2>/dev/null
    chown -R admin "$D"
    tmutil startbackup --block > "$SH/$LABEL.backup1.log" 2>&1 || fail "incremental backup"
    run_fsck 2-after-backup

    # Thin middle snapshot, then oldest snapshot, running fsck_apfs -n after EACH!
    MID=$(tmutil listbackups | sort | sed -n 2p | sed 's#.*/\(20[0-9-]*\).backup$#\1#')
    tmutil delete -d /Volumes/TMDEST -t "$MID" > "$SH/$LABEL.del_mid.log" 2>&1 || fail "thin middle $MID"
    sleep 10
    run_fsck 3-after-thin-mid

    OLD=$(tmutil listbackups | sort | sed -n 1p | sed 's#.*/\(20[0-9-]*\).backup$#\1#')
    tmutil delete -d /Volumes/TMDEST -t "$OLD" > "$SH/$LABEL.del_old.log" 2>&1 || fail "thin oldest $OLD"
    sleep 10
    run_fsck 4-after-thin-old

    hash_tm "/dev/$VOL" "$SH/$LABEL.final.hash" 2>/dev/null || hash_tm "$VOL" "$SH/$LABEL.final.hash"
    cmp_survivors "$SH/$LABEL.final.hash" final-survivors

    hdiutil detach -force "$WHOLE" >/dev/null 2>&1 || true
    rm -f "$LOCAL"
    ls /Library/Logs/DiagnosticReports 2>/dev/null | grep -i panic && fail "kernel panic log present" || true
    if [ "$FAILS" -eq 0 ]; then
      echo "=== GATE PASS $LABEL ==="
    else
      echo "=== GATE FAIL $LABEL ($FAILS failures) ==="
      exit 1
    fi
    ;;

  test-16tb)
    SH="$2"
    SPARSE=/tmp/sparse16t.sparseimage
    rm -f "$SPARSE"
    hdiutil create -size 16t -type SPARSE -fs "Case-sensitive APFS" -volname BIG16T -layout NONE -ov "$SPARSE" >/dev/null
    OUT=$(hdiutil attach -nobrowse "$SPARSE")
    CONT=$(echo "$OUT" | awk '/Apple_APFS|disk[0-9]/{print $1; exit}')
    sleep 2
    APFS_CONT=$(diskutil apfs list | awk -v p="$(basename "$CONT")" '/Container disk/{for(i=1;i<=NF;i++) if($i ~ /^disk[0-9]+$/) c=$i} $0 ~ p {print "/dev/" c; exit}')
    [ -n "$APFS_CONT" ] || APFS_CONT="$CONT"
    VOL=$(diskutil list "$APFS_CONT" | awk '/BIG16T/{print "/dev/" $NF; exit}')
    echo "16TB created: CONT=$CONT APFS_CONT=$APFS_CONT VOL=$VOL"

    mkdir -p /Volumes/BIG16T/.tart/cache/base /Volumes/BIG16T/.tart/vms/dev /Volumes/BIG16T/keep
    dd if=/dev/urandom of=/Volumes/BIG16T/.tart/cache/base/disk.img bs=1m count=8 2>/dev/null
    cp -c /Volumes/BIG16T/.tart/cache/base/disk.img /Volumes/BIG16T/.tart/vms/dev/disk.img
    echo "precious-16tb" > /Volumes/BIG16T/keep/ok.txt
    sync
    python3 -c '
import ctypes, os
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
fd = os.open("/Volumes/BIG16T", os.O_RDONLY)
assert libc.fs_snapshot_create(fd, b"snap1", 0) == 0
os.close(fd)
'
    dd if=/dev/urandom of=/Volumes/BIG16T/.tart/vms/dev/disk.img bs=1m count=2 seek=1 conv=notrunc 2>/dev/null
    sync
    python3 -c '
import ctypes, os
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
fd = os.open("/Volumes/BIG16T", os.O_RDONLY)
assert libc.fs_snapshot_create(fd, b"snap2", 0) == 0
os.close(fd)
'
    diskutil unmount force "$VOL" >/dev/null
    sleep 1
    RAWDEV="/dev/r$(basename "$CONT")"
    echo "Running apfs-prune plan on 16 TB CAB container $RAWDEV..."
    PLAN_JSON=$("$SH/apfs-prune" plan "$RAWDEV" --recursive --image-offset 0 /.tart --json)
    echo "$PLAN_JSON"
    DIGEST=$(echo "$PLAN_JSON" | python3 -c 'import sys,json; d=json.load(sys.stdin); assert d["admitted"], d; print(d["digest"])')
    echo "Committing prune on 16 TB CAB container (digest=$DIGEST)..."
    "$SH/apfs-prune" commit "$RAWDEV" --recursive /.tart --plan "$DIGEST" --commit --json

    # Re-attach fresh so kernel reads the new checkpoint cleanly.
    hdiutil detach -force "$CONT" >/dev/null
    sleep 2
    OUT=$(hdiutil attach -nomount "$SPARSE")
    CONT=$(echo "$OUT" | awk 'NR==1{print $1}')
    sleep 2
    APFS_CONT=$(diskutil apfs list | awk -v p="$(basename "$CONT")" '/Container disk/{for(i=1;i<=NF;i++) if($i ~ /^disk[0-9]+$/) c=$i} $0 ~ p {print "/dev/" c; exit}')
    [ -n "$APFS_CONT" ] || APFS_CONT="$CONT"
    VOL=$(diskutil list "$APFS_CONT" | awk '/BIG16T/{print "/dev/" $NF; exit}')

    "$FSCK" -n "/dev/r$(basename "$APFS_CONT")" > "$SH/16tb.0.fsck" 2>&1
    rc=$?
    probs=$(grep -ciE 'warning|error|invalid|corrupt|overalloc|underalloc' "$SH/16tb.0.fsck" || true)
    echo "16TB fsck after prune: rc=$rc problems=$probs"
    if [ "$rc" -ne 0 ] || [ "$probs" -ne 0 ]; then
      cat "$SH/16tb.0.fsck"
      exit 1
    fi

    diskutil mount "$VOL" >/dev/null
    [ ! -e /Volumes/BIG16T/.tart ]
    [ "$(cat /Volumes/BIG16T/keep/ok.txt)" = "precious-16tb" ]
    for s in snap1 snap2; do
      diskutil apfs deleteSnapshot "$VOL" -name "$s" >/dev/null
    done
    sleep 5
    diskutil unmount force "$VOL" >/dev/null
    "$FSCK" -n "/dev/r$(basename "$APFS_CONT")" > "$SH/16tb.1.fsck" 2>&1
    rc2=$?
    probs2=$(grep -ciE 'warning|error|invalid|corrupt|overalloc|underalloc' "$SH/16tb.1.fsck" || true)
    echo "16TB fsck after deleting all snapshots: rc=$rc2 problems=$probs2"
    hdiutil detach -force "$CONT" >/dev/null 2>&1 || true
    rm -f "$SPARSE"
    if [ "$rc2" -ne 0 ] || [ "$probs2" -ne 0 ]; then
      cat "$SH/16tb.1.fsck"
      exit 1
    fi
    echo "=== 16TB CAB GATE PASS ==="
    ;;

  *)
    echo "usage: $0 make-tm|verify-tm|test-16tb ..." >&2
    exit 2
    ;;
esac
