// SPDX-License-Identifier: MIT
//! A memory stick is pulled out in the middle of a move, checked for errors,
//! and the move is taken up again.
//!
//! `dm-flakey` drops whole writes from one moment on. A real cut is worse: of
//! what the drive got since its last flush any part can have reached it, in any
//! order, so that the list of used blocks and the folder that refers to them do
//! not agree. Two files then share blocks, or a file has none. `dm-log-writes`
//! notes every write and flush in the order the drive got them, and the test
//! puts together what can have been on it.
//!
//! One round:
//! 1. A move of [`FILES`] files onto a new stick is killed at a crash point.
//!    What the journal says and which originals are gone is true to that moment.
//!    (Only the stick is logged. With the journal's drive in the same log, each
//!    flush of the journal would count as one of the stick.)
//! 2. The stick is made as it was at its last flush, with a part of the writes
//!    after it ([`Kept`]), and is mounted again.
//! 3. Without the answer nothing may be written to it.
//! 4. It is checked, as a user does it: `fsck.vfat -a -w`, `fsck.exfat -y`.
//! 5. After the answer the job is taken up again, or, where it cannot be (FAT,
//!    exFAT), discarded and what is left moved by a new one.
//! 6. The room that is called free is filled, and the stick mounted once more:
//!    each file is whole at its old place or at its new one.
//!
//! There is no check of NTFS without Windows: `ntfsfix` only clears the mark
//! that asks for one. There the answer is not true, and the drive stays damaged.
//!
//! By default a fixed set of cuts and a few that [`SEED`] chooses. A longer run:
//! `DUET_POWER_CUTS=<rounds for each drive>` and `DUET_POWER_CUT_SEED=<number>`.
//! Which files are under way when Duet is killed is not up to the seed: with
//! `DUET_POWER_CUT_KEEP=<folder>` the images of a round that lost a file are kept.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use duet_ops::{
    CancelToken, ConflictPolicy, JobKind, Plan, PlanOptions, ResumeError, Step, drives_checked,
    plan_copy, plan_move, prepare_resume, unchecked_drives,
};
use duet_vfs::{FileSystem, LocalFs};
use tempfile::TempDir;

use crate::harness::{
    Backend, Child, ChildEnd, ChildSpec, JOB, World, block_on, discard, resume_until_full, run_job,
    vp, write_file,
};
use crate::model::is_partial;
use crate::privileged::{SCRIPT, device, installed, scratch, walked, write_out};

const FILES: usize = 16;
const SIZE_MB: &str = "64";
const SEED: u64 = 1;
const SECTOR: usize = 512;

/// In every sector of a file of the test, and in none of the filesystem.
const TOKEN: &str = "~duet~";

/// A stick whose writes are logged.
struct Logged {
    scratch: TempDir,
    name: String,
    mnt: PathBuf,
}

impl Logged {
    fn new(kind: &str) -> Logged {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let scratch = scratch();
        let count = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("duet-ds-log-{}-{count}", std::process::id());
        let mnt = scratch.path().join("mnt");
        let stick = Logged { scratch, name, mnt };
        let (image, log) = (stick.at("fs.img"), stick.at("log.img"));
        let image = image.to_str().unwrap();
        let mnt = stick.mnt.to_str().unwrap();
        let log = log.to_str().unwrap();
        device(&["log-up", &stick.name, image, log, mnt, SIZE_MB, kind]);
        stick
    }

