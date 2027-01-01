#!/usr/bin/env bash
# Root-only block-device plumbing for the privileged tier of the
# data-safety suite (T-10.2.1, crates/duet-ops/tests/data_safety/privileged.rs).
#
# The tests themselves run unprivileged -- Duet is an unprivileged program
# writing to a filesystem somebody else mounted -- and call this script
# through `sudo -n` for the handful of operations that need root:
#
#   loop-up     <image> <mountpoint> <size-mb> [eager]
#       A small ext4 filesystem on a loop device, owned by the caller.
#       `eager`: inode tables and journal are written out by mkfs, not
#       lazily by the kernel after mounting (whose background writes would
#       otherwise land in the middle of a test).
#   loop-down   <mountpoint>
#   ext4-error  <mountpoint>
#       Makes the kernel count an error in that ext4 filesystem (loop-up,
#       flakey-up).
#   ntfs-up     <image> <mountpoint> <size-mb> [no-owner]
#       A small NTFS filesystem in an image file, mounted with ntfs-3g (a
#       FUSE driver) for the caller. Taken down with loop-down.
#       `no-owner`: without uid= and gid=, so that the kernel leaves
#       permissions to the driver and asks it less often.
#   ntfs-ignore-case-up <image> <mountpoint> <size-mb>
#       The same with lowntfs-3g, where case does not count.
#   fat-up      <image> <mountpoint> <size-mb> <vfat|exfat>
#       The same with the kernel's FAT or exFAT driver.
#
#   fat-again   <image> <mountpoint> <vfat|exfat>
#       Mount such an image again, or another one in its place.
#   drop-caches
#       Makes the kernel forget what it knows of files and folders nobody
#       has open: FAT and exFAT then give them other inode numbers.
#
#   flakey-up   <name> <image> <mountpoint> <size-mb>
#       The same, but through a device-mapper `flakey` target, so the
#       device can be made to fail.
#   flakey-up-extjournal <name> <image> <journal-image> <mountpoint> <size-mb>
#       The same, with the ext4 journal on a separate, healthy loop device:
#       the data device can then fail writes without the journal aborting.
#   flakey-up-vfat <name> <image> <mountpoint> <size-mb>
#       The same as flakey-up with FAT32, as on a memory stick: no journal,
#       and nothing that says a flush failed after the first one that did.
#   flakey-up-exfat <name> <image> <mountpoint> <size-mb>
#       The same with exFAT, as on a larger one.
#   flakey-up-ext2 | flakey-up-nojournal | flakey-up-xfs |
#   flakey-up-btrfs | flakey-up-f2fs | flakey-up-ntfs3
#       The same with ext2, ext4 made without a journal, XFS and btrfs (at
#       least 300 MB), F2FS and NTFS (the kernel's ntfs3).
#   flakey-up-ntfs-3g
#       The same with NTFS mounted with ntfs-3g (a FUSE driver).
#   flakey-mode <name> allow|drop|error|error_writes
#       allow  normal operation
#       drop   every write from now on is silently discarded -- what a
#              power cut does to everything not yet on the platter
#       error  every read and write fails with EIO -- a device that has
#              gone away
#       error_writes  every write fails with EIO, reads still work
#   flakey-remount <name> <mountpoint>
#       Unmount, restore normal operation, mount again (replaying the
#       filesystem journal): the machine coming back up.
#   flakey-check <name> <mountpoint>
#       The same for a FAT or exFAT stick whose owner has it checked and repaired
#       before it is mounted again.
#   flakey-mount <name> <mountpoint>
#       Mount it again after bind-down, the device as it is (FAT, exFAT).
#   flakey-down <name> <mountpoint>
#
#   partitioned-up <name> <image> <size-mb> <vfat|exfat|ext4|btrfs|xfs|f2fs>
#       A disk with one partition, not mounted, on which a header of the same
#       kind is left from before it was partitioned. Which device it is, is in
#       /run/duet-data-safety/<name>.
#   partitioned-raid-up <name> <image> <size-mb>
#       A disk with two partitions that are one FAT drive (RAID1, mdadm), not
#       mounted, and a FAT header from before. In the file is the array, too.
#   partitioned-down <name>
#
#   private-up  <directory>
#       Makes the directory a mount of its own that shares nothing, so that
#       a mount in it can be moved (undone by bind-down).
#   mount-move  <mountpoint> <directory>
#
#   bind-up     <directory> <mountpoint>
#       Bind-mount <directory> at <mountpoint>: the same files under a
#       second path. Both must be existing directories owned by the caller.
#   bind-down   <mountpoint>
#
# <name> must match duet-ds-[a-z0-9-]+ ; nothing outside that namespace is
# ever touched.
set -euo pipefail

