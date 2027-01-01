//! The checks before anything is written, run on the backup. Each failed technical check is a Stop: the run ends
//! before writing and the backup stays.

use super::device::{Corrections, Device, Modem};
use super::fit::{self, Boot};
use super::gpt::{self, Entry};
use super::identity;
use super::rootfs::{self, Kind};
use crate::mower::{Finding, Part};
use anyhow::{Context, Result};
use ext4_view::Ext4;

/// What the signed tables say about known devices.
pub struct Known {
    /// Partition tables seen on Trons; the device must match one exactly.
    pub tables: Vec<Vec<Part>>,
    /// Vendor parts the new system cannot run without (paths from /).
    pub required: Vec<String>,
    /// Vendor parts taken along when present.
    pub optional: Vec<String>,
    /// Vendor versions (folder names under /userdata/RobotData/upgrade) the parts were checked on.
    pub vendor_versions: Vec<String>,
}

impl Known {
    /// Required and optional parts together.
    pub fn parts(&self) -> Vec<String> {
        self.required
            .iter()
            .chain(&self.optional)
            .cloned()
            .collect()
    }
}

#[derive(Default)]
pub struct Checked {
    pub table: Vec<Entry>,
    pub boot: Option<Boot>,
    pub findings: Vec<Finding>,
}

impl Checked {
    fn stop(&mut self, code: &str, details: impl Into<String>) {
        self.findings.push(Finding::Stop {
            code: code.into(),
            details: details.into(),
        });
    }
    fn warn(&mut self, code: &str, details: impl Into<String>) {
        self.findings.push(Finding::Warn {
            code: code.into(),
            details: details.into(),
        });
    }
    fn info(&mut self, code: &str, details: impl Into<String>) {
        self.findings.push(Finding::Info {
            code: code.into(),
            details: details.into(),
        });
    }
    pub fn stopped(&self) -> bool {
        self.findings
            .iter()
            .any(|f| matches!(f, Finding::Stop { .. }))
    }
}

/// Board firmware MowBite OS drives with, per mcu_bin folder of the vendor stack ("chassis", "cutter").
pub struct Firmware {
    pub boards: Vec<(String, Vec<String>)>,
    /// Older pairs "<cutter>/<chassis>" the owner may measure in the app; empty for an OS without them.
    pub measurable: Vec<String>,
}

/// The lists `<board>_firmware: ["0.6.34", …]` and `measurable_firmware` (one line each) of the Tron platform file.
pub fn firmware_lists(yaml: &str) -> Result<Firmware> {
    let mut boards = Vec::new();
    for board in BOARDS {
        let key = format!("{board}_firmware:");
        let lines: Vec<&str> = yaml
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix(key.as_str()))
            .collect();
        let [list] = lines[..] else {
            anyhow::bail!("{key} {} times in the platform file", lines.len());
        };
        let list: Vec<String> =
            serde_json::from_str(list.trim()).with_context(|| format!("{key} is no list"))?;
        anyhow::ensure!(
            !list.is_empty() && list.iter().all(|v| identity::firmware_number(v).is_some()),
            "{key} {list:?}"
        );
        boards.push((board.to_string(), list));
    }
    let key = "measurable_firmware:";
    let lines: Vec<&str> = yaml
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix(key))
        .collect();
    let measurable: Vec<String> = match lines[..] {
        [] => Vec::new(),
        [list] => serde_json::from_str(list.trim()).with_context(|| format!("{key} is no list"))?,
        _ => anyhow::bail!("{key} {} times in the platform file", lines.len()),
    };
    let pair = |entry: &String| {
        let parts: Vec<&str> = entry.split('/').collect();
        parts.len() == 2 && parts.iter().all(|v| identity::firmware_number(v).is_some())
    };
    anyhow::ensure!(measurable.iter().all(pair), "{key} {measurable:?}");
    Ok(Firmware { boards, measurable })
}

/// mcu_bin folders of the vendor stack and key prefixes in the platform file: motor board and blade board.
const BOARDS: [&str; 2] = ["chassis", "cutter"];