    fn at(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    fn mark(&self, word: &str) {
        device(&["log-mark", &self.name, word]);
    }

    fn down(&self) {
        let mnt = self.mnt.to_str().unwrap();
        let _ = Command::new("sudo")
            .args(["-n", SCRIPT, "flakey-down", &self.name, mnt])
            .status();
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        // The one that was made from the log, if it is mounted, then this one.
        let mnt = self.mnt.to_str().unwrap();
        let _ = Command::new("sudo")
            .args(["-n", SCRIPT, "loop-down", mnt])
            .status();
        self.down();
    }
}

/// A sector that was written.
struct Written {
    sector: u64,
    content: Vec<u8>,
    /// The flush after which it was certainly there: 0 for one before Duet was
    /// killed, and those after it by number.
    flushed_by: usize,
    /// The write it was a part of.
    request: usize,
}

/// What the stick got, in order.
/// (`drivers/md/dm-log-writes.c`: a header of one sector for the log and for each
/// entry, then its data.)
///
/// A write gets into the log only with the flush after it: what was on its way when
/// Duet was killed stands behind the mark `cut`. With it is what the kernel wrote
/// out from then on, until the stick was unmounted. It can be pulled out at any
/// moment of that, and nothing changes the journal or the originals any more.
fn read_log(log: &Path) -> Vec<Written> {
    const MAGIC: u64 = 0x006a_7366_7773_6872;
    const FLUSH: u64 = 1;
    const FUA: u64 = 2;
    const DISCARD: u64 = 4;
    const MARK: u64 = 8;
    let mut log = std::fs::File::open(log).unwrap();
    let mut header = vec![0; SECTOR];
    log.read_exact(&mut header).unwrap();
    let word = |header: &[u8], at: usize| {
        u64::from_le_bytes(header[at * 8..at * 8 + 8].try_into().unwrap())
    };
    assert_eq!(word(&header, 0), MAGIC, "not a log of dm-log-writes");
    let entries = word(&header, 2);
    let size = u32::from_le_bytes(header[24..28].try_into().unwrap()) as usize;
    log.seek(SeekFrom::Start(size as u64)).unwrap();
    let mut header = vec![0; size];
    let mut written: Vec<Written> = Vec::new();
    let (mut started, mut is_cut) = (false, false);
    // (Until it is known: none.)
    const OPEN: usize = usize::MAX;
    let mut flushes = 0;
    for request in 0..entries as usize {
        log.read_exact(&mut header).unwrap();
        let (first, count) = (word(&header, 0) * (size / SECTOR) as u64, word(&header, 1));
        let (flags, length) = (word(&header, 2), word(&header, 3) as usize);
        let settle = |written: &mut Vec<Written>, by: usize| {
            let open = written.iter_mut().filter(|write| write.flushed_by == OPEN);
            open.for_each(|write| write.flushed_by = by);
        };
        if flags & MARK != 0 {
            match &header[32..32 + length] {
                b"start" => {
                    settle(&mut written, 0);
                    started = true;
                }
                b"cut" => {
                    assert!(started, "no start in the log");
                    is_cut = true;
                }
                // The kernel's own, at the end.
                _ => {}
            }
            continue;
        }
        if flags & FLUSH != 0 {
            flushes += usize::from(is_cut);
            settle(&mut written, flushes);
        }
        if flags & DISCARD != 0 {
            continue;
        }
        let mut data = vec![0; count as usize * size];
        log.read_exact(&mut data).unwrap();
        for (at, content) in data.chunks(SECTOR).enumerate() {
            written.push(Written {
                sector: first + at as u64,
                content: content.to_vec(),
                flushed_by: if flags & FUA != 0 { flushes } else { OPEN },
                request,
            });
        }
    }
    assert!(is_cut, "no cut in the log");
    for write in &mut written {
        write.flushed_by = write.flushed_by.min(flushes + 1);
    }
    written
}

/// Which of the writes between two flushes reached the drive.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kept {
    None,
    All,
    /// In the order they were sent, up to one of them.
    Beginning,
    /// Each sector by chance.
    Some,
    /// All that is in files, and of the filesystem's own each sector by chance.
    FilesAndSome,
}

const EVERY_KEPT: [Kept; 5] = [
    Kept::None,
    Kept::All,
    Kept::Beginning,
    Kept::Some,
    Kept::FilesAndSome,
];

struct Chance(u64);

impl Chance {
    fn new(seed: u64) -> Chance {
        let mut chance = Chance(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..8 {
            chance.below(2);
        }
        chance
    }

    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % limit.max(1)
    }
}

/// Makes `image` what can have been on the stick when it was pulled out, some time
/// after Duet was killed. `is_whole`: a write reaches the drive whole or not at
/// all. Returns how many sectors were open then.
fn pulled_out(
    base: &Path,
    written: &[Written],
    (kept, is_whole): (Kept, bool),
    chance: &mut Chance,
    image: &Path,
) -> usize {
    let mut moments: Vec<usize> = written.iter().map(|write| write.flushed_by).collect();
    moments.retain(|flush| *flush > 0);
    moments.dedup();
    let moment = match moments.len() {
        0 => 1,
        count => moments[chance.below(count)],
    };
    let written = written.iter().filter(|write| write.flushed_by <= moment);
    let is_open = |write: &Written| write.flushed_by == moment;
    let open = written.clone().filter(|write| is_open(write)).count();
    let (until, odds) = (chance.below(open + 1), 1 + chance.below(9));
    let mut of_request = (usize::MAX, false);
    // What is there last counts.
    let mut sectors: BTreeMap<u64, &[u8]> = BTreeMap::new();
    let mut place = 0;
    for write in written {
        let is_there = !is_open(write) || {
            place += 1;
            let mut by_chance = chance.below(10) < odds;
            // A folder that is written in part cannot be read at all on NTFS, and
            // there is nothing here that repairs it.
            if is_whole {
                if of_request.0 != write.request {
                    of_request = (write.request, by_chance);
                }
                by_chance = of_request.1;
            }
            let of_a_file = write
                .content
                .windows(TOKEN.len())
                .any(|at| at == TOKEN.as_bytes());
            match kept {
                Kept::None => false,
                Kept::All => true,
                Kept::Beginning => place <= until,
                Kept::Some => by_chance,
                Kept::FilesAndSome => of_a_file || by_chance,
            }
        };
        if is_there {
            sectors.insert(write.sector, &write.content);
        }
    }
    copy_sparse(base, image);
    let image = std::fs::OpenOptions::new().write(true).open(image).unwrap();
    for (sector, content) in sectors {
        image.write_all_at(content, sector * SECTOR as u64).unwrap();
    }
    open
}

