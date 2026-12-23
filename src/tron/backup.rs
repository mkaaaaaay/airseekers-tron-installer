//! The backup of the whole flash, area by area: everything once into the store (seekable zstd, the sha256 is over
//! the raw bytes), the start areas and the rootfs a second time and compared, so a reading fault cannot slip in
//! unnoticed. Each saved file is unpacked once more and checked; the progress counts that too. A run after an abort
//! keeps the finished files and goes on inside the area that was not finished.

use super::seekable::{FRAME, FrameWriter, SeekableReader, Sizes, WholeFrames};
use crate::disk::{Disk, SECTOR};
use crate::mower::{Backup, Cancel, Meter, Part, Progress};
use crate::store::{Done, NewFile, Store, sha256_of};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};

/// Sectors per read call (8 MiB).
pub const READ_SECTORS: u64 = 16384;
/// Areas read twice: everything the loader and kernel start from, and the partition that gets written.
const TWICE: [&str; 6] = ["flash-start", "uboot", "misc", "boot", "recovery", "rootfs"];
/// The loader writes misc on restarts, so between runs it may differ from the backup.
const CHANGES_ON_RESTART: &str = "misc";
/// The vendor system writes to it on every start: as long as it is as saved, so are the areas read once.
const WRITTEN_ON_START: &str = "rootfs";
/// What a run says when an area saved in an earlier run differs from the device now.
const CHANGED: &str = "the Tron changed since this backup was started (it started its system or was updated): \
                       start again with a new, empty backup folder";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Area {
    pub name: String,
    pub first: u64,
    pub sectors: u64,
    pub twice: bool,
}

impl Area {
    pub fn file(&self) -> String {
        file_name(&self.name)
    }
}

/// The store file of an area.
pub fn file_name(area: &str) -> String {
    format!("{area}.img.zst")
}

/// The whole flash as areas in order: before the first partition, the partitions, gaps between them, after the last.
pub fn areas(table: &[Part], disk_sectors: u64) -> Result<Vec<Area>> {
    let mut parts = table.to_vec();
    parts.sort_by_key(|p| p.first_sector);
    let mut out = Vec::new();
    let mut at = 0;
    let mut push = |name: String, first: u64, end: u64| {
        if end > first {
            let twice = TWICE.contains(&name.as_str());
            out.push(Area {
                name,
                first,
                sectors: end - first,
                twice,
            });
        }
    };
    for (i, p) in parts.iter().enumerate() {
        ensure!(
            p.first_sector >= at,
            "partition {} overlaps the one before",
            p.name
        );
        ensure!(
            p.last_sector < disk_sectors,
            "partition {} reaches past the flash",
            p.name
        );
        ensure!(
            p.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !p.name.is_empty(),
            "partition name {:?} cannot name a backup file",
            p.name
        );
        let gap = if i == 0 {
            "flash-start".to_string()
        } else {
            format!("gap-{at}")
        };
        push(gap, at, p.first_sector);
        push(p.name.clone(), p.first_sector, p.last_sector + 1);
        at = p.last_sector + 1;
    }
    push("flash-end".to_string(), at, disk_sectors);
    Ok(out)
}

/// Reads one area front to back and returns its sha256.
pub async fn read_area<D: Disk>(
    disk: &mut D,
    area: &Area,
    meter: &mut Meter<'_>,
) -> Result<String> {
    read_from(disk, area, 0, Sha256::new(), meter, &mut |_| Ok(())).await
}

/// Reads an area from its sector `at` to its end, hands every piece to `sink` and returns the sha256 of the whole
/// area; `hash` holds what lies before.
async fn read_from<D: Disk>(
    disk: &mut D,
    area: &Area,
    mut at: u64,
    mut hash: Sha256,
    meter: &mut Meter<'_>,
    sink: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<String> {
    meter.add(0)?;
    let mut buf = vec![0u8; (READ_SECTORS * SECTOR) as usize];
    while at < area.sectors {
        let n = READ_SECTORS.min(area.sectors - at);
        let piece = &mut buf[..(n * SECTOR) as usize];
        disk.read(area.first + at, piece).await?;
        hash.update(&*piece);
        sink(piece)?;
        at += n;
        meter.add(n * SECTOR)?;
    }
    Ok(format!("{:x}", hash.finalize()))
}

struct ToFile(NewFile);

impl Write for ToFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf).map_err(std::io::Error::other)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The raw bytes of a saved area whose file the caller checked.
pub fn unpack(store: &Store, name: &str) -> Result<impl Read + use<>> {
    Ok(zstd::Decoder::new(File::open(store.path(name)?)?)?)
}

