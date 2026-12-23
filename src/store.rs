//! The backup folder of one mower: files are only ever created, never replaced, and each one is listed with its
//! sha256 in SHA256SUMS once it is complete. A file without its line is unfinished and is never used; a later run may
//! go on writing it.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const SUMS: &str = "SHA256SUMS";
/// Marks a backup folder of the installer; a picked folder without it is never taken as one.
pub const MARK: &str = ".mowbite-backup";

pub struct Store {
    root: PathBuf,
    /// Finished files this run of the program read whole and found as they were saved.
    good: RefCell<HashSet<String>>,
}

/// A file being written; it counts only after finish().
pub struct NewFile {
    file: File,
    hash: Sha256,
    name: String,
    root: PathBuf,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Gets the bytes a longer read did since the last call; an error ends the read.
pub type Done<'a> = &'a mut dyn FnMut(u64) -> Result<()>;

/// sha256 of all that `read` gives.
pub fn sha256_of(mut read: impl Read, done: Done) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = read.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&hash.finalize()));
        }
        hash.update(&buf[..n]);
        done(n as u64)?;
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| path.display().to_string())?;
    sha256_of(file, &mut |_| Ok(()))
}

fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != SUMS
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !ok {
        bail!("not a valid file name in the backup: {name:?}");
    }
    Ok(())
}

/// Creates dir (and its parents) readable for its owner only: 0700 on Unix; on Windows without the inherited rights,
/// with full rights for the user who runs the program.
pub fn private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let user = std::env::var("USERNAME").context("USERNAME is not set")?;
        let status = std::process::Command::new("icacls")
            .arg(dir)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{user}:(OI)(CI)F"))
            .stdout(std::process::Stdio::null())
            .status()
            .context("icacls")?;
        anyhow::ensure!(
            status.success(),
            "icacls could not limit {} to {user}",
            dir.display()
        );
    }
    Ok(())
}

/// The sha256 recorded in SHA256SUMS of folder `root` for a finished file.
pub fn recorded_in(root: &Path, name: &str) -> Result<Option<String>> {
    let path = root.join(SUMS);
    // Only a missing list means nothing is finished; any other failure must not look like it.
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let mut found = None;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if let Some((sum, file_name)) = line.split_once("  ")
            && file_name == name
        {
            if found.is_some() {
                bail!("{name} is listed twice in {SUMS}");
            }
            found = Some(sum.to_string());
        }
    }
    Ok(found)
}

