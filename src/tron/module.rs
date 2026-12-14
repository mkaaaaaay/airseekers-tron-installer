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
use anyhow::{Context, Result, anyhow, ensure};
use sha2::Digest;
use std::fs::File;
use std::path::PathBuf;

const NO_SERIAL: &str = "tron.no_serial";
/// The offer of the MowBite kernel; its details name the release, its question is "tron.kernel_offer_ask".
pub const KERNEL_OFFER: &str = "tron.kernel_offer";
/// The meta partition is 128 MiB on a Tron; it is read whole, so a larger one is refused.
const META_MAX_BYTES: u64 = 256 << 20;

/// Packed backup of a Tron: 19.5 GB measured on ours (62.6 GB flash), with room.
const BACKUP_BYTES: u64 = 25_000_000_000;
/// The new rootfs image (16 GiB partition), the only work file; the vendor rootfs is read from the backup. Its zero
/// blocks stay holes, about 1 GB is written; this is the bound where the file system keeps no holes.
const WORK_BYTES: u64 = 17_179_869_184;
/// Room in the pack for the vendor parts and the small files: 25.4 MB measured on ours, with room.
const VENDOR_ROOM: u64 = 64 << 20;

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

/// Writes `data` into the start of partition `name` and reads it back.
async fn write_bytes<D: Disk>(
    disk: D,
    table: &[Part],
    name: &str,
    data: &[u8],
    ctx: &Ctx<'_>,
) -> Result<D> {
    let sha = crate::store::hex(&sha2::Sha256::digest(data));
    let plan = area_plan(table, name, PathBuf::new(), data.len() as u64 / SECTOR, sha)?;
    image::write_and_verify(disk, table, &mut &data[..], &plan, ctx.cancel, ctx.progress).await
}

/// Whether partition `name` on the device is the one of the backup; reads all of it.
async fn holds_saved<D: Disk>(
    disk: &mut D,
    table: &[Part],
    b: &Backup,
    name: &str,
    ctx: &Ctx<'_>,
) -> Result<bool> {
    let area = backup::areas(table, disk.sectors())?
        .into_iter()
        .find(|a| a.name == name)
        .with_context(|| format!("no area {name}"))?;
    let now = backup::read_area(disk, &area, ctx.cancel, &mut |_| {}, &mut |_| Ok(())).await?;
    Ok(now == saved_sha256(b, name)?)
}

/// Writes the saved partition `name` back when the device holds something else there; reads it first.
async fn back_if_changed<D: Disk>(
    mut disk: D,
    table: &[Part],
    b: &Backup,
    name: &str,
    ctx: &Ctx<'_>,
) -> Result<D> {
    if holds_saved(&mut disk, table, b, name, ctx).await? {
        return Ok(disk);
    }
    let (plan, mut src) = back::plan(ctx.store, b, name, ctx.progress)?;
    image::write_and_verify(disk, table, &mut src, &plan, ctx.cancel, ctx.progress).await
}

/// The vendor rootfs read straight from its backup file, frame by frame; the file passed the check against
/// SHA256SUMS first.
fn vendor_rootfs(ctx: &Ctx<'_>, b: &Backup) -> Result<ext4_view::Ext4> {
    let name = file_name("rootfs");
    let read = backup::open_seekable(ctx.store, &name)?;
    ensure!(
        read.len() == sectors(part(&b.table, "rootfs")?) * SECTOR,
        "the saved rootfs has the wrong size"
    );
    rootfs::load(read, &name)
}

/// GPT name of the vendor partition mounted as /userdata.
const OEM: &str = "oem";

fn saved_fs(ctx: &Ctx<'_>, area: &str) -> Result<ext4_view::Ext4> {
    let name = file_name(area);
    rootfs::load(backup::open_seekable(ctx.store, &name)?, &name)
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
};

