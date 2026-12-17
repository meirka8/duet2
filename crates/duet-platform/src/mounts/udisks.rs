// SPDX-License-Identifier: MIT
//! udisks2 over zbus: the block devices and drives udisks knows, and the
//! mount / unmount / eject / power-off calls.
//!
//! Everything udisks sends is treated as untrusted input: property values
//! are type-checked one by one (a wrong type is "absent", never a panic),
//! object paths must sit under udisks' own namespace, byte-string paths
//! must be absolute and NUL-free, strings meant for display are stripped
//! of control and bidi characters and length-capped, and the number of
//! objects and mount points read is bounded.
//!
//! No zbus type leaves this module except through `pub(crate)` items the
//! service in `mod.rs` converts into its own types.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::Duration;

use zbus::fdo::{ManagedObjects, ObjectManagerProxy};
use zbus::message::Type as MessageType;
use zbus::names::OwnedInterfaceName;
use zbus::proxy::CacheProperties;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

use super::display_text;

/// udisks' well-known bus name.
pub(crate) const SERVICE: &str = "org.freedesktop.UDisks2";
/// Its object manager.
const ROOT: &str = "/org/freedesktop/UDisks2";
const BLOCK_PREFIX: &str = "/org/freedesktop/UDisks2/block_devices/";
const DRIVE_PREFIX: &str = "/org/freedesktop/UDisks2/drives/";

const IFACE_BLOCK: &str = "org.freedesktop.UDisks2.Block";
const IFACE_FILESYSTEM: &str = "org.freedesktop.UDisks2.Filesystem";
const IFACE_DRIVE: &str = "org.freedesktop.UDisks2.Drive";
const IFACE_LOOP: &str = "org.freedesktop.UDisks2.Loop";

/// Most objects considered from one `GetManagedObjects` reply.
const MAX_OBJECTS: usize = 4096;
/// Most mount points kept per filesystem.
const MAX_MOUNT_POINTS: usize = 64;
/// Longest byte-string path accepted (PATH_MAX).
const MAX_PATH_BYTES: usize = 4096;
/// `GetManagedObjects` may have to activate udisksd; give it time, but not
/// forever.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

#[zbus::proxy(
    interface = "org.freedesktop.UDisks2.Filesystem",
    default_service = "org.freedesktop.UDisks2",
    assume_defaults = false
)]
trait Filesystem {
    #[zbus(allow_interactive_auth)]
    fn mount(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<String>;
    #[zbus(allow_interactive_auth)]
    fn unmount(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.UDisks2.Drive",
    default_service = "org.freedesktop.UDisks2",
    assume_defaults = false
)]
trait Drive {
    #[zbus(allow_interactive_auth)]
    fn eject(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;
    #[zbus(allow_interactive_auth)]
    fn power_off(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;
}

/// A udisks drive (the physical device), validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UdisksDrive {
    pub object_path: String,
    pub vendor: String,
    pub model: String,
    pub removable: bool,
    pub media_removable: bool,
    pub ejectable: bool,
    pub can_power_off: bool,
    pub optical: bool,
    pub connection_bus: String,
}

impl UdisksDrive {
    /// Whether ejecting or powering this drive off is something a user of a
    /// drive bar should be offered. udisks sets `CanPowerOff` on some
    /// internal disks too; Duet only offers it for removable hardware.
    pub fn offers_eject(&self) -> bool {
        let removable_hw = self.removable
            || self.media_removable
            || self.optical
            || matches!(self.connection_bus.as_str(), "usb" | "sdio" | "ieee1394");
        removable_hw && (self.ejectable || self.can_power_off)
    }
}

/// A udisks block device carrying a filesystem, validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UdisksVolume {
    pub object_path: String,
    pub device: PathBuf,
    pub device_number: u64,
    pub label: String,
    pub fs_type: String,
    pub uuid: String,
    pub size: u64,
    pub mount_points: Vec<PathBuf>,
    pub hint_system: bool,
    pub is_loop: bool,
    pub read_only: bool,
    pub drive: Option<UdisksDrive>,
}

type Props = HashMap<String, OwnedVariant>;

fn prop<'a>(props: &'a Props, name: &str) -> Option<&'a Variant<'static>> {
    props.get(name).map(|v| &**v)
}

