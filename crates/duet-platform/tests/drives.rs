// SPDX-License-Identifier: MIT
//! `duet_platform::mounts::Drives` against a mock udisks2 on a private
//! D-Bus bus, plus the `POLLPRI` mountinfo watcher against a real mount in
//! a child's user+mount namespace.
//!
//! The D-Bus tests spawn their own `dbus-daemon` with a minimal config (no
//! service activation, nothing of the desktop's). Without `dbus-daemon`
//! they are skipped with a message, unless `DUET_REQUIRE_DBUS=1`, which
//! makes a missing daemon a failure (CI sets it). The namespace test is
//! skipped when unprivileged user namespaces are unavailable.
//!
//! No test sleeps to synchronise: every wait is on a snapshot change or a
//! child's output line, under a generous timeout.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use duet_platform::mounts::mountinfo::MountinfoWatcher;
use duet_platform::mounts::{
    BackendState, DriveError, Drives, DrivesConfig, DrivesSnapshot, DrivesSubscription,
    GvfsSignalSource, HoldKind, UdisksSource, VolumeKind, VolumeOrigin,
};
use zbus::fdo::ObjectManager;
use zbus::object_server::SignalEmitter;
use zbus::{OwnedObjectPath, OwnedVariant};

const WAIT: Duration = Duration::from_secs(10);
const ROOT: &str = "/org/freedesktop/UDisks2";
const DRIVE: &str = "/org/freedesktop/UDisks2/drives/Acme_Stick_123";
const SDB1: &str = "/org/freedesktop/UDisks2/block_devices/sdb1";
const SDC1: &str = "/org/freedesktop/UDisks2/block_devices/sdc1";

// ---------------------------------------------------------------------
// Private bus
// ---------------------------------------------------------------------

struct Bus {
    daemon: Child,
    address: String,
    _dir: tempfile::TempDir,
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// Start a private `dbus-daemon`, or `None` (skip) when it is not
/// installed and `DUET_REQUIRE_DBUS` is not set.
fn private_bus(test: &str) -> Option<Bus> {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("bus");
    let config = dir.path().join("bus.conf");
    std::fs::write(
        &config,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            socket.display()
        ),
    )
    .unwrap();
    let spawned = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .arg("--nofork")
        .arg("--print-address=1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let mut daemon = match spawned {
        Ok(child) => child,
        Err(e) if std::env::var_os("DUET_REQUIRE_DBUS").is_some_and(|v| v == "1") => {
            panic!("{test}: dbus-daemon is required (DUET_REQUIRE_DBUS=1) but failed to start: {e}")
        }
        Err(e) => {
            eprintln!(
                "SKIPPED {test}: dbus-daemon not available ({e}); set DUET_REQUIRE_DBUS=1 to fail instead"
            );
            return None;
        }
    };
    // The daemon prints its address once it is listening.
    let mut address = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let address = address.trim().to_owned();
    assert!(!address.is_empty(), "dbus-daemon printed no address");
    Some(Bus {
        daemon,
        address,
        _dir: dir,
    })
}

// ---------------------------------------------------------------------
// Mock udisks2
// ---------------------------------------------------------------------

#[derive(zbus::DBusError, Debug)]
#[zbus(prefix = "org.freedesktop.UDisks2.Error")]
enum UdisksError {
    #[zbus(error)]
    ZBus(zbus::Error),
    DeviceBusy(String),
    NotAuthorizedDismissed(String),
}

/// Calls the mock received, in order.
type CallLog = Arc<Mutex<Vec<String>>>;

