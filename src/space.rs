//! Free space for the backup and the work folder, checked before the mower is connected.

use crate::mower::Space;
use crate::run::BACKUP_FILE;
use crate::store::recorded_in;
use anyhow::{Result, bail, ensure};
use std::path::{Path, PathBuf};

/// The folder itself or the nearest one above it that exists; on a drive that is not there, that drive.
fn existing(dir: &Path) -> PathBuf {
    let mut at = dir.to_path_buf();
    while !at.exists() {
        match at.parent() {
            Some(up) if !up.as_os_str().is_empty() => at = up.to_path_buf(),
            _ if dir.is_absolute() => return at,
            _ => return PathBuf::from("."),
        }
    }
    at
}

/// Bytes free for this user on the file system that holds dir.
pub fn free_bytes(dir: &Path) -> Result<u64> {
    let at = existing(dir);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(at.as_os_str().as_bytes())?;
        let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: path is a NUL-terminated string and st is space for one statvfs.
        let rc = unsafe { libc::statvfs(path.as_ptr(), st.as_mut_ptr()) };
        ensure!(rc == 0, "no free space known for {}", at.display());
        // SAFETY: statvfs filled it.
        let st = unsafe { st.assume_init() };
        // Narrower than u64 on some Unix systems.
        #[allow(clippy::useless_conversion)]
        let free = u64::from(st.f_bavail).saturating_mul(u64::from(st.f_frsize));
        Ok(free)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = at.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut free = 0u64;
        // SAFETY: wide is NUL-terminated, free is a valid u64, the other outputs are optional.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        ensure!(ok != 0, "no free space known for {}", at.display());
        Ok(free)
    }
}

/// What the file system of a folder does with large files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Files {
    /// Zero blocks a program leaves out take no room.
    Holes,
    /// Every byte takes room; also said of a file system that is not known.
    Full,
    /// None can be larger than 4 GB: FAT32, as many USB sticks have it.
    Small,
}

#[cfg(target_os = "linux")]
fn files(dir: &Path) -> Files {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(existing(dir).as_os_str().as_bytes()) else {
        return Files::Full;
    };
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: path is a NUL-terminated string and st is space for one statfs.
    if unsafe { libc::statfs(path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return Files::Full;
    }
    // SAFETY: statfs filled it.
    files_of(unsafe { st.assume_init() }.f_type as u32)
}

/// By the magic number of statfs(2).
#[cfg(target_os = "linux")]
fn files_of(magic: u32) -> Files {
    match magic {
        // ext2 to ext4, btrfs, xfs, f2fs, zfs, tmpfs; NTFS keeps them only when mounted for it
        0xEF53 | 0x9123_683E | 0x5846_5342 | 0xF2F5_2010 | 0x2FC1_2FC1 | 0x0102_1994 => {
            Files::Holes
        }
        0x4D44 => Files::Small,
        _ => Files::Full,
    }
}

#[cfg(windows)]
fn files(dir: &Path) -> Files {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let at: Vec<u16> = existing(dir)
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut root = vec![0u16; at.len().max(260)];
    let mut flags = 0u32;
    let mut name = [0u16; 64];
    // SAFETY: at and root are NUL-terminated, the lengths are those of the buffers, the null outputs are optional.
    let ok = unsafe {
        GetVolumePathNameW(at.as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut flags,
                name.as_mut_ptr(),
                name.len() as u32,
            ) != 0
    };
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    if ok {
        files_of(&String::from_utf16_lossy(&name[..end]), flags)
    } else {
        Files::Full
    }
}

/// By the name and the flags of the volume.
#[cfg(windows)]
fn files_of(name: &str, flags: u32) -> Files {
    use windows_sys::Win32::System::SystemServices::FILE_SUPPORTS_SPARSE_FILES;
    if name.starts_with("FAT") {
        Files::Small
    } else if flags & FILE_SUPPORTS_SPARSE_FILES != 0 {
        Files::Holes
    } else {
        Files::Full
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn files(_: &Path) -> Files {
    Files::Full
}

/// Bytes the files below dir take already (a backup or work folder from an earlier run).
pub fn used_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| if m.is_file() { m.len() } else { 0 })
        .sum()
}

/// Free and still needed bytes on the file system of a folder.
#[derive(Debug, PartialEq)]
pub struct Room<'a> {
    pub dir: &'a Path,
    pub free: u64,
    pub need: u64,
}

/// The room of the backup and the work folder for what is still to come; work inside the backup folder shares its
/// space.
pub fn rooms<'a>(store: &'a Path, work: &'a Path, need: Space) -> Result<Vec<Room<'a>>> {
    let finished = recorded_in(store, BACKUP_FILE).is_ok_and(|sum| sum.is_some());
    let backup_left = if finished {
        0
    } else {
        need.backup_bytes.saturating_sub(used_bytes(store))
    };
    let work_bytes = match files(work) {
        Files::Holes => need.work_bytes,
        Files::Full | Files::Small => need.work_full_bytes,
    };
    let work_left = work_bytes.saturating_sub(used_bytes(work));
    let parts = if work.starts_with(store) {
        vec![(store, backup_left + work_left)]
    } else {
        vec![(store, backup_left), (work, work_left)]
    };
    parts
        .into_iter()
        .map(|(dir, need)| {
            Ok(Room {
                dir,
                free: free_bytes(dir)?,
                need,
            })
        })
        .collect()
}

/// Whole GB as the texts give them: 27.8 GB is "28 GB".
fn gb(bytes: u64) -> u64 {
    (bytes + 500_000_000) / 1_000_000_000
}

