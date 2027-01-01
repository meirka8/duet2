# Duet — Known Issues

Tracked, deliberately-deferred gaps: real behavior that's confirmed
missing or wrong, judged not worth blocking the task that found it.
Each entry names the task it surfaced during, the actual behavior, why
it's deferred rather than fixed immediately, and what fixing it would
take. Not a place for design questions or TODOs with no confirmed impact
— see `task.md` for the WBS instead.

## FR-OPS-07: what a move cannot know about a destination without a journal

**Found during:** the file lost in CI's data-safety job on 2026-12-24
(`docs/crash-safety.md`, defects 15 to 18, 31 to 36 and 38, all fixed).

**Behavior:** a move removes a source once the destination filesystem has
flushed the copy and has then shown that it still works
(`docs/crash-safety.md`, "Power loss"). On `ext4` with its journal, XFS,
btrfs and F2FS that is asked of the filesystem itself. On one without a
journal (FAT, exFAT, NTFS, `ext4` or `ext2` made without one):

- a drive that fails a write for a moment and then works again reports that
  once, and no later flush says that something is missing. Since 2026-12-25
  Duet remembers it for as long as the drive stays mounted, also after a
  restart (`docs/crash-safety.md`, "Drives a source is not left to"): copies
  are made, sources stay, and the report asks to mount the drive again.
  What is left: a copy whose source was removed in the moments before the
  failure was reported; a failure only another program was told of, because it
  flushed the drive at the same moment (below); and Duet killed between the
  kernel's answer and its note in the journal;
- another program flushes the drive (`sync`, `syncfs`) in the moment a write
  fails, and is told of it instead of Duet. On FAT and exFAT Duet still finds
  out through the flushes of its files: in an experiment on Linux 6.18 with a
  program that flushed all the time, one of them had failed by the time any
  lost file was done, though not always that file's own. On `ext2` too, except
  that in some runs up to 8 of 245 lost files were known only from a later
  flush. On NTFS (`ntfs3`) it may not find out: 1 of 33 rounds of an audit
  ended with the source removed and a small copy of nothing but zeroes, and
  nothing said so; a copy can also be empty after the next mount. It takes a
  drive that fails writes. Neither a descriptor held open from the start of the
  job (35 of 269 losses not reported in time, 6 never) nor reading the file back
  past the page cache (it looks right) finds these losses;
- another program that deletes or changes the copy after it was flushed, and
  before or after the source is removed: Duet looks once more just before the
  removal, on every kind of drive, and not after it;
- a destination folder that may be written to and not read (mode `-wx`)
  cannot be opened to be flushed. The files in it are flushed and read back.
  The name of a link or an empty folder there rests on the drive's answer
  alone;
- a drive pulled out in the instant an *empty* file, a hard link or a
  symlink is flushed: there is no content to read back, so its name can be
  lost. The same
  goes for an empty folder on FAT or exFAT when the job has not yet put a
  file there that could be read back instead.

**A failed drive that is still in use although it looks freshly mounted.**
Unmounting a drive makes Linux forget what it could not write only if that was
the last use of it. Duet recognises a further place the drive is mounted in as
long as it sees both at once. It does not, and then removes sources there
although something can be missing, if

- the drive was unmounted while still in use (`umount -l`, or a desktop that
  does the same when a drive is pulled out) and a program still has a file
  open there, and it is then mounted again;
- it is still mounted in another mount namespace (a container, a sandboxed
  program, a service with a view of its own) and is mounted again in Duet's;
- the same storage is mounted a second time under another device number (two
  `sshfs` or rclone mounts of one folder, overlayfs over the drive): a failure
  seen through one of them is not known for the other;
- the second place appears and the first goes within the same instant, or
  while Duet is not running, or Duet ends, or cannot write to its state folder,
  right after the second place appeared;
- the second place could not be written down for the next start, because the disk
  with Duet's state folder is full or read-only, or something that is not Duet's
  is there under the name `failed-drives.<boot>`. The log says so. Until Duet is
  closed it knows the place all the same.

After a failed write the safe way is to unplug the drive, or to restart the
computer.

**Copies of files and folders that not everybody may read** are for your eyes only
until the job ends, or for good if Duet is killed and the job not resumed: the mode,
group and access list are set after the last file. Cancelling a job, or losing the
drive with its sources, sets them on what is finished; the other finished copies then
keep the time they were made at. Duet stops setting them after 5 seconds, or when you
cancel again. Copies not reached stay closed; the job's report names them, and "Re-run"
there sets them. A new folder that would be read-only for you is left writable, so you
can copy the rest into it.

**A folder that is there already** keeps its own mode, access list and time when another
of the same name is copied or moved over it; only what is in it is added. Where Duet
can't tell whether a folder was there, it leaves its permissions as they are, and the
job's report names it: after an error in the middle of making it, when a job is resumed
that an older Duet began, or when the folder is not the one the job had made. (That can be
wrong on a network drive that was mounted again, over sshfs for one: check the folders the
report names.) There are two exceptions, in which the job takes your folder for its own
and gives it the permissions of the original:

- Duet is killed, and before you resume the job you make a folder that it was just about
  to make, or replace one that it had just made;
- the drive doesn't record when a folder was made and gives a deleted folder's number to
  the next one (ext4 with 128-byte inodes, probably ext3), and you delete any folder the
  job made and make it again before you resume or re-run the job.

**The group or access list of a copy cannot always be kept:** only a member of a group,
or root, can give it a file, and many network drives take neither. The copy then allows
to nobody but its owner what only that group was allowed, and the job's report (Ctrl+O,
then Enter) names it under "Fewer people can read these". The same goes for a file whose
access list the drive fails to read.

**A copy doesn't get the access its new folder normally gives to new files**, so
colleagues may be unable to read it. Give them access yourself. The job's report says so,
once per job.

**Extended attributes and SELinux labels of what is inside a copied folder** are not
copied, only those of the files and folders that were selected themselves. Nothing says
so. (Access lists are.)

**A mount that uploads later.** With a write cache of its own (`rclone mount
--vfs-cache-mode writes` or `full`) a mount says that a file was written, flushed
and closed before any of it was sent. If the upload then fails, or the computer is
switched off before it, Duet cannot know: a copy is reported as done, and a move
has removed its source. rclone tries again and says so in its log only. Before
deleting originals, look in that log or at the remote itself, or use a mount
without that cache. What a driver says when the file is flushed or closed (sshfs,
NFS) is heard: that file is not published and no source removed. For that, Duet
flushes each copy on FUSE and network drives before it closes it, also with
`operations.copy_durability = "none"`: one more round trip for a file on FUSE (3 ms
a file at 20 ms each, as several are copied at once), none measured on NFS. A FUSE
driver that passes on to a local disk (mergerfs, bindfs) flushes that disk for each
file, which makes many small files slow there, also with `none`. Not on a
disk read through FUSE (`ntfs-3g`), whose flush is one for the whole drive: with
`none` nobody asks there, and a copy to such a disk that fails can be reported as done
although it is lost.

**A program started during a copy can take the error.** Some FUSE drivers say only
once that a write was lost, to the first who closes or flushes the file. A program
that Duet starts at that moment (an editor, a command, a tool for an archive) has
copies of all of Duet's open files until it runs, and the driver is asked when those
are closed: it answers there, where nobody listens, and then tells Duet that all is
well. The copy is then reported as done, and a move has removed its source. Seen with
a test driver every time. sshfs should be one of these drivers (not tried). So don't
start programs from Duet while it moves files to such a drive.

Duet's own journal of a job stays open while the job runs, and is flushed at every
entry. With the state folder (`~/.local/state/duet`) on a drive that says nothing
to a flush and tells a failed write only at the close, an entry can be missing
although Duet believes it is written; a recovery after a crash then knows less than
happened.

**Filesystems that cannot answer.** On FUSE (so NTFS through `ntfs-3g`)
and network filesystems a read past the page cache is answered by the
driver or the server from a cache of its own. Everything is flushed there
as everywhere, and an error the flush reports keeps the source; but a
flush that wrongly reports success is believed. In the audit's runs, a
device pulled out during a move lost 12 of 1,398 file names on `ntfs-3g`.
The job's report does not say that such a drive could not be asked.

**NTFS with the kernel's `ntfs3`.** A folder's own flush leaves out every
symlink there, and in the audit's runs (3 of 52 rounds) names of files. Since
2026-12-25 the whole drive is flushed instead (`syncfs`): cut off right after
"done", all of a copy or move was there on Linux 6.6, 6.12 and 6.18. The
driver does not replay a journal of its own, though: a drive cut off *during*
a job can be left with folders whose names are there and which cannot be
opened ("Invalid argument"). A resume then reports them, or refuses because it
cannot remove a partial file. The index of a folder can be damaged as well
(seen on Linux 6.6 and 6.18 right after the cut, before any resume): a file is listed
but not found under its name, until the folder has been listed since the
drive was mounted. The resume can then call the job done, and a program that
opens the file by name is told that there is none. The file is there; `chkdsk`
is to mend the index. Run it on such a drive first, before resuming.

**Finished files that `ntfs3` loses by itself.** NTFS keeps the names of a
folder in an index (a B-tree) that the driver rewrites in place, with no
journal and no order of writes. When the drive fails while files are added to
a folder (pulled out, a loose cable, a failing stick), files that were already
finished there can be gone after the next mount: copied, flushed, renamed into
place, the drive and the folder flushed, and reported as done. In virtual
machines this happened now and then in CI's two-job test, and a script that
does the same without Duet lost names in the same way. While the drive stays
mounted nothing shows it: it lists and reads what the kernel still has in
memory. Since 2026-12-31 a job that wrote to a drive without a certain journal
(NTFS, FAT, exFAT, `ext2`, `ext4` without one) and saw a write there fail,
or that wrote to such a drive that had failed before and was not mounted
again, names in its report, under "Files to check", every file, link and
renamed entry it had made in its folders there, with what each was copied
from; a notice that stays says how many. The report asks to check the drive,
unplug it and mount it again, and then to compare each file with its source
before relying on it or deleting the originals. A copy whose source is on the
same drive is said to be no proof: both can be damaged. A copy's sources are
kept anyway; a move keeps its sources from the failure on, and a file whose
source it had removed before is said to be the only copy. That a change of
metadata failed afterwards (FAT remounts itself read-only) does not take a
file off the list. Still open:

- the files are named only in the report of the job that ran when the drive
  failed. If Duet was killed before that report, or the job was resumed after
  a restart, the files finished before are not named (the recovery list does
  not know them);
- files another job finished there earlier, which had ended before the
  failure, are not named either;
- a move that removed a source before the failure was noticed has no other
  copy if the driver lost that file. Moving to NTFS with `ntfs3` keeps this
  risk; copy, check and then delete the originals instead;
- folders are not listed, only what is in them; but a folder moved whole by
  one rename (a move within the drive) is listed by itself, not what is in it;
- only folders of this computer's own filesystems are looked at: a remote
  or an archive written to is not;
- a failure noted on a drive that could not be told puts in question only the
  folders whose drive cannot be told either, not every drive without a
  journal (a move is more careful and keeps its sources everywhere then). Those
  rows say that the drive could not be told apart;
- a drive that had failed before the job is not found if its folder cannot be
  told which drive it is on any more, or has gone: as when Duet decides whether
  to replace a file there.
- a failure noted without a drive id (when the table of mounts could not be
  read) no longer puts the files of a known drive in question: the price of
  not putting every drive without a journal in question for any failure;
- another partition of the same stick, or a disk image on it mounted as a loop
  device, counts as another drive: a copy from there is offered as a source to
  compare with, though the failure can have damaged it too;
- so does an archive on the drive that failed: its members have no device of
  their own to compare, and a file copied out of it is offered as a source to
  compare with;
- the list of files to check shows the first 200, the only copies first, and
  then each other folder with how many there are; `L` copies the whole list
  (`C` only the commands that check the drive).

**To close this out:** amend the reports of jobs that finished earlier in this
process when their drive fails later; stop cloning every finished job's report
in each snapshot of the queue (`QueueManager::snapshot`, once a frame while the
operation manager is open), which a long list of files to check makes dearer; on drives without a certain journal, set
the deferred metadata and make the final flush of a move before its sources
are removed, so that a failure there keeps them; name the files of a job
killed before its report (the journal has its finished steps and the
`DriveFailed` record).

**Sources that stay although nothing is wrong.** Two rules keep them on a
drive that is not certain to have a journal, because Duet cannot tell:

- After a failed write everything moved there stays at its source until the
  drive was mounted again. Before Linux 6.8 a mount can get the number of the
  one before it, so plugging it in again may not be enough; a restart of the
  computer is. The same if it is still mounted in another place, or in
  another mount namespace (a container), which Duet does not see at all.
  A restart is needed too if neither the drive nor Linux could say which one it
  is before the write that failed (too many open files, for one): then no drive
  without a journal is trusted until then, and the report says so.
- "Read-only file system" counts as a failed write. Linux answers that for a
  drive that was mounted read-only from the start, where nothing is lost, and
  for one it made read-only itself after an error, where something may be.
  Duet cannot tell the two apart safely. So a drive made writable again
  without unmounting it (`mount -o remount,rw`) keeps the sources of moves
  until it was unmounted and mounted again.
- A resume or re-run after the drive was mounted again makes the missing
  copies and keeps all sources, and so does every one of a job started by an
  earlier version, or before Linux 6.8. After a cut the drive's list of used
  blocks can be out of date, and new files are then written over finished
  ones. Check the drive, then start the move again: a new move is not held up
  and does not know of the cut. See "a drive that was cut off has to be
  checked before it is used again".

An `ext4` whose journal is on another drive, and any drive in a sandbox that
hides `/proc/fs/jbd2`, count as without one. On a drive with a journal only
a *file* whose own flush failed is remembered, and only until Duet is closed.

**A symlink on `ext2`, `ext3` or `ext4` can cost a flush of the whole drive.**
Without a journal nothing else writes the link itself. Where the kernel lists
the drive's journal, and no "fast commit" was made since it was mounted, it is
left out. Elsewhere (no journal, a journal on another drive, fast commits
switched on and used, Linux before 5.10, a sandbox without `/proc/fs`) every
symlink still costs a `syncfs`: it waits for what other programs have written
there as well, has no time limit, and cannot be cancelled. On FAT and NTFS the
same goes for the flush of a folder.

And when a FAT or exFAT drive is pulled out during a copy or move, a file
that had just got its final name can be unreadable when the drive comes
back. The job reports that file as failed and its source is still there.
Duet removes such a file when the drive still answers; on one that is gone
it cannot, and the report says a damaged file may be left. Check the drive
before you delete that file.

A *rename* on a FAT drive, or a move within one, is not flushed at all:
pulled out within about half a minute, the file can have its old name, or
both names. Its content is not lost, but `fsck` is needed before one of
two such names is deleted. The same goes for NTFS with `ntfs-3g`: a drive
cut off right after 1,000 such moves had every file under its old name, and
one cut off while the names are being written can lose some of them. (Copies
and moves *to* such a drive are flushed: cut off right after "done", all of
it was there, on Linux 6.6, 6.12 and 6.18.)

**A destination folder swapped for a symlink while the job runs.** Duet
refuses to follow it, and the file in question is reported as failed. If the
swap falls between a file getting its name and its flush, Duet cannot tell
the refusal from a failed drive: every link and every file in a new folder
that comes after it can then be reported as failed too, with "an earlier
write to this drive failed", although the drive is fine. Nothing is lost, and
a move keeps those sources; run the job again.

**Why deferred:** in these cases there is nothing on such a drive
that could be asked, and it has to fail in the same milliseconds. (Where a
file has content, it is read back: also on `ext2` and on `ext4` without a
journal, which an earlier version of this entry said was not possible.)
Ejecting the drive first (Duet's drive menu, or the desktop's) avoids the
others.

**To close this out:** for renames within a drive, flush at the end of the
job where `FileSystem::entry_is_only_a_name` is false. For FUSE and network
drives: say in the report when a drive could not be asked.

## FR-OPS-07: a drive that was cut off has to be checked before it is used again

**Found during:** the power-cut test for "keep the old file", 2026-12-26 (Linux
6.18, FAT32, exFAT and `ntfs3` in a virtual machine, cut after every write).

**Behavior:** FAT, exFAT, NTFS and other drives without a journal can be left
inconsistent when they lose power or are pulled out while Duet (or any program)
writes to them:

- on FAT32 a finished copy and the unfinished file it was made from
  (`.duet-partial-…`) can be two names for the same data. Deleting the unfinished
  one frees the data of the finished one, and the next file is written over it;
- on FAT32 and exFAT data in use can count as free. A new copy or move is then
  partly written over other files, or is damaged when one of those is deleted.

Files were lost for good when a move was cut off, the job discarded, the move
started again and the unfinished files deleted: the second move had reported
success and removed its sources. On exFAT, and on a nearly full FAT32 drive, the
second move alone was enough in some runs. None was lost when the drive was
checked first.

**What to do,** before anything is copied to such a drive or deleted from it: keep
the originals, unmount the drive everywhere it is mounted (don't eject it: the
check needs its device), check it, and mount it again.
`lsblk -o PATH,SIZE,FSTYPE,LABEL,MOUNTPOINTS` shows its kind and its device; look
each time, as the name changes when a drive is plugged in again. Find it by the
label, or by the size if it has none (not a line with others below it: that is a
whole disk); the partition the computer starts from is often `vfat`
too. If in doubt, don't run the check.
**`fsck.vfat` doesn't notice that a drive is mounted** and then destroys healthy
files on it. The lines below only say "Still mounted" then, also if something on the
drive is mounted: a partition of a whole disk, an opened LUKS drive, a RAID. They
look after the password was typed. If `lsblk` fails or is not installed, they check
nothing. They also run on a drive of their own kind only:
`xfs_repair` with the name of another drive can overwrite a healthy one that was XFS
once. So a drive too damaged for `blkid` to tell its kind is refused as well; its tool
has to be started by hand then. And they refuse a device that has others on it, as
a whole disk has its partitions: `fsck.vfat` can take a FAT header from before the
disk was partitioned for the drive, and then destroys the healthy partition.
When Duet knows the UUID of the drive whose name it puts in the line, the line checks
only the drive with that UUID, as `blkid` reads it from the drive: once the drive is
away, the next stick plugged in can get its name, and that one is refused with "This
is not it: another drive has its name now". Two drives with the same UUID (one copied
from the other with `dd`) can't be told apart this way.

They can't see five cases, so unmount the drive the plain way: after
`umount -l` with a program still using the drive (close that program first), for an
image file opened as two loop devices of which the other one is mounted (or a loop
device opened on the drive itself and mounted), in a
container or another mount namespace that still has it (or without `/proc`, from
which `lsblk` knows what is mounted), and a drive that is mounted
in the moment between the look and the check. The fifth is a disk with partitions the
system doesn't know of (partitioned a moment ago, or an image attached without its
partitions, `losetup` without `-P`): it looks like a drive without partitions. If you
have just partitioned the drive, unplug it and plug it back first.

A drive that the system runs from, or that has your own files (`/home`), can't be
unmounted. For one that failed a write Duet says to copy what can't be replaced to
another drive and restart the computer, and only if the failure comes back to run the line from a live system. Most systems check `ext4`
while they start (not if the sixth field in `/etc/fstab` is 0); btrfs and XFS are not
checked then.

Run the line again until it reports no more errors: one run of `fsck.vfat -a` left a
damaged folder after 3 of 500 power cuts, and the kernel then makes the drive
read-only.

| Drive | Check |
|---|---|
| FAT, FAT32 | `sudo sh -c 't=$(blkid -p -o value -s TYPE "$1"); set -- "$1" $(lsblk -no PATH "$1"); m=$(lsblk -no MOUNTPOINT "$1") && case $t:$#:$m in *:*:*[![:space:]]*) echo Still mounted: unmount it first;; vfat:2:*) fsck.vfat -a -w "$1";; vfat:*) echo This is not it: lsblk shows others below it;; *) echo This is not a vfat drive;; esac' sh /dev/…` |
| exFAT | `sudo sh -c 't=$(blkid -p -o value -s TYPE "$1"); set -- "$1" $(lsblk -no PATH "$1"); m=$(lsblk -no MOUNTPOINT "$1") && case $t:$#:$m in *:*:*[![:space:]]*) echo Still mounted: unmount it first;; exfat:2:*) fsck.exfat -y "$1";; exfat:*) echo This is not it: lsblk shows others below it;; *) echo This is not an exfat drive;; esac' sh /dev/…` |
| `ext2`, `ext4` made without a journal | `sudo sh -c 't=$(blkid -p -o value -s TYPE "$1"); set -- "$1" $(lsblk -no PATH "$1"); m=$(lsblk -no MOUNTPOINT "$1") && case $t:$#:$m in *:*:*[![:space:]]*) echo Still mounted: unmount it first;; ext[234]:2:*) e2fsck -f "$1";; ext[234]:*) echo This is not it: lsblk shows others below it;; *) echo This is not an ext2, ext3 or ext4 drive;; esac' sh /dev/…` |
| btrfs, XFS, F2FS that failed a write | the same with that kind (`btrfs`, `xfs`, `f2fs`), and `btrfs check` (it only reports: copy your files to another drive if there are errors), `xfs_repair` (never with `-L`) or `fsck.f2fs -f` |
| NTFS | in Windows: `chkdsk X: /f` |

**The check itself can empty a finished file:** of two names for the same data
`fsck.vfat` cuts off the second it comes to, and that can be the finished copy. So
keep the originals after the check too, and compare the files the job had copied or
replaced with them. Unfinished files can be deleted once the finished ones match
their originals.

Duet's texts say so since 2026-12-26; before, the notice after a discard advised
deleting the unfinished files. **But Duet does not hold up a new job** on such a
drive, and on NTFS and `ext2` a resume still copies to the drive and removes the
unfinished files by itself, without a check (it keeps the sources of a move). A
network drive has to be checked on the computer it is connected to. The command in
a text names the device only if there is no doubt which one it is, and never when a
resume is refused, or for unfinished files whose folder a discard could not find.
A path that leads through a symlink, or is not there any more, gets the general
advice, also if it is on one of the computer's own disks: Duet doesn't follow it to
find the drive. If the link is on a network drive, the text speaks of that drive's
computer, though the link can lead to a stick in this one: check the stick here.

**To close this out:** remember the cut, also after a discard, and ask before the
next job writes to that drive; touch nothing there in a resume or discard before
it was checked.

## FR-OPS-07: files already replaced when a drive fails a flush are gone

**Found during:** the safety audit of the journal lock, 2026-12-25.

**Behavior:** on drives where a name on disk does not prove that the file is
whole (FAT, exFAT, NTFS, FUSE, network), a new copy that can't be confirmed is
removed again. If it had replaced an older file, that one is gone; the source is
still there. After the first failure Duet replaces nothing more on that drive
until it is mounted again, and says so for each file. **What can still be lost:**
if such a drive fails while files on it are being replaced, the older versions
of up to eight files that were being replaced at that moment can be gone; the
new versions are still where they were copied from. To keep it at eight, files
that replace others there are flushed in groups of eight, which makes replacing
many small files on a USB stick slower than copying new ones
(`docs/perf-baseline.md`). If the job pauses because the drive is full, the
copies that wait for their group keep the space their unfinished files take
until the job goes on or is cancelled.

There are five cases where more can be lost or be out of reach, or more is refused
than needed:

- `ext2`, and `ext4` made without a journal, have no groups: if such a drive
  fails, every older file the copy has replaced since its last flush can be gone.
  Each is named in the report.
- If another drive is mounted inside the destination folder, a failure of the
  outer one can also cost up to eight older files on the inner one.
- A FAT stick that fails while a job writes a file whose name makes its folder longer
  (the file's temporary copy is enough) can end up with a folder that Linux refuses as a
  whole ("Input/output error"), and none of the files in it can be opened. The files are
  still there: `fsck.vfat -a` on the unmounted stick makes the folder readable again.
  (Apparently Linux writes the longer folder in two steps, and only one arrived. Any
  program that adds a file at that moment can cause it.) The report names the files
  that Duet didn't replace and asks to check the drive, as for any failed drive; it
  can't tell that the folder itself is damaged. Opening the folder in a panel says
  "“name” cannot be read: listing this folder failed." A panel that already showed it
  can go on showing the old list.
- A network drive that didn't answer in time (`ETIMEDOUT`) counts as one that
  failed. Files on it aren't replaced until it is mounted again, even if it
  answers by then.
- So does a drive that is switched to read-only as a whole
  (`mount -o remount,ro`) while Duet is asked to write to it: to Duet that looks
  like what Linux does to a drive that failed. After it is writable again, files
  on it aren't replaced until it is mounted again. (A second, read-only bind mount
  of a drive doesn't count against it.)

A failed write is noted when a program is told of it, and the system tells only
one. Duet flushes such a drive one window at a time, and believes no flush if a
write of its own failed there meanwhile. It can't know of one that only another
program was told of, or of one that a flush it had stopped waiting for is told of
later.
This goes for the content of copies, and for a link or folder that replaced
something. A link or an empty folder made on such a drive at that moment, where
nothing was, can still count as made. (A move looks for a failed drive again
before it removes a source.)

**To close this out:** keep the old file under a private name until the new one
is confirmed. That needs a journal record, room for both, and recovery that puts
it back.

## T-5.1.10: a drive that says it is full, but isn't, can still be waited for

**Found during:** the safety audit, 2026-12-24 (a move to `ntfs3` still
running two minutes after its device was gone), and CI, 2026-12-25 (ext2 and
ext4 without a journal, after failed writes).

**Behavior:** a drive in trouble can answer a write with "no space left"
(`ENOSPC`) while it has plenty. If Duet knows of a failed write there, and the
drive shows enough free bytes, the step fails and the report says to unmount
the drive, check it and mount it again (or, if the system runs from it, to restart the
computer). The job still pauses as for a full drive if

- Duet doesn't know of a failure: the "no space" is the first sign, or the
  drive keeps a journal, which Duet does not list as failed. The notice says
  that the drive shows free space all the same, but still suggests freeing
  some;
- a small ext2 or ext4 drive (one block group, 128 MB or less) has lost its
  list of used blocks: it shows nothing free then.

The other way round, a drive that only ran out of space while something was
flushed counts as failed after Duet was restarted, because the journal does not
say why it was noted: "no space" from it then fails the step if it shows room.

Also, a drive that is full and to which a write failed before can be called
broken: of a file that has its length but not all its blocks, Duet counts the
length as space the drive gives back.

Resuming tries again, cancelling ends the job with its sources in place, and
nothing is lost. But a drive that does not answer at all holds up the job: Duet
asks it what is free before it pauses, and the pause or a cancel takes effect
only when that call (`stat`, `statvfs`) returns. A time limit would need these
calls on a thread of their own that can be left behind.

**Why deferred:** without a known failure it can as well be a quota or a FAT
top folder that takes no more names, and there waiting is right.

**To close this out:** let the user fail the one step from the notice, or skip
it, instead of only resuming or cancelling.

## T-5.1.10: an error ext4 finds during a write may get the wrong advice

**Found during:** CI, 2026-12-31 (the privileged test of a damaged ext4 drive).

**Behavior:** Duet tells a damaged ext4 drive by the count of errors the kernel
shows for it (`/sys/fs/ext4/<device>/errors_count`). On a drive with a journal
that keeps going after an error (the default), the kernel writes that count a
moment after the error, from a thread of its own. If ext4 finds the damage in
the very write that failed, Duet can look before the count is there, and then
says to unmount the drive and mount it again instead of to check it with
`fsck`. Errors found before are counted long before. Only the advice is
different: what Duet refuses, retries or keeps does not depend on it.

**Why deferred:** no attribute of the kernel shows the error at once; the fix
is to look a second time.

**To close this out:** when a write has failed, look at the count again after
a tenth of a second before choosing the advice.

## FR-NAV-13: quick-search does not exit when the panel loses window focus

**Found during:** T-4.3.3 (quick search / quick filter), UAT.

**Behavior:** FR-NAV-13 lists "the panel losing focus" as one of quick
-search's exit conditions (alongside Escape, idle timeout, and non
-search cursor movement — all of which do work). Today, switching focus
away from the panel entirely (e.g. Alt+Tab to another application, or a
future feature that puts real keyboard focus somewhere outside the
window) leaves an active quick-search/quick-filter session running
instead of clearing it.