impl Store {
    /// The folder for its owner only: it holds the whole flash with keys and Wi-Fi.
    pub fn open(root: &Path) -> Result<Self> {
        private_dir(root)?;
        let mark = root.join(MARK);
        if !mark.is_file() {
            std::fs::write(&mark, "MowBite installer backup folder\n")
                .with_context(|| format!("write {}", mark.display()))?;
        }
        Ok(Store {
            root: root.to_path_buf(),
            good: RefCell::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Fails when the name exists, finished or not: an earlier backup is never overwritten.
    pub fn create_new(&mut self, name: &str) -> Result<NewFile> {
        check_name(name)?;
        let path = self.root.join(name);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .open(&path)
            .with_context(|| format!("{} exists or cannot be created", path.display()))?;
        Ok(NewFile {
            file,
            hash: Sha256::new(),
            name: name.to_string(),
            root: self.root.clone(),
        })
    }

    /// The sha256 recorded for a finished file.
    pub fn recorded(&self, name: &str) -> Result<Option<String>> {
        recorded_in(&self.root, name)
    }

    /// Reads the whole file and compares it with its line in SHA256SUMS; use the file only after this passed.
    pub fn verify(&self, name: &str, done: Done) -> Result<()> {
        check_name(name)?;
        let Some(want) = self.recorded(name)? else {
            bail!("{name} is not finished")
        };
        let got = sha256_of(File::open(self.root.join(name))?, done)?;
        if got != want {
            self.good.borrow_mut().remove(name);
            bail!("{name} changed since the backup: sha256 {got}, recorded {want}");
        }
        self.found_good(name);
        Ok(())
    }

    /// As verify, but once in a run of the program: enough to read the file for the checks and the new system. What
    /// is written back onto a mower goes through verify.
    pub fn verify_once(&self, name: &str, done: Done) -> Result<()> {
        if self.good.borrow().contains(name) {
            return Ok(());
        }
        self.verify(name, done)
    }

    /// The finished file was read whole and is what was saved.
    pub fn found_good(&self, name: &str) {
        self.good.borrow_mut().insert(name.to_owned());
    }

    /// Bytes of a file in the folder, 0 without it.
    pub fn size(&self, name: &str) -> u64 {
        std::fs::metadata(self.root.join(name)).map_or(0, |m| m.len())
    }

    /// Removes a file left unfinished by an abort, so create_new can start it again; a finished one stays.
    pub fn discard_unfinished(&mut self, name: &str) -> Result<()> {
        match std::fs::remove_file(self.not_finished(name)?) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// The path of a file that may still change: a finished one never does.
    fn not_finished(&self, name: &str) -> Result<PathBuf> {
        let path = self.path(name)?;
        if self.recorded(name)?.is_some() {
            bail!("{name} is finished and stays");
        }
        Ok(path)
    }

    /// A file left unfinished by an abort, to see how much of it is whole; None when there is none.
    pub fn unfinished(&self, name: &str) -> Result<Option<File>> {
        check_name(name)?;
        if self.recorded(name)?.is_some() {
            return Ok(None);
        }
        match File::open(self.root.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            file => Ok(Some(file?)),
        }
    }

    /// Goes on writing an unfinished file behind its first `len` bytes, whose hash so far is `hash`; the rest goes.
    pub fn go_on(&mut self, name: &str, len: u64, hash: Sha256) -> Result<NewFile> {
        let mut file = OpenOptions::new()
            .write(true)
            .open(self.not_finished(name)?)?;
        file.set_len(len)?;
        file.seek(SeekFrom::End(0))?;
        Ok(NewFile {
            file,
            hash,
            name: name.to_string(),
            root: self.root.clone(),
        })
    }

    pub fn path(&self, name: &str) -> Result<PathBuf> {
        check_name(name)?;
        Ok(self.root.join(name))
    }
}

impl NewFile {
    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        self.hash.update(data);
        self.file.write_all(data)?;
        Ok(())
    }

    /// Syncs the file, then appends its line to SHA256SUMS and syncs that too. Returns the sha256.
    pub fn finish(self) -> Result<String> {
        self.file.sync_all()?;
        let sum = hex(&self.hash.finalize());
        let mut sums = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join(SUMS))?;
        writeln!(sums, "{sum}  {}", self.name)?;
        sums.sync_all()?;
        Ok(sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_the_owner_reads_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("a/backup");
        let mut store = Store::open(&root).unwrap();
        store.create_new("x").unwrap().finish().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&root.join("x")), 0o600);
    }

    // A list that cannot be read is no empty list: nothing finished may be thrown away.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_list_keeps_every_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut f = store.create_new("boot.img").unwrap();
        f.write(b"abc").unwrap();
        f.finish().unwrap();
        let sums = dir.path().join(SUMS);
        std::fs::set_permissions(&sums, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&sums).is_ok() {
            return; // root reads it anyway
        }
        assert!(store.recorded("boot.img").is_err());
        assert!(store.discard_unfinished("boot.img").is_err());
        assert!(dir.path().join("boot.img").exists());
        std::fs::set_permissions(&sums, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn a_file_counts_only_when_finished() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut f = store.create_new("rootfs.img").unwrap();
        f.write(b"abc").unwrap();
        assert!(store.verify("rootfs.img", &mut |_| Ok(())).is_err());
        let sum = f.finish().unwrap();
        assert_eq!(
            sum,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        store.verify("rootfs.img", &mut |_| Ok(())).unwrap();
    }

    #[test]
    fn an_existing_file_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.create_new("a.img").unwrap().finish().unwrap();
        assert!(store.create_new("a.img").is_err());
        std::fs::write(dir.path().join("b.img"), b"left over").unwrap();
        assert!(store.create_new("b.img").is_err());
    }

    #[test]
    fn a_changed_file_fails_verify() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut f = store.create_new("boot.img").unwrap();
        f.write(b"original").unwrap();
        f.finish().unwrap();
        std::fs::write(dir.path().join("boot.img"), b"changed!").unwrap();
        let err = store.verify("boot.img", &mut |_| Ok(())).unwrap_err();
        assert!(
            err.to_string().contains("changed since the backup"),
            "{err}"
        );
    }

    #[test]
    fn a_file_is_read_once_for_the_checks_and_again_before_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut f = store.create_new("boot.img").unwrap();
        f.write(b"original").unwrap();
        f.finish().unwrap();
        let read = |store: &Store| {
            let mut bytes = 0;
            let mut count = |n| {
                bytes += n;
                Ok(())
            };
            store.verify_once("boot.img", &mut count).unwrap();
            bytes
        };
        assert_eq!(store.size("boot.img"), 8);
        assert_eq!((read(&store), read(&store)), (8, 0));
        // Another run of the program reads it again, and so does verify.
        assert_eq!(read(&Store::open(dir.path()).unwrap()), 8);
        std::fs::write(dir.path().join("boot.img"), b"changed!").unwrap();
        assert!(store.verify("boot.img", &mut |_| Ok(())).is_err());
        assert!(store.verify_once("boot.img", &mut |_| Ok(())).is_err());
    }

    #[test]
    fn names_stay_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        for bad in ["../x", "a/b", "", ".hidden", SUMS, "a b"] {
            assert!(store.create_new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_an_unfinished_file_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut half = store.create_new("a.img").unwrap();
        half.write(b"abc").unwrap();
        drop(half);
        assert!(store.create_new("a.img").is_err());
        store.discard_unfinished("a.img").unwrap();
        store.discard_unfinished("a.img").unwrap();
        let mut whole = store.create_new("a.img").unwrap();
        whole.write(b"abc").unwrap();
        whole.finish().unwrap();
        assert!(store.discard_unfinished("a.img").is_err());
        store.verify("a.img", &mut |_| Ok(())).unwrap();
        assert!(store.discard_unfinished("../x").is_err());
    }
}