/// A text with the room a goal needs in it: {need}, and {need_full} where every byte of the files takes room.
pub fn fill(text: &str, need: Space) -> String {
    let all = |work: u64| gb(need.backup_bytes + work).to_string();
    text.replace("{need}", &all(need.work_bytes))
        .replace("{need_full}", &all(need.work_full_bytes))
}

/// Code of the text for what keeps the files of a run off this room.
fn lacks(room: &Room, files: Files) -> Option<&'static str> {
    if room.need == 0 {
        None
    } else if files == Files::Small {
        Some("frame.disk_fat32")
    } else {
        (room.free < room.need).then_some("frame.space_low")
    }
}

/// Whether the backup and the work folder have room for what is still to come.
pub fn check(store: &Path, work: &Path, need: Space) -> Result<()> {
    for room in rooms(store, work, need)? {
        if let Some(code) = lacks(&room, files(room.dir)) {
            bail!(
                crate::text::word(code)
                    .replace("{folder}", &room.dir.display().to_string())
                    .replace("{free}", &(room.free / 1_000_000_000).to_string())
                    .replace("{need}", &gb(room.need).to_string())
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Room for a backup and work files that take the same with and without holes.
    fn space(backup_bytes: u64, work_bytes: u64) -> Space {
        Space {
            backup_bytes,
            work_bytes,
            work_full_bytes: work_bytes,
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_that_is_not_there_has_no_free_space() {
        let gone = ('E'..='Z')
            .map(|c| PathBuf::from(format!("{c}:\\")))
            .find(|d| !d.exists())
            .unwrap();
        assert!(free_bytes(&gone.join("backup")).is_err());
    }

    #[test]
    fn a_folder_still_to_make_counts_on_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let free = free_bytes(dir.path()).unwrap();
        assert!(free > 0);
        assert!(free_bytes(&dir.path().join("a/b/c")).unwrap() > 0);
        let store = dir.path().join("b");
        assert!(check(&store, &store.join("work"), space(1, 1)).is_ok());
        assert!(check(&store, &store.join("work"), space(free, free)).is_err());
    }

    #[test]
    fn too_little_room_names_the_folder_and_both_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let free = free_bytes(dir.path()).unwrap();
        let store = dir.path().join("b");
        let error = check(&store, &store.join("work"), space(free + 2_000_000_000, 0))
            .unwrap_err()
            .to_string();
        let need = gb(free + 2_000_000_000).to_string();
        assert!(
            error.contains(&store.display().to_string()) && error.contains(&need),
            "{error}"
        );
    }

    #[test]
    fn files_already_there_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x"), vec![0u8; 1000]).unwrap();
        assert_eq!(used_bytes(dir.path()), 1000);
        assert_eq!(used_bytes(&dir.path().join("none")), 0);
        let work = dir.path().join("work");
        assert_eq!(
            rooms(dir.path(), &work, space(1500, 7)).unwrap()[0].need,
            507
        );
    }

    #[test]
    fn a_finished_backup_needs_no_more_room() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::store::Store::open(dir.path()).unwrap();
        store.create_new(BACKUP_FILE).unwrap().finish().unwrap();
        let work = dir.path().join("work");
        assert_eq!(rooms(dir.path(), &work, space(1500, 7)).unwrap()[0].need, 7);
    }

    #[test]
    fn work_files_count_whole_only_where_holes_take_room() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let need = Space {
            backup_bytes: 0,
            work_bytes: 3,
            work_full_bytes: 17,
        };
        let holes = files(dir.path()) == Files::Holes;
        let store = dir.path().join("b");
        let rooms = rooms(&store, dir.path(), need).unwrap();
        assert_eq!(rooms[1].need, if holes { 3 } else { 17 });
        // What it says is true here.
        let mut f = std::fs::File::create(dir.path().join("x")).unwrap();
        f.seek(SeekFrom::Start(64 << 20)).unwrap();
        f.write_all(b"x").unwrap();
        #[cfg(unix)]
        if holes {
            use std::os::unix::fs::MetadataExt;
            assert!(f.metadata().unwrap().blocks() * 512 < 1 << 20);
        }
    }

    #[test]
    fn fat32_takes_no_backup_but_can_hold_a_finished_one() {
        let room = |need| Room {
            dir: Path::new("b"),
            free: 10,
            need,
        };
        assert_eq!(lacks(&room(7), Files::Small), Some("frame.disk_fat32"));
        assert_eq!(lacks(&room(0), Files::Small), None);
        assert_eq!(lacks(&room(10), Files::Full), None);
        assert_eq!(lacks(&room(11), Files::Holes), Some("frame.space_low"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn file_systems_by_their_number() {
        assert_eq!(files_of(0xEF53), Files::Holes);
        assert_eq!(files_of(0x2011_BAB0), Files::Full, "exfat");
        assert_eq!(files_of(0x7366_746E), Files::Full, "ntfs3");
        assert_eq!(files_of(0x6573_5546), Files::Full, "fuse");
        assert_eq!(files_of(0x4D44), Files::Small);
    }

    #[cfg(windows)]
    #[test]
    fn file_systems_by_name_and_flags() {
        assert_eq!(files_of("NTFS", 0x40), Files::Holes);
        assert_eq!(files_of("exFAT", 0), Files::Full);
        assert_eq!(files_of("FAT32", 0), Files::Small);
        assert_ne!(files(Path::new("C:\\Windows")), Files::Small);
    }
}