die() { echo "data-safety-device: $*" >&2; exit 1; }

# A partition's node appears through udev a moment after `losetup --partscan`.
wait_for_parts() {
    local loop=$1 part; shift
    udevadm settle --timeout=10 2>/dev/null || true
    for part in "$@"; do
        for _ in $(seq 50); do [ -b "$loop$part" ] && break; sleep 0.1; done
        [ -b "$loop$part" ] || die "no $loop$part after the partition scan"
    done
}

[ "$(id -u)" -eq 0 ] || die "must run as root (the suite calls it through 'sudo -n')"

owner_uid="${SUDO_UID:-0}"
owner_gid="${SUDO_GID:-0}"
state_dir=/run/duet-data-safety

check_name() {
    [[ "$1" =~ ^duet-ds-[a-z0-9-]+$ ]] || die "refusing device name '$1'"
}

make_image() {
    local image=$1 size_mb=$2
    [[ "$size_mb" =~ ^[0-9]+$ ]] || die "bad size '$size_mb'"
    truncate -s "${size_mb}M" "$image"
}

allow_table()  { echo "0 $1 flakey $2 0 180 0"; }
drop_table()   { echo "0 $1 flakey $2 0 0 180 1 drop_writes"; }
error_writes_table() { echo "0 $1 flakey $2 0 0 180 1 error_writes"; }
error_table()  { echo "0 $1 error"; }

load_table() {
    local name=$1 table=$2
    dmsetup suspend --nolockfs "$name"
    dmsetup load "$name" --table "$table"
    dmsetup resume "$name"
}

cmd="${1:-}"; shift || true
case "$cmd" in
loop-up)
    image=$1; mnt=$2; size_mb=$3; init=${4:-lazy}
    make_image "$image" "$size_mb"
    # -m 0: no blocks reserved for root, so "full" means full for the
    # unprivileged caller at the same point it does for anyone.
    if [ "$init" = eager ]; then
        mkfs.ext4 -q -F -m 0 -E lazy_itable_init=0,lazy_journal_init=0 "$image"
    else
        mkfs.ext4 -q -F -m 0 "$image"
    fi
    mkdir -p "$mnt"
    mount -o loop "$image" "$mnt"
    chown "$owner_uid:$owner_gid" "$mnt"
    ;;
ext4-error)
    dev=$(findmnt -n -o SOURCE --mountpoint "$1")
    [[ "$dev" =~ ^/dev/(loop[0-9]+|mapper/duet-ds-[a-z0-9-]+)$ ]] || die "refusing '$dev'"
    dev=$(readlink -f "$dev")
    echo "made by the data-safety suite" > "/sys/fs/ext4/${dev#/dev/}/trigger_fs_error"
    ;;
ntfs-up)
    image=$1; mnt=$2; size_mb=$3; owner=${4:-}
    make_image "$image" "$size_mb"
    mkfs.ntfs -q -F "$image" >/dev/null 2>&1 || die "mkfs.ntfs failed"
    mkdir -p "$mnt"
    if [ "$owner" = no-owner ]; then
        ntfs-3g "$image" "$mnt"
    else
        ntfs-3g "$image" "$mnt" -o "uid=$owner_uid,gid=$owner_gid"
    fi
    ;;
ntfs-ignore-case-up)
    image=$1; mnt=$2; size_mb=$3
    make_image "$image" "$size_mb"
    mkfs.ntfs -q -F "$image" >/dev/null 2>&1 || die "mkfs.ntfs failed"
    mkdir -p "$mnt"
    lowntfs-3g "$image" "$mnt" -o "uid=$owner_uid,gid=$owner_gid,ignore_case"
    ;;
fat-up)
    image=$1; mnt=$2; size_mb=$3; kind=$4
    case $kind in vfat|exfat) ;; *) die "not a FAT filesystem: $kind" ;; esac
    make_image "$image" "$size_mb"
    "mkfs.$kind" "$image" >/dev/null || die "mkfs.$kind failed"
    # For a test that changes the unmounted image.
    chown "$owner_uid:$owner_gid" "$image"
    mkdir -p "$mnt"
    mount -t "$kind" -o "loop,uid=$owner_uid,gid=$owner_gid" "$image" "$mnt"
    ;;
fat-again)
    image=$1; mnt=$2; kind=$3
    case $kind in vfat|exfat) ;; *) die "not a FAT filesystem: $kind" ;; esac
    [ -f "$image" ] && [ ! -L "$image" ] || die "not an image file: '$image'"
    mount -t "$kind" -o "loop,uid=$owner_uid,gid=$owner_gid" "$image" "$mnt"
    ;;
