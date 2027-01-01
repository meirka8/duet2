# Crash-safety proof sketch (T-2.3.2) and its verification (T-10.2.1)

**Traces:** FR-OPS-07, NFR-08.
**Verified by:** `crates/duet-ops/tests/data_safety/` -- see "How the suite verifies this table" at the end.
**Types referenced:** `crates/duet-ops/src/step.rs` (`Step`, `StepKind`), `crates/duet-ops/src/journal.rs` (`JournalRecord`, `StepOutcome`).

## Scope and method

FR-OPS-07 states the guarantee this document exists to justify:

> An interrupted operation leaves either the old file intact or a clearly-marked partial file, never a silently truncated destination. Journal permits resume.

For every [`Step`](../crates/duet-ops/src/step.rs) kind defined in T-2.3.1, this document enumerates every point in that step's execution where a `SIGKILL` (or an equivalent hard interruption — power loss, `OOM-killer`, `kill -9`) can land, and states the on-disk invariant that must hold immediately afterward. Each row names the test in the data-safety suite (**T-10.2.1**, task.md: "SIGKILL injection at every step boundary... Every injection point satisfies the §9.3 invariant. Release gate: 100%, no exceptions, no 'flaky' annotations") that proves that invariant by actually injecting a `SIGKILL` at that point and inspecting the result. The names were fixed when this table was written (T-2.3.2), before the suite existed, so that there would be no ambiguity later about what "every step × every interruption point" means; `tests/data_safety/sigkill_matrix.rs` now implements each one under exactly that name, and `tests/data_safety/checklist.rs` fails if the table and the tests ever disagree.

**Mechanism common to every step**, referenced by every invariant below rather than repeated in each row:

1. Before a step has *any* observable side effect, the executor appends a [`JournalRecord::Intent`] for it and the journal's `append()` call does not return until that record is `fsync`'d (design.md §9.3; `Journal::append`'s doc comment in `journal.rs`). A crash before this fsync completes is indistinguishable, on restart, from the step never having been selected for execution at all — there is nothing to recover because nothing durable was promised.
2. Any step whose action produces or replaces a destination *file* (`CopyFile`, `Reflink`) never writes to the final destination path directly. It writes to a sibling `.duet-partial-<rand>` path and only `rename(2)`s that sibling onto the final destination once the write is complete (and, if `PlanOptions::verify` is set, verified) -- or, overwriting on a filesystem that swaps entries, exchanges it with what is there and then removes what came out under the sibling's name (`CopyFile` rows 5b-5d). This is what makes "clearly-marked partial file" a literal filename convention rather than a vague promise.
3. After a step's action completes, the executor appends a [`JournalRecord::Completion`] for it, again fsync'd before returning.
4. Linux VFS-level operations this document treats as atomic — `rename(2)`/`renameat2(2)`, `mkdir(2)`/`mkdirat(2)`, `link(2)`/`linkat(2)`, `unlink(2)`/`rmdir(2)` on a single non-directory-tree target — genuinely are: the kernel never exposes a half-applied state of *that single syscall* to any observer, including one that crashes and remounts immediately after. A row labelled "mid-`<syscall>`" therefore does not describe a real third state; it exists in the table to make that non-existence an explicit, tested claim rather than an unstated assumption. (Directory-entry *durability*, as opposed to atomicity, is what `fsync` on the containing directory buys, and is covered separately where it matters — see `CreateDir` and `Rename`.)
5. `Step::Remove { mode: RemoveMode::Recursive, .. }` is the sole exception to point 4: a recursive delete is a sequence of many individual atomic removals, not one atomic operation, so a genuinely partial state (some descendants gone, others not) is possible and expected — see its own section.

Every table row below cites the specific [`JournalRecord`]/[`StepOutcome`] variant a recovery reader (`JournalReader::scan`, T-5.1.2) observes at that point, since that is what the recovery reader actually has to work with — not the on-disk file state directly, which it cannot always distinguish without the journal's help (a `.duet-partial-*` file could be genuinely mid-write or could be a fully-written partial waiting on a verify step; the journal, not a `stat()`, is what tells them apart).

---

## `CopyFile`

Buffered/`copy_file_range` copy from `source` to `dest`, staged through `.duet-partial-<rand>`.

Between the write and the `Completion` sits the step's durability (FR-OPS-07 under power loss; `PlanOptions::durability`, see "Power loss" below). Under the default, `Batched`, the staged file is parked in the job's sync window and made durable by the window's flush (`syncfs`) *before* the rename (rows 4a, 4b), and the renamed entry is made durable by a later flush before the step reports success (row 6a); `PerFile` does the same with an `fsync` of the file and of its directory, inline; `None` does neither. Rows 4a, 4b and 6a are the states the batched sequence adds. Under `SIGKILL` each is on disk exactly what the row next to it is -- the page cache survives a killed process -- and the rows exist so that every state the sequence can be killed in is reached and checked; what a power cut leaves in them is the subject of `privileged::dm_flakey_power_loss_mid_plain_copy_never_leaves_a_short_file_under_its_final_name`.

| # | Interruption point | Journal state observed on recovery | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before the `Intent` record is fsync'd | No record for this step at all | `dest` does not exist (or, if it existed before this job, is unchanged); no `.duet-partial-*` file exists for this step. Resuming simply re-plans this step from scratch. | `copyfile_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before the partial file is created | `Intent` present, no `Completion` | `dest` unchanged from before the job; no partial file yet. Recovery re-attempts the step from position zero. | `copyfile_sigkill_after_intent_before_partial_created_dest_untouched` |
| 3 | Mid-write (partial file created, partially written) | `Intent` present (with `partial_name`), no `Completion` | The pre-existing `dest` (if any) is byte-for-byte identical to before the job — it was never touched. `.duet-partial-<rand>` exists, is non-empty, and is shorter than or equal to the planned size; it is never mistaken for a valid destination (wrong name, and `Intent.partial_name` confirms it's this step's orphan). | `copyfile_sigkill_mid_write_leaves_source_intact_and_partial_marked` |
| 4 | After the write completes, before it is handed to the sync window or `rename(2)` is issued | `Intent` present, no `Completion` | Same as #3: `dest` untouched, `.duet-partial-<rand>` now holds the *complete* copied content (this is the one state where the partial file is actually valid data, just not yet named correctly). Recovery can offer "resume" as a rename-only step, not a re-copy. | `copyfile_sigkill_after_write_before_rename_partial_is_complete_and_resumable` |
| 4a | Staged and waiting in the sync window, the window's flush not yet returned (`Batched`; the buffered path too, which copies out of archives and between mounts and leaves its flush to the window: `WriteOpts::flushed_later`) | `Intent` present, no `Completion` | Same as #4. Nothing under `dest`'s name depends on the flush: the rename is not issued until it returns. After a power cut here the partial may be short or absent, which is harmless for the same reason -- it carries the marked name and recovery removes it. | `copyfile_sigkill_staged_waiting_in_the_sync_window_partial_is_complete_dest_untouched` |
| 4b | The window has made the staged content durable, before `rename(2)` is issued | `Intent` present, no `Completion` | Same as #4, and the partial's content is now on stable storage: a power cut here leaves it complete. | `copyfile_sigkill_after_data_sync_before_rename_partial_is_durable_and_resumable` |
| 5 | Mid-`rename(2)` (kernel-atomic; see method point 4) | `Intent` present, no `Completion` (recovery cannot yet tell, from the journal alone, which side of the rename it landed on) | `dest` is in **exactly one** of two states: the pre-job file (rename didn't happen) or the fully-copied content under the final name (rename happened) — never a truncated or mixed-content file, and never both a `.duet-partial-*` orphan *and* a renamed `dest` simultaneously. Recovery's job here is to `stat()` both paths and infer which; the *filesystem's* job (already discharged by atomicity) is to guarantee there is a clean answer to find. | `copyfile_sigkill_mid_rename_dest_is_old_or_new_never_mixed` |
| 5a | On a filesystem that refuses `renameat2`'s flags, where a copy is published by `linkat` and `unlinkat`: between the two | `Intent` present, no `Completion` | `dest` holds the complete copy; its partial name is a second link to it. Recovery removes the partial name, as any orphaned partial, and finds the copy done by its content. | `copyfile_sigkill_between_link_and_unlink_dest_is_whole_and_partial_is_cleaned_up` |
| 5b | Overwrite on a filesystem that swaps entries (`FileSystem::exchange_replace_supported`: ext4, btrfs, xfs, f2fs, tmpfs): `renameat2(RENAME_EXCHANGE)` has swapped the copy into `dest`, and what it replaced -- now under the partial's name -- has not been looked at, removed or swapped back yet | `Intent` present (with `partial_name`), no `Completion` | `dest` holds the complete copy, and the journal-named `.duet-partial-<rand>` holds whatever was at `dest` at the moment of the swap -- in the test, byte for byte, the file that was there before the job -- the one file of the job's that holds neither a prefix of its source nor nothing; the exception to #5's "never both a partial and a renamed `dest`". Nothing of the job's own can be there: the exchange runs under the turn of the entry it replaces, after checking that entry is not the job's (`executor::replace_turn`). After the swap, what came out is removed only if it is exactly that entry and still a file; anything else is swapped back and the replace starts again. Recovery removes the partial, as for every orphan (the user asked for that file to be overwritten), and infers the step done from `dest`'s content, as in #6. Under power loss the swap is one metadata operation, committed whole or not at all. | `copyfile_sigkill_after_exchange_before_removal_dest_is_new_partial_holds_the_replaced_file` |
| 5c | The same, where what came out is the job's own entry, killed before it is swapped back. The job cannot get here by itself: its replaces of one entry wait for each other, and the check runs under that wait. Only another program moving a file the job wrote onto `dest` in the instant before the swap can; the SIGKILL test has one link the copy itself there (a different output really swapped out and back, without a kill: `same_name::a_job_output_swapped_out_is_swapped_back_and_the_step_refused`) | `Intent` present, no `Completion` | Each of the two names holds one of the two entries. In the test both are the copy, and recovery removes the partial name and infers the step done from `dest`'s content. Had the outside program moved a *different* file of the job's there, recovery's removal of the partial would remove that file (`known_issues.md`, "Overwrite by exchange"). | `copyfile_sigkill_after_exchange_of_the_jobs_own_entry_before_swap_back_nothing_is_lost` |
| 5d | The same, once the job's entry has been swapped back into `dest`, before the step's refusal is journaled | `Intent` present, no `Completion` | `dest` holds the job's entry again, the partial the copy, which recovery removes. A resume judges the step by `dest`'s content (#6): the source's, it is done; anything else, the step runs again and meets the job's entry, which it refuses as the run did. | `copyfile_sigkill_after_swap_back_before_completion_record_nothing_is_lost` |
| 6a | After `rename(2)` returns, waiting for the window to make the directory entry durable (`Batched`) | `Intent` present, no `Completion` | `dest` holds the complete, correctly-named copy, as in #6. Under power loss the content is durable (#4b) and the name may still be the partial's, never a short file under `dest`'s: a rename is a metadata operation that a journalling filesystem commits whole. No `Completion` can exist yet, so recovery never trusts a name the flush has not confirmed. | `copyfile_sigkill_after_rename_before_entry_sync_dest_correct_recovery_treats_as_done` |
| 6b | FAT, exFAT, and any filesystem not known to keep only a name in a directory entry (NTFS, FUSE, the network ones: `FileSystem::entry_is_only_a_name`): the renamed copy could not be confirmed on the drive, and the step is taking it away again -- it has its partial name back and is not removed yet | `Intent` present (with `partial_name`), no `Completion` | `dest` is absent (what an overwrite replaced went with the rename, as in #6), and the journal-named `.duet-partial-<rand>` holds the copy, which on the drive may be damaged. The source is untouched: its removal waits for this step. Recovery removes the partial and copies again. | `copyfile_sigkill_while_withdrawing_a_copy_leaves_a_marked_partial` |
| 6c | The same on a filesystem that takes no rename flags | As 6b | As 6b, and no other name: the copy gets its partial name back by one plain rename, because a private name on the way (`Rename` 3b) would be in no journal record and keep a whole copy after a crash. | `copyfile_sigkill_while_withdrawing_without_rename_flags_takes_no_private_name` |
| 6d | The withdrawal of 6b has been journaled (`JournalRecord::Withdrawing`), the rename back has not been made | `Intent` and `Withdrawing`, no `Completion` | `dest` holds the copy, whole or, on the drive, perhaps damaged: a resume compares it with the source as in #6. | `copyfile_sigkill_before_a_withdrawal_leaves_the_copy_under_its_name` |
| 6e | As 6b, and another program had put its own file at `dest` in the moment between the last look and the rename: the partial name holds that file | As 6d | After a `Withdrawing` record resume and discard remove what has the partial name only if it has the source's content. Anything else, a damaged copy too, is left and reported by name. | `copyfile_sigkill_after_withdrawing_another_programs_file_it_is_left_and_reported` |
| 6 | After `rename(2)` returns (and, under `Batched`/`PerFile`, after its directory entry is durable), before `Completion` is fsync'd | `Intent` present, no `Completion`, but `dest` already has the final content on disk | `dest` holds the complete, correctly-named copy. The *journal* is stale (doesn't yet know the step succeeded), but the *data* is safe — recovery re-derives success by noticing `dest` exists with the planned size/hash and treats the step as already done rather than re-copying. | `copyfile_sigkill_after_rename_before_completion_record_dest_correct_journal_catches_up` |
| 7 | After `Completion` is fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable terminal state; recovery has nothing to do for this step. | `copyfile_sigkill_after_completion_record_step_is_stable` |

## `Reflink`

`ioctl(FICLONE)` copy-on-write clone from `source` to `dest`, same staging convention as `CopyFile` (method point 2 applies uniformly). A `Reflink` step runs through the same code as `CopyFile`, durability included; `CopyFile`'s rows 4a, 4b and 6a are not repeated here.

| # | Interruption point | Journal state observed on recovery | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | Identical to `CopyFile` #1. | `reflink_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before the partial file is created | `Intent`, no `Completion` | Identical to `CopyFile` #2. | `reflink_sigkill_after_intent_before_partial_created_dest_untouched` |
| 3 | Mid-`ioctl(FICLONE)` (kernel-atomic: a reflink either clones the whole extent map or not at all — there is no partial-clone state, unlike a buffered write) | `Intent`, no `Completion` | The partial-named file is either absent/zero-length (clone not yet applied) or a complete, correct clone (clone applied) — there is no analogue of `CopyFile`'s "mid-write, partially written" row, because `FICLONE` has no streaming phase. `dest` (pre-job) untouched either way. | `reflink_sigkill_mid_ficlone_partial_is_absent_or_complete_never_truncated` |
| 4 | After `FICLONE` returns, before `rename(2)` | `Intent`, no `Completion` | `.duet-partial-<rand>` holds the complete reflinked content; resumable as rename-only, same as `CopyFile` #4. | `reflink_sigkill_after_ficlone_before_rename_partial_is_complete_and_resumable` |
| 5 | Mid-`rename(2)` | `Intent`, no `Completion` | Identical reasoning to `CopyFile` #5. | `reflink_sigkill_mid_rename_dest_is_old_or_new_never_mixed` |
| 6 | After `rename(2)`, before `Completion` fsync'd | `Intent`, no `Completion`, `dest` already correct | Identical reasoning to `CopyFile` #6. | `reflink_sigkill_after_rename_before_completion_record_dest_correct_journal_catches_up` |
| 7 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable. Additionally: `dest`'s extents are shared with `source`'s (verified via `filefrag`/`FIEMAP`, not just content equality), since a reflink that silently degraded to a full copy without updating `CopyOutcome.reflinked` would be a correctness bug the crash-safety suite should also catch. | `reflink_sigkill_after_completion_record_step_is_stable_and_still_reflinked` |

## `CreateDir`

`mkdirat` at `dest`, non-recursive.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `dest` does not exist. | `createdir_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before `mkdirat` is issued | `Intent`, no `Completion` | `dest` does not exist yet; recovery re-attempts the same `mkdirat`. | `createdir_sigkill_after_intent_before_mkdir_dest_absent` |
| 3 | Mid-`mkdirat` (kernel-atomic) | `Intent`, no `Completion` | `dest` is either fully absent or fully present as an empty directory with the planned mode bits — never a directory entry pointing at an inconsistent inode. | `createdir_sigkill_mid_mkdir_dest_absent_or_fully_present` |
| 4 | After `mkdirat` returns, before `Completion` fsync'd | `Intent`, no `Completion`, but `dest` exists on disk | `dest` exists as a valid, empty directory; recovery notices it already exists and treats the step as done rather than erroring on `EEXIST` or, worse, retrying destructively. | `createdir_sigkill_after_mkdir_before_completion_record_recovery_treats_as_done` |
| 4a | After `mkdirat` and its own early `Completion { Succeeded, made }` fsync'd, before the step ends | `Intent` + `Completion { Succeeded, made }` | `dest` exists and is recorded as the job's own by its identity; recovery treats the step as done, and a folder it did not make (another identity) is left alone and named. | `createdir_sigkill_after_mkdir_and_its_record_step_is_done` |
| 5 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable; steps that write *inside* `dest` (which the planner ordered after this one) are safe to (re-)run. | `createdir_sigkill_after_completion_record_step_is_stable` |

## `Rename`

Same-filesystem move via `renameat2(RENAME_NOREPLACE)`; where the filesystem refuses the flag, via a second link, the old name set aside and removed, or a check and a plain rename (`duet_vfs`' `local::norepl`).

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `source` still exists at its original path; `dest` unaffected. | `rename_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before `renameat2` is issued | `Intent`, no `Completion` | `source` still present at the original path. | `rename_sigkill_after_intent_before_renameat2_source_untouched` |
| 3 | Mid-`renameat2` (kernel-atomic) | `Intent`, no `Completion` | The entry exists at **exactly one** of `source` or `dest` — never both, never neither, never a partially-visible link at either name. This is the single most safety-critical atomicity claim in the whole engine, since unlike `CopyFile` there is no staged temp file cushioning the transition — `renameat2` *is* the whole operation. | `rename_sigkill_mid_renameat2_entry_at_exactly_one_of_source_or_dest` |
| 3a | On a filesystem that refuses `renameat2`'s flags (ntfs-3g and most FUSE drivers, NFS), where a file is renamed by linking it to the new name, renaming the old one to a private name (`.duet-partial-<rand>-<name>.renamed`) and removing that: after the link | `Intent`, no `Completion` | The one exception to #3: the entry has **both** names, whole under each, one inode. Never neither. A resume and a discard both leave the two names, and the resumed job reports the item as skipped ("something else is there now"): two hard links from before the job look exactly the same, so removing one would be a guess. Folders, and files where there are no hard links, are renamed by one plain `renameat` and are covered by #3. | `rename_sigkill_between_link_and_unlink_entry_is_whole_under_both_names` |
| 3b | The same, after the old name was renamed to the private one | `Intent`, no `Completion` | The entry is at `dest`, and the private name is a second link to it. Resume and discard remove the private name if it is certainly a second name (same device and inode, more than one link, same size and time); a resume then finds the step done, also when a newer file has been saved at the old name since. | `rename_sigkill_with_old_name_set_aside_resume_finds_it_done_and_cleans_up` |
| 3c | The same, where another program had saved over the old name between the link and the renaming | `Intent`, no `Completion` | The private name holds what that program saved. Resume and discard never rename it back nor remove it: its name does not prove that it is Duet's, nor that nobody wants it. It stays where it is and is reported by name, by the resumed job or after the discard, also when the old name is taken again. | `rename_sigkill_with_another_programs_file_set_aside_it_is_left_and_reported` |
| 3d | The same, after that file was given the old name back and before its private name was removed (or a newer file was saved at the old name after 3b) | `Intent`, no `Completion` | `dest` holds the moved entry, `source` the other program's file, and the private name is a second link to one of the two. Resume and discard remove only the private name. If it was a link to `dest`, the resume finds the step done; a link to `source` can have been there before the job, so the step is judged as if it were not there: something else is at `dest`, which is reported and left. | `rename_sigkill_after_the_old_name_was_given_back_only_the_private_name_goes` |
| 3e | While finding out whether an inode number says which file is which there (three empty scratch files, `.duet-partial-<rand>-duet-link-numbers`), once per mount before the first link | `Intent`, no `Completion` | As #2, plus the scratch files, which resume and discard remove. | `rename_sigkill_while_looking_at_inode_numbers_leaves_no_scratch_file` |
| 3f | Any of these, or #2, where the folder of `source` cannot be listed when the job is resumed or discarded | `Intent`, no `Completion` | Nothing can be found out about private files there. That does not stop the resume or the discard; the journal does not come back at every start. | `rename_sigkill_in_a_folder_that_cannot_be_listed_is_settled` |
| 3g | #2, beside a file with a private name that is a hard link to `source` from before the job | `Intent`, no `Completion` | Resume and discard remove that name (`source` is another one of the same file). It does not make the rename done: the resume renames, or reports what is at `dest`. | `rename_sigkill_before_the_rename_beside_a_planted_link_is_not_called_done` |
| 3h | As 3a, on the way to an alternate name (`AutoRename`, `RenameTarget`) | `Intent` and `Landed`, no `Completion` | As 3a: both names. The alternate was free when it was journaled, so what is there now came from the rename. The resume makes no third name; it leaves both and reports the item as skipped: that the two are one file, or, if the old name was saved over since, that something else is there. | `rename_sigkill_between_link_and_unlink_to_an_alternate_name_is_reported` |
| 4 | After `renameat2` returns, before `Completion` fsync'd | `Intent`, no `Completion`, but the entry is already at `dest` | Recovery `stat()`s `source` (absent) and `dest` (present) and infers success rather than re-attempting a rename that would now fail `ENOENT` on `source`. | `rename_sigkill_after_renameat2_before_completion_record_recovery_infers_success` |
| 5 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable. | `rename_sigkill_after_completion_record_step_is_stable` |

## `Link`

Hardlink `dest` to `source` via `linkat`.

In a copy or a move the step also names the entry of the source tree it
stands for (`original`). If that is not the file `source` was copied from,
the step copies it to `dest` like a `CopyFile` step, through the partial its
`Intent` names, and the `CopyFile` rows apply. A crash after the copy has its
name and before its time and mode are set leaves it with those of the moment.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `dest` does not exist; `source`'s link count unchanged. | `link_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before `linkat` is issued | `Intent`, no `Completion` | Same as #1. | `link_sigkill_after_intent_before_linkat_dest_absent` |
| 3 | Mid-`linkat` (kernel-atomic) | `Intent`, no `Completion` | `dest` is either fully absent or fully present pointing at `source`'s inode with an incremented link count — never a dangling or partially-linked entry. | `link_sigkill_mid_linkat_dest_absent_or_fully_linked` |
| 4 | After `linkat` returns, before `Completion` fsync'd | `Intent`, no `Completion`, `dest` already linked | Recovery notices `dest` exists with the same `(dev, ino)` as `source` and treats the step as done, rather than attempting a second `linkat` that would fail `EEXIST` or, worse, double-counting the link in the job's hardlink-graph accounting. | `link_sigkill_after_linkat_before_completion_record_recovery_treats_as_done` |
| 5 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable. | `link_sigkill_after_completion_record_step_is_stable` |

**Overwriting.** `linkat` replaces nothing, so with "overwrite" the link is made
under the partial its `Intent` names and published from there like a copy: by a
swap where the filesystem has one, by a plain rename elsewhere. `dest` is the old
entry or the link at every moment, and stays the old one if a call fails. After
the swap `CopyFile` rows 5b to 5d apply.

| # | Interruption point | Journal state observed | Invariant | Verifying test |
|---|---|---|---|---|
| 6 | The link has its partial name, `dest` is not replaced yet | `Intent` (with `partial_name`), no `Completion` | `dest` is the old entry; the partial is another name of `source`. Recovery removes the partial. A resume makes nothing over what is there, reports the item, and a move keeps its source. | `link_sigkill_staged_over_a_file_leaves_the_file` |
| 7 | Swapped, the old entry not looked at yet | As 6 | `dest` is the link, the partial the old entry. Recovery removes the partial and finds the step done as in #4. | `link_sigkill_after_the_swap_dest_is_the_link_and_the_partial_the_file` |
| 8 | Replaced, by either way, before `Completion` is fsync'd | As 6 | As 4; there is no partial. If `dest` was a name of the same file already, a plain rename does nothing (`rename(2)`), and the partial may still be there: recovery removes it. | `link_sigkill_after_replacing_a_file_is_found_done`, `executor::tests::a_link_over_another_name_of_the_file_leaves_no_scratch_name` |

## `SetMeta`

Applies a `MetaPatch` to `target`. A patch of a mode and times sets them in that order. With an owner, a group or extended attributes in it, `target` is at no moment open to somebody whom the whole patch would not let in: first its mode is closed to what both the group and everybody else will have (nothing with an access list) and its owner can write, which the kernel asks for to set a `user.` attribute; then owner and group (the group alone if the owner is refused); extended attributes, the access list last and shut to all but the owner, as some filesystems (btrfs, f2fs, tmpfs) set the mode that goes with it a moment earlier; the mode as asked, which opens the list too; times. If the group or the access list cannot be kept, the rights that depended on it are given to nobody but the owner and the job's report names the copy, neither as skipped nor as failed (`JobReport::noted`). Refused is whatever the drive says that is no failure of its own (`EPERM`, but `EINVAL` from an NFSv4 server or in a container too), and a yes that changed nothing (`meta::what_a_drive_says_of_the_owner_is_checked`, `private_files::data_safety_a_group_nobody_knows_here_is_refused`, `meta::a_group_that_cannot_be_kept_leaves_its_rights_to_nobody`, `meta::a_list_that_cannot_be_kept_lets_in_nobody_it_kept_out`). Unlike the previous kinds, this step is **not** a single syscall — it is genuinely multi-phase, so "mid-apply" is a real, not merely notional, state.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `target`'s metadata is completely unchanged from before the step. | `setmeta_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before any field is applied | `Intent`, no `Completion` | Same as #1. | `setmeta_sigkill_after_intent_before_any_field_applied_target_untouched` |
| 3 | Mid-apply (e.g. mode already set, xattrs/ACL/timestamps not yet) | `Intent`, no `Completion` | **Content is never touched by `SetMeta`** — a crash here can leave `target`'s metadata in a state that is neither "old" nor "new" (some fields from each), but never touches file data. Each *individual* field-set syscall (`chmod`, `setxattr`, `utimensat`, ...) is itself atomic, so no xattr or timestamp is ever half-written; the mode is the one field that can show a value that is in neither the old state nor the patch: narrower for the group and others, wider for the owner (row 3b). Recovery's job is to re-apply the *whole* patch idempotently — every field in `MetaPatch` is a "set to exactly this value" operation, not a delta, so re-running it from `Intent.step` is always correct regardless of which prefix of fields had already landed. | `setmeta_sigkill_mid_apply_content_untouched_and_reapply_is_idempotent` |
| 3b | Mid-apply of a patch with a read-only mode and a `user.` xattr: closed, xattr not yet | `Intent`, no `Completion` | The file shows the mode it is closed with (`0o444` shows as `0o644`) and no xattr: the owner can write a file the patch makes read-only, until the step is resumed. Content untouched. A resume ends at exactly the patch's mode with the xattr set; a discard leaves the transient mode (metadata is not rolled back, as for any `SetMeta` discard). | `setmeta_sigkill_mid_apply_read_only_with_xattr_owner_write_is_transient` |
| 4 | After every field is applied, before `Completion` fsync'd | `Intent`, no `Completion`, `target`'s metadata already fully matches the patch | Recovery re-applies the patch anyway (idempotent, per #3) rather than needing to detect completion precisely — cheaper to guarantee correctness this way than to diff current-vs-patched state. | `setmeta_sigkill_after_all_fields_applied_before_completion_record_reapply_is_harmless` |
| 5 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable; recovery skips this step entirely. | `setmeta_sigkill_after_completion_record_step_is_stable` |

## `Remove`

Deletes are journaled **before** execution regardless of `RemoveMode` (design.md §9.3: "so the undo stack has something to work from for trash operations") — this is method point 1 applied without exception, which matters more here than for any other step kind because `Remove` is the one kind that destroys data the job did not itself create.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `target` (and, for `Recursive`, its entire subtree) is completely untouched. Since nothing durable was promised, the undo stack has nothing to act on, correctly — the delete hasn't happened. | `remove_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before removal begins | `Intent`, no `Completion` | `target` still fully present. The undo stack *can* already see the `Intent` and knows "a delete of this path was about to happen," which is exactly the FR-OPS-14 guarantee — undo data exists from the moment intent is durable, not from the moment the delete finishes. | `remove_sigkill_after_intent_before_removal_target_untouched_undo_data_present` |
| 3a | Mid-removal, `mode: File` or `EmptyDir` (kernel-atomic `unlinkat`/`rmdir`) | `Intent`, no `Completion` | `target` is either fully present or fully gone — never a dangling directory entry. | `remove_sigkill_mid_removal_file_or_emptydir_target_absent_or_fully_present` |
| 3b | Mid-removal, `mode: Recursive` (genuinely non-atomic: a sequence of individual `unlinkat`/`rmdir` calls walking the subtree) | `Intent`, no `Completion` | Some descendants are gone, others remain — this is the one legitimate "partially applied" state anywhere in this document. The invariant is **not** atomicity (impossible for a multi-entry recursive delete without a whole-subtree transaction the filesystem doesn't offer) but *boundedness and resumability*: every entry that is gone was genuinely supposed to go (no over-deletion outside the intended subtree — see also the symlink-escape test in T-3.1.3/T-5.1.8), and what remains is never silently left behind. In a permanent delete or an emptying of the trash the resumed job removes nothing: it names the folder as perhaps partly deleted, and the user looks and chooses again (below). | `remove_sigkill_mid_recursive_removal_partial_is_bounded_and_resumable_no_escape` |
| 3c | Mid-removal, `mode: Recursive`, and a drive is mounted in what is left before the resume | `Intent`, no `Completion` | Nothing on the drive goes. The resumed job removes nothing (below), and deleting the folder again is refused while the drive is mounted. | `mounted_inside::a_drive_mounted_after_the_plan_was_made_is_not_emptied` |
| 4 | After removal completes, before `Completion` fsync'd | `Intent`, no `Completion`, `target` already fully gone | Recovery `stat()`s `target` (`ENOENT`), infers success, and does not attempt to remove an already-absent path (which would otherwise surface as a spurious error). | `remove_sigkill_after_removal_before_completion_record_recovery_infers_success` |
| 5 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Fully durable. | `remove_sigkill_after_completion_record_step_is_stable` |

**An interrupted permanent delete, or emptying of the trash, deletes nothing more.**
Added 2026-12-26. Its journal has paths, chosen before the interruption. What is
there by then can be new, and nothing on disk says for certain that it isn't: folders
are moved in whole with their old times, snapshots keep numbers and births, clocks
are wrong. So `recovery/deletes.rs` turns each removal that isn't on record as done
into a `Step::Skip` with a reason, and the job that goes on only names them. The same
for journals of an older Duet, for a job that was cancelled as well, and for “Re-run
failed” after a panic. Before that, its folders are looked at as for any other job
(`roots_are_there`): with a drive away, or another one in its place, the resume is
refused and the journal stays, so that nobody loses the list of what is left. A
folder that is missing is either: a desktop removes the one it mounted a stick on, and
the user may have deleted it. So each root records what its mount is mounted at, and
when that folder was made (`RootMount::top`, in `JobStarted`; missing in older
journals, where a folder below `/run/media`, `/media` or `/mnt` stands for it). If
nothing is mounted there now, or another drive, the job waits (`recovery/unplugged.rs`),
also if only one of its folders is on that drive. It can always be discarded.
Equal numbers prove nothing here: the next stick gets the device number of the one
before, and the first folders on any drive have the same inode numbers. So the time of
birth of the drive's top folder is compared also where the guard accepts the folder. If
only one of the two drives keeps such times, they are two. If neither does, a missing
folder is the user's doing only while the recorded mount is still there, and a move to
the trash takes nothing from the drive but then. What is made anew at every start is not waited for, since nobody
can plug it in: what was only in memory (`RootMount::in_memory`: tmpfs, ramfs), and,
outside those three folders (links followed), a filesystem made after the job began and since a restart
(an encrypted or compressed `/tmp`, a live system). There a delete for good names what it
had left, and a move to the trash skips it: what has the names now is something else. The
job that goes on after such a move does not have those folders among its roots. The job
that names has no folders of its own to wait for (`Plan::roots` is empty). A move is not
meant: its sources are compared with their copies.

| What the resume finds | What it does | Verifying test |
|---|---|---|
| The item is not there, and its folder is the recorded one | Counts as done. | `remove_sigkill_after_removal_before_completion_record_recovery_infers_success` |
| Something is there | It stays, whatever it is, and is named. With an `Intent` and no `Completion`, a folder is said to be perhaps partly deleted. | `left_deletes::data_safety_an_interrupted_delete_takes_nothing_new`, `left_deletes::data_safety_a_re_run_of_a_delete_takes_nothing_new_cancelled_or_not` |
| All its folders are other ones by now, or one of the trash or its drive is missing | Refused (`Away`, or `NeverAgain` for FAT and exFAT); the journal stays. | `left_deletes::an_interrupted_delete_waits_for_its_drive`, `drive_trash::restore_and_purge_wait_for_a_drive_that_is_away`, `privileged::fat_a_job_planned_on_one_stick_touches_nothing_on_another` |
| One of its folders is missing, or another one, and the drive that was on is not mounted | Refused (`Away`); the journal stays. The same for a move to the trash. | `left_deletes::an_interrupted_delete_waits_for_a_stick_that_is_unplugged` |
| The drive was in memory, or is formatted at every start | The job goes on without it: named, or skipped as gone. | `left_deletes::an_interrupted_delete_does_not_wait_for_a_drive_made_anew` |
| The folder is missing with its drive there, or one of several is another one, or it can't be looked at | Named: “Duet can't tell whether this is still there”. Never taken for done. | `left_deletes::an_interrupted_delete_says_what_it_cannot_tell` |
| The item is not there, and the job has no number of its folder (a journal from before `Plan::roots`) | Named in the same way: it can be the empty folder a drive that is away was mounted on. | `left_deletes::an_interrupted_delete_says_what_it_cannot_tell` |
| A `.trashinfo` whose content this job removed, and which nobody has touched since it was planned, on a drive that needs no check after a cut (one of the computer's own with a journal, or in memory) and on which the kernel found no errors | Removed, while the resume is prepared; a crash there leaves it to the next one. | `left_deletes::data_safety_an_interrupted_emptying_of_the_trash_takes_nothing_new`, `recovery::deletes::tests::a_note_goes_only_from_a_drive_that_needs_no_check` |
| Any other `.trashinfo` without its content | It stays and is named: a program that moves something into the trash writes this first; on a drive to be checked after a cut (also one reached through a link, or with errors), the check comes first. One whose content stays is not named as well. | `left_deletes::data_safety_an_interrupted_emptying_of_the_trash_takes_nothing_new`, `left_deletes::data_safety_a_note_behind_a_link_stays_and_asks_for_the_check`, `recovery::deletes::tests::a_note_goes_only_from_a_drive_that_needs_no_check` |
| The job that only names is itself interrupted, or run again | Offered again with the same list; “Re-run failed” has nothing to do. | `left_deletes::data_safety_what_an_interrupted_delete_left_is_never_run_again` |

**Another file at the path when the job gets there.** A job can wait in the queue or
for a drive. The plan of a delete (for good, from the trash, or into it), of a restore
from the trash and of a move within one filesystem records how each item looked (`Plan::chosen`, in
`JobStarted` only; missing in older journals, and an older Duet does not read it).
Just before the item goes, the executor compares (`chosen.rs`, `executor/chosen_items.rs`):

| Compared | When |
|---|---|
| Kind and time of birth; the inode number where numbers are kept (ext4, btrfs, XFS, F2FS, tmpfs). The time of birth doesn't count on overlayfs. One that is known on one side only is another item. | Always |
| Of a file: size, time of the last write, and where numbers are kept the change time | In a delete, if more than 10 s lay between the plan and the start of the job (asked again after a pause): a log that grows is to go all the same, also from a job that takes long. In a move or a restore only where numbers aren't kept: elsewhere what was written goes along. |
| Of a file all three of these, and of a folder the time of the last write | Always, where neither side has a time of birth (ext2, `ntfs-3g`, FAT without a clock) and on overlayfs if the times differ; also at once, and in a job that goes on after another. Not the change time on FAT and exFAT, which keep none. |
| Of what is restored also its `.trashinfo`, before the content moves | Always, if it is there. |
| Neither the device's number nor, in a job that goes on after another, where the time of birth is known, anything but the first row | A drive mounted again has another number (`Plan::roots` stands for the drive); a `chmod` that lets the item go is no reason to leave it. |

An item that differs is a `Completion { Skipped }`; “Re-run failed” leaves it out,
since the user has to choose it again. A change time that comes from the job's own
removal of another hard link does not count. Of a folder it took something out of, the
write time after that is what counts from then on, if nobody wrote to it in between.
Whatever is left alone keeps the chosen folders above it as well, each named. So does what
could not be removed, and what is not found by its path although it is still there (a link
on the way has changed; `Plan::inside`: `JobStarted` has the real places of items chosen
through links, since the job may have taken the link away before it was killed); those
folders are run again with it. A folder is removed as a whole, so what is in it, by its
path or really, goes first. The list of the trash can be older than the plan: both
planners read the `.trashinfo` again, and an entry that says another path or time than the one in the
list is a `Step::Skip` (`duet_platform::trash::entry_now`). The `.trashinfo` waits for its
content (`depends_on`), so what stays in the trash can be restored. No crash point
moves: nothing is written between the comparison and the removal. Between the two
there are microseconds in which another program can still replace the item. Of a
folder only itself is compared, not what is in it. Tests: `left_deletes::*`,
`chosen_items::*`.

**The note of another item.** The `.trashinfo` a restore or an emptying of the trash
removes last can be another's by then: once the job has removed it, its name is free,
and a job killed before the `Completion` comes back to it. So before that removal the
executor looks whether the trash has an item of that name again (the job took its own
away in the step before), and whether the note is the one that was there when the job was
planned (`Plan::chosen`, not in older journals). If either says it is another's, it
stays, and the report names it. Test:
`left_deletes::data_safety_a_restore_takes_no_other_items_note`.

## `Verify`

Read-only content/size comparison of `source` against `dest`. Never mutates either path — this is the one step kind whose crash-safety story is "nothing to prove about *this* step's own output," but a table row is still owed for two reasons: (a) T-2.3.2's AC asks for every step kind without exception, and (b) `Verify` gates whether a preceding cross-device move's `Remove` (of `source`) is allowed to run at all, so its own crash behaviour still matters to the larger operation's safety even though it writes nothing itself.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | Neither `source` nor `dest` touched (they were already fully written by the preceding `CopyFile`/`Reflink` step, which has its own `Completion` record). | `verify_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before hashing/comparison begins | `Intent`, no `Completion` | Same as #1; recovery simply re-runs the comparison. | `verify_sigkill_after_intent_before_hash_no_side_effect` |
| 3 | Mid-hash-computation (reading `dest`, computing BLAKE3 or comparing sizes) | `Intent`, no `Completion` | Purely a read; `source`/`dest` unchanged regardless of how far the read got. Recovery re-runs the comparison from scratch — there is no partial-hash state worth resuming, since re-hashing is cheap relative to the copy it's verifying. | `verify_sigkill_mid_hash_computation_no_side_effect_reruns_cleanly` |
| 4 | After the comparison result is known, before `Completion` fsync'd | `Intent`, no `Completion` | The comparison result itself is lost (it was never durable — only the fact that `Intent` exists is), so recovery treats this exactly like #3: re-run the comparison. This is deliberately conservative (a few extra seconds of re-hashing) rather than risk trusting an unwritten in-memory result across a crash. | `verify_sigkill_after_result_computed_before_completion_record_reruns_conservatively` |
| 5 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` (or `Completion { Failed(_) }`, if verification found a mismatch — a real, expected outcome, not a bug) | Fully durable. If the result was `Failed`, the preceding source (for a cross-device move) is **not** unlinked — this is exactly design.md §9.3's "Never unlink before the destination is durable [and verified]" — and the job surfaces the mismatch through `JobEvent::StepFailed`/`JobReport.errors` rather than silently proceeding. | `verify_sigkill_after_completion_record_step_is_stable_and_failed_verify_blocks_source_unlink` |

## `Symlink`

Added after T-2.3.1 (T-5.2.7). `symlinkat` of `link_path` storing `target` verbatim; strict protocol (not redo-safe: a redo of a finished symlink collides with it). Besides the "create symlink" command, it is what a copy or a cross-device move plans for every symlink in its source (FR-OPS-01): the link is recreated with the source link's own text and never followed. In a cross-device move the source link's `Remove` is gated on this step, and the step itself does not report success until the directory the link was created in has been `fsync`ed -- a link is nothing but a directory entry, so that is what "the destination is durable" means for it.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `link_path` does not exist. | `symlink_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before `symlinkat` is issued | `Intent`, no `Completion` | `link_path` does not exist. | `symlink_sigkill_after_intent_before_symlinkat_link_absent` |
| 3 | After `symlinkat` returns, before `Completion` fsync'd | `Intent`, no `Completion`, link already present | Recovery reads the link, finds exactly the planned text, and treats the step as done rather than colliding with its own earlier work. The text is compared as stored (`Metadata::symlink_target` is what `readlink` returns, not a resolved path), so a relative or dangling target is recognised exactly like an absolute one -- which a resumed cross-device move depends on: the source link's gated `Remove` runs only if this step is found done or succeeds again. | `symlink_sigkill_after_symlinkat_before_completion_record_recovery_treats_as_done` |
| 4 | After `Completion` fsync'd | `Intent` + `Completion { Succeeded }` | Nothing to redo after a kill. The link itself is flushed later: before a move removes its source, otherwise at the end of the job; an interrupted job's resume does it ("Power loss"). | `symlink_sigkill_after_completion_record_step_is_stable` |

("Mid-`symlinkat`" is kernel-atomic exactly like `linkat` and has no row of its own; the `Link` table's row 3 exercises the same claim.)

**Overwriting** goes like a hard link's, through the partial that the `Intent`
of a `Symlink` names for this since 2026-12-25 (an older Duet ignores it and leaves
the file):

| # | Interruption point | Journal state observed | Invariant | Verifying test |
|---|---|---|---|---|
| 5 | The symlink has its partial name, `link_path` is not replaced yet | `Intent` (with `partial_name`), no `Completion` | `link_path` is the old entry. Recovery removes the partial; a resume reports the item and replaces nothing. | `symlink_sigkill_staged_over_a_file_leaves_the_file` |
| 6 | Swapped, the old entry not looked at yet | As 5 | `link_path` is the symlink, the partial the old entry. Recovery removes the partial and finds the step done as in #3. | `symlink_sigkill_after_the_swap_dest_is_the_link_and_the_partial_the_file` |
| 7 | Replaced, before `Completion` is fsync'd | As 5 | As 3; there is no partial. | `symlink_sigkill_after_replacing_a_file_is_found_done` |

## `WriteTrashInfo`

Added after T-2.3.1 (T-5.3.1). Writes a freedesktop `.trashinfo` sidecar through `FileSystem::open_write` (staged sibling, fsync, rename-no-replace). Always followed by a `Rename` gated on it -- the content moves into the trash only once its sidecar is durable, because an orphaned sidecar is harmless and an orphaned trashed file with no sidecar cannot be restored. When the move comes to nothing (not allowed, name taken) the executor removes the sidecar if this run created it and no file has got the entry's name in the trash since (another job that trashed the same path in the same second may have used it), before the `Rename`'s `Completion`; redoing such a move therefore redoes the sidecar as well, and writing one that is still there does nothing.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | No sidecar, no staging file; the content is at its original path. | `writetrashinfo_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before anything is written | `Intent`, no `Completion` | Same as #1. | `writetrashinfo_sigkill_after_intent_before_write_sidecar_absent` |
| 3 | Mid-write (staging sibling written, or written and fsync'd, not yet renamed) | `Intent`, no `Completion` | No file named `*.trashinfo` exists; a `.duet-partial-*` staging sibling does, holding a prefix of the planned content. It is the *backend's* staging name, which no journal record carries, so discard/resume find it by listing the directory for that exact shape. The content has not moved. | `writetrashinfo_sigkill_mid_write_sidecar_absent_and_staging_file_marked` |
| 4 | After the sidecar is published, before `Completion` fsync'd | `Intent`, no `Completion`, sidecar complete | Recovery reads the sidecar, finds exactly the planned content, and treats the step as done -- a redo would collide with it (`create_new`) and, being the gate of the content move, strand the file half-trashed. The gated `Rename` then runs. | `writetrashinfo_sigkill_after_write_before_completion_record_recovery_completes_the_trash` |
| 5 | After `Completion` fsync'd, content move not yet started | `Intent` + `Completion { Succeeded }`; nothing for the `Rename` | Sidecar durable, content still at its original path: the safe half of the ordering. The job is unfinished and a resume runs the move. | `writetrashinfo_sigkill_after_completion_record_content_not_yet_moved_is_resumable` |

## `Skip`

Added with FR-OPS-01's fix. The planner's statement that it will not carry `path` over -- a fifo, socket or device node in the source of a copy or cross-device move -- and why. A permanent delete uses it too (T-5.1.8): a write-protected file the user chose to skip has its `Remove` replaced, at the same index, by a `Skip`, so the file is not touched and the report lists it; the rows below cover that case unchanged. It has **no side effect**: running it only produces `Completion { Skipped { reason } }`, which is what lists the entry in the job's report. Nothing is gated on it and no `Remove` is planned for `path`, so in a move the entry stays in the source. Redo-safe (a redo says the same thing again), so its records follow the batched protocol.

| # | Interruption point | Journal state observed | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Before `Intent` fsync'd | No record | `path` is untouched; nothing exists at the destination in its place. A resume runs the step and reports the entry. | `skip_sigkill_before_intent_leaves_no_trace` |
| 2 | After `Intent` fsync'd, before `Completion` is durable | `Intent`, no `Completion` | Same as #1 -- there is no "effect" for the crash to have interrupted. Recovery never infers this step done: it is run again, because running it is the report. | `skip_sigkill_after_intent_before_completion_record_entry_untouched_and_reported_on_resume` |
| 3 | After `Completion` fsync'd, job not finished | `Intent` + `Completion { Skipped }`, no `JobFinished` | `path` untouched. The job was interrupted, so the report that listed the entry died with the process: the resume runs the step again and the resumed job's report lists it. An entry left out is not left out silently by a crash while the job is unfinished; for a job that had finished, see the note below. | `skip_sigkill_after_completion_record_resume_reports_the_entry_again` |

Row 3 is about a job that still has work to do, and its fixture is a `Skip` followed by a `Symlink` for that reason. When the `Skip` is the job's last step its `Completion` is not awaited and `JobFinished` is queued right behind it, so the journal writer may commit both with one `write`+`fsync`; when it does, the crash point "after the `Completion` is fsync'd" is also after `JobFinished` is fsync'd, and a kill there leaves a finished job (`CompletedWithSkips` in the journal, nothing offered for recovery), not an interrupted one; its report is then not shown again (`documentation/known_issues.md`). Which of the two happens depends on when the writer thread wakes. The row originally ran the `Skip` alone and asserted "interrupted", which failed whenever the two records shared a batch: once in CI on 2026-12-17, and about 8% of runs locally under CPU load.


## Device guard (not a step kind)

Added 2026-12-23, after the safety audit of the drive menu (unmount/eject). A job that is paused, waiting at a prompt, or between steps holds no descriptor on its destination, so the destination's drive can be unmounted under it; when the mount point is a directory the user can write to, the rest of the job would land on the parent filesystem and report success, and a cross-device move would unlink the sources of those copies. `plan_copy`/`plan_move` record the device of the destination folder and of the folders the sources are in (`Plan::anchors`, `crates/duet-ops/src/anchor.rs`); the executor probes the relevant anchor (`FileSystem::device_of`: device and mount id) before every step acts, before every copy is published (source and destination folders) and after every conflict prompt; it checks a gated step against the step it is gated on too, and every `Remove` against every destination anchor -- a rebuilt plan's removals carry no `depends_on`, and must still not run while the copies' destination is away (`unmount::a_rerun_of_a_stopped_move_removes_no_source_while_the_drive_is_still_away`, `unmount::a_resume_of_a_stopped_move_removes_no_source_while_the_drive_is_still_away`). On a mismatch the job stops: that step fails, every later step fails as "not attempted" without starting, copies in flight stop at their next chunk, and the job finishes `Failed`. No new step kind and no new journal record: the stopped step and any later step whose `Intent` was already durable (an intent window) get an ordinary `Completion { Failed }`, so a stopped job that reaches `JobFinished` leaves nothing for the startup recovery pass; "re-run failed" (`plan_from_report`) redoes the rest. A rebuilt plan (re-run, resume) records its anchors' devices afresh when it first checks them -- device numbers change across a re-plug or a reboot -- and refuses an anchor that was a mount root and no longer is one. What it does not cover (a 100 ms grace for steps that only stage a small copy, read or set metadata, the instant between a check and its system call, nested mounts, same-filesystem bind mounts without mount ids) is listed in `anchor.rs`'s module documentation and `documentation/known_issues.md`.

The fixture for both rows is a cross-device move of the source tree onto a simulated drive (`unmount::DeviceFs`) that is unmounted right after the second copy is published, run one copy at a time; recovery runs with the drive mounted again under another device number.

| # | Interruption point | Journal state observed on recovery | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | The guard has just stopped the job: a step's check found its folder on another device | `Intent` for the stopping step (and its intent window), no `Completion`, no `JobFinished` | Exactly the two copies published before the unmount exist on the drive; nothing was published after it; every source is where it was. Resume re-records the anchors on the remounted drive and finishes the move; discard leaves a legal state with no scratch file. | `deviceguard_sigkill_when_the_guard_stops_the_job_nothing_after_the_unmount_is_written` |
| 2 | The stopped job has failed its remaining steps, before `JobFinished` is written | `Completion { Failed }` for the stopping step and the intent-window steps after it, as far as the writer got; no `JobFinished` | Same as #1. The job is interrupted, so resume redoes every unsuccessful and unstarted step, and the gated `Remove`s run only once their copies are redone or found done. | `deviceguard_sigkill_after_the_stopped_job_is_reported_before_job_finished_resume_finishes` |

Beyond the rows, `tests/data_safety/unmount.rs` drives the guard in-process (unmount mid-copy, mid-move on either side, between a move's last copy and its first removal, during a pause, during a conflict prompt; re-run while still unmounted and after a remount), and `privileged::bind_mount_unmounted_under_a_paused_copy_or_move_lands_nothing_underneath` takes a real bind mount away from under a paused job.

## One folder seen twice (not a step kind)

Added 2026-12-25. Two mounts of one storage have two device numbers, so a move from a folder to itself through the second mount was planned as one across devices: it replaced each file by its own copy and then removed the "source", which was that copy. Before the first step of every copy, move, re-run and resume, `crates/duet-ops/src/executor/one_folder.rs` makes an empty folder with an empty one in it (the mark) in the destination and looks for it in the source's folder; for a move from a network filesystem or FUSE it makes the outer one there as well, which no remembered listing can hide. Where one side is an rclone mount no mark is made at all; the mount table and the files the job would remove decide (by size and time, and where only the time differs by the first and last 64 KiB), and as only a few of them are compared then, such a job also replaces no file and no link later that can be the source itself (that step fails, and the source stays). If the two are one, the job is stopped through the device guard: every step is reported as "not attempted", nothing else has happened, and "re-run failed" asks again. Resumes and re-runs are why this is not part of the copy: what is left of such a job can be the removal alone. No step kind and no journal record: `JobStarted` is durable before the mark is made, its name contains the job's number, and `recovery::clear_up` removes the marks of a job that was killed before its first step. A job that is cancelled meanwhile removes them itself, and a mark that somebody else removed meanwhile proves nothing: then the files are compared.

The fixture: a move of a folder between two simulated mounts of two storages (`second_mount::TwoMounts`), whose driver remembers its listings. Both rows are recovered once by resume and once by discard.

| # | Interruption point | Journal state observed on recovery | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | The mark is in the destination | `JobStarted` only | Every source is as it was; the destination has the mark and nothing else. Resume and discard remove it; resume finishes the move. | `onefolder_sigkill_while_the_mark_is_in_the_destination_recovery_removes_it` |
| 2 | The mark is in the source's folder too | `JobStarted` only | The same, with an empty folder more in the source's folder; both are removed. | `onefolder_sigkill_while_the_mark_is_in_the_sources_folder_too_recovery_removes_both` |

Beyond the rows, `tests/data_safety/second_mount.rs` moves files and folders onto and into themselves on drivers that ask and that remember, cancels at every stage of the search and pauses in it, rounds times to seconds on either side, gives one of them other times altogether, cancels while files are read, answers conflicts, moves folders without files, and `scripts/data-safety-fuse.sh twice` does it on real mounts (libfuse, rclone, overlayfs). What is left is in `documentation/known_issues.md`.

## Items with the same name (not a step kind)

Added 2026-12-24, after a UX review of the branch view found the data loss it fixes. A flat list -- Find Files results fed to a panel, the branch view -- hands F5/F6 items from many folders, and every one goes into the one destination folder under its own name: `a/mod.rs`, `b/mod.rs` and `c/mod.rs` all wanted `dst/mod.rs`. Under "overwrite all" each replaced the one before, and a move removed each source after its copy: one file survived out of three.

`plan_copy`/`plan_move` now give the second and later items that want a taken name the next free `name (N).ext` (the `AutoRename` numbering; directories are renamed whole, never merged), at plan time: every step of the item -- its copy or rename, `Verify`, `SetMeta`, a directory's subtree, the gated `Remove` -- is built from the renamed destination, and the plan is journaled whole in `JobStarted`, so a resume or a re-run, which only run steps of the plan, cannot choose differently. The plan lists the renames (`Plan::renamed`) and the report the renamed items that arrived (`JobReport::renamed`). A renamed item's copy or rename is pre-resolved `AutoRename`: if something else takes the planner's name before the job gets there, the item moves on rather than replace it. As a backstop the executor never replaces an entry the job itself wrote, whatever the policy, the sticky answer or the default: every entry a step creates has its inode (one bare `statx`, `FileSystem::entry_identity`) and its path under a case-folded key recorded -- for a rename, which keeps the inode, before the call, so of two copies racing for one name the second always meets a recorded entry -- and a conflict with one fails the step (`ErrorKind::Conflict`), so in a move its source stays. Two twins that both meet a file that was already there under one of the names, with "overwrite", replace it one at a time: every replacing call of a job waits for the turn of its destination folder (keyed by the folder's identity alone: which names a filesystem folds together -- case, normalisation, trailing dots, 8.3 aliases -- cannot be listed) and checks again under it that what is in the way is not the job's own, so the second twin finds the first's copy and is refused (`same_name::case_twins_meeting_a_file_that_was_there_*`, 200 rounds and a 200 ms-delayed variant). That covers what a plan cannot see -- names a filesystem makes one entry (case on vfat, NFC/NFD on a casefolding ext4 folder), two steps of a plan from elsewhere with one destination, two copies of a batch racing for one name, a copy that published and then failed its flush. Across runs, a rebuilt plan (`rerun::rebuild_subset`: re-run and resume alike) claims everything earlier runs wrote (`Plan::claimed`, front-coded in the journal) -- not only what is in a redone step's folder: `Docs/x.txt` and `docs/x.txt` are one entry on vfat -- and the executor identifies the claimed entries once, on the first conflict, then compares by inode and by key, so the resumed job does not take the first run's output for "a file that was there".

No new step kind. Three new fields of `Plan` (`renamed`, `claimed`, `landed`; absent from older journals, which load with all three empty) travel in `JobStarted` with the rest of the plan, and one new journal record, `Landed` (next section). The executor's record of what it wrote is in memory and rebuilt per run; what it needs across a crash is `claimed`, which `prepare_resume` computes from the journaled plan, the steps it finds done and the `Landed` records. The rows below kill a job at the point where a wrong recovery would lose an item.

| # | Interruption point | Journal state observed on recovery | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | Same-device F6 of three `mod.rs` with "overwrite all": after the second item's rename to `mod (2).rs`, before its `Completion` | `Intent` for that `Rename`, no `Completion`; the first `Rename` complete; the third untouched | `dst/mod.rs` holds the first item, `dst/mod (2).rs` the second, the third is still at its source. Resume recognises the second rename as done (entry at the destination, not at the source) and moves the third to `mod (3).rs`; discard leaves exactly this state. Nothing is ever renamed over another item. | `samename_sigkill_after_the_renamed_rename_before_its_completion_resume_keeps_all_three` |
| 2 | Cross-device F6 of the same three: after the renamed copy to `mod (2).rs` is published and durable, before its `Completion` | `Intent` for that `CopyFile`, no `Completion`; no `Remove` started | Every source is where it was; `mod (2).rs` holds the second item's content. Resume finds the copy done by content, finishes the other copies and only then removes each source; discard leaves the published copy and every source. | `samename_sigkill_after_a_renamed_copy_is_published_across_devices_resume_removes_no_source_early` |
| 3 | `README.md` and `readme.md` moved onto a filesystem that ignores case (`same_name::FoldCaseFs`) with "overwrite all": after the first rename, before its `Completion` | `Intent` for the first `Rename`, no `Completion`; nothing for the second | The one entry holds the first item; the second is at its source. Resume finds the first rename done, claims its destination, and the resumed job refuses the second item (`Conflict`) instead of replacing the first, whose source is gone; discard leaves the same two files. | `samename_sigkill_after_one_of_two_case_twins_is_moved_resume_does_not_overwrite_it` |

Beyond the rows, `tests/data_safety/same_name.rs` runs the fixtures to the end (copy and move, one device and two, files and folders with a symlink inside and a file of the same name), checks that "ask" prompts only about a destination that existed before the job and that "skip" for one still skips only that item, races two copies for one name in every durability mode (and once deterministically, the first held at its publish), refuses NFC/NFD twins on a normalising folder and a twin of a copy whose flush failed after its rename, checks that an `AutoRename` answer never takes a name the plan gives another item (with a re-run under "overwrite", on one device and two) and that a hard link follows its copy to an alternate name, and re-runs a renamed item that failed under its planned name.

## Symlink swap guard (not a step kind)

Added 2026-12-24. No crash point moves: the guard changes how a step's paths are resolved, not when anything is written. Every plan records the folders its paths were listed from (`Plan::roots`), and the executor (and the recovery discard) run on `FileSystem::confined(roots)`: below a root, a step acts relative to a folder opened with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`, so a folder replaced by a symlink after planning fails the step (`Fatal`, nothing done) instead of redirecting it. A staged copy is published by `renameat2` relative to the folder descriptor it was staged in -- guarded or not -- so the publish can no longer land anywhere but next to its `.duet-partial-*` file; a refused publish leaves that marked file where it was, which is row 2 of `CopyFile`'s table. A buffered copy's `commit` publishes only the executor's own `.duet-partial-*` name; the publish under the final name is the executor's `rename`, which with the `fsync` of its folder after it resolves the folder the same way, so durability is never claimed for another folder than the one published in (a folder moved away after the commit fails that `rename` with `NotFound`). Each root's folder is recorded at planning, and a root that resolves elsewhere by the time a step runs fails it. On FAT and exFAT a folder gets another inode number whenever the kernel loads it: there the first step may find another number on the same mount with the same time of birth instead, and the numbers of all roots are then kept by inotify watches, on one instance per job, until the drive is unmounted (defect 49). A folder on another mount than the one it was planned on is refused there, by a resume and by "Re-run failed" too, because the next stick gets the same device number (defect 52). `tests/data_safety/swap.rs` swaps a folder before the job (delete, move, a copy reading through its tree, the delete's own folder) and from inside it (right after a destination folder is created, right after a copy is staged into it, between two `CreateDir`s), swaps a listed file for a symlink to a private file (before its copy, before its `SetMeta`), and checks that nothing outside changed and, with the guard off, that the swap would have done its damage.

## Alternate names (journal record `Landed`)

Added 2026-12-24 with the same fix, after its safety audit. A conflict answer that puts a step's output under another name -- `AutoRename` (`a (2).bin`) or a name the user typed (`RenameTarget`) -- used to be known to the running job only. Three things went wrong with that: the alternate could be a name the plan gave another item (which then met it as a conflict, and a re-run under "overwrite" replaced the first item's only copy after a move); the steps that follow the step -- its `SetMeta`, `Verify`, a `Link` to it -- acted on the planned name, i.e. on the file that was there, stamping the source's mode and timestamps onto it; and after a crash, a resume did the same.

Now an alternate is never a name the plan gives any step, a claimed one or one already chosen; a typed one that is fails the step. Before the entry is created, `JournalRecord::Landed { step_index, dest }` is appended and `fsync`'d. The recovery scan folds those records into the reported plan's `Plan::landed`; a resume looks for the step's effect at the alternate, points the redone steps that follow it there, and claims the alternate; a re-run gets the same from the report (`JobReport::landed`). In the run itself the following steps are pointed at the alternate directly. An attempt that journaled an alternate and failed, followed by one that published at the planned destination, journals a second `Landed` naming the planned destination (the last one per step wins), so a resume does not follow the stale name. A `Landed` with nothing behind it (a crash before the publish) is harmless: the name is claimed, nothing is there, and the redone copy takes the next free name.

The fixture for the three rows: `src/a.bin` (mode 0600) copied with "auto-rename" into `dst/`, where a different `a.bin` (mode 0644, older) already is. Every row is recovered once by resume and once by discard.

| # | Interruption point | Journal state observed on recovery | Invariant | Verifying test (T-10.2.1) |
|---|---|---|---|---|
| 1 | After the `Landed` record is `fsync`'d, before the copy is renamed to the alternate | `Intent` and `Landed` for the copy, no `Completion` | `dst/a.bin` is exactly as it was; nothing is under the alternate name; a marked partial may exist. Resume claims the alternate, finds the copy not done, and copies once more, to the next free name, with the source's mode and mtime; discard removes the partial. | `landed_sigkill_after_the_landed_record_before_the_alternate_is_published_resume_copies_once` |
| 2 | After the copy is published under the alternate, before its `Completion` | `Intent` and `Landed`, no `Completion` | The alternate holds the complete copy; `dst/a.bin` is exactly as it was. Resume finds the copy done *at the alternate* (by content), leaves it out, and runs its `SetMeta` there; discard leaves the copy. | `landed_sigkill_after_the_alternate_is_published_before_completion_resume_finds_it_there` |
| 3 | After the copy's `Completion`, before its deferred `SetMeta` acts | `Intent`, `Landed`, `Completion { Succeeded }` for the copy; `Intent` for the `SetMeta`, no `Completion` | `dst/a.bin` is exactly as it was. Resume redoes the `SetMeta` *on the alternate* (rewritten from the journal), never on `dst/a.bin`: the file that was there keeps its mode and mtime, the copy gets the source's. | `landed_sigkill_after_the_renamed_copys_completion_before_its_setmeta_resume_leaves_the_file_that_was_there_alone` |

---

## Drives a source is not left to (journal record `DriveFailed`)

A move removes a source once its copy was flushed. On a drive that is not
certain to keep a journal (`FileSystem::journal_is_certain`) that is not
enough in two cases, and no question to the drive finds out. In both the
copies are made and the source stays (`duet_ops`'s `drives` module, asked
before every removal of a source, first and last):

1. **A write or flush there failed.** The kernel says so once. Every call of
   a job goes through one wrapper (`Watched`), which notes the failure before
   the caller sees the answer: in the process, for all jobs, and in the job's
   journal (`DriveFailed`: device, mount ids, boot). `JobStarted` also has
   what was known before (`Plan::drives`). It counts until the drive was
   mounted again. In doubt about the mount it is the one that failed. Which
   mount it is is asked before the call: afterwards the drive may not answer.
   If it did not answer before either (a FUSE driver that died, `ntfs3` after
   an error), the kernel's own knowledge of what is mounted there counts
   (`drives::place`; `scripts/data-safety-fuse.sh dead`). Only without that the failure counts for every drive
   without a certain journal until the computer is restarted. Once a drive
   has failed, a thread waits for changes of `/proc/self/mountinfo` and
   learns the ids of further places the drive is mounted in. Those belong in no
   job's journal (a finished one is not written to any more, one that runs has
   a writer of its own, and often no job runs): they are appended, as
   `DriveFailed` with all ids, and fsync'd to `failed-drives.<boot>` beside
   the folder `jobs`, which the look at the journals at the start reads too.
   A torn line there is skipped. The file of another boot is not read, and is
   removed after twelve weeks (it can be another computer's with the same home
   folder). What is not a regular file, or is over 16 MB, is refused; if the
   ids cannot be written, the log says so and this process still knows them. What
   the backend refuses by itself, without asking the drive (a folder that is
   now a symlink), is no failure.
   Such a drive can also say that it is full (`ENOSPC`) when it is not. If it
   shows enough bytes for the step and the copies beside it, the step fails
   like any failed write, instead of a pause for space that would not help. Either
   way what it staged goes first, or is named in the report if it cannot
   (`drives::says_full`; for every kind of step, a resumed job's too). Free
   inodes are not asked for: ext2 and ext4 stop using a block group whose list
   of used inodes is damaged and count them all as used, so that a small drive,
   which is one group, shows none. (With a damaged list of *blocks* such a small
   drive shows no free bytes either, and the job waits as for a full one.) A
   drive that only ran out of space when it was flushed, or that names a quota
   (`EDQUOT`), is waited for, and so is one if it is not known which drive
   failed.
   `prepare_resume` and `discard_orphaned_partials` go through the same
   wrapper and write `DriveFailed` to the *interrupted* job's journal: the
   job that goes on has none yet.
2. **A resume or re-run goes on after the drive was mounted again.**
   `JobStarted` has the mounts the job began on. In doubt about the mount
   (no unique id, so before Linux 6.8; a journal from before the field) it is
   another one.

What a job had already finished on such a drive when the write failed can be
lost all the same, also in a copy: NTFS keeps the names of a folder in an index
that the kernel's `ntfs3` rewrites in place, and in virtual machines finished
files (flushed, renamed, the drive and the folder flushed) were gone after the
next mount when the device failed while later files were written to the same
folder; a script without Duet lost names the same way. Nothing the drive
answers while it is mounted tells which. So when a job ends -- also cancelled
-- every file, link and renamed entry it made in a folder of this computer's
own filesystems whose drive is not certain to keep a journal, and that a write
to failed since the job began (whoever was told) or that had failed before and
was not mounted again, is named in `JobReport::in_question` ("Files to check"),
with its source if the job left it there (`drives::Doubts`,
`executor::in_question`). Those whose own step (or its comparison) is among the
report's errors are not; a failed change of metadata on the same path does not
take one out. The report asks to check the drive and mount it again, and then
to compare each with its source; a copy whose source is on the same drive is
said to be no proof (so is one whose source's drive cannot be told), and a
moved one whose source was removed to be the only copy. Each such text is in the report once (`in_question_reasons`). Those are
not run again by "re-run failed". Folders are not named (their files are),
except one moved whole by a rename, which is named instead of its contents. A
drive that only said it was full puts nothing in question. A failure on a
drive that could not be told counts only for folders whose drive cannot be told
either, and a drive that had failed before the job is not found from such a
folder (`documentation/known_issues.md`). Nothing is written for this and no
record is added: the journal format is unchanged.

| Interruption point | Journal state | On-disk state / invariant satisfied | Verifying test |
|---|---|---|---|
| The flush has failed, `DriveFailed` is not written | No record | Every source not removed yet is there: the step waits for the record before it reports its failure. **After a restart the failure is not known.** If the drive has stayed mounted a resume can then trust it (`documentation/known_issues.md`). Failpoint `journal.drive_failed.before_write`; not covered by a test. | (none) |
| `DriveFailed` is fsync'd, the step has no `Completion` | `DriveFailed` | As above. The look at the journals at the next start puts it back for every job, a resume of this one and a new one alike: all copies are made, no source is removed. Failpoint `journal.drive_failed.after_fsync`. | `drives::a_drive_that_failed_is_still_known_after_a_restart`, `drives::a_drive_that_failed_before_a_restart_keeps_the_sources_of_a_new_move` |
| A flush of `prepare_resume` has failed, and Duet ends before the resumed job's `JobStarted` | `DriveFailed` in the interrupted job's journal, which stays open | The job is offered again, and the failure is known to it and to every new job: no source is removed. Between the failure and the record as in the first row. | `drives::a_flush_that_failed_in_preparing_a_resume_is_still_known_after_a_restart` |
| The resumed job waits in the queue, or its `JobStarted` is not fsync'd | The interrupted job's journal as it was; the new one absent or empty | The interrupted job is offered again. `prepare_resume` has removed its partial files, which a second one finds gone. | `queue::tests::an_interrupted_job_is_offered_until_its_resume_has_begun`, `queue::tests::a_resume_that_gets_no_journal_leaves_the_interrupted_job` |
| The resumed job's `JobStarted` is fsync'd, the interrupted job's journal is not closed (`Journal::resolve`) | Both open; the new one's `JobStarted` names the interrupted job (`Plan::goes_on_with`) | Only the new one is offered: a second resume of the old one could put old content over what was changed since. | `queue::tests::an_interrupted_job_is_offered_until_its_resume_has_begun` |
| A further place of a failed drive has appeared, and Duet ends before `failed-drives.<boot>` is fsync'd | `DriveFailed` with the ids known before | If the drive is still mounted in the first place at the next start, the further one is learned then. If not, the further one is trusted (`documentation/known_issues.md`). | (none) |
| The same, and the file is fsync'd | The same, and the file with all ids | Known in every place at the next start, also if the first is gone: no source is removed. | `drives::learned::tests::what_was_learned_is_read_again_in_this_boot_only`, `privileged::dm_flakey_a_failed_drive_is_known_under_a_mount_made_since` |
| The job ends after a write to the drive failed (or on a drive that had failed and was not mounted again) | As for the steps; `JobFinished` | Every file the job finished in a folder there that is not among the report's errors is in `JobReport::in_question`, with what to compare it with; every source not removed yet is there (above). On a drive with a certain journal none is. | `drives::what_a_job_had_finished_when_its_drive_failed_is_in_question`, `drives::what_a_job_finishes_on_a_drive_that_had_failed_is_in_question`, `drives::a_job_cancelled_after_its_drive_failed_names_what_it_had_finished`, `drives::what_a_rename_moved_on_a_drive_that_failed_is_in_question`, `drives::a_copy_within_a_drive_that_failed_does_not_offer_its_source_as_proof`, `privileged::two_jobs::dm_error_two_jobs_on_an_ntfs_drive_that_goes_say_what_is_damaged` |
| The same, and Duet is killed before the report | `DriveFailed`, steps as far as they got, no `JobFinished` | Nothing is lost by the kill, but nobody is told of the files in question: the recovery list does not name them, and a resumed job names only those it finishes itself. **Not covered** (`documentation/known_issues.md`). | (none) |
| Killed or cut anywhere, the drive mounted again before the resume | As for the step | Finished copies count as done and missing ones are made; no source is removed. The resume's own journal still has the first job's mounts, so its re-run does the same. | `drives::a_resume_on_a_drive_mounted_again_finishes_the_copies_and_keeps_the_sources`, `privileged::dm_flakey_a_move_resumed_after_a_cut_and_cut_again_loses_no_file` |

Without a kill: `drives::a_flush_that_failed_once_keeps_every_source_until_the_drive_is_mounted_again`
lets each flush of a move fail once, one after the other;
`privileged::dm_flakey_a_move_run_again_after_a_short_failure_loses_no_file`
does it to real drives.

## Who writes to a journal (not a step kind)

An open journal is locked (`journal::lock`: an exclusive open-file-description
lock on the file, which the kernel ends with the process), a new one as soon as
its file is made and before anything else (one that is not empty any more by then
is left, and the next number taken). Under it, and only
then, the end of a journal is looked at and a torn record cut off: what another
process is just writing looks the same. The look at the journals at the start
takes no lock, it only asks: a job whose journal is held is not offered
(`Scanned::running`).

A resume or a discard takes the interrupted job first (`Interrupted::take`):
its lock, then a second look at all journals, since the list the user sees is
from when Duet started. It is refused if somebody has the job, has finished
with it, or has gone on with it in a later one. Which job a later one goes on
with is read from the first record alone, so also from a journal of a newer Duet
with records this one does not know; if it cannot be told from a journal that
cannot be read, the job is refused and that journal named
(`NotTaken::Unclear`), unless its name is a lower number: a job that goes on with
another always gets a higher one, also if the clock was set back
(`queue::spawn_job`; if there is none, it does not begin). The lock is held until the
journal is closed, through `prepare_resume` and the wait in the queue. A job
that has ended gives its lock back before it says `Finished`, although
something of it can live on (a call to a drive that does not answer); a record
that still comes from there takes the lock again for as long as it is written.
The same for a resume or discard that was given up on (`Interrupted` dropped).

| Interruption point | Journal state | On-disk state / invariant satisfied | Verifying test |
|---|---|---|---|
| Any, in a job that runs | As for the step | Until then nobody else is offered the job, goes on with it or cuts its journal; from then on it is there to be taken. | `journal_lock::a_job_of_another_process_is_its_own_until_that_dies`, `journal_lock::opening_a_journal_beside_its_writer_loses_no_record` |
| The interrupted job is taken, and its journal not closed | Open, as it was | It is offered again, and can be taken once. Partial files that are gone already are no error. | `journal_lock::an_interrupted_job_is_taken_once`, `queue::tests::an_interrupted_job_is_offered_until_its_resume_has_begun` |
| The later job's `JobStarted` is fsync'd, the interrupted one's journal not closed | Both open, the later one names the other | Only the later one is offered, and the other is refused also to a Duet that had listed it before. | `journal_lock::a_job_another_one_went_on_with_is_not_taken`, `journal_lock::a_job_is_gone_on_with_once_when_its_resume_is_killed`, `journal_lock::a_resume_that_stands_still_keeps_both_jobs`, `journal_lock::a_job_is_not_taken_if_a_journal_that_cannot_be_read_can_go_on_with_it`, `queue::tests::a_resume_has_a_higher_number_than_what_it_goes_on_with` |

Not covered: a Duet from before the lock, which neither takes nor asks for it,
and a filesystem without locks (`documentation/known_issues.md`).

## A step that panics (not a step kind)

(Not what reads an archive: members are opened and read on threads of their own, and a
panic there is an error of that file like one of the drive. The copy is not published,
and the job goes on:
`stuck_drive::data_safety_a_reader_that_panics_is_an_error_of_its_file`.)

A panic is a mistake in the code of a step, of a backend, or of whoever answers a
conflict, and ends neither the process nor, by itself, the job. `run_step` catches
it (`crates/duet-ops/src/executor/panicked.rs`). The step fails, by name, and the
job stops as for a drive that is gone: copies being made stop and take their scratch files away,
and the rest is reported as not attempted. Nothing gated on the step runs, so no
source goes whose copy did not succeed. Turns, slots, the place in a window or a
group are given back as the step is taken down.

What the step left on disk is not known, as after a crash, and is treated as after
one: its `Intent` stays without a `Completion`, its scratch file where it is, and no
`JobFinished` is written. The lock of the journal is given back. So each row above
for a kill at the same point holds for a panic there, and the next start offers the
job. (If the user cancelled the job meanwhile, `JobFinished` is written, and only
steps without a `Completion` are offered.) A step that the stop kept from doing
anything has a `Completion { Failed }` with `not_tried`, and counts as never
reached: a resume does it as planned, also over an older file.

| Interruption point | Journal state | On-disk state / invariant satisfied | Verifying test |
|---|---|---|---|
| In a step, before, in or after its effect | `Intent` without `Completion`, no `JobFinished`; steps that were not begun have none or a `Completion { Failed }` | As after a kill there. A resume finishes the job, and nothing is copied that is there already. | `panics::data_safety_a_copy_that_panics_ends_its_job_and_can_be_gone_on_with`, `panics::data_safety_a_copy_that_panics_while_it_replaces_a_file_loses_neither`, `panics::data_safety_whatever_step_of_a_move_panics_no_source_goes_without_its_copy`, `panics::data_safety_other_steps_that_panic_leave_what_a_crash_there_leaves`, `panics::data_safety_a_question_nobody_can_answer_ends_the_job_and_the_next_one_runs` |
| In the flush of a window | The same for every copy that waited for it | Each of them gets an error for an answer, and so does whoever waits for a later flush of the job: the one that panicked can have been told of a failed write, and the kernel tells that once. Copies are under their scratch or their final name; none counts as on disk. | `panics::data_safety_a_flush_that_panics_ends_the_job`, `durability::tests::nothing_is_flushed_after_a_flush_that_panicked` |
| In a flush, after the drive answered that a write had failed | `DriveFailed`, as after a flush that fails | The panic takes the answer with it, and the kernel gives it once. So every flush that panics counts as a failed one (`drives/watched.rs`): on a drive that isn't certain of its writes no source goes any more, in this job, its re-run or another. | `drives::a_flush_that_panics_counts_as_one_that_failed`, `drives::a_window_that_panics_puts_the_drive_on_record` |
| In a write to a file, at its end, or in a copy the backend makes | `DriveFailed`, as after a write that fails | As in the row above. The panic goes on only once the drive is on record. | `drives::a_write_that_panics_counts_as_one_that_failed` |
| In the flush of the whole drive, on its own thread | Nothing special: the job goes on | It counts as not done, which is logged, and the files are flushed one by one. On a drive that isn't certain of its writes it counts as failed (the row above). | `drives::a_panic_in_the_flush_of_the_whole_drive_costs_nothing` |
| Beside a cancel | `JobFinished`, or none | No source goes without its copy. What is offered is what “Re-run failed” takes. | `drives::a_cancel_beside_a_panic_loses_nothing` |
| Between two steps, or while the job begins or ends | No `JobFinished` | What the finished steps did; the report has what was done so far. | `panics::data_safety_a_panic_that_is_no_steps_ends_the_job_too` |
| On the thread that writes the journal | Ends there | Every later step that needs a record fails before it does anything. | `panics::data_safety_a_journal_that_panics_ends_the_job` |

**“Re-run failed” of such a job** (`rerun::run_again`) goes on with the old one, as the
next start would: it takes its journal (`JobReport::left_open`, the journal's own
number), prepares the resume from it and not from the report, and closes it once
the new job is on record. If the old one stayed open, it would be offered again
after its work was done. A delete deletes nothing more then ("Remove"): it only names
what is left. The report alone would not do either: after a panic between two steps it
knows of no item that is left. Of a job that was also cancelled
(`JobReport::was_cancelled`; the journal may not have taken it) only what is in
the report is run again, under the rules of a resume: a step that turns out done is
not done again, and nothing is made over something new. The journal is closed all the
same. If the new job never began, a second try still knows which steps those were
(`Plan::tries_again`, not in a journal). Where the journal
can't be taken, nothing is run again. The same goes for a job whose journal could
not take its last record.

| Interruption point | Journal state | On-disk state / invariant satisfied | Verifying test |
|---|---|---|---|
| After a cancel, whether that is on record or not | `JobFinished`, or none | Only what the report names is done, and what follows from it. | `panics::data_safety_what_the_user_cancelled_is_not_done_by_a_re_run`, `panics::data_safety_a_re_run_of_a_cancelled_job_takes_nothing_new`, `panics::data_safety_a_re_run_of_a_cancelled_job_names_what_it_could_not_clear_away` |
| Before the new job is on record | The old one is open and offered | Only scratch files of the old job can be gone, as in a resume. | as for a resume |
| After it | The new one names the old (`goes_on_with`), closed or not: only the new one is offered | What the new job's steps did. | `panics::data_safety_what_is_made_after_a_re_run_is_not_deleted_by_the_first_job`, `panics::data_safety_a_panic_that_is_no_steps_ends_the_job_too`, `panics::data_safety_a_re_run_does_not_miss_a_source_that_was_removed`, `panics::data_safety_edits_after_a_re_run_of_an_overwriting_move_stay` |
| No journal could be made: the job never began | None | Nothing was touched, and it isn't run again in part. | `panics::data_safety_a_job_that_never_began_is_not_run_again_in_part` |

## Private files (not a step kind)

A copy gets its mode, group and access list from its `SetMeta`, which runs after the
last copy of the job. Until then, and for good if the job is killed and discarded, it
must not be open to somebody who could not read the source: it is made with what both
the group and everybody else will have, and nothing for a source with an access list
(`Plan::private_until_the_end`, `Mode::until_it_is_set`). So is what the kernel copies,
by the mode and access list of the source, and a new folder
(`planner::folder_made_with`), which its owner can fill from the start
(`private_files::data_safety_a_private_file_is_private_from_the_first_byte`,
`private_files::data_safety_a_private_file_copied_in_place_of_a_link_is_private_too`,
`private_files::data_safety_a_private_folder_is_private_from_the_start`,
`private_files::data_safety_an_access_list_is_never_wider_than_the_sources`).

A job that is cancelled still runs the `SetMeta` of what it finished, if that is not as
open yet as it is to be or its source was removed by the move already
(`executor::finished`). So does one that was stopped because the drive of its sources
is gone: a `SetMeta` asks only for the copy's own drive. They are journaled as always:
killed in the middle of it, the job is offered for a resume. Several run at once, a
folder after what is in it. After 5 seconds in all, or a second cancel (the first, if
the job was not cancelled before), the job ends, also if a call has not returned: those
left are in the report as failed, and in the journal, so the job is not offered. A call
that returns after that does nothing more, and what it had begun it does to the entry it
opened first, not to what is at the path by then (`duet_vfs::until_given_up`,
`private_files::data_safety_a_late_call_leaves_a_new_file_alone`). A new folder that its
owner may not write to can be written to after that, so that the copy can be made again.

**Whose a folder is.** A folder that was there is the user's: no run, resume or re-run
of the job changes its mode, access list or times. One the job made was made closed and
has to get them. So the job looks at where its folders go before it writes their
`Intent`s, and a `WasThere` for each that is there goes to disk in the same batch, ahead
of those (`executor::folders`). Right after its `mkdir`, before anything else, the step
waits for its `Completion` to be on disk (`folders::on_record`; one `fsync` for each
folder the job makes). If the journal can't take it (its drive is full), the step fails
with that error, as one whose `Intent` can't be written: it is not paused for space like
a full destination, which would retry it for ever. The folder stays, and a resume
leaves it as it is and names it. To a resume a folder is the job's own if it has an `Intent`, no
`WasThere` and a `Completion` that says it succeeded; a re-run goes by the report, which
names the steps that made one. A step with only its `Intent` may have been killed before
its `mkdir`, and a folder there by the resume may be one the user made since: it is
left as it is and named
(`private_files::data_safety_a_folder_made_after_a_kill_before_its_mkdir_is_the_users`;
until 2026-12-31 such a folder counted as the job's own, and its mode, access list and
times were set). Where it is not known otherwise (it could not be looked at, came to be
there between the look and the `mkdir`, or the `mkdir` failed in a way that may have
made it; the last is on record before it is tried again), the `WasThere` says
`is_unsure`: the folder is left as it is, and named in the report. So are all folders in
the journal of an older Duet, whose plan has no `looks_first`.

The user can also put a folder of their own in the place of one the job made. So the job
notes the number and time of birth of each it makes (`made`, in the `Completion` of its
step, and in the report), and a resume or re-run leaves one alone, and names it, that is
not the same. (Not on FAT and exFAT, which number their entries anew and have no rights
to give. On a network drive that does that, sshfs for one, the job's own folders can be
left closed and named after it was mounted again.) A folder whose `Completion` has no
`made` (its number could not be read) counts as the job's own. So does any folder of the job that the user deleted and made
again on a drive without times of birth that uses numbers again (ext4 with 128-byte
inodes, probably ext3): the new one has the number of the old, and nothing else tells
them apart
(`plan::tests::a_folder_with_the_same_number_and_no_time_of_birth_counts_as_the_same`).
(`private_files::data_safety_a_folder_that_was_there_keeps_its_mode_and_list`,
`private_files::data_safety_a_resume_opens_no_private_folder_of_the_users`,
`private_files::data_safety_a_re_run_opens_no_private_folder_of_the_users`,
`private_files::data_safety_a_resume_knows_the_folders_the_job_made`,
`private_files::data_safety_folders_in_an_older_journal_are_left_and_named`,
`private_files::data_safety_a_folder_in_the_place_of_the_jobs_is_the_users`,
`private_files::data_safety_a_re_run_leaves_a_folder_in_the_place_of_the_jobs`)

A drive that does not answer when it is asked what is there does not hold a cancelled job
(`private_files::data_safety_a_drive_that_does_not_answer_does_not_hold_a_cancelled_job`).
A `mkdir` or a copy under way still does.

For the end of a cancelled job:
(`private_files::data_safety_a_cancelled_job_leaves_no_finished_copy_closed`,
`private_files::data_safety_what_a_cancelled_move_removed_has_its_times`,
`private_files::data_safety_copies_whose_source_is_gone_are_not_left_closed`,
`private_files::data_safety_what_a_cancelled_job_still_does_has_an_end`,
`private_files::data_safety_one_cancel_ends_a_job_that_lost_its_source`).

## A source in an archive (not a step kind)

A copy out of an archive is an ordinary `CopyFile` by the buffered path: every row
of its table holds. The kills of the table use that path on local files;
`duet-archive`'s `resume_copy` kills jobs that read a `tar.gz`, a solid `7z` and a
`tar` inside a `zip` at 13 points of a copy, and resumes and discards them
(`resume_copy::data_safety_a_killed_copy_is_finished_by_a_resume`,
`resume_copy::data_safety_a_discard_leaves_whole_files_only`). What is different is
the source:

- **A member is published only after the reader said "end".** Until then nothing
  vouches for the bytes: only at the end are a checksum compared and the archive
  looked at again (`ContentTraits::checked_at_end`, `mount::ArchiveChanged`). A
  damaged member, or one of an archive that changed, leaves nothing, and what was at
  the destination stays (`run_copy::data_safety_a_damaged_member_leaves_nothing`,
  `run_copy::data_safety_nothing_is_published_before_the_end_was_read`).
- **Once the archive is another one, nothing more is read.** The step that finds out
  fails, the others that would read a file are reported as not attempted. Those read
  to their end before are whole: they are published and get their time and mode
  (`run_copy::data_safety_a_changed_archive_ends_the_job_once`: replaced, written in
  place, deleted, `chmod`; between two members and in the middle of one). The same
  after four tries without enough memory.
- **A read that does not come is given up** on a cancel or pause within 20 ms, and
  what was staged for it removed (`run_copy::a_member_that_does_not_come_is_given_up`).
  That holds for every format if the archive's drive hangs in the middle of a system
  call: members are opened, read, looked after and closed on threads that can be left
  behind (`duet_vfs::mount::errand`, at most 32 of them), and nothing they hold keeps
  the archive or the program open
  (`stuck_drive::data_safety_a_job_is_cancelled_while_the_archives_drive_hangs`,
  `stuck_drive::data_safety_a_job_is_paused_while_the_archives_drive_hangs`,
  `stuck_drive::a_program_can_end_while_the_archives_drive_hangs`). Not covered: a
  drive that hangs while the job is planned or the archive opened for it, and a
  destination that hangs.
- **An archive that changes at any moment of a job** gives whole files of the old one
  or none: it is changed at every single call a job makes to its drive
  (`stuck_drive::data_safety_an_archive_changed_at_any_moment_gives_no_mixture`).
- **What the cache folder does not keep is not taken for the archive's.** Unpacked
  data and nested archives that are kept there are compared with checksums in memory
  when they are read (`tar::data_safety_what_the_cache_lost_later_is_read_from_the_archive`,
  `tar::data_safety_what_the_cache_lost_of_a_nested_archive_is_an_error`).
- **A resume reads the archive the job was planned for, or nothing.** The plan has
  its size, times and number (`Plan::containers`). A resume that has something left to
  read compares them before it touches anything, on the version it holds open
  (`Interrupted::pin`), and is refused if the archive is another one or gone
  (`ResumeError::Archive`): the journal and the partial files stay, and the job can
  be discarded, which needs no archive. Where only the change time or the device's
  number is another one, or the drive lends its files their numbers, each file still
  to be read must have the size and time that were planned
  (`resume_copy::data_safety_a_resume_reads_no_other_archive`,
  `resume_copy::data_safety_an_archive_changed_during_the_resume_is_noticed`,
  `pinned::a_new_number_is_no_new_archive_where_numbers_are_lent`).
- **A password is never in the journal.** A resume that does not know it leaves those
  files out and counts them, as a new copy does
  (`resume_copy::a_resume_without_the_password_leaves_its_files_out`). One that has its
  name already, of which the journal does not say so, cannot be compared: if it has the
  planned size and was written since the job began it gets its time and mode, and the
  report says that it is there but was not checked
  (`resume_copy::a_copy_that_cannot_be_checked_gets_its_mode_and_time`).
- **A resume that is killed can be resumed**
  (`resume_copy::data_safety_a_killed_resume_is_finished_by_another`).

## Table coverage summary

| Step kind | Interruption points enumerated |
|---|---|
| `CopyFile` | 18 (7 + the batched-durability states 4a, 4b, 6a + the publish-by-link state 5a + the overwrite-by-exchange states 5b, 5c, 5d + the withdrawal 6b to 6e) |
| `Reflink` | 7 |
| `CreateDir` | 6 |
| `Rename` | 13 (5 + the rename-by-link states 3a to 3h) |
| `Link` | 8 (5 + the overwriting states 6 to 8) |
| `SetMeta` | 6 (5 + the read-only-with-xattr mid-apply split 3b) |
| `Remove` | 6 (5 + the `Recursive`-only mid-removal split into 3a/3b) |
| `Verify` | 5 |
| `Symlink` | 7 (4 + the overwriting states 5 to 7) |
| `WriteTrashInfo` | 5 |
| `Skip` | 3 |
| Device guard (not a step kind) | 2 |
| One folder seen twice (not a step kind) | 2 |
| Items with the same name (not a step kind) | 3 |
| Alternate names (`Landed` record) | 3 |
| **Total rows** | **94** |

Every row names a distinct T-10.2.1 test. T-10.2.1's AC ("Every injection point satisfies the §9.3 invariant... 100%, no exceptions") is therefore a checklist of exactly these named tests — not an open-ended fuzz target. The first 45 are the rows T-2.3.2 wrote; `Symlink` and `WriteTrashInfo` are the two `Step` variants added since, and their rows were added with the suite; `Skip` came with FR-OPS-01's fix and brought its own; `CopyFile` 4a, 4b and 6a came with batched durability (G3 audit item 7). The two device-guard rows came with the drive-menu audit (2026-12-23), the three same-name rows and the three `Landed` rows with the fix for items of the same name from a flat list (2026-12-24). The two one-folder rows came with the fix for a second mount of the same storage (2026-12-25), `CreateDir` 4a with the record of a folder the job made (2027-01-01). `CopyFile` 5a and `Rename` 3a to 3h came with the fix for filesystems without rename flags (2026-12-24), `Link` 6 to 8 and `Symlink` 5 to 7 with the one for links that replace a file (2026-12-25). Any further `Step` variant must extend this table: `checklist.rs` fails the build of the suite when a row has no test or a test no row, and a new variant without rows shows up as a non-exhaustive `match` in `tests/data_safety/model.rs`.

## Batching (2026-09-06): what changed in the mechanism and why every row above still holds

Measured on a real home filesystem (`docs/perf-baseline.md`), the original
one-`write`-one-`fsync`-per-record protocol cost ~4.5 ms per record and
four records per copied file, so a 10 000-file copy spent ~200 s in the
journal against ~0.5 s of actual copying. Three changes, each argued
against the rows above:

1. **Group commit** (`Journal::append_batch`, the executor's
   `JournalHandle`). Records queued while the writer thread is busy are
   written with one `write` and one `fsync` and answered together. A
   record's reply still means "durable now"; the *ordering* rows above
   (intent durable before the side effect, completion after) are
   unchanged because a step only proceeds when its own reply arrives.
   Crash artifact: a torn *tail* of the last batch. This section
   originally claimed `SIGKILL` cannot tear a batch (one `write`; the page
   cache outlives the process). **That was wrong**, and T-10.2.1's stress
   runs produced the counter-example: the kernel copies a large `write`
   into the page cache a page at a time, and a fatal signal arriving
   partway cuts it short, leaving a prefix of the batch that ends
   mid-record. Power loss does the same. Nothing in a torn batch was ever
   acknowledged (the reply is sent after the fsync), so no step acted on
   it. `JournalReader::scan` drops a trailing run of unparseable lines
   and rejects an unparseable line followed by a valid one, which an
   append-only file cannot produce by crashing -- *provided nothing is
   appended after a torn tail*. Closing an interrupted job out
   (`Journal::resolve`) does append, and used to glue its first record
   onto the fragment, producing exactly the rejected shape and failing
   the whole startup scan. `Journal::open` now cuts a torn tail off (and
   restores a lost final newline) before any append.

2. **Intent windows** (`INTENT_WINDOW = 64`) for *redo-safe* steps only
   (`CreateDir`, `CopyFile`, `Reflink`, `SetMeta`, `Verify`): up to 64
   consecutive such steps have their `Intent`s journaled in one awaited
   batch before any of them runs. Every step that starts still has a
   durable intent (the row invariant). The new artifact is an intent for a
   step that *never started* before the crash; recovery lists it as
   incomplete and redoes it, and for these kinds a redo is a no-op or a
   conflict-policy decision (`CreateDir` on an existing directory,
   `SetMeta`/`Verify` applied again, a copy whose destination already
   exists). The partial-file name is chosen when the intent is journaled
   and handed to the step, so `orphaned_partials` stays exact.

3. **Fire-and-forget `Completion`** for the same redo-safe kinds. The
   record is queued in order and becomes durable with the next batch --
   at the latest with the awaited `JobFinished`. A crash in between costs
   a redundant redo of a finished step, never data: the `CopyFile` row's
   "destination renamed into place, completion not yet durable" case is
   now merely more likely, and its outcome (recovery re-plans the step,
   finds the destination present, applies the job's conflict policy --
   `Skip` by default) is unchanged.

Everything not redo-safe (`Rename`, `Remove`, `Link`, `Symlink`,
`WriteTrashInfo`) keeps the strict per-record awaited protocol: a redo of
a finished rename or delete fails on a missing source and would surface
a phantom error at recovery time, and deletes are journaled before
execution so the undo stack can trust the record. A batch write that
fails poisons the writer -- every later record, awaited or not, fails
with that error -- and `execute` reports it as a job error when the
awaited `JobFinished` append fails.

## How the suite verifies this table (T-10.2.1)

`crates/duet-ops/tests/data_safety/` is the release gate NFR-08 names.
Run it with `cargo nextest run -p duet-ops --test data_safety`; it is
part of the ordinary workspace test run. Its assertion is design.md
§14.4's sentence, checked after every fault it injects: *either the
source is intact and the destination is absent/partial-and-marked, or
the destination is complete. Never anything else.*

**How a kill lands on a row.** The executor and the local backend carry
named crash points (`duet_vfs::failpoint`). They exist only when the
crates are built with the `failpoints` feature, which only `duet-ops`'s
own test builds enable; in every other build they are empty inline
functions. A test re-executes the test binary as a child with
`DUET_FAILPOINT=<point>@<step>`; on reaching the point the child sends
itself a real `SIGKILL`. Nothing is simulated: no destructor runs, and
what the parent inspects is what the kernel kept.

| Row wording | Crash point |
|---|---|
| Before `Intent` fsync'd | `journal.intent.before_write@<step>` |
| After `Intent`, before the step acts | `step.before_effect@<step>` |
| Mid-write | `copy.mid_write@<step>`, `trashinfo.before_commit`, `vfs.write.before_publish` |
| After the write, before the publishing rename | `copy.before_publish@<step>` |
| Staged, waiting in the sync window | `copy.awaiting_data_sync@<step>` |
| Staged content durable, before the rename | `copy.data_synced@<step>` |
| Renamed, waiting for the entry to be durable | `copy.awaiting_entry_sync@<step>` |
| Withdrawal journaled | `journal.withdrawing.after_fsync@<step>` |
| Withdrawn: back under the partial's name, not removed | `copy.withdrawn@<step>` |
| Renamed by link: linked; old name set aside; old name given back; scratch files made | `vfs.rename.linked`, `vfs.rename.set_aside`, `vfs.rename.given_back`, `vfs.rename.numbers` |
| Mid-apply (`SetMeta`) | `vfs.set_meta.phase_done@<phase>` |
| Mid-apply (`SetMeta`), the access list set and still shut | `vfs.set_meta.list_set` |
| Mid-recursive-removal | `vfs.remove_recursive.unlinked#<n>` |
| Mid-hash (`Verify`) | `verify.mid_hash` |
| After the effect, before `Completion` | `step.after_effect@<step>` |
| After `Completion` fsync'd | `journal.completion.after_fsync@<step>` |
| The device guard stops the job | `guard.stopped` |
| Before `JobFinished` is written | `journal.job_finished.before_write` |

**A power cut** is not a row here: these states are what a killed process
leaves, and the kernel still writes them out. A `Rename` is not flushed, so a
move within a drive is reported done before it is on the disk. A filesystem
with a journal then has the entry under the old name or the new one after a cut;
one without (ntfs-3g) can have it under neither, whichever way it was
renamed (`documentation/known_issues.md`).

**The "mid-`<syscall>`" rows** describe a state user space cannot reach.
Their tests kill a child at an arbitrary instant while it runs 3000
steps of that kind, five times at different depths into the plan, and
require the invariant wherever the kill landed. The assertion never
depends on where that was, so the tests are deterministic; they fail if
no kill caught the job mid-plan.

**What "satisfies the invariant" means in the tests.** An independent
model (`model.rs`) predicts from the plan alone what each step does to
the tree. After a crash, every path no in-flight step touches must be
exactly what the journal's durably completed steps produce; every path
an in-flight step touches must be in its before- or after-state (or the
intermediate states this table allows for `SetMeta` and recursive
`Remove`); anything else on disk must be a `.duet-partial-*` file of an
in-flight step holding a prefix of its source; and no file content that
existed before the job may be gone. Then the crash is recovered the way
the product recovers it -- once by **resume**, which must produce
exactly the finished job with no scratch file, no phantom error and no
phantom skip, and (from a second, identical crash) once by **discard**,
which must leave a legal state with no scratch files.

**Beyond the table.** The same checks run after a kill at each of four
boundaries of *every* step of real `plan_copy` / `plan_move` /
`plan_delete` plans (`sigkill_sweep.rs`), after a second kill during
the recovery, after an I/O error or a disconnect at every backend call
(`faults.rs`), under real `EACCES` (`permissions.rs`) and real `ENOSPC`
(`enospc.rs`), and -- as root, in CI -- on a loop-device filesystem and
under `dm-flakey` (`privileged.rs`).

### What the suite found

A suite written to confirm a design tends to find where the
implementation left it. These were all present on `main` when the suite
was first run, and each is now pinned by the test named:

| # | Defect | Consequence | Pinned by |
|---|---|---|---|
| 1 | A step gated on another ran unless that one had *failed* -- a *skipped* prerequisite let it through. | **Data loss, no crash needed.** (a) A cross-device move whose copy was skipped on a name conflict deleted the source anyway, and stamped the source's mode and mtime onto the unrelated file already there. (b) A cross-device move *with verification on* whose copy failed: the verify was skipped, so the removal gated on the verify ran and deleted the uncopied source. | `conflicts::*`, `permissions::cross_device_move_with_an_unreadable_source_file_keeps_that_file` |
| 2 | A resume cleared a dependency on any step that had a `Completion`, including a failed one. | **Data loss.** Copy fails, the process dies before the gated `Remove` is recorded as skipped, the resume deletes the uncopied source. | `permissions::a_crash_after_a_failed_copy_...`, `verify_sigkill_after_completion_record_..._blocks_source_unlink` |
| 3 | The accelerated copy path never `fsync`'d; a cross-device move unlinked sources whose copies were only in the page cache. | **Data loss on power cut.** | `privileged::dm_flakey_power_loss_mid_move_...` |
| 4 | A resume redid only the steps with a dangling intent; a job with none dangling was not offered for recovery at all. | A job killed early "resumed" a few dozen files and reported success. | every `finish_by_resume` (`check_finished`) |
| 5 | A resume redid steps that had already taken effect. | Phantom "not found" errors for finished renames and deletes; a finished trash sidecar blocked the move gated on it. | the "recovery infers success" rows |
| 6 | A resume never removed the interrupted attempt's partials. | A full-size `.duet-partial-*` left for good after every resumed copy. | every `finish_by_resume` |
| 7 | Closing out a journal with a torn tail appended onto the fragment. | The journal became "corrupt", and one corrupt journal fails the whole startup scan -- for every job, at every start. | `a_journal_torn_mid_record_by_the_kill_...`, `journal::tests::appending_after_a_torn_tail_...` |
| 8 | A retry forgot the staging file its failed attempt could not remove. | A stray partial after a job that reported a clean finish. | `faults::*_rides_out_a_transient_disconnect_*` |
| 9 | A failed publish (the rename) left the fully staged copy behind. | A full-size scratch file nothing names. | `faults::*_survives_an_io_error_*` |
| 10 | Discard knew only the executor's partial names, not the backend's own staging siblings. | A killed trash-sidecar write or buffered copy left a file no recovery could find. | `writetrashinfo_sigkill_mid_write_...`, `copyfile_sigkill_mid_write_...` |
| 11 | "Re-run failed" did not re-apply directory metadata. | Destination directories stamped "now" instead of with the source's times. | `faults::*_survives_an_io_error_*` |
| 12 | A failed commit in the buffered copy kept its progress credit. | A retried file counted twice in the job's byte total. | (fixed alongside 9) |
| 13 | Steps that had *failed* before a crash counted as finished. | A job that hit an error and was then killed was not offered for recovery, or resumed to "completed" over files never copied; the error reached nobody. | `permissions::a_crash_after_a_reported_failure_does_not_bury_the_failure` |
| 14 | Nothing refused a copy or move of an entry onto itself (same path, second hardlink, or the same directory through a bind mount or symlink). Found by review, not by the suite. | **Data loss with Overwrite.** A move across a bind mount (`rename(2)` fails with `EXDEV`) copies the file onto itself, then removes the source -- the only copy. The planner now refuses the plan. | `conflicts::*_is_refused`, `privileged::bind_mount_move_of_a_file_onto_itself_is_refused_and_loses_nothing` |
| 15 | A move believed an `fsync` of the destination folder that returned 0. On `ext4` a second thread's `fsync` returns 0 when the transaction its rename was in has just been given up with another thread's. Found by CI's privileged job (2026-12-24, intermittent), present since moves run more than one copy at a time. | **Data loss when the destination drive disappears during a move:** the source of a file whose rename never reached the drive was removed. | `privileged::dm_error_a_flush_answered_from_a_failed_commit_is_not_believed`, `mover::tests::a_flush_that_succeeds_after_the_device_is_gone_removes_no_source` |
| 16 | A move flushed the file before its rename and the folder after it, which is not enough on FAT: the size and first block are in the directory entry and a rename writes them back empty; and a new folder's own entry was never flushed. | **Data loss when a FAT memory stick is pulled out during a move** (every run of the test). | `privileged::dm_error_memory_stick_disappearing_mid_move_loses_no_file`, `mover::tests::cross_device_move_flushes_the_whole_way_down_before_removing_a_source` |
| 17 | A hard link's entry was not flushed before the removal of the name it stands for; and a resume took the gate off a removal whose copy it found complete but nobody had flushed. | A name, or after a crash *and* then a power cut a file, could be lost. | `mover::tests::cross_device_move_flushes_the_whole_way_down_...`, `mover::tests::a_resumed_move_flushes_a_copy_it_finds_done_before_ungating_the_removal` |
| 18 | On FAT, `fsync` of a folder returns 0 and leaves changed entries unwritten. After the rename of a copy whose old and new names are in different sectors, the drive had it only under its scratch name -- also after everything defect 16 added. | **Data loss when a FAT stick is pulled out during a move:** the source removed, the copy under a `.duet-partial-*` name that recovery deletes. | `privileged::dm_error_a_name_called_durable_on_a_stick_is_the_only_one_there` |
| 19 | Asked whether a file is durable under its name, `LocalFs` flushed whatever folder had that path by then and did not look whether the file was in it. | **Data loss when another program swaps the destination folder during a move:** the source removed for a copy that is not there. (Review of the fix for 15-18.) | `duet-vfs`'s `local::settle::tests::an_entry_that_is_not_in_the_folder_is_not_confirmed`, `mover::tests::a_copy_replaced_before_it_was_flushed_...` |
| 20 | A resume believed the journal's `Succeeded` for a copy, and removed the source on it. A version with defect 15 could write that for a rename the device then lost. | **Data loss when a move interrupted under an older version is resumed.** A copy or link a pending removal stands on is now looked at, compared and flushed, or made again. | `mover::tests::a_resumed_move_does_not_take_a_journaled_copy_at_its_word` |
| 21 | A resume made a copy again wherever it did not find it whole, and with an "overwrite" policy that replaced what the user had put there or changed since the crash; the source then went too. | **Data loss when a copy is edited between a crash and the resume of a job that overwrites.** Nothing is made again over something else any more ("Resuming replaces nothing that is there", below). (Safety audit of the fix for 20, which had made it likelier.) | `mover::tests::a_resumed_move_never_overwrites_a_copy_changed_since`, `recovery::tests::what_a_resume_makes_again_can_replace_nothing` |
| 22 | A resume took a hard link for done when both destination names were one file, without comparing that file with the source about to go. | **Data loss when the copy was damaged, or the source changed, between a crash and the resume.** The entry a pending removal is about to remove is compared with what is at the destination, whatever kind of step made it. | `mover::tests::a_resumed_move_compares_a_hard_linked_file_before_it_removes_it`, `mover::tests::a_resumed_move_keeps_a_symlink_pointed_elsewhere_since` |
| 23 | A resume made a hard link again that was done and gone since, without comparing the copy it links to with the source about to go. | **Data loss when, between a crash and the resume, the link is deleted and the other name of the file is edited or damaged:** the last copy of the original was removed. (Safety audit of the fix for 21 and 22.) | `mover::tests::a_resumed_move_compares_a_hard_linked_file_before_it_removes_it` |
| 24 | A resume of a cancelled move dropped the removals the job had not reached. | No loss: the files were copied, the sources stayed, and nothing was said. (Review of the fix for 21 and 22.) | `mover::tests::a_cancelled_move_that_is_resumed_removes_its_sources` |
| 25 | A resume took "cannot look" for "changed": with the drive not mounted, or under another device number after a reboot, every finished copy became a skip and the journal was closed. | No loss, but the job could not be resumed any more. The folders of the job are looked at before anything is decided. (Same review.) | `recovery::tests::a_resume_decides_nothing_while_a_folder_of_the_job_is_away`, `recovery::tests::a_resume_knows_its_folders_under_another_device_number`, `mover::tests::a_resumed_move_says_when_it_could_not_compare` |
| 26 | A running move removed its sources without looking at them again, and made every hard link of a file from the one copy, whatever the other names were by then. | **Data loss when a file is saved while it is being moved to another drive:** the new save was removed, or, if it replaced one of several hard links, the content of the other. Every source is looked at just before it is copied, before a link stands in for it and before it is removed. A name that is another file by then is copied itself; a source changed after its copy stays, and the report says so. | `source_changed::*` |
| 27 | Files were taken for hard links of one another by device, number, size and time. On a drive whose driver gives all files one number, two pairs of links could be one group. | **Data loss on a move, wrong content under a name on a copy, without an error.** Where numbers prove nothing the content decides before a link is made. (Safety audit of the renames without flags.) | `source_changed::different_files_with_one_number_are_copied_each` |
| 28 | "Re-run failed" removed a source whose removal had failed before, without comparing it with the copy again. | **Data loss when the source is edited between the job and the re-run.** Each such removal waits for a comparison of the content. | `source_changed::a_rerun_removes_only_what_is_still_what_was_copied` |
| 29 | A comparison of a source with its copy let the source go however it looked afterwards; a re-run and a second resume removed sources with no look at all, or by the length of a symlink's text; a resumed permanent delete kept files that had changed. (Review and safety audit of the fix for 26-28.) | **Data loss when a file is saved while it is compared,** which takes minutes for a big one, or between two resumes. All removals of a move go through one function now (`executor::sources::before_removal`): it needs the name of the copy, and a look at the source from before its content was read that still fits. The plan of a re-run or resume names the copy in a `Verify` before the removal, so the next one knows it too. | `source_changed::a_source_saved_while_it_is_compared_stays`, `source_changed::a_save_between_any_two_resumes_is_never_lost`, `source_changed::a_rerun_compares_symlinks_by_their_text`, `source_changed::a_resumed_delete_deletes_a_file_that_changed` |
| 30 | A move removed a source that another program had open for writing or mapped, and what the program wrote from then on went into the removed file. | **Data loss while a program has the file open.** No look at the file shows it. Such a source stays now, and writers are held off, by a read lease, from the last look until the file is gone; one that was open for writing when it was read is compared. The lease ends with the process, so a crash leaves nothing of it. Not on NFS, SMB, ZFS and overlayfs (`known_issues.md`). | `source_changed::a_source_open_for_writing_stays_and_one_that_is_read_does_not`, `source_changed::a_write_through_an_older_mapping_is_not_lost`, `source_changed::a_program_that_opens_the_source_before_its_removal_keeps_it`, `source_changed::writers_are_held_off_until_the_source_is_gone` |
| 31 | A plain copy to FAT was reported done before the size and first block of its files, and the entries of its new folders, were on the drive. | **Data loss when the originals are deleted by hand and the stick was pulled out after "done":** every file came back empty (1000 of 1000). | `privileged::dm_error_a_device_pulled_out_right_after_a_copy_is_done_has_all_of_it`, `durability::tests::where_an_entry_holds_the_size_...` |
| 32 | Links and empty folders of a copy were never flushed unless a file's flush came after them; a resume called a copy done that was only in memory. | A finished copy could miss a link or an empty folder after a power cut; the source is intact. | `executor::tests::links_and_empty_folders_that_are_not_on_disk_fail_the_job`, `recovery::tests::a_link_or_folder_lost_after_its_completion_is_made_again` |
| 33 | A move removed its empty source folders at the end without asking what had become of their counterparts. | **An empty folder is lost when the destination drive disappears during a move,** on ext4 as on FAT (all of them, although every copy had failed). Such a removal now waits for its `CreateDir`, and for that folder to be on disk. (Safety audit.) | `mover::tests::an_empty_source_folder_goes_only_once_its_counterpart_is_on_disk`, `privileged::dm_error_device_disappearing_mid_move_loses_no_empty_folder` |
| 34 | `ext2`, and `ext4` made without a journal, were taken for ones with a journal: both accept an unnamed file after their device is gone. | **Data loss when such a drive disappears during a move** (about one run in seven). The file is read back there, too; and a new folder is flushed itself, since the flush of the one it is in writes only its name. (Safety audit.) | `privileged::dm_error_an_ext_drive_without_a_journal_disappearing_mid_move_loses_no_file`, `durability::tests::names_on_a_drive_without_a_journal_need_a_witness` |
| 35 | The job's destination folder was never flushed into the folder it is in; and the inode a flush answers for was not compared again after it. | Loss of a whole destination folder made a moment before the move, in a power cut; or of a file another program replaced during its flush. (Review.) | `durability::tests::the_folders_above_are_flushed_from_the_root_or_the_mount_point_down`, `mover::tests::a_copy_replaced_before_it_was_flushed_does_not_cost_its_source` |
| 36 | A filesystem with no room left could not be asked for a change, and the "no" was taken for a failed drive. | No loss: a copy that took the last room was reported as failed. The file is read back instead. (Safety audit.) | `privileged::dm_error_a_file_on_a_full_filesystem_is_durable_until_the_device_goes` |
| 37 | A move cancelled while it flushed the counterpart of an empty source folder left that removal begun; its resume ran the removal alone, with nothing to wait for. | An empty folder could be lost in a power cut after the resume. The resume flushes the new folder first, or makes it again. (Review.) | `mover::tests::a_move_cancelled_while_it_flushes_a_folder_flushes_it_when_resumed` |
| 38 | On the kernel's `ntfs3` the flush of a folder was believed to write the symlinks in it. | **Every copied or moved symlink was lost when the drive was cut off right after "done",** and after a move the original was gone. The rule is turned round: `syncfs` before the folder's `fsync`, except on filesystems known not to need it. (Safety audit.) | `privileged::dm_error_a_device_pulled_out_right_after_a_copy_is_done_has_all_of_it` |
| 39 | A copy being withdrawn (`CopyFile` 6b) and killed: recovery removed what had the partial name, also when another program had put its own file there in that moment. | **Loss of another program's file,** if two programs and a kill meet within a few microseconds. (Safety audit.) | `copyfile_sigkill_after_withdrawing_another_programs_file_it_is_left_and_reported` |
| 40 | A file copied because it was not the hard link it was planned as was not flushed before it got its name, in a plain copy; and a source compared with an earlier job's copy went without that copy being flushed. | Not seen; found while putting the fixes for 26 to 29 and for 31 to 37 together. | `source_changed::a_copy_made_instead_of_a_link_is_flushed_like_any_other`, `mover::tests::what_a_source_is_compared_with_is_on_disk_before_it_goes` |
| 41 | A drive without a journal that failed a write for a moment was trusted again by the next job: its flush had nothing left to write and succeeded, and the comparison read the page cache. Three flushes after a comparison were not noted at all, also within a job. | **Data loss when the drive was pulled out later:** files lost in 18 of 43 rounds on FAT, also on exFAT, NTFS, `ext2` and `ext4` without a journal. (Safety audit.) | `drives::*`, `privileged::dm_flakey_a_move_run_again_after_a_short_failure_loses_no_file` |
| 42 | A move resumed after a power cut on `ext2`, `ext4` without a journal or `ntfs3` removed the sources of copies finished before the cut, which what it wrote itself could damage. | **Data loss.** (Safety audit.) | `drives::a_resume_on_a_drive_mounted_again_...`, `privileged::dm_flakey_a_move_resumed_after_a_cut_and_cut_again_loses_no_file` |
| 43 | Every session numbered its jobs from 0, so that a new job could write into the journal of an earlier session's. | That journal became unreadable, and one unreadable journal failed the whole check at start: an interrupted job was not offered. | `queue::tests::every_session_has_journals_of_its_own`, `journal::tests::an_unreadable_journal_is_reported_and_left_and_the_others_are_read` |
| 44 | A drive that did not say which one it is right after its flush had failed was not noted as failed: the mount was looked up after the call. | **Data loss when the drive was pulled out later**, as in 41: a re-run on the same mount removed sources in 35 of 35 rounds of the audit's model. (Safety audit.) | `drives::a_drive_that_does_not_answer_after_a_failure_is_known_all_the_same`, `drives::a_failure_on_an_unknown_drive_counts_for_every_drive_without_a_journal` |
| 45 | A flush that failed while a resume was prepared was in no journal until the resumed job had one. A failed drive mounted in a second place and unmounted in the first was trusted. | **Data loss when the drive was pulled out later**, if Duet was closed in between, or for a new move to the second place. (Safety audit.) | `drives::a_flush_that_failed_in_preparing_a_resume_is_still_known_after_a_restart`, `drives::tests::the_ids_a_failed_drive_gets_later_are_learned`, `privileged::dm_flakey_a_failed_drive_is_known_under_a_mount_made_since` |
| 46 | "Resume" closed the interrupted job's journal once the new job was in the queue, which can be long before that has a journal. | No file lost, but the job was not offered again if Duet was closed, or the waiting job cancelled, before it began. (Safety audit.) | `queue::tests::an_interrupted_job_is_offered_until_its_resume_has_begun`, `queue::tests::a_resume_that_gets_no_journal_leaves_the_interrupted_job` |
| 47 | The look at the journals at the start took a journal that ended in bytes that are no text for unreadable, and waited for ever at a pipe called `*.journal`. | An interrupted job was not offered. (Safety audit.) | `journal::tests::a_tail_that_is_no_text_is_read_past_and_cut_off`, `journal::tests::what_is_not_a_regular_file_is_no_journal` |
| 48 | A folder and itself under a second mount of the same storage (sshfs twice, rclone twice, an overlay's upper layer) counted as two folders, because the device numbers differ | A move with "overwrite" replaced each file by its own copy and then removed it: everything moved was gone, on overlayfs and rclone without an error | `second_mount::*`, `scripts/data-safety-fuse.sh twice` |
| 49 | The guard knew a job's folder by its inode number alone. FAT and exFAT give a folder another one each time the kernel loads it. | No loss: under memory pressure a copy or move to, from or on such a drive stopped half way, every remaining item refused, and a killed one could not be resumed. The folder is recognised by its mount and time of birth when the job starts, and its number is then kept with an inotify watch. | `privileged::fat_jobs_finish_while_the_drive_renumbers_its_folders`, `privileged::fat_a_killed_move_is_known_again_under_another_number`, `privileged::fat_another_folder_in_a_jobs_place_is_refused`, `beneath::tests::a_folder_let_through_once_is_known_by_its_number_alone` |
| 50 | Two entries were compared by numbers read one after the other, and a replace turn was known by a folder's number alone. | **Data loss on FAT and exFAT, if the kernel dropped its cache in between:** of two items that are one name there (`README.md`, `readme.md`; also `notes.` and `notes`), with "overwrite" the second could replace the first's copy, whose source a move had removed. Seen with simulated numbers only. | `same_name::twins_are_known_while_every_look_gives_another_number`, `same_name::a_folder_renumbered_while_its_turn_is_held_keeps_the_other_twin_out` |
| 51 | The refusal of a move onto itself compared two such numbers as well. | **Data loss on FAT and exFAT in the same case,** through a second mount of the drive. Seen with simulated numbers only. | `same_name::an_item_onto_itself_is_refused_while_every_look_gives_another_number` |
| 52 | On FAT and exFAT a folder with the same number, or (in the first version of the fix for 49, never released) with the same time of birth, was taken for the job's own on another stick in the first one's place. The device number is used again, and folders made without a clock all say 1980-01-01. | **Data loss:** a permanent delete planned on one stick removed the file of the same path from the next one. The mount decides now. (Safety audit of the fix for 49.) | `privileged::fat_a_job_planned_on_one_stick_touches_nothing_on_another`, `beneath::tests::a_folder_on_another_mount_is_another_where_numbers_are_lent` |
| 53 | A rename to another spelling of the same name with "overwrite" compared two numbers read one after the other, and then took the file found under the old name for a second hard link. | **Data loss by advice, on FAT and exFAT if the kernel dropped its cache in between:** "delete one of the two" of a file that was there once. The folder's listing decides now. Seen with simulated numbers only. | `same_name::another_case_is_no_second_link_while_every_look_gives_another_number` |
| 54 | Two numbers were taken for two entries where a driver gives every name its own (sshfs to a server that ignores case). | **Data loss:** of `README.md` and `readme.md`, with "overwrite" the second replaced the first's copy, and a move had removed that one's source. Both names now have to be listed. Seen with simulated numbers only. | `same_name::twins_are_known_where_every_name_has_a_number_of_its_own` |
| 55 | Before its first step a move asks whether a folder mounted below its destination is one it takes from (as in 48), by two numbers read one after the other. | **Data loss on FAT and exFAT if the kernel dropped its cache in between,** on one drive bound to two places. Never released; found when 48 and 49 came together. Seen with simulated numbers only. | `executor::one_folder::tests::a_folder_that_gets_another_number_is_not_taken_for_two` |
| 56 | A drive pulled out between the listing of the folder of a rename cut short and the look at what had been set aside there: "not there" was taken for "already gone". | No loss, but a discard closed the job without a word about a file it had left there, and a resume went on. The folder is named now, and a resume keeps the job. | `source_changed::a_file_set_aside_on_a_drive_that_goes_after_the_listing_is_not_forgotten` |
| 57 | A file in the place of a killed job's folder: that the folder "is not a folder" was taken for an error of the drive, not for a refusal. | No loss, but neither Resume nor Discard could end the job. (Safety audit.) The partial file, which is wherever the folder went, is named now, and the job can go. | `swap::a_file_in_the_place_of_a_jobs_folder_does_not_keep_the_job` |
| 58 | A drive without a journal on which a write had failed said that it was full (`ENOSPC`) with plenty of room. | No loss: the job waited for space that nobody could free. (CI, on ext2 and on ext4 without a journal.) | `drives::a_broken_drive_that_says_it_is_full_fails_the_step_and_nothing_waits`, `drives::a_drive_that_breaks_and_then_says_it_is_full_does_not_make_the_job_wait`, `drives::a_drive_that_is_only_full_is_waited_for`, `drives::a_resume_on_a_broken_drive_that_says_it_is_full_does_not_wait` |
| 59 | Opening a journal cut off what looked like a torn end also while its job was writing it, in this Duet or another; and a second Duet took a running job for an interrupted one. | **Records lost that had been reported as written** (31 of 73 journals under load), and one job done by two at once. (Safety audit.) | `journal_lock::*`, `journal::tests::a_late_record_waits_for_its_turn` |
| 60 | A copy whose conflict was answered with a name that is taken as well left what it had staged, whole, in the destination; so did one whose removal of it failed once, a buffered one whose last flush failed, and a link that had to be copied, if the job was paused or cancelled at the wrong moment. | A `.duet-partial-*` as big as the file that nothing names any more. | `executor::tests::a_refused_name_leaves_no_staged_copy`, `executor::tests::a_staged_copy_that_could_not_be_removed_at_once_is_removed_later`, `executor::tests::what_a_failed_copy_replaced_is_not_taken_for_its_staged_copy`, `executor::tests::what_an_earlier_attempt_staged_is_removed_once_a_later_one_succeeds` (the link too), `executor::tests::a_buffered_commit_whose_answer_got_lost_leaves_no_staged_copy`, `local::rw::tests::a_commit_whose_flush_fails_leaves_no_staged_file` (`duet-vfs`) |
| 61 | A failed call about something that was not there, nor the folder it would be in (the inner folder of a mark that was never made, removed over a connection that broke in that moment), was noted as the failure of an unknown drive. | **No loss; sources left for nothing**: every drive without a journal was doubted, by every job, until the next restart. The drive is now the one of the nearest folder that exists. | `second_mount::a_mark_that_fails_is_a_failure_of_its_drive_alone` |
| 62 | A job that a newer Duet had gone on with, and been killed before closing its journal, was taken again by an older one if the later job's journal had a record the older one does not know: the whole journal counted as unreadable, with it the name of the job it goes on with. | **Work done twice**, with "overwrite" over what was changed since. | `journal_lock::a_job_is_not_taken_if_a_journal_that_cannot_be_read_can_go_on_with_it`, `journal::tests::what_a_job_goes_on_with_is_read_from_a_journal_of_a_newer_version` |
| 63 | A new journal was locked only after its folder was flushed, and used without the lock if somebody had opened it meanwhile; and a resume that was given up on kept the job while a flush of it still waited for the drive. | **Records lost** if the other one cut what looked like a torn end (4 of 28 runs of a test); the job was refused as in use until the drive answered. (Review.) | `journal::tests::a_new_journal_that_somebody_looks_into_is_waited_for`, `journal_lock::opening_a_journal_beside_its_writer_loses_no_record`, `journal_lock::a_resume_given_up_at_a_drive_that_hangs_does_not_hold_the_job`, `journal::tests::a_note_after_a_resume_was_given_up_does_not_hold_the_job` |
| 64 | A new journal was written to although another program had put something into it between its making and its lock. | **Journal unreadable** (the first record stuck to half a line), so that an interruption of the job could not be resumed. The job now takes the next number. (Audit.) | `journal::tests::a_new_journal_that_is_not_empty_any_more_is_left` |
| 65 | A buffered copy whose flush was answered with "disk full" although it had got its scratch name stayed, whole, while the job waited for room, and went only when the user answered. | No loss; the disk stayed fuller by that file. | `executor::tests::no_staged_copy_fills_the_disk_while_the_job_waits_for_room` |
| 66 | A folder selected with others was to be moved into itself: the job moved the others and then failed; a copy put a copy of the folder inside it. | No loss; half a job done. The planners refuse all of it, comparing what the paths name (`crate::destination`). | `destinations::a_folder_is_not_carried_into_itself`, `destinations::a_folder_is_not_carried_into_itself_by_another_spelling`, `destinations::a_folder_is_not_carried_into_itself_through_another_mount` |
| 67 | A copy below a file (`afile/sub`) ended "completed (with skips)", each file skipped because a scratch file "already exists". | **A copy that was never made did not count as a failure.** Refused when it is planned; if the folder becomes a file later, each item fails and names it. | `destinations::nothing_is_carried_below_a_file`, `destinations::a_destination_that_becomes_a_file_is_a_failure`, `destinations::what_was_to_go_into_a_folder_that_was_skipped_is_skipped` |
| 68 | The new name given for a copy that met a file was taken as well: the item failed. | No loss (for what it had staged: #60). The user is asked again, about that name; what is staged is removed if the item fails. | `destinations::a_new_name_that_is_taken_as_well_is_asked_about`, `destinations::a_job_killed_when_it_asks_again_is_resumed_without_loss` |
| 69 | A copy into a folder that was not there failed once per file ("openat(root): No such file or directory"). | No loss. The folders are made by the first steps of the job (`Plan::makes_first`), which is anchored and confined to the nearest folder that is there; if one cannot be made, that is the only error and nothing else is tried. No new step kind: the `CreateDir` rows hold, and the flush of a copy includes the folders made above it. | `destinations::a_destination_that_is_not_there_is_made`, `destinations::a_destination_that_cannot_be_made_is_one_error`, `destinations::what_is_where_a_destination_is_to_be_made_stays`, `destinations::a_job_killed_while_it_makes_its_destination_is_resumed` |
| 70 | F5/F6 with one file and a path that is not there made a folder of that name (since #69; an error before). | No loss. The last part is the file's new name (`Target::typed`). No new step kind or record: the name is in the `dest` of the ordinary `Rename`, `CopyFile` or `Symlink`, so a resume and a re-run have it. A file of that name is an ordinary conflict; the source itself (other spelling, hard link, linked folder) is refused, but for a rename in other case where case does not count: that is planned as `Overwrite`, only if one of the two names is listed in the folder, and so replaces nothing else. | `new_name::one_file_gets_the_name_that_was_typed`, `new_name::a_file_of_the_new_name_is_a_conflict`, `new_name::the_file_itself_and_what_cannot_be_are_refused`, `new_name::a_name_in_other_case_can_be_another_file`, `new_name::a_job_with_a_new_name_is_resumed`, `new_name::a_new_name_is_kept_by_a_re_run` |
| 71 | The same as #33 while the drive stays: a file was in the place of the counterpart and stayed, or the destination was not writable. And a re-run of a removal that had failed waited for nothing. | **The empty folder existed nowhere any more**, in the first case without an error. Its removal now depends on the `CreateDir` of its counterpart (a folder that was there already counts as made), and a re-run makes that again before it removes anything. | `destinations::what_was_to_go_into_a_folder_that_was_skipped_is_skipped`, `destinations::an_empty_folder_goes_only_once_there_is_another`, `destinations::a_resumed_move_removes_no_empty_folder_that_was_not_made` |
| 72 | A job killed while it was to copy below a file (#67's skip) could be neither resumed nor discarded: the search for its partials was refused there. | No loss; the job was offered for ever. Below a file there is nothing to clear up. | `destinations::a_resumed_move_removes_no_empty_folder_that_was_not_made` |
| 73 | A destination folder that was made, filled and then not confirmed to be on disk was taken for one that could not be made: a re-run, and a resume, did the whole job again. | **Data loss with "overwrite", if there was another file at an old name by then:** it replaced the one that had been moved. Never released (safety audit). The report says whether the folder could not be made (`JobReport::no_destination`), and a resume takes in only steps without a completion that says they were done; otherwise only the folder's own step is run again. No new journal record. | `destinations::what_was_moved_into_an_unconfirmed_destination_is_not_moved_again` |
| 74 | A destination that was gone when the job was planned was made again (since #69): the empty folder a drive had been mounted on was filled instead of the drive, and a single file got the name of the deleted folder. | No loss; files where nobody looks for them. Never released (safety audit). Only what was typed is made. The folder the dialog or a paste started from has to be there and be the one the panel listed: device, time of birth, and number where that is certain (`Target::starting_from`). | `destinations::a_destination_that_was_deleted_is_not_made_again`, `destinations::a_destination_on_a_drive_that_was_taken_out_is_not_made`, `workspace::tests::gone_destination` in `duet-ui` |
| 75 | The destination was looked at when planning began and recorded, as the folder the job is confined to, when it ended: a drive taken out or a folder replaced in between (minutes, for a big tree) was recorded as if it had been meant. | No loss; files in the empty folder below the drive, or in the new folder. Never released (safety audit). What was recorded is compared with what was looked at: device, mount, number where that is certain, time of birth (`Destination::confirm`); after that the guard of the job (`Plan::roots`) refuses. | `while_planned::a_folder_replaced_while_the_job_is_planned_is_not_filled`, `while_planned::a_drive_taken_out_while_the_job_is_planned_is_not_replaced` |
| 76 | "Overwrite" with a hard link or a symlink removed what was there and then made the link. | **Data loss** if the link could not be made: on a drive that had failed or was full, every old entry a link was to replace went, one after the other, with nothing in its place. (Safety audit.) | `drives::files_that_links_cannot_replace_stay`, `same_name::what_another_program_puts_in_the_place_of_a_link_is_treated_as_for_a_copy`, `same_name::every_failure_of_a_links_swap_keeps_what_it_took_out` |
| 77 | A scratch name was the whole name with some 45 bytes before it. | No loss: an entry with a name of more than about 205 bytes could not be copied. The name is cut now. | `executor::tests::an_entry_with_the_longest_name_is_replaced` |
| 78 | After a failed flush a job went on replacing files on that drive, and each new copy was then taken away again as not confirmed (`CopyFile` 6b). | **Data loss** on FAT, exFAT, NTFS, FUSE and network drives: one failed flush cost every older file that was still to be replaced, 40 of 40 in the audit. (The sources stayed.) | `drives::after_a_failed_flush_nothing_more_is_replaced`, `drives::a_window_whose_content_was_not_flushed_replaces_nothing`, `drives::a_later_job_replaces_nothing_until_the_drive_is_mounted_again`, `drives::a_file_stays_where_a_folder_should_go_after_a_failed_write`, `privileged::dm_flakey_a_stick_that_fails_writes_costs_no_file_that_was_still_to_be_replaced` |
| 79 | A copy somebody made of a journal (`1 (copy).journal`) was read as a job of its own. | Job 1 was offered twice, and could be resumed or discarded again after it was closed. | `journal::tests::a_copy_of_a_journal_is_no_journal` |
| 80 | A plain copy replaced up to a whole window of files (4096) before the flush of their names answered; so did the links of a copy, a move's symbolic links, and folders in the place of files. | **Data loss** on the drives of 78: one failed flush of the folder cost every older file of that window. (The sources stayed.) | `drives::after_a_failed_flush_nothing_more_is_replaced`, `drives::new_files_between_those_that_replace_one_change_nothing`, `drives::a_failed_flush_costs_one_file_that_a_folder_replaced`, `drives::a_cancel_or_pause_does_not_wait_for_everything_that_is_staged`, `drives::a_job_killed_while_a_group_is_flushed_is_gone_on_with`, `groups::tests` |
| 81 | Two flushes of one drive at the same time (the window of a job's groups beside its own, those of two jobs, or two files of a move) hid a failed write from each other: the kernel tells only one of them. | **Data loss when the originals are deleted by hand**: on `ntfs3`, up to 28 new files of a copy whose drive failed were reported as done and were empty or missing after it was mounted again (9 of 72 rounds in one run, 20 of 72 in another). Now one window flushes such a drive at a time in the whole process (`drives::flush_turn`), and nothing on it is called durable if a write to it was noted as failed since its copy began (`drives::failed_since`), whatever its own flush said. Drives with a journal that is certain are as before. No new journal record: such a copy fails like one whose own flush did. | `durability::tests::windows_on_one_drive_do_not_hide_a_failed_write_from_each_other`, `drives::a_failed_write_another_job_was_told_of_counts_for_a_copy_under_way`, `drives::a_link_that_replaced_a_file_is_not_believed_after_a_failed_write_either`; `ntfs3` and exFAT on a device that fails in a virtual machine, by hand |
| 82 | A copy out of an archive into the folder the archive is in could replace the archive by one of its own members, or one of the archives around it. (Found while the planner for it was written; nothing calls that yet.) | **Data loss** with "overwrite": everything that was not copied yet would be gone. The plan is refused (`PlannerError::OverItsArchive`), also where the destination is another hard link of the archive, written in other case, or below a symlink. Known by its number, or by name and folder where the drive has no numbers. What is moved there after planning the executor refuses to replace (`executor/its_archive.rs`), asked under the replace's turn, by the number the plan has of it; where that cannot be told nothing is replaced. | `duet-archive` `run_copy::data_safety_the_archive_itself_is_never_replaced`, `plan_copy::data_safety_an_archive_is_never_replaced_by_its_own_member`, `plan_copy::data_safety_an_archive_around_it_is_not_replaced_either`, `plan_copy::data_safety_on_a_drive_that_ignores_case_the_archive_is_known_all_the_same` |
| 83 | A symlink out of an archive was made although it led out of the copy: the planner followed the links on its way as the archive has them, but another entry had that name in other case, or the destination had a folder there. (Found by the audit of the planner; nothing calls that yet.) | A hostile archive could have a program write to, or read, a file beside the copy through a link that looks like part of it. No link is followed any more: one is made only if its text alone keeps it within what is copied. (A link the *user* has at the destination is not looked at: one of the archive's can lead to its name, and so on to wherever that leads. Nothing is written through either.) | `duet-archive` `plan_copy::data_safety_what_a_link_goes_through_is_not_relied_on`, `plan_copy::data_safety_no_link_that_is_made_leads_out`, `plan_copy::data_safety_a_folder_of_the_archive_does_not_go_through_a_link` |
| 84 | A drive that takes what is written and says only when that same open file is closed that it could not keep it (sshfs, NFS, other FUSE drivers) was not heard: the copy's descriptor was dropped, and every flush went through another one, which said that all is well. | **Data loss**: a copy, also one over a file, was reported as done and was wrong, with every durability setting; a move to such a drive removed its source. Now every written file is closed by `duet_vfs::local::close_written`, before it is published, and an error there is one of a flush: the staged file is removed, nothing is published, no source removed, the drive counts as failed. So are the files Duet keeps in its cache folder while an archive is open and reads back: they are asked about before they are read (`ScratchFile::kept`, `SpillArea::spill`), since a `tar` has no checksums. `EINTR` too: the descriptor is gone then and the answer is not known. The flush of that same descriptor is asked once (`flush_written`; `File::sync_all` asks again after `EINTR`, and a driver that tells once then says that all is well), and on FUSE and network drives also after a copy the kernel made and for a buffered copy that is flushed later, since a driver may tell only there. (Not covered: a mount that has a write cache of its own and uploads later, and a driver that tells once, while a program is started, `late_errors::a_program_started_meanwhile_is_told_instead`: `known_issues.md`.) | `late_errors::data_safety_what_fails_only_at_the_close_is_not_published` with the answer simulated, `late_errors::on_the_given_drive` on a libfuse driver (`scripts/data-safety-fuse.sh late late-close late-range late-fsync late-once`), `duet-vfs` `local::close::tests::what_was_not_kept_is_not_published`, `local::rw::tests::a_commit_that_is_flushed_later_hears_what_only_it_is_told`, `drives::watched::tests::a_copy_the_drive_did_not_keep_is_a_lost_write`, `duet-vfs` `mount::spill::tests::data_safety_a_copy_the_drive_did_not_keep_is_not_served`, `mount::scratch::tests::data_safety_what_the_drive_did_not_keep_is_not_read_back`, `duet-archive` `tar::data_safety_what_the_cache_did_not_keep_is_read_from_the_archive`, `run_copy::data_safety_a_copy_the_drive_did_not_keep_is_not_published` |
| 86 | A permanent delete of a folder went on into whatever was mounted inside it. So did deleting such a folder from the trash, and a move to another drive took everything off the mounted one. | **Data loss, no crash needed:** the mounted drive was empty, and then the folder could not be removed ("Device or resource busy"). The same for a bind mount, whose device number does not differ. Now the planner refuses the whole selection and names the drive (`PlannerError::MountedInside`); the walk looks once more before its first removal, and compares the mount id of every folder it opened with its first one's, so that a drive mounted meanwhile, or before a resume, is not touched (`CrossMount`, for that item). If the kernel cannot be asked what is mounted, nothing is removed at all: a move to another drive has no second check. A folder on its way to the trash is looked at again just before its rename, also after a resume: the rename would take the drive along. | `mounted_inside::*`, `privileged::loop_a_drive_mounted_inside_a_folder_is_not_emptied_with_it`, `privileged::dm_flakey_btrfs_subvolumes_are_deleted_as_before` |
| 87 | A step that panicked took the task of its job with it: `execute` never said `Finished`. | No loss: the other copies went on on their own, nothing gated on them ran. But the queue said "running" until Duet was closed, its slot was taken for good, and the job could be neither cancelled nor gone on with. Found with a conflict resolver that panics. See "A step that panics". | `panics::data_safety_a_question_nobody_can_answer_ends_the_job_and_the_next_one_runs` |
| 88 | A permanent delete had only paths: resumed, or run again after a panic (also one the user had cancelled), it took whatever had the names by then. The same for emptying the trash. | **Data loss when something new was saved under an old name:** after a crash the next start offered the job, and folders made since went. Now an interrupted one deletes nothing more ("Remove"). | `left_deletes::*` |
| 89 | A resume read from the message of a `Completion` (“not attempted: …”) that nothing had been done for the step. An older Duet wrote that of steps it had tried, too. | **Data loss when such a journal was gone on with:** an edit of the copy was overwritten. Now only `Completion::not_tried` says so; a journal without it counts the step as tried. | `panics::data_safety_a_step_not_attempted_counts_as_never_reached` |
| 90 | A panic in a write to a drive, or in a copy the backend makes, did not count as a write that failed, as one in a flush does. | **Data loss on a drive without a journal that fails just then:** the re-run of the move removed the sources. Now the drive is on record before the panic goes on. | `drives::a_write_that_panics_counts_as_one_that_failed` |
| 91 | A record sent to the journal's thread while that panicked stayed in the channel, with the sender of its answer. | The job waited for ever and took no cancel; nothing was lost, and the next start offered it. Now the end of the thread is an answer as well. The question to the user in a conflict had the same gap when its window closed. | `executor::tests::a_message_the_journal_never_reads_is_not_waited_for`, `conflict_dialog::tests::resolve_does_not_wait_for_a_question_nobody_will_read` |
| 92 | The check just before a step let it go on in a stopped job whose plan has no device anchors. | A step that had passed the check at its start could still act after another one had panicked. | `anchor::tests::a_stopped_job_without_anchors_takes_no_step` |
| 93 | A copy's report did not name the files it had finished on a drive without a journal that then failed. | **Data loss when the originals are deleted by hand:** on `ntfs3` files reported as done were missing after the next mount (`two_jobs::dm_error_two_jobs_on_an_ntfs_drive_that_goes_say_what_is_damaged`, now and then in CI); the driver loses them by itself. Now they are named in question (`JobReport::in_question`) and the report asks to compare them. | `drives::what_a_job_had_finished_when_its_drive_failed_is_in_question`, `drives::what_a_job_finishes_on_a_drive_that_had_failed_is_in_question`, `two_jobs::*` |
| 94 | The steps of a delete, and of a move within one drive, had only paths, also in the first run: a job that waited in the queue or for a drive took another file that had the name by then. | **Data loss when a file was saved again, or replaced, while its deletion waited.** Now each item is compared with the one chosen just before it goes ("Remove"). | `left_deletes::*` |
| 95 | A restore from the trash, killed after it had removed the `.trashinfo` and before that was on record, removed the one of the next item trashed under that name. | That item stayed in the trash, but could not be listed or restored any more. | `left_deletes::data_safety_a_restore_takes_no_other_items_note` |
| 96 | An interrupted delete from before `Plan::roots`, of an item in the top folder of a drive: with the drive away, the item counted as deleted. | It was not named; nothing was lost. | `left_deletes::an_interrupted_delete_says_what_it_cannot_tell` |
| 97 | A restore from the trash compared only the `.trashinfo`, not the item, and that only afterwards. | **Data loss with “overwrite”:** the entry was restored by another program and its name used for another item while the job waited: that one replaced the user's file at home. | `chosen_items::data_safety_a_waiting_restore_brings_back_no_other_item` |
| 98 | The trash dialog planned each entry when its turn came, from a list that could be minutes old. | What had got the entry's name since was deleted for good, or restored to the wrong place. | `chosen_items::data_safety_an_entry_that_was_replaced_since_it_was_listed_stays` |
| 99 | Where a drive keeps no times of birth, a file or folder in the place of the chosen one passed for it: always for folders, for files within 10 s and in a re-run. | **Data loss when it was replaced meanwhile.** Now all that is known has to be as it was. | `chosen_items::data_safety_without_births_what_is_not_as_it_was_stays`, `chosen_items::data_safety_a_birth_on_one_side_only_is_another_item` |
| 100 | A chosen file in a chosen folder was replaced: it was reported as left alone, and then went with the folder. | **Data loss, and a report that said otherwise.** | `chosen_items::data_safety_what_is_left_alone_is_not_taken_with_its_folder` |
| 101 | A chosen file in a chosen folder could not be compared or removed, or was not found by its path any more: the folder then went with it in it. | A file that the job had just reported as failed was deleted, whatever it was by then. | `chosen_items::data_safety_what_failed_is_not_taken_with_its_folder`, `chosen_items::data_safety_a_folder_stays_with_what_was_not_found_in_it` |
| 102 | A move to the trash that was killed after a chosen link had gone did not know any more what had been chosen through it. | The resumed job moved the real folder to the trash with a file in it that it had left alone before. | `chosen_items::data_safety_a_resumed_trashing_knows_what_was_chosen_through_a_link` |

### What recovery does with a row's journal state

The rows say what recovery *must* infer;
`duet_ops::Interrupted::prepare_resume` is
where it now does:

- **"Recovery infers success" / "treats as done"** (the after-effect
  rows): the step's effect is looked for on disk -- the copy by content,
  the rename by its entry being at the destination and not the source,
  the link by inode, the symlink and the trash sidecar by exact content,
  the removal by absence -- and a step found done is left out of the
  resumed plan. `CreateDir`, `SetMeta`, `Verify` and `Skip` are simply
  redone.
- **The remaining work is not just the dangling intents.** A job killed
  at file 300 of 10 000 has a window of dangling intents and thousands
  of steps with no record. Both are resumed -- and so are the steps
  that had failed or been skipped before the kill, whose report died
  with the process.
- **A dependency with a `Completion` is not a dependency that
  succeeded.** A step gated on one the journal records as `Failed` or
  `Skipped` drags that step back into the resumed plan, so the gate is
  re-evaluated instead of cleared. (And inside a run, a gated step
  proceeds only if its prerequisite `Succeeded` -- not merely "did not
  fail". A step held back because its prerequisite was *skipped* is
  journaled as skipped but not listed in the job's report: one skipped
  file is one skip.)
- **Nothing is decided while a folder of the job is away.** Before anything
  is touched, each folder the job writes into, and at least one its sources
  are in, has to be there and be the one recorded when the job was planned
  (`Plan::roots`), and a drive that was mounted has to be mounted. If not,
  `prepare_resume` returns `ResumeError::Away` and the journal stays open.
  Device numbers change across a reboot or a re-plug; a folder with another
  one counts as the same only with the same inode number *and* the same
  time of birth (`JobRoot::born`), which no program can set. Where that is
  not known (a journal from before the field, a filesystem without birth
  times, the root folder of a FAT drive) the resume is refused. For a
  folder that was on FAT or exFAT when the job was planned (recorded then:
  `RootMount::lent`) that is for good once the drive was taken out
  (`ResumeError::NeverAgain`), whatever is in its place now, and also if
  nothing is; any other folder may just be on a drive that is away. While
  the recorded mount exists (`statmount`, Linux 6.8 and later) the folder
  may only not be found, because the mount was moved or covered or a folder
  on the way renamed: that is "away". Before Linux 6.8 any mounted drive
  with the recorded device number counts as that mount, although the next
  drive gets the number of the one before. So it is if only one of several missing folders is lost. A
  discard is not held up by either: it touches nothing in such a folder, or
  in one that is not there, and names the partial that may be left
  (`Discarded::partials`), also if the drive goes in the middle of it. One
  that was withdrawn (`CopyFile` 6b) can be another program's file: it is
  named among those to look at (`Discarded::left`). A drive that answers
  with an error instead (its FUSE driver died, say) does hold it up: the
  job stays in the list, and the drive is noted as failed.
- **Resuming replaces nothing that is there when it looks.** A step the
  journal has a record of is run again only when nothing is at its
  destination, or exactly what the step makes. Anything else stays, and so does the source, whatever the job's
  conflict policy: the step becomes a `Skip` whose reason is in the job's
  report. That policy was an answer about what was there when the job was
  started, and a resume cannot tell that from what was changed since. So
  an "overwrite" copy caught before its `rename(2)` (`CopyFile` rows 2-4b,
  `Reflink` 2-4) is reported, not finished; steps without a record go by
  the policy as before. Nor can it tell a damaged copy of its own, which a
  pulled-out FAT stick can leave under a final name, empty or not, from
  somebody's work: both files are kept and the reason says so. What
  appears between that look and the step itself is not replaced by a copy
  or a rename (they run with the policy "skip"); a hard link or a symlink
  has no policy of its own and goes by the job's, so under "overwrite" it
  still replaces a file put there in that moment.
- **A pending removal is compared with what it stands on**: the very entry
  to be removed with the copy, the hard link or the symlink at the
  destination, by content or link text. A hard link still to be made, or
  made again because it is gone, is compared through the copy it will be a
  name of. When one of the two cannot be read, both stay, and the reason
  says that they could not be compared.
- **Orphaned partials are removed by a resume**, not only by a discard:
  the resumed copy stages through a fresh name.

### Power loss is a different threat

Everything above is about `SIGKILL`: the process dies, the page cache
does not. Power loss also discards what was never flushed. What holds
there:

- **The journal** is fsync'd before any step acts on it, and its reader
  tolerates a torn tail (see "Batching" above).
- **A cross-device move never unlinks a source before its copy is
  durable.** Every copy in a plan that removes sources on the strength of
  copies is `fsync`'d before it is published, and its directory
  `fsync`'d after (`FileSystem::sync`), whatever the plan's durability
  setting says. The accelerated copy path used to leave the destination
  in the page cache, so a move could delete the source of a file that
  existed nowhere on stable storage.

  The evidence a removal waits for (`durability::settle`,
  `FileSystem::sync_published`; copies, hard links and symlinks alike),
  in this order:

  1. the content, `fsync`'d under its partial name, before the rename;
  2. the names of the job's destination folder and of every folder from
     there down to the file, each in the folder it is in. That one is
     `fsync`'d once per run for all the folders in it, and files going
     elsewhere do not wait for it; if it fails, everything below it fails
     for the rest of the run;
  3. where an entry is more than a name (FAT, exFAT, anything
     `local::probe` does not know), the file `fsync`'d again under its
     final name;
  4. the folder it is in, `fsync`'d -- after a `syncfs`, unless the
     filesystem is one whose folder `fsync` is known to write all that was
     changed in the folder (ext4, btrfs, XFS, F2FS, tmpfs, exFAT). On FAT it
     leaves entries behind, on the kernel's `ntfs3` every symlink, so
     nothing is taken for granted of the rest (`local::settle::flush`; the
     same for the folders of 2);
  5. **that the filesystem still commits** (`FileSystem::confirm_flushed`).
     An `fsync` reports a failed commit once. The next one, for a rename
     that was in the same transaction, finds nothing to wait for and
     returns 0: seen on `ext4` with Linux 6.6, 6.12 and 6.18. The state
     left behind cannot be missed: a filesystem whose commit failed
     accepts no change until it is mounted again. `LocalFs` asks for one
     (an `O_TMPFILE`, dropped at once and never flushed); accepted, it
     proves that no commit had failed before it. Where there is no such
     state to ask (FAT), where it may be missing (`ext2` and `ext4` look
     alike, with a journal or without), or where a full filesystem has no
     room for the question, the start of the file is read back from the
     device past the page cache: a drive that was pulled out does not
     answer. When only names were flushed, a file the job made durable
     earlier is read, or on `ext2`/`ext4` a block is written. One such file
     per drive is enough, the last one: it shows that the drive is still
     there, not that any other file is whole.

  The removal of an *empty source folder* waits for the same: its
  counterpart `fsync`'d itself, then 2 and 5.

  Any "no" fails the step, and the removal gated on it does not run. A
  resume asks the same (1-5) of a copy or link it finds done, in a plain
  copy too, and of one the journal calls done before it takes the gate off
  a removal; there it reads both files to compare them, so resuming a large
  move takes a while. Where a re-run or a resume lets a source go by a
  `Verify` of an earlier job's copy, that copy's name is flushed (2 to 5)
  before the comparison and its content after it; so are both where the
  removal itself has to compare again. In every case the order is: the copy
  is on disk; then writers are held off the source, where the filesystem can
  do that; then the last look at it and its removal
  (`executor::sources::before_removal`). Nothing is read or flushed while
  writers are held off, because other programs wait. The batched window below asks 5 after each flush.
- **A plain copy is durable before it is reported done** (G3 audit item 7,
  `PlanOptions::durability`, default `Batched`). Its content is flushed
  before the rename, so a file under its final name is never shorter
  than the source; its directory entry is flushed after the rename and
  before the step's `Completion` is queued, so the journal never says
  "copied" about a name a power cut can take away. Batched, the flushes
  are shared: copy tasks park in a per-job window (`crates/duet-ops/src/durability.rs`)
  that is made durable when it reaches 4096 files or 64 MiB, 400 ms
  after its first file, or as soon as every copy still running is
  waiting in it; whatever queued up while a flush ran joins the next one
  whole (group commit).

  Each window is made durable per filesystem in one of two ways. Either
  one `syncfs(2)` -- which makes every directory entry durable -- and
  then each staged file's own check: `fdatasync` on a descriptor the
  copy opened right after writing the file and held since. The check is
  what each file's answer is. `syncfs` alone cannot be trusted for a
  file's content: it reports a writeback error once, to whoever asks
  first, so an earlier window's flush or another program's `sync -f` can
  take the error that belongs to this window's file, and `ext4` and XFS
  mark the failed pages clean, so a later `syncfs` returns 0 over a file
  whose bytes never reached the disk (review finding F1). A file's own
  error, by contrast, is reported to every descriptor open when it
  happened, and the open descriptor keeps the file's in-memory record of
  it from being evicted. Or, when `syncfs` is unavailable or too costly,
  a window-scoped flush: writeback of the window's files is started,
  each is `fdatasync`'d (64 at a time), and each distinct directory
  renamed into is `fsync`'d once, with the folders the job made above it;
  where an entry is more than a name (`FileSystem::entry_is_only_a_name`),
  the renamed files themselves are flushed first. (Flushing a
  folder means `syncfs` first where 4 above says so.) `syncfs` is skipped while the kernel
  holds more unflushed data (`Dirty` + `Writeback`) than eight times the
  window's own bytes or 256 MiB, because it would mostly be writing
  other programs' data; and a `syncfs` that runs past its budget (2 s,
  or the window's bytes at 50 MB/s) is left to finish on its own thread
  while the window goes on with a window-scoped flush, and no second one
  is started on that filesystem -- by this job or any other in the
  process -- until it returns. These mitigate a busy disk; they do not
  bound the wait: on `ext4` (`data=ordered`) an `fdatasync` waits for a
  journal commit, which writes other programs' ordered data too. A
  cancel never waits for any of it; the process's exit does wait for a
  `syncfs` still running, since the kernel lets a process go only once
  every thread has left the kernel. A copy whose backend could not spare
  a descriptor for its check (`LocalFs` keeps at most a quarter of the
  open-file limit, 4096 at most; the application raises the soft limit
  to the hard one at start) is checked by path, and cuts its window so
  the descriptors held by the rest come free.

  A failed flush (`EIO`, `ENOSPC` from writeback) fails every file in
  its group, a failed check that file: each removes its staged file and
  goes through the ordinary error handling -- `ENOSPC` pauses the job
  (unless a write to the drive failed before and it shows room: see "Drives
  a source is not left to")
  and the copies are redone on resume -- and none of them gets a
  `Completion { Succeeded }`. An unrelated program's writeback error on
  the same filesystem that nobody has reported yet can fail a window of
  Duet's this way: safe, but the error then names Duet's files.
  `PerFile` makes each copy durable on its own with an `fsync` of the
  file and of its directory; `None` (`operations.copy_durability =
  "none"`) keeps `cp`'s exposure, by explicit choice.

  `LocalFs` uses `syncfs` only where it is known to mean "durable" and to
  report a failed writeback: Linux 5.8 or newer (older kernels returned
  0 from `syncfs` after a writeback error), on ext2/3/4, btrfs, XFS, F2FS,
  tmpfs, FAT or exFAT -- on the last two followed by an `fsync`, which
  tells the drive to empty its own cache. Elsewhere -- an older kernel,
  NFS, FUSE, NTFS, a remote or archive backend -- it answers "unsupported", decided per filesystem,
  and that filesystem's windows use the window-scoped flush. Rows 4b and
  6a assume a journalling filesystem: on `ext2` (the same `statfs` magic
  as ext3/4, so not told apart) a rename durable by `syncfs` is durable,
  but a power cut between two flushes can leave the filesystem needing
  `fsck`, which no file manager can prevent. The same on FAT, exFAT and NTFS:
  there a published copy and its partial can share their data after a cut, and
  blocks in use can count as free, so that removing the partial, or a new copy,
  destroys a finished file. No text of the program advises either before the
  drive was checked (`drives::DriveCheck`), and a job of today does not wait for
  that (`documentation/known_issues.md`, "a drive that was cut off").

  Links, and folders no file was copied into, have no flush of their own
  in this. A copy or move that ran to its end flushes them before
  `JobFinished` and before it reports
  (`executor::settle_what_no_file_settled`): eight or more with one
  `syncfs` per drive and one question whether that can be believed, within
  the same bounds as a window's; fewer, or where that is not to be had,
  one after the other, each folder they are in once
  (`durability::settle_entries`). One that cannot be flushed is a
  failure in the report, and a second `Completion { Failed }` in the
  journal, which counts instead of the first. A move flushes all the
  symlinks and folders it made the same way before it removes the first
  source of one; the removal of one whose counterpart is not known to be on
  disk is held back like any other whose prerequisite failed. A symlink
  alone is flushed with its folder and, on ext2, ext3 and ext4, a `syncfs`:
  without a journal the folder's flush writes the link's name and not the
  link, and which of them have one cannot be told. A job interrupted before that has its links and folders checked,
  flushed or made again by its resume; a folder with a finished copy in it
  only has to be there still, since that copy was not called done before
  its folders were on disk. The user can cancel any of this but the
  resume's; the job then ends cancelled, with what it made in place and
  nothing vouched for. The resume of a job that ended with the removal of an
  empty source folder begun therefore flushes the folder made for it first,
  or makes it again: that removal is never run with nothing to wait for.

  Only an error of the drive counts against the rest of a run. That an
  entry is gone, or is somebody else's by now (`NotFound`, `Conflict`: a
  program that watches the folder does that), fails its own step, keeps
  its own source, and says nothing about the others.

  A copy that could not be confirmed under its final name is reported as
  failed, by name. On a journalled filesystem it stays: its content was
  flushed first, so what is there is whole. On FAT and exFAT it can be
  unreadable, and on a filesystem Duet does not know that cannot be ruled
  out, so there the step takes it away again (row 6b), and only the file
  it wrote: same inode, size and time as the partial had just before its
  rename, and not at all once another entry was seen there. On a
  drive that is gone that cannot reach the drive; the report then says
  that a damaged file may be left there. A file that turns out to be somebody
  else's once it has the scratch name gets its own name back; if that fails,
  or the copy cannot be removed, the report names the scratch file, which no
  journal record does once the step is finished.

  Such a copy may have replaced a file by then. So once a flush of the run has
  failed, nothing more is replaced on that drive: every replace, by a copy, a
  link, a rename or a folder, asks just before it acts (`executor::not_given_up`)
  and leaves what is there. Not on a drive where an entry is only a name, unless the
  flush of a folder's name above it has failed: another flush can succeed there. (A
  folder no flush of its own has reached is no reason: were its name not on disk,
  the old file would be lost with it as well.) Where an entry is
  more than a name, a write that failed in an earlier job counts too, until the
  drive is mounted again. What was replaced before the failure and not flushed yet
  is not covered. Where an entry is more than a name that is at most eight files,
  or 64 MiB if that is less (a larger file is alone), for each job and drive
  (`crates/duet-ops/src/groups.rs`). A step enters a group just before it replaces
  something, and leaves it when its flush has answered and a failure is
  remembered; the next group begins when all have left. The copies of a group are
  flushed together: they wait with their content in the big window, with their
  name in a small one, 20 ms at most for others. The copies of a move are flushed
  one by one, and links and folders are made one after another, so there it is one
  for each made at once. A crash in between leaves what row 6a says. New files
  still share a flush by the thousand (`documentation/known_issues.md`; what it
  costs: `docs/perf-baseline.md`).

  Not covered: the metadata applied afterwards (`SetMeta`), so a
  timestamp may be missing after a power cut; and a power cut after the
  last step and before `JobFinished` can take a link or an empty folder
  without the job being offered for recovery. No content is lost in
  either (`documentation/known_issues.md`).