/// The raw bytes of a saved area, after its file passed the check against SHA256SUMS.
pub fn open_raw(store: &Store, name: &str) -> Result<impl Read + use<>> {
    store.verify(name, &mut |_| Ok(()))?;
    unpack(store, name)
}

/// Random reads of a saved area, after its file passed the check against SHA256SUMS in this run of the program;
/// `done` gets the bytes read for that.
pub fn open_seekable(store: &Store, name: &str, done: Done) -> Result<SeekableReader> {
    store.verify_once(name, done)?;
    SeekableReader::open(File::open(store.path(name)?)?).with_context(|| {
        format!("{name}: made by an older installer, start again with a new, empty backup folder")
    })
}

/// The first area read twice (misc aside) whose bytes on the device differ from the backup, None when all match:
/// with WRITTEN_ON_START among them that also means the areas read once are still as saved.
pub async fn differs_from_device<D: Disk>(
    disk: &mut D,
    backup: &Backup,
    skip: &[&str],
    cancel: &Cancel,
    progress: &dyn Progress,
) -> Result<Option<String>> {
    let compared: Vec<Area> = areas(&backup.table, disk.sectors())?
        .into_iter()
        .filter(|a| a.twice && a.name != CHANGES_ON_RESTART && !skip.contains(&a.name.as_str()))
        .collect();
    let total: u64 = compared.iter().map(|a| a.sectors * SECTOR).sum();
    let mut meter = Meter::new(progress, cancel, total);
    for area in &compared {
        let want = backup
            .files
            .iter()
            .find(|(f, _)| *f == area.file())
            .map(|(_, sum)| sum.clone())
            .with_context(|| format!("the backup has no {}", area.file()))?;
        let got = read_area(disk, area, &mut meter).await?;
        if got != want {
            return Ok(Some(area.name.clone()));
        }
    }
    Ok(None)
}

/// What an aborted run left whole of an area: the frames, the hash of the file and of the raw bytes up to there.
#[derive(Default)]
struct Kept {
    frames: Vec<Sizes>,
    file: Sha256,
    raw: Sha256,
}

/// The whole frames of the unfinished file of an area. An area read twice is compared with the device as far as they
/// go; nothing is kept when it differs, as after a start of the Tron.
async fn kept<D: Disk>(
    disk: &mut D,
    area: &Area,
    store: &Store,
    meter: &mut Meter<'_>,
) -> Result<Kept> {
    let mut kept = Kept::default();
    let Some(file) = store.unfinished(&area.file())? else {
        return Ok(kept);
    };
    let before = meter.done;
    let mut frames = WholeFrames::new(file);
    let mut now = vec![0u8; FRAME];
    let mut at = area.first;
    let each = FRAME as u64 / SECTOR;
    while at + each <= area.first + area.sectors
        && let Some((packed, raw)) = frames.next()?
    {
        if area.twice {
            disk.read(at, &mut now).await?;
            if now != raw {
                meter.done = before;
                return Ok(Kept::default());
            }
            meter.add(FRAME as u64)?;
        }
        kept.file.update(&packed);
        kept.raw.update(&raw);
        kept.frames.push((packed.len() as u32, FRAME as u32));
        at += each;
        meter.add(FRAME as u64)?;
    }
    Ok(kept)
}