/// The vendor stack flashes its own board firmware while it runs. Older than every listed one: the owner updates
/// the vendor system first, else MowBite OS would not drive. Newer and not listed, or an older pair the OS lets the
/// owner measure: driving stays locked until the measurement in the app, so the owner says yes first.
pub fn check_firmware(
    c: &mut Checked,
    oem: Result<Ext4>,
    version: Option<&str>,
    fw: &Firmware,
    device: &Device,
) {
    let mut seen = vec![format!("vendor {}", version.unwrap_or("?"))];
    match (version, oem) {
        (None, _) => c.warn("tron.firmware_unknown", "no vendor version"),
        (_, Err(e)) => c.warn("tron.firmware_unknown", format!("{e:#}")),
        (Some(version), Ok(oem)) => {
            let target = |board| identity::board_target(&oem, version, board).unwrap_or_default();
            let pair = format!("{}/{}", target("cutter"), target("chassis"));
            let measurable = fw.measurable.contains(&pair);
            for (board, listed) in &fw.boards {
                let Some(target) = identity::board_target(&oem, version, board) else {
                    seen.push(format!("{board} ?"));
                    c.warn(
                        "tron.firmware_unknown",
                        format!("{board}: no mcu_bin/{board}/latest.bin"),
                    );
                    continue;
                };
                seen.push(format!("{board} {target}"));
                if listed.contains(&target) {
                    continue;
                }
                let t = identity::firmware_number(&target);
                let what = format!("{board} {target}, measured: {}", listed.join(", "));
                if listed.iter().all(|l| identity::firmware_number(l) > t) {
                    if measurable {
                        c.warn("tron.firmware_measure", what);
                    } else {
                        c.stop("tron.firmware_old", what);
                    }
                } else {
                    c.warn("tron.firmware_new", what);
                }
            }
        }
    }
    // A stand nobody reported yet: the owner is asked to send it, nothing is sent from here.
    if c.findings
        .iter()
        .any(|f| matches!(f, Finding::Warn { code, .. } if REPORTED.contains(&code.as_str())))
    {
        seen.push(device.boards());
        c.info("tron.report", seen.join(", "));
    }
}

/// Tells the owner which Tron this is and what its boards mean for MowBite OS. Without corrections over the
/// internet the owner needs the station, so that is agreed to before the install.
pub fn check_device(c: &mut Checked, version: Option<&str>, device: &Device) {
    let version = version.unwrap_or("?");
    c.info(
        "tron.which",
        format!("vendor {version}, {}", device.boards()),
    );
    let rtk = device.rtk.clone().unwrap_or_default();
    match device.corrections() {
        Corrections::Network => c.info("tron.rtk_network", rtk),
        Corrections::AfterUpdate => c.warn("tron.rtk_update", rtk),
        Corrections::StationOnly => c.warn("tron.rtk_station", rtk),
        Corrections::Unknown => c.info("tron.rtk_unknown", rtk),
    }
    match device.modem {
        Some(known @ (Modem::Eg25 | Modem::Ec200a)) => {
            c.info("tron.modem_known", known.to_string())
        }
        Some(other) => c.info("tron.modem_other", other.to_string()),
        None => c.info("tron.modem_unknown", ""),
    }
}

/// Warnings that mean the tables or the firmware lists lack this Tron's stand.
const REPORTED: [&str; 3] = [
    "tron.vendor_unknown",
    "tron.firmware_new",
    "tron.firmware_unknown",
];

/// `start`: the first sectors of the flash (at least gpt::PRIMARY_SECTORS), `boot`: the whole boot partition,
/// `rootfs`: the saved rootfs partition.
pub fn check(start: &[u8], boot: &[u8], rootfs: Result<Ext4>, known: &Known) -> Checked {
    let mut c = Checked::default();
    check_table(&mut c, start, known);
    match fit::read_boot(boot) {
        Ok(b) => {
            check_boot(&mut c, &b);
            c.boot = Some(b);
        }
        Err(e) => c.stop("tron.boot_unreadable", format!("{e:#}")),
    }
    if let Some(release) = c.boot.as_ref().map(|b| b.kernel_release.clone()) {
        check_rootfs(&mut c, rootfs, &release, known);
    }
    c
}

