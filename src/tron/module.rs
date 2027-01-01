//! The Tron as a mower of the installer: backup of the whole flash, checks on the backup, a rootfs with the pack
//! of this device, written into the rootfs partition. The MowBite kernel comes later over the app; an install and
//! the way back put the vendor kernel back where one lies.

use super::backup::{self, file_name, open_raw};
use super::device::Device;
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
/// The meta partition is 128 MiB on a Tron; it is read whole, so a larger one is refused.
const META_MAX_BYTES: u64 = 256 << 20;

/// Packed backup of a Tron: 19.5 GB measured on ours (62.6 GB flash), with room.
const BACKUP_BYTES: u64 = 25_000_000_000;
/// The new rootfs image (16 GiB partition); the vendor rootfs is read from the backup.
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

/// The release of a MowBite kernel: "6.12.69-10-mowbite", a version, a build number and the ending.
fn mowbite_release(r: &str) -> bool {
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    r.strip_suffix("-mowbite")
        .and_then(|rest| rest.rsplit_once('-'))
        .is_some_and(|(version, build)| version.split('.').all(number) && number(build))
}

/// Whether a kernel area holds what MowBite left there: a kernel from the app, or in recovery the saved boot, where
/// an earlier installer kept it once its kernel went into boot.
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
        let mowbite = fit::read_boot(&data).is_ok_and(|k| mowbite_release(&k.kernel_release));
        if (name == "recovery" && saved_boot) || mowbite {
            return Ok(true);
        }
    }
    Ok(false)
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
        super::ID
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

    fn after(&self, goal: Goal) -> &'static str {
        match goal {
            Goal::Install | Goal::Repair | Goal::Back => "tron.after",
            Goal::Check => "tron.after_check",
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

    async fn runs_mowbite(&self, dev: &mut Self::Device) -> Result<bool> {
        let table = read_table(&mut dev.disk).await?;
        holds_mowbite(&mut dev.disk, &table).await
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
        let device = Device::read(vendor.as_ref().ok(), oem.as_ref().ok());
        // A cancelled read is no unknown board.
        ensure!(!ctx.cancel.is_set(), "cancelled");
        let mut c = checks::check(&start, &boot, vendor, &known);
        checks::check_device(&mut c, version.as_deref(), &device);
        checks::check_firmware(&mut c, oem, version.as_deref(), &firmware(inputs)?, &device);
        Ok(c.findings)
    }

    async fn prepare(
        &self,
        b: &Backup,
        base: &BaseImage,
        inputs: &Inputs,
        ctx: &mut Ctx<'_>,
    ) -> Result<WritePlan> {
        let known = tables::parse(&ctx.tables.raw)?;
        ctx.progress.step("tron.prepare");
        let rootfs = part(&b.table, "rootfs")?;
        let mut meter = Meter::new(ctx.progress, ctx.cancel, 2 * sectors(rootfs) * SECTOR);
        let vendor = vendor_rootfs(ctx, b, &mut |_| Ok(()))?;
        let mtime = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        let archive = contents::build(&vendor, &known, inputs, mtime)?;
        drop(vendor);
        let filled = pack::pack(archive, image::room(base))?;
        std::fs::create_dir_all(&ctx.work.path)?;
        let out = ctx.work.path.join("mowbite-rootfs.img");
        if out.exists() {
            std::fs::remove_file(&out)?;
        }
        let removes_out = Removes(Some(out.clone()));
        let sha256 = image::fill_base(base, &filled, &out, &mut |n| meter.add(n))?;
        let plan = WritePlan {
            partition: rootfs.name.clone(),
            first_sector: rootfs.first_sector,
            sectors: out.metadata()?.len() / SECTOR,
            partition_sectors: sectors(rootfs),
            image: out,
            sha256,
        };
        ensure!(
            plan.fits(),
            "the new system does not fill the rootfs partition exactly"
        );
        removes_out.keep();
        Ok(plan)
    }

    /// The image holds the Wi-Fi keys: it is removed once it is on the Tron and read back; writing again goes
    /// through prepare().
    ///
    /// A kernel from the app may lie in recovery, one of an earlier installer in boot. The new system is built for
    /// the vendor kernel: so both first go back to the backup. The system on the Tron until then starts with the
    /// vendor kernel as well.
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
        if let Err(e) = std::fs::remove_file(&plan.image) {
            ctx.log.info(
                "tron.work_image_kept",
                &format!("{}: {e}", plan.image.display()),
            );
        }
        self.port.restart(disk).await.context(WrittenNotRestarted)
    }

    async fn start_seen(&self) -> Result<StartSeen> {
        Ok(match self.port.find().await? {
            Some(found) => StartSeen::UsbAgain(found),
            None => StartSeen::NotSeen,
        })
    }

    async fn restart(&self, dev: Self::Device) -> Result<()> {
        self.port.restart(dev.disk).await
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
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::run::{Driver, Goal, Next, Step};
    use crate::secret::Secret;
    use crate::testing::World;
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
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        let b = d.run.backup.clone().unwrap();
        drop(d);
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
        let (c, base, inputs) = w.split();
        let mut c = Ctx {
            progress: &CancelIn(&cancel, &["tron.prepare"], Default::default()),
            cancel: &cancel,
            ..c
        };
        let error = tron.prepare(&b, base, inputs, &mut c).await;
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
            let runs = |f: &[Finding]| matches!(f, [Finding::Stop { code, .. }] if code == "frame.runs_mowbite");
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
    const WRITES: &[&str] = &["tron.write_vendor_kernel", "tron.write_back"];

    /// A FIT with a MowBite kernel, of several sectors and no larger than boot.
    fn mowbite_itb() -> Vec<u8> {
        boot_partition(
            b"\x00Linux version 6.12.69-10-mowbite #1\n\x00",
            BOOTARGS,
            false,
        )
    }

    /// The kernel areas as MowBite may leave them, each beside the flash as the install left it: a kernel from the app
    /// in recovery; the one of an earlier installer in boot, the vendor kernel in recovery; both ours; boot only half
    /// written.
    fn kernels_of_ours(installed: &[u8]) -> Vec<Vec<u8>> {
        let (boot, recovery) = (range("boot"), range("recovery"));
        let itb = mowbite_itb();
        let half = 2 * SECTOR as usize;
        assert!(itb.len() > half);
        let put = |areas: &[(usize, &[u8])]| {
            let mut flash = installed.to_vec();
            for (at, data) in areas {
                flash[*at..at + data.len()].copy_from_slice(data);
            }
            flash
        };
        vec![
            put(&[(recovery.start, &itb)]),
            put(&[
                (boot.start, &itb),
                (recovery.start, &installed[boot.clone()]),
            ]),
            put(&[(boot.start, &itb), (recovery.start, &itb)]),
            put(&[(boot.start, &itb[..half]), (recovery.start, &itb)]),
        ]
    }

    /// Installed on a small Tron: flash file, flash before and after.
    async fn installed(w: &mut World) -> (PathBuf, Vec<u8>, Vec<u8>) {
        let path = small_tron(w);
        let before = std::fs::read(&path).unwrap();
        let tron = file_tron(&path);
        let mut d = Driver::open(&tron, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        let after = std::fs::read(&path).unwrap();
        (path, before, after)
    }

    #[tokio::test]
    async fn a_kernel_of_ours_goes_with_a_repair_and_on_the_way_back() {
        let mut w = world();
        let (path, before, after) = installed(&mut w).await;
        let run = crate::run::Run::load(&w.root()).unwrap().unwrap();
        let system = range("rootfs").start;
        for (i, flash) in kernels_of_ours(&after).iter().enumerate() {
            for goal in [Goal::Install, Goal::Repair, Goal::Back] {
                for lost in [false, true] {
                    std::fs::write(&path, flash).unwrap();
                    run.save(&w.root()).unwrap();
                    if lost {
                        std::fs::remove_file(crate::run::Run::path(&w.root())).unwrap();
                    }
                    let tron = file_tron(&path);
                    let mut d = Driver::open(&tron, &w.root(), goal).unwrap();
                    let next = w.after_yes(&mut d).await.unwrap();
                    let now = std::fs::read(&path).unwrap();
                    if goal == Goal::Back {
                        assert_eq!(next, Next::Done, "{i} {lost}");
                        assert!(now == before, "{i} {lost}: back is not whole");
                    } else {
                        assert_eq!(next, Next::Network, "{i} {goal:?} {lost}");
                        assert!(now[..system] == before[..system], "{i} {goal:?} {lost}");
                        assert!(now[system..] != before[system..], "{i} {goal:?} {lost}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn a_cancel_after_the_first_block_still_writes_all_areas() {
        for back in [false, true] {
            let mut w = world();
            let (path, before, after) = installed(&mut w).await;
            let b = crate::run::Run::load(&w.root()).unwrap().unwrap().backup;
            let b = b.unwrap();
            std::fs::write(&path, &kernels_of_ours(&after)[2]).unwrap();
            let tron = file_tron(&path);
            let found = tron.detect().await.unwrap().unwrap();
            let (dev, _) = tron.open(&found, &mut ctx(&mut w)).await.unwrap();
            let cancel = Cancel::default();
            let (c, base, inputs) = w.split();
            let mut c = Ctx {
                progress: &CancelIn(&cancel, WRITES, Default::default()),
                cancel: &cancel,
                written: Written::System,
                ..c
            };
            if back {
                tron.back(dev, &b, &mut c).await.unwrap();
            } else {
                let plan = tron.prepare(&b, base, inputs, &mut c).await.unwrap();
                tron.write(dev, &b, &plan, &mut c).await.unwrap();
            }
            assert!(cancel.is_set());
            let now = std::fs::read(&path).unwrap();
            let system = range("rootfs").start;
            assert!(now[..system] == before[..system], "back {back}");
            assert_eq!(now[system..] == before[system..], back);
        }
    }

    #[test]
    fn a_mowbite_kernel_is_known_by_its_release() {
        for (release, ours) in [
            ("6.12.69-10-mowbite", true),
            ("6.12-1-mowbite", true),
            ("5.10.209", false),
            ("6.12.69-mowbite", false),
            ("6.12.-1-mowbite", false),
            ("6.12.69-x-mowbite", false),
            ("6.12.69-10-mowbite+", false),
        ] {
            assert_eq!(mowbite_release(release), ours, "{release}");
        }
    }

    /// An OS bundle whose platform file lists `chassis` for the motor board and 0.6.36 for the blade board.
    fn os_bundle(dir: &Path, chassis: &str) -> Bundle {
        os_bundle_with(dir, chassis, "")
    }

    /// The same with further lines of the platform file.
    fn os_bundle_with(dir: &Path, chassis: &str, more: &str) -> Bundle {
        let yaml = format!(
            "tron:\n  ros__parameters:\n    cutter_firmware: [\"0.6.36\"]\n    chassis_firmware: [{chassis}]\n{more}"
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
        w.split().0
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
        let open = "    measurable_firmware: [\"0.6.36/0.6.34\"]\n";
        let other_pair = "    measurable_firmware: [\"0.6.35/0.6.34\", \"0.6.36/0.6.33\"]\n";
        for (chassis, more, code) in [
            (r#""0.6.31""#, "", "warn tron.firmware_new"),
            (r#""0.6.35", "0.6.40""#, "", "stop tron.firmware_old"),
            (r#""0.6.35""#, other_pair, "stop tron.firmware_old"),
            (r#""0.6.35""#, open, "warn tron.firmware_measure"),
        ] {
            let other = inputs(os_bundle_with(w.dir.path(), chassis, more));
            let f = tron
                .check(&mut dev, &b, &other, &mut ctx(&mut w))
                .await
                .unwrap();
            let codes: Vec<String> = f
                .iter()
                .filter_map(|f| match f {
                    Finding::Stop { code, .. } => Some(format!("stop {code}")),
                    Finding::Warn { code, .. } => Some(format!("warn {code}")),
                    Finding::Info { .. } => None,
                })
                .collect();
            assert_eq!(codes, [code], "{chassis}");
            assert_eq!(
                f.contains(&Finding::Info {
                    code: "tron.report".into(),
                    details:
                        "vendor v1.1.1, chassis 0.6.34, cutter 0.6.36, RTK ?, battery ?, modem ?"
                            .into()
                }),
                code == "warn tron.firmware_new",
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
