//! Back to the vendor system: prove that the backup belongs to this flash, then write the saved partitions this
//! folder changed back into their windows. misc is left out of the proof because the loader writes it on restarts.

use super::backup::{Area, areas, file_name, read_area, unpack};
use crate::disk::Disk;
use crate::mower::{Backup, Cancel, Meter, Part, Progress, WritePlan};
use crate::store::{Store, sha256_of};
use anyhow::{Context, Result, ensure};

/// Areas MowBite OS itself never writes; their sha256 ties a backup to one device. The installer writes boot and
/// recovery when the owner takes the MowBite kernel.
pub const FINGERPRINT: [&str; 4] = ["flash-start", "uboot", "boot", "recovery"];
/// What the installer may have written on top of the system: left out of the proof once it wrote there.
pub const KERNEL_AREAS: [&str; 2] = ["boot", "recovery"];

/// The fingerprint of a finished backup: (area, sha256) from its file list.
pub fn fingerprint(files: &[(String, String)]) -> Result<Vec<(String, String)>> {
    FINGERPRINT
        .iter()
        .map(|name| {
            let file = file_name(name);
            files
                .iter()
                .find(|(f, _)| *f == file)
                .map(|(_, sum)| (name.to_string(), sum.clone()))
                .with_context(|| format!("the backup has no {file}"))
        })
        .collect()
}

/// Reads the fingerprint areas but `skip` from the device and compares them and the partition table with the
/// backup.
pub async fn belongs_here<D: Disk>(
    disk: &mut D,
    table_now: &[Part],
    backup: &Backup,
    skip: &[&str],
) -> Result<()> {
    ensure!(
        table_now == backup.table,
        "the partition table differs from the one in the backup"
    );
    let all = areas(table_now, disk.sectors())?;
    // Every area of the proof but `skip`, also one the backup lacks: a backup without it proves nothing.
    for name in FINGERPRINT.iter().filter(|n| !skip.contains(n)) {
        let want = backup
            .fingerprint
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, sum)| sum)
            .with_context(|| format!("the backup has no fingerprint of {name}"))?;
        let area: &Area = all
            .iter()
            .find(|a| a.name == *name)
            .with_context(|| format!("no area {name}"))?;
        let got = read_area(
            disk,
            area,
            &mut Meter::silent(&Cancel::default()),
            &mut |_| Ok(()),
        )
        .await?;
        ensure!(
            got == *want,
            "{name} differs from the backup: this backup belongs to another mower"
        );
    }
    Ok(())
}