fn check_table(c: &mut Checked, start: &[u8], known: &Known) {
    match gpt::parse_primary(start) {
        Ok(t) => c.table = t,
        Err(e) => return c.stop("tron.table_unreadable", format!("{e:#}")),
    }
    let parts: Vec<Part> = c.table.iter().map(|e| e.part.clone()).collect();
    if !known.tables.contains(&parts) {
        let seen: Vec<String> = parts
            .iter()
            .map(|p| format!("{} {}-{}", p.name, p.first_sector, p.last_sector))
            .collect();
        c.stop("tron.table_unknown", seen.join(", "));
    }
}

fn check_boot(c: &mut Checked, b: &Boot) {
    if b.signed {
        c.stop(
            "tron.boot_signed",
            "the loader checks signatures; a changed rootfs may not start",
        );
    }
    let args: Vec<&str> = b.bootargs.split_whitespace().collect();
    if args.contains(&"ro") {
        c.stop("tron.root_read_only", b.bootargs.clone());
    }
    if args
        .iter()
        .any(|a| a.contains("verity") || a.starts_with("dm-mod.") || a.starts_with("dm="))
    {
        c.stop("tron.root_verified", b.bootargs.clone());
    }
    // Linux matches a PARTUUID given in part by its start; it must name the rootfs partition and only that.
    let root = args
        .iter()
        .find_map(|a| a.strip_prefix("root=PARTUUID="))
        .map(str::to_ascii_lowercase);
    let hits: Vec<&str> = match &root {
        Some(r) if !r.is_empty() => c
            .table
            .iter()
            .filter(|e| e.uuid.starts_with(r.as_str()))
            .map(|e| e.part.name.as_str())
            .collect(),
        _ => Vec::new(),
    };
    if hits != ["rootfs"] {
        c.stop("tron.root_elsewhere", format!("{} -> {hits:?}", b.bootargs));
    }
}