fn copy_sparse(from: &Path, to: &Path) {
    let copied = Command::new("cp")
        .args(["-f", "--sparse=always"])
        .args([from, to])
        .status();
    assert!(copied.unwrap().success());
}

/// What the file `name` has in it.
fn content(name: &str, size: usize) -> Vec<u8> {
    let line = format!("{TOKEN}{name}\n");
    line.bytes().cycle().take(size).collect()
}

fn name(i: usize) -> String {
    format!("f{i:02}.txt")
}

fn wanted(i: usize) -> Vec<u8> {
    content(&name(i), if i.is_multiple_of(2) { 10_000 } else { 3_000 })
}

/// On the stick since long before the job.
fn older(i: usize) -> (String, Vec<u8>) {
    let name = format!("before {i}.txt");
    let content = content(&name, 5_000);
    (name, content)
}

/// A cut to be made.
#[derive(Debug, Clone)]
#[expect(dead_code, reason = "some of it is only told, in messages")]
struct Cut {
    drive: &'static str,
    kind: JobKind,
    /// Where Duet is killed; `None`: when the job is done.
    at: Option<String>,
    kept: Kept,
    /// Files are replaced, not only added.
    replaces: bool,
    seed: u64,
}

/// A move that was interrupted, and the stick as it is after that.
struct Round {
    cut: Cut,
    world: World,
    stick: Logged,
    written: Vec<Written>,
    finished: bool,
}

fn a_job(kind: JobKind, world: &World, dst: &Path) -> Plan {
    let mut files = walked(&world.root.join("src"));
    files.sort();
    let files: Vec<_> = files.iter().map(|file| vp(file)).collect();
    let options = PlanOptions {
        default_conflict: ConflictPolicy::Overwrite,
        ..PlanOptions::default()
    };
    let (fs, dst, cancel) = (&LocalFs, &vp(dst), &CancelToken::new());
    match kind {
        JobKind::Move => block_on(plan_move(fs, &files, dst, options, cancel)),
        _ => block_on(plan_copy(fs, &files, dst, options, cancel)),
    }
    .unwrap()
}

/// The places a cut is made at.
const PLACES: [(JobKind, &str); 10] = [
    // Each file is flushed before its original goes; the others are under way.
    (JobKind::Move, "copy.before_publish@half"),
    (JobKind::Move, "step.after_effect@half"),
    (JobKind::Move, "step.after_effect@last"),
    (JobKind::Move, "step.after_effect@first removal"),
    (JobKind::Move, "step.after_effect@half of the removals"),
    // The job is done.
    (JobKind::Move, ""),
    // Many are flushed at once: they have their final names, or not yet.
    (JobKind::Copy, "copy.awaiting_entry_sync@half"),
    (JobKind::Copy, "copy.awaiting_entry_sync@last"),
    (JobKind::Copy, "copy.awaiting_data_sync@half"),
    // One file at a time, and no flush after that of the last one.
    (JobKind::Move, LAST_REMOVAL),
];

/// The exFAT driver writes out the folders of the whole stick with every flush of
/// any file. That a file was not flushed itself before its original goes shows
/// there only if no other is flushed after it. Nor if the original is younger than
/// two seconds: then the copy is compared with it once more, and flushed again.
const LAST_REMOVAL: &str = "step.after_effect@last removal";

/// The crash point `place` is in this plan; `None`: when the job is done.
fn crash_point(place: &str, plan: &Plan) -> Option<String> {
    let those = |is_one: fn(&Step) -> bool| {
        let steps = plan.steps.iter().enumerate();
        let found = steps.filter(|(_, step)| is_one(step));
        found.map(|(index, _)| index).collect::<Vec<_>>()
    };
    let copies = those(|step| matches!(step, Step::CopyFile { .. }));
    let removals = those(|step| matches!(step, Step::Remove { .. }));
    let (name, which) = place.split_once('@')?;
    let step = match which {
        "half" => copies[copies.len() / 2],
        "last" => copies[copies.len() - 1],
        "first removal" => removals[0],
        "last removal" => removals[removals.len() - 1],
        _ => removals[removals.len() / 2],
    };
    Some(format!("{name}@{step}"))
}