drop-caches)
    echo 2 > /proc/sys/vm/drop_caches
    ;;
loop-down)
    mnt=$1
    umount "$mnt" 2>/dev/null || umount -l "$mnt" 2>/dev/null || true
    ;;
flakey-up)
    name=$1; image=$2; mnt=$3; size_mb=$4
    check_name "$name"
    modprobe dm-flakey 2>/dev/null || true
    dmsetup targets | grep -q '^flakey' \
        || die "the dm-flakey target is not available (try: apt-get install linux-modules-extra-\$(uname -r))"
    make_image "$image" "$size_mb"
    loopdev=$(losetup --find --show "$image")
    sectors=$(blockdev --getsz "$loopdev")
    mkdir -p "$state_dir"
    printf '%s %s\n' "$loopdev" "$sectors" > "$state_dir/$name"
    dmsetup create "$name" --table "$(allow_table "$sectors" "$loopdev")"
    mkfs.ext4 -q -F -m 0 "/dev/mapper/$name"
    mkdir -p "$mnt"
    mount "/dev/mapper/$name" "$mnt"
    chown "$owner_uid:$owner_gid" "$mnt"
    ;;
flakey-up-extjournal)
    name=$1; image=$2; jimage=$3; mnt=$4; size_mb=$5
    check_name "$name"
    modprobe dm-flakey 2>/dev/null || true
    dmsetup targets | grep -q '^flakey' \
        || die "the dm-flakey target is not available (try: apt-get install linux-modules-extra-\$(uname -r))"
    make_image "$image" "$size_mb"
    make_image "$jimage" 16
    loopdev=$(losetup --find --show "$image")
    jloop=$(losetup --find --show "$jimage")
    sectors=$(blockdev --getsz "$loopdev")
    mkdir -p "$state_dir"
    printf '%s %s %s\n' "$loopdev" "$sectors" "$jloop" > "$state_dir/$name"
    dmsetup create "$name" --table "$(allow_table "$sectors" "$loopdev")"
    mke2fs -q -F -O journal_dev -b 4096 "$jloop"
    mkfs.ext4 -q -F -m 0 -b 4096 -J device="$jloop" \
        -E lazy_itable_init=0,lazy_journal_init=0 "/dev/mapper/$name"
    mkdir -p "$mnt"
    mount "/dev/mapper/$name" "$mnt"
    chown "$owner_uid:$owner_gid" "$mnt"
    ;;
flakey-up-vfat|flakey-up-exfat|flakey-up-ext2|flakey-up-nojournal|flakey-up-xfs|flakey-up-btrfs|flakey-up-f2fs|flakey-up-ntfs3|flakey-up-ntfs-3g)
    kind=${cmd#flakey-up-}
    name=$1; image=$2; mnt=$3; size_mb=$4
    check_name "$name"
    case "$kind" in
    nojournal) mkfs=mkfs.ext4 ;;
    ntfs3|ntfs-3g) mkfs=mkfs.ntfs ;;
    *) mkfs=mkfs.$kind ;;
    esac
    command -v "$mkfs" >/dev/null || die "$mkfs is not available (try: apt-get install dosfstools exfatprogs xfsprogs ntfs-3g)"
    modprobe dm-flakey 2>/dev/null || true
    dmsetup targets | grep -q '^flakey' \
        || die "the dm-flakey target is not available (try: apt-get install linux-modules-extra-\$(uname -r))"
    make_image "$image" "$size_mb"
    loopdev=$(losetup --find --show "$image")
    sectors=$(blockdev --getsz "$loopdev")
    mkdir -p "$state_dir"
    printf '%s %s\n' "$loopdev" "$sectors" > "$state_dir/$name"
    dmsetup create "$name" --table "$(allow_table "$sectors" "$loopdev")"
    dev=/dev/mapper/$name
    # These have no owners (or, NTFS, not ours): the mount says who may write.
    options=uid=$owner_uid,gid=$owner_gid
    case "$kind" in
    # Small clusters, so that 64 MB is enough for FAT32.
    vfat) mkfs.vfat -F 32 -s 1 "$dev" >/dev/null ;;
    exfat) mkfs.exfat "$dev" >/dev/null ;;
    # `force`: one that lost its device is marked dirty.
    ntfs3) mkfs.ntfs -Q -F "$dev" >/dev/null 2>&1; options=$options,force ;;
    ntfs-3g) mkfs.ntfs -Q -F "$dev" >/dev/null 2>&1 ;;
    # Blocks of 4 KiB, whatever the mke2fs.conf here says: then there is only
    # one group, and with its list of used inodes damaged the drive is "full".
    ext2) mkfs.ext2 -q -F -m 0 -b 4096 "$dev"; options= ;;
    nojournal) mkfs.ext4 -q -F -m 0 -b 4096 -O ^has_journal "$dev"; options= ;;
    btrfs) mkfs.btrfs -q -f "$dev" >/dev/null; options= ;;
    f2fs) mkfs.f2fs -q -f "$dev" >/dev/null; options= ;;
    xfs)
        # Without what kernels before 6.10 cannot mount; an older mkfs.xfs
        # does not know the options, nor make those.
        mkfs.xfs -q -f -i exchange=0 -n parent=0 "$dev" 2>/dev/null || mkfs.xfs -q -f "$dev"
        options=
        ;;
    esac
    mkdir -p "$mnt"
    if [ -n "$options" ]; then
        mount -t "$kind" -o "$options" "$dev" "$mnt"
        echo "$kind $options" > "$state_dir/$name.mount"
    else
        mount "$dev" "$mnt"
        chown "$owner_uid:$owner_gid" "$mnt"
    fi
    ;;
