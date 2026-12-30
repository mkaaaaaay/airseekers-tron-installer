//! Which Tron this is: the boards the vendor system reported, read from its logs in the backup. The logs may be
//! gone or empty, so everything here is optional and nothing is guessed.

use super::identity::firmware_number;
use ext4_view::Ext4;

/// Logs of the vendor stack on the oem partition, newest first after a rotation.
const RTK_LOGS: [&str; 3] = ["/log/base.log", "/log/base.log.1", "/log/base.log.2"];
const BATTERY_LOGS: [&str; 3] = ["/log/logic.log", "/log/logic.log.1", "/log/logic.log.2"];
/// The system journal on rootfs: one folder per machine id.
const JOURNAL: &str = "/var/log/journal";
/// Larger logs are left out; the vendor stack rotates far below this.
const MAX_LOG: u64 = 64 << 20;

/// The RTK board takes corrections from the host since this firmware.
const NETWORK_RTK: [u32; 3] = [0, 9, 42];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Device {
    pub rtk: Option<String>,
    pub battery: Option<String>,
    pub modem: Option<Modem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modem {
    Eg25,
    Ec200a,
    /// Another Quectel modem, by its USB product id.
    Other(u16),
}

/// What the RTK board can do about corrections over the internet.
#[derive(Debug, PartialEq, Eq)]
pub enum Corrections {
    Network,
    /// The right board with firmware that is too old.
    AfterUpdate,
    /// An older board: another chip, no update helps.
    StationOnly,
    Unknown,
}

impl std::fmt::Display for Modem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Modem::Eg25 => f.write_str("EG25-G"),
            Modem::Ec200a => f.write_str("EC200A"),
            Modem::Other(id) => write!(f, "Quectel 2c7c:{id:04x}"),
        }
    }
}

impl Device {
    pub fn read(rootfs: Option<&Ext4>, oem: Option<&Ext4>) -> Self {
        let newest = |logs: &[&str], key: &[u8]| {
            let oem = oem?;
            logs.iter()
                .find_map(|path| last_version(&log(oem, path)?, key))
        };
        Device {
            rtk: newest(&RTK_LOGS, b" rtk version:"),
            battery: newest(&BATTERY_LOGS, b" bms_version: v"),
            modem: rootfs.and_then(modem),
        }
    }

    pub fn corrections(&self) -> Corrections {
        match self.rtk.as_deref().and_then(firmware_number) {
            None => Corrections::Unknown,
            Some(v) if v[..] >= NETWORK_RTK[..] => Corrections::Network,
            Some(v) if v[..] >= NETWORK_RTK[..2] => Corrections::AfterUpdate,
            Some(_) => Corrections::StationOnly,
        }
    }

    /// The boards for the line on the screen and for a report; no serial, no address.
    pub fn boards(&self) -> String {
        let or = |v: Option<String>| v.unwrap_or_else(|| "?".into());
        format!(
            "RTK {}, battery {}, modem {}",
            or(self.rtk.clone()),
            or(self.battery.clone()),
            or(self.modem.map(|m| m.to_string()))
        )
    }
}

/// The journal reserves its space ahead, so its files have parts that were never written.
fn log(fs: &Ext4, path: &str) -> Option<Vec<u8>> {
    let meta = fs.symlink_metadata(path).ok()?;
    (meta.file_type().is_regular_file() && meta.len() <= MAX_LOG)
        .then(|| fs.read_sparse(path).ok())
        .flatten()
}

/// What follows each `key`, from the end of the log to its start.
fn after<'a>(log: &'a [u8], key: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    memchr::memmem::rfind_iter(log, key).map(move |at| &log[at + key.len()..])
}

/// The last version written after `key`. A board that does not answer is logged as 0.0.0.
fn last_version(log: &[u8], key: &[u8]) -> Option<String> {
    after(log, key).find_map(|rest| {
        let len = rest
            .iter()
            .take(24)
            .take_while(|b| b.is_ascii_digit() || **b == b'.')
            .count();
        let v = std::str::from_utf8(&rest[..len]).ok()?;
        let number = firmware_number(v)?;
        (number.len() == 3 && number.iter().any(|n| *n > 0)).then(|| v.to_string())
    })
}

/// The kernel names the modem in the journal at each start; short messages are stored as plain text.
fn modem(rootfs: &Ext4) -> Option<Modem> {
    let folders = |dir: &str| {
        let mut names: Vec<String> = rootfs
            .read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.file_name().as_str().ok()?.to_string()))
            .filter(|n| n != "." && n != "..")
            .collect();
        names.sort();
        names
    };
    folders(JOURNAL).iter().find_map(|machine| {
        let dir = format!("{JOURNAL}/{machine}");
        folders(&dir)
            .iter()
            .filter(|name| name.starts_with("system"))
            .find_map(|name| modem_in(&log(rootfs, &format!("{dir}/{name}"))?))
    })
}