fn check_rootfs(c: &mut Checked, rootfs: Result<Ext4>, release: &str, known: &Known) {
    let fs = match rootfs {
        Ok(fs) => fs,
        Err(e) => return c.stop("tron.rootfs_unreadable", format!("{e:#}")),
    };
    if fs.symlink_metadata("/workspace").is_err() {
        return c.stop("tron.no_vendor_system", "no /workspace");
    }
    match identity::vendor_version(&fs) {
        Some(v) if known.vendor_versions.contains(&v) => {}
        other => c.warn("tron.vendor_unknown", other.unwrap_or_default()),
    }
    match rootfs::module_dirs(&fs) {
        Ok(dirs) => {
            if !dirs.iter().any(|d| d == release) {
                c.stop(
                    "tron.modules_missing",
                    format!("no {}/{release}, found {dirs:?}", rootfs::MODULES),
                );
            }
            for other in dirs.iter().filter(|d| *d != release) {
                c.info(
                    "tron.modules_ignored",
                    format!("{}/{other}", rootfs::MODULES),
                );
            }
        }
        Err(e) => c.stop("tron.modules_missing", format!("{e:#}")),
    }
    let want = format!("{release} ");
    let parts = known.parts();
    for (part, required) in known
        .required
        .iter()
        .map(|p| (p, true))
        .chain(known.optional.iter().map(|p| (p, false)))
    {
        let entries = match rootfs::take(&fs, part, &parts) {
            Ok(e) => e,
            Err(e) if rootfs::is_outside_link(&e) => {
                if required {
                    c.stop("tron.part_link", format!("{e:#}"));
                } else {
                    c.info("tron.optional_left_out", format!("{e:#}"));
                }
                continue;
            }
            Err(e) if rootfs::is_unwritten(&e) => {
                if required {
                    c.stop("tron.part_unwritten", format!("{e:#}"));
                } else {
                    c.info("tron.optional_unwritten", format!("{e:#}"));
                }
                continue;
            }
            Err(e) if required => {
                c.stop("tron.part_missing", format!("{e:#}"));
                continue;
            }
            Err(_) => {
                c.info("tron.optional_missing", part.clone());
                continue;
            }
        };
        for e in entries
            .iter()
            .filter(|e| e.path.ends_with(".ko") && matches!(e.kind, Kind::File { .. }))
        {
            let magic = rootfs::read(&fs, &e.path)
                .ok()
                .and_then(|d| rootfs::vermagic(&d));
            if !magic.as_deref().is_some_and(|m| m.starts_with(&want)) {
                c.stop(
                    "tron.module_other_kernel",
                    format!("{}: {magic:?}, kernel {release}", e.path),
                );
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tron::fit::tests::{KERNEL, boot_partition};
    use crate::tron::gpt::tests::{ROOTFS_UUID, image};
    use crate::tron::rootfs::tests::{GOOD_VERMAGIC, ext4_from, fallocate, vendor_tree};
    use std::path::Path;

    const BOOTARGS: &str = "console=ttyFIQ0 root=PARTUUID=614e0000-0000 rw rootwait";

    fn table() -> Vec<u8> {
        image(&[
            ("boot", 32768, 557055, [7; 16]),
            ("rootfs", 13664256, 47218687, ROOTFS_UUID),
        ])
    }

    fn known() -> Known {
        Known {
            tables: vec![vec![
                Part {
                    name: "boot".into(),
                    first_sector: 32768,
                    last_sector: 557055,
                },
                Part {
                    name: "rootfs".into(),
                    first_sector: 13664256,
                    last_sector: 47218687,
                },
            ]],
            required: vec!["/usr/lib/modules/5.10.209".into(), "/etc/iqfiles".into()],
            optional: vec!["/usr/lib/kernel/driver".into()],
            vendor_versions: vec!["v1.1.1".into()],
        }
    }

    #[test]
    fn firmware_lists_from_the_platform_file() {
        let fw = firmware_lists(
            "tron:\n  ros__parameters:\n    # chassis_firmware: old\n    cutter_firmware: [\"0.6.36\"]\n    \
             chassis_firmware: [\"0.6.34\", \"0.6.35\"]\n",
        )
        .unwrap();
        assert_eq!(
            fw.boards,
            [
                (
                    "chassis".to_string(),
                    vec!["0.6.34".to_string(), "0.6.35".to_string()]
                ),
                ("cutter".to_string(), vec!["0.6.36".to_string()]),
            ]
        );
        for bad in [
            "cutter_firmware: [\"0.6.36\"]\n",
            "cutter_firmware: [\"0.6.36\"]\nchassis_firmware: []\n",
            "cutter_firmware: [\"0.6.36\"]\nchassis_firmware: [\"x\"]\n",
            "cutter_firmware: 0.6.36\nchassis_firmware: [\"0.6.34\"]\n",
            "cutter_firmware: [\"0.6.36\"]\ncutter_firmware: [\"0.6.36\"]\nchassis_firmware: [\"0.6.34\"]\n",
        ] {
            assert!(firmware_lists(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn older_pairs_from_the_platform_file() {
        let lists = |more: &str| {
            firmware_lists(&format!(
                "cutter_firmware: [\"0.6.36\"]\nchassis_firmware: [\"0.6.34\"]\n{more}"
            ))
        };
        assert!(lists("").unwrap().measurable.is_empty());
        assert_eq!(
            lists("  # measurable_firmware: old\n  measurable_firmware: [\"0.6.36/0.6.31\"]\n")
                .unwrap()
                .measurable,
            ["0.6.36/0.6.31"]
        );
        for bad in [
            "measurable_firmware: 0.6.36/0.6.31\n",
            "measurable_firmware: [\"0.6.36\"]\n",
            "measurable_firmware: [\"0.6.36/\"]\n",
            "measurable_firmware: [\"0.6.36/0.6.31/0.6.30\"]\n",
            "measurable_firmware: []\nmeasurable_firmware: []\n",
        ] {
            assert!(lists(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn firmware_unknown_without_version_or_target() {
        let fw = Firmware {
            boards: vec![("chassis".into(), vec!["0.6.34".into()])],
            measurable: Vec::new(),
        };
        let mut c = Checked::default();
        check_firmware(
            &mut c,
            Err(anyhow::anyhow!("x")),
            Some("v1"),
            &fw,
            &Device::default(),
        );
        check_firmware(
            &mut c,
            Err(anyhow::anyhow!("x")),
            None,
            &fw,
            &Device::default(),
        );
        assert_eq!(
            codes(&c),
            [
                "warn tron.firmware_unknown",
                "info tron.report",
                "warn tron.firmware_unknown",
                "info tron.report"
            ]
        );
        assert!(c.findings.contains(&Finding::Info {
            code: "tron.report".into(),
            details: "vendor ?, RTK ?, battery ?, modem ?".into()
        }));
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        let img = dir.path().join("oem.img");
        ext4_from(&tree, &img);
        let mut c = Checked::default();
        check_firmware(
            &mut c,
            rootfs::open(&img, 0),
            Some("v1"),
            &fw,
            &Device::default(),
        );
        assert_eq!(
            codes(&c),
            ["warn tron.firmware_unknown", "info tron.report"]
        );
        assert!(c.findings.contains(&Finding::Info {
            code: "tron.report".into(),
            details: "vendor v1, chassis ?, RTK ?, battery ?, modem ?".into()
        }));
    }

    #[test]
    fn the_owner_agrees_to_an_rtk_board_without_network_corrections() {
        for (rtk, modem, want) in [
            (
                Some("0.9.50"),
                Some(Modem::Ec200a),
                ["info tron.rtk_network", "info tron.modem_known"],
            ),
            (
                Some("0.9.33"),
                Some(Modem::Eg25),
                ["warn tron.rtk_update", "info tron.modem_known"],
            ),
            (
                Some("0.8.30"),
                Some(Modem::Eg25),
                ["warn tron.rtk_station", "info tron.modem_known"],
            ),
            (
                Some("0.9.57"),
                Some(Modem::Other(0x0800)),
                ["info tron.rtk_network", "info tron.modem_other"],
            ),
            (
                None,
                None,
                ["info tron.rtk_unknown", "info tron.modem_unknown"],
            ),
        ] {
            let mut c = Checked::default();
            let device = Device {
                rtk: rtk.map(String::from),
                modem,
                ..Device::default()
            };
            check_device(&mut c, Some("v1"), &device);
            assert_eq!(codes(&c), ["info tron.which", want[0], want[1]]);
        }
    }

    fn codes(c: &Checked) -> Vec<String> {
        c.findings
            .iter()
            .map(|f| match f {
                Finding::Stop { code, .. } => format!("stop {code}"),
                Finding::Warn { code, .. } => format!("warn {code}"),
                Finding::Info { code, .. } => format!("info {code}"),
            })
            .collect()
    }

    /// Runs the checks against a rootfs built from vendor_tree.
    fn run(start: &[u8], boot: &[u8], vermagic: &str, known: &Known) -> Checked {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, vermagic);
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        check(start, boot, rootfs::open(&img, 0), known)
    }

    #[test]
    fn a_device_like_ours_passes() {
        let c = run(
            &table(),
            &boot_partition(KERNEL, BOOTARGS, false),
            GOOD_VERMAGIC,
            &known(),
        );
        assert_eq!(
            codes(&c),
            ["info tron.modules_ignored", "info tron.optional_missing"],
            "{:?}",
            c.findings
        );
        assert!(!c.stopped());
        assert_eq!(c.boot.unwrap().kernel_release, "5.10.209");
    }

    #[test]
    fn an_unknown_vendor_version_only_warns() {
        let mut k = known();
        k.vendor_versions = vec!["v1.3.32-tron.rc.8".into()];
        let c = run(
            &table(),
            &boot_partition(KERNEL, BOOTARGS, false),
            GOOD_VERMAGIC,
            &k,
        );
        assert!(!c.stopped(), "{:?}", c.findings);
        assert!(c.findings.contains(&Finding::Warn {
            code: "tron.vendor_unknown".into(),
            details: "v1.1.1".into()
        }));
    }

    #[test]
    fn unwritten_blocks_in_a_part_stop_only_when_required() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, GOOD_VERMAGIC);
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        fallocate(&img, "/etc/iqfiles/a.json", 7);
        let boot = boot_partition(KERNEL, BOOTARGS, false);
        let c = check(&table(), &boot, rootfs::open(&img, 0), &known());
        assert!(
            codes(&c).contains(&"stop tron.part_unwritten".to_string()),
            "{:?}",
            c.findings
        );
        let mut k = known();
        k.required.retain(|p| p != "/etc/iqfiles");
        k.optional.push("/etc/iqfiles".into());
        let c = check(&table(), &boot, rootfs::open(&img, 0), &k);
        assert!(!c.stopped(), "{:?}", c.findings);
        assert!(codes(&c).contains(&"info tron.optional_unwritten".to_string()));
    }

    #[test]
    fn each_technical_problem_stops() {
        let boot = boot_partition(KERNEL, BOOTARGS, false);
        let cases: Vec<(&str, Vec<u8>, Vec<u8>, &str)> = vec![
            (
                "tron.table_unknown",
                image(&[("rootfs", 13664256, 47218688, ROOTFS_UUID)]),
                boot.clone(),
                GOOD_VERMAGIC,
            ),
            (
                "tron.boot_signed",
                table(),
                boot_partition(KERNEL, BOOTARGS, true),
                GOOD_VERMAGIC,
            ),
            (
                "tron.root_read_only",
                table(),
                boot_partition(KERNEL, &BOOTARGS.replace(" rw", " ro"), false),
                GOOD_VERMAGIC,
            ),
            (
                "tron.root_verified",
                table(),
                boot_partition(KERNEL, &format!("{BOOTARGS} dm-mod.create=x"), false),
                GOOD_VERMAGIC,
            ),
            (
                "tron.root_elsewhere",
                table(),
                boot_partition(KERNEL, "root=PARTUUID=0707", false),
                GOOD_VERMAGIC,
            ),
            (
                "tron.root_elsewhere",
                table(),
                boot_partition(KERNEL, "root=/dev/mmcblk0p6", false),
                GOOD_VERMAGIC,
            ),
            (
                "tron.root_elsewhere",
                table(),
                boot_partition(KERNEL, "root=PARTUUID=", false),
                GOOD_VERMAGIC,
            ),
            (
                "tron.boot_unreadable",
                table(),
                vec![0; 8192],
                GOOD_VERMAGIC,
            ),
            (
                "tron.module_other_kernel",
                table(),
                boot.clone(),
                "5.10.160 SMP mod_unload aarch64",
            ),
            (
                "tron.module_other_kernel",
                table(),
                boot.clone(),
                "5.10.2090 SMP",
            ),
            (
                "tron.modules_missing",
                table(),
                boot_partition(
                    &KERNEL
                        .to_vec()
                        .into_iter()
                        .map(|b| if b == b'9' { b'8' } else { b })
                        .collect::<Vec<_>>(),
                    BOOTARGS,
                    false,
                ),
                GOOD_VERMAGIC,
            ),
        ];
        for (code, start, boot, vermagic) in cases {
            let c = run(&start, &boot, vermagic, &known());
            assert!(
                codes(&c).contains(&format!("stop {code}")),
                "{code}: {:?}",
                c.findings
            );
        }
        let mut k = known();
        k.required.push("/usr/metoak/metoak/mo_asicrw".into());
        let c = run(&table(), &boot, GOOD_VERMAGIC, &k);
        assert!(
            codes(&c).contains(&"stop tron.part_missing".to_string()),
            "{:?}",
            c.findings
        );
    }

    fn run_tree(tree_fix: impl FnOnce(&Path), known: &Known) -> Checked {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, GOOD_VERMAGIC);
        tree_fix(&tree);
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        check(
            &table(),
            &boot_partition(KERNEL, BOOTARGS, false),
            rootfs::open(&img, 0),
            known,
        )
    }

    #[test]
    fn a_system_without_workspace_is_no_vendor_system() {
        let c = run_tree(
            |t| std::fs::remove_file(t.join("workspace")).unwrap(),
            &known(),
        );
        assert!(
            codes(&c).contains(&"stop tron.no_vendor_system".to_string()),
            "{:?}",
            c.findings
        );
    }

    #[test]
    fn links_out_of_the_vendor_parts_stop_or_leave_the_part_out() {
        let outside = |t: &Path| {
            std::os::unix::fs::symlink("../../../../root", t.join("usr/lib/modules/5.10.209/build"))
                .unwrap()
        };
        assert!(codes(&run_tree(outside, &known())).contains(&"stop tron.part_link".to_string()));
        let absolute = |t: &Path| {
            std::fs::create_dir_all(t.join("usr/lib/kernel/driver")).unwrap();
            std::os::unix::fs::symlink("/etc/shadow", t.join("usr/lib/kernel/driver/x")).unwrap()
        };
        let c = run_tree(absolute, &known());
        assert!(!c.stopped(), "{:?}", c.findings);
        assert!(codes(&c).contains(&"info tron.optional_left_out".to_string()));
    }
}
