//! The Tron as a mower of the installer: backup of the whole flash, checks on the backup, a rootfs with the pack
//! of this device, written into the rootfs partition. When the owner takes the MowBite kernel, it goes into
//! recovery with the system for one trial start; once that passed it goes into boot and the vendor kernel from the
//! backup into recovery, as the way out.

use super::backup::{self, file_name, open_raw};
use super::kernel::Kernel;
use super::port::Port;
use super::{back, checks, contents, fit, gpt, identity, image, pack, rootfs, tables, texts};
use crate::disk::{Disk, SECTOR};
use crate::mower::*;
use crate::run::Goal;
use crate::store::Done;
use anyhow::{Context, Result, anyhow, ensure};
use sha2::Digest;
use std::fs::File;
use std::path::PathBuf;

const NO_SERIAL: &str = "tron.no_serial";
/// boot holds neither the vendor kernel nor part of the kernel of the trial.
const KERNEL_AREAS_CHANGED: &str = "tron.kernel_areas_changed";
/// recovery does not hold the kernel of this installer: it did not start on trial.
const KERNEL_NOT_TRIED: &str = "tron.kernel_not_tried";
/// The offer of the MowBite kernel; its details name the release, its question is "tron.kernel_offer_ask".
pub const KERNEL_OFFER: &str = "tron.kernel_offer";
/// The checks of platform/tron/kernel/checks.json of MowBite OS: what every Tron has bound after a start.
const KERNEL_CHECKS: [&str; 5] = ["cameras", "mcu", "npu", "watchdog", "wlan"];
/// The meta partition is 128 MiB on a Tron; it is read whole, so a larger one is refused.
const META_MAX_BYTES: u64 = 256 << 20;

/// Packed backup of a Tron: 19.5 GB measured on ours (62.6 GB flash), with room.
const BACKUP_BYTES: u64 = 25_000_000_000;
/// The new rootfs image (16 GiB partition), beside it at most a kernel; the vendor rootfs is read from the backup.
const WORK_FULL_BYTES: u64 = 17_179_869_184;
/// What is written of it with its zero blocks left as holes: 1.2 GB measured, with room for larger systems.
const WORK_BYTES: u64 = 3_000_000_000;
/// Room in the pack for the vendor parts and the small files: 25.4 MB measured on ours, with room.
const VENDOR_ROOM: u64 = 64 << 20;

/// Name of the file system of a base system of MowBite OS.
const BASE_NAME: &[u8; 16] = b"mowbite\0\0\0\0\0\0\0\0\0";
/// File system ids of the base systems 10b, 11 and 12, which have no name yet.
const UNNAMED_BASES: [u128; 3] = [
    0xcccceb84_4f1f_4916_b0e2_ee523258b649,
    0x96820923_26c8_40a8_8335_4e4133370de4,
    0x642d9f85_fd58_4330_a814_f6528ae079d3,
];

pub struct Tron<P> {
    pub port: P,
}

/// An opened Tron; `compared` once this run read the start areas and the rootfs from it and found them equal to
/// the backup.
pub struct TronDisk<D> {
    disk: D,
    compared: bool,
}

/// Removes a work file with keys or vendor data when it goes out of scope, unless kept.
struct Removes(Option<PathBuf>);

impl Removes {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Removes {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn read_table<D: Disk>(disk: &mut D) -> Result<Vec<Part>> {
    let mut start = vec![0u8; gpt::PRIMARY_SECTORS * gpt::SECTOR];
    disk.read(0, &mut start).await?;
    Ok(gpt::parse_primary(&start)?
        .into_iter()
        .map(|e| e.part)
        .collect())
}

fn part<'a>(table: &'a [Part], name: &str) -> Result<&'a Part> {
    table
        .iter()
        .find(|p| p.name == name)
        .with_context(|| format!("no partition {name}"))
}

fn sectors(p: &Part) -> u64 {
    p.last_sector - p.first_sector + 1
}

/// The serial from sn or mac_addr on the meta partition; only those two files are read.
async fn serial<D: Disk>(disk: &mut D, table: &[Part]) -> Result<String> {
    let meta = part(table, identity::META_PART)?;
    let len = sectors(meta)
        .checked_mul(SECTOR)
        .filter(|&n| n <= META_MAX_BYTES)
        .with_context(|| {
            format!(
                "{NO_SERIAL}: {} is larger than on a Tron",
                identity::META_PART
            )
        })?;
    let mut data = vec![0u8; len as usize];
    disk.read(meta.first_sector, &mut data).await?;
    let fs = ext4_view::Ext4::load(Box::new(data)).map_err(|e| {
        anyhow!(
            "{NO_SERIAL}: {} is no readable ext4: {e}",
            identity::META_PART
        )
    })?;
    identity::serial(&fs).map_err(|e| anyhow!("{NO_SERIAL}: {e:#}"))
}

fn saved(store: &crate::store::Store, area: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    std::io::Read::read_to_end(&mut open_raw(store, &file_name(area))?, &mut out)?;
    Ok(out)
}

/// sha256 of a saved area as the backup lists it.
fn saved_sha256<'a>(b: &'a Backup, area: &str) -> Result<&'a str> {
    let file = file_name(area);
    b.files
        .iter()
        .find(|(f, _)| *f == file)
        .map(|(_, sum)| sum.as_str())
        .with_context(|| format!("{file} is not in the backup"))
}

/// The kernel package of the inputs, once it fits this Tron by its backup.
fn kernel_for(inputs: &Inputs, b: &Backup, store: &crate::store::Store) -> Result<Kernel> {
    let package = inputs
        .kernel
        .as_ref()
        .context("the release has no kernel package")?;
    let k = Kernel::read(package)?;
    let fdt = fit::read_boot(&saved(store, "boot")?)?.fdt_sha256;
    k.fits(saved_sha256(b, "uboot")?, fdt.as_deref())
        .map_err(|kept| anyhow!("{}: the kernel does not fit this Tron", kept.code()))?;
    Ok(k)
}

/// A plan for `image`, a file of `count` sectors, into the start of partition `name`.
fn area_plan(
    table: &[Part],
    name: &str,
    image: PathBuf,
    count: u64,
    sha256: String,
) -> Result<WritePlan> {
    let p = part(table, name)?;
    Ok(WritePlan {
        partition: p.name.clone(),
        first_sector: p.first_sector,
        sectors: count,
        partition_sectors: sectors(p),
        image,
        sha256,
        also: Vec::new(),
    })
}

/// Areas written one after the other as one write. From the first written block on the frame offers only back or
/// go on, never a half written system: the later areas no longer stop on a cancel, and their errors do not say
/// that nothing was written.
struct Sequence<'a> {
    cancel: &'a Cancel,
    go_on: Cancel,
    started: bool,
}

impl<'a> Sequence<'a> {
    fn new(cancel: &'a Cancel) -> Self {
        Sequence {
            cancel,
            go_on: Cancel::default(),
            started: false,
        }
    }

    fn cancel(&self) -> &Cancel {
        if self.started {
            &self.go_on
        } else {
            self.cancel
        }
    }

    /// The result of one area; every area after it belongs to a write already begun.
    fn area<T>(&mut self, r: Result<T>) -> Result<T> {
        let later = std::mem::replace(&mut self.started, true);
        r.map_err(|e| if later { begun(e) } else { e })
    }
}

/// The error of an area after the first one of a write: the same text without "nothing was written".
fn begun(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<NothingWritten>().is_none() {
        return e;
    }
    let nothing = NothingWritten.to_string();
    let causes: Vec<String> = e
        .chain()
        .map(ToString::to_string)
        .filter(|c| *c != nothing)
        .collect();
    anyhow!(causes.join(": "))
}

/// Whether `now`, a whole boot partition, is `saved` with a start of `kernel` written over it in part: each sector
/// is the one of the kernel or the saved one, past the kernel the saved one.
fn part_written(now: &[u8], kernel: &[u8], saved: &[u8]) -> bool {
    let s = SECTOR as usize;
    now.len() == saved.len()
        && now
            .chunks(s)
            .zip(saved.chunks(s))
            .enumerate()
            .all(|(i, (n, old))| n == old || kernel.get(i * s..(i + 1) * s).is_some_and(|k| n == k))
}