/// Saves an area that is not in the store yet, behind the frames kept from an aborted run.
async fn save<D: Disk>(
    disk: &mut D,
    area: &Area,
    kept: Kept,
    store: &mut Store,
    meter: &mut Meter<'_>,
) -> Result<String> {
    let name = area.file();
    let file = if kept.frames.is_empty() {
        store.discard_unfinished(&name)?;
        store.create_new(&name)?
    } else {
        let len = kept
            .frames
            .iter()
            .map(|&(packed, _)| u64::from(packed))
            .sum();
        store.go_on(&name, len, kept.file)?
    };
    let from = (kept.frames.len() * FRAME) as u64 / SECTOR;
    let mut packed = FrameWriter::after(ToFile(file), kept.frames);
    let sum = read_from(disk, area, from, kept.raw.clone(), meter, &mut |b| {
        packed.write_all(b)
    })
    .await?;
    let file = packed.finish()?;
    // Checked before its line goes into SHA256SUMS: a finished file always unpacks to what was read, front to back
    // and by its seek table.
    ensure!(
        sha256_of(unpack(store, &name)?, &mut |n| meter.add(n))? == sum
            && SeekableReader::open(File::open(store.path(&name)?)?)?.len()
                == area.sectors * SECTOR,
        "{name}: the saved file does not unpack to what was read"
    );
    file.0.finish()?;
    store.found_good(&name);
    if area.twice {
        // The kept frames had their second read.
        let again = read_from(disk, area, from, kept.raw, meter, &mut |_| Ok(())).await?;
        ensure!(
            again == sum,
            "{}: the second read differs from the first, the USB connection is not reliable",
            area.name
        );
    }
    Ok(sum)
}