impl Round {
    fn new(drive: &'static str, place: usize, kept: Kept, replaces: bool, seed: u64) -> Round {
        let stick = Logged::new(drive);
        let world = World::new();
        let dst = stick.mnt.join("dst");
        for i in 0..FILES {
            write_file(&world.root.join("src").join(name(i)), &wanted(i));
            if replaces && i % 3 != 0 {
                write_file(&dst.join(name(i)), &content("an old one", 7_000));
            }
        }
        for i in 0..4 {
            let (name, content) = older(i);
            write_file(&dst.join(name), &content);
        }
        write_out(&stick.mnt);
        // That alone does not flush every drive.
        for at in walked(&stick.mnt) {
            std::fs::File::open(at).unwrap().sync_all().unwrap();
        }
        let (kind, place) = PLACES[place];
        if place == LAST_REMOVAL {
            std::thread::sleep(std::time::Duration::from_millis(2100));
        }
        stick.mark("start");
        let plan = a_job(kind, &world, &dst);
        let at = crash_point(place, &plan);
        let spec = ChildSpec {
            plan,
            kind,
            job_id: JOB,
            state_dir: world.state.clone(),
            concurrency: match place {
                LAST_REMOVAL => 1,
                _ => [8, 3, 8, 1][seed as usize % 4],
            },
            backend: Backend::Local,
            linger: false,
        };
        let end = Child::spawn(&world, &spec, at.as_deref()).wait();
        stick.mark("cut");
        stick.down();
        let finished = matches!(end, ChildEnd::Finished(_));
        assert_eq!(finished, at.is_none(), "{drive}: never came to {at:?}");
        let written = read_log(&stick.at("log.img"));
        let cut = Cut {
            drive,
            kind,
            at,
            kept,
            replaces,
            seed,
        };
        Round {
            cut,
            world,
            stick,
            written,
            finished,
        }
    }

    fn dst(&self) -> PathBuf {
        self.stick.mnt.join("dst")
    }

    fn pull_out(&self, chance: &mut Chance) -> usize {
        let (base, image) = (self.stick.at("fs.img.base"), self.stick.at("cut.img"));
        let kept = (self.cut.kept, self.cut.drive == "ntfs3");
        pulled_out(&base, &self.written, kept, chance, &image)
    }

    /// `false`: the driver does not take it.
    fn mount(&self) -> bool {
        let image = self.stick.at("cut.img");
        let mounted = Command::new("sudo")
            .args(["-n", SCRIPT, "fat-again"])
            .args([&image, &self.stick.mnt])
            .arg(self.cut.drive)
            .output();
        mounted.unwrap().status.success()
    }