flakey-mode)
    name=$1; mode=$2
    check_name "$name"
    read -r loopdev sectors _ < "$state_dir/$name"
    case "$mode" in
    allow) load_table "$name" "$(allow_table "$sectors" "$loopdev")" ;;
    drop)  load_table "$name" "$(drop_table "$sectors" "$loopdev")" ;;
    error) load_table "$name" "$(error_table "$sectors")" ;;
    error_writes) load_table "$name" "$(error_writes_table "$sectors" "$loopdev")" ;;
    *) die "unknown mode '$mode'" ;;
    esac
    ;;
flakey-remount)
    name=$1; mnt=$2
    check_name "$name"
    read -r loopdev sectors jloop < "$state_dir/$name"
    umount "$mnt" 2>/dev/null || umount -l "$mnt"
    load_table "$name" "$(allow_table "$sectors" "$loopdev")"
    if [ -f "$state_dir/$name.mount" ]; then
        read -r kind options < "$state_dir/$name.mount"
        # As a desktop mounts a stick that is plugged in again: no repair.
        mount -t "$kind" -o "$options" "/dev/mapper/$name" "$mnt"
        exit 0
    fi
    # A filesystem that saw I/O errors is flagged; let e2fsck replay the
    # journal and clear the flag the way a boot would, then mount.
    if [ -n "${jloop:-}" ]; then
        e2fsck -p -j "$jloop" "/dev/mapper/$name" >/dev/null 2>&1 || true
    else
        e2fsck -p "/dev/mapper/$name" >/dev/null 2>&1 || true
    fi
    mount "/dev/mapper/$name" "$mnt"
    ;;
flakey-check)
    name=$1; mnt=$2
    check_name "$name"
    read -r loopdev sectors _ < "$state_dir/$name"
    read -r kind options < "$state_dir/$name.mount"
    case "$kind" in
    vfat) check=(fsck.vfat -a) ;;
    exfat) check=(fsck.exfat -p) ;;
    *) die "no check for '$kind'" ;;
    esac
    # Not lazily: a check must never run under a filesystem still in use.
    umount "$mnt" || die "cannot unmount $mnt for a check"
    load_table "$name" "$(allow_table "$sectors" "$loopdev")"
    # Once is not always enough: until it finds nothing (0).
    clean=
    for _ in 1 2 3 4; do
        if said=$("${check[@]}" "/dev/mapper/$name" 2>&1); then clean=yes; fi
        printf '%s\n' "$said"
        [ -z "$clean" ] || break
    done
    [ -n "$clean" ] || die "'${check[*]}' still not clean after 4 tries, the last said: $said"
    mount -t "$kind" -o "$options" "/dev/mapper/$name" "$mnt"
    ;;
flakey-mount)
    name=$1; mnt=$2
    check_name "$name"
    read -r kind options < "$state_dir/$name.mount"
    mount -t "$kind" -o "$options" "/dev/mapper/$name" "$mnt"
    ;;
flakey-down)
    name=$1; mnt=$2
    check_name "$name"
    umount "$mnt" 2>/dev/null || umount -l "$mnt" 2>/dev/null || true
    if [ -f "$state_dir/$name" ]; then
        read -r loopdev _ jloop < "$state_dir/$name"
        dmsetup remove --retry "$name" 2>/dev/null || dmsetup remove --force "$name" 2>/dev/null || true
        losetup -d "$loopdev" 2>/dev/null || true
        if [ -n "${jloop:-}" ]; then losetup -d "$jloop" 2>/dev/null || true; fi
        rm -f "$state_dir/$name" "$state_dir/$name.mount"
    fi
    ;;