struct MockBlock {
    device: String,
    minor: u64,
    label: String,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Block")]
impl MockBlock {
    #[zbus(property)]
    fn device(&self) -> Vec<u8> {
        let mut b = self.device.as_bytes().to_vec();
        b.push(0);
        b
    }
    #[zbus(property)]
    fn device_number(&self) -> u64 {
        (8 << 8) | self.minor
    }
    #[zbus(property)]
    fn drive(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(DRIVE).unwrap()
    }
    #[zbus(property)]
    fn id_label(&self) -> String {
        self.label.clone()
    }
    #[zbus(property)]
    fn id_type(&self) -> String {
        "vfat".into()
    }
    #[zbus(property, name = "IdUUID")]
    fn id_uuid(&self) -> String {
        "ABCD-1234".into()
    }
    #[zbus(property)]
    fn size(&self) -> u64 {
        16_000_000_000
    }
    #[zbus(property)]
    fn hint_ignore(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct FsState {
    mount_points: Vec<PathBuf>,
    busy: bool,
    deny: bool,
}

struct MockFilesystem {
    name: &'static str,
    target: PathBuf,
    state: Arc<Mutex<FsState>>,
    log: CallLog,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Filesystem")]
impl MockFilesystem {
    #[zbus(property)]
    fn mount_points(&self) -> Vec<Vec<u8>> {
        self.state
            .lock()
            .unwrap()
            .mount_points
            .iter()
            .map(|p| {
                let mut b = p.as_os_str().as_encoded_bytes().to_vec();
                b.push(0);
                b
            })
            .collect()
    }

    async fn mount(
        &self,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<String, UdisksError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("mount {}", self.name));
        {
            let mut state = self.state.lock().unwrap();
            if state.deny {
                return Err(UdisksError::NotAuthorizedDismissed(
                    "Authentication dismissed".into(),
                ));
            }
            state.mount_points = vec![self.target.clone()];
        }
        self.mount_points_changed(&emitter).await?;
        Ok(self.target.display().to_string())
    }

    async fn unmount(
        &self,
        _options: HashMap<String, OwnedVariant>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> Result<(), UdisksError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("unmount {}", self.name));
        {
            let mut state = self.state.lock().unwrap();
            if state.busy {
                return Err(UdisksError::DeviceBusy(format!(
                    "Error unmounting {}: target is busy",
                    self.target.display()
                )));
            }
            state.mount_points.clear();
        }
        self.mount_points_changed(&emitter).await?;
        Ok(())
    }
}

struct MockDrive {
    log: CallLog,
    busy: Arc<AtomicBool>,
}

#[zbus::interface(name = "org.freedesktop.UDisks2.Drive")]
impl MockDrive {
    #[zbus(property)]
    fn vendor(&self) -> String {
        "Acme".into()
    }
    #[zbus(property)]
    fn model(&self) -> String {
        "Stick".into()
    }
    #[zbus(property)]
    fn removable(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn ejectable(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_power_off(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn connection_bus(&self) -> String {
        "usb".into()
    }
    fn eject(&self, _options: HashMap<String, OwnedVariant>) {
        self.log.lock().unwrap().push("eject".into());
    }
    fn power_off(&self, _options: HashMap<String, OwnedVariant>) -> Result<(), UdisksError> {
        self.log.lock().unwrap().push("power-off".into());
        if self.busy.load(Ordering::SeqCst) {
            return Err(UdisksError::DeviceBusy(
                "Error powering off drive: device is in use".into(),
            ));
        }
        Ok(())
    }
}

struct Mock {
    conn: zbus::Connection,
    log: CallLog,
    sdb1: Arc<Mutex<FsState>>,
    drive_busy: Arc<AtomicBool>,
}

async fn start_mock(address: &str, mount_target: &Path) -> Mock {
    let log = CallLog::default();
    let sdb1 = Arc::new(Mutex::new(FsState::default()));
    let drive_busy = Arc::new(AtomicBool::new(false));
    let conn = zbus::connection::Builder::address(address)
        .serve_at(ROOT, ObjectManager)
        .serve_at(
            DRIVE,
            MockDrive {
                log: log.clone(),
                busy: drive_busy.clone(),
            },
        )
        .serve_at(
            SDB1,
            MockBlock {
                device: "/dev/sdb1".into(),
                minor: 17,
                label: "STICK".into(),
            },
        )
        .serve_at(
            SDB1,
            MockFilesystem {
                name: "sdb1",
                target: mount_target.to_owned(),
                state: sdb1.clone(),
                log: log.clone(),
            },
        )
        .name("org.freedesktop.UDisks2")
        .build()
        .await
        .expect("mock udisks2 on the private bus");
    Mock {
        conn,
        log,
        sdb1,
        drive_busy,
    }
}

// ---------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------

async fn wait_for(
    sub: &mut DrivesSubscription,
    what: &str,
    pred: impl Fn(&DrivesSnapshot) -> bool,
) -> Arc<DrivesSnapshot> {
    let current = sub.current();
    if pred(&current) {
        return current;
    }
    let found = tokio::time::timeout(WAIT, async {
        loop {
            let snap = sub.changed().await.expect("drives service stopped");
            if pred(&snap) {
                return snap;
            }
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("timed out waiting for {what}; last: {:#?}", sub.current()))
}

fn fixture_mountinfo(dir: &Path) -> PathBuf {
    let path = dir.join("mountinfo");
    std::fs::write(
        &path,
        "22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
         23 22 0:22 / /proc rw - proc proc rw\n\
         31 22 0:50 / /mnt/nas rw - nfs4 nas:/export rw\n",
    )
    .unwrap();
    path
}

fn config(bus: &Bus, mountinfo: PathBuf) -> DrivesConfig {
    DrivesConfig {
        mountinfo_path: mountinfo,
        udisks: UdisksSource::Address(bus.address.clone()),
        gvfs_dir: None,
        gvfs_signals: GvfsSignalSource::Disabled,
    }
}

fn has_label(s: &DrivesSnapshot, label: &str) -> bool {
    s.volumes.iter().any(|v| v.label == label)
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

/// The whole lifecycle against the mock: listing, mount, hot-plug,
/// removal, a busy unmount naming its holder, a refused mount, eject.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_udisks_lifecycle() {
    let Some(bus) = private_bus("mock_udisks_lifecycle") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mount_dir = dir.path().join("STICK");
    std::fs::create_dir(&mount_dir).unwrap();
    let mock = start_mock(&bus.address, &mount_dir).await;

    let drives = Drives::start(
        &tokio::runtime::Handle::current(),
        config(&bus, fixture_mountinfo(dir.path())),
    );
    let mut sub = drives.subscribe();

    // Listing: udisks' stick plus the mount table's root and NFS mount;
    // /proc is filtered out.
    let snap = wait_for(&mut sub, "the stick", |s| {
        s.udisks == BackendState::Ready && has_label(s, "STICK") && s.mounts == BackendState::Ready
    })
    .await;
    let stick = snap.volumes.iter().find(|v| v.label == "STICK").unwrap();
    assert_eq!(stick.kind, VolumeKind::Removable);
    assert_eq!(stick.origin, VolumeOrigin::Udisks);
    assert_eq!(stick.device.as_deref(), Some(Path::new("/dev/sdb1")));
    assert!(stick.actions.mount && !stick.actions.unmount && stick.actions.eject);
    let drive = stick.drive.as_ref().unwrap();
    assert_eq!(
        (drive.vendor.as_str(), drive.model.as_str()),
        ("Acme", "Stick")
    );
    let labels: Vec<_> = snap.volumes.iter().map(|v| v.label.as_str()).collect();
    assert_eq!(labels, ["/", "STICK", "nas"]);
    let stick_id = stick.id.clone();

    // Mount: udisks answers with the mount point, then the property change
    // updates the snapshot.
    let mounted_at = drives.mount(&stick_id).await.expect("mount");
    assert_eq!(mounted_at, mount_dir);
    wait_for(&mut sub, "the stick mounted", |s| {
        s.volume(&stick_id)
            .is_some_and(|v| v.mount_point() == Some(mount_dir.as_path()) && v.actions.unmount)
    })
    .await;
    assert_eq!(
        drives.mount(&stick_id).await,
        Err(DriveError::AlreadyMounted)
    );

    // A signal storm far larger than a stream's queue (a hub full of
    // disks): the service must keep up and still see what follows.
    let server = mock.conn.object_server();
    let sdb1_fs = server.interface::<_, MockFilesystem>(SDB1).await.unwrap();
    for _ in 0..500 {
        sdb1_fs
            .get()
            .await
            .mount_points_changed(sdb1_fs.signal_emitter())
            .await
            .unwrap();
    }

    // Hot-plug: a new filesystem object appears (InterfacesAdded).
    let sdc1_state = Arc::new(Mutex::new(FsState {
        deny: true,
        ..FsState::default()
    }));
    let plugged = Instant::now();
    server
        .at(
            SDC1,
            MockFilesystem {
                name: "sdc1",
                target: dir.path().join("CARD"),
                state: sdc1_state.clone(),
                log: mock.log.clone(),
            },
        )
        .await
        .unwrap();
    server
        .at(
            SDC1,
            MockBlock {
                device: "/dev/sdc1".into(),
                minor: 33,
                label: "CARD".into(),
            },
        )
        .await
        .unwrap();
    let snap = wait_for(&mut sub, "the hot-plugged card", |s| has_label(s, "CARD")).await;
    eprintln!("hot-plugged volume listed after {:?}", plugged.elapsed());
    let card_id = snap
        .volumes
        .iter()
        .find(|v| v.label == "CARD")
        .unwrap()
        .id
        .clone();

    // A refused polkit prompt.
    assert_eq!(drives.mount(&card_id).await, Err(DriveError::NotAuthorized));

    // Removal (InterfacesRemoved).
    server.remove::<MockBlock, _>(SDC1).await.unwrap();
    server.remove::<MockFilesystem, _>(SDC1).await.unwrap();
    wait_for(&mut sub, "the card gone", |s| !has_label(s, "CARD")).await;
    assert_eq!(drives.mount(&card_id).await, Err(DriveError::UnknownVolume));

    // Busy: a shell sits in the mount; udisks says DeviceBusy; the error
    // names the shell.
    mock.sdb1.lock().unwrap().busy = true;
    let mut holder = Command::new("sh")
        .arg("-c")
        .arg("echo ready; read _")
        .current_dir(&mount_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(holder.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let err = drives.unmount(&stick_id).await.unwrap_err();
    let DriveError::Busy {
        mount_point,
        report,
    } = &err
    else {
        panic!("expected Busy, got {err:?}");
    };
    assert_eq!(mount_point, &mount_dir);
    let h = report
        .holders
        .iter()
        .find(|h| h.pid == holder.id())
        .unwrap_or_else(|| panic!("holder {} not in {report:#?}", holder.id()));
    assert_eq!(h.name, "sh");
    assert!(h.kinds.contains(&HoldKind::WorkingDirectory));
    let message = err.to_string();
    assert!(
        message.contains(&format!("sh (PID {})", holder.id())),
        "{message}"
    );
    holder.stdin.take().unwrap().write_all(b"\n").unwrap();
    holder.wait().unwrap();

    // Eject: unmounts the drive's mounted volumes, then powers the
    // (non-ejectable) USB stick off. First the drive is still held by
    // something the list does not show: a drive-level error, no scan.
    mock.sdb1.lock().unwrap().busy = false;
    mock.drive_busy.store(true, Ordering::SeqCst);
    mock.log.lock().unwrap().clear();
    assert_eq!(drives.eject(&stick_id).await, Err(DriveError::DriveBusy));
    assert_eq!(
        *mock.log.lock().unwrap(),
        vec!["unmount sdb1".to_owned(), "power-off".to_owned()]
    );
    mock.drive_busy.store(false, Ordering::SeqCst);
    wait_for(&mut sub, "the stick unmounted", |s| {
        s.volume(&stick_id)
            .is_some_and(|v| v.mount_points.is_empty())
    })
    .await;
    mock.log.lock().unwrap().clear();
    drives.eject(&stick_id).await.expect("eject");
    assert_eq!(*mock.log.lock().unwrap(), vec!["power-off".to_owned()]);

    // A mount-table volume is listed but not managed.
    let snap = drives.snapshot();
    let nas = snap.volumes.iter().find(|v| v.label == "nas").unwrap();
    assert_eq!(nas.origin, VolumeOrigin::Mountinfo);
    assert_eq!(
        drives.unmount(&nas.id).await,
        Err(DriveError::NotSupported("managed here"))
    );
}

/// udisks missing at start is reported, the mount table still lists; when
/// udisks appears later (NameOwnerChanged) its volumes follow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udisks_appearing_later_is_picked_up() {
    let Some(bus) = private_bus("udisks_appearing_later_is_picked_up") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let drives = Drives::start(
        &tokio::runtime::Handle::current(),
        config(&bus, fixture_mountinfo(dir.path())),
    );
    let mut sub = drives.subscribe();
    let snap = wait_for(&mut sub, "udisks unavailable", |s| {
        matches!(s.udisks, BackendState::Unavailable(_)) && s.mounts == BackendState::Ready
    })
    .await;
    assert!(has_label(&snap, "/"));
    assert!(!has_label(&snap, "STICK"));

    let _mock = start_mock(&bus.address, dir.path()).await;
    wait_for(&mut sub, "udisks ready with the stick", |s| {
        s.udisks == BackendState::Ready && has_label(s, "STICK")
    })
    .await;
}

/// No D-Bus at all: the mount table alone, with the reason udisks is
/// missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_bus_the_mount_table_still_lists() {
    let dir = tempfile::tempdir().unwrap();
    let gvfs = dir.path().join("gvfs");
    std::fs::create_dir(&gvfs).unwrap();
    std::fs::create_dir(gvfs.join("sftp:host=example.org,user=me")).unwrap();
    std::fs::create_dir(gvfs.join("mtp:host=Phone_X")).unwrap();
    let drives = Drives::start(
        &tokio::runtime::Handle::current(),
        DrivesConfig {
            mountinfo_path: fixture_mountinfo(dir.path()),
            udisks: UdisksSource::Address(format!(
                "unix:path={}",
                dir.path().join("no-bus").display()
            )),
            gvfs_dir: Some(gvfs.clone()),
            gvfs_signals: GvfsSignalSource::Disabled,
        },
    );
    let mut sub = drives.subscribe();
    let snap = wait_for(&mut sub, "mounts and gvfs", |s| {
        matches!(s.udisks, BackendState::Unavailable(_))
            && has_label(s, "nas")
            && has_label(s, "me@example.org")
            && has_label(s, "Phone X")
    })
    .await;
    let phone = snap.volumes.iter().find(|v| v.label == "Phone X").unwrap();
    assert_eq!(phone.kind, VolumeKind::MediaDevice);
    assert_eq!(phone.origin, VolumeOrigin::Gvfs);
    assert_eq!(
        phone.mount_point(),
        Some(gvfs.join("mtp:host=Phone_X").as_path())
    );
    let any = snap.volumes[0].id.clone();
    assert!(matches!(
        drives.mount(&any).await,
        Err(DriveError::NotSupported(_))
    ));
}

/// The `POLLPRI` watcher wakes for a real mount: a child in its own user
/// and mount namespace mounts a tmpfs, and the watcher on that child's
/// `/proc/<pid>/mountinfo` reports it -- with no polling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mountinfo_watch_wakes_on_a_real_mount() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("mnt");
    std::fs::create_dir(&target).unwrap();
    let script = format!(
        "echo ready; read _; mount -t tmpfs duet-watch-test '{}' && echo mounted; read _",
        target.display()
    );
    let spawned = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "sh", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = spawned else {
        eprintln!("SKIPPED mountinfo_watch_wakes_on_a_real_mount: unshare(1) not available");
        return;
    };
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    if line.trim() != "ready" {
        eprintln!("SKIPPED mountinfo_watch_wakes_on_a_real_mount: no unprivileged user namespaces");
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    let mut stdin = child.stdin.take().unwrap();

    let mut watcher = MountinfoWatcher::new(format!("/proc/{}/mountinfo", child.id())).unwrap();
    assert!(watcher.is_pollable());
    let before = watcher.read().await.unwrap();
    assert!(!before.iter().any(|e| e.mount_point == target));

    stdin.write_all(b"\n").unwrap();
    let woke = tokio::time::timeout(WAIT, watcher.changed()).await;
    let after = watcher.read().await.unwrap();
    line.clear();
    out.read_line(&mut line).unwrap();
    let _ = stdin.write_all(b"\n");
    let _ = child.wait();
    if line.trim() != "mounted" {
        eprintln!(
            "SKIPPED mountinfo_watch_wakes_on_a_real_mount: tmpfs mount refused in the namespace"
        );
        return;
    }
    woke.expect("POLLPRI wake-up within the timeout").unwrap();
    let entry = after
        .iter()
        .find(|e| e.mount_point == target)
        .expect("new mount in the table");
    assert_eq!(entry.fs_type, "tmpfs");
    assert_eq!(entry.source, "duet-watch-test");
}

/// A regular file cannot be polled: it is read once, and `changed` never
/// returns (instead of spinning).
#[tokio::test]
async fn unpollable_mountinfo_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut watcher = MountinfoWatcher::new(fixture_mountinfo(dir.path())).unwrap();
    assert!(!watcher.is_pollable());
    assert_eq!(watcher.read().await.unwrap().len(), 3);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), watcher.changed())
            .await
            .is_err()
    );
}