**Root cause:** implemented via `FileTable::new`'s `window.on_focus_out`
subscription (`crates/duet-ui/src/file_table.rs`) — the documented,
correct GPUI API for exactly this. It's wired up and should work in the
real app. It could not be verified in this session because GPUI's real
focus-change events only report a meaningful `previous_focus_path`
while the OS window itself is "active" (foregrounded); the only test
hook for simulating that (`TestWindow::simulate_active_status_change`)
is `pub(crate)` *inside the `gpui` crate itself*, unreachable from
`duet-ui`'s own tests. Every other quick-search exit condition has a
passing regression test in `crates/duet-ui/src/panel.rs`; this one does
not.

**Why deferred:** low real-world impact — switching apps away from Duet
while mid-search is a narrow window, and the session self-clears on the
very next keystroke, click, or idle timeout regardless. Not worth
blocking on a headless-test-only gap when the implementation already
follows the documented API contract.

**To close this out:** confirm via live UAT that Alt+Tabbing away from
the Duet window (or otherwise moving OS-level focus elsewhere) clears
an active quick-search session the next time the window regains focus.
If it doesn't, the bug is in the `on_focus_out` wiring itself, not the
test gap.

## FR-NAV-09: RTL (Arabic/Hebrew) path segments render in logical order in the path bar

**Found during:** S-6 (text input spike), scoped into T-4.3.4 (path bar).

**Behavior:** `gpui-component` 0.5.1's `Input` performs no BiDi visual
reordering: an RTL run inside the path bar's editable field is drawn in
logical (typing) order, so a Hebrew or Arabic directory name reads
backwards on screen while being edited. The breadcrumb face (plain text
elements) has the same limitation for the same reason. Navigation is
unaffected: the bytes round-trip exactly (S-6 verified paste, cursor and
IME-range plumbing on 4000-character and RTL paths), the panel lists the
right directory, and completion matches the right names.

**Root cause:** the widget's text layout is logical-order-only
(`documentation/spikes/S-6.md`, confirmed via `bounds_for_range`). Not
fixable from `duet-ui`: R-G7 forbids reaching past the façade, and the
fix belongs in the vendored widget's shaping.

**Why deferred:** correctness holds; only rendering of a minority of
paths is affected, and the fix is upstream work with a full
gpui-component bump behind it (ADR-003).

**To close this out:** re-test the S-6 RTL cases at the next
`gpui-component` bump; if still wrong, file upstream or patch the
vendored widget the way ADR-007 does for gpui.

## FR-NAV-09: CJK IME composition in the path bar is unverified headlessly

**Found during:** S-6, carried into T-4.3.4.

**Behavior:** unknown, not known-bad. GPUI's Wayland `zwp_text_input_v3`
and X11 XIM plumbing is present and S-6 proved the marked-text API works;
whether a real ibus/fcitx composition sequence lands correctly in the path
bar can only be checked by a person typing one.

**Why deferred:** the headless test platform implements no text-input
protocol, so no automated test can claim it.

**To close this out:** manual UAT step -- with ibus engaged, type a
pinyin/romaji sequence into the path bar, pick a candidate, confirm the
committed text and that `Enter` navigates to the matching directory.

## FR-NAV-05: the column configuration menu is mouse-only

**Symptom:** T-4.2.4's add/remove-column menu opens on a right-click
on any table header cell (and columns are reordered by dragging a
header, resized by dragging the handle between two headers). There is
no keyboard route to any of the three: no default binding opens the
menu, and no `columns.*` commands exist for the command palette.

**Root cause:** Total Commander itself has no default accelerator for
column configuration (`docs/keymap-tc.csv` lists none -- it lives under
Configuration > Options > Custom columns), so T-4.2.4 had nothing to
adopt, and the `gpui-component` popup menu is anchored to a mouse
position. The layout *model* (`crates/duet-ui/src/columns.rs`) is
keyboard-agnostic already; only the entry point is missing.

**Why deferred:** the WBS row's ACs (survives restart, smooth
drag-resize, correct sort indicator) are all met by the mouse path, and
FR-NAV-05's "named layouts switchable by keyboard" is T-4.2.5's Ctrl+4..9
custom-view slots, which need view modes first. Adding palette commands
(`columns.toggle_ext`, `columns.reset`, ...) is a small follow-up once
the command palette's command registry is the natural home for them.

**To close this out:** register `columns.toggle_<key>` / `columns.reset`
commands in the palette (and, if TC users ask, a default chord), plus a
keyboard-driven reorder (Ctrl+Shift+Left/Right on the sorted column, say).

## FR-CFG-04 / T-4.2.6: file icons are type icons only, from a theme read once at startup

**Symptom:** every entry gets the icon its MIME type (by name, via
shared-mime-info's `globs2`) or its kind (folder, symlink, special file)
maps to in the XDG icon theme. Nothing else is drawn: no emblems (a
symlink shows `inode-symlink`, never its target's icon; an unreadable
or read-only entry gets no overlay), no per-file sniffing (an
extension-less script is `text-x-generic`), and no `.xpm` icons (no
decoder; modern themes ship SVG/PNG). Changing the desktop's icon theme
or `appearance.icon_theme` takes effect on the next launch, not live.

**Root cause:** scope. T-4.2.6's ACs are type icons for common types,
NFR-05 scrolling, and a bounded atlas; emblems, magic-byte sniffing and
thumbnails are design.md §9.8's later `duet-meta` tasks (T-9.1.5 for
thumbnails), and live theme reload needs the settings watcher that
`appearance.*` keys don't have yet (they are all read once at startup).

**Why deferred:** the panel is already correct for the overwhelming
majority of entries; each of the gaps is its own bounded task with its
own AC and none blocks the view-mode work that follows.

**To close this out:** emblem compositing (a second `img` layered in the
16 px slot) once `duet-meta` reports link targets and permissions per
entry; hook `appearance.icon_theme` to the config watcher and rebuild
the `IconCache` (drop every image, clear the memo) on change.

## FR-NAV-04 / T-4.2.5: view-mode gaps -- Tree has no selection or quick-search, Thumbnails show type icons

**Symptom:** in Tree mode the selection keys (Insert, Space, `*`,
Ctrl+A, Shift+arrows) and typed quick-search do nothing -- the tree
navigates directories, it doesn't select entries; the listing they
would act on is the hidden one. Thumbnails mode draws each entry's
64 px *type* icon, not a rendering of the file. Switching the desktop
between light and dark keeps the current mode; there is no per-mode
column layout for Brief/Thumbnails (they have no columns).

**Root cause:** scope. T-4.2.5's brief says "Thumbnails (placeholder
icons for now)": real thumbnails (freedesktop cache, decoders,
sandboxed `.thumbnailer` subprocesses) are T-9.1.5. Tree is a
directory chooser in TC as well; selecting inside it is not a TC
behaviour this task set out to copy.

**Why deferred:** each list mode already carries the whole selection/
quick-search model; the tree deliberately doesn't, and a thumbnailer
pipeline is its own multi-day task with its own safety requirements
(design.md §11: untrusted decoders in subprocesses).

**To close this out:** T-9.1.5 swaps the icon slot in
`FileTableDelegate::list_cell` (`CellStyle::Thumbnail`) for a thumbnail
image once one is cached; if UAT wants it, `Space` in the tree could
mark a directory for the next operation the way TC's tree `Space`
computes its size.

## FR-TOOL-08 / T-5.3.4: associations are read once per session; "Open With" has no default key

**Symptom:** a `mimeapps.list` or `.desktop` change made while Duet
runs (installing an application, changing a default in GNOME Settings)
is not seen until the next launch. "Open With" is reachable from the
row context menu and the command palette (`file.open_with`) only. On a
selection of mixed types the chooser lists only applications that
handle every type; there is no "open each with its own default" entry
in the chooser itself (that is what "Open" does).
`DBusActivatable=true` entries are started through their `Exec` line
rather than D-Bus activation, and the desktop-specific
`<desktop>-mimeapps.list` variants are not consulted.

