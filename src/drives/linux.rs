//! Native Linux discovery. Sizes/topology come from sysfs, mounts from the
//! current namespace, and optional udev data supplies labels/filesystem types.
// Hardened module: no unchecked indexing or arithmetic in shipped code (CWE-125, CWE-190).
#![cfg_attr(
    not(test),
    deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)
)]
use super::{Destination, Drive};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub fn discover() -> Result<Vec<Drive>, String> {
    inventory(false)
}

pub(crate) fn inventory(all: bool) -> Result<Vec<Drive>, String> {
    // The sandbox exposes disk images through the file portal, not host drives.
    if Path::new("/.flatpak-info").exists() {
        return Ok(Vec::new());
    }
    let mut drives = inventory_at(
        Path::new("/sys/class/block"),
        Path::new("/dev"),
        Path::new("/proc/self/mountinfo"),
        Path::new("/run/udev/data"),
        all,
    )
    .map_err(|error| format!("Could not list drives: {error}. You can still open a disk image."))?;
    drives.extend(phones_at(Path::new("/sys/bus/usb/devices")));
    Ok(drives)
}

/// Longest device-supplied name shown for a phone.
const MAX_PHONE_NAME: usize = 64;
/// Most USB entries examined, so a strange sysfs cannot stall discovery.
const MAX_USB_ENTRIES: usize = 512;

/// Phones and cameras that offer only file transfer (MTP or PTP). They have
/// no block device, so without this they would silently be missing from the
/// list. USB storage never uses the still-image interface class (6).
fn phones_at(usb: &Path) -> Vec<Drive> {
    let Ok(entries) = fs::read_dir(usb) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .take(MAX_USB_ENTRIES)
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut phones = Vec::new();
    for device in names.iter().filter(|name| !name.contains(':')) {
        let interface_prefix = format!("{device}:");
        let transfers_files = names
            .iter()
            .filter(|name| name.starts_with(&interface_prefix))
            .any(|interface| {
                let at = usb.join(interface);
                read(at.join("bInterfaceClass")) == "06"
                    || read(at.join("interface")).eq_ignore_ascii_case("MTP")
            });
        if !transfers_files {
            continue;
        }
        let at = usb.join(device);
        let name = [read(at.join("manufacturer")), read(at.join("product"))]
            .iter()
            .filter(|part| !part.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" ");
        // Device strings come from the device itself: keep them printable and short.
        let name: String = name
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_PHONE_NAME)
            .collect();
        phones.push(Drive {
            path: at,
            name_is_message: name.is_empty(),
            name: if name.is_empty() {
                "Phone or camera".into()
            } else {
                name
            },
            size: 0,
            kind: "Phone or camera".into(),
            location: "File transfer only".into(),
            mounted: false,
            encrypted: false,
            sector_size: 512,
            phone: true,
            unlocked: false,
            parent: None,
            system: false,
        });
    }
    phones
}

/// Kernel and udev text files are small; the cap keeps a misbehaving
/// pseudo-file from exhausting memory (CWE-400).
const MAX_SYSTEM_FILE: u64 = 8 * 1024 * 1024;
fn read_system_file(path: impl AsRef<Path>) -> std::io::Result<String> {
    let mut text = String::new();
    fs::File::open(path)?
        .take(MAX_SYSTEM_FILE)
        .read_to_string(&mut text)?;
    Ok(text)
}

fn read(path: impl AsRef<Path>) -> String {
    read_system_file(path).unwrap_or_default().trim().to_owned()
}
fn number(path: impl AsRef<Path>) -> Option<u64> {
    read(path).parse().ok()
}

// mountinfo encodes whitespace/backslashes as octal; udev/by-label use hex.
fn unescape(value: &str, octal: bool) -> String {
    let mut rest = value.as_bytes();
    let mut output = Vec::with_capacity(rest.len());
    while let Some((&first, tail)) = rest.split_first() {
        let decoded = match tail {
            [a, b, c, ..] if octal && first == b'\\' => octal_byte([*a, *b, *c]),
            [b'x', a, b, ..] if !octal && first == b'\\' => std::str::from_utf8(&[*a, *b])
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok()),
            _ => None,
        };
        // Both escape forms are four bytes: the backslash and three more.
        if let (Some(byte), [_, _, _, after @ ..]) = (decoded, tail) {
            output.push(byte);
            rest = after;
        } else {
            output.push(first);
            rest = tail;
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// Three octal digits as one byte; `None` for other digits or values over 255.
fn octal_byte(digits: [u8; 3]) -> Option<u8> {
    if !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return None;
    }
    u8::from_str_radix(std::str::from_utf8(&digits).ok()?, 8).ok()
}

/// Where `node` is mounted: by device number, or by name for filesystems that
/// report an anonymous device number (see `discover_at`).
fn mount_of<'a>(mounted: &'a HashMap<String, String>, node: &Node) -> Option<&'a String> {
    mounted
        .get(&node.dev)
        .or_else(|| mounted.get(&format!("name:{}", node.name)))
}