/// Whether a kernel area holds what an install of this installer leaves there: a MowBite kernel, or in recovery the
/// saved boot once the kernel went into boot.
async fn kernel_area_of_ours<D: Disk>(disk: &mut D, table: &[Part], b: &Backup) -> Result<bool> {
    let boot_bytes = (sectors(part(table, "boot")?) * SECTOR) as usize;
    let vendor = saved_sha256(b, "boot")?;
    for name in back::KERNEL_AREAS {
        let p = part(table, name)?;
        let mut data = vec![0u8; (sectors(p) * SECTOR) as usize];
        disk.read(p.first_sector, &mut data).await?;
        let saved_boot = data
            .get(..boot_bytes)
            .is_some_and(|head| crate::store::hex(&sha2::Sha256::digest(head)) == vendor);
        let mowbite =
            fit::read_boot(&data).is_ok_and(|k| super::kernel::release_fits(&k.kernel_release));
        if (name == "recovery" && saved_boot) || mowbite {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Writes `data` into the start of partition `name` and reads it back.
async fn write_bytes<D: Disk>(
    disk: D,
    table: &[Part],
    name: &str,
    data: &[u8],
    cancel: &Cancel,
    progress: &dyn Progress,
) -> Result<D> {
    let sha = crate::store::hex(&sha2::Sha256::digest(data));
    let plan = area_plan(table, name, PathBuf::new(), data.len() as u64 / SECTOR, sha)?;
    image::write_and_verify(disk, table, &mut &data[..], &plan, cancel, progress).await
}

/// Whether partition `name` on the device is the one of the backup; reads all of it.
async fn holds_saved<D: Disk>(
    disk: &mut D,
    table: &[Part],
    b: &Backup,
    name: &str,
    cancel: &Cancel,
) -> Result<bool> {
    let area = backup::areas(table, disk.sectors())?
        .into_iter()
        .find(|a| a.name == name)
        .with_context(|| format!("no area {name}"))?;
    let now = backup::read_area(disk, &area, &mut Meter::silent(cancel)).await?;
    Ok(now == saved_sha256(b, name)?)
}

/// Writes the saved partition `name` back when the device holds something else there; reads it first.
async fn back_if_changed<D: Disk>(
    mut disk: D,
    table: &[Part],
    b: &Backup,
    name: &str,
    ctx: &Ctx<'_>,
    cancel: &Cancel,
) -> Result<D> {
    if holds_saved(&mut disk, table, b, name, cancel).await? {
        return Ok(disk);
    }
    let (plan, mut src) = back::plan(ctx.store, b, name, cancel, ctx.progress)?;
    image::write_and_verify(disk, table, &mut src, &plan, cancel, ctx.progress).await
}

/// The vendor rootfs read straight from its backup file, frame by frame; the file passed the check against
/// SHA256SUMS first, `done` gets the bytes read for that.
fn vendor_rootfs(ctx: &Ctx<'_>, b: &Backup, done: Done) -> Result<ext4_view::Ext4> {
    let name = file_name("rootfs");
    let read = backup::open_seekable(ctx.store, &name, done)?;
    ensure!(
        read.len() == sectors(part(&b.table, "rootfs")?) * SECTOR,
        "the saved rootfs has the wrong size"
    );
    rootfs::load(read, &name)
}

/// Id and name of the file system in rootfs on the device, from its ext4 superblock.
async fn rootfs_id<D: Disk>(disk: &mut D, table: &[Part]) -> Result<([u8; 16], [u8; 16])> {
    let mut start = [0u8; 4 * SECTOR as usize];
    disk.read(part(table, "rootfs")?.first_sector, &mut start)
        .await?;
    Ok((
        start[0x468..0x478].try_into()?,
        start[0x478..0x488].try_into()?,
    ))
}

/// Whether rootfs on the device is the file system `saved` was read from, changed since or not: its id tells.
async fn holds<D: Disk>(disk: &mut D, b: &Backup, saved: &ext4_view::Ext4) -> Result<bool> {
    Ok(rootfs_id(disk, &b.table).await?.0 == *saved.uuid().as_bytes())
}

/// Whether rootfs on the device is a base system of MowBite OS, whichever folder wrote it.
async fn holds_mowbite<D: Disk>(disk: &mut D, table: &[Part]) -> Result<bool> {
    let (id, name) = rootfs_id(disk, table).await?;
    Ok(name == *BASE_NAME || UNNAMED_BASES.contains(&u128::from_be_bytes(id)))
}

/// GPT name of the vendor partition mounted as /userdata.
const OEM: &str = "oem";

fn saved_fs(ctx: &Ctx<'_>, area: &str, done: Done) -> Result<ext4_view::Ext4> {
    let name = file_name(area);
    rootfs::load(backup::open_seekable(ctx.store, &name, done)?, &name)
}

/// Where the MowBite OS bundle keeps the Tron platform file with the measured board firmware.
const PLATFORM_YAML: &str = "install/platform_tron/share/platform_tron/platform.yaml";

/// The board firmware lists of the MowBite OS bundle in the release: the new system drives with these only.
fn firmware(inputs: &Inputs) -> Result<checks::Firmware> {
    let os = inputs
        .bundles
        .iter()
        .map(|b| &b.path)
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("mowbite-os-") && n.ends_with(".tar.gz"))
        })
        .context("no MowBite OS bundle in the release")?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(
        File::open(os).with_context(|| format!("open {}", os.display()))?,
    ));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path()?.ends_with(PLATFORM_YAML) {
            let mut yaml = String::new();
            std::io::Read::read_to_string(&mut entry, &mut yaml)?;
            return checks::firmware_lists(&yaml).with_context(|| format!("{}", os.display()));
        }
    }
    anyhow::bail!("{}: no {PLATFORM_YAML}", os.display())
}

pub const SPACE: Space = Space {
    backup_bytes: BACKUP_BYTES,
    work_bytes: WORK_BYTES,
    work_full_bytes: WORK_FULL_BYTES,
};

/// Code of the text the owner reads before a goal.
pub fn before(goal: Goal) -> &'static str {
    match goal {
        Goal::Install => "tron.before_install",
        Goal::Check => "tron.before_check",
        Goal::Repair => "tron.before_repair",
        Goal::Back => "tron.before_back",
    }
}

/// Name and key of a Wi-Fi as the pack of a Tron can hold them.
pub fn check_wifi(name: &str, key: &str) -> Result<()> {
    ensure!(
        (1..=32).contains(&name.len()) && !name.chars().any(char::is_control),
        "tron.wifi_name_bad"
    );
    contents::psk(key).map(|_| ())
}

impl<P: Port> Mower for Tron<P> {
    type Device = TronDisk<P::Disk>;