**Root cause:** scope. The association tables are a process-wide
`OnceLock` loaded on the first launch; there is no watcher on the XDG
directories yet. Total Commander has no default chord for "Open With",
so T-5.3.4 adopted none. D-Bus activation would add a bus dependency
for a result that is identical for a file manager (GLib itself falls
back to `Exec` when the bus name isn't owned).

**Why deferred:** all four of T-5.3.4's AC cases work with the tables
as loaded at startup; a reload is a convenience, not a correctness
gap, and the same watcher will serve the icon theme (T-4.2.6's note).

**To close this out:** watch the `applications/` directories and
`mimeapps.list` with the config watcher and drop the tables on change;
if UAT wants a chord, bind `file.open_with` (Shift+Enter is free and
TC uses it for "run with parameters", which is close in spirit).

## FR-CFG-05 / T-5.3.3: the file clipboard is Wayland-only; X11 sessions exchange text paths

**Symptom:** under X11 (or XWayland), Ctrl+C in a panel puts the paths
on the clipboard as plain text only; other file managers see no file
list, and Ctrl+V in Duet only pastes if the clipboard text is a list of
absolute paths or `file://` URIs. Under native Wayland (Duet's target
session) `text/uri-list` and the GNOME/KDE cut markers are offered and
read.

**Root cause:** gpui's X11 backend serves the selection through the
`x11-clipboard` crate, whose `store` owns a single target; offering
several MIME types needs a custom ICCCM selection owner (with `INCR`
for large lists) -- S-2 already priced that as unbudgeted X11 work.

**Why deferred:** every desktop in the platform matrix's primary row
runs Wayland; X11 interop is a real gap for the X11+i3 row only.

**To close this out:** replace the `x11-clipboard` `store` path in the
vendored gpui with a selection owner that answers `TARGETS` with every
custom type (and the text types), the same DUET PATCH shape as the
Wayland one.

## FR-CFG-05 / T-5.3.3: copy names / copy paths also write PRIMARY

**Behaviour:** `clipboard.copy_name` and `clipboard.copy_path` put the
names or paths on the clipboard *and* on the PRIMARY selection
(design.md Appendix A.4), so Shift+Insert or a middle click in a terminal
pastes them. A PRIMARY selection the user made elsewhere (text selected
in another window) is replaced. File copies (Ctrl+C, Ctrl+X) leave
PRIMARY alone.

**Limits:** on Wayland, PRIMARY is set through the compositor's
primary-selection protocol using the serial of the last input event. A
command picked from the palette with the mouse only can leave that
serial stale, and a compositor may then ignore the PRIMARY write; the
clipboard itself is still set. Some compositors do not offer PRIMARY
at all.

**To close this out:** if users ask, a setting to turn the PRIMARY
write off; a live check of the mouse-only palette path on GNOME and KDE.

## FR-TOOL-06 / T-5.3.5: the command line's Enter captures output in a pane, not a terminal

**Symptom:** TC runs a console command typed in its command line in a
console window; Duet's Enter runs it in a capture pane above the line.
Since the G3 UAT fix the pane answers prompts: the unterminated prompt
is the pane's last line and a separate **answer field** takes the
command field's place (prefix `input ›`, placeholder "Enter sends
input, Ctrl+C stops “…”"). Enter sends its text to
the command's stdin (echoed after the prompt; `••••` and a masked field
when the prompt asks for a password, passphrase, PIN or token), Ctrl+D
ends its input, and Ctrl+C with no text selected stops the command
(SIGINT to its process group, SIGKILL on a second press; with a
selection in an unmasked answer it copies, and the footer says the next
press stops the command). The answer field is created fresh for every
answer and dropped when the command exits, so an answer is never in the
command history, the command field, completion, or an undo stack, and
Shift+Enter, Tab, Up/Down and Ctrl+Enter do nothing in it; a masked
answer can't be copied or cut. If the command ends while an answer is
being typed (text in the field, or a key in the last second), the field
stays, masked if it was, as "not sent" until Enter or Esc discards it,
so the rest of the keystrokes never run as a command. Esc drops typed
text (a fresh field), then hides the pane; if it hid the pane, the next
Enter shows it again. What the pane still cannot do:

- **Lines entered while a `cd` is on its way wait and then run one by
  one**, and so do lines entered while others still wait ("Next: …"
  above the field). Once none waits, what is typed while a command
  runs is that command's input again, as in a terminal: a line typed just
  after the last waiting one started goes to it, not into the queue. The
  waiting lines don't start by themselves once something was typed since
  the last Enter, even if it was cleared again, because a command takes the
  keyboard for its input: the label says so, and Enter (also in the empty
  field) starts them. Tab completes nothing while a `cd` or lines wait.
- **A password typed ahead**, straight after a slow `cd` and before the
  command that will ask for it even runs, is a waiting line like any other
  at first, and shown as one. As soon as a command before it shows a
  password prompt (the words above), or leaves one behind, or `sudo` or
  `doas` prints any message of its own, all the lines still waiting are
  dropped: not run, not in the history, and no longer shown ("2 lines were
  not run: …"). That is a guess from the output, and in these cases the
  password does run as a command, or is kept in the history:
  - other programs that ask in other words or another language, or fail
    without a prompt that Duet can see (`ssh`, which wants a terminal);
  - a program left in the background (`… &`) that asks after its command
    line has ended: the next line has started by then;
  - `sudo` that still remembers the password and doesn't ask: the line runs
    as a command, as it would in a terminal;
  - the `cd` fails, or Esc or Ctrl+C gives the lines up before the command
    has asked: they are listed as "Not run", and Up recalls them.

  The history file is readable to its owner only (`0600`).
- **The command line holds one line.** Pasting several is refused with a
  notice, in the answer field too; line breaks at the ends are dropped. A
  file name with a line break in it can't be inserted. Undo and Redo work
  within the line being typed and put the cursor at its end; they don't
  bring back a line that was entered (Up does).
- **A line that can't run leaves the field** (its `cd` failed or was
  given up, Ctrl+C on a command before it, the panel shows another folder
  by then, or the panel is in an archive). It is shown above the field as
  "Not run" until Up has recalled it. It doesn't go back into the field: the next
  line typed would be joined to it.
- An answer typed **before its prompt arrives** is not masked (the mask
  follows the prompt), and a prompt that ends in a newline, or that
  doesn't match the words above, never masks: such a password shows on
  screen as typed. It is still never saved or run as a command (the
  answer field doesn't feed the history), but it is echoed in the pane.
- A masked answer field always survives the command's exit as "not
  sent" (even with nothing typed, e.g. a `read -t` that timed out),
  until Enter or Esc discards it. **Memory only:** gpui-component's
  input and its right-click menu reference each other, so a dropped
  answer field is never freed. Duet empties it before dropping it, but
  the widget's undo history (with the typed text) can't be cleared from
  outside and stays in process memory, unreachable from the UI, until
  Duet exits.

- The command has **no terminal** (it runs in its own session), so
  anything that needs one fails with its own message instead of
  prompting: `sudo` asking for a password ("a terminal is required"),
  `ssh` password prompts, `vim`/`less`/`top` and other full-screen
  programs. `bash`'s `read -p` prints its prompt only on a terminal, so
  the prompt text is missing there (the answer still works).
- **Signals reach only the command's process group.** Something it
  started that left the group (`setsid`, a daemon, a program that makes
  its own group) survives Ctrl+C and the second, killing press; a job
  left in the group by `cmd &` can't be signalled once the shell has
  exited (the group id is only trusted while the shell is unreaped).
  Neither is claimed killed: the second press shows `^C (kill sent)`,
  and the exit adds "The command exited; something it started is still
  running and writing here." (or "…still running in the background.")
  while its output keeps arriving. A command that traps SIGINT needs the
  second press. With `dash` as the shell, a Ctrl+C in the
  first instant of a command (before the shell has started the
  program) can be absorbed by dash, which catches SIGINT in `-c` mode;
  the second press (SIGKILL) always works. Any terminal running dash
  has the same race, and `fish` can lose a Ctrl+C that comes while it is
  just being started. The lines waiting behind the command are given up
  on the first press all the same.
- Output is plain text (no colours, no cursor control): the last 2000
  lines, each cut at 4 KiB; a `\r` progress bar shows only its latest
  state.
- After a non-zero exit (other than a Ctrl+C), the footer reads "Exit N.
  Needs a terminal? Up, then Shift+Enter runs it in a window." (Shift+
  Enter is TC's behaviour). Alt+F8 focuses the line and recalls the
  newest entry and Ctrl+` toggles focus between panel and command line;
  there is no scrollable history *dropdown* as in TC's command line.
- Shift+Enter's window: Ctrl+Z does nothing in it (SIGTSTP is ignored,
  so the tab can't freeze); keys typed while the command ran are
  discarded, then any key closes it (Ctrl+C and Ctrl+Z included);
  Ctrl+C at the command, a non-zero exit, a signal and closing the
  window all end cleanly. Its `[exit N] Press any key to close.` line
  is not translated (it is printed by a shell script outside Duet).
- A command still running when Duet quits gets SIGHUP, as when a
  terminal closes; one that ignores SIGHUP keeps running.

**Root cause:** scope. The capture pane is a pipe reader, not a PTY;
the real terminal (T-9.1.11, `alacritty_terminal`) is where interactive
and screen-oriented commands belong, and Shift+Enter hands such a
command to the user's terminal emulator.

**Why deferred:** the AC (`make` from the panel, Ctrl+Enter, persistent
history) is met; prompts are answerable in the pane and full-terminal
commands have a working route (Shift+Enter).

**To close this out:** run Enter's command on a PTY once the embedded
terminal (T-9.1.11) exists, or route lines that need one there; the
history dropdown as a `List` overlay reusing the hotlist pattern when a
TC user asks for it.

## FR-TOOL-01 / T-5.3.6: the viewer's gaps -- detection, wrapping, persistence, zoom

**Symptom:** (1) a legacy single-byte file that isn't valid UTF-8 opens
as windows-1252; Cyrillic or Hebrew text in another code page shows
mojibake until Ctrl+E (`view.set_encoding`) cycles to the right one
(UTF-8, windows-1252/1251/1255, KOI8-R, UTF-16 LE/BE). (2) Wrap mode
counts characters, not display cells, so a row of CJK or emoji wraps a
little late. (3) A UTF-16 surrogate pair that straddles a 4 KiB chop in a
long line shows as two replacement characters (UTF-8 seams are
repaired). (4) Wrap, hex width, offset base and the encoding override
reset when the viewer closes; nothing is saved to `settings.toml`. (5)
Find-next/previous live in the find bar (Enter / Shift+Enter) and the
palette (`view.search_next/prev`); there is no body key for them, since
Appendix A gives F3 to "close". (6) Images fit the window; there is no
zoom or pan. (7) The file is shown as it was when opened; a growing log
needs Ctrl+PgDn/PgUp (or reopen) to show new data.

**Root cause:** scope. `chardetng` is a new dependency and the manual
cycle covers the AC ("encoding override works"); cell-width wrapping
needs `unicode-width`; the rest are small features past the task's AC.

**Why deferred:** the AC is met and measured (see `task.md`); each gap
has a working route.

**To close this out:** `chardetng` behind the heuristic; `unicode-width`
in `text::wrap_pieces`; a `[viewer]` settings section; `n`/`Shift+N` or
a confirmed TC Lister key for find-next once Appendix A's F3 row is
verified hands-on; zoom/pan in image mode (T-5.3.8's quick view will
want the same); a reload on Ctrl+R / F2 as TC's Lister does.

## FR-TOOL-02 / T-5.3.8: quick view is not persisted and previews files only

**Symptom:** (1) Ctrl+Q's preview is gone after a restart; `session.json`
records the panels' tabs, not that one of them was a quick view. (2)
While the preview is up, the replaced panel's tab strip is hidden; its
tabs and directory still exist (F5 still targets its directory) but
cannot be switched until Ctrl+Q restores it. (3) A directory under the
cursor shows a label with its name, not a listing or an entry count.
(4) The preview inherits the viewer's own gaps (encoding fallback, wrap
by characters, no image zoom). (5) In the Tree view (Ctrl+F10) the
cursor lives in the tree widget, which the preview does not observe;
it follows the table's last cursor instead. (6) Esc closes the preview only
from inside it (Tab goes there); in the file panel Esc is the panel's own,
and Ctrl+Q closes the preview from both. Its bottom line names the keys that
work where the keyboard is. Not compared hands-on with Total Commander.

**Root cause:** scope. Persisting the mode needs a per-panel field in the
session model; a directory preview needs a listing off the UI thread,
which is T-5.3.7's search/listing plumbing or a `DirectoryModel` read.

**Why deferred:** the AC (cursor movement updates the preview without
stutter; large files preview lazily) is met: the update is debounced and
read on the worker thread, and the embedded viewer builds no index.

**To close this out:** a `quick_view: Option<side>` in `session.json`;
a lazy entry count or first-page listing for directories; keep the tab
strip visible above the preview if a TC user misses it.

## FR-TOOL-04 / T-5.3.7: search is local-only, and a fed listing is not a saved place

**Symptom:** (1) Alt+F7 does nothing on a stock GNOME session: Mutter
grabs `<Alt>F7` for "move window" (`org.gnome.desktop.wm.keybindings
begin-move`) before the application sees it. F9 opens the same dialog
(design.md Appendix A.4) -- TC's F9 opens a menu bar Duet does not have
-- as does the palette's `tool.search` row; the palette lists only the
TC chord. (2)
Search walks the local filesystem only, not other VFS backends; for
archives see the next section. (3) A regex content search
is UTF-8 only (the dialog refuses a regex with another encoding chosen);
the UTF-16 and code-page encodings apply to literal text. Whole words
use ASCII word boundaries and apply to the UTF-8 form only. A match
cannot span a line break, and a line longer than 1 MiB is searched in
1 MiB windows overlapping by 4 KiB, so a match longer than 4 KiB inside
such a line can be missed. (4) With "binary files: skipped", a UTF-16
file without a byte-order mark counts as binary. (5) Attribute filters
are the kind (files/directories), hidden and symlink switches; there is
no permission, owner or "executable" filter. (6) A fed listing is not
persisted: after a restart the tab shows the search root's own listing.
It is not in the tab's history either -- Back after leaving it returns to
the root's listing, not to the results. A reread (Ctrl+R, or the refresh
after a job) drops entries that are gone but does not add new matches;
search again for those. That includes an entry renamed with Shift+F6
(which renames it in its own folder): it drops out of the listing. (7) Saved search definitions (FR-TOOL-05, P2)
and a "search in results" mode are not implemented. The result list
shows names, sizes and dates, not the matching line. F3 there views the
one result under the cursor: Ctrl+PgDn in that viewer does not go to the
next.

**Root cause:** scope. GNOME's grab is outside the application;
archive search is its own WBS row; VFS-backed traversal needs the async
`FileSystem` trait on the walker's hot path; translating an arbitrary
regex into UTF-16 or a code page is not something the regex engine
offers; the rest are features past the task's AC.

**Why deferred:** the AC is met and measured (`task.md`): content search
of a 5 GiB tree streams its first hit well inside 500 ms, and a fed
listing works with F5/F6/F8, Enter, F3, Ctrl+Q and the clipboard,
because its entries resolve through the same `current_dir.join(name)`
as a listed directory's.

**To close this out:** show Duet's own additions (F9) in the
palette next to the TC chords; a `FileSystem`-based walker
for remote backends; per-encoding regex translation for the common
subset (literal runs plus classes); a `fed` record in `session.json`;
FR-TOOL-05's saved definitions on top of `SearchSpec`.

## FR-TOOL-04 / T-6.1.11: searching inside archives

**Found during:** T-6.1.11, step 1 (branch `feature/phase-6-archive-search`),
2026-12-25.

- **Off by default,** as in Total Commander. Alt+A in the dialog (Duet's own
  key) turns it on, and the dialog then says what it costs. It stays on until it is
  turned off or Duet is closed, like the dialog's other switches.
- **Results in archives can't be fed to a panel yet.** Alt+L lists the
  results on disk, and says how many it left out: in a notice, and in the
  panel's header for as long as the list is shown. If all the results are
  in archives, it feeds nothing and says why.
- **Going to a result opens the archive as the panel would.** What changed
  since the search is said, and the panel goes as far as there is a way:
  to the nearest folder in the archive, or to the folder around it, there
  onto the archive if it can't be opened. A file
  replaced by another of the same name is not told apart.
- **A panel can fail to open an archive the search went into,** and says
  why: it holds the lists of the archives that are open, and a search has
  memory of its own.
- **The list of archives not fully searched has the first 1,000,** and says
  how many there are.
- **Only files that Enter opens as a folder are looked into,** by name.
  Packages and documents that are zip or ar files inside (`.deb`, `.jar`,
  `.docx`, `.epub`) are not, nor is an archive without its extension. One
  that is excluded, as a file (`| old.zip`) or as a folder (`| old.zip/`),
  is not either.
- **Archives with a password are left out,** and counted. The names in
  them are searched unless those are encrypted too.
- **A few archives that a panel opens are left out:** those that take more
  than 288 MiB to unpack, or 256 MiB for their list of files (some 900,000
  entries), so that a search never takes the memory of an open panel; and
  those whose temporary copy needs the last tenth of the disk.
- **`.rar` files are not searched** (RAR is not registered). What to know
  before it is: a search runs at most two of the four programs, for an
  archive and for one that it is in, and never ends a panel's. But what
  such a program could take is counted as it is for a panel, and a search
  has 288 MiB: compressed files of RAR 4 archives (388 MiB each) and those
  with a dictionary over 160 MiB would be left out, and a RAR archive in
  another only read if both dictionaries are small.
- **An archive that unpacks to too much is searched in part:** the limits on
  size and expansion (`[vfs]` in `settings.toml`) apply to all archives
  inside one file together.
- **An archive with two names** (a hard link, or a followed symbolic link)
  is searched once, under the name found first.
- **Links inside an archive are never followed,** also with "follow
  symlinks": what they lead to is in the same archive.
- **A damaged archive is given up after 16 files that cannot be read.**
- **An archive with entries Duet does not list is reported as searched in
  part,** with their number: names that are absolute or lead out of it
  (`../`), and names that occur twice. The last is common in `.tar` files
  that were appended to, where only the newest version is searched.
- **A search ends after a million hits, or 512 MiB of them** (with their
  paths and details), on disk as in archives, since the dialog keeps them
  all. It then says "the first ... found", and a panel fed with them
  "first ... of ...". A narrower mask finds the rest.
- **Feeding a panel a million results holds the window for about 0.6 s**
  (measured in release), while the panel makes the text of its rows, as it
  does for any folder of that size. The list itself is made and sorted
  beside it (about 1 s; Esc gives up).
- **Archives are searched one at a time, after all folders,** so results
  from them come last.

## FR-OPS-01: what a copy or move does not carry over, and says so

**Found during:** the Gate G3 audit (2026-12-02), which found that copy
and move left out every symlink and special file and still reported
success. Fixed the same day: symlinks are recreated, and everything
below is *reported* in the job's report instead of passed over. These
are the remaining differences from `cp -a` / `mv`.

- **Fifos, sockets and device nodes are not copied.** Each one ends the
  job "completed with skips" and is listed with its reason ("named pipe
  (fifo): special files are not copied; left out of the copy"). In a
  move to another filesystem it stays where it is, and so does every
  directory above it (reported too, as "not empty yet"); everything else
  in the tree is moved. A move within one filesystem is a rename and
  carries them like anything else.
- **A recreated symlink does not keep the source link's own timestamps
  or owner.** Its text is exact; its mtime is the time of the copy and
  its owner is whoever ran it. Regular files and directories keep both,
  as before.
- **A symlink whose target is not valid UTF-8 is reported, not
  recreated.** `FileSystem::symlink` takes the target as text.
- **A name conflict on a symlink is asked about with less to go on.**
  The existing conflict machinery handles it (skip, overwrite, rename,
  auto-rename, abort all work), but the prompt shows the destination's
  metadata on both sides, and "overwrite if older" / "if different size"
  decline to overwrite: a link has no content to date or measure. This
  is how the create-symlink command (T-5.2.7) already behaved.

**Why deferred:** each is a deliberate limit, not an oversight. Special
files have no faithful copy (a pipe has no content, a socket belongs to
the process that bound it, a device node needs privilege). Stamping a
link's own metadata needs a `set_meta` that is guaranteed never to
follow the link: `LocalFs`'s mode change does follow one (Linux has no
`lchmod`), so a plan that aimed a `SetMeta` at a link would alter a file
outside the copy.

**To close this out:** give `FileSystem::set_meta` a no-follow contract
(or a separate link-metadata call using `utimensat`/`fchownat` with
`AT_SYMLINK_NOFOLLOW`, never `chmod`) and plan it after each `Symlink`;
take symlink targets as bytes end to end; for special files, decide
whether recreating fifos (`mkfifo`, no content involved) is wanted --
sockets and device nodes should stay reported.

## T-5.1.8: what the write-protected prompt does not ask about

**Found during:** closing the G3 audit's T-5.1.8 deviation (2026-12-17).
A permanent delete now asks, as `rm` does, before it removes a selected
file the user cannot write ("Delete them too / Skip them / Cancel", Skip
focused). What it still does not ask about:

- **Files inside a selected directory.** Only the selected items are
  checked. A selected directory is removed whole, write-protected files
  inside it included, after the usual non-empty warning; `rm -r` would
  ask about each one.
- **A file whose directory is write-protected.** Removing it fails with
  `EACCES` whatever its own mode, and that goes to the job's report, not
  to a prompt; deleting it needs elevation (FR-OPS-13, T-9.1.13).
- **Files in an archive or on a remote host.** The check is the local
  process's `faccessat`, which says nothing about who may write there.
- **Trash.** Trashing is a rename and never asks.
- **One answer for all of them.** TC asks per file (Delete / All / Skip /
  Skip all); Duet asks once about all selected write-protected files
  (design.md Appendix A). To treat one differently, deselect it.
- **A selected folder that a skipped file is in** (in search results or a
  branch view) stays with it, whole: what else is in it goes only if it is
  selected itself. The prompt, the dialog and the job's report say so.
- **"Re-run failed and skipped" leaves a skipped write-protected file
  out** on purpose: skipping it was the user's answer. Its report line
  says to delete it again, which asks again.

**Why deferred:** a directory is one recursive removal, through
`duet_vfs`'s fd-relative walk, which is what guarantees a delete never
follows a symlink out of the tree. Leaving one file behind inside it
would mean planning one path-based removal per entry instead, which
gives up that guarantee against a symlink swapped in during the delete.

**To close this out:** give `RemoveKind::Recursive` a set of entries to
leave in place (and their parent directories), enforced inside the
fd-relative walk; then have the planner walk selected directories with
`faccessat` relative to the same fds and report what it finds.
## T-5.1.8: a folder with a drive mounted in it cannot be deleted

Until 2026-12-26 a permanent delete of such a folder emptied the drive (defect
86 in `docs/crash-safety.md`). Now Duet deletes nothing and names the drive,
also where a folder or file is mounted in another (a bind mount), for the trash,
when the trash is emptied, and for F6 to another drive. Unmount it first. What
follows from that:

- **Nothing of the selection is deleted**, also not the items without a drive in
  them. Only the first drive found is named.
- **A mounted drive itself cannot be deleted or moved to another drive.** F6 on
  it used to move everything on it. Copy it, or go into it and move what is there.
- **F6 on the same drive still takes the folder**, and the drive stays mounted in
  it, at the new place. Nothing on it is touched, but the next mount goes to the
  old place.
- **A drive mounted while the folder is being deleted** is left alone, but what
  was deleted before is gone. The report says so.
- **A drive mounted between the plan of a move and the move, over a folder with
  files of the same names:** those files are moved in place of the ones below.
  They are at the destination, and nothing else on the drive goes.
- **A folder that is mounted in two places**: a drive inside it is seen only at
  the place where it was mounted. Deleted by the other one, the folder loses
  what is beside the drive, and then reports "Device or resource busy". The
  drive stays whole.
- **A mount Duet cannot see** (in another mount namespace, as a container has) is
  not found. Nothing on it is deleted either: what goes is what was there below
  it.

## FR-OPS-04: the default conflict policy applies to F5/F6 only

**Found during:** the G3 fold-in (2026-12-17) that made the F5/F6
dialog's conflict choice reach the engine. Before it, the dialog always
handed the job the live prompt, which the engine asks before the
job-level default, so the choice in the dialog and
`operations.default_conflict_policy` never applied. Fixed for F5/F6:
Ask (the default) prompts, any other choice applies without a prompt.
What remains:

- **Paste (Ctrl+V) always asks.** It does not read
  `operations.default_conflict_policy`; every conflict opens the prompt.
  (Dragging files into or out of Duet does not exist yet, see T-9.1.12.)
- **`rename` in settings behaves as `ask`.** The new name is typed into
  the prompt, so there is nothing to apply without one.
- **A policy from settings that has no dialog key cannot be picked again
  in the same dialog.** With `overwrite_if_older`,
  `overwrite_if_different_size` or `abort` configured, the dialog opens
  on it; Ctrl+0..3 switch to Ask, Skip, Overwrite or Auto-rename, and
  going back means reopening the dialog.

- **The setting is read once at startup.** Unlike most of
  `settings.toml`, a change to `operations.default_conflict_policy` is
  not hot-reloaded; it takes effect on the next start (the same holds for
  `operations.confirm_delete` and `delete_default`).
- **A configured `overwrite` makes a plain Enter in F5/F6 overwrite.**
  That is what the setting asks for; the dialog shows the choice in the
  warning text colour, and Ctrl+0 switches that job back to Ask.

**Why deferred:** each errs on the side of asking, which never changes
a file unasked; the dialog keeps one key per common choice. Hot reload
needs a `duet_config::watch` subscription for `[operations]`, which no
operations setting has yet.

**To close this out:** read the setting in `Workspace::enqueue_transfer`
the same way the dialog does (`ConflictChoice::engine_inputs`), give the
dialog a cycling key or a dropdown over every policy, and refresh
`[operations]` from a settings watch.

## FR-OPS-04: an entry cannot be copied or moved onto itself

**Found during:** review of the G3 fold-in above (2026-12-17). Nothing
stopped a copy or move whose destination is the source itself -- the
same path (both panels in one directory), a second hardlink, or the same
directory through a bind mount or a symlinked directory. With Overwrite,
a move across a bind mount (`rename(2)` fails with `EXDEV` there, though
`st_dev` is the same) would copy the file onto itself and then remove the
source: the only copy.

**Now:** the planner compares each top-level source's `(dev, ino)` with
its destination's and refuses the whole plan with "… are the same file;
nothing can be copied or moved onto itself" (the dialog stays open), as
Total Commander does. On a drive that does not number its files (inode number
0, some FUSE drivers) the folders decide, with every symlink resolved. Where
they cannot be told apart either (two paths that differ only in case, or on
different mounts of one drive), the plan is refused with "it cannot be told
whether … is the same file", also when it is another file. What this changes
and what is left:

- **On a drive without file numbers one folder can pass for two.** Paths on one
  mount that differ in more than case count as two folders. That is wrong where
  the driver itself shows a folder under two names: DOS short names
  (`PROGRA~1`), or a driver that follows links itself. The file is then not
  recognised as the same one. No driver that does both is known.
- **Before Linux 5.8 the kernel does not say which mount a path is on.** There
  every copy or move within a drive without file numbers is refused if its
  destination has an entry of that name already, whatever is chosen for
  conflicts. Remove or rename that entry first.
- **Duplicating a file in its own directory needs a new name.** F5 with both
  panels on one directory used to reach the conflict prompt, where
  Auto-rename made a copy named `a (2).txt`; it is an error unless a new
  name is typed in the F5 field, as in TC. A folder cannot be duplicated this
  way: the path typed for it is always the folder it goes into.
- **Only top-level sources are checked.** Below them, an entry and its
  destination are the same inode only if their parents already were (and
  the plan was refused), or if a second hardlink of a file in the source
  tree already sits at exactly the matching destination path. That last
  case is not guarded.
- **A folder into itself or one of its own folders** is refused too
  (2026-12-25, `crates/duet-ops/src/destination.rs`), and with it the whole
  job, before anything is touched: also through a link, a bind mount or
  another spelling of the path. What is left:
  - On a drive that gives all its folders one number, two folders with the same
    time count as one, so a copy can be refused that would have been possible.
  - One storage mounted twice under two device numbers (sshfs or rclone twice)
    is not recognised here, nor is a folder that comes to be inside the source
    after the job was planned. A rename fails then ("Invalid argument"); a copy
    ends, because its list of files is made first, but leaves a copy inside the
    folder.
  - The folders above the destination are looked at under every mount of its
    drive. If one of those paths leads through a network mount that hangs, so
    does the check, and a cancel takes effect only once the drive answers.
- **A destination that is not there is made** (2026-12-25), without a question.
  The folders stay if the job is cancelled. For a single file (or a link) the
  last part of the path is the file's new name instead, unless there is a folder
  of that name or the path ends in `/`; the folders above it are made. The
  dialog says so under the field ("A new path is a file's new name. End it with
  / to make a folder."; for a folder and for several items "A missing folder
  will be created."); it does not look on the disk to say which of the two it
  will be. Only what was typed is made: the folder the field starts with, and the
  one of a paste, has to be there still and to be the one the panel shows, or
  nothing is done and the message says so. `..` after a folder that is not there
  is refused; spaces and line breaks around a typed path are left out, and `~` is
  the home folder. What is left:
  - A path typed instead of the one in the field is made whatever was there
    before: `/run/media/me/stick/new`, typed when the stick is out, is made on
    the system's drive if that can be written to. There is no warning, although
    a panel, the hotlist or the drive list may know that a drive was there.
  - If a drive was taken out and its folder is on the computer's own disk now,
    Enter in the dialog does nothing until the drive is back; Esc and a new F5 or
    F6 is about what the panel shows then. That is so too in the rare case that
    the folder was meant to be there: the panel listed the drive, it was unmounted
    on purpose, or `/home` was mounted again under another number.
  - A drive that was mounted again since the panel listed it (a network or cloud
    folder, an encrypted drive unlocked again, a stick plugged in again) counts as
    another one, since only its number tells them apart. The dialog says so, and
    the next Enter goes into the folder that is there then. After a paste, paste
    again.
  - Files that were cut in another program are not compared before the paste:
    what has their names by then is moved. Only what was cut in Duet is known.
  - FAT and exFAT keep a folder's time of birth in steps of 10 ms, and nothing
    else tells two folders there: one that took the place of another within that
    time counts as the same.
  - The top folder of a FAT32 stick has no number of its own and no time of
    birth. If a stick is taken out and another one put in at the same path and
    under the same device number after the panel listed the first, but before the
    job is planned, the second counts as the first. (Later the job knows it by
    its mount.)
  - A path that ends in a link that leads nowhere is refused: the link can be to
    a folder on a drive that is away.
  - A new name that differs only in case changes nothing where case does not
    count (FAT, exFAT, a case-ignoring folder on ext4 or tmpfs): Linux takes the
    two for one name, for Shift+F6 as well. The job reports the file as skipped
    and says to rename it to another name first.
  - Between two mounts of one network or cloud storage a move to a new name in
    the same folder is refused like any other move onto that folder. If the
    folder there has the same file under its *old* name and "Overwrite" is
    chosen, the move can be refused too, naming that file.

**To close this out:** let a single folder take a new name in F5/F6 too.

## FR-OPS-04: items of the same name from a flat list are renamed, and the dialog does not say so yet

**Found during:** UX review of the branch view (2026-12-24); it already
affected `main` through Find Files' "feed to panel". F5/F6 from a list
whose items come from different folders put every item into the one
destination under its own name, so `a/mod.rs`, `b/mod.rs` and `c/mod.rs`
all targeted `dst/mod.rs`. With "overwrite all" (Ctrl+2, or the setting)
each replaced the one before, and a move removed each source after its
copy: **one file survived out of three**. Under "ask", the prompt compared
a file with one the same job had copied a moment earlier.

**Now:** the planner gives the second and later items that want a taken
name the next free `name (N).ext` -- `mod.rs`, `mod (2).rs`, `mod (3).rs`,
the numbering Auto-rename uses -- skipping names another item of the job
has and names already in the destination. Directories are renamed whole
(`src`, `src (2)`), never merged; a file and a directory of the same name
likewise. The job's report lists each renamed item ("…/b/mod.rs was copied
as "mod (2).rs": another item in this job is also named "mod.rs"").
Behind that, the executor never overwrites what the job itself wrote,
whatever the policy: such a conflict fails that item and, in a move,
keeps its source. What is left:

- **The F5/F6 dialog does not warn before the job runs.** The plan carries
  the renames (`Plan::renamed`, its length is the count) but the dialog
  plans only when OK is pressed and shows nothing of it; the report's
  `renamed` list is not shown by the job-report dialog yet either. UI work.
- **Names a filesystem folds together are not renamed at plan time.**
  `README.md` and `readme.md`, or NFC and NFD `café.txt`, are two names to
  the planner. Onto a filesystem that makes them one entry (vfat, exFAT,
  NTFS, an ext4/f2fs casefolding folder) the second item is refused --
  compared by inode, so any folding is caught -- with "… was already
  written by this job …" and stays in its source (a move) or is not
  copied; nothing is lost. Rename one and carry it over again. The same
  happens to two entries of one source folder that differ only in case.
  The check does not trust inode numbers alone (vfat and exFAT give an
  inode another number when it is evicted from the cache and loaded
  again): entries the job created under a name that differs only in case
  are compared again at the moment of the conflict, and on a backend
  without inode numbers a name that differs only in case is refused
  outright. Dots at the end of a name, which vfat and exFAT drop, count
  as no difference either. One gap is left: two names that differ in
  something else (a file really called `LONGFI~1.TXT` next to the
  `Longfilename.txt` vfat gives that short name), with "overwrite" and the
  first copy dropped from the kernel's cache in between. The second then
  replaces the first, whose source a move has removed.

  Covered as well: both twins meeting a file of the user's that was
  already there under one of the names, with "overwrite". Before
  2026-12-24 (and on `main` before this fix) both found "not the job's"
  and both replaced it, so the second replaced the first item's copy and
  a move removed both sources. Every replacing call of a job (overwrite,
  overwrite-if-older/-size, the remove-and-create of a link, symlink or
  folder) now holds a replace turn across "check that what is there is not
  the job's own, then replace it", and one twin replaces the user's file
  while the other is refused. Since 2026-12-24 (second follow-up) the turn
  is the replaced entry's own on a filesystem that keeps inode numbers and
  swaps entries atomically (ext4, btrfs, xfs, f2fs, tmpfs): keyed by the
  entry's identity, so two replaces of one entry under any names wait for
  each other and replaces of different files run in parallel; a copy is
  swapped in with `RENAME_EXCHANGE`, what came out is identified, and it
  is swapped back and the step refused if it is the job's own, removed
  otherwise. Elsewhere -- vfat and exFAT (they renumber an evicted inode;
  exFAT has no exchange), NTFS, FUSE, overlayfs, network filesystems,
  backends without inode numbers, and any destination on another device
  than its folder -- the turn is the destination folder's (the filesystem
  is asked about the folder, so a symlink at the destination that points
  into tmpfs does not change it),
  keyed by its identity alone, since which names a filesystem folds into
  one entry cannot be listed (case, Unicode normalisation, vfat and exFAT
  dropping trailing dots, 8.3 aliases). Prompts are never held under a
  turn, and the ordinary no-replace publish takes none. Not covered:
  another program creating entries in the destination while the job runs.
- **Overwrite-all re-copies of many files into one folder replace one at
  a time -- on filesystems without exchange.** On vfat, exFAT, NTFS, FUSE,
  overlayfs and network filesystems every overwriting publish into one
  destination folder waits for the previous one; copies still stage in
  parallel, and a copy onto an empty destination (no conflicts) is not
  affected. Measured on 10 000 × 4 KiB on tmpfs at concurrency 8 with the
  folder turn (`docs/perf-baseline.md`): about +20–65%, and the same with
  the files spread over 100 folders, because the plan copies one folder's
  files before the next one's. On a remote backend (later) each
  overwriting publish into one folder costs a round trip in series. On
  ext4, btrfs, xfs, f2fs and tmpfs overwrites run in parallel again
  (`RENAME_EXCHANGE`, above): the same re-copy is 3–13% faster than
  before #118 and 25–46% faster than with the folder turn.
- **Overwrite by exchange: a file another program moves into the way.**
  A copy or link that overwrites by `RENAME_EXCHANGE` leaves what it replaced
  under its `.duet-partial-*` name for the instant before that entry is
  identified. The job's own replaces cannot put one of its outputs there
  (they wait for each other's turn), but another program that moves a
  file the job wrote onto the destination in the instant before the swap
  can; the job then swaps it back and refuses the step (anything else
  that is not exactly the file checked under the turn -- another file, a
  directory -- is swapped back too and the replace starts again). If the job is
  also killed in the instant between the swap and the swap back,
  recovery removes the partial and with it that file
  (`docs/crash-safety.md`, `CopyFile` row 5c). Not reproduced outside the
  test that forces it. The allowlist is what keeps vfat and exFAT out:
  an inode renumbered inside the swap window defeats every check by
  inode number (forced in a test, a move then lost a twin in 9 of 40
  runs), so those filesystems keep the folder turn.
- **A folder renumbered while a twin holds its replace turn** (fixed). vfat
  and exFAT can give the destination folder another number inside one
  twin's check-and-rename. The turn is now also the folder's path, so the
  second twin waits all the same. Where the identity cannot be probed at
  all, the turn is one per mount.
- **Which folder a job works in, on FAT and exFAT.** The kernel gives a
  folder there another number each time it loads it, and the next stick gets
  the device number of the one before. When a job starts, a folder with
  another number counts as the one planned for if it is on the same mount and
  was made at the same time; from then on its number is kept (an inotify
  watch, which does not keep the drive from being unmounted). In doubt the
  job is refused and nothing is changed. What remains:
  - A stick that was taken out, or only mounted again, since the job was
    planned is refused, also when it is the same one: a waiting or paused
    job, "Re-run failed" and a resume. The files have to be copied or moved
    anew. If the first job was to overwrite, with "Overwrite": "Overwrite if
    different size" would keep an older file of the same size. If not, only
    what it left unfinished is to be overwritten; "Overwrite" for all would
    replace files it had left alone. An interrupted
    job can be discarded; a partial file it left is then
    not removed, but named. Check the drive before you delete that file or copy
    anew. This goes for jobs in the drive's top folder too.
    Duet does not look at a drive's own id (volume ID) yet, which could tell.
  - A job in the journal of an older Duet has no mount recorded and is
    refused on such a drive, for good. (The same is said of one that was on
    another kind of drive, if a FAT one with that drive's device number is in
    its place now.) If the stick comes back under another device number, it is
    said to be away instead, although the job can't go on there either; it can
    still be discarded.
  - While the drive stays mounted, a folder in the job's place that is another
    one is taken for something to put right (the old one renamed, say), and
    the user is told that the job can be resumed later. If it is the right
    one with another number and no time of birth, that never comes true, and
    the job is to be discarded.
  - Before Linux 6.8 the kernel can give a mount the id of an earlier one.
    There a folder that has another number when the job starts is always
    refused (after a wait in the queue with little memory free, say, or on a
    resume), and a job in a drive's *top* folder does not notice another
    stick in its place, unless it had already started: a delete, a copy with
    "overwrite", "Re-run failed" and a resume then act on that other stick
    (seen on 6.6). Only the drive's volume ID could tell. And a job whose
    folder on FAT was renamed, with an empty one made in its place, is said to
    be lost for good, although it can be resumed once the name is put right.
  - A folder without a known time of birth (dated 1980-01-01 by a camera, or
    `mount -t msdos`) is refused once it has another number at the start.
  - FAT and exFAT keep that time to 10 ms. Two folders made by one program
    can share it, and one put in the other's place on the same drive between
    planning and the start of the job is taken for it.
  - exFAT sets the time anew when something is renamed in the folder, which
    every copy into it does (measured on Linux 6.6, 6.12 and 6.18). If the
    folder also got another number since the job was planned, the job is
    refused ("the drive does not say whether ...").
  - On exFAT a folder with the same number on the same mount is taken for the
    job's whatever its time of birth, which changes by itself there. Another
    folder can only have that number if the kernel gave it out again.
  - A job that gets no watch (the user's inotify limit) compares its folders
    like that for every item, and can stop half way on exFAT.
- **Drives where every name has its own number and case does not count**
  (sshfs to such a server). Two items that are one name there are told by the
  folder's listing: unless both names are in it, the second is refused as
  "already written by this job". Names the server changes in other ways
  (Unicode normalisation) are not recognised there. Simulated only.
- **An archive on a FAT or exFAT drive can be called changed.** The mount
  table compares the container's inode number, so reading from an archive
  whose file was loaded anew can fail with "the archive changed since it was
  opened". Nothing is lost; opening it again helps. Not reproduced.
- **Replacing a file by a folder removes first.** Overwriting with a folder
  removes what is there and then creates the new entry -- two calls, so
  another program can create something in between (the create then fails and
  the step is reported failed), and a crash or a failing drive in between
  leaves neither. A copy, a hard link and a symlink replace in one atomic
  rename. (An older Duet that resumes or discards a job killed while it
  replaced something by a symlink does not remove what has the
  `.duet-partial-*` name there, nor does it name it. After a swap that is the
  user's old file, whole.)
- **A failed rename whose effect is unknown keeps its entry protected.** A
  rename (or hard link) that fails with an error that does not prove
  nothing happened -- an I/O error, a timeout, a retryable error, as from
  a remote backend whose reply was lost -- leaves the entry it may have
  created recorded as the job's own: a later twin is refused rather than
  allowed to replace it. Only a refusal (the name is taken, the source is
  gone, no permission, another filesystem) takes it back.
- **A merge into a directory the job created is still a merge.** A
  `CreateDir` that finds a directory already there merges into it, the
  job's own included (case-insensitive twins); every file that would then
  collide inside it is refused as above.
- **An item listed twice is copied once.** The same path selected twice
  is one item.
- **A name the planner chose that something else takes meanwhile.** The
  item goes to the next free name instead (its copy or rename is
  pre-resolved Auto-rename, whatever the job's policy). For a renamed
  folder the auto-renamed folder is created, but its contents were
  planned under the planner's name and fail there; in a move their
  sources stay.
- **An alternate journaled but never published is skipped.** After a
  crash between the `Landed` record and the publish, the resumed copy
  goes to the next number (`a (3).bin`), not to the alternate the first
  attempt chose.
- **One more round trip per published entry.** Each entry a job creates
  is identified once (`FileSystem::entry_identity`: a bare `statx` on
  `LocalFs`, `docs/perf-baseline.md`); a remote backend (later) pays one
  more request per file for it. No lock is held: copies publish in
  parallel as before.
- **A re-run or resume claims everything the first run wrote.** The
  rebuilt plan lists every destination the first run finished
  (`Plan::claimed`, written front-coded in the journal: a few bytes per
  file in a tree), and its first conflict identifies each of them once.
- **Downgrading across this change.** A build from before the `Landed`
  journal record reads a journal holding one followed by further records
  as corrupt ("not a torn tail") and does not offer it for recovery. The
  same goes for the records `Withdrawing` and `DriveFailed` (2026-12-25).
  Where such a record is the last line, that build takes it for a torn one:
  resuming or discarding the job there cuts it off, and a `DriveFailed` lost
  that way no longer keeps the sources of later moves.
  And a build from before 2026-12-25 then lists no interrupted job at all,
  because one unreadable journal fails its whole check. Finished jobs count
  as well: their journals are kept. To go back, move
  `~/.local/state/duet/jobs` away first, once nothing is interrupted.

**To close this out:** show the count in the F5/F6 dialog (plan before
confirming, or after with a confirm step) and the renamed list in the job
report.

## FR-OPS-07 / T-10.2.1: a plain copy's durability against power loss -- what remains

**Closed 2026-12-17** (G3 audit item 7, the owner's option (c), branch
`feature/G3-batched-durability`): a plain copy is no longer published
from the page cache. Under the default `PlanOptions::durability =
Batched`, staged copies are collected into a window, made durable with
one `syncfs` per filesystem, then renamed into place, and the renames
are made durable by a later flush before any step reports success, so
neither a short file under its final name nor a `Completion` ahead of a
durable rename can survive a power cut (`docs/crash-safety.md`, `CopyFile`
rows 4a/4b/6a and "Power loss"; cost in `docs/perf-baseline.md`). What
the entry used to describe is now only `operations.copy_durability =
"none"`, chosen explicitly. Left over, none of it losing data:

- **The setting is not read by the copy/move dialog yet.** It exists in
  `settings.toml` and is documented, but the dialog builds its
  `PlanOptions` from `PlanOptions::default()` (`batched`), as it already
  does for `verify_after_copy`. Wiring both needs the dialog to receive
  the loaded settings from the workspace (owner of `copy_move_dialog.rs`'s
  other branch).
- **The metadata a copy applies afterwards is not flushed on its own:**
  after a power cut a timestamp or permission applied in the job's last
  moments can be missing while the journal says it was done. (Links and
  empty folders are flushed, or reported, at the end of the job since
  2026-12-24.) Closing it: include the final `SetMeta`s in that flush.
- **A power cut in the instant between a job's last step and its closing
  record** can take a link or an empty folder with it, and since every
  step has its `Completion`, the job is not offered for recovery.
- **Without `syncfs`** (a kernel older than 5.8; NFS, FUSE, NTFS; a remote
  backend) the window falls back to one `fsync` per file, per renamed file
  where the filesystem needs it, and per folder: slower, not weaker. So
  does a memory stick whose `syncfs` always takes longer than its budget:
  1,000 small files took 16.6 s instead of about 13 s in the model of one
  (`docs/perf-baseline.md`).
- **The flush of a job's links and empty folders** shows as "Finishing…"
  with the time, not with a count. On a drive without `syncfs` it goes one
  by one and can take a while; it can be cancelled.
- **Whose writeback error it is.** `syncfs` reports a writeback error
  once, to whoever asks first, so it is not what decides a file's fate:
  after it, each file is `fdatasync`'d through a descriptor held since it
  was written, which reports that file's own error whatever else has been
  told (fixed in review, finding F1; the first version trusted `syncfs`
  and could publish a file whose bytes never reached the disk). What is
  left: a writeback error of an *unrelated* program on the same
  filesystem that nobody has reported yet fails the `syncfs`, and with
  it every file of Duet's window -- safe, but the report blames Duet's
  files. And when `LocalFs` cannot spare a descriptor (it keeps at most a
  quarter of `RLIMIT_NOFILE`, 4096 at most; Duet raises its soft limit
  to the hard one at start, since the usual soft 1024 would cap it at
  256), that file is checked by path and cuts its window, so the rest's
  descriptors come free; checked by path, a file's error is missed only
  if the kernel evicted its in-memory state, or another program
  `fsync`'d it, in between -- a window that waits at most 400 ms plus a
  flush. Where the hard limit itself is low (a container, a restrictive
  `ulimit -Hn`), windows are cut at a quarter of it.
- **A busy disk makes every durable mode slow.** On a filesystem holding
  gigabytes of other programs' unflushed data, `syncfs` waits for all of
  it, and on `ext4` (`data=ordered`) so does the journal commit behind
  every `fsync`. Batched durability skips `syncfs` while more than
  max(8 x its window, 256 MiB) is unflushed, and gives up waiting for one
  after its budget, falling back to flushing just the window's files.
  That mitigates a busy disk, it does not bound the wait: the copy is as
  slow as that disk is busy (`docs/perf-baseline.md`). A `syncfs` left
  running past its budget also delays the process's exit until it
  returns.
- **A cancel leaves the files already renamed into place.** Cancelling
  while copies wait for their content to be flushed removes them; a copy
  already renamed into place stays, complete but with no `Completion` in
  the journal, so the cancelled job is offered for recovery and a resume
  recognises those files as done (`CopyFile` row 6a). The flush itself
  cannot be interrupted and finishes in the background.

## FR-OPS-04: drives whose driver takes no rename flags (NTFS with ntfs-3g, sshfs, NFS)

Duet renames with "do not replace" (`RENAME_NOREPLACE`), so that nothing is
overwritten that appeared after it looked. ntfs-3g and other FUSE drivers
without the call, NFS and 9p refuse that flag (`EINVAL`). Until 2026-12-24
every copy, move, rename and move to the trash onto such a drive failed at
its last step; the sources stayed. Now:

- **Files and symlinks** get a second hard link under the new name; then the
  old name is renamed to a hidden one (`.duet-partial-…renamed`), looked at,
  and removed. That never replaces anything either, and a file that another
  program saves over the old name meanwhile gets the name back. Only for a
  name too long to be extended (above some 215 bytes) is the old name looked
  at and removed directly; a file saved over it between those two calls is
  lost.
- **Folders, and files on a drive without hard links** (or a file that may
  not be linked), are looked up and then renamed plainly. So are files where
  the driver's inode numbers do not say which file is which (sshfs gives
  every *name* its own, others one for all): there Duet could not tell a second
  link from another file. It finds that out beforehand with three empty scratch
  files, once per mount. A folder still cannot
  replace anything but an empty folder. For a **file** there is a gap between
  the look and the rename, one system call to the next (tens of microseconds
  on a local driver, about one round trip on a network one): a file that
  another program creates there under the same name in that gap is replaced.
  No safer way exists on
  such a drive, so Duet does not refuse.
- **Overwriting** goes the way it always did without `RENAME_EXCHANGE`: one
  atomic rename over the old file, one at a time per folder.
- **If the old name cannot be removed** because it is not allowed, nothing has
  changed: the kernel checks that before the driver refuses the flag. After
  another error (I/O, a drive pulled out) the step fails and says which two
  names the file has now. Nothing is lost.
- **A file without a number** (0) on a drive that numbers others is renamed
  plainly as well. Two files without one are never taken for the same.
- **If a driver's numbers stop telling files apart** after Duet looked at the
  scratch files, or a file has no number any more, the first file moved there
  keeps both names, and the step fails saying so. Delete the old name by hand; if
  the drive was unplugged or lost power, check it first (see "a drive that was cut
  off has to be checked").
  The files after it are renamed plainly.
- **Killed right after the link**, a file being moved has both names, whole
  under each. Two hard links that were there before the job look exactly the
  same, so neither a resumed job nor "discard" removes one: the resumed job
  skips the item and reports it. Check the drive (see "a drive that was cut off has
  to be checked"), then delete the old name by hand. The same goes
  for a file that was being given another name ("Rename automatically"); there
  the report says that the two are one file. Killed any later, a resume finds
  the item done.
- **Killed while a copy that could not be confirmed was being taken back**:
  what is under the partial name then may be another program's file. Resume
  and "discard" remove it only if it has the source's content; otherwise it
  stays, and is reported by name. A damaged copy stays too.
- **Killed while another program's save was set aside**, that save stays under
  the hidden name. Duet does not rename it back, because a file of that name
  may be anybody's: the resumed job, or the notice after "discard", names it.
  If the folder cannot be looked at (its drive is away), the job is
  discarded all the same, and the notice names the folder instead.
- **Case-only renames where case does not count** (lowntfs-3g with
  `ignore_case`): the driver treats both spellings as one file and may do
  nothing. The job then reports the item as skipped and asks to rename it to a
  different name first.
- **A driver that gives every file the same inode number** (none is known; a
  small one was made to test it): a job refuses to overwrite there after its
  first file, saying that it "was already written by this job", because it
  knows its own files by number. Nothing is lost. The number 0 counts as none.
- **A power cut, or a drive pulled out without unmounting it, soon after a
  move within the drive** can cost the moved files on ntfs-3g: it keeps no
  journal, and the removal of the old name can reach the disk before the new
  one. Any program's rename has that weakness there (`mv` as well), and the job
  reports a move done before it is on the disk. A flush between the two would
  prevent it, at some 25 ms a file on an SSD (2000 files: 49 s instead of
  0.3 s), so Duet does without. Unmount the drive before you unplug it. A move
  from another drive is flushed before anything is removed.
- **One folder mounted twice** (two sshfs, NFS, SMB or rclone mounts of one
  storage; the upper layer of an overlay and the merged folder): until
  2026-12-25 a move from one mount to the same folder in the other, with
  "Overwrite", deleted the files. Now such a job is stopped before its first
  step, with nothing changed, also when it is resumed or re-run. To find out,
  Duet makes an empty folder `.duet-partial-...-duet-one-folder` in the
  destination, and for a move from a network or FUSE drive one in the source's
  folder too, and removes both at once. That takes about 20 round trips for a
  job (0.4 s at 20 ms each), and about 10 for every further folder that items
  come from, 4 folders at a time: some 4 minutes for 5000 folders. Pause and
  Cancel work meanwhile, but the job only shows that nothing is copied yet.
  Nothing is made between two ordinary local drives (ext4, btrfs, XFS, F2FS,
  tmpfs). **FAT, exFAT and NTFS sticks and disks are not among them**: a job to
  or from one makes the folder, though it is gone again at once. The times of
  the folders it was made in change, also when the job is then refused.
  **Where one side is an rclone mount, nothing is made on either side.** The
  mount table names the remote and the path: if they are the same, it is one
  folder. If not, a move compares up to 8 files per source folder that it
  could replace with what the destination has under the same names, by size
  and time (up to 2 seconds apart: many servers count in seconds), and is
  refused if one is the same. If only the time differs, it reads the first and
  the last 64 KiB of both files: two mounts can show two times for one file
  (S3 with and without `--use-server-modtime`; old times of the folder that
  the kernel remembers, with `--no-modtime`). A file that was not compared, or
  that you are asked about, is not replaced either if it is the same; the job
  goes on with the others. On a slow connection the reading takes its time,
  for each file that would be replaced by one of the same size but another
  time; Cancel ends it at once. What is left:
  - **A move between rclone mounts of different names or paths is refused if one
    of these files is there already, the same**, though they can be two
    accounts, or two versions of a file that differ only in the middle. The
    message names one; rename it, or choose "Skip", and move again. ("Overwrite
    if older" helps only where both show the same times.) (Not between a local
    disk and a remote whose size is not that of any disk of this machine; but
    there too if the local folder is one bound to another place, `mount --bind`,
    as a quota above it cannot be seen.) The same for a folder without any files
    if the destination has it too, and nothing else tells the two apart; there
    only another name helps.
  - **Two empty files always count as the same** (`.gitkeep`, `__init__.py`):
    between two accounts, one that is in both is not replaced, but stays and is
    reported; everything else is moved. It is the same for a symbolic link that
    points to the same place in both, whatever the times, but that one stops a
    move with "Overwrite" if it is one of those compared before: rename it, or
    choose "Skip".
  - **A move that was interrupted while it removed its sources is refused when
    it is resumed**, between the same mounts: the copies it made look the same.
    Everything is there. If you know that the two are different storages,
    remove the sources that are left yourself; if they are one, that would
    delete the only copy.
  - **Files can still be lost** if none of the compared files looks the same
    although the folders are one: a mount remembers an older state of all of
    them, with another size or other content (rclone's `--dir-cache-time` and
    its cache), after they were changed through the other one or elsewhere: for
    example edits that are not uploaded yet (`--vfs-write-back`). The same with
    a local folder and an rclone `union` or `combine` that has it in it, or a
    mount with `--vfs-disk-space-total-size`, whose size says nothing, or a disk
    that was made bigger after the remote was mounted: the mount can go on
    giving the old size. Where files have no times of their own (`--no-modtime`,
    or a remote that gives the present time) the size alone counts, without a
    look into the files. Duet takes a mount to have times once a folder of it
    has two files that were changed at different times, more than a day ago. In
    a folder with one file, or only new ones, files of the same size count as
    the same. Do not move between two mounts of one storage.
  - Two rclone mounts with the same remote name and path from two different
    configuration files, or with the same `--devname` with a colon in it, count
    as one folder, and a move between them is refused.
  - A copy onto itself is refused where the mount table or a plain look shows
    it. Otherwise the files are replaced by their own copies; nothing is lost,
    but hard links come apart.
  - Another driver than rclone that remembers a folder's names *and* has no
    empty folders is not noticed at all. None has been tried.
  - Where Duet cannot make a folder in the destination itself (only the ones
    below can be written to), it compares files as with rclone.
  - A second mount *below* the two folders is found by its path in the mount
    table. If the panel's path goes through a symbolic link, it is not.
  - If the drive goes away in that moment, the empty folder stays. It can be
    deleted. During this search Cancel ends the job after 2 seconds, also if the
    drive does not answer at all. A job that is copying already waits for the
    drive.
  - Where the kernel's mount table cannot be read, nothing is made anywhere and
    files are compared, as with rclone; a second mount *below* the folders is
    not noticed then.
- **Search on a drive whose driver follows links itself** can go round in a
  tree with two links that point upwards, practically without end. Cancel
  works. No such driver is known.
- **Before Linux 6.8** Duet does not remember what it found out about a
  drive's links (there is no mount number that is never reused), and makes the
  scratch files for every file moved within such a drive: about 0.2 ms on
  ntfs-3g, several round trips on sshfs.

Tested on a real NTFS image with ntfs-3g (`data_safety::privileged`) and with
the refusals simulated, once with links, once without, and once with an inode
number per name, one for all files, or a new one at every look; and on a small
libfuse driver of each of these kinds, and one that reports a failed write only
when the file is closed (`scripts/data-safety-fuse.sh`; not run
in CI). sshfs itself,
NFS and SMB have not been tried.

## FR-CFG-07 / T-5.3.1, T-5.3.2: the trash of a drive

A drive's trash (`.Trash-<uid>`, or `.Trash/<uid>`) can be anybody's work: a
stick may come with one. Until 2026-12-24 Duet checked that folder but not
`files` and `info` inside it. With `files` a symbolic link to one of your
folders, "Empty trash" deleted what was in that folder, and trashing something
on the drive changed the folder's permissions. Now a drive's trash is not
trusted:

- `files` and `info` must be real folders of yours on that drive. With a
  symbolic link there the trash is not used, and the listing reports it as
  unreadable.
- An entry whose recorded path leads off the drive (absolute, or with `..`),
  or is no possible path, is not listed.
- Restoring, deleting and trashing follow no symbolic link between the drive's
  top folder and the entry. An entry whose recorded path leads through a
  symlinked folder of the drive therefore cannot be restored there; copy it
  out of `.Trash-<uid>/files` instead. (Duet itself records the path without
  symbolic links since 2026-12-25.)

Until 2026-12-25 the drive was looked for along the path as it was given, and
a symbolic link counted as being where it points. What was trashed from a
linked folder on another drive, and a link to something on another drive, went
to a `.Trash-<uid>` in the linked folder or beside the link, which the trash
does not list: such folders can still be there, with the files in `files`. A
link that leads nowhere could not be trashed at all. What is really in a folder
of such a drive whose name is not valid UTF-8 is not trashed: the trash could
not restore it.

Moves into a linked folder have used the folder's drive, not the link's, since
the same day. Two that worked before are refused now, as they are without the
link, and the sources stay: onto a folder of the same name that is not empty,
on the source's drive ("Directory not empty"; copy and delete to merge them),
and into a bind mount of the source's drive ("Invalid cross-device link").

What is not covered: a bind mount of the same drive at `files` is followed
(only root can make one), and another filesystem mounted inside a trashed
folder is emptied with it, as by any deletion. The home trash is yours and may
be, or contain, symbolic links.

**Drives without permissions.** On FAT, exFAT and NTFS the trash cannot be
made private and is as readable as the rest of the drive. Duet used to refuse
its own trash folder for that from the second time on, and did not list it. It
is accepted there now if it is yours and no more open than the drive's top
folder; on other filesystems an open trash folder is refused as before. That
includes SMB shares: where the server keeps no permissions the trash may still
be refused from the second time on.

Suspected, not tested: on sshfs, where files show the server's user numbers,
the trash of another person who has your number on the server may be listed as
yours.

**A move into the trash that fails** (a file you may not move, a name taken
meanwhile) removes the `.trashinfo` written for it. One can stay behind if the
drive goes away at that moment, if Duet is killed and the job then discarded
or resumed, or if another job wrote it; it describes a file that is not in the trash, and is harmless.

## FR-OPS-07 / T-10.2.1: scratch files survive when their own cleanup fails

**Found during:** T-10.2.1, the I/O-error tier (`faults.rs`).

**Behavior:** every abandoned attempt removes its `.duet-partial-*`
staging file, and a retry now removes the ones an earlier attempt could
not. A step that fails for good, or is skipped, tries twice, and if the
file is still there after that the job's report names it. But when the
device is gone, not merely slow, nobody can say whether it is there, and it
stays on that device. So does one that an earlier attempt of a step left, if
the step then succeeds, or the job is cancelled, and it still cannot be
removed: then nothing names it. After write errors on the drive
a discard can say that nothing is left, and a partial file is there all the
same (12 of 40 discards on FAT, Linux 6.18). It is marked (`.duet-partial-*`), never under a real
name, and holds a copy of its source or the beginning of one; nothing is lost.
(If the device was cut off, check it before you delete such a file: see "a drive
that was cut off has to be checked before it is used again".) But the
job has finished (with an error), so its journal no longer lists the
file as an orphan and no later recovery pass offers to discard it.

**Why deferred:** fixing it means remembering "cleanup still owed"
across the job's end -- a durable record and a startup sweep. The
freedesktop-style answer (a stale-partial sweep keyed on age) is its own
small feature and belongs with T-9.1.x's housekeeping, not in the test
suite's PR.

**To close this out:** record staging paths whose removal failed in the
step's `Completion`, and have the startup scan offer them alongside
orphaned partials; or add a "clean up stale `.duet-partial-*` files
here" command.

## FR-OPS-07: unfinished files in the panels

**Behavior:** what a running job of this Duet is still writing
(`.duet-partial-*`) is in no panel, branch view or search result, whatever is
set for hidden files: it can't be marked, filtered or counted there. The
panel's footer says how many such files the folder has, where it is wide enough
(not in a branch view). It is
listed as soon as its step is over and it is still there, or if Duet was
killed, so that it can be found and deleted. (The panels are read again when
a job ends; until then a file left by one step of a longer job may not show.)
Still shown are the unfinished files of another Duet, which can't be told
from leftovers. Deleting, copying or moving the folder, and its size (Space),
take in everything that is in it, unfinished files too.

## FR-OPS-07 / T-10.2.1: narrower recovery limitations

**Found during:** T-10.2.1. (A third, "a resumed symlink with a relative
target is reported as a skip", was closed on 2026-12-02 with FR-OPS-01:
the VFS now reports a link's stored text as written, and recovery
compares that.)

- **An unreadable journal is reported at every start.** Until 2026-12-25
  one of them failed the whole check, and no interrupted job was listed.
  Now the others are, and a notice names the file
  (`JournalReader::scan_each`). It is left as it is, not taken for finished,
  and nobody can resume it, so the notice comes back until the file is moved
  away. A newer version's journal, with records this one does not know, is
  treated the same way. Duet made such files itself: until 2026-12-25 every
  session numbered its jobs from 0, and wrote a second job into the journal
  of an earlier session's that had the same number.
- **An interrupted permanent delete is not finished by Duet.** Since 2026-12-26 it
  deletes nothing more, whether it is resumed or run again, nor does an interrupted
  emptying of the trash: what has the old names by then can be new. “Resume” deletes
  nothing; the job's report then lists what is left, and the user has to select it and
  delete it again. That list is gone once Duet closes. If one of the drives it deleted
  from is not connected, "Resume" is refused until it is; a FAT or exFAT stick is never
  recognised again, so such a job can only be discarded, or lists that part as unknown.
  A drive that keeps no times of birth (NTFS through ntfs-3g, ext4 made with small
  inodes) can't be told from another one in its place that has the same folders. Nor can
  a card written from the same image. So a move to the trash that was interrupted on such
  a drive can only be resumed as long as the drive was not unmounted since, nor the
  computer restarted. After that, discard the job and choose the files again.
  A disk that is mounted outside `/run/media`, `/media` and `/mnt` is given up if, after a
  restart, another one is at its place that was formatted since: that is what an
  encrypted `/tmp` looks like. Nothing on the other one is touched.
  A folder that is named may be half empty. After an emptying of the trash, the
  `.trashinfo` of an item that had just been removed goes too, if nobody touched it since
  and it is on one of the computer's own drives with a journal and without errors, or in
  memory: elsewhere a
  removal after a power cut could damage another file before the drive is checked. Any
  other is left there and named. In a job saved by an older Duet, what
  isn't found is named as well: that Duet did not note which drive it was on.
- **An interrupted delete from an older version of Duet goes by names.** Its record does
  not say what its folders were mounted at. It waits for a missing folder below
  `/run/media`, `/media` or `/mnt`, but its list is shown, and the job closed, if another
  drive is mounted at that place, if the drive was mounted elsewhere (`/data`, through a
  link or a bind mount) or at `/mnt` itself, or was mounted inside another drive.
  An interrupted move to the trash could take a file from another drive, so it is only
  continued as follows:
  - Records from 24 December 2026 on have the time the file's folder was made. If the
    folder that is there now was made at that time, the job goes on; if at another, or if
    the drive there keeps no such times, it is refused until the right one is connected.
  - If the record has no such time (an earlier one, or of a drive that keeps none), it is
    refused on a drive that can be taken out, also if it is the right one:
    below those three folders, on USB, a card in a reader, one that the kernel calls
    removable, and an image or encrypted drive on one of these.
  - **Not covered:** without those times, a drive that is mounted elsewhere and that the
    kernel does not call removable goes by its numbers, and another one can have the same:
    SATA or NVMe disks changed while the computer runs, network folders, and some FUSE
    drives. Discard such a job if another disk is there now.

  A job that is refused stays in the list until you discard it.
  Discarding and choosing the files again is always right.
- **A copy or move that is resumed can take another drive for its own.** If Duet was
  interrupted, and another stick is plugged in at the same place, it usually has the
  device number of the first, and a folder in the same position the same inode number.
  Duet then goes on there: the rest of the files is written to that stick, or read from
  it. A move compares each file with its copy before it removes it. Before resuming, make
  sure that the right drive is connected. (Not on FAT and exFAT, where a drive that was
  unplugged is always refused; an interrupted delete looks at when the drive was
  formatted as well.)
- **What is added to a folder while its deletion waits goes too.** Before each item
  goes, Duet looks whether it is still the one that was chosen, and leaves a file
  that was changed since if the job waited for more than 10 s before it began, or was
  paused, by hand or because the disk was full, and more than 10 s have passed. Of a
  folder it knows only the folder itself. The same goes for what is put in after a delete
  failed and before “Re-run failed”. On FAT, FUSE drives and servers a file counts as the
  same if kind, time of birth, size and time of the last write are (without a wait only
  the first two).
- **More than writing counts as a change.** After such a wait a file also stays if its
  permissions or attributes were changed, or if a hard link to it was made or removed:
  only that shows a write whose time was set back. So a hard link can be left behind: if
  a folder in the selection holds another name of a selected file, or another job in the
  queue deletes that. Nothing is lost; delete it again.
- **Drives without times of birth: what changes stays.** ext2, NTFS through ntfs-3g, and
  FAT files from a camera without a clock. There nothing else tells a file from another
  one in its place, so it has to be exactly as it was, also at once and in “Re-run
  failed”, and also to be moved: a log that is being written stays, and so does a folder
  in which something was made or removed since. Select it again.
  FAT and exFAT keep no time of the last change, so there a write that keeps a file's size
  and time is not noticed.
- **A folder stays if something chosen in it stays.** If a file and the folder it is in
  were both selected, and the file was replaced since, both are left alone and named. The
  same if the file could not be deleted, or was not found by its path although it is still
  there; “Re-run failed” does both again. **Not covered:** a folder that is mounted at two
  places (a bind mount), if the file was selected at the one and the folder at the other,
  as search results over both can show them. Duet can't see that they belong together, and
  the file goes with the folder.
- **A file chosen by a path that leads through a link in another chosen folder** (`x/link/f`
  by way of another link to `x`) can have its turn after that folder. It is then not
  found, and reported as failed. Nothing is lost: delete it again by its real path.
  The same if a link leads round in a circle, so that two chosen folders are each in the
  other: the one that is really in the other goes first.
- **Times in steps of a second.** On ext2, and to 2 s on FAT, a folder that is replaced
  in the very step in which the job took something out of it is not told from the chosen
  one, if the drive keeps no times of birth. It is deleted.
- **A write between two names of one file can be missed.** If a job deletes several names
  of a file, and another program writes to that file in between, keeping its size and
  setting its time back (`touch -r`, `rsync --inplace -t`), the other names go too.
- **The list of the trash and its entries.** Before an entry is deleted or restored, Duet
  compares its path and time of deletion with the list. If another program replaces only
  the content, under the same note, that is noticed only from then on.
- **Renaming in place does not compare.** A rename in the panel takes the file that has
  the name when it runs.
- **A file saved while it waits to be moved or deleted can stay.** Many editors write
  a new file and rename it over the old one. That is another file to Duet: it is
  skipped, with the reason, and has to be selected again.
- **A note can stay in the trash.** If a move to the trash was interrupted and another
  file is there when it goes on, the `.trashinfo` written before stays, without
  content.
- **A crash between the start of a resumed job and closing the old
  journal** (a moment) left both listed as interrupted at the next start,
  and resuming both was not safe with "overwrite": a file changed between the
  two was replaced (21 of 1,491 rounds of an audit). Since 2026-12-25 the new
  job's journal names the old job, and only the new one is offered. Journals
  from before do not have that name: of two such jobs, resume only the newer
  one and discard the other. The same after going back to an older Duet, which
  does not look at the name and offers a job left out here again.

- **Two Duets at once: an older one, or a filesystem without locks.** Since
  2026-12-25 a journal is locked while its job runs or is resumed, so that a
  second Duet neither offers the job nor touches the journal. An older Duet
  does not know the lock: started beside a newer one it still offers a running
  job as interrupted, and resuming or discarding it there can damage that
  job's journal and do the work twice. Where the folder with the journals
  (`~/.local/state/duet`) is on a filesystem that has no locks, two Duets are
  not kept apart at all, as before; the log says so. The same for a home
  folder used from two computers through a network filesystem whose locks are
  only local (`nolock`).
- **A second Duet does not say that it left a job out**: a job another Duet
  runs or resumes is not in its list, and not mentioned.
- **One damaged journal can keep earlier interrupted jobs from being resumed or
  discarded.** If its first record cannot be read, it can be of a job that
  already goes on with any job that has a lower number (the name of a journal
  is its job's number), and doing the work twice is worse. So a damaged journal
  that is newer than the interrupted job still blocks it, and so does one whose
  name is not a number; an older one does not. A job that goes on with another
  has the higher number since this was introduced; one resumed by a development
  build from between pull request 149 and then can have a lower one, if the
  clock had been set back, and is then not recognised if its journal is damaged
  too. The message names the file; if no other Duet is in use (a newer one may be
  able to read it, and resume the job there), it can be moved out of the folder
  with the journals, and the others can be resumed.

## FR-OPS-07 / T-5.2.5: what a resumed job leaves to the user

**Found during:** the safety audit of the resumed move, 2026-12-24. A
resume never replaces what it finds at the destination of a step the
interrupted job had begun or finished
(`docs/crash-safety.md`, "Resuming replaces nothing that is there").

- **An "overwrite" caught in the middle is not finished.** The few files
  that were being copied over existing ones at the moment of the crash are
  listed in the resumed job's report as skipped; the user copies or moves
  them again. The rest of the job overwrites as asked.
- **A damaged copy is reported, not repaired.** A FAT memory stick pulled
  out during a move can leave an empty or damaged file under a final name.
  It cannot be told from a file the user put there, so both it and the
  source are kept. Check the drive for errors first, then delete the damaged
  one and move the file again.
- **After a reboot some jobs cannot be resumed.** If the drive got another
  device number, its folder is recognised by inode number and time of
  birth. A journal from before 2026-12-24 and a filesystem that keeps no
  birth times give nothing to recognise it by: the resume is refused,
  nothing is changed, and the job stays in the list until the drive has its
  old number again or the job is discarded (the files are then copied or
  moved anew). On FAT and exFAT waiting does not help: see "Which folder a
  job works in, on FAT and exFAT". Discarding it does not touch
  what is in that folder: it names the partial file that may be left there.
- **Another drive can be taken for the right one** (not on FAT and exFAT from
  Linux 6.8 on, where the mount decides): one mounted at the same path that
  got the same device number, when the job wrote into its root folder (whose
  inode number is the same on every drive of a kind). A
  resumed move then puts the remaining files on that drive, without an
  error; none is lost.
- **A copy resumed on a rolled-back or cloned disk can miss files.** A btrfs
  rollback or a block-level clone at the same path can look like the same
  folder. A move compares every source with its copy before removing it, so
  none is lost; a copy job does not look again at files it had finished.
- **A hard link or symlink can still replace a file**, when the job
  overwrites and somebody puts the file there between the resume's check
  and the moment the link is made. Copies and renames cannot.
- **A copy deleted or damaged between its comparison and the removal of its
  source is not noticed.** (A source edited then is, and stays.)
- **A move first resumed by a version before 2026-12-25 and killed again**
  does not say any more where its files were copied to. They are not removed;
  the report says so, and they are moved again.

## FR-OPS-01/05: files saved while they are copied or moved

**Found during:** the review of the renames without flags, 2026-12-25. A
move to another drive removes a source only if it still looks as it did when
it was copied, or still has the copy's content.

- **A file saved after its copy stays** and is listed as skipped; the
  destination has the older content. The user moves it again.
- **A hard link that is another file by then is copied itself**, so the names
  are no longer links of each other at the destination.
- **A source that a program has open for writing stays**, and the report says
  so: the program would go on writing into the removed file. Close it there and
  re-run the skipped items in the report. So stay databases, torrent
  downloads, virtual machines and documents some editors keep open, where they
  were removed before. Programs that only read (players, running programs,
  libraries, fonts) are no reason.
  From the last look until the file is gone, a program that opens it for writing
  has to wait, for well under a millisecond as a rule (at most about 45 s,
  `lease-break-time`, if Duet is stopped or the drive hangs at that moment; what
  it writes then is lost), and not while files are compared; one that asks not to wait (`O_NONBLOCK`) gets an error in that
  moment. If one is waiting already, the file stays.
  This is known on ext2/3/4, btrfs, XFS, F2FS, tmpfs, FAT, exFAT, NTFS (ntfs3)
  and FUSE drives (ntfs-3g, sshfs), for programs on this machine and files of
  one's own. (Of two hard links on a FUSE drive only the one that was opened
  may stay; what is written then goes there.) Elsewhere (NFS, SMB, ZFS,
  overlayfs) and for other users' files a program that has the file open goes
  on writing into the removed one, as with `mv`.
  Asking opens the file twice more. That is some 2 s for 100,000 files on a
  local drive, but on a slow network drive behind FUSE (sshfs, rclone) two
  more answers from the server for every file moved off it.
- **A moment remains.** A file *renamed* over the source, as many editors save,
  between the last look and the removal right after it is lost, and so is what
  a program writes that opened the file for writing in the instant between the
  two last calls: no call does both.
- **Changes that do not show are not noticed.** On ext2/3/4, btrfs, XFS, F2FS
  and tmpfs a look compares size, modification time, change time and file
  number, and a save escapes it only within the same clock tick (some
  milliseconds) as the look. On all others -- FAT, exFAT, NTFS, ZFS, overlayfs,
  NFS, SMB, squashfs, ISO 9660, every FUSE driver -- numbers and change times
  are not relied on: a save that keeps the size and puts the time back is not
  noticed. A file changed less than 2 s before its copy (FAT counts in steps
  of 2 s) is compared by content there. So is every file where there are no
  modification times at all; there a save of the same size while its file is
  being compared is not noticed.
- **Two saves within 2 s on a FAT drive**: a file saved, moved at once and
  saved again with the same length while Duet compares it has the same time
  both times, and the second save is lost (safety audits, up to 3 of 12 with a
  150 MB file). exFAT and ext4 were not affected.
- **A program that keeps a file mapped into memory** (databases, some editors
  and virtual machines) can go on writing to it without the time changing,
  until the system has written the pages out, which can take half a minute.
  Where it can be told that a file is open for writing (above), such a file
  stays, and one that was open so when it was copied is compared before it is
  removed. Elsewhere such a write after the copy is not noticed: close the
  program first.
- **Another hard link of the same file**: once the job has removed one name,
  the change time says nothing about the others, only size, time and number.
- **Hard links are read again on those other drives**: each is compared with the copy
  before it is linked, which costs as much as copying it.
- **The first resume of a move compares before the job starts**: every copied
  file whose source is still there, without showing progress and without
  Cancel. A move of 50 GB reads up to 100 GB then. A later resume compares
  while the job runs.
- **A plain copy does not say that a file changed after it was copied**, as
  before.

## FR-OPS-07: what the device guard does not catch

**Found during:** the safety audit of the drive menu (unmount/eject),
2026-12-23. A copy or move now stops when its destination folder, or a
folder its sources are in, is no longer on the drive (device and, where
known, mount) it was on when the job was planned
(`crates/duet-ops/src/anchor.rs`). What remains:

- **A 100 ms grace.** Steps that only stage a small copy (under 1 MiB),
  read, or set metadata accept a check of the folder made up to 100 ms
  earlier (none from before a pause, once a waiting task has seen the
  resume). In that window after an unmount a small copy can stage its
  file on the filesystem underneath -- it is removed, not published --
  and a `SetMeta` can change the times or mode of an entry of the same
  name that sits *under* the mount point (one put there before the drive
  was mounted over it). Everything that creates, publishes, renames,
  links or removes, and every larger copy, is checked at that moment.
- **The instant between a check and the system call** is not covered:
  that one step may act on the filesystem underneath, and the job stops
  at its next check.
- **Without mount ids** (kernels before 5.8, backends other than
  `LocalFs`), a bind mount of the *same* filesystem taken away keeps its
  device number and is not noticed, nor is an unmount followed by a
  remount under the same number between two checks. With mount ids, a
  drive unmounted and mounted again mid-job stops the job even though it
  is the same drive (re-run then finishes it).
- **An automount that expires during a long pause** (autofs, NFS) and
  comes back with a new device number or mount id stops the job although
  nothing is wrong; "re-run failed" finishes it.
- **Mounts nested inside the destination or source folder** are not
  watched; only the folders the job was started on are.
- **A re-run or resume records the devices again**, since device numbers
  change across a re-plug or reboot. It refuses a folder that was a mount
  point when the job was planned and is not one now. A destination that
  was not a mount point itself (`/media/usb/backup` rather than
  `/media/usb`) is usually missing once the drive is gone, and the job
  stops on that instead -- unless a folder of the same name exists on the
  filesystem under the empty mount point. Then the rebuilt plan records
  *that* folder and writes the rest of the job there. Nothing is lost (a
  move removes each source only after its copy there is complete), but
  the files are not on the drive.
- **The 1 MiB threshold uses the size recorded at plan time.** A file that
  has grown past it since may start within the 100 ms grace; the check
  before its publish still removes the staged copy instead of publishing
  it.
- **A source folder that disappears** (renamed or deleted by someone)
  fails only the steps that needed it, like any missing source; it does
  not stop the job.
- **Only copies and moves are guarded.** Delete, trash, attributes and the
  single-entry creators (F7, rename, links) carry no anchors, and neither
  does a backend that reports no device number. A future remote backend
  that reports one would pay a round trip per `Now` check unless it
  answers `FileSystem::device_of` cheaply (or with no device, opting out).
- **A copy staged on the drive before it went away** and stopped at its
  publish cannot remove its `.duet-partial-*` file (it is on the drive,
  out of reach): the marked file stays there, as in "scratch files survive
  when their own cleanup fails" below.
- **A stopped job reports every step it did not start** as "not
  attempted" (one line per step in the error report), which is what lets
  "re-run failed" redo all of it; the first error says why. Steps held
  back only by a skipped prerequisite are not listed again.

## G3 audit (2026-12-02): P0 clauses found unimplemented or silently wrong

**Found during:** the Gate G3 requirement audit
(`documentation/G3-gate-report.md`), which walked every FR-NAV, FR-SEL
and FR-OPS P0 requirement against the code. None of the entries below
was recorded before; several sit under WBS rows that were marked done.
They are grouped here rather than given a section each because they
share one cause (a scope cut written in a code comment and never
carried to this file) and one closing condition (G3). The first three
produced a wrong result from an operation that reported success, and
come first for that reason; all three are closed (PRs #85, #89, #90).

**Status on 2026-12-18** (`main` at `7169cf9`; G3 gate report "Update,
18 December"): every entry below is closed except the three marked
**Open**: metadata failures going to stderr (FR-OPS-05), a setting
changed by another program being lost, and a job killed just after it
finished not showing its report again. Closed after `7169cf9`: the
watcher under FR-SEL-04 by PR #100, and FR-NAV-03's locked tabs by
PR #101 (both merged 2026-12-18).

- **FR-OPS-01: a copy or move left out symlinks and special files and
  said nothing.** *Closed 2026-12-17 by PR #85*: symlinks are recreated
  and special files are reported as skips. What is still not carried
  over is in "FR-OPS-01: what a copy or move does not carry over, and
  says so" above.
- **FR-OPS-05: a sparse file was filled in when copied on ext4 or
  tmpfs.** *Closed 2026-12-17 by PR #89 (`feature/G3-sparse-copy`)*: the
  `copy_file_range` rung walks the source's data extents with
  `SEEK_DATA`/`SEEK_HOLE` and copies only those, so every rung of the
  ladder keeps holes (`probe::copy_file_range_rung_preserves_holes`,
  its ext4 variant, and the data-safety sweep `sparse_copy_keeps_holes`,
  which compares allocated blocks after an uninterrupted run and after
  every resume). What remains: a filesystem whose `lseek` does not
  answer `SEEK_DATA` (some FUSE and network filesystems) gets a correct
  but dense copy; and the buffered fallback a backend without
  `server_side_copy` takes (no local copy uses it) writes holes out as
  zeros. The same branch gave ACL preservation a test that can fail
  (CI sets `DUET_REQUIRE_XATTRS=1`; SELinux preservation remains unverified, no SELinux machine runs the suite) and fixed a related failure: copying a
  read-only file that carries a `user.` xattr failed with `EACCES`,
  because the read-only mode was applied before the xattr.
- **FR-OPS-02 / T-5.1.10: running out of space paused the queue without
  saying why, and nothing lifted the pause.** *Closed 2026-12-17 by
  PR #90 (`feature/G3-queue-controls`)*: one persistent notice names the full
  filesystem by its mount point, the operation manager shows the same
  in a banner, and `Shift+R` there resumes the queue. Duet does not
  watch free space itself: the user frees space, then resumes. A job
  paused by hand before the disk filled stays paused on resume. The
  name is found by `st_dev`, so on btrfs it may be a subvolume's root
  rather than the mount point.
- **FR-SEL-03: no select or unselect by mask, no mask history, no
  select-same-name.** *Closed 2026-12-17 by PR #92 (branch
  `feature/G3-selection-masks`)*: Num + / Num − open a Select group /
  Unselect group dialog (TC mask syntax via `duet-search`, a word without
  wildcards is the exact name, files only unless Alt+D or Shift+Num +
  includes directories), the masks are kept newest first in
  `$XDG_STATE_HOME/duet/mask_history.toml` and recalled with Up/Down,
  Alt+Num + / Alt+Num − select and unselect the cursor file's extension
  (TC 11), and Alt+Shift+Num + selects every file with the cursor file's
  name without its extension (Duet's own key: TC 11 has none). What
  still differs from TC is listed in "FR-SEL-03: what the mask dialog
  does differently from TC" below.
- **FR-SEL-02: Space toggles the selection but does not compute a
  directory's size.** *Closed 2026-12-17 by PR #97 (branch
  `feature/G3-selection-refresh-dirsize`)*: Space on a directory selects
  it and computes its recursive size; Space on a selected directory
  deselects it without walking again. Walks run one at a time on one
  worker per panel, in the order asked. The size cell reads "computing…"
  meanwhile, then the size; the footer's selected and total bytes count
  it, and sorting by Size orders directories by it, as TC's do.
  Navigating away, a reread, Esc or closing the tab cancels pending
  walks. **What a size counts (chosen semantics):** the apparent size of
  the files below the directory, on the directory's own filesystem only
  (like `du -x`: a mount point inside, such as `/proc`, a network share or
  another disk, is not entered and adds nothing), a file with several
  hard links once, symlinks as themselves (never followed). A
  subdirectory that cannot be read adds nothing: the cell then reads
  "≥ size" and a notice says how many folders were skipped. A directory
  that cannot be read at all shows `<DIR>` again and a notice says why.
  What differs from TC: TC enters mount points and counts each hard link;
  computed sizes are not kept across a restart (T-3.2.8: a persisted
  cache keyed on the top directory's `(dev, ino, mtime)` would serve
  stale sizes after a change deep inside it). Across a reread (F2, a
  finished job, a live refresh) they are kept unless the folder's own
  modification time moved -- see "T-3.2.5: what live refresh does not
  do".
- **FR-SEL-04: the selection is cleared when a job finishes.** *Closed
  2026-12-17 by PR #97 (branch `feature/G3-selection-refresh-dirsize`)*: a reread
  keeps the selected entries that still exist selected and the cursor on
  its entry (on the same row if the entry is gone). The reread after a
  finished job follows `selection.restore_selection_after_operation`
  (default on); every other reread -- F2 or Ctrl+R (`panel.reread`, as
  in TC), the palette, the reread after a command-line command -- keeps
  the selection. The directory watcher (T-3.2.5) is connected since
  2026-12-18 (branch `feature/G3-live-refresh`): a change made outside
  Duet appears by itself, keeping the selection and the cursor; see
  "T-3.2.5: what live refresh does not do" below.
- **FR-NAV-06: the sort settings were ignored and sorting needed the
  mouse.** *Closed 2026-12-17 by PR #96 (branch `feature/G3-sorting`)*:
  `panels.sort_directories_first`, `natural_sort` and
  `case_sensitive_sort` are read off the UI thread at startup and
  followed when `settings.toml` changes (the visible tab of each panel
  re-sorts; a hidden tab when it is shown); Ctrl+F3 name, Ctrl+F4
  extension, Ctrl+F5 date, Ctrl+F6 size and Ctrl+F7 unsorted sort in
  every view mode (the keys are the CSV's, not hand-verified on TC 11),
  and the five commands are in the command palette.
  What still differs is in "FR-NAV-06: what sorting does not do yet"
  below.
- **FR-NAV-01: no stacked panel arrangement.**
  *Closed 2026-12-17 by PR #95 (`feature/G3-stacked-panels`)*:
  `panel.toggle_horizontal_split` (palette) stacks the panels, left one
  on top, and back; the choice is saved as `panels.orientation`.
  `Ctrl+Shift+Left`/`Ctrl+Shift+Right` resize in both arrangements, and
  `Ctrl+Shift+Up`/`Ctrl+Shift+Down` when stacked (Left/Up shrink the
  first panel, which is the top one when stacked); stacked, each panel
  keeps at least a quarter of the height. There is no default key for
  the toggle, as in TC 11, and no menu entry, since Duet has no menu bar.
- **`Ctrl+Left`/`Ctrl+Right` resized the splitter instead of TC's
  transfer.** From d6646c4 these keys moved the splitter, undocumented,
  shadowing TC's `cm_TransferLeft`/`cm_TransferRight`. *Closed
  2026-12-17 by PR #95 (`feature/G3-stacked-panels`)*: they open the directory
  under the cursor (the current directory on a file or `..`) in the left
  or right panel (top or bottom when stacked), and the splitter moved to
  `Ctrl+Shift` + arrow keys (design.md Appendix A.4). One difference
  from TC remains: with text in the command line TC moves the
  command-line cursor by a word, while in Duet the key does nothing
  until the command line itself has the focus. A symlink to a directory
  under the cursor is treated as a file (the panel's own directory is
  opened in the other panel), the same as Enter treats it today. The TC semantics come
  from its documentation and have not been checked against a running
  TC 11 (`uncertain` in `docs/keymap-tc.csv`).
- **Settings written by the UI could replace a hand-edited
  `settings.toml`.** Every save of the splitter ratio, a column layout
  (and, on this branch, the orientation) fell back to an empty document
  when the file failed to load, so one typo followed by one splitter
  drag left a file with a single key; two saves at once could also lose
  one of the changes. The hotlist save had the same fallback for
  `hotlist.toml`. *Closed 2026-12-17 by PR #95
  (`feature/G3-stacked-panels`)*:
  `settings.toml` is written only by one settings writer
  (`duet_config::SettingsWriter`), which coalesces changes and creates
  the file only when it is missing. A file that cannot be read or
  parsed, or that a newer Duet wrote (`schema_version` above 1), is not
  changed: the change is dropped, the user sees once "Couldn't save the
  setting -- settings.toml can't be read: ... Fix the file; Duet will not
  change it until then.", and the next change after the fix is written.
  (Since 2026-12-26 a file with a mistake in it has one notice that names the
  line and stays until it is mended, also when Duet starts with it; nor is a
  file written that has a value of the wrong kind.)
  A key the file holds as a table, or under a non-table parent, is left
  out and reported; the other keys are still saved. `hotlist.toml` and
  `session.json` are written by a second, serial writer that runs the
  latest save of each file in order; the hotlist save also starts empty
  only when the file is missing. Both writers are shared by all windows.
  Quitting waits up to 500 ms (once, not per window) for queued saves; a
  save queued after that wait, by a window closing later in the quit, is
  best-effort and can be lost. Every config save keeps a symlinked file
  a symlink when the links on the way are the user's own or root's, keeps the
  file's permission bits (not setuid/setgid/sticky), and leaves no temp file
  behind on failure. Through a link of someone else, or, for root, to a file
  root does not own, nothing is saved (until 2026-12-26 the link was replaced by
  a regular file), nor in a file its owner made read-only.
- **A setting changed by another program at the same moment can be lost.**
  The settings writer loads `settings.toml`, sets its keys and saves it. If
  the file changes meanwhile, also while the new text is put on the disk, it
  loads it again. A file that another program puts in its place in the last
  moment is noticed and put back, except on filesystems that can't exchange two
  files (exFAT, for one; FAT can): there it is overwritten. If Duet is killed
  in that moment, or the file can't be put back, it is beside `settings.toml`
  as `settings.toml.kept-<time>` (where the file really is, if that is a link).
  So is one of two edits if both are made within that moment, the later one
  written into the file. An access list (`setfacl`) that the file is given in the
  microseconds after Duet's last look at it is lost, and nothing is said.
  A notice names the kept file, then and at each start until it is deleted, which Duet
  never does. After a kill it is often only what Duet was saving.
  **An editor that writes the file in two steps** (empties it, then writes
  through the same handle): Duet waits up to 0.3 s before it saves a setting in
  an empty file. If the editor takes longer, or Duet saves when only a part is
  written and that part has no mistake, the edit is lost, and with an emptied
  file the older settings too: the editor goes on writing to the old file.
  Reading alone never writes since 2026-12-26 (an old file was migrated as soon
  as it was read). Of the columns only
  what was changed in Duet is written; widths, order and comments edited in
  the file stay. Apart from the three sort settings (FR-NAV-06), the running
  app does not reload `settings.toml` when it changes, so an edit made while
  Duet runs takes effect at the next start.
- **A setting changed in Duet while `settings.toml` has a mistake in it is
  not saved, also not later.** The file is left as it is and a notice says so,
  again with the next such change if it was dismissed (so for a file that a
  newer Duet wrote);
  once it is fixed, the next change is saved. If the mistake was there when Duet
  started, Duet runs with its default settings (also for the question before a
  delete) until it is restarted, and says so when the file is fixed.
- **`hotlist.toml` is read only at the start.** If it is edited while Duet
  runs, or another Duet saves its hotlist, a folder added to, moved in or removed
  from the hotlist after that is not saved, and Duet says so until it is started
  again. (Until 2026-12-26 the edit was overwritten.) One that can't be used at
  the start, or that a newer Duet wrote, is not written either. Keys of an entry
  that Duet does not know, and comments in the list, are lost with a save.
- **A config file with a second name (a hard link) loses it with the first
  save:** the other name keeps the old text. Use a symbolic link.
- **`session.json` that can't be read** (a mistake, a newer Duet) is copied to
  `session.json.kept` before a new one takes its place. Only the last such copy is
  there.
- **The trash with thousands of entries is slow to move in** (each key draws
  every row: 6 s for 2,000 entries in a debug build). Its rows are not of one height,
  as long names and folders wrap, so the list for rows of one height
  (`uniform_list`) can't be used.
- **`keymap.toml` is not read yet.** Only the built-in Total Commander keys
  apply, and nothing is said about a mistake in the file.
- **FR-OPS-03: no current-file progress.** The operation manager showed
  the job's totals only; the per-file fields were always 0.
  *Closed 2026-12-17 by PR #98 (`feature/G3-current-file-progress`)*: a running
  job's row shows the file being copied (or verified) with its own bar.
  With several copies in flight it names the one that started first and
  adds "+N copying alongside"; files that finished copying and wait for
  a batched durability flush are shown as "writing N to disk", not as
  current. Only the source's name is shown, not its target directory.
  The operation tray still shows aggregates only.
- **FR-OPS-03: a copy's progress was what was handed to the kernel, not
  what is on disk** (2026-12-20). Bytes count when
  `copy_file_range`/`write` return, so on a slow disk the bar reached
  100% while the data was still in the page cache, and a batched copy's
  files are "on disk" only after its group commit ("0/17 files • 2.1 GB
  of 2.1 GB • 125 B/s • ETA 0:00" for half a minute on the G3 test
  day). *Option A (PR #107)* named the stage ("17/17 copied • Saving to
  disk… • 0:12 elapsed"). *Closed by option B
  (`feature/G3-copy-progress-on-disk`)*: the stage has progress of its
  own -- "17/17 copied • 1.4 GB of 2.1 GB written • 98 MB/s • 0:07 left"
  with a two-tone job bar (in memory / on disk) and the written share as
  its percentage, then "Confirming…" while the `fdatasync`s that vouch
  for the files run -- from each staged file's page cache
  (`cachestat(2)`, Linux 6.5+), display only. The figure is a lower
  bound: it may lag what is on disk, never run ahead of it. What
  remains:
  - Without `cachestat` (older kernels) or when it is refused (files the
    privileged helper made), the figure counts all of the machine's
    Dirty+Writeback+WritebackTmp (the last: FUSE writeback-cache pages)
    as this copy's, up to what waits: still never high,
    but while other programs have dirty data it reads low -- often
    nothing until the machine's backlog falls below what the copy has
    waiting. Without either source, option A's stage.
  - Only batched copies have the stage; per-file durability (moves, the
    `PerFile` setting) makes each file durable before the next, and has
    no on-disk figure.
  - Measured on a rotating disk (2 GiB, eight files, two runs): the
    figure never ran ahead of the device's written sectors and ended
    equal to the total; it trailed them by 250–300 MiB in one run and by
    up to 775 MiB early in the other (pages queued for writeback count as
    not yet on disk until their I/O completes, as does filesystem
    metadata), within 120 MiB from the middle of the flush on.
  - While copying, files are counted as completed only.
  - A copy that has reported before and then reports nothing for max(5
    s, 3 × its usual gap), with no flush or prompt to wait for, shows "no
    progress for N s"; a rising ETA climbs at most 10% of its starting
    value per second, so after a sudden large slowdown it can take a
    while to reach the true figure; the bars have no accessible
    description (GPUI has no accessibility API; T-9.1.15).
- **FR-OPS-02: queued jobs could not be reordered from the UI.**
  *Closed 2026-12-17 by PR #90 (`feature/G3-queue-controls`)*: `Ctrl+Up`/`Ctrl+Down`
  in the operation manager move a waiting job; a started job cannot be
  moved and the manager says so.
- **FR-NAV-02: the cursor row looked the same in the active and the
  target panel.** *Closed 2026-12-17 by PR #95*: the target panel draws
  its cursor as a 2 px `cursor_inactive` frame; while the command line or
  a dialog has the focus, the panel the user came from stays the active
  one, cursor, header and border alike.
- **FR-SEL-05: the footer counted directories in "m files" and added a
  selected directory's inode size to x, so x could exceed y.** *Closed
  2026-12-17 by PR #92*: files and folders are counted apart and no byte
  figure includes a directory's inode size, only a size Space computed.
- **FR-NAV-03: "lock with directory changes allowed" had no behaviour
  of its own.** *Closed 2026-12-18 by PR #101
  (`feature/G3-locked-tab-dir-changes`)*: such a tab keeps its locked
  directory and returns to it as TC's does; what differs from TC is in
  the entry below.
- **FR-NAV-03: what differs from TC's "Locked, but directory changes
  allowed" tabs** (2026-12-18, `feature/G3-locked-tab-dir-changes`).
  Such a tab returns to its locked directory when it is left for
  another tab, when its header is clicked while active, on `Ctrl+\`,
  on `tab.goto_locked_dir` and after a restart, as TC 11 does by
  default. Not reproduced: TC's option to keep the tab where it was on
  a tab change ("Return to locked tab root directory on tab change",
  `DirTabRevert=0`) has no Duet setting; TC's tooltip with both paths
  is a label instead (`![L+] base › here`, the second part cut with an
  ellipsis); TC marks both lock kinds with `*`, Duet writes `[L]` and
  `[L+]` so the two can be told apart; TC keeps a directory other than
  the locked one through a restart made with `cm_Exit 1`/`2` (its
  restart command), Duet has no such restart and always restores such a
  tab at its locked directory. Duet's own rule, owner decision (G3
  review): when the locked directory is deleted or renamed away while
  the tab shows it (also when the tab is sent back to it), the tab walks up to the nearest folder that can
  be listed, as any panel does, and that folder becomes its locked
  directory; the usual "no longer exists" notice adds "this tab's
  locked folder is now ...". At start-up the existing rule for every
  tab applies instead: an `[L+]` tab is saved at its locked directory,
  and if that directory no longer exists the tab is not restored, like
  any other saved tab whose directory is gone (`resolve_panel_session`);
  the owner confirmed this rule on 2026-12-18 and it stays as is. What TC does in either case is
  not known. The
  behaviour was taken from TC's change log, not checked against a
  running TC 11 (design.md Appendix A, A.4).
- **Open: FR-OPS-05, metadata that could not be applied to a copy**
  (xattrs, the owner) is written to stderr, not to the job report. A group or an
  access list is in the report if the copy is closed to somebody for it.
- **Open: a job killed just after it finished does not show its report
  again** (found 2026-12-17). Once `JobFinished` is durable, startup
  recovery has nothing to offer for the job: it lists only jobs with
  work or scratch files left. If Duet dies between that record and the
  report reaching the screen, the entries the job skipped or failed on
  stay in its journal and are not shown. Nothing is lost or half-done;
  the user is not told what was left out. For a job whose last step is
  a `Skip` the window includes the `Skip`'s own record, which can be
  committed together with `JobFinished`. *To close:* decide whether a
  finished job with skips or errors should be listed once at startup.

## FR-NAV-06: what sorting does not do yet

**Found during:** G3 audit item 5 (branch `feature/G3-sorting`,
2026-12-17), while closing the audit's FR-NAV-06 entry above.

- **Ctrl+F3 and Ctrl+F4 do nothing on a stock KDE Plasma or Xfce
  session.** Those desktops bind them to "switch to desktop 3 / 4", and
  a window-manager shortcut never reaches the application. Xfce is
  believed to bind Ctrl+F1 to Ctrl+F12 by default (not checked on a live
  session), in which case Ctrl+F5 to Ctrl+F7 are taken too. The keys are
  kept by owner decision (design.md Appendix A.3). Workarounds: free the
  keys in the desktop's shortcut settings, use the command palette
  ("Sort the panel by name", ...), or click a column header in Full
  view.
- **The keys and their directions are not verified against TC 11.**
  The Ctrl+F3..F7 mapping is `docs/keymap-tc.csv`'s, marked `uncertain`.
  Duet's rules: the active sort's key reverses it; date and size start
  newest / largest first, name, extension and attributes A to Z (header
  clicks too); Ctrl+F7 always selects unsorted and never reverses.
- **Brief and Thumbnails show the sort in the footer only,** in words, and
  so does Full view when the sorted column is hidden (Ext and Attr are by
  default). By name, A to Z, nothing is said.
- **Unsorted keeps directories first** when `sort_directories_first` is
  on. A Duet choice, not checked against TC. It is the order the
  filesystem returned, not creation order, and shows no header arrow.
- **`panels.default_sort_column` and `default_sort_order` are read
  nowhere.** A new tab takes the active tab's sort; a first start, or a
  tab whose session has none, sorts by name ascending.
- **Directories-first and natural order have no key.**
  `sort.toggle_dirs_first`, `sort.toggle_natural` and
  `sort.toggle_direction` are in the catalogue but not wired; the
  settings file is the only way to change the first two.
- **Collation is ICU's root locale**, not the user's: names in a
  language whose order differs from the root order (Swedish `å`, for
  instance) sort as the root order puts them.
- **`case_sensitive_sort` only decides which case comes first.** Case
  never outranks the letters (`apple` before `Banana` either way); with
  the setting off, `readme` sorts before `README`, with it on `README`
  comes first. Entries that tie on the active column (same size, same
  date) are ordered by their name's raw bytes, so `Zeta` comes before
  `alpha` among equal-sized files.
- **A re-sort runs on the UI thread.** A header click, a sort key or a
  settings change re-sorts the listing synchronously: for a 1M-entry
  directory that is a visible pause (`docs/perf-baseline.md`, "Sorting").

## T-3.2.5: what live refresh does not do

**Found during:** connecting `duet-index`'s watcher to the panels
(branch `feature/G3-live-refresh`, 2026-12-18; G3 audit "not blocking"
note). The visible tab of each panel follows changes other programs
make to its directory (`panels.auto_refresh`, default on). When the
shown directory is deleted, renamed away or replaced by a file, the
panel moves up to the nearest directory that still exists, with the
cursor on `..` (never on an entry, not even one of the vanished name:
a file key already on its way must hit nothing), and a notice says so;
one that can no longer be read keeps
its listing, and the footer starts with "Out of date (F2 retries)". If
it is denied, a notice says so as an error and it stops being watched;
F2 says so again, and watching resumes once the folder can be read. If
the read fails for another reason (an I/O error, a timeout, a lost
connection), a warning says so once and live refresh keeps trying.
What live refresh does not do:

- **A replaced folder is not always noticed.** If another folder takes
  the shown one's place under the same name, a reread drops the marks and
  puts the cursor on `..`. A branch view or a results tab keeps its marks
  by path instead. A swap in the instant between identifying the folder
  and listing it goes unnoticed, and so does a replacement with the same
  modification time and an identical listing, until F2 or a finished job.
- **Keys typed ahead reach the parent folder.** After the panel moves up
  by itself, a single file key does nothing, but a movement key followed
  by a file key acts on the entry it moved to. With delete confirmation
  on, the dialog names that entry.
- **It rereads the whole directory, not a diff, and not within 100 ms
  of every change.** `DirectoryModel::apply_diff` (T-3.2.7) is not
  built, so each refresh lists the directory again and rebuilds the
  model on the UI thread. The first change after a quiet spell shows
  after the 50 ms debounce plus one listing; changes that keep coming
  show at most every 500 ms, and a very large directory under constant
  change (where a rebuild itself is slow) every 8× the rebuild's cost,
  up to every 5 s, so the UI thread spends at most about an eighth of
  its time on them. *To close:* T-3.2.7's diff path.
- **A computed folder size is not dropped when something deep inside the
  folder changes.** The watch is non-recursive: it sees a folder created,
  deleted, renamed or touched, and drops that folder's computed size
  then (and whenever the folder's own modification time moved), but a
  file growing two levels down leaves the old size showing until Space
  is pressed on it again. F2 and the reread after a job keep computed
  sizes by the same rule (the folder's own modification time), so they
  do not clear such a size either.
- **Network and FUSE mounts are polled every 1 to 30 seconds** (faster
  while they change), in addition to inotify, which only sees changes
  made through this machine. A directory on such a mount shows a change
  made elsewhere up to 30 s late; the panel's footer says "polling for
  changes".
- **Out of inotify watches or instances, the panel polls instead** (same
  interval; the footer says "polling for changes"), and one warning per
  session names the limit: `fs.inotify.max_user_watches`,
  `fs.inotify.max_user_instances`, or Duet's own open-file limit
  (`ulimit -n`). Raising it restores immediate updates.
- **A hung network mount can stall live refresh for its panel.** Pointing
  the watch (`statfs`, `inotify_add_watch`) runs on the core runtime's
  blocking pool, one job per panel; on a hard NFS mount whose server is
  gone those calls may not return, and that panel's watch then stays on
  the previous directory (one blocked thread per panel, not per
  navigation). Listing such a directory hangs the same way, so the panel
  shows it loading anyway.
- **A quick search or filter holds refreshes back** until it ends (a
  refresh would drop the filter or move the match); the listing then
  catches up within half a second.
- **Symlinks:** a symlink in the directory that is pointed elsewhere by
  removing and recreating it shows as such; one retargeted in place
  (`ln -sfn` replaces it, which is seen) is fine, but a change inside the
  symlink's target is not seen. A panel showing a directory reached
  through a symlink watches the directory the link pointed to when the
  watch was set up; if the link is retargeted, the panel follows the new
  target only on the next navigation or F2.
- **Between reading a listing and the watch starting, only entries added,
  removed or renamed are caught** (the directory's modification time is
  compared, to avoid listing every directory twice per navigation); a
  file rewritten in place in that window (tens of milliseconds) shows its
  new size only on the next change or F2. A tab shown again is compared
  entry by entry.
- **`rmdir d && mkdir d` on an empty shown directory that something
  else holds open** (a shell's working directory) produces no inotify
  event at all, so the panel keeps watching the old, deleted directory
  until the next F2 or navigation (an F2 notices the new inode and
  re-points the watch). With entries in `d`, their removal is reported
  and the panel re-points by itself.
- **If no ancestor of a vanished directory can be listed** (the whole
  mount is gone), the panel keeps the listing, says the folder can't be
  reached, and stops following it until it navigates. This case has no
  automated test.
- **Names that are not valid UTF-8** are listed with U+FFFD for the
  invalid bytes, and marked as such, so none is taken for a file that is
  really called that. Two of them that look the same are one name to a
  refresh: marking one may mark both, a computed size may land on either,
  and the cursor may move to the other. No command that needs the file
  works on either of them (Duet says why). Enter on such a search result leaves the cursor on no
  file when several look the same.
- **A folder whose path is not valid UTF-8** can't be added to the
  hotlist or copied or inserted as text, and a tab on one comes back after a
  restart in the nearest folder above it whose path is.
- **Not refreshed live:** the Tree view's own directory tree, a fed search
  listing (it is not the directory's listing; F2 re-stats its entries),
  and hidden tabs (each compares what it shows with the disk when shown
  again and rereads if they differ). In Brief and Thumbnails views a
  refresh does not keep the view's scroll position anchored as the Full
  view does.
- **`panels.auto_refresh` is read at startup**, like the other panel
  settings; changing it takes effect at the next start. With it off the
  footer says "auto-refresh off".

## Keys that come too early do nothing

A key held down, or pressed twice in a row, is for what was on the screen when
it was pressed. So for 0.3 s after something new is shown some keys do nothing:

- **Trash:** Enter, D and E, after it opens and after each of them. "Press D
  again" and "Press E again" want a second press after that time.
- **A job's report:** Enter and R, after it opens.
- **After a job's question is answered:** all keys in the panels, and Enter and
  Esc in the command line. In a dialog below it all keys but those that type
  into a text field.
- **After another dialog or list closed with Enter,** after a dialog was left
  with Esc, and in a dialog opened from the command palette: Enter.
- **On a file,** Enter, "Open" and a double click after the panel went to
  another folder, and after a program was started. Going into folders and
  archives does not wait.
- **In "Open With":** Enter, after the list opens.
- **In the field for a running command's answer:** Enter while the field is
  empty, after the command started and after each answer. A question that comes
  later than that has no time of its own: an Enter pressed just as it appears
  answers it.
- **In the hotlist:** Delete, after each Delete.
- **In the list of operations:** all keys but the arrows, after another job has
  come under the cursor. That happens only when the list was empty or the job is
  gone from it: the cursor goes with its job, also down to the finished ones.

The second click of a double click whose first one closed a question or a menu
does nothing either. The time that Duet takes to draw is not part of the 0.3 s,
up to 1.5 s in all: Duet knows when it handles a key, not when it was pressed.

Keys held down stop at a change of window, too: an arrow key must be pressed
again. Except in the delete and the attributes dialog nothing says that a key
was not taken.

## T-3.2.5: when the file under the cursor is deleted by another program

The cursor moves to the neighbour, as after a delete in Duet. F8 and Shift+F8
without a selection ask there and name the file, even with
`confirm_delete = "never"`, until the user moves the cursor, marks something,
or views or opens the file; if the lost file comes back before that, the
cursor goes back to it. The same when all the marked files are gone: F8 would
then be about the file under the cursor. After the user's own delete or move
there is no question, and after Shift+F6 the cursor stays on the renamed
file. A delete or move started from the other panel counts as another
program's in this one. The quick filter puts the cursor on the first name that
matches, or on nothing; Esc brings it back. What that leaves:

- **A job that no panel started counts as another program's in both**: a paste
  of files that another program cut, and one that was taken up again after a
  crash. A paste of files cut in Duet, and "Re-run failed and skipped", count
  as the user's own in the panel the files were cut in, or the first job was
  started from.
- **A job that failed or was cancelled part of the way asks once more than
  needed.** Its files do not count as removed by the user, not even those it
  did remove, unless the panel saw them go while the job was still running.
- **Search results do not get a lost file back.** A reread only drops
  entries from them, so the cursor cannot return.
- **Marks do not come back** with a marked file that disappears and returns.
- **With `restore_selection_after_operation = false`** F8 asks after every
  finished copy that ended the marks, since it is then about another file.
- **Only delete asks.** F5, F6, Shift+F6 and Ctrl+A open a dialog that names
  the file in any case and says why it is this one; Ctrl+X takes the
  file under the cursor and says so in its notice.
- **A program that saves by writing a new file over the old one** (many
  editors do) makes another file of it: F8 on it asks once more and says that
  it was replaced, until the user moves the cursor or marks it again. Not
  so for the very file the user's own copy or move put there -- unless the
  drive does not say when a file was made, or the job failed: then it is
  asked about as well. An older file that another program moves there
  (`mv`) is another file, whatever its time says.
- **After a restart** the file under a tab's cursor is known by its name
  only: one that was replaced while Duet was not running is not noticed.
  (Alt+Left, Alt+Right, going up and a reopened tab do know the file: F8
  asks if another one has its place, or if it is gone.)
- **Back from search results or a branch view** the cursor is on the folder
  the file was in, and F8 asks before it deletes the whole of it, however
  one gets out (Alt+Left, up, a path, `cd`). The same
  for an archive the tab was inside at the last start. Backspace out of an
  archive or a folder leads onto it as ever, and F8 is about it.
- **A folder returned to asks once more than needed** when the user's own
  job took the file away meanwhile, and after marks were left behind there:
  marks do not come back, so F8 would be about the file under the cursor.

## FR-SEL-04 / FR-NAV-07: marked files that the quick filter hides

While anything is marked, no command takes the file under the cursor instead.
F5, F6, F8, Shift+F8, Ctrl+A, copy, cut, copying names and paths, Open and Open
With act on the marked files in view. If the filter hides some, the footer says
"2 selected, 1 hidden by the filter", the dialog says that the hidden ones stay
as they are, and F8 asks even with `confirm_delete = "never"`. If it hides all
of them nothing is done, and a notice says to press Esc. The same goes for a
branch view that is read again, until it has come to the marked files again.
What that leaves:

- **Commands on one file act on the cursor's** whatever is marked or hidden:
  Enter, F3, Shift+F6, the two link dialogs, and inserting a name into the
  command line, as in Total Commander.
- **A dialog ends the filter, also one that is cancelled.** With
  `confirm_delete = "never"` and nothing marked, a delete ends it as well: F8
  pressed again and again goes on with the files that the filter had hidden, as
  soon as the listing shows them. (F8 held down deletes one file.)
- **Folders are never hidden by the filter**, so a marked folder that doesn't
  match is still acted on. It is in view.
- **With `restore_selection_after_operation = false`** a finished job ends the
  hidden marks with the others.
- **Hidden files can't be switched off while Duet runs**, so nothing but the
  filter hides a marked file today. A switch for them (Ctrl+H) has to go
  through the listing's filter, where the same rule holds.

## T-5.2.6: what the delete question does and does not notice

If a file is replaced by another of its name while its delete dialog is
open, Enter does not delete the new one but asks again, and takes no Enter
for the first 300 ms. What the panel showed counts, not only what was there
when the dialog opened, and every policy compares: with `never` the question
then comes after all. A folder that was empty when asked and has something in
it on Enter is asked about again as well, except with `never`. Compared are
the file's device, inode, kind and time of creation; a file that is only written
to is still the one asked about. On a filesystem that keeps no time of
creation, its modification time and size are compared as well, so a file
that has been written to is asked about again. FAT, exFAT and FUSE drives
give a file another inode number now and then, so there the number is not
compared. The panel uses the same rule. What is left:

- On FAT, exFAT and FUSE, where the time of creation is kept, a file made in
  the same step of it as the old one (10 ms on FAT) passes for that one.
- Without a time of creation (rclone, many network drives) a file replaced by
  one of the same time and size passes for it, and a replaced folder is
  noticed by its inode number alone: its modification time says only that
  something in it changed. On FAT, exFAT and FUSE (ntfs-3g) both must differ,
  so one with the old one's modification time (`cp -a`) passes for it, and so
  does any on a drive that makes the number from the path (rclone).
- What the user was asked about again and confirmed goes even if it is being
  written to. One that a program keeps replacing by a new file is asked about
  each time, on a drive that keeps times of creation; stop the program first.
  Without a time of creation
  that takes a second Enter, after which another replacement under the same
  inode number passes as well; on FAT, exFAT and FUSE, any without a time of
  creation, or with the same one.
- Other drives that change their numbers ask once more than needed: CIFS with
  `noserverino`, overlayfs in some set-ups, vboxsf.
- Files without a date on FAT (cameras: it reads as 1 January 1980) are
  compared by modification time and size.
- On X11 a key held down while the window is without the keyboard for over a
  second counts as pressed anew when it comes back.
- The check, for every command, is made right before the job is queued. A
  file replaced after that, while the job waits or runs, goes: the job's
  steps carry paths, not files (`delete_dialog::Checked` is what they would
  need). There is no limit to that time for a job that waits in the queue
  behind others, or for space on the drive. Comparing again in the executor
  would close the gap.
- A file that is written to all the time, on a drive without times of
  creation, is refused as a replaced one by each paste of a cut (stop the
  program first); the dialogs go on after the second Enter.
- With `never` a full folder is deleted without a word, as it says; so is
  one that was empty in the panel and has been filled since.
- F6, Shift+F6 and Ctrl+A compare too, with the same rule, right before the
  job is queued: for a replaced file nothing is done, the dialog stays open
  and says so, and the next Enter (not within 300 ms) is for what is there
  now. A copy goes on with the new file, since it takes nothing away, unless
  its kind changed (a folder or a link in the file's place). What does not
  compare: the symbolic and hard link commands, which take nothing away; a
  paste of files that were copied; a paste of files that another program, or
  another running Duet, cut; and "Re-run failed and skipped", which queues
  the old job's steps again. A paste of files cut in Duet compares and moves
  nothing if one was replaced: then none of them is cut any more. It does not
  compare if something else was copied since and the cut was picked again
  from a clipboard manager. After such a refusal the cut is taken off the
  clipboard; that is so too if another program has cut exactly the same
  paths in the meantime, since the clipboard then says the same.
- Reading the clipboard of another program has no time limit: while a
  program that owns it does not answer, Ctrl+V waits for it.
- Of a selected folder only the folder itself is compared, not its contents.
- Spaces that are not the ordinary one (no-break, em, ideographic) are
  written out in the questions (`[U+00A0]`) but look like it in the panel;
  macOS writes such spaces in the names of its screenshots. Names look the
  same in the questions too when they differ only in look-alike letters of
  different scripts, in a joiner in Arabic script where the letters would
  not join anyway, or in variants of Chinese characters the font lacks.

## FR-CFG-04: `theme_follow_system = false` has no effect

Duet follows the desktop's light or dark preference whatever
`appearance.theme_follow_system` says, and `appearance.theme` is not used.

## A narrow panel leaves columns out

Name keeps 160 px. In a panel too narrow for that and the rest, Modified is
drawn narrower, then columns are left out: Attr, Ext, Modified, Size. The
columns and widths the user set are kept, and come back with the room. The
header menu says "(no room)" beside a column left out. While the listing is
sorted by such a column, the footer says so. A
column can't be dragged so wide that another, or itself, would have to be
left out.

A name too long for its column keeps its extension and the end of its stem.
In the Thumbnails view it does not yet. In the search dialog's list a long
path is cut among its folders, and only then in its name.
For a result in an archive the archive's name stays in sight beside it.
A search dialog too low for its whole form shows one line in its place while
the keyboard is in the results; Tab, Shift+Tab or a switch's key brings it back.
A click on a result leaves the form as it is, for a double click; the next
key that moves the cursor folds it. A search that ends moves the keyboard to
its results, unless something was typed in a field since it began.
Two such names can still look the same ("IMG_2025…_holid.jpeg"). While
nothing is selected, the footer therefore shows the whole name under the
cursor, in the place of the counts, when its row had no room for it (a name
wider than the panel is cut in the middle there too). Where the two don't fit
together, the free space and "sorted by ..." give way to the name; "polling for
changes" and "auto-refresh off" stay. Not in the Thumbnails
view.

At the bottom of a narrow window the last function keys are left out; the
keys work all the same. While a job runs, the operation tray stands at the
end of the command line's row; in a window narrower than 800 px it leaves
out the speed.

A panel's footer that doesn't fit is shortened: "0/2 files, 0/1 dir · 0 B/1.4
KB · 18.3 GB free", without the disk's size. If that doesn't fit either, the
selected and total bytes go before the free space does.

## FR-SEL-03: what the mask dialog does differently from TC

**Found during:** G3 audit item 4a (branch `feature/G3-selection-masks`,
2026-12-17), building the Select group / Unselect group dialog.

- **The top-row `+` / `-` also open the dialogs when no quick search is
  running.** gpui reports the keypad keys under their own names (`add`,
  `subtract`), so the keypad keys are bound apart and always open the
  dialog, even during a quick search or filter. The top-row keys type
  into an active quick search or filter (names contain dashes) and
  otherwise open the dialog too, for keyboards without a keypad. TC sends
  top-row characters to its command line. Recorded as a deviation in
  design.md Appendix A.4.
- **Alt+Shift+Num + for "select all with same name" is Duet's own key.**
  TC 11 has no default key for the command. It is also in the row context
  menu and the command palette.
- **A mask ending in `/` does not select directories.** TC's Num +
  takes `name\` to mean a directory; here directories are included with
  the dialog's Alt+D switch (or Shift+Num +) instead, and `name/` matches
  nothing.
- **On a very large listing the selection appears a moment after the
  dialog closes.** Matching runs on the core runtime (25-75 ms for 1M
  names, see T-4.2.3 in `task.md`); if the listing is re-read, re-sorted or re-filtered in
  that window nothing is applied and a notice asks to press the key
  again.

## FR-NAV-11 / T-6.1.14: what the drives backend does not do yet

**Found during:** T-6.1.14 backend (branch `feature/phase-6-drives-platform`,
2026-12-17, Phase 6 plan B3). Visible in the app through the drive menu
(Alt+F1 / Alt+F2, B18), whose own limits are at the end of this section.

- **Locked encrypted volumes are not listed, and there is no unlock.** A
  LUKS partition that is not open has no filesystem for udisks to report;
  opening it needs a passphrase prompt (udisks `Encrypted.Unlock`), which
  is not built. An unlocked volume is listed and mounts normally, but
  ejecting its drive fails: the volume is unmounted, the LUKS mapping is
  not locked, and udisks refuses to power the drive off while it is open
  (reported as the drive still being in use, below). Eject is not offered
  at all for a drive that carries `/` or another mount that may not be
  unmounted.
- **GVFS mounts are listed, not managed.** They are reachable through
  `gvfsd-fuse` (FR-VFS-07's minimum), but cannot be unmounted from Duet:
  that needs GVFS's own D-Bus unmount call, not built. If the GVFS
  directory stops answering (a hung `gvfsd-fuse`), the listing is
  abandoned after 3 s and the previous list stays until it recovers.
- **Mounts udisks does not know are listed, not managed.** NFS, CIFS,
  sshfs, rclone and other FUSE mounts come from the mount table with no
  unmount action (a user's own FUSE mount could later use
  `fusermount3 -u`).
- **The root filesystem and system volumes mounted outside `/run/media`,
  `/media` and `/mnt` (`/boot/efi`, `/home`) are never offered for
  unmount.** Deliberate.
- **Drives without a filesystem are not listed**: empty optical drives
  and card readers, blank disks, swap. Nothing can be done with them in a
  file manager.
- **The busy report sees only processes Duet may inspect.** Other users'
  processes are unreadable to an unprivileged scan, and with `/proc`
  mounted `hidepid=` they are not even listed. Both are detected (a
  refused read; the `hidepid` option in the mount table) and the message
  then says "and possibly processes of other users" instead of claiming
  the list is complete. The scan also stops after 2 s and says the same.
  Checked: each thread's working directory and every open descriptor.
  **Not seen**: memory-mapped files, a loop device backed by an image on
  the mount, a swap file on it.
- **A drive still in use after its volumes are unmounted** (open LUKS
  mapping, active swap partition, a mount Duet does not list) makes eject
  fail with "the drive is still in use (encrypted container, swap, or
  another mount)", without naming a process: there is none to name.
- **Losing the system bus is not recovered from.** If the D-Bus
  connection to udisks closes (dbus-daemon restarted), udisks is reported
  unavailable and stays so until Duet restarts; the mount table and GVFS
  keep updating. A udisksd restart, by contrast, is followed.
- **A GVFS mount can show up a moment late.** The list is re-read on
  GVFS's `MountTracker` signal, which can arrive before `gvfsd-fuse` shows
  the new directory; the next mount-table change or GVFS signal catches
  up.
- **A mount or unmount has no timeout.** It can wait on a polkit dialog
  for as long as the user leaves it open; dropping the future cancels the
  wait (B18 decides how the bar offers that).
- **"A USB stick shows within 1 s" is verified on a mock, not on
  hardware.** On the mock the volume is listed about 1 ms after udisks
  announces it; the hardware check is owner UAT with
  `cargo run -p duet-platform --example drives_watch`.
  `udisksctl loop-setup` would automate it but needs polkit
  authorisation, which an unattended run does not have.


### The drive menu (B18, 2026-12-23)

- **TC's `Alt+F1` / `Alt+F2` do not reach Duet on stock GNOME or KDE**: the
  desktop takes them (overview / run dialog; launcher / KRunner). Use
  `Alt+Shift+F1` / `Alt+Shift+F2`, the command palette, or free the keys in
  the desktop's shortcut settings (design.md Appendix A.4).
- **A letter only moves the cursor; Enter opens** (TC switches at once).
  Deliberate, design.md Appendix A.4.
- **A mount cannot be cancelled.** Esc while a row says "Mounting…" closes
  the menu and the panel does not move, but udisks finishes the mount (and
  polkit's prompt stays up) regardless; a failure is still reported.
- **Esc cannot end a system call.** A dialog closes at once and its job is
  not started, but planning that hangs on a dead drive keeps one of the
  core runtime's threads (at most 8) until the call returns, if ever.
  Quitting then closes the window, but the process stays until the drive
  answers. The job is given up: nothing starts when it does.
- **The operation-queue check is Duet's own queued jobs only, and by
  path.** An unfinished copy, move or delete in the queue with a step under
  the drive's mount points blocks unmount and eject. Not seen: a job still
  being planned in its dialog (it is not in the queue until planning ends;
  the dialog says "Preparing the copy…" when that takes a while, and Esc
  gives it up: it never gets into the queue, or, if it was handed over in
  that very moment, it is stopped and a message says that Esc came too late),
  a job started while polkit's prompt for the unmount is up, a job that
  reaches the drive through a symlink, and steps on a nested mount (inside
  an archive) -- to revisit when pack/unpack lands. The executor's own
  device guard (a separate ops change: a destination whose filesystem
  changed under a job stops it) is the backstop for these. Other programs
  are what the backend's busy report covers. If the check itself fails,
  the unmount is refused.
- **The palette's `drive.unmount` / `drive.eject` match a folder to a
  volume by `st_dev`.** A btrfs subvolume inside a mount reports a
  different device, so a folder there gets "not on a volume Duet can
  unmount" (to fix with the mount IDs of `/proc/self/mountinfo`). The volume
  mounted at `/`, and volumes udisks flags as system, are never offered.
- **A hung network mount** makes the palette's lookup give up after 3 s
  ("Duet can't tell which drive this folder is on"), but the blocked
  `stat` keeps one thread of the core runtime's blocking pool until the
  mount answers, one per attempt. If the folder or the focus changed by the
  time the lookup finishes, nothing is asked: a notice says to run the
  command again.
- **Locked LUKS volumes, unmanaged mounts and GVFS mounts** behave as listed
  above: not shown / no unmount / no unmount. The menu says "cannot be
  unmounted from Duet" for them.
- **A panel showing a folder on a volume that is unmounted** is moved by
  live refresh's walk-up when the folder disappears (`/run/media/...`
  mount points are removed by udisks). For a mount point that stays (an
  `/etc/fstab` entry under `/mnt`), the panel shows the now-empty directory.
  Not exercised against a real unmount in tests.
- **No drive buttons or drive bar** (TC's button row above the panels): the
  menu is the only surface. Labels and sizes are not translated yet
  (T-9.1.14).

## UI-thread I/O left after the startup-config change

**Found during:** the startup-config review fix (branch
`refactor/settings-load-once`, 2026-12-18), which moved every config
read out of `Workspace::new` into `StartupConfig::load`, run before the
window opens, and armed a debug guard on config I/O (`duet_config::guard`).

- **Starting the theme-file watch still touches the filesystem on the UI
  thread.** `theme_controller::spawn_file_watch` creates `themes/` with
  `std::fs::create_dir_all` and registers an inotify watch, at startup and
  on every desktop light/dark switch. Both are single metadata syscalls
  on the config directory, not reads, and neither goes through
  `duet-config`'s guarded I/O, so the guard does not see them. Moving the
  watch start to the core runtime (as `SortPrefs::install_from` does)
  would close it.
- **A slow config directory now delays the window instead of freezing
  it.** The startup reads take as long as before; they simply run before
  the window opens (a home directory on a stalled network mount shows no
  window until they finish or fail).

## T-4.1.1: the title bar follows the compositor's decoration choice

**Symptom:** on a compositor that decorates windows (COSMIC, KDE, most
X11 window managers) Duet shows only the compositor's title bar. On
GNOME (Mutter offers no server-side decorations to Wayland clients)
Duet draws its own bar with move, double-click maximise and the window
buttons. The switch at runtime (a compositor that changes its answer
while the window is open) is handled by re-rendering on GPUI's
appearance notification and has not been seen on a real desktop.

**Why recorded:** user-visible difference between desktops, by design
(G3 UAT round 2, owner: "keep only the system one"). Headless tests can
only force the client-decorated mode; the GNOME bar and the runtime
switch are manual checks. The window title is "Duet — <active folder>".
No installable `.desktop` file ships yet (only the S-8 packaging spike's
`org.duet.HelloGpui.desktop`), so there is no `StartupWMClass=duet`
for docks to group the window by; the window's Wayland `app_id` is
`duet`. Left for phase 11 packaging.

## T-6.1.1: when an open archive counts as changed

**Found during:** the safety audit and review of the B5 path guard
(2026-12-24). An archive is taken for the file that was opened while its
size, modification time, ctime, device and inode are the same.

- **A chmod, a rename or a new hard link of an open archive makes its
  member reads fail until it is reopened**, although the bytes are the
  same: the kernel moves the ctime for these as it does for a write, and
  without looking at it a rewrite that puts the old modification time back
  would go unnoticed and members would return the wrong bytes. The error
  is `Retryable` ("the archive changed since it was opened"); opening the
  archive again reads its index anew. A job that is pinned to the archive
  (`Vfs::pin`, T-6.1.10) gets a final error instead, for the members it is
  reading and all that follow; started again, it reads the archive as it is
  then, also if a panel still shows the old one.
- **A rewrite in place at the same size within one tick of the
  filesystem's timestamp clock goes unnoticed** (a few milliseconds; a
  second or two on filesystems with coarse timestamps). So does one that
  restores the modification time where the backend has no ctime, or had
  one that moved with every `stat` when the archive was opened. (That is
  decided at the open, by several looks before the archive is read and
  again after: a `chmod` in a tight loop, `cp -a` still setting extended
  attributes, or two archives exchanged in a loop, at both of those moments,
  makes it look so for as long as the archive stays open.)
- **On a remote drive, a folder on the way to the archive that is swapped
  for another and back while a member is being opened goes unnoticed**, and
  the member's bytes then come from the other archive: only the path can be
  looked at there, before and after the open. On local drives the opened
  file itself is compared (T-6.1.10).
- **On FAT a rewrite in place that puts the modification time back goes
  unnoticed**, by a job at a member's end too: FAT keeps one time for both,
  so nothing tells the old version from the new (exFAT is the same once the
  drive was mounted again, and so is sshfs). A job that is resumed compares
  each member's size and time there (`ContainerStamp::compare`).
- **Writes through a memory mapping made before the archive was opened can go
  unnoticed**: the kernel moves the times when a page is written to for the
  first time, not for each write after that. A job can then copy a member
  that is part old and part new. Few programs change archives that way.
- **On NFS and SMB another computer's rewrite may be seen late.** A job asks
  the server anew at each member's end (`FileSystem::stat_fresh`), but what
  the server says of a file somebody is still writing can be some seconds
  old, and a panel's check goes by what this computer remembers. (From the
  documentation of the kernel; not tried with a server.)
- **An archive that is written to while it is opened from a copy** (remote
  drives, an archive inside a compressed one) fails to open: "open it again
  once nothing writes to it". A remote file that shows another modification
  time at every look can be browsed, but no job reads from it; it has to be
  copied to this computer first.
- **A drive cannot be ejected while a job copies out of an archive on it**,
  also while the job is paused: it keeps the archive open. (From the step on
  in which F5 copies out of archives, T-6.1.10.)
- **A member that is being read in a panel or the viewer when its archive is
  rewritten in place can show bytes of both versions**, unless the format's
  own checksum notices. A job looks at the archive again at each member's
  end (`Vfs::pinned`) and fails instead.
- **The table of contents of a very large archive is not kept once it is
  closed**, so entering it again reads it again. Closed archives' indexes
  share 256 MiB (`MountTableConfig::index_cache_bytes`, by estimate), which
  an archive of about half a million members takes on its own.

## T-6.1.2: what the archive framework does not do yet

**Found during:** T-6.1.2 (branch `feature/phase-6-archive-framework`,
2026-12-23, Phase 6 plan B4). Browsing in the panels came with B5; what
that does not do yet is the next section.

- **Hostile members are counted, not listed.** A member with a traversal,
  absolute, drive-prefixed, NUL-containing or overlong name, or shadowed
  by a later one, is left out. The panel says how many on opening, and the
  footer keeps the number; which ones is only in the index (`rejected()`).
- **Case collisions are kept.** `README` and `readme` in one directory
  are distinct names on Linux and both are listed; the index can report
  them (`case_collisions()`), but nothing warns yet when extracting to a
  case-insensitive filesystem (T-6.1.9). Names that differ only in
  Unicode normalisation (NFC vs NFD) are not detected at all.
- **Duplicate member names: the later one wins.** This matches what
  `tar x`/`ar x` leave on disk; the earlier member is not reachable.
- **`ar` names cannot end in a space.** The header pads short names with
  spaces, so trailing spaces in a short name are indistinguishable from
  padding and are dropped (as `ar t` does).
- **Thin `ar` archives are refused**: they name files outside the archive
  by path.
- **A non-UTF-8 name is decoded as CP437** for Unix formats (`ar`, later
  tar): a name written in another 8-bit code page (KOI8-R, Windows-1251)
  shows up mis-decoded rather than not at all.
- **Accepted names are not necessarily printable.** The sanitiser makes
  every component a plain name, but a name may still contain newlines and
  other control characters, bidirectional overrides (U+202E) or a leading
  `-`. Anything that shows a member name or passes it to a command must
  escape it.
- **Extraction is not built (T-6.1.9), and must add what browsing does
  not need.** Rules written in `crates/duet-archive/src/index.rs`
  ("Rules extraction must follow") and listed as data-safety cases on the
  T-6.1.9 row: refuse extraction to a case-insensitive destination when
  the archive has case collisions (`D -> /home/u/.ssh` beside
  `d/authorized_keys`); open destination parents without following
  symlinks; recreate a link only if it resolves inside the extraction
  root; for archive sources apply the umask and do not copy uid/gid
  unless asked (the copy engine's `metadata_to_patch` copies them today).
- **The index can take 700–830 MB at the default limits.** Measured by
  the safety audit with hostile `ar` archives built to hit the member,
  node and name-byte caps together (peak process RSS 0.84–0.96 GB,
  including the archive held twice by the test harness). Lower
  `ArchiveLimits` to lower that.
- **`MemFs` (the test backend) follows symlinked parents on the read side
  only.** Its write-side methods still treat them as missing.

## Browsing archives in the panels: what it does not do yet

**Found during:** T-6.1.1 / T-6.1.2 (Phase 6 plan B5), 2026-12-24.

- **Nothing is copied out of or launched from an archive** until B10/B11.
  F3 and the quick view read members; Enter on one, F5, Ctrl+C, the
  attributes and the search say that they are not available there.
- **Folder sizes (Space) are not computed inside an archive.**
- **Scrolling back a long way in a large compressed member is slow** in
  the viewer: the member is decompressed again from its start.
- **After a restart a tab that was in an archive shows the folder the
  archive is in.**
- **PKWARE strong encryption is not supported,** and has its own message.
  Other encrypted archives ask for their password (T-6.1.5, below).
- **An archive that is being written is reopened at growing intervals**
  (eight times what the last opening took, up to a minute). F2 does not
  wait.
- **On a mount whose ctime means "now" but moves in steps,** for example
  behind an attribute cache, an open archive starts failing with "the
  archive changed" until it is refreshed (F2). No wrong data is read.
- **While a tar is open its file is held open,** so another program's
  unmount of that drive can be refused. Duet's own unmount closes it first.
  A 7z's is held for a minute after a file in it was read, and for as long
  as the viewer shows one.
- **Zip times without a time zone are shown as stored,** times on disk as
  UTC, so the same file can differ by the zone's offset.
- **A command typed while `cd` is still on its way waits for it** and runs
  in the new folder. If the `cd` fails, is cancelled with Esc or another
  navigation takes over, or the user has gone to the other panel or tab,
  the command is not run, but shown above the field as "Not run"; Up
  recalls it (FR-TOOL-06 above).
- **Esc right after `cd` goes back to the panel and the `cd` goes on.** Once
  the footer says that the folder is being opened (after 300 ms), or when a
  command was entered or begun after the `cd`, Esc cancels it instead, and
  the commands are shown as "Not run". Until the panel is there, file keys
  do nothing.
- **When an archive goes away by itself** (deleted, or its drive is
  unmounted) the panel shows the folder it was in with the cursor on `..`,
  not on the archive, so that a key pressed at that moment hits no file.
  The same when the history leads to an archive that cannot be opened (any
  more). Leaving with Backspace puts the cursor on the archive.
- **When an archive is replaced by another version, its marked files are
  unmarked,** also those that did not change: only the names could be
  compared. A notice says so. The cursor stays on its name. A new mode or
  owner of the file alone keeps the marks.
- **A notification can cover the right edge of a dialog in a narrow
  window.** Clicking it, or Esc once the dialog is closed, takes it down.

## FR-VFS-06 / T-6.1.10: what a copy out of an archive leaves out

(Planned and tested; the copy command does not offer it yet.)

- **Symbolic links that lead out of what is copied, or could,** are not made,
  and the report names them: they would lead to something else at the
  destination. So a link in `bin` to `../lib` is left out if only `bin` is
  copied. One that goes down and up again (`a/../b`) is left out too, also where
  it is harmless: where it leads depends on whether `a` is a link then.
- **A link can still lead out through one you already have there.** If the
  destination has a link `A` that leads elsewhere, the archive's link `l` to `A/x`
  leads there too. Nothing is written through it.
- **With "skip" or "rename", a link can lead to a file of yours.** If `x` is there
  already and is kept, the archive's link `l` to `x` leads to yours, not to the
  archive's.
- **Files whose password is not known** are left out and counted. If a password
  opens none of the first 16 files it is tried on, the rest of that archive counts
  as not to be opened with it.
- **A copy resumed after a restart does not know the password any more.** The files
  that need it are left out and counted. One that was copied, but not finished
  when Duet ended, gets its time and mode, and the report says that it is there but
  could not be checked.
- **A copy is only resumed out of the same archive.** If it was changed, replaced,
  moved or deleted since, or another drive mounted in its place, the resume is
  refused; the job can be discarded. An
  archive that was rewritten with the same size and got its old times back is
  taken for the old one if the files still to be read have the same names, sizes
  and times: one copy can then hold files of two versions.
- **If the drive with an archive stops answering, a copy can still be cancelled,**
  paused or left at once, but the read it waited for goes on in the background
  until the drive answers or is taken away. After 32 of those, copies out of
  archives fail with "timed out" until one ends, and so does looking into archives,
  also those on other drives: the 32 are counted for all of Duet. Quitting Duet waits up to 10
  seconds for them. Opening the archive when a job starts or is resumed, and a
  destination drive that stops answering, are not covered.
- **On a drive that cannot exchange two files** (FAT, exFAT, NTFS, some network
  drives), an archive that another program moves onto the very file Duet is
  replacing with a copy, in that same moment, is lost: 11 of 4,206 times in a test
  that tries to. The archive is looked for just before the file is replaced, and
  there the two cannot be one step.
- **An archive inside another one can fail to open, or to be read, if the drive
  with the cache folder** (`~/.cache/duet`) **does not keep the copy that is made
  of it there.** There is no second way, as there is for files of a compressed tar
  or a 7z, which are unpacked again. What is read there is compared with checksums,
  so that nothing else is taken for the archive's content. Not compared by Duet is
  a RAR archive's own copy there: the checksums in it have to do.
- **If files in a read-only folder could not be copied,** "re-run failed" ends
  with "permission denied" for them: the folder is read-only by then. Make it
  writable first.
- **Two names that a drive takes for one** (`README` and `readme` on FAT or
  exFAT): the first is copied, the second is reported as left out. That is not
  known before the copy.
- **Owner, group, extended attributes and setuid, setgid and sticky bits** are
  not taken over; the other permissions are, as far as the umask allows.
  A folder nobody may enter gets the right to for its owner.
- **Hard links in a tar or rpm** become files of their own, each with the full
  size.
- **Nothing is moved out of an archive.** Copy instead.
- **An archive that is written over with the same size, and gets its old times
  back, is not noticed** where the drive keeps no change time (FAT, exFAT, some
  network drives). Elsewhere it is. The other way round, a `chmod`, a rename or a
  new hard link of the archive ends a copy that is running, since it looks like
  that. The files copied until then stay.
- **Files of one archive are read one at a time,** in the order they lie in it. A
  copy of many small ones is limited by that on a very fast drive
  (`docs/perf-baseline.md`).

## FR-NAV-10 / T-6.1.13: what the branch view does not do yet

**Found during:** T-6.1.13 (branch view, Ctrl+B), 2026-12-24; review round
the same day.

**Behavior:**

- **Enter or F4 on an untouched view while it is still listing acts on
  whatever sorts first at that moment.** The cursor stays on row 0 until
  the user moves it, and the entry there changes as batches arrive; F8
  always asks while listing, Enter and F4 do not.
- **A folder swapped for a symlink between listing and descending is
  followed by the walker,** so files from outside the tree can be listed
  under paths inside it. Every operation on them is refused by the
  folder check, so this is a display issue only.
- **Files only, the whole subtree.** Like TC's Ctrl+B, the view lists
  every file (and link, device, socket) below the folder and no
  directories. TC's variants are not offered: Ctrl+Shift+B (branch view
  of the selected folders only; design.md Appendix A) and a branch view
  with directories listed too. `duet_vfs::walk::WalkOptions::include_dirs`
  exists for the latter.
- **Names are relative paths, and sorting by name sorts by them.** An
  entry is named `sub/dir/file.txt` in the Name column, so the Name sort
  groups files by folder (Size, Date and Ext sort across the whole list);
  there is no separate Path column. Quick search matches the relative
  path too.
- **Hidden files** follow `navigation.branch_view_show_hidden` (default
  off: dot-files are not listed and dot-folders such as `.git` are not
  walked into), not the panel's own hidden-file setting -- the panel shows
  dot-files whatever `panels.show_hidden` says today. The header says
  "Branch view (hidden files not listed)" when they are skipped.
- **One filesystem, one mount.** Mount points below the folder (other
  drives, network and FUSE mounts, `/proc`, and bind mounts of the same
  filesystem, told apart by mount id) are not entered unless
  `navigation.branch_view_cross_filesystems = true`; the footer counts
  them ("N mounted folders not entered"). A backend that reports no mount
  id (anything but `LocalFs` today) is checked by device only.
- **Folders seen twice are not entered again.** A folder whose
  `(dev, ino)` was already listed -- a bind mount of an ancestor, but
  also overlayfs or NFS reporting colliding inode numbers -- is skipped
  and counted ("N folders not entered: already listed under another
  name"). On such filesystems this can leave real files unlisted.
- **Folders with non-UTF-8 names are not listed.** `VPath` carries text,
  so no path can be built to them yet; they are counted in the footer
  ("N folders not listed: their names are not valid UTF-8"). A *file* with
  such a name is listed under its lossily decoded name, as in any panel, and
  every command on it is refused with a notice (copying its name as text is
  not); so is one on marks that include such a file. What is *inside* a
  copied, moved or deleted folder is not checked: there the job fails on it,
  or, should a file with the decoded name exist beside it, takes that one
  twice. F2 drops such files from search results. Fixing this needs
  `VPath` to carry raw bytes.
- **The entry cap.** A branch view stops at
  `navigation.branch_view_max_entries` (default 2,000,000, roughly
  600 MB) and says so in the footer -- once a batch would go past it; a
  tree of exactly that many files lists in full without the message.
- **While listing, the cursor of an untouched view stays on the first
  row while the file under it changes with each batch.** F8 therefore
  always asks while listing (whatever `operations.confirm_delete` says)
  and the confirmation names the file; Enter, F3 and F4 act on whatever
  is on that row when pressed.
- **No live refresh.** The tree is not watched (one inotify watch per
  subdirectory of a 200k-file tree costs more than it gives); F2/Ctrl+R
  walks it again. So does the refresh after a job in either panel: the
  list empties and streams in again, the selection and the cursor coming
  back by name as their entries arrive (unless the user changed them in
  the meantime), and a cursor entry that is gone moves to its nearest
  surviving neighbour. On a very large tree this is a visible refill
  after every F5/F8, where TC rereads in place.
- **Not persisted.** A tab that showed a branch view comes back after a
  restart as the folder's own listing; entering and leaving it does not
  touch the tab's history (it is the same folder).
- **No remotes yet.** The walker works on any `FileSystem`
  backend and lists archives too; remotes come with phase 7.
- **Rows move while it streams in when sorted** -- once the user has
  moved the cursor or scrolled. Until then the view stays at the top with
  the cursor on the first file; afterwards new entries are merged into
  the sort order around the cursor, which keeps its place on screen.
  Ctrl+F7 (unsorted) keeps the walk's order and nothing moves.
- **Directory symlinks are listed, never followed**, so a symlinked
  subtree is not shown.
- **A folder swapped for a symlink after listing is refused, at planning
  and again at each system call -- except for paste and drag and drop.**
  Right before F5/F6/F8/Shift+F8, Shift+F6, the attributes and link
  dialogs plan anything on a flat listing's entries (branch view or fed
  search results), every folder between the panel's folder and each
  entry is `lstat`ed, and the operation is refused if one is now a
  symlink or no longer a folder (`crates/duet-ui/src/flat_source.rs`).
  The job then records the panel's folder as its source root
  (`Plan::list_sources_from`), and every step resolves its paths beneath
  it with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` (see "Symlink
  swap guard" below), so a swap during a queue wait fails the step
  instead of redirecting it. Paste (Ctrl+V) and drag and drop of items
  cut or copied from a flat listing are neither checked up front nor
  rooted at the panel's folder: the clipboard does not remember which
  listing they came from, so their root is each item's own folder and
  the folders between the panel's folder and it are not guarded. The F4
  editor's save of a nested file is not a job and is not guarded
  either.

**Why deferred:** the AC (a 200k-file tree streams in and stays
operable) is met and measured (`task.md` T-6.1.13); the rest are TC
variants and refinements past it.

**To close this out:** Ctrl+Shift+B over the selection (walk each
selected folder, names relative to the panel's folder); a reread that
walks into a shadow model and swaps it in once complete; a `branch`
flag in `session.json`; route the walk through the mount table with B5;
raw-byte `VPath`s; the flat root carried through the clipboard (and
through the F4 editor's save).

## T-3.1.3 / FR-NAV-10: what the symlink swap guard does not cover

**Found during:** the follow-up to T-6.1.13's safety audit (branch
`feature/phase-6-resolve-beneath`, 2026-12-24), which reproduced F8 of
`sub/x` deleting the outside file after `sub` became a symlink.

**Behavior:** every plan now records the folders its paths were listed
from (`Plan::roots`: each source's folder, or the panel's folder for a
flat listing, and the destination folder). The executor runs the job on
`FileSystem::confined(roots)`: for a path strictly below a root,
`LocalFs` opens the entry's folder relative to the root with
`openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`
(where `openat2` is missing or refused, one `openat(O_PATH | O_DIRECTORY
| O_NOFOLLOW)` per folder) and acts on the name relative to it. A
symlink or a non-folder in place of a folder on the way fails the step
("refused: a folder on the way to it is a symbolic link ...; nothing
was done", `Fatal`, not retried). Each root's folder is recorded at
planning (`JobRoot::identity`, `(st_dev, st_ino)` with symlinks followed)
and a root that resolves to another folder by the time a step runs fails
it too. Below a root, a read (a copy's or a verify's source) or a mode
change of an entry that is now a symlink is refused rather than followed
(a job copies links as links and never reads or `chmod`s one). Resume's
inspection of what already took effect runs under the same guard. What it
leaves open:

- **A root's path is followed as it is at planning.** A root that was a
  symlink when the job was planned is followed to the folder it named
  then, and must still lead there. Roots added after planning
  (`Plan::list_sources_from` records its own; `plan_symlink` and
  `plan_rename_in_place` have no filesystem to ask) are recorded when
  the job starts, so a swap between that and planning goes unnoticed for
  them. A re-run or resume keeps the identities from planning, so it is
  refused too after a remount that changed the drive's device number
  (btrfs subvolumes, a re-plugged stick): plan the operation again.
- **The Attributes dialog no longer changes the mode of what a selected
  symlink points at** (Linux has no `lchmod`); the link's times and owner
  still apply to the link itself.
- **A FIFO, device or socket swapped in for a listed file** fails the copy
  at once ("no longer a regular file") rather than blocking it. With nested roots the deepest one applies, so a
  destination folder inside a flat listing's folder is trusted as a root
  for the sources below it too.
- **Paste, drag and drop, and the F4 editor's save** of a flat listing's
  entries: see the FR-NAV-10 section above.
- **A folder renamed away between resolving it and the call** is acted
  in where it now is (it is the folder that was listed); nothing outside
  that folder is touched.
- **Archives and remotes** have no confined view (`FileSystem::confined`
  returns `None`): they resolve their own paths and are not reached
  through local symlinks. The router forwards the view to each mount.
- **Without `/proc`** the calls the kernel only offers by path
  (extended attributes, `statvfs`) fail for a confined path instead of
  falling back to the unguarded one.
- **Jobs from journals written before `Plan::roots`** resume and re-run
  unguarded.
- **Cost:** each guarded call opens its root and the folder below it (two
  `openat`s and an `fstat` more than by path); see `docs/perf-baseline.md`.
  The router (not used in production yet) builds the backend's view once
  per call.
- **Fault-injection and crash tests** run through wrappers (`FaultFs`,
  `BufferedOnly`, `DeviceFs`) that have no confined view, so they exercise
  the unguarded path; `tests/data_safety/swap.rs` covers the guarded one.

**Why deferred:** each needs something outside the VFS layer (the
clipboard, the editor, raw-byte paths) or is a deliberate choice (roots
by path).

**To close this out:** carry the flat root through the clipboard and the
editor; record the roots `plan_symlink`/`plan_rename_in_place` and flat
listings add at planning; forward `confined` through the test wrappers.

## T-6.1.3 (read): what the zip backend does not do yet

**Found during:** T-6.1.3 read half (branch `feature/phase-6-zip-read`,
2026-12-24, Phase 6 plan B6). Browsable in the panels since B5. Writing into zip archives is B12.

- **Encrypted members: what stays limited.**
  - PKWARE strong encryption and archives with an encrypted central
    directory do not open.
  - One password is remembered per archive, for the session. In an archive
    whose members have different passwords, each switch needs the other
    password again.
  - Encrypted symbolic links are not shown; they count as hidden entries.
  - A password is tried as UTF-8 only; one typed in another code page by an
    old Windows tool does not match.
  - Data read from the middle of a member is not checked yet; the verdict
    comes with its last bytes. A wrong ZipCrypto password passes the quick
    check 1 time in 256. The viewer therefore reads up to 16 MiB before it
    shows anything; in a larger file garbage can be seen while the viewer
    reads on to the end, and it says so (more on that under 7z below).
- **An archive inside an encrypted member is read in full first.** Every
  time it is opened, the whole member is read and checked before anything
  is shown, which takes time for a large one.
- **Changes to an open archive inside an encrypted member can go
  unnoticed, in fewer cases for local files.** The full check above is made
  when the inner archive is opened. After that, the outer file's size,
  times (ctime included), device and inode are compared each time a member
  of the inner archive is opened. For a local file that catches a rewrite
  that put the modification time back: opening the member fails until the
  archive is reopened. Changed bytes are still shown and copied as if they
  were genuine if a member was already being read when the file was
  rewritten in place (a zip member's checksum usually catches that, `ar`
  and plain tar have none), or if the rewrite kept the size and fell within one
  tick of the filesystem's clock. The comparison is made before and after
  the file is opened, so one that falls in between is caught too; what is
  not is a folder above it, or a symlink to it, swapped away and back in
  that moment (T-6.1.1, above).
  Remote files have no ctime, so a rewrite there with the size and
  modification time unchanged, or a server swapping the content, goes
  unnoticed: they need a local copy or a second check first (T-7.1.1). The
  listing itself never looks. An inner archive that was copied to the cache
  folder (inside a deflated or ZipCrypto member) keeps showing the copy,
  which was checked.
- **Decrypted data can stay on the disk.** An archive inside an encrypted
  member is copied whole, decrypted, to `$XDG_CACHE_HOME/duet/mounts` while
  it is open, unless that member is stored with AES in a zip: only there can
  it be read in place. That holds for encrypted members of a 7z too. The
  spill caches add nothing to it: files in a compressed tar or a 7z that a
  password protects, at whatever level, are not kept there, so reading
  backwards in them unpacks the archive again (about once per 768 KiB). The
  copies have no name and are freed when the archive is closed or Duet
  exits, but freed blocks are not overwritten, and swap or hibernation can
  hold the data and keys. If the cache folder is on NFS, a `.nfs*` file
  with the data is visible there until the archive is closed.
- **Only stored, deflate and deflate64 members are readable.** bzip2,
  LZMA, zstd, xz, PPMd and the legacy methods (shrink, reduce, implode)
  are listed and refuse to open with "compression method … is not
  supported"; bzip2/zstd/xz follow once the tar family's decoders (B7) are
  in the workspace.
- **Seeking backwards in a compressed member decompresses it again from
  its start** (compressed members claim `RANDOM_READ`, not `CHEAP_SEEK`).
  Copies read sequentially and are not affected; a viewer jumping around a
  large deflated member is slower than in a stored one.
- **The CRC-32 verdict comes at a member's end.** Bytes a seek skipped are
  read or decompressed and hashed then; a read that stops before the end
  has no verdict. The last byte of a compressed or encrypted member is only
  returned once checked. A plain stored member read in order does the same,
  but after a seek its last bytes come first and the verdict with the next
  read, which copies always make. After a mismatch every read fails.
- **DOS timestamps are read as UTC.** The DOS date/time field carries no
  zone (the writer's local time); members with an extended timestamp
  (0x5455, Info-ZIP and most Unix tools) or NTFS times (0x000A, 7-Zip,
  Windows) show the exact time, the rest can be off by the writer's UTC
  offset.
- **`\` is always a path separator.** Zip names are spelled with `/`, but
  archives made on Windows often use `\`; it is treated as a separator for
  every member, so a Unix-made member whose name contains a literal
  backslash shows up split into directories (what 7-Zip and Windows
  Explorer do).
- **Names in a code page other than CP437 or UTF-8** (a Russian or
  Japanese Windows zip without the UTF-8 flag or a Unicode Path field)
  show up mis-decoded as CP437; there is no per-archive encoding override.
- **Whole-archive refusals.** A corrupt central directory (an extra field
  running past its header, a missing zip64 value, a count that disagrees
  with the end record, members whose data overlap, a member pointing
  outside the data area) refuses the whole archive rather than showing
  the members that parsed; split/spanned archives are refused.
- **A member whose local header disagrees with the central directory**
  (name, method, encryption flag, CRC, compressed size) is listed but
  fails to open.

## T-6.1.6: what the disc image, package and cabinet backends do not do

**Found during:** T-6.1.6 (branches `feature/phase-6-containers` and
`feature/phase-6-rpm-cab`, 2026-12-25, Phase 6 plan B9).

- **Opening a large `.deb` or `.rpm` takes as long as unpacking it once.**
  The files are in a compressed tar or cpio stream, which has no table of
  contents. Measured (release build, a `.deb` of 38 000 files, 925 MB
  unpacked): 9 to 12 s in xz, just under 2 s in zstd. Nothing shows how far
  it is. A package with an uncompressed tar (`dpkg-deb -Znone`) is listed
  without being read whole.
- **A `.deb` whose `data.tar` or `control.tar` is compressed with `.lzma`**
  (dpkg wrote these until about 2011) does not open: it is said to have no
  `data.tar`.
- **Links in `data/` lead where they would on an installed system:** `/` and
  any `..` too many end at `data/`, so none leads into `control/`.
- **An `.rpm` compressed with lzma** (some distributions did this around
  2009, before xz) and delta packages (`.drpm`) do not open. The message
  says which it is.
- **An `.rpm` shows the files it installs,** not its scripts and other
  metadata. Files it only names (`%ghost`) are not shown.
- **Files in a cabinet that are compressed with Quantum** are listed but do
  not open, and **split cabinets** (parts of a set) do not open at all. The
  messages say so. No Rust crate reads Quantum.
- **Reading one file near the end of a large cabinet folder** unpacks what
  is before it: the format has no place to start in the middle.
- **Names in a cabinet that are not UTF-8** are taken for Windows-1252,
  the code page of Western European Windows. The cabinet does not say which
  it was: names from, say, a Russian or Japanese one look wrong.
- **Damage in a cabinet whose blocks have no checksums** may show as wrong
  contents instead of an error. Cabinets normally have them.
- **Damage in a cabinet's table of files** may show as wrong names or
  contents instead of an error: the format has no checksum for it.
- **Damage in an old RPM package** (from before rpm 4.14, 2017) may show as
  wrong names or contents instead of an error: it has no SHA-256 of its
  header and none of its files. With them, both are checked when the package
  is opened, for which the whole package is read, also if it is not
  compressed. Who signed a package is not checked. Nor is a digest of the
  files in an algorithm other than SHA-256, and two damages at once (the tag
  of a digest and what it is for) can go unnoticed.
- **Very old RPM packages** (rpm 3, early rpm 4) with a `Prefix:` may be
  refused ("... is missing"), if the names in their two lists of files
  differ by it. Not confirmed: there was no such package to try.
- **Discs with only a UDF file system do not open** (most DVD and Blu-ray
  images, Windows installation images). The message says so. Where a disc
  has both file systems, the ISO 9660 one is shown, even if it holds fewer
  files, unless it is empty or only has a `README.TXT`.
- **Raw CD images** (2352-byte sectors, `.bin`), a second session of a
  multi-session disc and the boot image of a bootable one are not shown.
- **Files compressed with zisofs, stored interleaved, or on another disc of
  a set are listed but do not open.** The message names the reason.
- **An image that is cut short** (a download that did not finish) does not
  open at all if a file reaches past its end.
- **Names without Rock Ridge or Joliet** are shown as they are stored,
  mostly in capitals, without the version (`;1`).
- **An empty folder `rr_moved`** is shown in images that genisoimage made of
  deeply nested folders. What was in it is where it belongs.
- **Images with very deep folders open slowly:** 80 000 files 200 levels
  down take about 2 s, since each is looked up from the top.
- **A folder that is in an image twice is shown once,** the second one is
  counted as left out. That is what ends a folder that contains itself.

## T-6.1.5 (read): what the 7z backend does not do yet

**Found during:** T-6.1.5 read part, 7z half (branch
`feature/phase-6-7z-rar-read`, 2026-12-25, Phase 6 plan B8). RAR is the
second half; writing 7z is B13.

- **When the password is asked for.** An archive whose names are encrypted
  (`7z -mhe=on`) asks on entering it; in the others, and in a zip, F3 on an
  encrypted file does. Nothing asks unless a key was pressed for it: the
  quick view says that F3 asks, a search leaves such files out and counts
  them, and an archive that took long to open while you went on to something
  else (the command line, the path bar, another panel) only says how to be
  asked: Enter on it, or the path entered again. If the question goes by itself, because the drive is let go of, what
  is typed on goes nowhere until a pause of 0.7 seconds, and the keyboard is
  in the panel then, also when the path was typed into the command line or
  the path bar. After a start no tab is in an archive, so none asks. A changed archive that needs another password stays as it was
  on the screen; leave it and enter it again.
- **What a password's secrecy covers.** It is kept in memory until Duet
  quits, for its archive's path only, and wiped then (work on a 7z key that
  was given up holds it until it is done, a minute at most, or Duet ends);
  it is in no file, log
  or message, and cannot be copied out of the field or brought back with
  undo. An archive put in the place of another one is tried with the same
  password. `session.json` and the log name no file out of an archive with
  encrypted names, only the archive itself. (The names in a zip can be read
  without the password, also where its files are encrypted, and
  `session.json` may have the one the cursor was on.) So an error about something in
  any archive is logged without its path and text. Below `info`, nothing is
  kept of what the libraries for text, X11 input methods and Wayland log,
  whatever `DUET_LOG` says: lines on the screen and typed text are in it. Not
  covered: `WAYLAND_DEBUG=1`, with which the system's Wayland library prints
  what is typed to the terminal; what the desktop and the toolkit keep of each
  key pressed and of a pasted text; the text once "Show the password" was on;
  swap, hibernation, and another program that may read Duet's memory.
- **A password has at most 512 bytes** (in UTF-8). A longer one cannot be
  typed or pasted, and the dialog says so; archives made with one do not
  open. With 7z the work of trying a password grows with its length. Two
  passwords are worked on at a time, those given up with Esc included; a
  third one waits, and the dialog says that it is being checked.
- **A password for a file over 16 MiB may turn out wrong later.** Duet reads
  up to 16 MiB before it says that a password fits, and before the viewer
  shows an encrypted file, so the first F3 on one takes a moment longer. A
  wrong ZipCrypto one that passes the quick check (1 in 256), or a 7z one with
  no small file to try it on, shows garbage at first. The viewer says in its
  bottom line that the password is not confirmed yet, and reads on to the end
  of the file by itself; a wrong one is then found out, the garbage goes, and
  it asks again. A file over 1 GiB is read to its end only if it is text (whose
  lines are counted), and the quick view reads no file further: there the line
  stays, beside the keys. A file read to its end is remembered for as long as
  its archive stays open; opened again, the file is checked again. On a network
  mount that reads up to 1 GiB over the network for one F3, until the viewer is
  closed. Moving about in the file does not interrupt that, except as below. If
  other work has the memory it takes to unpack the file, the line says so and
  the file is not checked before the next F3. With a very large dictionary
  (7-Zip's highest levels) there is memory for one reader at a time: moving to
  another place in the file interrupts the check, which begins again 2 seconds
  later at the earliest, and a jump in the file takes a second longer
  meanwhile.
- **A jump far into a large packed file takes as long as unpacking it up to
  there.** The viewer says "Going to the end…" meanwhile, and another key takes
  the place of the jump at once; the same jump made again then begins anew.
  Page Down and the arrows do not end one another: a key held down would
  never get anywhere.
- **Damage further on in a file is found only when that part is read.** F3 on a
  text in an archive shows the first page before the rest is read. While its
  lines are counted the whole file is read, and the viewer then says in its
  bottom line that it is damaged or cut short. The quick view counts no lines,
  and of a file that is no text, without a password, only the part shown is
  read: there nothing is said until you get there ("That part can’t be read"; the
  page shown stays), and of a file that is stored
  without compression in a zip not even then, if you jump to its end.
- **Files compressed with Deflate, Deflate64, Brotli or LZ4 do not open.**
  They are listed, and opening one names the method. 7-Zip uses these in a
  7z only when told to (Brotli and LZ4 come from modified versions). The
  list does not show beforehand which files that concerns. A block that
  needs more than 1152 MiB of memory to unpack is refused the same way
  (`-md=1536m`), and so is a zstd one with a window over 128 MiB.
- **Split archives (`.7z.001`) and self-extracting ones (`.exe`) do not
  open.** The first part of a split one says what it is.
- **The first look at a file deep in a large solid block takes a while:**
  everything before it in the block is unpacked first. A file read again,
  or backwards, is kept in the cache folder as it is unpacked (T-6.1.4, up
  to 256 MiB per file). One that a password protects never is, be it by
  itself, by the archive's encrypted names, or as part of an encrypted
  archive further out: reading backwards in that unpacks its block again
  about once per 768 KiB, and jumping back does each time.
- **Reading many files is one pass per block only in the archive's own
  order** (`read_locality`), and nothing asks for that order yet: the copy
  planner takes files by name. 7-Zip sorts large blocks by file type, so
  there the two differ. Measured in name order on one block: 200 files of
  8 types unpack it 4.5 times, 800 files of 20 types 26.7 times. Copying
  out of archives (T-6.1.10, Phase 6 plan B10) has to sort by it.
- **What a hostile archive can still cost** (after the safety audit of
  2026-12-25). Leaving an archive while it opens stops the work within
  64 KiB of unpacked data, except for parsing a table of contents that is
  already unpacked (about a second for a million files). Making a key from
  the password cannot be stopped either: under a second for an ordinary
  password, but the longest one against the highest work factor hashes
  17 GB, some 10 seconds to a minute of one processor core. Nobody waits
  for that: Esc and quitting take effect at once, and the work goes on
  beside them or ends with Duet.
  A file nobody reads any more stops as soon, or after another 1 MiB of the
  archive when nothing comes out of it. A block or table of contents that
  passes through more than 8 methods, needs more than one key made from the
  password, or is compressed twice, is refused; 7-Zip's own archives need 8
  and 1 at most (an encrypted executable), and compress twice only when told
  to by hand (`-m0=lzma2 -m1=bzip2`).
- **All open archives share one memory limit.** Unpacking may take 768 MiB
  for ordinary archives and 1152 MiB for ones that need more than 288 MiB
  each, or a single larger one; lists of files 192 MiB, and 832 MiB for
  lists over 64 MiB each (some 200,000 files). The two kinds do not take
  from each other, so a huge archive in one panel leaves an ordinary one in
  the other readable. A second huge one may have to wait up to 10 s for the
  first to finish, and then says so (a copy waits that long once per file,
  reports the file as not copied and goes on); a list of files that does not
  fit is refused at once, with the advice to close another archive, except
  one of up to 8 MiB (some 30,000 files), which always opens. That can also
  happen with harmless archives of a million files each: the third did not
  open in a test. Lists kept for closed archives (up to 256 MiB) are not
  counted. The limits are the same whatever memory the computer has.
- **An encrypted file without a checksum does not open** unless another file
  in its block has one and is reached within 16 MiB: Duet could not tell
  its contents from the noise a wrong password gives. 7-Zip always writes
  checksums.
- **How soon a wrong password shows.** 7z has no quick check. A new
  password is tried on the file that takes the least unpacking, up to
  16 MiB, before the first file is read. If there is none, the verdict
  comes at the end of the file as "wrong password or damaged file", and the
  password is asked for again. An archive whose files have different
  passwords takes one at a time; where a large block and a small one
  differ, the large one's password can be refused because it does not open
  the small one.
- **Symbolic links whose target cannot be read cheaply are not shown** and
  count as hidden: encrypted ones, those in a block Duet cannot unpack, and
  those behind more than 256 MiB of other data (or of decoder memory, all
  in all).
- **A name that is not valid UTF-16 refuses the whole archive.** Windows
  allows such names; they are very rare.
- **Times are exact, owners are not stored** (a limit of the format).

## T-6.1.5 (read): the sandbox for RAR unpacking programs

**Found during:** T-6.1.5 read part, RAR half (branch
`feature/phase-6-rar-read`, 2026-12-25; safety audit of the same day). RAR
is not registered yet, so none of this reaches a user so far.

- **A program taken over by an archive can still look around.** It reads the
  contents of no file but the archive, itself and the system's libraries, but
  it can tell which paths exist, sizes and times of files and which processes
  run: Landlock does not cover that, and `unrar` and `7z` do not work without
  `stat`. It has no way to send this anywhere except into the file it
  unpacks, which it could also falsify as far as the checksum lets it.
  Looking up a path below a network mount reaches that server.
- **Kernels other than 6.18 are untested.** Landlock is there from 5.13 on.
  Before 6.2 (truncating), 6.7 (TCP) and 6.12 (signals, abstract sockets)
  the list of system calls is the only thing in the way; the tests show that
  it refuses these calls, not how such a kernel behaves.
- **Threads are not available to the programs,** because one could be used to
  outlive Duet. `unrar` has to be told (`-mt1`). Without threads, and in
  96 MiB of address space with dictionaries up to 1 MiB, both programs
  unpack the compressed archives made by RAR that libarchive's tests have
  (`tests/fixtures/rar/`): RAR 5, solid and not, and RAR 2.9 (the layout of
  RAR 3 and 4), not solid. Larger dictionaries have not been tried. A solid
  RAR 3/4 archive that is not encrypted, RAR 7, and RAR 3's text compression
  (PPMd) have not been tried. These have to be tried before RAR is
  registered.
- **Where core dumps are disabled with a hard limit of 0,** the kernel still
  offers a crashed program's dump to a handler such as `systemd-coredump`.
  Duet has the kernel leave all memory out of it; processor registers stay in.
  Elsewhere Duet sets a limit (1) that keeps the kernel from offering a dump.
- **At most four such programs run at once,** for all archives together. A
  file being read that nobody has read from for five seconds gives its
  program up (and starts another when it is read on). A fifth waits while
  the others get on, and fails once nothing has moved for ten seconds;
  trying again helps. The same goes for memory: of files from RAR 4
  archives, two are unpacked at a time.
- **Members whose dictionary is over 1 GiB do not open** (RAR 5 can write up
  to 4 GiB, RAR 7 more).
- **A stored member with neither a CRC-32 nor a BLAKE2 checksum is read
  unchecked:** there is nothing to notice damage by. (RAR 5 allows it.) A
  compressed one without either does not open.
- **What RAR writes as the size and checksum of a hard link is known from
  one archive only.** That archive is a RAR 5 one from libarchive's tests.
  Its link has the size of its file and a CRC-32 of 0, which Duet takes as
  "not given", so the link is listed as a second name of the file. Duet
  leaves a link out whose size or CRC-32 is not that of its file. If other
  versions of RAR write something else there, such links are missing from
  the listing (counted with the hidden members).

## T-6.1.5 (read): what unpacking RAR costs, and what was not tried

**Found during:** T-6.1.5 read part, the driver for RAR's packed members
(branch `feature/phase-6-rar-driver`, 2026-12-25). RAR is not registered
yet, so none of this reaches a user so far.

- **Only a few small archives made by RAR have been unpacked with it.**
  They are ten archives from libarchive's test suite, of 90 to 677 bytes
  (`tests/fixtures/rar/`, BSD-2-Clause). Compressed RAR 5 files unpack
  through `unrar` and 7-Zip, in solid archives too, and so does a
  compressed RAR 2.9 file. So does what is left of an archive cut at a
  file's end, and the archive is still unpacked after a program hung, was
  killed or printed nothing. Damaged compressed data is reported as damage.
  Nothing larger has been tried. Nor have RAR 3/4 solid archives, RAR 7,
  file copies (`rar -oi`), or packed links and older versions of files in a
  solid archive. Encrypted files are listed and do not open. With the right
  password both programs unpack the encrypted solid archives in the sandbox,
  but Duet doesn't pass one yet.
- **Reading from the middle of a compressed file starts at its beginning,**
  in a solid archive at the beginning of the archive. Reading on is free.
  A file read a second time is kept on the disk as it is unpacked (up to
  256 MiB each and 512 MiB an archive); one that a password protects is
  not, and is unpacked again for every step back.
- **Each compressed file of an ordinary archive is copied first,** as the
  programs are given an archive with nothing else in it: up to 16 MiB in
  memory, more in Duet's cache folder, where it needs that much room.
  Inside an encrypted archive nothing goes to the disk, so there a
  compressed file over 16 MiB does not open, nor does a solid archive over
  16 MiB. The message says so.
- **A solid archive that is not an ordinary file** (on a server, in another
  archive) is copied to the cache folder as a whole, once per opening.
- **In a solid archive one file can stand in the way of all others:** if one
  is encrypted, of unknown size or needs more than 1 GiB of memory, none of
  the compressed ones opens. Behind a damaged file none does either. If the
  program breaks off or hangs instead, which can be an accident, that is
  taken for damage too, for a minute; then it is tried again.
- **Copies pile up when many files are read at once:** a compressed file
  over 16 MiB in an ordinary archive is copied to the cache folder before it
  waits for its turn, so there can be as many copies as readers, within the
  room mounts may take there. (Copying to a folder reads four at a time.)
- **`bsdtar` is not used for RAR,** though it reads some: it goes by what
  the whole file looks like most, so a disk image or zip stored inside can
  be read in the archive's place, and that cannot be turned off. Duet asks
  for `unrar` or 7-Zip.
- **7-Zip prints copies of a file (`rar -oi`) once more, `unrar` does not.**
  Where such a copy in a solid archive has no size or checksum, only `unrar`
  is used. Copies that 7-Zip leaves out (it finds no file of that name and
  size) make everything behind them look damaged; with `unrar` it opens.
- **There is no limit to how long a read waits for its turn** while anything
  else gets on: also for a long copy of another archive from a server, or a
  slow program that keeps printing. Cancelling works at any time.
- **Data in memory can be swapped out,** as that of any program: the copy a
  program is given and what it unpacks, also from archives that a password
  protects. Without encrypted swap space it can then be found on the disk.
- **After reading in a solid archive its file is held open for a minute,** so
  another program's unmount of that drive can be refused.

## T-6.1.4: what the tar family does not do yet

**Found during:** T-6.1.4 (branch `feature/phase-6-tar-family`,
2026-12-24, Phase 6 plan B7). Browsable in the panels since B5.

- **Solid streams: what the spill cache covers, and what not.**
  zstd frames, xz blocks and bzip2 streams are the only places those
  decoders can restart, and `tar --zstd`/`zstd -T`, single-threaded `xz`
  and plain `bzip2` write one of each, so such an archive has a single
  checkpoint. Multi-frame zstd (`pzstd`, the seekable format), multi-block
  xz (`xz -T0`, the default since xz 5.6; `pixz`), multi-stream bzip2
  (`pbzip2`) and every gzip (zran-style checkpoints) are random access and
  need no spill. For a solid stream, when the mount table has a spill
  directory: the indexing pass keeps the **last 512 MiB** of the
  decompressed stream (from 16 MiB on) in a private scratch file (the
  tail ring), so members there read with no decompression; and a member
  outside the ring of **1 MiB to 256 MiB** is spilled when it is read
  *again* -- after a backward seek in a stream, or by a second stream --
  as that read decodes it (at most **512 MiB and 128 files per mount**,
  least recently used evicted); later reads and backward seeks in it come
  from the spill. A plain forward read of every member (a copy-out)
  spills nothing, and neither does anything in an archive inside an
  encrypted one. **Still slow:** the first read of a member before the
  ring decompresses from the start of the stream (forward reads reuse the
  decoder, so reading in order stays O(n)), and so does the second (it
  fills the spill); a member under 1 MiB or over 256 MiB outside the ring,
  or one evicted, is decompressed again on each backward jump; with no
  spill directory (`$XDG_CACHE_HOME` and `$HOME` unset) or no budget left,
  nothing is spilled, and a spill whose write fails is dropped (reads go
  on from the decoder). The caps are `TarFormat::spill`, not yet in
  `settings.toml`.
- **Cached tail rings can starve spill copies.** A ring (up to 512 MiB)
  stays in the spill budget as long as its index is in the mount table's
  index cache (8 entries), and the table's "make room" step only deletes
  its own spill copies, not rings: with several large solid archives
  browsed, a remote archive that must be copied locally can fail for want
  of budget. Follow-up: let the index cache drop index-held scratch files
  under a budget shortfall.
- **The archive changing under a live mount.** Every member read checks
  that the container is still the file that was indexed (size, mtime,
  ctime, device, inode) and fails `Retryable` ("the archive changed since it was
  opened") otherwise, for every format. Not detected: a rewrite at the
  same size and inode within one tick of the kernel's coarse timestamp
  clock (a few milliseconds) after the archive was indexed; a rewrite
  while a member stream is already reading; reads served wholly from a
  member spill or the tail ring, which return the indexed (original)
  bytes without opening the container; and a folder above the container, or
  a symlink to it, swapped for another and back around the open (the check is a `stat` by
  path before and after an open by path, which catches the container itself
  being replaced in between; closing the rest needs an `fstat` of the
  opened handle, i.e. a handle-metadata API in `duet-vfs`). For the
  undetected cases compressed
  members are caught only by a codec check the read reaches (a gzip
  member's CRC is checked only when the read decodes the whole member
  from its start, zstd/xz/bzip2 checks at the end of each frame, block or
  bzip2 block; plain tar and stored data have none). The check costs two
  `stat`s per member open (round trips on a remote filesystem, T-7).
- **Decoder memory.** Member reads charge their dictionary (xz, at most
  128 MiB a block) or window (zstd, at most 128 MiB) to a per-mount
  budget of 512 MiB before allocating it; reads beyond it wait (idle
  decoders are evicted first) and fail `Retryable` after 10 s. bzip2 and
  gzip decoders (~4 MiB, ~50 KiB) are not counted. Decoders holding more
  than 64 MiB are not kept idle.
- **The seek index is kept in memory, not on disk.** It is part of the
  archive's index, so the mount table's index cache keeps it across
  teardown (re-entering an archive re-walks nothing), but a restart of
  Duet indexes a compressed tar again.
- **Indexing a compressed tar decompresses all of it once** (a tar has
  no directory; its headers are between the members), on the blocking
  pool, cancellable. A 2 GiB `.tar.zst` takes ~1.9 s, a 100k-member
  100 MB `.tar.xz` ~0.7 s (release); the footer shows the progress, and
  Esc cancels.
- **Checkpoint memory.** gzip checkpoints keep a 32 KiB window each,
  at most 16 MiB of windows per archive (about 512; a 2 GiB `.tar.gz` has
  one every ~4 MiB). Each archive keeps at most 8192 checkpoints.
- **Absolute member names are refused, not stripped.** `tar -P`
  archives (`/etc/passwd`) list without those members (GNU tar strips the
  leading `/` on extraction instead). They are recorded as rejected.
- **Hard links** become second names for the earlier file member (same
  bytes). A hard link to a later member, to a directory or link, or to a
  name that was rejected is left out (`BadLinkTarget`). A hard link to
  `a` after `a` was replaced by a symlink or a directory still reads the
  earlier *file*'s bytes (`tar x` would link the replacement). Hard-link
  targets with a leading `/` are refused (GNU tar strips the `/`).
- **Not supported:** multi-volume archives (`M` members are refused),
  `.tar.Z` (LZW `compress`) and `.tar.lz`/`.tar.lzma`, xz blocks with more
  than one pre-filter, zstd frames with windows over 128 MiB
  (`zstd --long=31`), xz dictionaries over 128 MiB, legacy (pre-v0.8)
  zstd frames.
- **Global PAX headers** apply their times and ids only; a global
  `path`, `linkpath` or `size` is ignored (it would rename or resize every
  member).
- **Probing:** a `.tar.bz2` is recognised by its extension only (a bzip2
  block must be complete before anything decompresses), and a zstd file
  whose window is over 8 MiB is recognised by its extension only (the
  probe does not allocate more than that).
- **Sparse members** (old GNU `S`, PAX 0.0/0.1/1.0) list with their real
  size and read with zeros in the holes; a sparse file of more than 1000:1
  holes to data past 64 MiB is refused as a decompression bomb, like any
  other member (copying it out would write that many zeros). An archive
  may hold at most 1 000 000 sparse-map entries in all.

## Images in the viewer: size limits (fix/viewer-image-limits)

- Images over 134 megapixels, or over 512 MiB decoded (for example 16-bit RGB
  above about 89 megapixels), are not shown. Some large TIFFs stored as a
  single strip are refused below that. A 134-megapixel progressive JPEG can
  take about 1.1 GB while it opens.
- Pictures an SVG links to as separate files are not shown.
- SVGs are drawn by a second Duet process (`duet-svg-helper` in a process
  list) that ends with the drawing. A drawing that needs more than 1 GiB of
  address space (about 300 of which the process itself takes) or 10 seconds,
  or has more than 64 MiB of text unpacked, is not shown; the message says
  so. A very large SVG with several filters or many transparent groups inside
  each other can be refused although it is
  harmless. F3 and quick view still show an SVG as text; Image mode (Ctrl+4)
  draws it.
- SVG icons of the icon theme are drawn the same way, all by one process, one
  after the other. An icon that fails or takes longer than 2 seconds is left
  blank. If the process had drawn other icons before, the icon is tried again
  in a new one. The icons behind it wait: about 4 seconds for the first
  hostile icon and 2 for each one directly after it. An icon that took too
  long, or whose process did not start, is tried once more 10 seconds later,
  with the same wait.
- Up to three such processes run at once (F3, quick view and the icons). If
  the system runs out of memory and the kernel ends one of them, Duet can be
  stopped too: systemd by default stops everything that runs in the same
  scope or service when one process of it is ended for lack of memory
  (`OOMPolicy=stop`), and Duet is in the same one.
- The limits are against drawings that crash, hang or fill the memory. The
  process cannot open files or connections or start others (the last does not
  hold if Duet runs as root). It is no full sandbox: a drawing that took
  control of the process through a bug could still send signals to Duet and
  the user's other programs, and read or change Duet's memory where the
  kernel allows that (Yama's `ptrace_scope` set to 0). seccomp or Landlock
  would prevent it and is not done yet.
- The process starts from `/proc/self/exe`. Without `/proc`, or if Duet is
  started through the dynamic loader (`ld-linux-x86-64.so.2 duet`), no SVG is
  drawn.
- Bitmaps (PNG, JPEG and others) are still decoded in Duet itself, and
  opening one cannot be broken off.
- Opening a FIFO itself with F3 blocks the viewer thread.

## Panel that moves up by itself (fix/stale-rows-after-navigation)

When the shown folder is deleted, the panel moves to the nearest folder that
exists, with the cursor on `..`. If that folder has an entry with the deleted
folder's name (for example a file replaced it), the cursor goes onto that
entry, so a file key pressed at that moment acts on it.

## A `.trashinfo` without a file after a crash and a mounted drive

Duet was killed between writing the `.trashinfo` of a folder and moving that folder to the
trash, and a drive was mounted in the folder before the job is gone on with: the folder stays,
with an error that says so, and its `.trashinfo` stays in `Trash/info`. No file is lost; other
trash programs can clear it away, and a later delete of the folder takes another
name. (Without the crash the `.trashinfo` is removed again.) The resumed job
doesn't know that it was the first one's own, and one it can't vouch for is kept, since
another job could rely on it. To fix it, `prepare_resume` would have to hand over
which ones the first job wrote.

## Going on with a job that a mistake in Duet stopped leaves changed files alone

If the code of a step panics, the job ends with an error that names the file.
"Re-run failed" goes on with it, and so does the next start, if it wasn't run again
(`docs/crash-safety.md`, "A step that panics"). As after a crash, a file that the job
had begun with and that is there now is left alone, also if the job was to overwrite:
it can't be told whether it is still the old one. It had begun with all that were
being copied and with those that waited for the drive, so it can be many, in a small
job all of them. The new job's report names each of
them; copy or move those again.

If you had also cancelled the job, "Re-run failed" does only what its report names.
But where the cancel itself couldn't be put on record (the drive with Duet's own
files was full, say), the next start doesn't know of it and offers all that was left.

## Names with a line break in them

In a field for a name or a path (F5, F6, Shift+F6, F7, the link, search and
conflict dialogs, the path bar) the sign `↵` stands for a line break. A name
that has this character itself looks the same there; what is typed is that
character, though, and no line break.
The name is used with its line break, and a
text copied from the field has it too. Of a pasted text the line breaks
around it are dropped and the others kept, with a sign; before, `a`, line
break, `b` became `ab`.

A field doesn't take a text (pasted, or completed with Tab) with a noncharacter
(U+FDD0 to U+FDEF) that it uses for line breaks itself, and says so under it; a
name with such characters can be edited. In the panels, the path
above them, lists and questions both are written out, as `[U+000A]` and
`[U+FDD0]`.

The search dialog doesn't look for a text over several lines and says so: files
are searched line by line.

The other fields (the mask dialog, the attributes dialog, the viewer's Find
and Go to) drop a pasted `\n`, and show the rarer line breaks as a blank. The
command line refuses several lines.