struct Node {
    name: String,
    sys: PathBuf,
    dev: String,
    parents: Vec<String>,
    partition: bool,
}

#[cfg(test)]
fn discover_at(sys: &Path, dev: &Path, mounts: &Path, udev: &Path) -> std::io::Result<Vec<Drive>> {
    inventory_at(sys, dev, mounts, udev, false)
}

fn inventory_at(
    sys: &Path,
    dev: &Path,
    mounts: &Path,
    udev: &Path,
    all: bool,
) -> std::io::Result<Vec<Drive>> {
    // Missing namespace metadata must not silently mark active drives unmounted.
    let mount_text = read_system_file(mounts)?;
    let mut mounted = HashMap::<String, String>::new();
    for line in mount_text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if let [_, _, device, _, point, _, _, ..] = fields.as_slice()
            && let Some(separator) = fields.iter().position(|field| *field == "-")
        {
            let point = unescape(point, true);
            // Btrfs and other multi-device filesystems report an anonymous device
            // number (major 0), so match them by their source device's name instead.
            let key = match fields.get(separator.saturating_add(2)) {
                Some(source) if device.starts_with("0:") && source.starts_with("/dev/") => {
                    let source = Path::new(source);
                    let real = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
                    match real.file_name() {
                        Some(name) => format!("name:{}", name.to_string_lossy()),
                        None => (*device).into(),
                    }
                }
                _ => (*device).into(),
            };
            mounted
                .entry(key)
                .and_modify(|old| {
                    if point == "/" {
                        old.clone_from(&point);
                    }
                })
                .or_insert(point);
        }
    }
    let mut nodes = Vec::new();
    for entry in fs::read_dir(sys)? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["loop", "ram", "zram", "sr"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let path = entry.path();
        let partition = path.join("partition").exists();
        let mut parents = Vec::new();
        if partition
            && let Ok(real) = fs::canonicalize(&path)
            && let Some(parent) = real.parent().and_then(Path::file_name)
        {
            parents.push(parent.to_string_lossy().into_owned());
        }
        if let Ok(slaves) = fs::read_dir(path.join("slaves")) {
            parents.extend(
                slaves
                    .flatten()
                    .map(|s| s.file_name().to_string_lossy().into_owned()),
            );
        }
        nodes.push(Node {
            name,
            dev: read(path.join("dev")),
            sys: path,
            parents,
            partition,
        });
    }
    nodes.sort_by(|a, b| a.name.cmp(&b.name));
    let mut active: HashSet<_> = nodes
        .iter()
        .filter(|n| mount_of(&mounted, n).is_some())
        .map(|n| n.name.clone())
        .collect();
    // Propagate mounted state through partitions, dm-crypt, LVM, and RAID.
    for _ in 0..nodes.len() {
        let mut changed = false;
        for node in &nodes {
            if active.contains(&node.name) {
                for parent in &node.parents {
                    changed |= active.insert(parent.clone());
                }
            }
        }
        if !changed {
            break;
        }
    }
    // Encrypted containers that have an open dm-crypt mapping on top of them.
    let open_containers: HashSet<&str> = nodes
        .iter()
        .filter(|node| read(node.sys.join("dm/uuid")).starts_with("CRYPT-"))
        .flat_map(|node| node.parents.iter().map(String::as_str))
        .collect();
    let mut labels = HashMap::new();
    if let Ok(entries) = fs::read_dir(dev.join("disk/by-label")) {
        for entry in entries.flatten() {
            if let Ok(target) = fs::canonicalize(entry.path()) {
                labels.insert(
                    target,
                    unescape(&entry.file_name().to_string_lossy(), false),
                );
            }
        }
    }
    let mut drives = Vec::new();
    for node in &nodes {
        // The kernel ABI reports size in 512-byte units even for 4K devices.
        let Some(size) = number(node.sys.join("size"))
            .and_then(|n| n.checked_mul(512))
            .filter(|n| *n > 0)
        else {
            continue;
        };
        let path = dev.join(&node.name);
        let properties: HashMap<_, _> = read(udev.join(format!("b{}", node.dev)))
            .lines()
            .filter_map(|line| {
                line.strip_prefix("E:")
                    .and_then(|s| s.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .collect();
        let get = |key: &str| properties.get(key).map_or("", String::as_str);
        let label = labels
            .get(&fs::canonicalize(&path).unwrap_or_else(|_| path.clone()))
            .cloned()
            .unwrap_or_else(|| unescape(get("ID_FS_LABEL_ENC"), false));
        let dm_uuid = read(node.sys.join("dm/uuid"));
        let unlocked = dm_uuid.starts_with("CRYPT-");
        let encrypted = get("ID_FS_TYPE") == "crypto_LUKS";
        // An encrypted container is open when a dm-crypt mapping sits on top of it.
        let opened = encrypted && open_containers.contains(node.name.as_str());
        let usb = get("ID_BUS") == "usb"
            || fs::canonicalize(&node.sys).is_ok_and(|p| {
                p.components()
                    .any(|c| c.as_os_str().to_string_lossy().starts_with("usb"))
            });
        let model = read(node.sys.join("device/model"));
        let mount = mount_of(&mounted, node);
        let name = if !label.is_empty() {
            label.clone()
        } else if !model.is_empty() {
            model.clone()
        } else if mount.is_some_and(|m| m == "/") {
            "Linux system".into()
        } else if let Some(m) =
            mount.filter(|m| m.starts_with("/media/") || m.starts_with("/run/media/"))
        {
            Path::new(m)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        } else if !node.partition && !node.name.starts_with("dm-") && !node.name.starts_with("md") {
            if usb { "USB drive" } else { "Internal drive" }.into()
        } else {
            "Volume".into()
        };
        let sector_size = number(node.sys.join("queue/logical_block_size"))
            .or_else(|| {
                node.parents
                    .iter()
                    .find_map(|parent| number(sys.join(parent).join("queue/logical_block_size")))
            })
            .filter(|n| n.is_power_of_two() && (512..=65536).contains(n))
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(512);
        let in_use = active.contains(&node.name);
        let whole =
            !node.partition && !node.name.starts_with("dm-") && !node.name.starts_with("md");
        drives.push(Drive {
            path,
            name_is_message: label.is_empty()
                && model.is_empty()
                && !mount.is_some_and(|m| m.starts_with("/media/") || m.starts_with("/run/media/")),
            name,
            size,
            kind: if unlocked {
                "Unlocked volume"
            } else if whole && usb {
                "USB drive"
            } else if whole {
                "Entire drive"
            } else {
                "Volume"
            }
            .into(),
            location: if opened {
                "Encrypted and unlocked: choose the volume inside".into()
            } else if encrypted {
                "Encrypted: unlock in Disks, then refresh".into()
            } else if let Some(m) = mount {
                format!("Mounted at {m}")
            } else if in_use {
                "Contains mounted volumes".into()
            } else {
                "Not mounted".into()
            },
            mounted: in_use,
            encrypted,
            sector_size,
            phone: false,
            unlocked: opened,
            // Device-mapper layers (dm-crypt, LVM) nest under what they were opened from.
            parent: ((!node.partition || all) && node.parents.len() == 1)
                .then(|| node.parents.first())
                .flatten()
                .map(|parent| dev.join(parent)),
            system: mount.is_some_and(|m| m == "/"),
        });
    }
    if all {
        return Ok(drives);
    }
    // Prefer named volumes over their parent disk. The volume retains its
    // filesystem label and is the source the user selected before deduplication.
    // Keep whole disks when no valid partition is available (e.g. lost tables).
    let paths: HashSet<_> = drives.iter().map(|d| d.path.clone()).collect();
    let represented_parents: HashSet<_> = nodes
        .iter()
        .filter(|node| node.partition && paths.contains(&dev.join(&node.name)))
        .flat_map(|node| node.parents.iter().map(|parent| dev.join(parent)))
        .collect();
    drives.retain(|drive| !represented_parents.contains(&drive.path));

    Ok(drives)
}

/// Compares device numbers rather than paths, so symlinks, bind mounts and
/// dm-crypt/LVM/RAID layers all resolve to the physical disks underneath.
pub fn destination(source: &Path, folder: &Path) -> Destination {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let Ok(source) = fs::metadata(source) else {
        return Destination::Unknown;
    };
    // Writing next to a disk image never changes the image's own bytes.
    if !source.file_type().is_block_device() {
        return Destination::Separate;
    }
    let Ok(folder) = fs::metadata(folder) else {
        return Destination::Unknown;
    };
    let number = |dev| format!("{}:{}", libc::major(dev), libc::minor(dev));
    destination_at(
        Path::new("/sys/dev/block"),
        &number(source.rdev()),
        &number(folder.dev()),
    )
}

fn destination_at(numbers: &Path, source: &str, folder: &str) -> Destination {
    // Anonymous filesystem numbers (notably multi-device Btrfs) cannot be
    // resolved safely from mountinfo: its source names only one member.
    let (Some(source), Some(folder)) = (
        whole_disks(&numbers.join(source)),
        whole_disks(&numbers.join(folder)),
    ) else {
        return Destination::Unknown;
    };
    if source.is_disjoint(&folder) {
        Destination::Separate
    } else {
        Destination::SameDrive
    }
}

/// Resolve every physical disk, or refuse to certify separation. A partial
/// set is unsafe: an unresolved RAID/device-mapper member may be the source.
fn whole_disks(node: &Path) -> Option<HashSet<PathBuf>> {
    fn visit(node: &Path, disks: &mut HashSet<PathBuf>, depth: usize) -> Option<()> {
        if depth > 16 {
            return None;
        }
        let mut real = fs::canonicalize(node).ok()?;
        if real.join("partition").try_exists().ok()? {
            real = real.parent()?.to_path_buf();
        }
        let layers = fs::read_dir(real.join("slaves")).ok()?;
        let mut leaf = true;
        for layer in layers {
            leaf = false;
            visit(&layer.ok()?.path(), disks, depth.saturating_add(1))?;
        }
        if leaf {
            disks.insert(real);
        }
        Some(())
    }
    let mut disks = HashSet::new();
    visit(node, &mut disks, 0)?;
    (!disks.is_empty()).then_some(disks)
}

pub(crate) fn health(path: &Path) -> Option<(super::Health, String, String)> {
    use std::fmt::Write as _;
    use zbus::{
        blocking::{Connection, Proxy},
        zvariant::{OwnedObjectPath, OwnedValue, Value},
    };
    type Attribute = (
        u8,
        String,
        u16,
        i32,
        i32,
        i32,
        i64,
        i32,
        HashMap<String, OwnedValue>,
    );
    let bus = Connection::system().ok()?;
    let service = "org.freedesktop.UDisks2";
    let object = super::object_path(path).ok()?;
    let block = Proxy::new(
        &bus,
        service,
        object.as_str(),
        "org.freedesktop.UDisks2.Block",
    )
    .ok()?;
    let drive: OwnedObjectPath = block.get_property("Drive").ok()?;
    let options = HashMap::<&str, Value<'_>>::new();
    let nvme = Proxy::new(
        &bus,
        service,
        drive.as_str(),
        "org.freedesktop.UDisks2.NVMe.Controller",
    )
    .ok()?;
    if let Ok(updated) = nvme.get_property::<u64>("SmartUpdated")
        && updated > 0
    {
        let warnings = nvme
            .get_property::<Vec<String>>("SmartCriticalWarning")
            .ok()?;
        let mut verdict = if warnings.is_empty() {
            super::Health::Good
        } else {
            super::Health::Critical
        };
        let mut summary = if warnings.is_empty() {
            "NVMe · no critical warnings reported".into()
        } else {
            format!("NVMe warning · {}", warnings.join(", "))
        };
        if let Ok(t) = nvme.get_property::<u16>("SmartTemperature")
            && t > 0
        {
            write!(
                summary,
                "\n{}",
                crate::drive_check::field(
                    "Temperature",
                    format!("{:.0} °C", f64::from(t) - 273.15)
                )
            )
            .ok();
        }
        let mut raw = format!("SmartUpdated={updated} (Unix time)");
        if let Ok(attrs) = nvme.call::<_, _, std::collections::BTreeMap<String, OwnedValue>>(
            "SmartGetAttributes",
            &(options,),
        ) {
            let (mut spare, mut spare_limit) = (None, None);
            for (key, v) in attrs {
                match key.as_str() {
                    "avail_spare" => spare = u8::try_from(&v).ok(),
                    "spare_thresh" => spare_limit = u8::try_from(&v).ok(),
                    "percent_used" => {
                        if let Ok(n) = u8::try_from(&v) {
                            if n >= 90 {
                                verdict.raise(super::Health::Warning);
                            }
                            write!(
                                summary,
                                "\n{}",
                                crate::drive_check::field(
                                    "Estimated endurance used",
                                    format!("{n}%")
                                )
                            )
                            .ok();
                        }
                    }
                    "media_errors" => {
                        if let Ok(n) = u64::try_from(&v) {
                            if n > 0 {
                                verdict.raise(super::Health::Warning);
                            }
                            write!(
                                summary,
                                "\n{}",
                                crate::drive_check::field("Media errors", n)
                            )
                            .ok();
                        }
                    }
                    _ => {}
                }
                write!(raw, "\n{key} · {v:?}").ok();
            }
            if spare
                .zip(spare_limit)
                .is_some_and(|(left, limit)| left <= limit)
            {
                verdict.raise(super::Health::Warning);
            }
        }
        return Some((verdict, summary, raw));
    }
    let ata = Proxy::new(
        &bus,
        service,
        drive.as_str(),
        "org.freedesktop.UDisks2.Drive.Ata",
    )
    .ok()?;
    if !ata.get_property::<bool>("SmartEnabled").ok()? {
        return None;
    }
    let updated = ata.get_property::<u64>("SmartUpdated").ok()?;
    if updated == 0 {
        return None;
    }
    let failing = ata.get_property::<bool>("SmartFailing").ok()?;
    let mut verdict = if failing {
        super::Health::Critical
    } else {
        super::Health::Good
    };
    let mut summary = if failing {
        "SMART · drive predicts failure".to_owned()
    } else {
        "SMART · no failure predicted".to_owned()
    };
    if let Ok(t) = ata.get_property::<f64>("SmartTemperature")
        && t > 0.0
    {
        write!(
            summary,
            "\n{}",
            crate::drive_check::field("Temperature", format!("{:.0} °C", t - 273.15))
        )
        .ok();
    }
    if let Ok(n) = ata.get_property::<i64>("SmartNumBadSectors")
        && n >= 0
    {
        if n > 0 {
            verdict.raise(super::Health::Warning);
        }
        write!(summary, "\n{}", crate::drive_check::field("Bad sectors", n)).ok();
    }
    let mut raw = format!("SmartUpdated={updated} (Unix time)");
    if let Ok(attrs) = ata.call::<_, _, Vec<Attribute>>("SmartGetAttributes", &(options,)) {
        for (id, name, _, value, worst, threshold, _, _, _) in attrs {
            write!(
                raw,
                "\n{id} {name} · {value} / worst {worst} / threshold {threshold}"
            )
            .ok();
        }
    }
    Some((verdict, summary, raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    struct Fixture(tempfile::TempDir);
    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().to_path_buf();
            fs::create_dir_all(root.join("sys")).unwrap();
            fs::create_dir_all(root.join("dev/disk/by-label")).unwrap();
            fs::create_dir_all(root.join("udev")).unwrap();
            fs::write(
                root.join("mountinfo"),
                "1 0 0:1 / / rw - rootfs rootfs rw\n",
            )
            .unwrap();
            Self(directory)
        }
        fn write(&self, path: &str, value: &str) {
            let path = self.0.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }
        fn disk(&self, name: &str, number: &str, sectors: &str) {
            self.write(&format!("devices/{name}/size"), sectors);
            self.write(&format!("devices/{name}/dev"), number);
            self.write(&format!("devices/{name}/queue/logical_block_size"), "4096");
            symlink(
                self.0.path().join(format!("devices/{name}")),
                self.0.path().join(format!("sys/{name}")),
            )
            .unwrap();
            self.write(&format!("dev/{name}"), "");
        }
        fn discover(&self) -> std::io::Result<Vec<Drive>> {
            discover_at(
                &self.0.path().join("sys"),
                &self.0.path().join("dev"),
                &self.0.path().join("mountinfo"),
                &self.0.path().join("udev"),
            )
        }
    }

    #[test]
    fn phones_and_cameras_are_listed_but_storage_and_other_devices_are_not() {
        let root = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        // An Android phone (MTP over the still-image class).
        write("1-2/manufacturer", "Unihertz\n");
        write("1-2/product", "F21 Pro\n");
        write("1-2:1.0/bInterfaceClass", "06\n");
        write("1-2:1.0/interface", "MTP\n");
        // A phone exposing MTP on a vendor class, with a hostile name.
        write(
            "1-5/product",
            "Phone\u{1b}[2J with a very long name that keeps going and going and going past the limit",
        );
        write("1-5:1.0/bInterfaceClass", "ff\n");
        write("1-5:1.0/interface", "mtp\n");
        // A USB stick (mass storage) and a Wi-Fi adapter.
        write("1-3/product", "USB Flash Disk\n");
        write("1-3:1.0/bInterfaceClass", "08\n");
        write("1-4/product", "Wireless_Device\n");
        write("1-4:1.0/bInterfaceClass", "e0\n");
        let phones = phones_at(root.path());
        assert_eq!(phones.len(), 2);
        assert_eq!(phones[0].name, "Unihertz F21 Pro");
        assert!(
            phones
                .iter()
                .all(|p| p.phone && !p.scannable() && p.size == 0)
        );
        assert!(!phones[1].name.contains('\u{1b}'));
        assert!(phones[1].name.chars().count() <= MAX_PHONE_NAME);
        assert_eq!(phones_at(&root.path().join("missing")), Vec::<Drive>::new());
    }

    #[test]
    fn recovery_folders_on_the_scanned_physical_disk_are_detected() {
        let f = Fixture::new();
        fs::create_dir_all(f.0.path().join("numbers")).unwrap();
        let node = |name: &str, number: &str| {
            f.write(&format!("devices/{name}/dev"), number);
            if name.contains('/') {
                f.write(&format!("devices/{name}/partition"), "1");
            } else {
                fs::create_dir_all(f.0.path().join(format!("devices/{name}/slaves"))).unwrap();
            }
            let short = name.rsplit('/').next().unwrap();
            symlink(
                f.0.path().join(format!("devices/{name}")),
                f.0.path().join(format!("sys/{short}")),
            )
            .unwrap();
            symlink(
                f.0.path().join(format!("devices/{name}")),
                f.0.path().join(format!("numbers/{number}")),
            )
            .unwrap();
        };
        node("sda", "8:0");
        node("sda/sda1", "8:1");
        node("sda/sda2", "8:2");
        node("sdb", "8:16");
        node("sdb/sdb1", "8:17");
        // An encrypted volume opened from the second partition of sda.
        node("dm-90", "253:90");
        fs::create_dir_all(f.0.path().join("devices/dm-90/slaves")).unwrap();
        symlink(
            f.0.path().join("devices/sda/sda2"),
            f.0.path().join("devices/dm-90/slaves/sda2"),
        )
        .unwrap();
        f.write(
            "mountinfo",
            "40 1 0:42 / /home rw - btrfs /dev/dm-90 rw\n41 1 0:43 / /mnt/sdb rw - btrfs /dev/sdb1 rw\n",
        );
        let check = |source, folder| destination_at(&f.0.path().join("numbers"), source, folder);
        assert_eq!(check("8:0", "8:1"), Destination::SameDrive);
        assert_eq!(check("8:1", "8:2"), Destination::SameDrive);
        assert_eq!(check("8:1", "253:90"), Destination::SameDrive);
        assert_eq!(check("8:17", "0:42"), Destination::Unknown);
        assert_eq!(check("8:2", "0:42"), Destination::Unknown);
        assert_eq!(check("8:16", "0:43"), Destination::Unknown);
        assert_eq!(check("8:17", "8:1"), Destination::Separate);
        assert_eq!(check("8:1", "0:99"), Destination::Unknown);

        // A missing member must invalidate the entire topology, even if a
        // healthy member was already resolved to a different physical disk.
        symlink(
            f.0.path().join("missing-device"),
            f.0.path().join("devices/dm-90/slaves/missing"),
        )
        .unwrap();
        assert_eq!(check("8:17", "253:90"), Destination::Unknown);
        fs::remove_file(f.0.path().join("devices/dm-90/slaves/missing")).unwrap();
        // Missing topology metadata must not be interpreted as a physical leaf.
        fs::remove_dir(f.0.path().join("devices/sdb/slaves")).unwrap();
        assert_eq!(check("8:17", "8:1"), Destination::Unknown);
        // A cyclic layer graph is incomplete, not a separate physical drive.
        symlink(
            f.0.path().join("devices/dm-90"),
            f.0.path().join("devices/dm-90/slaves/cycle"),
        )
        .unwrap();
        assert_eq!(check("8:1", "253:90"), Destination::Unknown);
    }

    #[test]
    fn disk_images_are_never_overwritten_by_recovery() {
        let folder = tempfile::tempdir().unwrap();
        let image = folder.path().join("image");
        fs::write(&image, b"image").unwrap();
        let result = destination(&image, folder.path());
        assert_eq!(result, Destination::Separate);
        assert_eq!(
            destination(Path::new("/nonexistent/reclaim-source"), Path::new("/")),
            Destination::Unknown
        );
    }

    #[test]
    fn a_usb_disk_appears_once_using_its_named_scannable_volume() {
        let f = Fixture::new();
        f.disk("sdb", "8:16", "120000");
        f.write("devices/sdb/device/model", "SanDisk 3.2Gen1");
        f.write("udev/b8:16", "E:ID_BUS=usb\n");
        f.write("devices/sdb/sdb1/size", "119000");
        f.write("devices/sdb/sdb1/dev", "8:17");
        f.write("devices/sdb/sdb1/partition", "1");
        symlink(
            f.0.path().join("devices/sdb/sdb1"),
            f.0.path().join("sys/sdb1"),
        )
        .unwrap();
        f.write("dev/sdb1", "");
        f.write(
            "mountinfo",
            "30 1 8:17 / /run/media/user/HBCD_PE_X64 rw - vfat /dev/sdb1 rw\n",
        );
        f.write("udev/b8:17", "E:ID_FS_LABEL_ENC=HBCD_PE_X64\n");
        let rows = f.discover().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].path.ends_with("sdb1"));
        assert_eq!(rows[0].size, 119_000 * 512);
        assert_eq!(rows[0].name, "HBCD_PE_X64");
        assert!(rows[0].mounted);
    }

    #[test]
    fn sizes_sector_alignment_labels_and_layered_mounts() {
        let f = Fixture::new();
        f.disk("nvme0n1", "259:0", "10000");
        f.write("devices/nvme0n1/device/model", "  Test SSD  ");
        f.write("devices/nvme0n1/nvme0n1p1/size", "9000");
        f.write("devices/nvme0n1/nvme0n1p1/dev", "259:1");
        f.write("devices/nvme0n1/nvme0n1p1/partition", "1");
        symlink(
            f.0.path().join("devices/nvme0n1/nvme0n1p1"),
            f.0.path().join("sys/nvme0n1p1"),
        )
        .unwrap();
        f.write("dev/nvme0n1p1", "");
        f.disk("dm-0", "253:0", "8000");
        f.write("devices/dm-0/dm/uuid", "CRYPT-LUKS2-test");
        f.write("devices/dm-0/slaves/nvme0n1p1", "");
        f.write(
            "mountinfo",
            "30 1 253:0 / /media/My\\040Photos rw - ext4 /dev/mapper/photos rw\n",
        );
        symlink(
            f.0.path().join("dev/dm-0"),
            f.0.path().join("dev/disk/by-label/תמונות\\x20חדשות"),
        )
        .unwrap();
        f.write("udev/b259:1", "E:ID_FS_TYPE=crypto_LUKS\n");
        let rows = super::super::nest(f.discover().unwrap());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.mounted));
        assert!(!rows.iter().any(|row| row.path.ends_with("nvme0n1")));
        let partition = rows
            .iter()
            .find(|row| row.path.ends_with("nvme0n1p1"))
            .unwrap();
        assert!(partition.encrypted);
        // Its dm-crypt mapping is open, so it is not reported as locked.
        assert!(partition.unlocked);
        assert_eq!(
            partition.location,
            "Encrypted and unlocked: choose the volume inside"
        );
        assert_eq!(partition.size, 9000 * 512); // sysfs units, not 4096-byte sectors
        assert_eq!(partition.sector_size, 4096);
        let unlocked = rows.iter().find(|row| row.path.ends_with("dm-0")).unwrap();
        assert_eq!(unlocked.name, "תמונות חדשות");
        assert!(!unlocked.encrypted);
        assert_eq!(unlocked.kind, "Unlocked volume");
        assert_eq!(unlocked.location, "Mounted at /media/My Photos");
        // The opened volume is listed right under the container it came from.
        assert_eq!(unlocked.parent.as_ref(), Some(&partition.path));
        assert!(partition.parent.is_none());
        assert!(rows[0].path.ends_with("nvme0n1p1") && rows[1].path.ends_with("dm-0"));
        assert!(!rows.iter().any(|row| row.system));
    }

    #[test]
    fn the_running_system_volume_is_flagged_and_locked_containers_stay_locked() {
        let f = Fixture::new();
        f.disk("sda", "8:0", "4000");
        f.write("devices/sda/sda1/size", "2000");
        f.write("devices/sda/sda1/dev", "8:1");
        f.write("devices/sda/sda1/partition", "1");
        symlink(
            f.0.path().join("devices/sda/sda1"),
            f.0.path().join("sys/sda1"),
        )
        .unwrap();
        f.write("dev/sda1", "");
        f.write("devices/sda/sda2/size", "1000");
        f.write("devices/sda/sda2/dev", "8:2");
        f.write("devices/sda/sda2/partition", "1");
        symlink(
            f.0.path().join("devices/sda/sda2"),
            f.0.path().join("sys/sda2"),
        )
        .unwrap();
        f.write("dev/sda2", "");
        f.write("udev/b8:2", "E:ID_FS_TYPE=crypto_LUKS\n");
        f.write("mountinfo", "30 1 8:1 / / rw - ext4 /dev/sda1 rw\n");
        let rows = f.discover().unwrap();
        let root = rows.iter().find(|row| row.path.ends_with("sda1")).unwrap();
        assert!(root.system);
        let locked = rows.iter().find(|row| row.path.ends_with("sda2")).unwrap();
        assert!(locked.encrypted && !locked.unlocked && !locked.system);
        assert_eq!(locked.location, "Encrypted: unlock in Disks, then refresh");
        // Btrfs reports an anonymous device number for its subvolume mounts.
        f.write("mountinfo", "30 1 0:42 /@ / rw - btrfs /dev/sda1 rw\n");
        let rows = f.discover().unwrap();
        let root = rows.iter().find(|row| row.path.ends_with("sda1")).unwrap();
        assert!(root.system && root.mounted);
        assert_eq!(root.location, "Mounted at /");
    }

    #[test]
    fn optional_metadata_is_not_a_dependency_and_invalid_sizes_are_omitted() {
        let f = Fixture::new();
        f.disk("sda", "8:0", "2048");
        f.disk("loop0", "7:0", "1000");
        f.disk("zram0", "252:0", "1000");
        f.disk("sr0", "11:0", "1000");
        f.disk("sdb", "8:16", "0");
        f.disk("sdc", "8:32", "18446744073709551615");
        f.disk("sdd", "8:48", "invalid");
        f.write("devices/sda/queue/logical_block_size", "123");
        fs::remove_dir_all(f.0.path().join("udev")).unwrap();
        fs::remove_dir_all(f.0.path().join("dev/disk")).unwrap();
        let rows = f.discover().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].size, 1_048_576);
        assert_eq!(rows[0].sector_size, 512);
        assert!(!rows[0].mounted);
        fs::remove_file(f.0.path().join("mountinfo")).unwrap();
        f.discover().unwrap_err();
    }
    #[test]
    #[ignore = "reads the host kernel inventory; requires Linux sysfs/procfs"]
    fn live_native_discovery_smoke() {
        let rows = discover().expect("native kernel inventory");
        for row in &rows {
            assert!(row.path.starts_with("/dev"));
            assert!(row.size > 0);
            assert!(row.sector_size.is_power_of_two());
            assert!(
                !row.path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("loop")
            );
        }
        eprintln!("Native discovery: {} disk/volume entries", rows.len());
    }
    #[test]
    fn escaped_names_keep_unicode_and_malformed_sequences() {
        assert_eq!(
            unescape(r"/media/תמונות\040חדשות\134", true),
            "/media/תמונות חדשות\\"
        );
        assert_eq!(unescape(r"Photos\x20\xd7\x90", false), "Photos א");
        assert_eq!(unescape(r"bad\xZZ", false), r"bad\xZZ");
        assert_eq!(unescape(r"bad\777", true), r"bad\777");
    }
}