    fn unmount(&self) {
        device(&["loop-down", self.stick.mnt.to_str().unwrap()]);
        let image = self.stick.at("cut.img");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::fs::read_dir("/sys/block")
            .unwrap()
            .flatten()
            .any(|block| {
                std::fs::read_to_string(block.path().join("loop/backing_file"))
                    .is_ok_and(|file| Path::new(file.trim_end()) == image)
            })
        {
            assert!(std::time::Instant::now() < deadline, "still in use");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The check a user makes of `image`: whether it corrected anything, and what
    /// it said. `None`: there is none.
    fn check(&self, image: &str) -> Option<(bool, String)> {
        let (tool, how): (_, &[&str]) = match self.cut.drive {
            "vfat" => ("fsck.vfat", &["-a", "-w"]),
            "exfat" => ("fsck.exfat", &["-y"]),
            _ => return None,
        };
        let done = Command::new(tool)
            .args(how)
            .arg(self.stick.at(image))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout).into_owned()
            + &String::from_utf8_lossy(&done.stderr);
        // 1: there were errors, and they were corrected.
        let code = done.status.code();
        assert!(
            matches!(code, Some(0 | 1)),
            "{:?}: {code:?} {said}",
            self.cut
        );
        Some((code == Some(1), said))
    }

    /// The cut can damage the job's folder itself.
    fn is_readable(&self) -> bool {
        std::fs::read_dir(self.dst()).is_ok_and(|mut all| all.all(|entry| entry.is_ok()))
    }

    /// Files that are whole at neither place, and older ones that are damaged.
    fn lost(&self) -> Vec<String> {
        let mut lost = Vec::new();
        for i in 0..FILES {
            let is_at = |dir: &Path| std::fs::read(dir.join(name(i))).ok() == Some(wanted(i));
            if !is_at(&self.world.root.join("src")) && !is_at(&self.dst()) {
                lost.push(name(i));
            }
        }
        for i in 0..4 {
            let (name, content) = older(i);
            if std::fs::read(self.dst().join(&name)).ok() != Some(content) {
                lost.push(name);
            }
        }
        lost
    }

    /// The files that are whole under their final names, new ones or old ones.
    fn whole(&self) -> Vec<String> {
        let mut names: Vec<String> = (0..FILES).map(name).collect();
        let mut i = 0;
        names.retain(|name| {
            i += 1;
            let there = std::fs::read(self.dst().join(name));
            there.is_ok_and(|there| there == wanted(i - 1) || there == content("an old one", 7_000))
        });
        names
    }

    /// Whether the check put a finished file under a name of its own: of two
    /// entries with one name it renames the later, new one.
    fn is_one_renamed(&self) -> bool {
        let found = walked(&self.dst()).into_iter();
        let mut found = found.filter(|at| at.extension().is_some_and(|ext| ext == "CHK"));
        found.any(|at| {
            let there = std::fs::read(at).unwrap_or_default();
            (0..FILES).any(|i| there == wanted(i))
        })
    }

    /// For whoever looks into a loss: the stick before the job and after the cut.
    fn keep(&self) {
        let Some(to) = std::env::var_os("DUET_POWER_CUT_KEEP") else {
            return;
        };
        let to = PathBuf::from(to).join(format!("{}-{}", self.cut.drive, self.cut.seed));
        std::fs::create_dir_all(&to).unwrap();
        for image in ["fs.img.base", "before.img"] {
            copy_sparse(&self.stick.at(image), &to.join(image));
        }
        eprintln!("kept in {}", to.display());
    }

    fn sources(&self) -> Vec<PathBuf> {
        walked(&self.world.root.join("src"))
    }

    /// Everything on the stick, and how many sectors were written to it since it
    /// was mounted.
    fn on_it(&self) -> (BTreeMap<PathBuf, Option<Vec<u8>>>, u64) {
        let there = walked(&self.stick.mnt).into_iter();
        let there = there.map(|path| {
            let content = std::fs::read(&path).ok();
            (path, content)
        });
        let there = there.collect();
        // Asked how much is free, FAT counts it and notes the number on the drive.
        let counted = Command::new("stat").arg("-f").arg(&self.stick.mnt).output();
        assert!(counted.unwrap().status.success());
        write_out(&self.stick.mnt);
        (there, self.sectors_written())
    }

    fn sectors_written(&self) -> u64 {
        let dev = std::fs::metadata(&self.stick.mnt).unwrap().dev();
        let stat = format!(
            "/sys/dev/block/{}:{}/stat",
            libc::major(dev),
            libc::minor(dev)
        );
        let stat = std::fs::read_to_string(stat).unwrap();
        stat.split_whitespace().nth(6).unwrap().parse().unwrap()
    }

    /// The question is there, and without the answer nothing is written.
    fn assert_nothing_is_written(&self) {
        let cut = &self.cut;
        let (before, sectors) = self.on_it();
        let sources = self.sources();
        let state = &self.world.state;
        let report = self.world.scan(JOB).expect("it was interrupted");
        let plan = &report.plan;
        let asked = block_on(unchecked_drives(&LocalFs, state, cut.kind, plan)).unwrap();
        assert!(!asked.is_empty(), "{cut:?}: no question");
        // FAT and exFAT number their folders anew: that comes first.
        match block_on(prepare_resume(&LocalFs, &report, state)) {
            Err(ResumeError::Unchecked(_)) => {}
            Err(ResumeError::NeverAgain { .. }) if cut.drive != "ntfs3" => {}
            Err(ResumeError::Away { .. }) if !self.is_readable() => {}
            other => panic!("{cut:?}: {other:?}"),
        }
        let discarded = duet_ops::discard_orphaned_partials(&LocalFs, &report, state);
        let discarded = block_on(discarded);
        assert!(discarded.is_ok() || !self.is_readable(), "{discarded:?}");
        write_out(&self.stick.mnt);
        assert_eq!(self.sectors_written(), sectors, "{cut:?}: written to");
        let after = self.on_it().0;
        let mut differ: Vec<&PathBuf> = before.keys().chain(after.keys()).collect();
        differ.retain(|path| before.get(*path) != after.get(*path));
        if cut.drive == "ntfs3" {
            // It does not list every file of a damaged folder each time, although
            // the file is there. (And nothing was written, above.)
            differ.retain(|path| {
                let was = before.get(*path);
                was.is_some_and(|was| std::fs::read(path).ok() != *was)
            });
        }
        assert!(differ.is_empty(), "{cut:?}: changed: {differ:?}");
        assert_eq!(self.sources(), sources, "{cut:?}");
    }

    /// The user says that the drive was checked.
    fn answer(&self) {
        let state = &self.world.state;
        let plan = self.world.scan(JOB).expect("still open").plan;
        let asked = || block_on(unchecked_drives(&LocalFs, state, self.cut.kind, &plan)).unwrap();
        let drives = asked();
        assert!(!drives.is_empty(), "{:?}: no question", self.cut);
        drives_checked(state, &drives).unwrap();
        assert_eq!(asked(), [], "{:?}: asked again", self.cut);
    }

    /// Resumes the job, or, where that is refused for good, discards it, deletes
    /// what is left of it, and moves the rest. `false`: it was refused, on a drive
    /// that nobody has repaired.
    fn go_on(&self) -> bool {
        let report = self.world.scan(JOB).expect("still open");
        let left = self.sources();
        match block_on(prepare_resume(&LocalFs, &report, &self.world.state)) {
            Ok(_) => {
                let resumed = resume_until_full(&self.world, Backend::Local, &report);
                assert_eq!(self.sources(), left, "{:?}: {:?}", self.cut, resumed.report);
            }
            Err(ResumeError::NeverAgain { .. }) => {
                discard(&self.world, Backend::Local, &report);
                self.do_the_rest();
            }
            Err(e) => {
                assert_eq!(self.cut.drive, "ntfs3", "{:?}: {e:?}", self.cut);
                assert_eq!(self.sources(), left, "{:?}: {e:?}", self.cut);
                return false;
            }
        }
        true
    }

    fn do_the_rest(&self) {
        for file in walked(&self.dst()) {
            if is_partial(&file)
                && let Err(e) = std::fs::remove_file(file)
            {
                assert!(self.is_read_only(), "{:?}: {e}", self.cut);
            }
        }
        if self.sources().is_empty() {
            return;
        }
        let plan = a_job(self.cut.kind, &self.world, &self.dst());
        let fs = Backend::Local.fs();
        let report = run_job(fs, &self.world.state, JOB + 50, self.cut.kind, plan, 4);
        if self.is_read_only() {
            return;
        }
        assert!(report.errors.is_empty(), "{:?}: {report:?}", self.cut);
        if self.cut.kind == JobKind::Move {
            assert_eq!(self.sources(), Vec::<PathBuf>::new(), "{:?}", self.cut);
        }
    }

    /// The driver found an error that the check had not (`fsck.vfat` does not look
    /// at what is behind the end of a folder), and lets nobody write any more.
    fn is_read_only(&self) -> bool {
        let made = std::fs::File::create(self.stick.mnt.join("probe"));
        made.is_err_and(|e| e.raw_os_error() == Some(libc::EROFS))
    }

    /// Uses all the room that is called free.
    fn fill(&self) {
        let Ok(mut fill) = std::fs::File::create(self.stick.mnt.join("fill")) else {
            return assert!(self.is_read_only(), "{:?}", self.cut);
        };
        for size in [1 << 16, SECTOR] {
            while fill.write_all(&vec![b'#'; size]).is_ok() {}
        }
        drop(fill);
        write_out(&self.stick.mnt);
    }
}

/// What came of the rounds.
#[derive(Debug, Default)]
struct Told {
    rounds: u32,
    /// Sectors that may or may not have been written, in all rounds.
    open: usize,
    /// By the check.
    corrected: u32,
    /// The check emptied or renamed files that were whole.
    broken_by_the_check: u32,
    /// The driver takes no writes, although the drive was checked.
    read_only: u32,
    /// The job's folder, before the check.
    unreadable: u32,
    /// Without a check.
    not_mounted: u32,
    refused: u32,
    lost: Vec<String>,
    /// Files the job never touched, damaged by the cut alone.
    only_reported: Vec<String>,
}

impl Told {
    fn is_lost(&mut self, round: &Round, when: &str) -> bool {
        let lost = round.lost();
        // `ntfs3` damages a file like that in 2 of 500 cuts, before Duet does
        // anything, and nothing here can repair it. The long run fails for it.
        let is_untouched = |name: &String| name.starts_with("before ");
        let is_by_the_driver = round.cut.drive == "ntfs3"
            && when == AFTER_THE_CUT
            && !round.finished
            && number("DUET_POWER_CUTS").is_none();
        if !lost.is_empty() && is_by_the_driver && lost.iter().all(is_untouched) {
            round.keep();
            let what = format!("{lost:?} {when}: {:?}", round.cut);
            tell_loudly(&what);
            self.only_reported.push(what);
        } else if !lost.is_empty() {
            round.keep();
            self.lost.push(format!("{lost:?} {when}: {:?}", round.cut));
        }
        !lost.is_empty()
    }
}

const AFTER_THE_CUT: &str = "after the cut";

/// Also where the output of a test that passes is not shown.
fn tell_loudly(what: &str) {
    let what = format!("WARNING: the driver lost a file that Duet never touched: {what}");
    eprintln!("{what}");
    if let Some(page) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        let page = std::fs::OpenOptions::new().append(true).open(page);
        let told = page.and_then(|mut page| writeln!(page, "{what}"));
        told.unwrap_or_else(|e| eprintln!("(not on the page of the run: {e})"));
    }
}