partitioned-up)
    name=$1; image=$2; size_mb=$3; kind=$4
    check_name "$name"
    case $kind in
    vfat|exfat) force= ;;
    ext4) force=-F ;;
    btrfs|xfs|f2fs) force=-f ;;
    *) die "not a kind of filesystem: $kind" ;;
    esac
    make_image "$image" "$size_mb"
    "mkfs.$kind" $force "$image" >/dev/null 2>&1 || die "mkfs.$kind failed"
    echo 2048,, | sfdisk -q --wipe never --label dos "$image"
    loopdev=$(losetup --find --show --partscan "$image")
    mkdir -p "$state_dir"
    echo "$loopdev" > "$state_dir/$name"
    wait_for_parts "$loopdev" p1
    out=$("mkfs.$kind" $force "${loopdev}p1" 2>&1) || die "mkfs.$kind failed: $out"
    sync "$loopdev" "${loopdev}p1"
    ;;
partitioned-raid-up)
    name=$1; image=$2; size_mb=$3
    check_name "$name"
    make_image "$image" "$size_mb"
    mkfs.vfat "$image" >/dev/null || die "mkfs.vfat failed"
    printf '2048,%dM\n,,\n' "$((size_mb / 2 - 1))" | sfdisk -q --wipe never --label dos "$image"
    loopdev=$(losetup --find --show --partscan "$image")
    for n in $(seq 127 -1 100); do [ -e "/sys/block/md$n" ] || break; done
    mkdir -p "$state_dir"
    echo "$loopdev /dev/md$n" > "$state_dir/$name"
    wait_for_parts "$loopdev" p1 p2
    mdadm --create "/dev/md$n" --run --assume-clean --level 1 --metadata 1.0 --bitmap none \
        -n 2 "${loopdev}p1" "${loopdev}p2" >&2 || die "mdadm failed"
    mkfs.vfat "/dev/md$n" >/dev/null || die "mkfs.vfat failed"
    sync "$loopdev" "/dev/md$n"
    ;;
partitioned-down)
    name=$1
    check_name "$name"
    if [ -f "$state_dir/$name" ]; then
        read -r loopdev array < "$state_dir/$name"
        if [ -n "$array" ]; then
            udevadm settle --timeout=10 2>/dev/null || true
            mdadm --stop "$array" 2>/dev/null || true
        fi
        losetup -d "$loopdev"
        rm -f "$state_dir/$name"
    fi
    ;;
bind-up)
    src=$1; mnt=$2
    for dir in "$src" "$mnt"; do
        [ -d "$dir" ] && [ ! -L "$dir" ] || die "not a directory: '$dir'"
        [ "$(stat -c %u "$dir")" = "$owner_uid" ] || die "not owned by the caller: '$dir'"
    done
    mount --bind "$src" "$mnt"
    ;;
private-up)
    # A mount can only be moved out of one that shares nothing.
    dir=$1
    [ -d "$dir" ] && [ ! -L "$dir" ] || die "not a directory: '$dir'"
    [ "$(stat -c %u "$dir")" = "$owner_uid" ] || die "not owned by the caller: '$dir'"
    mount --bind "$dir" "$dir"
    mount --make-private "$dir"
    ;;
mount-move)
    src=$1; mnt=$2
    for dir in "$src" "$mnt"; do
        [ -d "$dir" ] && [ ! -L "$dir" ] || die "not a directory: '$dir'"
        [ "$(stat -c %u "$dir")" = "$owner_uid" ] || die "not owned by the caller: '$dir'"
    done
    mount --move "$src" "$mnt"
    ;;
bind-down)
    mnt=$1
    umount "$mnt" 2>/dev/null || umount -l "$mnt" 2>/dev/null || true
    ;;
*)
    die "usage: $0 loop-up|loop-down|ntfs-up|ntfs-ignore-case-up|fat-up|fat-again|drop-caches|flakey-up|flakey-up-extjournal|flakey-up-vfat|flakey-up-exfat|flakey-up-ext2|flakey-up-nojournal|flakey-up-xfs|flakey-up-btrfs|flakey-up-f2fs|flakey-up-ntfs3|flakey-up-ntfs-3g|flakey-mode|flakey-remount|flakey-check|flakey-mount|flakey-down|bind-up|bind-down|private-up|mount-move|partitioned-up|partitioned-raid-up|partitioned-down ..."
    ;;
esac
