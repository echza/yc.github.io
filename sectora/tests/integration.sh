#!/bin/bash
# End-to-end tests on loop devices. Needs root. Usage: integration.sh [section...]
# Sections are independent, so they can run in parallel.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${BIN:-$PWD/target/debug/sectora}
W=$(mktemp -d "${TMPDIR:-/var/tmp}/sectora-it.XXXXXX")
export SECTORA_CONFIG_DIR=$W/conf SECTORA_STATE_DIR=$W/state SECTORA_WORK_DIR=$W SECTORA_SHOW_LOOP=1
declare -A LOOPS # attached by this section; released ones may belong to another by now
cleanup() {
  set +e
  [ -n "${BG:-}" ] && kill "$BG" 2>/dev/null; wait 2>/dev/null
  grep -o " $W[^ ]*" /proc/mounts | sort -r | xargs -r umount 2>/dev/null
  for l in "${!LOOPS[@]}"; do partx -d "$l" 2>/dev/null; losetup -d "$l" 2>/dev/null; done
  rm -rf --one-file-system "$W"
}
trap cleanup EXIT
ok() { echo "  ok: $*"; }
die() { echo "  FAIL: $*"; exit 1; }
S() { "$BIN" "$@"; }
attach() { # FILE, sets L
  L=$(losetup -fP --show "$1"); LOOPS[$L]=1
  [ $# -eq 1 ] || return 0
  # Some kernels are built without partition table support; partx adds the nodes then.
  [ -b "${L}p1" ] || partx -a "$L"
  for _ in $(seq 20); do [ -b "${L}p1" ] && break; sleep .1; done
}
detach() { partx -d "$1" 2>/dev/null || true; unset "LOOPS[$1]"; losetup -d "$1"; }
fill() { # random content including a deleted file
  local i
  mkdir -p "$1/docs/deep"
  head -c 9000000 /dev/urandom > "$1/docs/big.bin"
  head -c 5000000 /dev/urandom > "$1/deleted.bin"
  for i in $(seq 60); do echo "file $i" > "$1/docs/deep/f$i.txt"; done
  sync "$1"/*; rm "$1/deleted.bin"
}
sums() { (cd "$1" && find . -type f ! -path './lost+found*' -print0 | sort -z | xargs -0 sha256sum | sha256sum); }
# FAT goes through mtools, so that the kernel does not need a vfat driver.
fat_fill() { mkdir "$W/f"; fill "$W/f"; mcopy -s -i "$1" "$W/f/docs" ::; sums "$W/f"; rm -r "$W/f"; }
fat_sums() { mkdir "$W/f"; mcopy -s -n -i "$1" ::docs "$W/f/"; sums "$W/f"; rm -r "$W/f"; }
mk_disk() { # FILE: GPT with fat, ext4, ntfs, xfs, btrfs, swap
  truncate -s 1600M "$1"
  sfdisk -q "$1" <<X
label: gpt
size=64M, type=U, name="EFI System"
size=300M, type=L, name="root"
size=200M, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="win"
size=320M, type=L
size=300M, type=L
size=64M, type=S
size=200M, type=L, name="data"
X
  head -c 440 /dev/urandom | dd of="$1" conv=notrunc status=none
  attach "$1"
  mkfs.vfat -F32 -n ESP "${L}p1" >/dev/null; mkfs.ext4 -qL root "${L}p2"; mkntfs -qFL win "${L}p3" >/dev/null 2>&1
  mkfs.xfs -qL xdata "${L}p4"; mkfs.btrfs -qL bdata "${L}p5"; mkswap -L swp "${L}p6" >/dev/null; mkfs.ext4 -q -b 1024 -L data "${L}p7"
  mkdir -p "$W/m"
  fat_fill "${L}p1" > "$W/sum1"
  for i in 2 3 4 5 7; do mount "${L}p$i" "$W/m"; fill "$W/m"; sums "$W/m" > "$W/sum$i"; umount "$W/m"; done
  detach "$L"
}
check_disk() { # FILE: every filesystem is consistent and holds the same files
  attach "$1"
  fsck.vfat -n "${L}p1" >/dev/null || die "fsck vfat"
  e2fsck -fn "${L}p2" >/dev/null 2>&1 || die "e2fsck p2"
  ntfsresize -f -i "${L}p3" >/dev/null 2>&1 || die "ntfs check"
  xfs_repair -n "${L}p4" >/dev/null 2>&1 || die "xfs_repair"
  btrfs check --readonly "${L}p5" >"$W/btrfs" 2>&1 || die "btrfs check: $(cat "$W/btrfs"; dmesg | tail -5)"
  [ "$(blkid -p -o value -s LABEL "${L}p6")" = swp ] || die "swap label"
  e2fsck -fn "${L}p7" >/dev/null 2>&1 || die "e2fsck p7"
  [ "$(fat_sums "${L}p1")" = "$(cat "$W/sum1")" ] || die "FAT contents differ"
  for i in 2 3 4 5 7; do
    mount -o ro "${L}p$i" "$W/m"; [ "$(sums "$W/m")" = "$(cat "$W/sum$i")" ] || die "contents of partition $i differ"
    SIZE[$i]=$(df --output=size -m "$W/m" | tail -1 | tr -d ' ')
    umount "$W/m"
  done
  sfdisk --verify "$1" >/dev/null 2>&1 || die "partition table"
  detach "$L"
}
declare -A SIZE

t_disk() {
  mk_disk "$W/src.img"
  S init "$W/v" --chunk 1M >/dev/null
  S backup-disk "$W/src.img" --vault "$W/v" --verify > "$W/out" 2> "$W/err"
  python3 - "$W/out" <<X || die "free space was copied"
import json,sys; d=json.load(open(sys.argv[1])); assert 54e6 < d["stored_size"] < 70e6, d
X
  ! grep -q "Copying all" "$W/err" || die "allocation map missing: $(cat "$W/err")"
  ok "image skips free and deleted data"
  S backup-disk "$W/src.img" --vault "$W/v" > "$W/out" 2>/dev/null
  python3 -c "import json;assert json.load(open('$W/out'))['stored_size']<3e6" || die "incremental too big"
  ok "incremental is small"
  truncate -s 1600M "$W/same.img"; S -y restore-disk "$W/v" latest "$W/same.img" >/dev/null 2>&1; check_disk "$W/same.img"
  cmp -n 440 "$W/src.img" "$W/same.img" || die "boot code"
  # The first usable sector is only a hint in the header; everything else must match.
  tab() { sfdisk -d "$1" | grep -v '^\(device\|first-lba\):' | sed 's/^.*img\([0-9]\)/\1/'; }
  [ "$(tab "$W/src.img")" = "$(tab "$W/same.img")" ] || die "table differs: $(diff <(tab "$W/src.img") <(tab "$W/same.img"))"
  ok "restore to the same size, identical partition table"
  S -y restore-disk "$W/v" latest "$W/same.img" --delta >/dev/null 2>&1; check_disk "$W/same.img"; ok "delta restore"
  cp "$W/v" "$W/v2" -r; S export "$W/v" latest "$W/x.qcow2" >/dev/null 2>&1; qemu-img check -q "$W/x.qcow2"; qemu-img convert -O raw "$W/x.qcow2" "$W/x.img"; check_disk "$W/x.img"; ok "qcow2 export"
}
t_resize() {
  mk_disk "$W/src.img"
  S init "$W/v" >/dev/null; S backup-disk "$W/src.img" --vault "$W/v" >/dev/null 2>&1
  truncate -s 3000M "$W/big.img"; S -y restore-disk "$W/v" latest "$W/big.img" --fit proportional > /dev/null 2> "$W/err"; check_disk "$W/big.img"
  for i in 2 3 4 5 7; do [ "${SIZE[$i]}" -gt 340 ] || die "partition $i did not grow (${SIZE[$i]} MiB): $(cat "$W/err")"; done
  ok "restore to a larger disk grows ext4, ntfs, xfs, btrfs"
  truncate -s 1250M "$W/small.img"; S -y restore-disk "$W/v" latest "$W/small.img" >/dev/null 2>"$W/err" || die "$(cat "$W/err")"; check_disk "$W/small.img"
  [ "${SIZE[2]}" -lt 260 ] || die "ext4 did not shrink"
  ok "restore to a smaller disk shrinks ext4, ntfs, btrfs"
  truncate -s 700M "$W/tiny.img"; ! S -y restore-disk "$W/v" latest "$W/tiny.img" >/dev/null 2>"$W/err" || die "impossible restore accepted"
  [ "$(du -k "$W/tiny.img" | cut -f1)" = 0 ] || die "target touched before the check"
  ok "impossible restore refused before writing: $(tail -1 "$W/err")"
  truncate -s 2000M "$W/clone.img"; S -y clone "$W/src.img" "$W/clone.img" --fit last >/dev/null 2>&1; check_disk "$W/clone.img"
  [ "${SIZE[7]}" -gt 450 ] || die "clone did not extend"
  truncate -s 1250M "$W/clone2.img"; S -y clone "$W/src.img" "$W/clone2.img" >/dev/null 2>"$W/err" || die "$(cat "$W/err")"; check_disk "$W/clone2.img"
  ok "clone to larger and smaller disks"
  truncate -s 400M "$W/p.img"; S -y restore-partition "$W/v" latest 2 "$W/p.img" --fit last >/dev/null 2>&1; e2fsck -fn "$W/p.img" >/dev/null 2>&1 || die "single partition"
  ok "single partition into a larger volume"
}
t_mbr() {
  truncate -s 600M "$W/s.img"
  printf 'label: dos\nstart=2048,size=100M,type=83,bootable\nsize=200M,type=7\ntype=5\nsize=100M,type=83\nsize=100M,type=83\n' | sfdisk -q "$W/s.img"
  head -c 440 /dev/urandom | dd of="$W/s.img" conv=notrunc status=none; head -c 30000 /dev/urandom | dd of="$W/s.img" bs=512 seek=1 conv=notrunc status=none
  attach "$W/s.img"; mkfs.ext4 -q "${L}p1"; mkntfs -qf "${L}p2" >/dev/null 2>&1; mkfs.ext4 -q "${L}p5"; mkfs.xfs -qf "${L}p6" 2>/dev/null || mkfs.ext4 -q "${L}p6"
  mkdir -p "$W/m"; for i in 1 2 5 6; do mount "${L}p$i" "$W/m"; fill "$W/m"; sums "$W/m" > "$W/s$i"; umount "$W/m"; done; detach "$L"
  S init "$W/v" >/dev/null; S backup-disk "$W/s.img" --vault "$W/v" >/dev/null 2>&1
  truncate -s 700M "$W/t.img"; S -y restore-disk "$W/v" latest "$W/t.img" >/dev/null 2>"$W/err" || die "$(cat "$W/err")"
  cmp -n 31000 "$W/s.img" "$W/t.img" || die "MBR and boot gap differ"
  attach "$W/t.img"; for i in 1 2 5 6; do mount -o ro "${L}p$i" "$W/m"; [ "$(sums "$W/m")" = "$(cat "$W/s$i")" ] || die "partition $i"; umount "$W/m"; done
  ok "MBR disk with logical partitions and boot loader gap"
}
t_live() {
  truncate -s 400M "$W/l.img"; printf 'label: gpt\nsize=380M\n' | sfdisk -q "$W/l.img"; attach "$W/l.img"; D=$L
  mkfs.ext4 -q "${D}p1"; mkdir -p "$W/m" "$W/r"; mount "${D}p1" "$W/m"; fill "$W/m"
  # Writer keeps a pair of files in lock step; any consistent image holds at most one step of difference.
  ( i=0; while :; do i=$((i+1)); echo $i > "$W/m/a"; sync "$W/m/a"; echo $i > "$W/m/b"; sync "$W/m/b"; head -c 200000 /dev/urandom > "$W/m/n$((i%50))"; done ) & BG=$!
  S init "$W/v" >/dev/null
  S backup-disk "$D" --vault "$W/v" >/dev/null 2>"$W/err" || die "$(cat "$W/err")"
  grep -q Freezing "$W/err" || die "no freeze"; a1=$(cat "$W/m/a"); sleep 1; [ "$(cat "$W/m/a")" -gt "$a1" ] || die "still frozen"
  kill $BG; wait $BG 2>/dev/null || true; BG=
  truncate -s 400M "$W/t.img"; S -y restore-disk "$W/v" latest "$W/t.img" >/dev/null 2>&1; attach "$W/t.img"
  e2fsck -fn "${L}p1" >/dev/null 2>&1 || die "live image is inconsistent"
  mount -o ro "${L}p1" "$W/r"; d=$(( $(cat "$W/r/a" || echo 0) - $(cat "$W/r/b" || echo 0) )); [ "$d" -ge -1 ] && [ "$d" -le 1 ] || die "torn state $d"
  ok "hot image of a busy mounted ext4 is clean"
  ! S backup-disk "$D" --vault "$W/v" --live refuse >/dev/null 2>&1 || die "refuse"
  ! S -y restore-disk "$W/v" latest "$D" >/dev/null 2>"$W/err" || die "overwrote a mounted disk"
  ok "mounted target refused: $(tail -1 "$W/err")"
  mkdir "$W/m/v"; S init "$W/m/v" >/dev/null; ! S backup-disk "$D" --vault "$W/m/v" >/dev/null 2>"$W/err" || die "vault on source"
  touch "$W/m/still-writable"; ok "vault on the frozen filesystem refused"
}
t_mount() {
  mk_disk "$W/src.img"
  export SECTORA_PASSWORD=geheim; S init "$W/v" --encrypt >/dev/null; S backup-disk "$W/src.img" --vault "$W/v" >/dev/null 2>&1
  SECTORA_PASSWORD=x; ! S versions "$W/v" >/dev/null 2>&1 || die "wrong password accepted"; SECTORA_PASSWORD=geheim
  mkdir "$W/b"; "$BIN" mount "$W/v" latest "$W/b" 2>"$W/err" & BG=$!
  for i in $(seq 100); do grep -q Mounted: "$W/err" && break; sleep .1; done
  [ "$(sums "$W/b/2 root")" = "$(cat "$W/sum2")" ] || die "$(cat "$W/err"; ls "$W/b")"
  [ "$(sums "$W/b/3 ntfs")" = "$(cat "$W/sum3")" ] || die "ntfs view"; [ "$(sums "$W/b/4 xdata")" = "$(cat "$W/sum4")" ] || die "xfs view"
  kill -INT $BG; wait $BG || die "mount exit"; BG=; [ -z "$(ls "$W/b")" ] || die "left mounted"
  ok "browse an encrypted disk image"
  S backup-files "$W/conf" "$PWD/core" --vault "$W/v" >/dev/null 2>&1 || mkdir -p "$W/conf"
  S backup-files "$PWD/core" --vault "$W/v" >/dev/null 2>&1; "$BIN" mount "$W/v" latest "$W/b" 2>"$W/err" & BG=$!
  for i in $(seq 100); do grep -q Mounted: "$W/err" && break; sleep .1; done
  diff -r "$PWD/core" "$W/b$PWD/core" || die "file view"; kill -INT $BG; wait $BG; BG=
  ok "browse a file backup"
}
t_tools() {
  mkdir "$W/d"; "$BIN" guard "$W/d" --threshold 4 2>"$W/err" & BG=$!; sleep 1
  cat > "$W/evil.py" <<X
import os,time
for i in range(40):
    open("$W/d/f%d.docx"%i,"wb").write(os.urandom(20000)); time.sleep(.05)
X
  python3 "$W/evil.py" & E=$!; sleep 3; n=$(ls "$W/d" | grep -c '^f'); [ "$n" -lt 30 ] || die "ransomware not stopped ($n)"; grep -q ransomware "$W/err" || die "no alert"
  [ "$(cut -d' ' -f3 /proc/$E/stat)" = T ] || die "not suspended"; kill -KILL $E; kill -INT $BG; wait $BG || true; BG=
  ok "ransomware guard suspended the process after $n files"
  if S init "$W/g" --guard >/dev/null 2>"$W/err"; then
    S backup-files "$PWD/core" --vault "$W/g" >/dev/null 2>&1; ! find "$W/g/packs" "$W/g/versions" -type f -exec rm -f {} + 2>/dev/null || die "not protected"
    S backup-files "$PWD/core" --vault "$W/g" --mode full >/dev/null 2>&1; S prune "$W/g" --keep-last 1 >/dev/null 2>&1; S verify "$W/g" >/dev/null 2>&1 || die "guarded prune"
    S protect "$W/g" off >/dev/null; ok "immutable vault survives rm, prunes normally"
  else echo "  skip: immutable flag ($(cat "$W/err"))"; fi
  truncate -s 20M "$W/w.img"; echo secret | dd of="$W/w.img" conv=notrunc status=none; S -y wipe "$W/w.img" --method dod --verify >/dev/null 2>&1; ! grep -q secret "$W/w.img" || die wipe; ok "wipe"
  local A C; truncate -s 200M "$W/a.img" "$W/b.img"; attach "$W/a.img" none; A=$L; attach "$W/b.img" none; C=$L
  mkfs.btrfs -qf -d raid0 -m raid1 "$A" "$C"; btrfs device scan "$A" "$C" >/dev/null 2>&1 || true; mkdir -p "$W/m"; mount "$A" "$W/m"; fill "$W/m"; sums "$W/m" > "$W/s1"
  for i in zero discard; do ! S -y wipe "$C" --method $i >/dev/null 2>&1 || die "$i erased a drive in use"; done
  umount "$W/m"; mount "$A" "$W/m"; sums "$W/m" | cmp -s - "$W/s1" || die "volume damaged"; umount "$W/m"
  S -y wipe "$C" --method discard >/dev/null 2>&1 || die "discard"; [ -z "$(blkid -p "$C")" ] || die "discard left data"; detach "$A"; detach "$C"; ok "drives of a mounted volume cannot be erased"
  mkdir "$W/units"; export SECTORA_UNIT_DIR=$W/units SECTORA_BIN=$BIN; S init "$W/jv" >/dev/null
  J='{"name":"t1","what":{"kind":"files","paths":["'$PWD/core'"],"exclude":[],"one_file_system":false},"vault":"'$W/jv'","when":{"kind":"calendar","expr":"*-*-* 02:00:00"},"mode":"incremental","full_every":2,"retention":{"keep_last":2},"verify":true,"pre":"echo $SECTORA_JOB > '$W/pre'","post":"echo $SECTORA_STATUS > '$W/post'","replicate":"'$W/copy'"}'
  S job save "$J" >/dev/null; systemd-analyze verify "$W/units/sectora-t1.timer" 2>&1 | grep -i sectora && die "unit"; for i in 1 2 3 4; do S job run t1 >/dev/null 2>"$W/err" || die "$(cat "$W/err")"; done
  [ "$(cat "$W/pre" "$W/post" | xargs)" = "t1 success" ] || die hooks; S versions "$W/copy" > "$W/out"; [ "$(grep -c files "$W/out")" = 2 ] || die "retention: $(cat "$W/out")"; grep -q full "$W/out" || die "chain"
  S -y job delete t1 >/dev/null; [ -z "$(ls "$W/units")" ] || die "unit left"; ok "plan: schedule, hooks, chain, retention, replication"
}
offsite() { # NAME, DESTINATION PREFIX, LOCAL FOLDER it leads to
  local d="$3"
  S replicate "$W/ov" "$2/new/copy" >/dev/null 2>"$W/err" || die "$1: $(cat "$W/err")"; S verify "$d/new/copy" >/dev/null 2>&1 || die "$1: copy is damaged"
  touch "$d/new/copy/packs/stale"; S replicate "$W/ov" "$2/new/copy" >/dev/null 2>"$W/err" || die "$1 again: $(cat "$W/err")"
  [ ! -e "$d/new/copy/packs/stale" ] || die "$1: extra file kept"
  mkdir -p "$d/mine"; echo precious > "$d/mine/file"
  ! S replicate "$W/ov" "$2/mine" >/dev/null 2>"$W/err" && grep -q "other files" "$W/err" || die "$1: foreign folder accepted: $(cat "$W/err")"
  ! S replicate "$W/ov2" "$2/new/copy" >/dev/null 2>"$W/err" && grep -q "different vault" "$W/err" || die "$1: foreign vault accepted: $(cat "$W/err")"
  [ "$(cat "$d/mine/file")" = precious ] || die "$1: foreign file lost"
  ok "off-site copy: $1"
}
t_offsite() {
  S init "$W/ov" >/dev/null; S init "$W/ov2" >/dev/null; S backup-files "$PWD/core" --vault "$W/ov" >/dev/null 2>&1
  mkdir "$W/o1" "$W/o2" "$W/o3"; offsite folder "$W/o1" "$W/o1"
  if command -v rclone >/dev/null; then
    export RCLONE_CONFIG_FAKE_TYPE=alias RCLONE_CONFIG_FAKE_REMOTE=$W/o2; offsite rclone rclone:fake: "$W/o2"
  else echo "  skip: rclone"; fi
  if [ -x /usr/sbin/sshd ] && command -v rsync >/dev/null; then
    local port=$((20000 + RANDOM % 20000)); mkdir -p /run/sshd
    ssh-keygen -qt ed25519 -N '' -f "$W/hk"; ssh-keygen -qt ed25519 -N '' -f "$W/uk"
    /usr/sbin/sshd -D -e -f /dev/null -p $port -h "$W/hk" -o ListenAddress=127.0.0.1 -o AuthorizedKeysFile="$W/uk.pub" -o StrictModes=no -o PidFile=none 2>"$W/sshd" & BG=$!
    export RSYNC_RSH="ssh -p $port -i $W/uk -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
    sleep 1; offsite ssh "ssh:127.0.0.1:$W/o3" "$W/o3"; kill $BG; wait $BG || true; BG=
    ! S replicate "$W/ov" "ssh:127.0.0.1:$W/o3/new/copy" >/dev/null 2>"$W/err" && grep -q "cannot reach" "$W/err" || die "offline server: $(cat "$W/err")"
  else echo "  skip: ssh"; fi
}
ALL="disk resize mbr live mount tools offsite"
if [ $# -eq 1 ]; then echo "[$1]"; "t_$1"; exit; fi
rc=0; pids=(); for s in ${@:-$ALL}; do "$0" "$s" > "$W/log.$s" 2>&1 & pids+=($!:$s); done
for p in "${pids[@]}"; do wait "${p%%:*}" || { rc=1; echo "FAILED: ${p#*:}"; }; cat "$W/log.${p#*:}"; done
exit $rc