/// Code of the text the owner reads before a goal.
pub fn before(goal: Goal) -> &'static str {
    match goal {
        Goal::Install => "tron.before_install",
        Goal::Check => "tron.before_check",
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

    fn after(&self, goal: Goal) -> &'static str {
        match goal {
            Goal::Install | Goal::Back => "tron.after",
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
        // A backup finished in an earlier run: the Tron may have started or been updated since.
        if !dev.compared {
            ctx.progress.step("tron.compare_device");
            // A system this folder wrote differs from the backup on purpose; the boot areas still have to match.
            let skip: &[&str] = if ctx.system_written {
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
        // Opening a saved area hashes its whole file first: each one once.
        ctx.progress.step("tron.check_system");
        let vendor = vendor_rootfs(ctx, b);
        let version = vendor.as_ref().ok().and_then(identity::vendor_version);
        let mut c = checks::check(&start, &boot, vendor, &known);
        checks::check_firmware(
            &mut c,
            saved_fs(ctx, OEM),
            version.as_deref(),
            &firmware(inputs)?,
        );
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
        let vendor = vendor_rootfs(ctx, b)?;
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
        let sha256 = image::fill_base(base, &filled, &out)?;
        let rootfs = part(&b.table, "rootfs")?;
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
            if !holds_saved(&mut dev.disk, &table, b, name, ctx)
                .await
                .context(NothingWritten)?
            {
                // Opening it checks the saved file before anything is written.
                back.push(back::plan(ctx.store, b, name, ctx.progress).context(NothingWritten)?);
            }
        }
        let mut disk = dev.disk;
        for (area, mut saved) in back {
            ctx.progress.step("tron.write_vendor_kernel");
            disk =
                image::write_and_verify(disk, &table, &mut saved, &area, ctx.cancel, ctx.progress)
                    .await?;
        }
        ctx.progress.step("tron.write");
        disk =
            image::write_and_verify(disk, &table, &mut src, plan, ctx.cancel, ctx.progress).await?;
        drop(src);
        for more in &plan.also {
            ctx.progress.step("tron.write_kernel");
            let mut src = File::open(&more.image)?;
            disk = image::write_and_verify(disk, &table, &mut src, more, ctx.cancel, ctx.progress)
                .await?;
        }
        for path in std::iter::once(&plan.image).chain(plan.also.iter().map(|p| &p.image)) {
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
        // A folder that wrote here may have written the kernel areas too.
        let skip: &[&str] = if ctx.system_written {
            &back::KERNEL_AREAS
        } else {
            &[]
        };
        back::belongs_here(&mut dev.disk, &table, b, skip)
            .await
            .context(NothingWritten)?;
        let (plan, mut src) =
            back::plan(ctx.store, b, "rootfs", ctx.progress).context(NothingWritten)?;
        ctx.progress.step("tron.write_back");
        let mut disk =
            image::write_and_verify(dev.disk, &table, &mut src, &plan, ctx.cancel, ctx.progress)
                .await?;
        drop(src);
        // boot first: from then on both start the vendor kernel.
        for name in back::KERNEL_AREAS {
            disk = back_if_changed(disk, &table, b, name, ctx).await?;
        }
        self.port.restart(disk).await.context(WrittenNotRestarted)
    }

    fn kernel_offer(&self) -> Option<&'static str> {
        Some(KERNEL_OFFER)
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
            let areas = backup::areas(&table, dev.disk.sectors()).context(NothingWritten)?;
            let boot_area = areas
                .iter()
                .find(|a| a.name == "boot")
                .context("no area boot")
                .context(NothingWritten)?;
            let boot_now = backup::read_area(
                &mut dev.disk,
                boot_area,
                ctx.cancel,
                &mut |_| {},
                &mut |_| Ok(()),
            )
            .await
            .context(NothingWritten)?;
            ensure!(
                boot_now == saved_sha256(b, "boot")?,
                anyhow!("tron.device_changed: boot is not the vendor kernel of the backup")
                    .context(NothingWritten)
            );
            let mut head = vec![0u8; data.len()];
            dev.disk
                .read(rec.first_sector, &mut head)
                .await
                .context(NothingWritten)?;
            ensure!(
                head == data,
                anyhow!("tron.device_changed: recovery does not hold the kernel of the trial")
                    .context(NothingWritten)
            );
        }
        ctx.progress.step("tron.write_kernel");
        let disk = if boot_done {
            dev.disk
        } else {
            write_bytes(dev.disk, &table, "boot", &data, ctx).await?
        };
        let (plan, mut src) = back::plan(ctx.store, b, "boot", ctx.progress)?;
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
        let disk = image::write_and_verify(disk, &table, &mut src, &plan, ctx.cancel, ctx.progress)
            .await?;
        self.port.restart(disk).await.context(WrittenNotRestarted)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::run::{Driver, Goal, Next};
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
        img[1 << 19..(1 << 19) + pack::EMPTY.len()].copy_from_slice(pack::EMPTY);
        let path = dir.join("base.img");
        std::fs::write(&path, &img).unwrap();
        BaseImage {
            path,
            sha256: format!("{:x}", Sha256::digest(&img)),
            pack: vec![(1 << 19, 1 << 19), (3 << 19, 1 << 19)],
        }
    }

    /// Byte range of rootfs in the small flash.
    fn rootfs_range() -> std::ops::Range<usize> {
        let mut boot = boot_partition(KERNEL, BOOTARGS, false).len() as u64;
        boot = boot.div_ceil(SECTOR);
        let (_, a, b) = layout(boot)[5];
        (a * SECTOR) as usize..((b + 1) * SECTOR) as usize
    }

    #[tokio::test]
    async fn install_and_back_on_a_small_tron() {
        let mut w = world();
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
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
        let r = rootfs_range();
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

    /// A kernel package for the small flash at path: approved for its saved uboot and the device tree of its boot
    /// unless `uboot` names another.
    fn kernel_for_flash(dir: &Path, flash: &Path, uboot: Option<&str>) -> (Bundle, Vec<u8>) {
        let itb: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let package = kernel_package(dir, &std::fs::read(flash).unwrap(), uboot, &itb);
        (package, itb)
    }

    /// A kernel package with `itb` for the flash `disk`, still with the vendor kernel in boot.
    fn kernel_package(dir: &Path, disk: &[u8], uboot: Option<&str>, itb: &[u8]) -> Bundle {
        let boot = boot_partition(KERNEL, BOOTARGS, false).len() as u64;
        let parts = layout(boot.div_ceil(SECTOR));
        let range = |i: usize| (parts[i].1 * SECTOR) as usize..((parts[i].2 + 1) * SECTOR) as usize;
        let saved_uboot = crate::store::hex(&Sha256::digest(&disk[range(0)]));
        let fdt = fit::read_boot(&disk[range(2)]).unwrap().fdt_sha256.unwrap();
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
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
        let (package, itb) = kernel_for_flash(w.dir.path(), &path, None);
        w.inputs.kernel = Some(package);
        let before = std::fs::read(&path).unwrap();
        let boot_len = boot_partition(KERNEL, BOOTARGS, false).len() as u64;
        let parts = layout(boot_len.div_ceil(SECTOR));
        let range = |i: usize| (parts[i].1 * SECTOR) as usize..((parts[i].2 + 1) * SECTOR) as usize;
        let (boot, recovery) = (range(2), range(3));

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
        let r = rootfs_range();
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
            system_written: true,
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
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
        let (package, itb) = kernel_for_flash(w.dir.path(), &path, None);
        w.inputs.kernel = Some(package);
        let before = std::fs::read(&path).unwrap();
        let boot_len = boot_partition(KERNEL, BOOTARGS, false).len() as u64;
        let parts = layout(boot_len.div_ceil(SECTOR));
        let range = |i: usize| (parts[i].1 * SECTOR) as usize..((parts[i].2 + 1) * SECTOR) as usize;
        let (boot, recovery) = (range(2), range(3));
        let r = rootfs_range();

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
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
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
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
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
        let boot_len = boot_partition(KERNEL, BOOTARGS, false).len() as u64;
        let parts = layout(boot_len.div_ceil(SECTOR));
        let boot = (parts[2].1 * SECTOR) as usize..((parts[2].2 + 1) * SECTOR) as usize;
        assert_eq!(std::fs::read(&path).unwrap()[boot.clone()], before[boot]);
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
            wifi: crate::mower::Wifi {
                name: "Heim".into(),
                key: Secret::new("geheim123".into()),
                hidden: false,
            },
            device_name: "mowbite-ab12".into(),
            setup_wifi_key: Secret::new("x".into()),
            install_id: Secret::new("0123456789abcdef0123456789abcdef".into()),
            bundles: vec![bundle],
            kernel: None,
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
            system_written: false,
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

    fn flip_last_rootfs_byte(path: &Path) {
        let mut disk = std::fs::read(path).unwrap();
        disk[rootfs_range().end - 1] ^= 1;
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
        flip_last_rootfs_byte(&path);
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
        let (path, section) = flash(w.dir.path());
        w.tables = Tables { raw: section };
        w.base = base(w.dir.path());
        w.inputs.setup_wifi_key = Secret::new("setup-key-1".into());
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