/// The plan that writes the saved partition `name` back and its unpacked bytes; the file is checked against
/// SHA256SUMS and its raw sha256 against the backup before anything is written.
pub fn plan(
    store: &Store,
    backup: &Backup,
    name: &str,
    cancel: &Cancel,
    progress: &dyn Progress,
) -> Result<(WritePlan, impl std::io::Read + use<>)> {
    let part = backup
        .table
        .iter()
        .find(|p| p.name == name)
        .with_context(|| format!("the backup has no {name} partition"))?;
    let file = file_name(name);
    let (_, sha256) = backup
        .files
        .iter()
        .find(|(f, _)| *f == file)
        .with_context(|| format!("{file} is not in the backup"))?;
    let sectors = part.last_sector - part.first_sector + 1;
    let mut meter = Meter::new(progress, cancel, store.size(&file) + sectors * 512);
    store.verify(&file, &mut |n| meter.add(n))?;
    let unpacked = sha256_of(unpack(store, &file)?, &mut |n| meter.add(n))?;
    ensure!(
        unpacked == *sha256,
        "{file} does not unpack to the rootfs that was saved"
    );
    let plan = WritePlan {
        partition: part.name.clone(),
        first_sector: part.first_sector,
        sectors,
        partition_sectors: sectors,
        image: store.path(&file)?,
        sha256: sha256.clone(),
        also: Vec::new(),
    };
    Ok((plan, unpack(store, &file)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::FileDisk;
    use crate::mower::Progress;
    use crate::tron::backup::backup;
    use crate::tron::image::write_and_verify;

    struct Quiet;
    impl Progress for Quiet {
        fn step(&self, _: &'static str) {}
        fn bytes(&self, _: u64, _: u64) {}
    }

    fn table() -> Vec<Part> {
        let p = |n: &str, a, b| Part {
            name: n.into(),
            first_sector: a,
            last_sector: b,
        };
        vec![
            p("uboot", 16, 31),
            p("misc", 32, 39),
            p("boot", 40, 63),
            p("recovery", 64, 79),
            p("rootfs", 80, 199),
        ]
    }

    async fn saved(flash: &std::path::Path, store: &mut Store) -> Backup {
        let mut disk = FileDisk::open(flash, vec![]).unwrap();
        let files = backup(&mut disk, &table(), store, &Cancel::default(), &Quiet)
            .await
            .unwrap();
        Backup {
            table: table(),
            fingerprint: fingerprint(&files).unwrap(),
            files,
        }
    }

    #[tokio::test]
    async fn writes_the_saved_rootfs_back_onto_the_same_mower() {
        let dir = tempfile::tempdir().unwrap();
        let flash = dir.path().join("flash.img");
        let original: Vec<u8> = (0..256 * 512).map(|i| (i % 241) as u8).collect();
        std::fs::write(&flash, &original).unwrap();
        let mut store = Store::open(&dir.path().join("backup")).unwrap();
        let b = saved(&flash, &mut store).await;
        // MowBite OS in rootfs, and the loader wrote misc.
        let mut changed = original.clone();
        changed[80 * 512..200 * 512].fill(0x42);
        changed[32 * 512] ^= 1;
        std::fs::write(&flash, &changed).unwrap();

        let mut disk = FileDisk::open(&flash, vec![]).unwrap();
        belongs_here(&mut disk, &table(), &b, &[]).await.unwrap();
        let (plan, mut src) = plan(&store, &b, "rootfs", &Cancel::default(), &Quiet).unwrap();
        write_and_verify(disk, &table(), &mut src, &plan, &Cancel::default(), &Quiet)
            .await
            .unwrap();
        let after = std::fs::read(&flash).unwrap();
        assert_eq!(&after[80 * 512..200 * 512], &original[80 * 512..200 * 512]);
        assert_eq!(after[32 * 512], changed[32 * 512]);
    }

    #[tokio::test]
    async fn another_mower_or_a_changed_backup_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let flash = dir.path().join("flash.img");
        std::fs::write(&flash, vec![7u8; 256 * 512]).unwrap();
        let mut store = Store::open(&dir.path().join("backup")).unwrap();
        let b = saved(&flash, &mut store).await;

        let mut other = vec![7u8; 256 * 512];
        other[45 * 512] = 8;
        std::fs::write(&flash, &other).unwrap();
        let mut disk = FileDisk::open(&flash, vec![]).unwrap();
        let err = belongs_here(&mut disk, &table(), &b, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("boot differs"), "{err}");
        // A folder that wrote the kernel leaves boot and recovery out of the proof.
        belongs_here(&mut disk, &table(), &b, &KERNEL_AREAS)
            .await
            .unwrap();
        let mut t = table();
        t[4].last_sector = 198;
        assert!(belongs_here(&mut disk, &t, &b, &[]).await.is_err());
        // A backup without the whole fingerprint proves nothing.
        std::fs::write(&flash, vec![7u8; 256 * 512]).unwrap();
        let mut disk = FileDisk::open(&flash, vec![]).unwrap();
        belongs_here(&mut disk, &table(), &b, &[]).await.unwrap();
        let mut part = b.clone();
        part.fingerprint.retain(|(n, _)| n != "uboot");
        let err = belongs_here(&mut disk, &table(), &part, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no fingerprint of uboot"), "{err}");

        std::fs::write(store.path("rootfs.img.zst").unwrap(), vec![0u8; 120 * 512]).unwrap();
        let Err(err) = plan(&store, &b, "rootfs", &Cancel::default(), &Quiet) else {
            panic!("a changed backup file passed");
        };
        assert!(
            err.to_string().contains("changed since the backup"),
            "{err}"
        );
    }
}