fn round(round: &Round, chance: &mut Chance, told: &mut Told) {
    let cut = &round.cut;
    told.rounds += 1;
    told.open += round.pull_out(chance);
    copy_sparse(&round.stick.at("cut.img"), &round.stick.at("before.img"));
    let mut whole = Vec::new();
    let mut is_mounted = round.mount();
    if is_mounted {
        if !round.finished {
            round.assert_nothing_is_written();
        }
        whole = round.whole();
        if !round.is_readable() {
            told.unreadable += 1;
            if cut.drive == "ntfs3" {
                // Only Windows can tell what is left of it.
                return;
            }
        } else if cut.drive == "ntfs3" && told.is_lost(round, AFTER_THE_CUT) {
            return;
        }
        round.unmount();
    }
    if round.finished {
        // Nobody is told to check anything then, so nobody does.
        assert!(round.mount(), "{cut:?}: not mounted");
        if told.is_lost(round, "after a cut at the end") {
            return;
        }
    } else if let Some((corrected, said)) = round.check("cut.img") {
        told.corrected += u32::from(corrected);
        assert!(
            round.mount(),
            "{cut:?}: not mounted after the check: {said}"
        );
        let still = round.whole();
        let is_gone = whole.iter().any(|name| !still.contains(name));
        told.broken_by_the_check += u32::from(is_gone || round.is_one_renamed());
        if told.is_lost(round, "after the check") {
            eprintln!("the check said: {said}");
            return;
        }
    } else {
        is_mounted = is_mounted && round.mount();
        if !is_mounted {
            told.not_mounted += 1;
            return;
        }
    }
    if round.finished {
        round.do_the_rest();
    } else {
        round.answer();
        told.refused += u32::from(!round.go_on());
    }
    told.read_only += u32::from(round.is_read_only());
    if cut.drive != "ntfs3" {
        round.fill();
    }
    round.unmount();
    assert!(round.mount(), "{cut:?}: not mounted at the end");
    if !told.is_lost(round, "at the end") {
        round.unmount();
    }
}