fn modem_in(journal: &[u8]) -> Option<Modem> {
    after(journal, b"idVendor=2c7c, idProduct=").find_map(|rest| {
        let id = std::str::from_utf8(rest.get(..4)?).ok()?;
        Some(match u16::from_str_radix(id, 16).ok()? {
            0x0125 => Modem::Eg25,
            0x6005 => Modem::Ec200a,
            other => Modem::Other(other),
        })
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tron::rootfs::{
        self,
        tests::{ext4_from, fallocate},
    };
    use std::path::Path;

    /// The journal file that gets space it never wrote, as on a real Tron.
    const RESERVED: &str = "var/log/journal/0123456789abcdef/system@1.journal";

    fn read(build: impl FnOnce(&Path, &Path)) -> Device {
        let dir = tempfile::tempdir().unwrap();
        let (root, oem) = (dir.path().join("root"), dir.path().join("oem"));
        let journal = root.join("var/log/journal/0123456789abcdef");
        std::fs::create_dir_all(&journal).unwrap();
        std::fs::create_dir_all(oem.join("log")).unwrap();
        build(&journal, &oem.join("log"));
        let open = |tree: &Path, name: &str| {
            let img = dir.path().join(name);
            ext4_from(tree, &img);
            if tree.join(RESERVED).exists() {
                fallocate(&img, &format!("/{RESERVED}"), 7);
            }
            rootfs::open(&img, 0).unwrap()
        };
        Device::read(Some(&open(&root, "root.img")), Some(&open(&oem, "oem.img")))
    }

    #[test]
    fn the_last_report_of_each_board_counts() {
        let d = read(|journal, log| {
            std::fs::write(
                log.join("base.log"),
                "I x: rtk version:0.9.33 --- a.cpp:1\nI x: rtk version:0.9.50 --- a.cpp:1\n\
                 I x: rtk station version: 0.9.51\nI x: rtk version:0.9.",
            )
            .unwrap();
            std::fs::write(log.join("base.log.1"), "I x: rtk version:0.8.24 \n").unwrap();
            std::fs::write(log.join("logic.log"), "D x: bms_version: v0.0.0 ---\n").unwrap();
            std::fs::write(
                log.join("logic.log.1"),
                "D x: bms_version: v1.17.0 ---\nD x: bms_version: v1.18.0 ---\nD x: bms_version: v0.0.0 -\n",
            )
            .unwrap();
            std::fs::write(journal.join("system.journal"), "nothing here").unwrap();
            std::fs::write(
                journal.join("system@1.journal"),
                b"\0\xffMESSAGE=usb 1-1: New USB device found, idVendor=2ecc, idProduct=3001, bcdDevice= 0.00\0\
                  MESSAGE=usb 1-1: New USB device found, idVendor=2c7c, idProduct=6005, bcdDevice= 3.18\0",
            )
            .unwrap();
        });
        assert_eq!(d.boards(), "RTK 0.9.50, battery 1.18.0, modem EC200A");
        assert_eq!(d.corrections(), Corrections::Network);
    }

    #[test]
    fn missing_logs_stay_unknown() {
        let d = read(|_, _| {});
        assert_eq!(d, Device::default());
        assert_eq!(d, Device::read(None, None));
        assert_eq!(d.boards(), "RTK ?, battery ?, modem ?");
        assert_eq!(d.corrections(), Corrections::Unknown);
    }

    #[test]
    fn corrections_follow_the_rtk_board() {
        for (version, want) in [
            ("0.7.32", Corrections::StationOnly),
            ("0.8.32", Corrections::StationOnly),
            ("0.9.33", Corrections::AfterUpdate),
            ("0.9.41", Corrections::AfterUpdate),
            ("0.9.42", Corrections::Network),
            ("0.9.57", Corrections::Network),
            ("0.10.1", Corrections::Network),
        ] {
            let d = Device {
                rtk: Some(version.into()),
                ..Device::default()
            };
            assert_eq!(d.corrections(), want, "{version}");
        }
    }

    #[test]
    fn modems_by_usb_id() {
        let m = |id: &str| modem_in(format!("idVendor=2c7c, idProduct={id}, bcd").as_bytes());
        assert_eq!(m("0125"), Some(Modem::Eg25));
        assert_eq!(m("6005"), Some(Modem::Ec200a));
        assert_eq!(m("0800").unwrap().to_string(), "Quectel 2c7c:0800");
        assert_eq!(m("zz"), None);
        assert_eq!(modem_in(b"idVendor=2c7c, idProduct=01"), None);
    }
}
