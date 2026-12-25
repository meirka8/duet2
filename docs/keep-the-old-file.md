# Keep the old file until the flush has answered

A design. Nothing of it is built yet. It closes the entry "files already replaced
when a drive fails a flush are gone" in `documentation/known_issues.md`
(FR-OPS-07).

Marks: **[tested]** was seen in the virtual machine on 2026-12-26 (see "What the
power-cut test showed"); **[unverified]** was not.

## The problem

On FAT, exFAT, NTFS, FUSE and network drives a name on disk does not prove that
the file is whole. A new copy that cannot be confirmed there is taken away again.
If it replaced an older file, that one is gone. Groups of eight
(`crates/duet-ops/src/groups.rs`) limit the damage, and make replacing slow.

The old file therefore stays under a private name until the new one is confirmed.

## Decisions (2026-12-26)

1. exFAT and NTFS: a short time in which nothing has the real name is accepted.
2. Network and FUSE drives keep groups of eight as they are until measured.
3. FAT32: the gap was accepted at first, the swap was to come later. **The test
   speaks for the swap from the start** (below); to be decided again.

## Where it applies

Where `FileSystem::entry_is_only_a_name` is false, but not on network and FUSE
drives (decision 2). Elsewhere the new file is flushed before its rename and stays
whole. For copies, links and symlinks that replace a file. A `Rename` step is not
flushed at all today and is not part of this.

## The steps of one group

With two renames (exFAT, NTFS):

1. Stage and flush the new copies, as now.
2. Under the entry's turn, rename each old file to its private name, with
   `NO_REPLACE`. Check that it is the file the user agreed to overwrite; if not,
   rename it back and look again.
3. Flush **each file set aside, and then the folder**. The folder alone is not
   enough on FAT: the new entry has size 0 until the file itself is flushed
   **[tested]**.
4. Rename the new copies into place, with `NO_REPLACE`.
5. Flush and confirm, as now.
6. Remove the old files, if size and time are what they were in step 2. Then write
   the `Completion`.
7. Before `JobFinished`, flush each such folder once more.

With the swap (FAT32): instead of 2 to 4, `RENAME_EXCHANGE` of the staged copy and
the old file, with both open. The old file then has the partial name. There is no
gap and no flush in the middle. After the swap flush both files and the folder.

If step 5 fails, the new copy is withdrawn as now, and the old file renamed back
with `NO_REPLACE`. If that fails too, the report names both. After a failure
nothing set aside on that drive is removed.

## The record

An optional field of `Intent`, `kept_name: Option<String>`. The intent is on disk
before the step acts, so it costs no flush. The name does not contain the file's
own (it could get too long), and is **at most 15 characters**: exFAT then rewrites
the entry where it is instead of making a new one, and far fewer cuts lose the
name (table below).

For the swap the field says that what has the partial name can be the old file.

An older Duet ignores the field (its journal types do not reject unknown ones). It
leaves a file set aside where it is and does not mention it. After a swap it
removes the partial, and the old file with it: no worse than today. A new kind of
record would make the whole journal unreadable for it.

## Recovery

**After a power cut or a pulled drive the table below does not hold on FAT and
exFAT**, because removing any file there can destroy another one **[tested]**. So
first:

| The drive | Action, for a resume and for a discard |
|---|---|
| Mounted as when the job ran (Duet was killed) | The table below |
| Mounted again since, or that cannot be told, and it has no certain journal | Remove and rename nothing. Name the files. Ask for a check of the drive first |
| The user says it was checked | The table below |

| File set aside | At the real name | Action |
|---|---|---|
| there | nothing | Put it back (`NO_REPLACE`); a resume then does the step again |
| there | the new copy: same as the source, flushed and confirmed | Remove the old file. Step done |
| there | the new copy, but not the same as the source, or it can't be confirmed | Set it aside under the partial name, put the old file back, do the step again |
| there | the same content as the file set aside, not the source's | Touch neither, name both |
| there | something else | Touch neither, name both |
| there | can't be compared (source away or gone, read error) | Touch neither, name both. If the step has a `Completion`: remove the old file |
| gone | the new copy, confirmed | Done |
| gone | nothing, or not the new copy | Today's rules; say that the old file wasn't found |

The names of finished steps are looked for too: a removal may not have reached the
disk. A discard never gets stuck on any row.

**Recognising the old file** needs no record of its own. Whatever has the private
name was at the real one, so putting it back is right. The new copy gets its name
only after the check in step 2, so a confirmed one shows that the check passed.
Not covered: a program that had the old file open and wrote to it after Duet was
killed.

## Room

The peak for one file is today's: the old file is there while the new one is
staged. Its room comes back after the flush and not at the rename. So the 64 MiB of
a group count old and new content; and a full drive gets its open group flushed and
its old files removed before the job pauses.

## Speed

One more rename and one removal for each file, and for each group one more flush
(not with the swap) plus that of each file set aside. Not measured. Groups can grow
again, because a failed flush costs no old file any more: measure 32, then up to
256. The limits are the number of files in the gap, the room, and how many files a
report may have to name.

## A folder in the place of a file

The same field and first steps, but the old file stays for good and the report
names it (the owner's decision). The step needs a mark so that recovery does not
remove it.

## What the power-cut test showed

Kernel 6.18, `dm-log-writes`: every write of a job is recorded, and the drive is
put together again as a cut could have left it: the writes up to any point, and for
the last ones before a flush any selection of them, since a drive may write those
in any order. "In order" below counts only cuts of a drive that never reorders.
The job is the real engine; the drive, the source and the journal are cut at the
same moment. 48 MB drives, files of 3 and 10 kB.

**Two names on the same data, with today's engine:**

| Job | States | Partial and final name share clusters | Of the states in order |
|---|---|---|---|
| FAT32, copy, 12 files | 195 | 28 | 4 of 30 |
| FAT32, move, 12 files | 257 | 20 | 16 of 157 |
| FAT32, move that replaces, 12 files | 396 | 86 (and 42 with a damaged file at the final name) | 46 of 175 (and 2) |
| exFAT, move, 12 files | 144 | 0 | 0 of 119 |
| exFAT, move that replaces, 12 files | 216 | 0 (22 with nothing at the final name) | 0 of 146 (and 3) |

**Removing one damages the other** (FAT32): after a copy of 20 files was cut, the
leftovers were deleted and the drive filled up; in 8 of 8 states with shared
clusters a finished copy then held other content. In all states tried its source
was still there. But with a second move after the cut it is not:

1. The drive is cut during a move. Duet refuses to resume (the drive was mounted
   again), and the user discards the job.
2. The user starts the move again. It succeeds and removes its sources. Some new
   files are on clusters that a leftover partial still claims, or that the drive's
   damaged list called free.
3. The user deletes the leftovers. Duet's own notice says "you can delete them".
4. New files are written over the finished ones. Those are nowhere else any more.

Runs in which a file was lost that way. States with visible damage are
over-represented, so these are not probabilities:

| 40 files, 4 at once, move that replaces half | Steps 1 to 4 | Without step 3 | Drive checked before step 2 |
|---|---|---|---|
| FAT32, nearly full | 17 of 72 | 5 of 72 | 0 of 129 (another round) |
| FAT32, plenty of room | 0 of 107 | - | 0 of 107 |
| exFAT, nearly full | 11 of 60 | 3 of 60 | 0 of 48 (another round) |
| exFAT, plenty of room | 6 of 48 | 3 of 48 | 0 of 48 |

- The check was `fsck.vfat -a -w` or `fsck.exfat -y`, before the drive was mounted.
- Removing the leftovers and every unconfirmed copy *before* writing anything is
  no way out on FAT32: the kernel finds clusters freed twice and makes the drive
  read-only, with damaged files on it.
- `ntfs3`: Duet does resume there, and keeps every source, as it says. It lost no
  file in 60 runs. In 7 the folder itself could not be read. The kernel mounts such
  a drive only with `force`, so a desktop asks for a check by itself.

**For this design**, by system calls, 8 files (states in which the old file has no
name any more, the new one being whole under its partial name):

| | States | While setting aside | While putting in place |
|---|---|---|---|
| FAT32, two renames, files and folder flushed | 177 | 6 | 0 |
| FAT32, two renames, only the folder flushed | 176 | 12 | 15 |
| FAT32, two renames, no flush in the middle | 66 | - | 7 |
| **FAT32, swap** | 173 | **0** (never without a file at the name) | - |
| exFAT, two renames, files and folder flushed | 244 | 24 | 0 |
| exFAT, the same with a private name of 15 characters | 124 | 6 | 0 |
| exFAT, two renames, no flush in the middle | 315 | - | 72 (in 20 the new one has no name either) |

So two renames protect against a failed flush, but a power cut while files are set
aside can still cost an old file its name. The swap does not have that.

**The swap:** works on vfat with Linux 6.6, 6.12 and 6.18, and inode numbers stay
right while both files are open, also when the caches are dropped **[tested]**.
Older kernels **[unverified]**: there it must fall back to two renames. exFAT and
ntfs3 refuse it (`EINVAL`) **[tested]**. `NO_REPLACE` works on all three
**[tested]**.

**Not tested:** real sticks; FAT16; network and FUSE drives (whether some do a
rename as a full copy is **[unverified]**); ntfs-3g; a tear inside one sector.

## Order of the work

1. What Duet says and does after a cut on a drive without a journal (above): it
   loses files today, so it comes first.
2. The field, the recovery tables and the discard, with journals made by hand.
3. The executor with groups of eight.
4. A folder in the place of a file.
5. Larger groups, measured.

A later change that recognises a FAT or exFAT drive after it was mounted again must
not start removing partials there by itself: today only the refusal prevents that.