fn number(variable: &str) -> Option<u64> {
    let value = std::env::var(variable).ok()?;
    Some(
        value
            .parse()
            .unwrap_or_else(|_| panic!("{variable}={value} is not a number")),
    )
}

/// Whether the case can run; if not, it says why.
fn can_run(tools: &[&str]) -> bool {
    if let Some(tool) = tools.iter().find(|tool| !installed(tool)) {
        eprintln!("skipped: {tool} is not installed");
        return false;
    }
    let there = Command::new("sudo")
        .args(["-n", SCRIPT, "log-there"])
        .output();
    let there = there.expect("run sudo");
    let said = String::from_utf8_lossy(&there.stderr);
    if !there.status.success() {
        assert!(said.contains("dm-log-writes"), "the script failed: {said}");
        eprintln!("skipped: {said}");
    }
    there.status.success()
}

fn cut_checked_and_gone_on(drive: &'static str, tools: &[&str]) {
    if !can_run(tools) {
        return;
    }
    let seed = number("DUET_POWER_CUT_SEED").unwrap_or(SEED);
    let mut told = Told::default();
    let mut one = |place: usize, kept: Kept, seed: u64| {
        let made = Round::new(drive, place, kept, seed.is_multiple_of(2), seed);
        round(&made, &mut Chance::new(seed), &mut told);
    };
    match number("DUET_POWER_CUTS") {
        Some(rounds) => {
            for seed in seed..seed + rounds {
                let mut chance = Chance::new(!seed);
                one(
                    chance.below(PLACES.len()),
                    EVERY_KEPT[chance.below(5)],
                    seed,
                );
            }
        }
        None => {
            // Every place, with nothing that was not flushed and with a part.
            for place in 0..PLACES.len() {
                one(place, Kept::None, place as u64);
                one(place, EVERY_KEPT[1 + place % 4], seed + place as u64);
            }
        }
    }
    eprintln!("{drive}, seed {seed}: {told:?}");
    assert!(told.open > 0, "the premise: nothing was on its way");
    assert!(told.lost.is_empty(), "files lost: {:#?}", told.lost);
}

/// Whether the check says that it does this to a file under its final name.
fn breaks_a_finished_file(said: &str) -> bool {
    let lines: Vec<&str> = said.lines().map(str::trim).collect();
    let is_emptied = |two: &[&str]| two[0].starts_with("/dst/f") && two[1] == "share clusters.";
    let is_renamed = |line: &&str| line.contains("filename is duplicated");
    lines.windows(2).any(is_emptied) || lines.iter().any(is_renamed)
}