    fn id(&self) -> &'static str {
        "tron"
    }

    fn guide(&self) -> Guide {
        Guide {
            steps: vec![
                ("tron.guide_battery", ""),
                ("tron.guide_camera", ""),
                ("tron.guide_cable", ""),
                ("tron.guide_button", ""),
            ],
        }
    }

    fn texts(&self) -> &'static [(&'static str, &'static str, &'static str)] {
        texts::TEXTS
    }

    fn before(&self, goal: Goal) -> &'static str {
        before(goal)
    }

    fn after(&self, goal: Goal) -> &'static [&'static str] {
        match goal {
            Goal::Install | Goal::Back => &["tron.after"],
            Goal::Check => &["tron.after_check"],
            Goal::Repair => &["tron.after_repair", "tron.after"],
        }
    }

    fn setup_wifi_later(&self) -> &'static str {
        "tron.setup_wifi_later"
    }

    fn space_needed(&self) -> Space {
        SPACE
    }

    fn check_wifi(&self, name: &str, key: &str) -> Result<()> {
        check_wifi(name, key)
    }

    fn check_inputs(&self, base: &BaseImage, inputs: &Inputs) -> Result<()> {
        let mut bundles = 0u64;
        for b in &inputs.bundles {
            bundles += std::fs::metadata(&b.path)?.len();
        }
        let room = image::room(base);
        ensure!(
            bundles.saturating_add(VENDOR_ROOM) <= room,
            "the bundles take {} MB, the pack of this base system holds {} MB with the vendor parts",
            bundles >> 20,
            room.saturating_sub(VENDOR_ROOM) >> 20
        );
        Ok(())
    }

    async fn detect(&self) -> Result<Option<Found>> {
        self.port.find().await
    }

    async fn install_usb_driver(&self) -> Result<()> {
        super::usb_driver::install().await?;
        // Asked again only when it changed something: else the owner would be asked in a loop.
        ensure!(
            !self.port.find().await?.is_some_and(|f| f.needs_driver),
            "{}: the Tron is still not usable",
            if cfg!(windows) {
                super::usb_driver::FAILED
            } else {
                super::usb_driver::ACCESS_FAILED
            }
        );
        Ok(())
    }

    async fn open(&self, found: &Found, ctx: &mut Ctx<'_>) -> Result<(Self::Device, Identity)> {
        let loader = tables::loader(&ctx.tables.raw)?;
        let mut disk = self.port.open(found, &loader.sha256).await?;
        let table = read_table(&mut disk).await?;
        // Only a known table is read further: the serial lies in one of its partitions.
        let known = tables::parse(&ctx.tables.raw)?;
        ensure!(
            known.tables.contains(&table) && table.iter().all(|p| p.last_sector < disk.sectors()),
            "tron.table_unknown: the partition table of this Tron is not one the installer knows"
        );
        let serial = serial(&mut disk, &table).await?;
        let identity = Identity {
            model: "Airseekers Tron".into(),
            board: None,
            serial_hash: identity::serial_hash(&serial),
            vendor_version: None,
            flash_sectors: disk.sectors(),
            table,
        };
        Ok((
            TronDisk {
                disk,
                compared: false,
            },
            identity,
        ))
    }

    async fn before_backup(&self, dev: &mut Self::Device) -> Result<Option<Finding>> {
        let table = read_table(&mut dev.disk).await?;
        let ours = holds_mowbite(&mut dev.disk, &table).await?;
        Ok(ours.then(|| Finding::Stop {
            code: "tron.runs_mowbite".into(),
            details: String::new(),
        }))
    }

    async fn backup(&self, dev: &mut Self::Device, ctx: &mut Ctx<'_>) -> Result<Backup> {
        let table = read_table(&mut dev.disk).await?;
        ctx.progress.step("tron.backup");
        let files =
            backup::backup(&mut dev.disk, &table, ctx.store, ctx.cancel, ctx.progress).await?;
        dev.compared = true;
        let fingerprint = back::fingerprint(&files)?;
        Ok(Backup {
            table,
            files,
            fingerprint,
        })
    }

    async fn check(
        &self,
        dev: &mut Self::Device,
        b: &Backup,
        inputs: &Inputs,
        ctx: &mut Ctx<'_>,
    ) -> Result<Vec<Finding>> {
        if read_table(&mut dev.disk).await? != b.table {
            return Ok(vec![Finding::Stop {
                code: "tron.table_changed".into(),
                details: String::new(),
            }]);
        }
        ctx.progress.step("tron.check_system");
        // Opening them reads each file whole, unless this run saved it.
        let sizes = ["rootfs", OEM].map(|area| ctx.store.size(&file_name(area)));
        let mut meter = Meter::new(ctx.progress, ctx.cancel, sizes.iter().sum());
        let vendor = vendor_rootfs(ctx, b, &mut |n| meter.add(n));
        let oem = saved_fs(ctx, OEM, &mut |n| meter.add(n));
        // A cancelled read is no finding.
        ensure!(!ctx.cancel.is_set(), "cancelled");
        // A backup finished in an earlier run: the Tron may have started or been updated since.
        if !dev.compared {
            ctx.progress.step("tron.compare_device");
            // A system of ours differs from the backup on purpose; the boot areas still have to match. An install or a
            // way back from elsewhere, as from a copy of the folder, shows on the Tron only.
            let ours = match ctx.written {
                Written::Nothing | Written::Backup => {
                    holds_mowbite(&mut dev.disk, &b.table).await?
                }
                Written::Half => true,
                Written::System => match &vendor {
                    Ok(saved) => !holds(&mut dev.disk, b, saved).await?,
                    Err(_) => true,
                },
            };
            let skip: &[&str] = if ours {
                &["rootfs", "boot", "recovery"]
            } else {
                &[]
            };
            if let Some(area) =
                backup::differs_from_device(&mut dev.disk, b, skip, ctx.cancel, ctx.progress)
                    .await?
            {
                return Ok(vec![Finding::Stop {
                    code: "tron.device_changed".into(),
                    details: area,
                }]);
            }
            dev.compared = true;
        }
        let known = tables::parse(&ctx.tables.raw)?;
        let start = saved(ctx.store, "flash-start")?;
        let boot = saved(ctx.store, "boot")?;
        let version = vendor.as_ref().ok().and_then(identity::vendor_version);
        let mut c = checks::check(&start, &boot, vendor, &known);
        checks::check_firmware(&mut c, oem, version.as_deref(), &firmware(inputs)?);
        let mut findings = c.findings;
        if let Some(package) = &inputs.kernel {
            let k = Kernel::read(package)?;
            let fdt = fit::read_boot(&boot).ok().and_then(|b| b.fdt_sha256);
            findings.push(match k.fits(saved_sha256(b, "uboot")?, fdt.as_deref()) {
                Ok(()) => Finding::Offer {
                    code: KERNEL_OFFER.into(),
                    details: k.release.clone(),
                },
                Err(kept) => Finding::Info {
                    code: kept.code().into(),
                    details: k.release.clone(),
                },
            });
        }
        Ok(findings)
    }

    async fn prepare(
        &self,
        b: &Backup,
        base: &BaseImage,
        inputs: &Inputs,
        ctx: &mut Ctx<'_>,
    ) -> Result<WritePlan> {
        let known = tables::parse(&ctx.tables.raw)?;
        let kernel = if ctx.taken.iter().any(|c| c == KERNEL_OFFER) {
            Some(kernel_for(inputs, b, ctx.store)?)
        } else {
            None
        };
        ctx.progress.step("tron.prepare");
        let rootfs = part(&b.table, "rootfs")?;
        let mut meter = Meter::new(ctx.progress, ctx.cancel, 2 * sectors(rootfs) * SECTOR);
        let vendor = vendor_rootfs(ctx, b, &mut |_| Ok(()))?;
        let mtime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let archive = contents::build(&vendor, &known, inputs, kernel.as_ref(), mtime)?;
        drop(vendor);
        let filled = pack::pack(archive, image::room(base))?;
        std::fs::create_dir_all(&ctx.work.path)?;
        let out = ctx.work.path.join("mowbite-rootfs.img");
        if out.exists() {
            std::fs::remove_file(&out)?;
        }
        let removes_out = Removes(Some(out.clone()));
        let sha256 = image::fill_base(base, &filled, &out, &mut |n| meter.add(n))?;
        let mut plan = WritePlan {
            partition: rootfs.name.clone(),
            first_sector: rootfs.first_sector,
            sectors: out.metadata()?.len() / SECTOR,
            partition_sectors: sectors(rootfs),
            image: out,
            sha256,
            also: Vec::new(),
        };
        ensure!(
            plan.fits(),
            "the new system does not fill the rootfs partition exactly"
        );
        // The kernel for the trial start: recovery only, boot holds the vendor kernel until the trial passed
        // (write puts it back where an earlier install left ours).
        if let Some(k) = kernel {
            let data = k.image();
            let path = ctx.work.path.join("mowbite-kernel.img");
            std::fs::write(&path, &data)?;
            let sha = crate::store::hex(&sha2::Sha256::digest(&data));
            plan.also.push(area_plan(
                &b.table,
                "recovery",
                path,
                data.len() as u64 / SECTOR,
                sha,
            )?);
        }
        removes_out.keep();
        Ok(plan)
    }

    /// The image holds the Wi-Fi keys: it is removed once it is on the Tron and read back; writing again goes
    /// through prepare().
    ///
    /// An earlier install may have left a kernel of ours in boot or recovery. The new system is built for the
    /// vendor kernel and at most the kernel of this plan, and the way out of a trial is the vendor kernel in boot:
    /// so boot first goes back to the backup, and recovery too unless this plan writes it. The system on the Tron
    /// until then starts with the vendor kernel as well.
    async fn write(
        &self,
        mut dev: Self::Device,
        b: &Backup,
        plan: &WritePlan,
        ctx: &mut Ctx<'_>,
    ) -> Result<()> {
        let table = read_table(&mut dev.disk).await.context(NothingWritten)?;
        let target = part(&table, &plan.partition).context(NothingWritten)?;
        ensure!(
            target.first_sector == plan.first_sector && sectors(target) == plan.partition_sectors,
            anyhow!(
                "tron.table_changed: {} is not where the plan writes",
                plan.partition
            )
            .context(NothingWritten)
        );
        let mut src = File::open(&plan.image).context(NothingWritten)?;
        let mut back = Vec::new();
        for name in back::KERNEL_AREAS {
            if plan.also.iter().any(|more| more.partition == name) {
                continue;
            }
            if !holds_saved(&mut dev.disk, &table, b, name, ctx.cancel)
                .await
                .context(NothingWritten)?
            {
                // Opening it checks the saved file before anything is written.
                back.push(
                    back::plan(ctx.store, b, name, ctx.cancel, ctx.progress)
                        .context(NothingWritten)?,
                );
            }
        }
        let mut more_src = Vec::new();
        for more in &plan.also {
            more_src.push(File::open(&more.image).context(NothingWritten)?);
        }
        let mut seq = Sequence::new(ctx.cancel);
        let mut disk = dev.disk;
        for (area, mut saved) in back {
            ctx.progress.step("tron.write_vendor_kernel");
            let r = image::write_and_verify(
                disk,
                &table,
                &mut saved,
                &area,
                seq.cancel(),
                ctx.progress,
            )
            .await;
            disk = seq.area(r)?;
        }
        ctx.progress.step("tron.write");
        let r =
            image::write_and_verify(disk, &table, &mut src, plan, seq.cancel(), ctx.progress).await;
        disk = seq.area(r)?;
        drop(src);
        for (more, mut src) in plan.also.iter().zip(more_src) {
            ctx.progress.step("tron.write_kernel");
            let r =
                image::write_and_verify(disk, &table, &mut src, more, seq.cancel(), ctx.progress)
                    .await;
            disk = seq.area(r)?;
        }
        for path in plan.images() {
            if let Err(e) = std::fs::remove_file(path) {
                ctx.log
                    .info("tron.work_image_kept", &format!("{}: {e}", path.display()));
            }
        }
        self.port.restart(disk).await.context(WrittenNotRestarted)
    }

    async fn start_seen(&self) -> Result<StartSeen> {
        Ok(match self.port.find().await? {
            Some(found) => StartSeen::UsbAgain(found),
            None => StartSeen::NotSeen,
        })
    }

    async fn back(&self, mut dev: Self::Device, b: &Backup, ctx: &mut Ctx<'_>) -> Result<()> {
        ctx.progress.step("tron.check_backup");
        let table = read_table(&mut dev.disk).await.context(NothingWritten)?;
        // A folder that wrote here may have written the kernel areas too, or the vendor system it put back updated
        // them since; without its run (.run.json lost) an install of ours in one of them leaves both out, as a
        // write may have stopped inside the other.
        let ours = ctx.written != Written::Nothing
            || kernel_area_of_ours(&mut dev.disk, &table, b)
                .await
                .context(NothingWritten)?;
        let skip = if ours {
            back::KERNEL_AREAS.to_vec()
        } else {
            Vec::new()
        };
        back::belongs_here(&mut dev.disk, &table, b, &skip)
            .await
            .context(NothingWritten)?;
        let (plan, mut src) =
            back::plan(ctx.store, b, "rootfs", ctx.cancel, ctx.progress).context(NothingWritten)?;
        ctx.progress.step("tron.write_back");
        let mut seq = Sequence::new(ctx.cancel);
        let r = image::write_and_verify(
            dev.disk,
            &table,
            &mut src,
            &plan,
            seq.cancel(),
            ctx.progress,
        )
        .await;
        let mut disk = seq.area(r)?;
        drop(src);
        // boot first: from then on both start the vendor kernel.
        for name in back::KERNEL_AREAS {
            let r = back_if_changed(disk, &table, b, name, ctx, seq.cancel()).await;
            disk = seq.area(r)?;
        }
        self.port.restart(disk).await.context(WrittenNotRestarted)
    }

    fn kernel_offer(&self) -> Option<&'static str> {
        Some(KERNEL_OFFER)
    }

    fn kernel_checks(&self) -> &'static [&'static str] {
        &KERNEL_CHECKS
    }

    /// boot still holds the vendor kernel of the backup and recovery the kernel of the trial: boot gets the kernel,
    /// then recovery the vendor kernel from the backup. Between the two writes both start the kernel that passed, so
    /// a retry that finds the kernel in boot writes recovery only.
    async fn write_kernel(
        &self,
        mut dev: Self::Device,
        b: &Backup,
        inputs: &Inputs,
        ctx: &mut Ctx<'_>,
    ) -> Result<()> {
        ctx.progress.step("tron.check_kernel");
        let table = read_table(&mut dev.disk).await.context(NothingWritten)?;
        ensure!(
            table == b.table,
            anyhow!("tron.table_changed: the partition table changed").context(NothingWritten)
        );
        let k = kernel_for(inputs, b, ctx.store).context(NothingWritten)?;
        let data = k.image();
        let boot = part(&table, "boot")?;
        let rec = part(&table, "recovery")?;
        let mut boot_head = vec![0u8; data.len()];
        dev.disk
            .read(boot.first_sector, &mut boot_head)
            .await
            .context(NothingWritten)?;
        // boot already holds the kernel when an earlier attempt stopped between the two writes.
        let boot_done = boot_head == data;
        if !boot_done {
            let mut head = vec![0u8; data.len()];
            dev.disk
                .read(rec.first_sector, &mut head)
                .await
                .context(NothingWritten)?;
            let tried = head == data;
            let mut boot_now = vec![0u8; (sectors(boot) * SECTOR) as usize];
            dev.disk
                .read(boot.first_sector, &mut boot_now)
                .await
                .context(NothingWritten)?;
            let vendor = saved_sha256(b, "boot").context(NothingWritten)?;
            if crate::store::hex(&sha2::Sha256::digest(&boot_now)) != vendor {
                // An earlier attempt stopped inside boot: it is written again from the kernel that passed.
                let saved_boot = saved(ctx.store, "boot").context(NothingWritten)?;
                ensure!(
                    tried
                        && crate::store::hex(&sha2::Sha256::digest(&saved_boot)) == vendor
                        && part_written(&boot_now, &data, &saved_boot),
                    "{KERNEL_AREAS_CHANGED}: boot is neither the vendor kernel nor part of the kernel of the \
                     trial"
                );
            }
            ensure!(
                tried,
                anyhow!("{KERNEL_NOT_TRIED}: recovery does not hold the kernel of this installer")
                    .context(NothingWritten)
            );
        }
        ctx.progress.step("tron.write_kernel");
        let mut seq = Sequence::new(ctx.cancel);
        let disk = if boot_done {
            dev.disk
        } else {
            let r = write_bytes(dev.disk, &table, "boot", &data, seq.cancel(), ctx.progress).await;
            seq.area(r)?
        };
        let (plan, mut src) = back::plan(ctx.store, b, "boot", seq.cancel(), ctx.progress)?;
        let plan = WritePlan {
            partition: "recovery".into(),
            first_sector: rec.first_sector,
            partition_sectors: sectors(rec),
            ..plan
        };
        ensure!(
            plan.sectors <= plan.partition_sectors,
            "the saved boot partition is larger than recovery"
        );
        let r = image::write_and_verify(disk, &table, &mut src, &plan, seq.cancel(), ctx.progress)
            .await;
        let disk = seq.area(r)?;
        self.port.restart(disk).await.context(WrittenNotRestarted)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::run::{Driver, Goal, Next, Step};
    use crate::secret::Secret;
    use crate::testing::{Quiet, World};
    use crate::tron::fit::tests::{KERNEL, boot_partition};
    use crate::tron::gpt::tests::{ROOTFS_UUID, image as gpt_start};
    use crate::tron::port::FilePort;
    use crate::tron::rootfs::tests::{GOOD_VERMAGIC, ext4_from, ext4_small_inodes, vendor_tree};
    use sha2::{Digest, Sha256};
    use std::path::Path;

    const BOOTARGS: &str = "console=ttyFIQ0 root=PARTUUID=614e0000-0000 rw rootwait";
    /// 4 MiB, the size ext4_from makes.
    const FS: u64 = 8192;

    fn layout(boot_sectors: u64) -> Vec<(&'static str, u64, u64)> {
        let mut at = 64;
        [
            ("uboot", 64),
            ("misc", 64),
            ("boot", boot_sectors),
            ("recovery", 64),
            ("backup", 64),
            ("rootfs", FS),
            ("oem", FS),
            ("userdata", FS),
        ]
        .into_iter()
        .map(|(n, len)| {
            let p = (n, at, at + len - 1);
            at += len;
            p
        })
        .collect()
    }

    fn ext4(dir: &Path, name: &str, small_inodes: bool, fill: impl FnOnce(&Path)) -> Vec<u8> {
        let tree = dir.join(name);
        std::fs::create_dir_all(&tree).unwrap();
        fill(&tree);
        let img = dir.join(format!("{name}.img"));
        if small_inodes {
            ext4_small_inodes(&tree, &img);
        } else {
            ext4_from(&tree, &img);
        }
        std::fs::read(img).unwrap()
    }

    /// A flash like a Tron's, small: the returned section of the tables knows its partition table.
    fn flash(dir: &Path) -> (PathBuf, Vec<u8>) {
        let mut boot = boot_partition(KERNEL, BOOTARGS, false);
        boot.resize(boot.len().next_multiple_of(SECTOR as usize), 0);
        let parts = layout(boot.len() as u64 / SECTOR);
        let rootfs = ext4(dir, "rootfs", false, |t| vendor_tree(t, GOOD_VERMAGIC));
        let meta = ext4(dir, "meta", true, |t| {
            std::fs::write(t.join("sn"), "1234567890123456\n").unwrap()
        });
        // The vendor stack of v1.1.1 flashes the measured board firmware.
        let oem = ext4(dir, "oem", true, |t| {
            let bin = t.join("RobotData/upgrade/v1.1.1/mcu_bin");
            for (board, v) in [("chassis", "0.6.34"), ("cutter", "0.6.36")] {
                std::fs::create_dir_all(bin.join(board)).unwrap();
                std::os::unix::fs::symlink(format!("{v}.bin"), bin.join(board).join("latest.bin"))
                    .unwrap();
            }
        });
        let end = parts.last().unwrap().2 + 1 + 34;
        let mut disk = vec![0u8; (end * SECTOR) as usize];
        let entries: Vec<_> = parts
            .iter()
            .enumerate()
            .map(|(i, &(n, a, b))| {
                (
                    n,
                    a,
                    b,
                    if n == "rootfs" {
                        ROOTFS_UUID
                    } else {
                        [i as u8 + 1; 16]
                    },
                )
            })
            .collect();
        let start = gpt_start(&entries);
        disk[..start.len()].copy_from_slice(&start);
        for (name, a, _) in &parts {
            let data: &[u8] = match *name {
                "boot" => &boot,
                "rootfs" => &rootfs,
                "userdata" => &meta,
                "oem" => &oem,
                _ => &[7u8; 512],
            };
            let at = (*a * SECTOR) as usize;
            disk[at..at + data.len()].copy_from_slice(data);
        }
        let path = dir.join("flash.img");
        std::fs::write(&path, &disk).unwrap();
        let table: Vec<_> = parts
            .iter()
            .map(|(n, a, b)| format!(r#"{{"name":"{n}","first_sector":{a},"last_sector":{b}}}"#))
            .collect();
        let section = format!(
            r#"{{"partition_tables":[[{}]],"required":["/usr/lib/modules/5.10.209"],"optional":["/etc/iqfiles"],"vendor_versions":["v1.1.1"],"loader":{{"file":"l.bin","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}}"#,
            table.join(",")
        );
        (path, section.into_bytes())
    }

    fn base(dir: &Path) -> BaseImage {
        // As large as the rootfs partition of the small flash.
        let mut img = vec![0u8; (FS * SECTOR) as usize];
        img[0x478..0x488].copy_from_slice(BASE_NAME);
        img[1 << 19..(1 << 19) + pack::EMPTY.len()].copy_from_slice(pack::EMPTY);
        let path = dir.join("base.img");
        std::fs::write(&path, &img).unwrap();
        BaseImage {
            path,
            sha256: format!("{:x}", Sha256::digest(&img)),
            pack: vec![(1 << 19, 1 << 19), (3 << 19, 1 << 19)],
        }
    }

    /// Where the partition lies in the flash file.
    fn range(partition: &str) -> std::ops::Range<usize> {
        let boot = boot_partition(KERNEL, BOOTARGS, false).len() as u64;
        let parts = layout(boot.div_ceil(SECTOR));
        let (_, a, b) = parts.iter().find(|p| p.0 == partition).unwrap();
        (a * SECTOR) as usize..((b + 1) * SECTOR) as usize
    }

    /// The Tron of flash() with its tables, a base system and a setup key in w; the flash file.
    fn small_tron(w: &mut World) -> PathBuf {
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
        path
    }

    #[tokio::test]
    async fn install_and_back_on_a_small_tron() {
        let mut w = world();
        let path = small_tron(&mut w);
        let before = std::fs::read(&path).unwrap();

        let tron = Tron {
            port: FilePort {
                path: path.clone(),
                read_only: false,
                started: Default::default(),
            },
        };
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        let after = std::fs::read(&path).unwrap();
        let r = range("rootfs");
        assert!(after[r.clone()] != before[r.clone()], "rootfs unchanged");
        assert!(
            after[..r.start] == before[..r.start],
            "written before rootfs"
        );
        assert!(after[r.end..] == before[r.end..], "written after rootfs");
        let new = &after[r];
        let pack_head = &new[1 << 19..(1 << 19) + pack::MAGIC.len()];
        assert_eq!(pack_head, pack::MAGIC.as_bytes());
        // The Tron came back on USB instead of starting: go back to the vendor system.
        assert!(!d.back_in_usb().await.unwrap());
        tron.port.started.set(false);
        assert!(d.back_in_usb().await.unwrap());
        d.choose(true).unwrap();
        let next = w.after_yes(&mut d).await.unwrap();
        let now = std::fs::read(&path).unwrap();
        let diff = now.iter().zip(&before).position(|(a, b)| a != b);
        assert!(now == before, "back differs at {diff:?}");
        assert_eq!(next, Next::Done);
    }

    #[tokio::test]
    async fn a_run_with_a_kept_backup_shows_how_far_each_long_step_is() {
        let mut w = world();
        let path = small_tron(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Check).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Checked(_)
        ));
        let files: u64 = ["rootfs", OEM]
            .map(|a| w.store.size(&file_name(a)))
            .iter()
            .sum();
        // Saved in this run, so there is nothing to read again.
        assert_eq!(w.bars.last("tron.check_system"), None);

        w.store = crate::store::Store::open(&w.root()).unwrap();
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        assert_eq!(w.bars.last("tron.check_system"), Some((files, files)));
        let image = FS * SECTOR;
        for step in ["tron.prepare", "tron.read_back"] {
            assert_eq!(w.bars.last(step), Some((2 * image, 2 * image)), "{step}");
        }
        for step in ["tron.compare_device", "tron.write"] {
            assert!(w.bars.last(step).is_some_and(|(n, _)| n > 0), "{step}");
        }

        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Back).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        let all = w.store.size(&file_name("rootfs")) + image;
        assert_eq!(w.bars.last("tron.check_backup"), Some((all, all)));
    }

    #[tokio::test]
    async fn a_cancel_ends_the_check_and_the_image_of_a_new_system() {
        let mut w = world();
        let path = small_tron(&mut w);
        let tron = file_tron(&path);
        let b = agreed(&mut w, &tron).await;
        w.store = crate::store::Store::open(&w.root()).unwrap();
        let found = tron.detect().await.unwrap().unwrap();
        let (mut dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        let cancel = Cancel::default();
        let mut c = Ctx {
            progress: &CancelIn(&cancel, &["tron.check_system"], Default::default()),
            cancel: &cancel,
            ..ctx(&mut w)
        };
        let error = tron.check(&mut dev, &b, &Inputs::none(), &mut c).await;
        assert_eq!(error.unwrap_err().to_string(), "cancelled");

        let cancel = Cancel::default();
        let mut c = Ctx {
            store: &mut w.store,
            work: &w.work,
            tables: &w.tables,
            progress: &CancelIn(&cancel, &["tron.prepare"], Default::default()),
            cancel: &cancel,
            log: &Quiet,
            written: Written::Nothing,
            taken: &[],
        };
        let error = tron.prepare(&b, &w.base, &w.inputs, &mut c).await;
        assert_eq!(error.unwrap_err().to_string(), "cancelled");
        // It would hold the Wi-Fi key.
        assert!(!w.work.path.join("mowbite-rootfs.img").exists());
    }

    // The Tron holds half of each system: written again it is ours as a whole, or the vendor's as a whole.
    #[tokio::test]
    async fn an_unfinished_way_back_ends_in_the_system_the_owner_takes() {
        for back in [false, true] {
            let mut w = world();
            let path = small_tron(&mut w);
            let before = std::fs::read(&path).unwrap();
            let tron = file_tron(&path);
            let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
            assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
            let mut run = d.run.clone();
            (run.goal, run.step, run.writing) = (Goal::Back, Step::Write, true);
            run.save(&w.root()).unwrap();
            let mut flash = std::fs::read(&path).unwrap();
            let r = range("rootfs");
            let half = r.start..r.start + r.len() / 2;
            flash[half.clone()].copy_from_slice(&before[half]);
            std::fs::write(&path, &flash).unwrap();
            tron.port.started.set(false);

            let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
            assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
            d.choose(back).unwrap();
            let next = w.after_yes(&mut d).await.unwrap();
            let now = std::fs::read(&path).unwrap();
            if back {
                assert_eq!(next, Next::Done);
                assert!(now == before, "the vendor system is not whole");
                continue;
            }
            assert_eq!(next, Next::Network);
            assert!(now[..r.start] == before[..r.start] && now[r.end..] == before[r.end..]);
            // Outside the pack the system is the base image.
            let (new, base) = (&now[r], std::fs::read(&w.base.path).unwrap());
            assert!(new[..1 << 19] == base[..1 << 19]);
            assert!(new[2 << 19..3 << 19] == base[2 << 19..3 << 19]);
            assert!(new[4 << 19..] == base[4 << 19..]);
            assert!(new[1 << 19..].starts_with(pack::MAGIC.as_bytes()));
        }
    }

    // After the way back the vendor system runs again and may be updated: an install from the old backup would lose
    // the newer one.
    #[tokio::test]
    async fn a_vendor_system_changed_after_the_way_back_is_not_overwritten() {
        // A whole run; the first start goes well.
        async fn go(w: &mut World, path: &Path, goal: Goal) -> Next {
            let tron = file_tron(path);
            let mut d = Driver::open(&tron, &w.root(), goal).unwrap();
            let next = w.after_yes(&mut d).await.unwrap();
            if next == Next::Network {
                d.started().unwrap();
            }
            next
        }
        let mut w = world();
        let path = small_tron(&mut w);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(go(&mut w, &path, Goal::Install).await, Next::Network);
        assert_eq!(go(&mut w, &path, Goal::Back).await, Next::Done);
        let changed = |partition: &str| {
            Next::Stopped(vec![Finding::Stop {
                code: "tron.device_changed".into(),
                details: partition.into(),
            }])
        };
        for partition in ["boot", "rootfs"] {
            flip_last_byte(&path, partition);
            let now = std::fs::read(&path).unwrap();
            let next = go(&mut w, &path, Goal::Install).await;
            assert_eq!(next, changed(partition));
            assert!(std::fs::read(&path).unwrap() == now, "{partition} written");
            // Whoever wants the saved system instead still gets it, also over a newer boot.
            assert_eq!(go(&mut w, &path, Goal::Back).await, Next::Done);
            assert!(std::fs::read(&path).unwrap() == before, "{partition} kept");
        }
        // Unchanged, the install goes on from the old backup.
        assert_eq!(go(&mut w, &path, Goal::Install).await, Next::Network);

        // Put back from a copy of the folder and updated since: this folder last wrote the own system.
        std::fs::write(&path, &before).unwrap();
        flip_last_byte(&path, "rootfs");
        let next = go(&mut w, &path, Goal::Install).await;
        assert_eq!(next, changed("rootfs"));

        // The same areas after a write that was cut off are parts of two systems: written again.
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        d.run.writing = true;
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(false).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
    }

    #[tokio::test]
    async fn a_tron_with_mowbite_os_is_told_before_a_first_backup() {
        let mut w = world();
        let path = small_tron(&mut w);
        let vendor = std::fs::read(&path).unwrap();
        let at = range("rootfs").start;
        let mut known: Vec<(usize, Vec<u8>)> = vec![(0x478, BASE_NAME.to_vec())];
        known.extend(UNNAMED_BASES.map(|id| (0x468, id.to_be_bytes().to_vec())));
        for (offset, bytes) in known {
            let mut flash = vendor.clone();
            flash[at + offset..][..16].copy_from_slice(&bytes);
            std::fs::write(&path, &flash).unwrap();
            let tron = file_tron(&path);
            let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
            let next = w.until_asked(&mut d).await.unwrap();
            let runs = |f: &[Finding]| matches!(f, [Finding::Stop { code, .. }] if code == "tron.runs_mowbite");
            assert!(matches!(&next, Next::Stopped(f) if runs(f)), "{next:?}");
            assert!(d.run.backup.is_none());
        }
        std::fs::write(&path, &vendor).unwrap();
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        let next = w.until_asked(&mut d).await.unwrap();
        assert!(matches!(next, Next::Agree(_)), "{next:?}");
    }

    // A copy of the folder without its hidden files, or one that went back before another one installed.
    #[tokio::test]
    async fn a_folder_that_does_not_know_of_the_install_repairs_it() {
        let mut w = world();
        let path = small_tron(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        let mut went_back = d.run.clone();
        (went_back.went_back, went_back.step) = (true, Step::Done);
        let installed = std::fs::read(&path).unwrap();
        for goal in [Goal::Repair, Goal::Install] {
            for run in [None, Some(&went_back)] {
                std::fs::write(&path, &installed).unwrap();
                std::fs::remove_file(crate::run::Run::path(&w.root())).unwrap();
                if let Some(run) = run {
                    run.save(&w.root()).unwrap();
                }
                tron.port.started.set(false);
                let mut d = Driver::open(&tron, &w.root(), goal).unwrap();
                assert_ne!(d.run.last_written(), Written::System);
                assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
                let now = std::fs::read(&path).unwrap();
                let r = range("rootfs");
                assert!(now[..r.start] == installed[..r.start]);
                assert!(now[r.end..] == installed[r.end..]);
            }
        }
        // What no install writes still has to be the one of the backup.
        std::fs::remove_file(crate::run::Run::path(&w.root())).unwrap();
        flip_last_byte(&path, "uboot");
        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Repair).unwrap();
        let next = w.after_yes(&mut d).await.unwrap();
        assert!(
            matches!(&next, Next::Stopped(f) if matches!(&f[..], [Finding::Stop { details, .. }] if details == "uboot")),
            "{next:?}"
        );
    }

    /// A kernel package for the small flash at path: approved for its saved uboot and the device tree of its boot
    /// unless `uboot` names another.
    fn kernel_for_flash(dir: &Path, flash: &Path, uboot: Option<&str>) -> (Bundle, Vec<u8>) {
        let itb: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let package = kernel_package(dir, &std::fs::read(flash).unwrap(), uboot, &itb);
        (package, itb)
    }

    /// A kernel package with `itb` for the flash `disk`, still with the vendor kernel in boot.
    fn kernel_package(dir: &Path, disk: &[u8], uboot: Option<&str>, itb: &[u8]) -> Bundle {
        let saved_uboot = crate::store::hex(&Sha256::digest(&disk[range("uboot")]));
        let fdt = fit::read_boot(&disk[range("boot")])
            .unwrap()
            .fdt_sha256
            .unwrap();
        let path = crate::tron::kernel::tests::package(
            dir,
            itb,
            &crate::tron::kernel::tests::modules(crate::tron::kernel::tests::RELEASE),
            &fdt,
            |m| m["approved"]["uboot"] = serde_json::json!([uboot.unwrap_or(&saved_uboot)]),
        );
        let data = std::fs::read(&path).unwrap();
        Bundle {
            path,
            sha256: crate::store::hex(&Sha256::digest(&data)),
        }
    }

    #[tokio::test]
    async fn the_kernel_goes_to_recovery_for_the_trial_then_to_boot_and_all_goes_back() {
        let mut w = world();
        let path = small_tron(&mut w);
        let (package, itb) = kernel_for_flash(w.dir.path(), &path, None);
        w.inputs.kernel = Some(package);
        let before = std::fs::read(&path).unwrap();
        let (boot, recovery) = (range("boot"), range("recovery"));

        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        let Next::Agree(findings) = w.until_asked(&mut d).await.unwrap() else {
            panic!("no question before the write");
        };
        assert!(findings.contains(&Finding::Offer {
            code: KERNEL_OFFER.into(),
            details: crate::tron::kernel::tests::RELEASE.into(),
        }));
        assert!(d.agree_taking(vec!["another.offer".into()]).is_err());
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        let after = std::fs::read(&path).unwrap();
        // rootfs and the start of recovery, nothing else.
        assert_eq!(&after[recovery.start..recovery.start + itb.len()], &itb[..]);
        assert_eq!(after[..recovery.start], before[..recovery.start]);
        let r = range("rootfs");
        assert_eq!(
            after[recovery.start + 1024..r.start],
            before[recovery.start + 1024..r.start]
        );
        assert_eq!(after[r.end..], before[r.end..]);

        d.started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelProbe);
        d.kernel_probed(true).unwrap();
        // Still started: the frame asks it into USB mode.
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::UsbMode);
        tron.port.started.set(false);
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelNetwork);
        let now = std::fs::read(&path).unwrap();
        assert_eq!(&now[boot.start..boot.start + itb.len()], &itb[..]);
        assert_eq!(
            &now[recovery.start..recovery.start + boot.len()],
            &before[boot.clone()]
        );
        assert_eq!(now[..boot.start], before[..boot.start]);
        d.kernel_started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Done);

        // A retry after a stop between the two writes (boot and recovery both hold the kernel) writes recovery.
        let mut cut = std::fs::read(&path).unwrap();
        cut[recovery.start..recovery.start + itb.len()].copy_from_slice(&itb);
        std::fs::write(&path, &cut).unwrap();
        tron.port.started.set(false);
        let found = tron.detect().await.unwrap().unwrap();
        let (dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        let b = d.run.backup.clone().unwrap();
        let mut c = Ctx {
            store: &mut w.store,
            work: &w.work,
            tables: &w.tables,
            progress: &Quiet,
            cancel: &w.cancel,
            log: &Quiet,
            written: Written::System,
            taken: &[],
        };
        tron.write_kernel(dev, &b, &w.inputs, &mut c).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), now);

        // Back writes rootfs, boot and recovery of the backup: the flash is as before.
        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Back).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        let back = std::fs::read(&path).unwrap();
        let diff = back.iter().zip(&before).position(|(a, b)| a != b);
        assert!(back == before, "back differs at {diff:?}");
    }

    #[tokio::test]
    async fn installing_again_starts_from_the_vendor_kernel_in_boot() {
        let mut w = world();
        let path = small_tron(&mut w);
        let (package, itb) = kernel_for_flash(w.dir.path(), &path, None);
        w.inputs.kernel = Some(package);
        let before = std::fs::read(&path).unwrap();
        let (boot, recovery) = (range("boot"), range("recovery"));
        let r = range("rootfs");

        // The kernel is taken and passes its trial: boot holds it, recovery the vendor kernel.
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelProbe);
        d.kernel_probed(true).unwrap();
        tron.port.started.set(false);
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelNetwork);
        d.kernel_started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Done);
        let taken = std::fs::read(&path).unwrap();
        assert_eq!(&taken[boot.start..boot.start + itb.len()], &itb[..]);

        // Installed again without the kernel: the system is built for the vendor kernel, so boot and recovery
        // get those of the backup.
        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(Vec::new()).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        let now = std::fs::read(&path).unwrap();
        assert!(now[..r.start] == before[..r.start], "boot or recovery");
        assert!(now[r.clone()] != before[r.clone()], "rootfs unchanged");
        d.started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Done);

        // The kernel in boot again, then installed with another kernel: its trial starts from recovery beside
        // the vendor kernel in boot, and it can be taken.
        std::fs::write(&path, &taken).unwrap();
        let other: Vec<u8> = (0..1200u32).map(|i| (i % 241) as u8).collect();
        let dir = w.dir.path().join("other");
        std::fs::create_dir(&dir).unwrap();
        w.inputs.kernel = Some(kernel_package(&dir, &before, None, &other));
        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        let now = std::fs::read(&path).unwrap();
        assert!(now[boot.clone()] == before[boot.clone()], "boot");
        assert_eq!(
            &now[recovery.start..recovery.start + other.len()],
            &other[..]
        );
        d.started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelProbe);
        d.kernel_probed(true).unwrap();
        tron.port.started.set(false);
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelNetwork);
        let now = std::fs::read(&path).unwrap();
        assert_eq!(&now[boot.start..boot.start + other.len()], &other[..]);
        assert!(
            now[recovery.start..recovery.start + boot.len()] == before[boot.clone()],
            "the way out"
        );
    }

    #[tokio::test]
    async fn a_failed_trial_keeps_the_vendor_kernel_and_another_loader_gets_no_offer() {
        let mut w = world();
        let path = small_tron(&mut w);
        let other = crate::store::hex(&Sha256::digest(b"another loader"));
        let (package, _) = kernel_for_flash(w.dir.path(), &path, Some(&other));
        w.inputs.kernel = Some(package);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        let Next::Agree(findings) = w.until_asked(&mut d).await.unwrap() else {
            panic!("no question before the write");
        };
        assert!(!findings.iter().any(|f| matches!(f, Finding::Offer { .. })));
        assert!(
            findings.iter().any(
                |f| matches!(f, Finding::Info { code, .. } if code == "tron.kernel_kept_uboot")
            )
        );
        assert!(d.agree_taking(vec![KERNEL_OFFER.into()]).is_err());

        // With the loader known the offer comes; a trial that does not pass ends the run with the vendor kernel.
        let mut w = world();
        let path = small_tron(&mut w);
        let (package, _) = kernel_for_flash(w.dir.path(), &path, None);
        w.inputs.kernel = Some(package);
        let before = std::fs::read(&path).unwrap();
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelProbe);
        d.kernel_probed(false).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Done);
        assert!(d.run.kernel_kept);
        let boot = range("boot");
        assert_eq!(std::fs::read(&path).unwrap()[boot.clone()], before[boot]);
    }

    /// Sets the cancel once the first block of one of the steps is done, as an owner who presses cancel in it.
    struct CancelIn<'a>(&'a Cancel, &'static [&'static str], std::cell::Cell<bool>);
    impl Progress for CancelIn<'_> {
        fn step(&self, step: &'static str) {
            if self.1.contains(&step) {
                self.2.set(true);
            }
        }
        fn bytes(&self, _: u64, _: u64) {
            if self.2.get() {
                self.0.set();
            }
        }
    }
    const WRITES: &[&str] = &["tron.write", "tron.write_back"];

    /// A FIT with a MowBite kernel, of several sectors and no larger than boot.
    fn mowbite_itb() -> Vec<u8> {
        boot_partition(
            b"\x00Linux version 6.12.69-10-mowbite #1\n\x00",
            BOOTARGS,
            false,
        )
    }

    /// A Tron with mowbite_itb() as kernel package: flash file, flash before, the kernel as it goes onto the flash,
    /// the boot and recovery ranges.
    fn kernel_world(w: &mut World) -> (PathBuf, Vec<u8>, Vec<u8>, [std::ops::Range<usize>; 2]) {
        let path = small_tron(w);
        let before = std::fs::read(&path).unwrap();
        let itb = mowbite_itb();
        let dir = w.dir.path().join("kernel");
        std::fs::create_dir(&dir).unwrap();
        w.inputs.kernel = Some(kernel_package(&dir, &before, None, &itb));
        let mut image = itb;
        image.resize(image.len().next_multiple_of(SECTOR as usize), 0);
        (path, before, image, [range("boot"), range("recovery")])
    }

    /// Backed up and agreed with the kernel taken; the driver is left before the write.
    async fn agreed(w: &mut World, tron: &Tron<FilePort>) -> Backup {
        let mut d = Driver::open(tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.run.backup.clone().unwrap()
    }

    #[tokio::test]
    async fn a_cancel_after_the_first_block_writes_all_areas_of_the_install() {
        let mut w = world();
        let (path, before, image, [_, recovery]) = kernel_world(&mut w);
        let tron = file_tron(&path);
        let b = agreed(&mut w, &tron).await;
        let found = tron.detect().await.unwrap().unwrap();
        let (dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        let cancel = Cancel::default();
        let taken = [KERNEL_OFFER.to_string()];
        let mut c = Ctx {
            store: &mut w.store,
            work: &w.work,
            tables: &w.tables,
            progress: &CancelIn(&cancel, WRITES, Default::default()),
            cancel: &cancel,
            log: &Quiet,
            written: Written::Nothing,
            taken: &taken,
        };
        let plan = tron.prepare(&b, &w.base, &w.inputs, &mut c).await.unwrap();
        assert_eq!(plan.also.len(), 1);
        tron.write(dev, &b, &plan, &mut c).await.unwrap();
        let now = std::fs::read(&path).unwrap();
        assert_eq!(
            &now[recovery.start..recovery.start + image.len()],
            &image[..]
        );
        let r = range("rootfs");
        assert!(now[r.clone()] != before[r], "rootfs unchanged");
    }

    #[tokio::test]
    async fn a_cancel_after_the_first_block_writes_all_areas_of_back() {
        let mut w = world();
        let (path, before, image, [boot, recovery]) = kernel_world(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        let b = d.run.backup.clone().unwrap();
        // The kernel went into boot as after a passed trial, recovery holds it too.
        let mut flash = std::fs::read(&path).unwrap();
        flash[boot.start..boot.start + image.len()].copy_from_slice(&image);
        std::fs::write(&path, &flash).unwrap();
        assert_eq!(
            &flash[recovery.start..recovery.start + image.len()],
            &image[..]
        );

        tron.port.started.set(false);
        let found = tron.detect().await.unwrap().unwrap();
        let (dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        let cancel = Cancel::default();
        let mut c = Ctx {
            store: &mut w.store,
            work: &w.work,
            tables: &w.tables,
            progress: &CancelIn(&cancel, WRITES, Default::default()),
            cancel: &cancel,
            log: &Quiet,
            written: Written::System,
            taken: &[],
        };
        tron.back(dev, &b, &mut c).await.unwrap();
        assert!(std::fs::read(&path).unwrap() == before, "back is not whole");
    }

    #[tokio::test]
    async fn a_boot_write_cut_short_after_the_trial_is_written_again() {
        let mut w = world();
        let (path, before, image, [boot, recovery]) = kernel_world(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        let b = d.run.backup.clone().unwrap();
        let s = SECTOR as usize;
        assert!(image.len() > 2 * s);
        let write_kernel = async |w: &mut World| {
            tron.port.started.set(false);
            let found = tron.detect().await.unwrap().unwrap();
            let (dev, _) = tron.open(&found, &mut ctx(w)).await.unwrap();
            let mut c = Ctx {
                store: &mut w.store,
                work: &w.work,
                tables: &w.tables,
                progress: &Quiet,
                cancel: &w.cancel,
                log: &Quiet,
                written: Written::System,
                taken: &[],
            };
            tron.write_kernel(dev, &b, &w.inputs, &mut c).await
        };

        // boot neither the vendor kernel nor part of ours: back, not "nothing written".
        let trial = std::fs::read(&path).unwrap();
        let mut odd = trial.clone();
        odd[boot.start..boot.start + s].fill(0xa5);
        std::fs::write(&path, &odd).unwrap();
        let err = write_kernel(&mut w).await.unwrap_err();
        assert!(err.downcast_ref::<NothingWritten>().is_none(), "{err:#}");
        assert!(format!("{err:#}").contains(KERNEL_AREAS_CHANGED), "{err:#}");
        assert!(std::fs::read(&path).unwrap() == odd);

        // Two sectors of the kernel in boot, the rest vendor: written again.
        let mut cut = trial.clone();
        cut[boot.start..boot.start + 2 * s].copy_from_slice(&image[..2 * s]);
        std::fs::write(&path, &cut).unwrap();
        write_kernel(&mut w).await.unwrap();
        let now = std::fs::read(&path).unwrap();
        assert_eq!(&now[boot.start..boot.start + image.len()], &image[..]);
        assert!(now[recovery.start..recovery.start + boot.len()] == before[boot.clone()]);
    }

    #[tokio::test]
    async fn back_without_the_run_file_finds_the_kernel_areas_of_ours() {
        let mut w = world();
        let (path, before, _, [boot, _]) = kernel_world(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelProbe);
        d.kernel_probed(true).unwrap();
        tron.port.started.set(false);
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::KernelNetwork);
        d.kernel_started().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Done);
        assert!(std::fs::read(&path).unwrap()[boot.clone()] != before[boot.clone()]);

        std::fs::remove_file(crate::run::Run::path(&w.root())).unwrap();
        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Back).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert!(std::fs::read(&path).unwrap() == before, "back is not whole");
    }

    #[tokio::test]
    async fn back_without_the_run_file_after_a_boot_write_cut_short() {
        let mut w = world();
        let (path, before, image, [boot, _]) = kernel_world(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec![KERNEL_OFFER.into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        // recovery holds the kernel of the trial, boot two sectors of it over the vendor kernel.
        let s = SECTOR as usize;
        let mut cut = std::fs::read(&path).unwrap();
        cut[boot.start..boot.start + 2 * s].copy_from_slice(&image[..2 * s]);
        std::fs::write(&path, &cut).unwrap();

        std::fs::remove_file(crate::run::Run::path(&w.root())).unwrap();
        tron.port.started.set(false);
        let mut d = Driver::open(&tron, &w.root(), Goal::Back).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert!(std::fs::read(&path).unwrap() == before, "back is not whole");
    }

    /// An OS bundle whose platform file lists `chassis` for the motor board and 0.6.36 for the blade board.
    fn os_bundle(dir: &Path, chassis: &str) -> Bundle {
        let yaml = format!(
            "tron:\n  ros__parameters:\n    cutter_firmware: [\"0.6.36\"]\n    chassis_firmware: [{chassis}]\n"
        );
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut h = tar::Header::new_gnu();
        h.set_size(yaml.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(
            &mut h,
            format!("0123456789ab/{PLATFORM_YAML}"),
            yaml.as_bytes(),
        )
        .unwrap();
        let gz = tar.into_inner().unwrap().finish().unwrap();
        let path = dir.join("mowbite-os-0123456789ab.tar.gz");
        std::fs::write(&path, &gz).unwrap();
        Bundle {
            path,
            sha256: format!("{:x}", Sha256::digest(&gz)),
        }
    }

    fn world() -> World {
        let mut w = World::new();
        w.inputs.bundles = vec![os_bundle(w.dir.path(), r#""0.6.34""#)];
        w
    }

    fn inputs(bundle: Bundle) -> Inputs {
        Inputs {
            bundles: vec![bundle],
            ..World::new().inputs
        }
    }

    fn ctx(w: &mut World) -> Ctx<'_> {
        Ctx {
            store: &mut w.store,
            work: &w.work,
            tables: &w.tables,
            progress: &Quiet,
            cancel: &w.cancel,
            log: &Quiet,
            written: Written::Nothing,
            taken: &[],
        }
    }

    fn file_tron(path: &Path) -> Tron<FilePort> {
        Tron {
            port: FilePort {
                path: path.to_path_buf(),
                read_only: false,
                started: Default::default(),
            },
        }
    }

    fn flip_last_byte(path: &Path, partition: &str) {
        let mut disk = std::fs::read(path).unwrap();
        disk[range(partition).end - 1] ^= 1;
        std::fs::write(path, &disk).unwrap();
    }

    #[tokio::test]
    async fn a_backup_of_an_earlier_run_is_compared_with_the_tron() {
        let mut w = world();
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        let tron = file_tron(&path);
        let found = tron.detect().await.unwrap().unwrap();
        let (mut dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        let b = tron.backup(&mut dev, &mut ctx(&mut w)).await.unwrap();
        drop(dev);
        let (mut dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        let listed = inputs(os_bundle(w.dir.path(), r#""0.6.34""#));
        let found_now = tron
            .check(&mut dev, &b, &listed, &mut ctx(&mut w))
            .await
            .unwrap();
        assert!(
            !found_now.iter().any(|f| matches!(f, Finding::Stop { .. })),
            "{found_now:?}"
        );
        assert!(
            !w.work.path.exists(),
            "the checks read the backup, nothing goes into the work folder"
        );
        // The bundle drives with older or newer motor board firmware than the vendor stack flashes.
        for (chassis, code) in [
            (r#""0.6.31""#, "warn tron.firmware_new"),
            (r#""0.6.35", "0.6.40""#, "stop tron.firmware_old"),
        ] {
            let other = inputs(os_bundle(w.dir.path(), chassis));
            let f = tron
                .check(&mut dev, &b, &other, &mut ctx(&mut w))
                .await
                .unwrap();
            let codes: Vec<String> = f
                .iter()
                .filter_map(|f| match f {
                    Finding::Stop { code, .. } => Some(format!("stop {code}")),
                    Finding::Warn { code, .. } => Some(format!("warn {code}")),
                    Finding::Info { .. } | Finding::Offer { .. } => None,
                })
                .collect();
            assert_eq!(codes, [code], "{chassis}");
            assert_eq!(
                f.contains(&Finding::Info {
                    code: "tron.report".into(),
                    details: "vendor v1.1.1, chassis 0.6.34, cutter 0.6.36".into()
                }),
                code.starts_with("warn"),
                "{f:?}"
            );
        }
        drop(dev);
        // The Tron started its system in between.
        flip_last_byte(&path, "rootfs");
        let (mut dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
        assert_eq!(
            tron.check(&mut dev, &b, &listed, &mut ctx(&mut w))
                .await
                .unwrap(),
            vec![Finding::Stop {
                code: "tron.device_changed".into(),
                details: "rootfs".into()
            }]
        );
        let e = tron.backup(&mut dev, &mut ctx(&mut w)).await.unwrap_err();
        assert!(
            format!("{e:#}").contains("changed since this backup"),
            "{e:#}"
        );
    }

    #[tokio::test]
    async fn the_work_image_with_the_keys_is_gone_after_the_write() {
        let mut w = world();
        let path = small_tron(&mut w);
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        let left: Vec<_> = std::fs::read_dir(&w.work.path).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn an_unknown_table_or_a_large_meta_is_not_read() {
        let mut w = world();
        let (path, section) = flash(w.dir.path());
        let other = String::from_utf8(section)
            .unwrap()
            .replace(r#""name":"oem""#, r#""name":"oem2""#);
        w.tables = Tables {
            raw: other.into_bytes(),
        };
        let tron = file_tron(&path);
        let found = tron.detect().await.unwrap().unwrap();
        let Err(e) = tron.open(&found, &mut ctx(&mut w)).await else {
            panic!("an unknown table was opened");
        };
        assert!(format!("{e:#}").starts_with("tron.table_unknown"), "{e:#}");
        let big = Part {
            name: identity::META_PART.into(),
            first_sector: 0,
            last_sector: (META_MAX_BYTES / SECTOR) * 2,
        };
        let mut dev = tron.port.open(&found, "").await.unwrap();
        let e = serial(&mut dev, &[big]).await.unwrap_err();
        assert!(format!("{e:#}").starts_with(NO_SERIAL), "{e:#}");
    }

    #[tokio::test]
    async fn a_tron_without_serial_is_not_opened() {
        let w = world();
        let (path, _) = flash(w.dir.path());
        let mut disk = std::fs::read(&path).unwrap();
        let (_, a, b) =
            *layout((boot_partition(KERNEL, BOOTARGS, false).len() as u64).div_ceil(SECTOR))
                .last()
                .unwrap();
        disk[(a * SECTOR) as usize..((b + 1) * SECTOR) as usize].fill(0);
        std::fs::write(&path, &disk).unwrap();
        let port = FilePort {
            path,
            read_only: true,
            started: Default::default(),
        };
        let found = port.find().await.unwrap().unwrap();
        let mut dev = port.open(&found, "").await.unwrap();
        let table = read_table(&mut dev).await.unwrap();
        let e = serial(&mut dev, &table).await.unwrap_err();
        assert!(format!("{e:#}").starts_with(NO_SERIAL), "{e:#}");
    }
}