/// Saves every area that is not in the store yet and returns (file, sha256) of all of them. Finished files are kept
/// as they are and compared with the device; a second read that differs ends the backup with an error.
pub async fn backup<D: Disk>(
    disk: &mut D,
    table: &[Part],
    store: &mut Store,
    cancel: &Cancel,
    progress: &dyn Progress,
) -> Result<Vec<(String, String)>> {
    let areas = areas(table, disk.sectors())?;
    let total: u64 = areas
        .iter()
        .map(|a| a.sectors * SECTOR * if a.twice { 3 } else { 2 })
        .sum();
    let mut meter = Meter::new(progress, cancel, total);
    // The device was compared with a WRITTEN_ON_START saved in an earlier run.
    let mut unchanged = false;
    let mut out = Vec::new();
    for area in &areas {
        let name = area.file();
        let len = area.sectors * SECTOR;
        let sum = if store.recorded(&name)?.is_some() {
            meter.add(len)?;
            let sum = sha256_of(open_raw(store, &name)?, &mut |n| meter.add(n))?;
            if area.name == CHANGES_ON_RESTART {
                meter.add(len)?;
            } else if area.twice {
                let now = read_area(disk, area, &mut meter).await?;
                ensure!(now == sum, "{}: {CHANGED}", area.name);
                unchanged |= area.name == WRITTEN_ON_START;
            }
            sum
        } else {
            // An area read once has no second read to tell a change: it goes on only where nothing changed.
            let kept = if area.twice || unchanged {
                kept(disk, area, store, &mut meter).await?
            } else {
                Kept::default()
            };
            save(disk, area, kept, store, &mut meter).await?
        };
        out.push((name, sum));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{Fault, FileDisk};
    use crate::store::SUMS;
    use std::cell::Cell;
    use std::path::Path;

    fn part(name: &str, first: u64, last: u64) -> Part {
        Part {
            name: name.into(),
            first_sector: first,
            last_sector: last,
        }
    }

    fn table() -> Vec<Part> {
        vec![
            part("boot", 64, 127),
            part("uboot", 16, 31),
            part("rootfs", 128, 299),
            part("oem", 310, 399),
        ]
    }

    #[test]
    fn areas_cover_the_flash_without_overlap() {
        let a = areas(&table(), 512).unwrap();
        let names: Vec<&str> = a.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "flash-start",
                "uboot",
                "gap-32",
                "boot",
                "rootfs",
                "gap-300",
                "oem",
                "flash-end"
            ]
        );
        let mut at = 0;
        for x in &a {
            assert_eq!(x.first, at);
            at += x.sectors;
        }
        assert_eq!(at, 512);
        let twice: Vec<&str> = a
            .iter()
            .filter(|a| a.twice)
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(twice, ["flash-start", "uboot", "boot", "rootfs"]);
        assert!(areas(&[part("a", 10, 20), part("b", 20, 30)], 512).is_err());
        assert!(areas(&[part("a", 10, 600)], 512).is_err());
        assert!(areas(&[part("../x", 10, 20)], 512).is_err());
    }

    struct Bytes(Cell<(u64, u64)>);
    impl Progress for Bytes {
        fn step(&self, _: &'static str) {}
        fn bytes(&self, done: u64, total: u64) {
            self.0.set((done, total));
        }
    }

    fn flash(sectors: u64) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        let data: Vec<u8> = (0..sectors * SECTOR).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(f.path(), data).unwrap();
        f
    }

    #[tokio::test]
    async fn saves_each_area_with_its_hash_and_counts_the_second_reads() {
        let f = flash(512);
        let mut disk = FileDisk::open(f.path(), vec![]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let p = Bytes(Cell::new((0, 0)));
        let files = backup(&mut disk, &table(), &mut store, &Cancel::default(), &p)
            .await
            .unwrap();
        assert_eq!(files.len(), 8);
        let raw = std::fs::read(f.path()).unwrap();
        let mut rootfs = Vec::new();
        open_raw(&store, "rootfs.img.zst")
            .unwrap()
            .read_to_end(&mut rootfs)
            .unwrap();
        assert_eq!(rootfs, &raw[128 * 512..300 * 512]);
        let (_, sum) = files.iter().find(|(f, _)| f == "rootfs.img.zst").unwrap();
        assert_eq!(*sum, format!("{:x}", Sha256::digest(&rootfs)));
        for (name, _) in &files {
            store.verify(name, &mut |_| Ok(())).unwrap();
        }
        assert_eq!(
            p.0.get(),
            (
                2 * 512 * 512 + (16 + 16 + 64 + 172) * 512,
                2 * 512 * 512 + (16 + 16 + 64 + 172) * 512
            )
        );
    }

    #[tokio::test]
    async fn goes_on_after_an_abort_and_keeps_finished_files() {
        let f = flash(512);
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let p = Bytes(Cell::new((0, 0)));
        // Reads: flash-start, again, uboot, again, then the gap fails.
        let mut disk = FileDisk::open(f.path(), vec![Fault::FailAt(4)]).unwrap();
        assert!(
            backup(&mut disk, &table(), &mut store, &Cancel::default(), &p)
                .await
                .is_err()
        );
        let before = std::fs::metadata(store.path("uboot.img.zst").unwrap())
            .unwrap()
            .modified()
            .unwrap();
        assert!(store.path("gap-32.img.zst").unwrap().exists());
        let mut disk = FileDisk::open(f.path(), vec![]).unwrap();
        backup(&mut disk, &table(), &mut store, &Cancel::default(), &p)
            .await
            .unwrap();
        let (done, total) = p.0.get();
        assert_eq!(done, total);
        let after = std::fs::metadata(store.path("uboot.img.zst").unwrap())
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after);
    }

    /// Flips a byte of one sector on its second read only.
    struct FlipOnce {
        disk: FileDisk,
        sector: u64,
        seen: u32,
    }
    impl Disk for FlipOnce {
        fn sectors(&self) -> u64 {
            self.disk.sectors()
        }
        async fn read(&mut self, first: u64, buf: &mut [u8]) -> Result<()> {
            self.disk.read(first, buf).await?;
            let n = buf.len() as u64 / SECTOR;
            if (first..first + n).contains(&self.sector) {
                self.seen += 1;
                if self.seen == 2 {
                    buf[((self.sector - first) * SECTOR) as usize] ^= 1;
                }
            }
            Ok(())
        }
        async fn write(&mut self, first: u64, buf: &[u8]) -> Result<()> {
            self.disk.write(first, buf).await
        }
    }

    #[tokio::test]
    async fn a_second_read_that_differs_stops_the_backup() {
        let f = flash(512);
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let p = Bytes(Cell::new((0, 0)));
        let mut disk = FlipOnce {
            disk: FileDisk::open(f.path(), vec![]).unwrap(),
            sector: 200,
            seen: 0,
        };
        let err = backup(&mut disk, &table(), &mut store, &Cancel::default(), &p)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("rootfs: the second read differs"),
            "{err}"
        );
    }

    /// Notes what is read, as (first, sectors).
    struct Reads {
        disk: FileDisk,
        seen: Vec<(u64, u64)>,
    }
    impl Reads {
        fn of(flash: &tempfile::NamedTempFile) -> Self {
            Reads {
                disk: FileDisk::open(flash.path(), vec![]).unwrap(),
                seen: Vec::new(),
            }
        }
        /// How often the sector was read.
        fn count(&self, sector: u64) -> usize {
            let holds = |&&(first, n): &&(u64, u64)| (first..first + n).contains(&sector);
            self.seen.iter().filter(holds).count()
        }
    }
    impl Disk for Reads {
        fn sectors(&self) -> u64 {
            self.disk.sectors()
        }
        async fn read(&mut self, first: u64, buf: &mut [u8]) -> Result<()> {
            self.seen.push((first, buf.len() as u64 / SECTOR));
            self.disk.read(first, buf).await
        }
        async fn write(&mut self, first: u64, buf: &[u8]) -> Result<()> {
            self.disk.write(first, buf).await
        }
    }

    /// Sectors of a frame.
    const F: u64 = FRAME as u64 / SECTOR;
    /// rootfs and oem of two frames and a bit each.
    const ROOTFS: u64 = 64;
    const OEM: u64 = ROOTFS + 2 * F + 40;

    /// A flash with those two, its finished backup in the store, and what the backup lists.
    async fn finished(dir: &Path) -> (tempfile::NamedTempFile, Vec<Part>, Vec<(String, String)>) {
        let table = vec![
            part("rootfs", ROOTFS, OEM - 1),
            part("oem", OEM, OEM + 2 * F + 79),
        ];
        let f = flash(OEM + 2 * F + 100);
        let mut store = Store::open(dir).unwrap();
        let files = go(&mut Reads::of(&f), &table, &mut store).await.unwrap();
        (f, table, files)
    }

    /// The backup with a bar that has to end full.
    async fn go(
        disk: &mut Reads,
        table: &[Part],
        store: &mut Store,
    ) -> Result<Vec<(String, String)>> {
        let p = Bytes(Cell::new((0, 0)));
        let files = backup(disk, table, store, &Cancel::default(), &p).await?;
        assert_eq!(p.0.get().0, p.0.get().1);
        Ok(files)
    }

    /// The folder as an abort in `area` leaves it: its file cut to `len` bytes, nothing of the areas after it.
    fn abort_in(dir: &Path, area: &str, len: u64) {
        let sums = std::fs::read_to_string(dir.join(SUMS)).unwrap();
        let mut keep = String::new();
        let mut names = sums.lines().map(|l| (l, l.split_once("  ").unwrap().1));
        for (line, name) in names.by_ref() {
            if name == file_name(area) {
                break;
            }
            keep += &format!("{line}\n");
        }
        for (_, name) in names {
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        std::fs::write(dir.join(SUMS), keep).unwrap();
        let file = File::options()
            .write(true)
            .open(dir.join(file_name(area)))
            .unwrap();
        file.set_len(len).unwrap();
    }

    /// Where the frames of a finished file end.
    fn frame_ends(dir: &Path, area: &str) -> Vec<u64> {
        let mut frames = WholeFrames::new(File::open(dir.join(file_name(area))).unwrap());
        let mut end = 0;
        std::iter::from_fn(|| frames.next().unwrap())
            .map(|(packed, _)| {
                end += packed.len() as u64;
                end
            })
            .collect()
    }

    #[tokio::test]
    async fn an_abort_inside_an_area_goes_on_behind_its_whole_frames() {
        let dir = tempfile::tempdir().unwrap();
        let (f, table, files) = finished(dir.path()).await;
        for (area, first, again) in [("oem", OEM, 0), ("rootfs", ROOTFS, 1)] {
            let whole = std::fs::read(dir.path().join(file_name(area))).unwrap();
            let ends = frame_ends(dir.path(), area);
            assert_eq!(ends.len(), 2);
            // Cut inside the second frame, or only the line in SHA256SUMS is missing.
            for (len, frames) in [(ends[0] + 9, 1), (whole.len() as u64, 2)] {
                abort_in(dir.path(), area, len);
                let mut disk = Reads::of(&f);
                let mut store = Store::open(dir.path()).unwrap();
                assert_eq!(go(&mut disk, &table, &mut store).await.unwrap(), files);
                assert!(std::fs::read(dir.path().join(file_name(area))).unwrap() == whole);
                // Kept frames of the rootfs were compared with the device, all behind them is read as ever.
                let kept = first + frames * F - 1;
                assert_eq!(disk.count(kept), again, "{area} at {len}");
                assert_eq!(disk.count(kept + 1), again + 1, "{area} at {len}");
            }
        }
    }

    #[tokio::test]
    async fn a_broken_frame_or_a_foreign_file_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let (f, table, files) = finished(dir.path()).await;
        let path = dir.path().join(file_name("oem"));
        let whole = std::fs::read(&path).unwrap();
        let ends = frame_ends(dir.path(), "oem");
        let mut broken = whole.clone();
        broken[ends[0] as usize + 40] ^= 1;
        // As a cut power supply leaves it: the length is there, the bytes are not.
        let mut zeros = whole.clone();
        zeros[ends[0] as usize..].fill(0);
        let single = zstd::encode_all(&vec![1u8; 2 * FRAME][..], 3).unwrap();
        for (left, frames) in [(broken, 1), (zeros, 1), (single, 0)] {
            abort_in(dir.path(), "oem", 0);
            std::fs::write(&path, &left).unwrap();
            let mut disk = Reads::of(&f);
            let mut store = Store::open(dir.path()).unwrap();
            assert_eq!(go(&mut disk, &table, &mut store).await.unwrap(), files);
            assert!(std::fs::read(&path).unwrap() == whole);
            assert_eq!(disk.count(OEM), 1 - frames.min(1));
            assert_eq!(disk.count(OEM + frames as u64 * F), 1);
        }
    }

    // A backup never holds an area of two times: half before a start of the Tron, half after.
    #[tokio::test]
    async fn a_tron_that_started_since_the_abort_is_not_mixed_into_the_backup() {
        let change = |f: &tempfile::NamedTempFile, sector: u64| {
            let mut data = std::fs::read(f.path()).unwrap();
            data[(sector * SECTOR) as usize] ^= 1;
            std::fs::write(f.path(), data).unwrap();
        };
        // rootfs is unfinished: read from its start, as it is now.
        let dir = tempfile::tempdir().unwrap();
        let (f, table, files) = finished(dir.path()).await;
        abort_in(dir.path(), "rootfs", frame_ends(dir.path(), "rootfs")[1]);
        change(&f, ROOTFS + F);
        let mut store = Store::open(dir.path()).unwrap();
        let mut disk = Reads::of(&f);
        let now = go(&mut disk, &table, &mut store).await.unwrap();
        assert_ne!(now, files);
        let mut raw = Vec::new();
        let mut saved = open_raw(&store, &file_name("rootfs")).unwrap();
        saved.read_to_end(&mut raw).unwrap();
        let range = (ROOTFS * SECTOR) as usize..(OEM * SECTOR) as usize;
        assert!(raw == std::fs::read(f.path()).unwrap()[range]);

        // oem is unfinished behind a rootfs that changed: the owner starts again.
        abort_in(dir.path(), "oem", frame_ends(dir.path(), "oem")[0]);
        change(&f, ROOTFS);
        let mut store = Store::open(dir.path()).unwrap();
        let mut disk = Reads::of(&f);
        let err = go(&mut disk, &table, &mut store).await.unwrap_err();
        assert!(err.to_string().contains(CHANGED), "{err}");
        assert_eq!(disk.count(OEM), 0);
    }

    #[tokio::test]
    async fn an_area_read_once_before_the_rootfs_starts_again() {
        let dir = tempfile::tempdir().unwrap();
        let table = vec![part("backup", 64, 99 + F), part("rootfs", 100 + F, 199 + F)];
        let f = flash(220 + F);
        let mut store = Store::open(dir.path()).unwrap();
        let files = go(&mut Reads::of(&f), &table, &mut store).await.unwrap();
        abort_in(dir.path(), "backup", frame_ends(dir.path(), "backup")[0]);
        let mut disk = Reads::of(&f);
        let mut store = Store::open(dir.path()).unwrap();
        assert_eq!(go(&mut disk, &table, &mut store).await.unwrap(), files);
        assert_eq!(disk.count(64), 1);
    }

    #[tokio::test]
    async fn cancel_stops_before_the_next_read() {
        let f = flash(512);
        let mut disk = FileDisk::open(f.path(), vec![]).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let cancel = Cancel::default();
        cancel.set();
        let p = Bytes(Cell::new((0, 0)));
        let err = backup(&mut disk, &table(), &mut store, &cancel, &p)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "cancelled");
    }
}