/// The check empties a file that was finished: of two that share blocks
/// `fsck.vfat` keeps the first one, and that can be the partial one. `fsck.exfat`
/// renames it, if the entry of the one it replaced is still there. So a drive that
/// was checked is no evidence that its files are whole. Chance finds such a cut:
/// the check can be tried on an image that nobody has mounted.
fn emptied_by_the_check(drive: &'static str, tools: &[&str]) {
    if !can_run(tools) {
        return;
    }
    let mut told = Told::default();
    for turn in 0..12 {
        // (Moves and copies in turn, eight files at once.)
        let place = [0, 7, 6][turn % 3];
        let seed = 4 * turn as u64;
        let mut made = Round::new(drive, place, Kept::Some, true, seed);
        let harms = |seed: &u64| {
            made.pull_out(&mut Chance::new(*seed));
            let (_, said) = made.check("cut.img").expect("there is a check");
            breaks_a_finished_file(&said)
        };
        let Some(seed) = (1..60).find(harms) else {
            continue;
        };
        made.cut.seed = seed;
        round(&made, &mut Chance::new(seed), &mut told);
        assert!(told.lost.is_empty(), "files lost: {:#?}", told.lost);
        if told.broken_by_the_check > 0 {
            eprintln!("{drive}: {told:?}");
            return;
        }
    }
    // What `fsck.exfat` does differs from version to version.
    assert_eq!(
        drive, "exfat",
        "the premise: no finished file was broken: {told:?}"
    );
    eprintln!("not tested: this fsck.exfat broke no finished file: {told:?}");
}

/// What [`FileSystem::flush_drive`] promises, and `syncfs` alone does not everywhere:
/// also the drive's own cache is empty when it returns.
#[test]
#[ignore = "needs root (loop device / dm-log-writes): run by CI's data-safety (privileged) job"]
fn a_flush_of_the_drive_leaves_nothing_on_its_way() {
    for (drive, tool) in [
        ("vfat", "mkfs.vfat"),
        ("exfat", "mkfs.exfat"),
        ("ntfs3", "mkfs.ntfs"),
    ] {
        if !can_run(&[tool]) {
            continue;
        }
        let stick = Logged::new(drive);
        stick.mark("start");
        for i in 0..FILES {
            write_file(&stick.mnt.join("dst").join(name(i)), &wanted(i));
        }
        block_on(LocalFs.flush_drive(&vp(&stick.mnt))).unwrap();
        stick.mark("cut");
        stick.down();
        let is_of_a_file = |write: &&Written| {
            let mut at = write.content.windows(TOKEN.len());
            at.any(|at| at == TOKEN.as_bytes())
        };
        let written = read_log(&stick.at("log.img"));
        let of_files: Vec<&Written> = written.iter().filter(is_of_a_file).collect();
        assert!(of_files.len() > FILES, "{drive}: not in the log");
        let open = of_files.iter().filter(|write| write.flushed_by > 0);
        assert_eq!(open.count(), 0, "{drive}: sectors not flushed");
    }
}

#[test]
#[ignore = "needs root (loop device / dm-log-writes): run by CI's data-safety (privileged) job"]
fn vfat_a_finished_file_that_the_check_empties_is_not_lost() {
    emptied_by_the_check("vfat", &["mkfs.vfat", "fsck.vfat"]);
}

#[test]
#[ignore = "needs root (loop device / dm-log-writes): run by CI's data-safety (privileged) job"]
fn exfat_a_finished_file_that_the_check_renames_is_not_lost() {
    emptied_by_the_check("exfat", &["mkfs.exfat", "fsck.exfat"]);
}

#[test]
#[ignore = "needs root (loop device / dm-log-writes): run by CI's data-safety (privileged) job"]
fn vfat_a_stick_pulled_out_checked_and_gone_on_with_loses_no_file() {
    cut_checked_and_gone_on("vfat", &["mkfs.vfat", "fsck.vfat"]);
}

#[test]
#[ignore = "needs root (loop device / dm-log-writes): run by CI's data-safety (privileged) job"]
fn exfat_a_stick_pulled_out_checked_and_gone_on_with_loses_no_file() {
    cut_checked_and_gone_on("exfat", &["mkfs.exfat", "fsck.exfat"]);
}

#[test]
#[ignore = "needs root (loop device / dm-log-writes): run by CI's data-safety (privileged) job"]
fn ntfs3_a_stick_pulled_out_and_gone_on_with_loses_no_file() {
    cut_checked_and_gone_on("ntfs3", &["mkfs.ntfs"]);
}