fn get_str<'a>(props: &'a Props, name: &str) -> Option<&'a str> {
    match prop(props, name)? {
        Variant::Str(s) => Some(s.as_str()),
        _ => None,
    }
}

fn get_display(props: &Props, name: &str) -> String {
    get_str(props, name).map(display_text).unwrap_or_default()
}

fn get_bool(props: &Props, name: &str) -> bool {
    matches!(prop(props, name), Some(Variant::Bool(true)))
}

fn get_u64(props: &Props, name: &str) -> Option<u64> {
    match prop(props, name)? {
        Variant::U64(n) => Some(*n),
        _ => None,
    }
}

fn get_object_path<'a>(props: &'a Props, name: &str) -> Option<&'a str> {
    match prop(props, name)? {
        Variant::ObjectPath(p) => Some(p.as_str()),
        _ => None,
    }
}

fn bytes_of(v: &Variant<'_>) -> Option<Vec<u8>> {
    match v {
        Variant::Array(a) if a.len() <= MAX_PATH_BYTES + 1 => a
            .inner()
            .iter()
            .map(|e| match e {
                Variant::U8(b) => Some(*b),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// udisks byte-string paths (`ay`) are NUL-terminated. Accept exactly one
/// trailing NUL (or none), no interior NUL, and only absolute paths.
fn path_from_bytes(mut bytes: Vec<u8>) -> Option<PathBuf> {
    if bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() || bytes.contains(&0) || bytes[0] != b'/' {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

fn get_path(props: &Props, name: &str) -> Option<PathBuf> {
    path_from_bytes(bytes_of(prop(props, name)?)?)
}

fn get_paths(props: &Props, name: &str) -> Vec<PathBuf> {
    match prop(props, name) {
        Some(Variant::Array(a)) => a
            .inner()
            .iter()
            .filter_map(|e| path_from_bytes(bytes_of(e)?))
            .take(MAX_MOUNT_POINTS)
            .collect(),
        _ => Vec::new(),
    }
}

fn drive_from(path: &str, props: &Props) -> UdisksDrive {
    let optical = get_bool(props, "Optical")
        || matches!(
            prop(props, "MediaCompatibility"),
            Some(Variant::Array(a)) if a.inner().iter().any(
                |m| matches!(m, Variant::Str(s) if s.as_str().starts_with("optical"))
            )
        );
    UdisksDrive {
        object_path: path.to_owned(),
        vendor: get_display(props, "Vendor"),
        model: get_display(props, "Model"),
        removable: get_bool(props, "Removable"),
        media_removable: get_bool(props, "MediaRemovable"),
        ejectable: get_bool(props, "Ejectable"),
        can_power_off: get_bool(props, "CanPowerOff"),
        optical,
        connection_bus: get_display(props, "ConnectionBus"),
    }
}

fn iface<'a>(ifaces: &'a HashMap<OwnedInterfaceName, Props>, name: &str) -> Option<&'a Props> {
    ifaces
        .iter()
        .find(|(k, _)| k.as_str() == name)
        .map(|(_, v)| v)
}

/// Turn a `GetManagedObjects` reply into the volumes Duet shows: block
/// devices with a filesystem that udisks does not ask to hide.
pub(crate) fn volumes_from_objects(objects: &ManagedObjects) -> Vec<UdisksVolume> {
    if objects.len() > MAX_OBJECTS {
        tracing::warn!(
            count = objects.len(),
            "udisks reported more than {MAX_OBJECTS} objects; the rest are ignored"
        );
    }
    let objects: Vec<_> = objects.iter().take(MAX_OBJECTS).collect();
    let drives: HashMap<&str, UdisksDrive> = objects
        .iter()
        .filter(|(p, _)| p.as_str().starts_with(DRIVE_PREFIX))
        .filter_map(|(p, ifaces)| {
            Some((
                p.as_str(),
                drive_from(p.as_str(), iface(ifaces, IFACE_DRIVE)?),
            ))
        })
        .collect();
    let blocks: HashMap<&str, &Props> = objects
        .iter()
        .filter(|(p, _)| p.as_str().starts_with(BLOCK_PREFIX))
        .filter_map(|(p, ifaces)| Some((p.as_str(), iface(ifaces, IFACE_BLOCK)?)))
        .collect();

    let mut out = Vec::new();
    for (path, ifaces) in &objects {
        let path = path.as_str();
        if !path.starts_with(BLOCK_PREFIX) {
            continue;
        }
        let (Some(block), Some(fs)) = (iface(ifaces, IFACE_BLOCK), iface(ifaces, IFACE_FILESYSTEM))
        else {
            continue;
        };
        if get_bool(block, "HintIgnore") {
            continue;
        }
        let Some(device) = get_path(block, "Device") else {
            continue;
        };
        // An unlocked LUKS volume's cleartext device has no drive of its
        // own; its backing device does.
        let drive_path = get_object_path(block, "Drive")
            .filter(|p| *p != "/")
            .or_else(|| {
                let backing = get_object_path(block, "CryptoBackingDevice")?;
                get_object_path(blocks.get(backing)?, "Drive")
            });
        let drive = drive_path.and_then(|p| drives.get(p)).cloned();
        let label = [
            get_display(block, "HintName"),
            get_display(block, "IdLabel"),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
        out.push(UdisksVolume {
            object_path: path.to_owned(),
            device,
            device_number: get_u64(block, "DeviceNumber").unwrap_or(0),
            label,
            fs_type: get_display(block, "IdType"),
            uuid: get_display(block, "IdUUID"),
            size: get_u64(block, "Size")
                .or_else(|| get_u64(fs, "Size"))
                .unwrap_or(0),
            mount_points: get_paths(fs, "MountPoints"),
            hint_system: get_bool(block, "HintSystem"),
            is_loop: iface(ifaces, IFACE_LOOP).is_some(),
            read_only: get_bool(block, "ReadOnly"),
            drive,
        });
    }
    out.sort_by(|a, b| a.object_path.cmp(&b.object_path));
    out
}

/// Which bus udisks is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Bus {
    System,
    Address(String),
}

pub(crate) async fn connect(bus: &Bus) -> zbus::Result<Connection> {
    match bus {
        Bus::System => Connection::system().await,
        Bus::Address(addr) => {
            zbus::connection::Builder::address(addr.as_str())
                .build()
                .await
        }
    }
}

pub(crate) async fn fetch(conn: &Connection) -> Result<Vec<UdisksVolume>, String> {
    let call = async {
        let om = ObjectManagerProxy::builder(conn)
            .destination(SERVICE)
            .path(ROOT)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        om.get_managed_objects().await
    };
    match tokio::time::timeout(FETCH_TIMEOUT, call).await {
        Ok(Ok(objects)) => Ok(volumes_from_objects(&objects)),
        Ok(Err(e)) => Err(display_text(&e.to_string())),
        Err(_) => Err("udisks did not answer in time".to_owned()),
    }
}

/// Signals that mean "re-read the object tree": anything udisks emits
/// under its namespace (InterfacesAdded/Removed, PropertiesChanged), and
/// udisksd itself (re)starting.
pub(crate) async fn change_streams(
    conn: &Connection,
) -> zbus::Result<(MessageStream, MessageStream)> {
    let udisks = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(SERVICE)
        .path_namespace(ROOT)
        .build()?;
    let owner = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, SERVICE)
        .build()?;
    Ok((
        MessageStream::for_match_rule(udisks, conn, None).await?,
        MessageStream::for_match_rule(owner, conn, None).await?,
    ))
}

/// The unique name of the connection owning udisks' well-known name, or
/// `None` when nobody owns it (udisksd not running).
pub(crate) async fn name_owner(conn: &Connection) -> Option<String> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await.ok()?;
    let name = zbus::names::BusName::try_from(SERVICE).ok()?;
    let owner = dbus.get_name_owner(name).await.ok()?;
    Some(owner.as_str().to_owned())
}

/// If `msg` is a genuine NameOwnerChanged for udisks -- sent by the bus
/// daemon itself, not by a peer imitating it -- the new owner (`None`
/// when the name was released).
pub(crate) fn owner_change(msg: &zbus::Message) -> Option<Option<String>> {
    let header = msg.header();
    if header.sender().map(|s| s.as_str()) != Some("org.freedesktop.DBus") {
        return None;
    }
    let (name, _old, new): (String, String, String) = msg.body().deserialize().ok()?;
    (name == SERVICE).then(|| Some(new).filter(|n| !n.is_empty()))
}

/// How a udisks call failed, before `mod.rs` attaches context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallFailure {
    Busy,
    NotAuthorized,
    AlreadyMounted,
    NotMounted,
    Cancelled,
    TimedOut,
    Other(String),
}

pub(crate) fn classify(err: &zbus::Error) -> CallFailure {
    let (name, detail) = match err {
        zbus::Error::MethodError(name, detail, _) => (name.as_str().to_owned(), detail.clone()),
        zbus::Error::FDO(fdo) => {
            if let zbus::fdo::Error::AccessDenied(_) = **fdo {
                return CallFailure::NotAuthorized;
            }
            return CallFailure::Other(display_text(&fdo.to_string()));
        }
        zbus::Error::InputOutput(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            return CallFailure::TimedOut;
        }
        other => return CallFailure::Other(display_text(&other.to_string())),
    };
    let detail = detail.unwrap_or_default();
    match name.strip_prefix("org.freedesktop.UDisks2.Error.") {
        Some("DeviceBusy") => CallFailure::Busy,
        Some("NotAuthorized" | "NotAuthorizedCanObtain" | "NotAuthorizedDismissed") => {
            CallFailure::NotAuthorized
        }
        Some("AlreadyMounted") => CallFailure::AlreadyMounted,
        Some("NotMounted") => CallFailure::NotMounted,
        Some("Cancelled") => CallFailure::Cancelled,
        Some("Timedout") => CallFailure::TimedOut,
        // Older udisks report a busy unmount as a generic failure carrying
        // umount(8)'s message.
        _ if detail.contains("target is busy") => CallFailure::Busy,
        _ => CallFailure::Other(display_text(if detail.is_empty() {
            &name
        } else {
            &detail
        })),
    }
}

fn no_options() -> HashMap<&'static str, Variant<'static>> {
    HashMap::new()
}

async fn filesystem(conn: &Connection, path: &str) -> zbus::Result<FilesystemProxy<'static>> {
    FilesystemProxy::builder(conn)
        .path(path.to_owned())
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

async fn drive(conn: &Connection, path: &str) -> zbus::Result<DriveProxy<'static>> {
    DriveProxy::builder(conn)
        .path(path.to_owned())
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

pub(crate) async fn mount(conn: &Connection, block: &str) -> Result<PathBuf, CallFailure> {
    let fs = filesystem(conn, block).await.map_err(|e| classify(&e))?;
    let reply = fs.mount(no_options()).await.map_err(|e| classify(&e))?;
    path_from_bytes(reply.into_bytes())
        .ok_or_else(|| CallFailure::Other("udisks returned an invalid mount path".to_owned()))
}

pub(crate) async fn unmount(conn: &Connection, block: &str) -> Result<(), CallFailure> {
    let fs = filesystem(conn, block).await.map_err(|e| classify(&e))?;
    fs.unmount(no_options()).await.map_err(|e| classify(&e))
}

pub(crate) async fn eject(conn: &Connection, drive_path: &str) -> Result<(), CallFailure> {
    let d = drive(conn, drive_path).await.map_err(|e| classify(&e))?;
    d.eject(no_options()).await.map_err(|e| classify(&e))
}

pub(crate) async fn power_off(conn: &Connection, drive_path: &str) -> Result<(), CallFailure> {
    let d = drive(conn, drive_path).await.map_err(|e| classify(&e))?;
    d.power_off(no_options()).await.map_err(|e| classify(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use zbus::OwnedObjectPath;

    fn v<'a>(value: impl Into<Variant<'a>>) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    fn object(
        objects: &mut ManagedObjects,
        path: &str,
        ifaces: Vec<(&str, Vec<(&str, OwnedVariant)>)>,
    ) {
        let map = ifaces
            .into_iter()
            .map(|(name, props)| {
                (
                    OwnedInterfaceName::try_from(name).unwrap(),
                    props
                        .into_iter()
                        .map(|(k, v)| (k.to_owned(), v))
                        .collect::<Props>(),
                )
            })
            .collect();
        objects.insert(OwnedObjectPath::try_from(path).unwrap(), map);
    }

    fn nul(s: &str) -> Vec<u8> {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        b
    }

    fn block(dev: &str, drive: &str) -> Vec<(&'static str, OwnedVariant)> {
        vec![
            ("Device", v(nul(dev))),
            ("DeviceNumber", v((8u64 << 8) | 17)),
            ("Drive", v(ObjectPath::try_from(drive.to_owned()).unwrap())),
            ("IdLabel", v("STICK")),
            ("IdType", v("vfat")),
            ("Size", v(16_000_000_000u64)),
        ]
    }

    use zbus::ObjectPath;

    #[test]
    fn reads_a_usb_stick() {
        let mut objects = ManagedObjects::new();
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/drives/Stick",
            vec![(
                IFACE_DRIVE,
                vec![
                    ("Vendor", v("Acme")),
                    ("Model", v("Stick")),
                    ("Removable", v(true)),
                    ("CanPowerOff", v(true)),
                    ("ConnectionBus", v("usb")),
                ],
            )],
        );
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/block_devices/sdb1",
            vec![
                (
                    IFACE_BLOCK,
                    block("/dev/sdb1", "/org/freedesktop/UDisks2/drives/Stick"),
                ),
                (
                    IFACE_FILESYSTEM,
                    vec![("MountPoints", v(vec![nul("/run/media/me/STICK")]))],
                ),
            ],
        );
        let vols = volumes_from_objects(&objects);
        assert_eq!(vols.len(), 1);
        let vol = &vols[0];
        assert_eq!(vol.device, Path::new("/dev/sdb1"));
        assert_eq!(vol.label, "STICK");
        assert_eq!(vol.mount_points, vec![PathBuf::from("/run/media/me/STICK")]);
        let drive = vol.drive.as_ref().unwrap();
        assert!(drive.offers_eject());
        assert_eq!(drive.vendor, "Acme");
    }

    /// Wrong types, relative and NUL-laden paths, objects outside udisks'
    /// namespace, hidden devices: all skipped or treated as absent.
    #[test]
    fn hostile_values_are_rejected() {
        let mut objects = ManagedObjects::new();
        // Outside the block_devices namespace.
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/evil/sdz1",
            vec![
                (IFACE_BLOCK, block("/dev/sdz1", "/")),
                (IFACE_FILESYSTEM, vec![]),
            ],
        );
        // Relative device path.
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/block_devices/rel",
            vec![
                (IFACE_BLOCK, block("dev/sdc1", "/")),
                (IFACE_FILESYSTEM, vec![]),
            ],
        );
        // HintIgnore.
        let mut hidden = block("/dev/sdd1", "/");
        hidden.push(("HintIgnore", v(true)));
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/block_devices/sdd1",
            vec![(IFACE_BLOCK, hidden), (IFACE_FILESYSTEM, vec![])],
        );
        // Wrong types everywhere, interior NUL and relative mount points,
        // a label with terminal escapes, a drive pointing outside the
        // drives namespace.
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/block_devices/sde1",
            vec![
                (
                    IFACE_BLOCK,
                    vec![
                        ("Device", v(nul("/dev/sde1"))),
                        ("DeviceNumber", v("not a number")),
                        ("Drive", v("/org/freedesktop/UDisks2/drives/X")),
                        ("IdLabel", v("\u{1b}]0;pwned\u{7}LABEL\u{202E}")),
                        ("Size", v(-1i32)),
                        ("HintSystem", v("yes")),
                    ],
                ),
                (
                    IFACE_FILESYSTEM,
                    vec![(
                        "MountPoints",
                        v(vec![
                            b"/ok\0".to_vec(),
                            b"/bad\0inner\0".to_vec(),
                            b"relative\0".to_vec(),
                            Vec::new(),
                        ]),
                    )],
                ),
            ],
        );
        // A block without a filesystem (swap, an empty partition table).
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/block_devices/sdf",
            vec![(IFACE_BLOCK, block("/dev/sdf", "/"))],
        );
        let vols = volumes_from_objects(&objects);
        assert_eq!(vols.len(), 1, "{vols:#?}");
        let vol = &vols[0];
        assert_eq!(vol.device, Path::new("/dev/sde1"));
        assert_eq!(vol.device_number, 0);
        assert_eq!(vol.size, 0);
        assert!(!vol.hint_system);
        // A string, not an object path: no drive.
        assert!(vol.drive.is_none());
        assert_eq!(vol.label, "]0;pwnedLABEL");
        assert_eq!(vol.mount_points, vec![PathBuf::from("/ok")]);
    }

    #[test]
    fn too_many_mount_points_are_capped() {
        let mut objects = ManagedObjects::new();
        let many: Vec<Vec<u8>> = (0..1000).map(|i| nul(&format!("/m/{i}"))).collect();
        object(
            &mut objects,
            "/org/freedesktop/UDisks2/block_devices/sdb1",
            vec![
                (IFACE_BLOCK, block("/dev/sdb1", "/")),
                (IFACE_FILESYSTEM, vec![("MountPoints", v(many))]),
            ],
        );
        let vols = volumes_from_objects(&objects);
        assert_eq!(vols[0].mount_points.len(), MAX_MOUNT_POINTS);
    }

    #[test]
    fn path_bytes() {
        assert_eq!(path_from_bytes(nul("/a")), Some(PathBuf::from("/a")));
        assert_eq!(path_from_bytes(b"/a".to_vec()), Some(PathBuf::from("/a")));
        assert_eq!(path_from_bytes(b"/a\0\0".to_vec()), None);
        assert_eq!(path_from_bytes(b"\0".to_vec()), None);
        assert_eq!(path_from_bytes(b"a\0".to_vec()), None);
    }

    #[test]
    fn owner_change_only_from_the_bus_daemon() {
        let signal = |sender: &str, name: &str, new: &str| {
            zbus::Message::signal(
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameOwnerChanged",
            )
            .sender(sender)
            .build(&(name, ":1.1", new))
            .unwrap()
        };
        assert_eq!(
            owner_change(&signal("org.freedesktop.DBus", SERVICE, ":1.7")),
            Some(Some(":1.7".to_owned()))
        );
        assert_eq!(
            owner_change(&signal("org.freedesktop.DBus", SERVICE, "")),
            Some(None)
        );
        // A peer forging the daemon's signal is ignored.
        assert_eq!(owner_change(&signal(":1.66", SERVICE, ":1.66")), None);
        // Another name's change is not ours.
        assert_eq!(
            owner_change(&signal("org.freedesktop.DBus", "org.example.X", ":1.9")),
            None
        );
    }

    #[test]
    fn error_classification() {
        let failed = |name: &str, detail: &str| {
            // Build a method error the way zbus reports one.
            let msg = zbus::message::Message::method_call("/", "X")
                .interface("x.Y")
                .build(&())
                .unwrap();
            zbus::Error::MethodError(
                zbus::names::OwnedErrorName::try_from(name).unwrap(),
                Some(detail.to_owned()),
                msg,
            )
        };
        assert_eq!(
            classify(&failed("org.freedesktop.UDisks2.Error.DeviceBusy", "busy")),
            CallFailure::Busy
        );
        assert_eq!(
            classify(&failed(
                "org.freedesktop.UDisks2.Error.Failed",
                "Error unmounting /dev/sdb1: target is busy"
            )),
            CallFailure::Busy
        );
        assert_eq!(
            classify(&failed(
                "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed",
                "dismissed"
            )),
            CallFailure::NotAuthorized
        );
        assert_eq!(
            classify(&failed(
                "org.freedesktop.UDisks2.Error.Failed",
                "bad\u{1b}[31m"
            )),
            CallFailure::Other("bad[31m".to_owned())
        );
    }
}
