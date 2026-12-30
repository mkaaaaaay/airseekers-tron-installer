//! Reads the vendor rootfs from the backup without mounting it. ext4-view replays the journal in memory, so a
//! rootfs saved from a running system reads like after a clean shutdown; the backup file stays untouched.

use anyhow::{Context, Result, anyhow, bail};
use ext4_view::{Ext4, Ext4Error, Ext4Read, FileType};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::Path;

pub const MODULES: &str = "/usr/lib/modules";

struct At {
    file: File,
    offset: u64,
}

impl Ext4Read for At {
    fn read(
        &mut self,
        start: u64,
        dst: &mut [u8],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use std::io::{Read, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(self.offset + start))?;
        self.file.read_exact(dst)?;
        Ok(())
    }
}

/// Opens the ext4 file system that starts `offset` bytes into `image`.
pub fn open(image: &Path, offset: u64) -> Result<Ext4> {
    let file = File::open(image).with_context(|| format!("open {}", image.display()))?;
    load(At { file, offset }, &image.display().to_string())
}

/// Opens the ext4 file system that starts at the first byte of `read`.
pub fn load(read: impl Ext4Read + 'static, what: &str) -> Result<Ext4> {
    Ext4::load(Box::new(read)).map_err(|e| anyhow!("{what}: no readable ext4: {e}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File { size: u64, sha256: String },
    Link { target: String },
}

/// One entry of a vendor part, with what is needed to put it back exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

impl Entry {
    /// Same line as the debugfs listing of the measurements: path, type, mode, uid, gid, size, sha256 or target.
    pub fn line(&self) -> String {
        let (t, size, last) = match &self.kind {
            Kind::Dir => ("d", "-".to_string(), "-".to_string()),
            Kind::File { size, sha256 } => ("f", size.to_string(), sha256.clone()),
            Kind::Link { target } => ("l", "-".to_string(), target.clone()),
        };
        format!(
            "{} {t} {:04o} {} {} {size} {last}",
            self.path,
            self.mode & 0o7777,
            self.uid,
            self.gid
        )
    }
}

fn entry(fs: &Ext4, path: &str) -> Result<Entry> {
    let m = fs
        .symlink_metadata(path)
        .with_context(|| format!("{path} missing"))?;
    let kind = match m.file_type() {
        FileType::Directory => Kind::Dir,
        FileType::Regular => {
            let data = fs.read(path).with_context(|| format!("read {path}"))?;
            Kind::File {
                size: data.len() as u64,
                sha256: format!("{:x}", Sha256::digest(&data)),
            }
        }
        FileType::Symlink => Kind::Link {
            target: fs.read_link(path)?.display().to_string(),
        },
        other => bail!("{path} is a {other:?}, not a file, folder or link"),
    };
    Ok(Entry {
        path: path.to_string(),
        kind,
        mode: m.mode(),
        uid: m.uid(),
        gid: m.gid(),
    })
}

fn names(fs: &Ext4, dir: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for e in fs.read_dir(dir).with_context(|| format!("list {dir}"))? {
        let e = e?;
        let name = e.file_name();
        let name = name
            .as_str()
            .map_err(|_| anyhow!("name in {dir} is not UTF-8"))?;
        if name != "." && name != ".." {
            out.push(name.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// A vendor part and everything below it, folders before their contents. `part` is a path from the root.
pub fn collect(fs: &Ext4, part: &str) -> Result<Vec<Entry>> {
    let mut out = vec![entry(fs, part)?];
    if out[0].kind == Kind::Dir {
        for name in names(fs, part)? {
            out.extend(collect(fs, &format!("{part}/{name}"))?);
        }
    }
    Ok(out)
}

/// Where a link at `path` points, as a path from the root; None when it is absolute or leaves the root.
pub fn link_target(path: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut out: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    out.pop();
    for piece in target.split('/') {
        match piece {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            p => out.push(p),
        }
    }
    Some(format!("/{}", out.join("/")))
}

/// A vendor part as it goes into the pack: everything below it, each link relative and pointing into one of
/// `parts`. check and the pack both take a part only through this, so they decide alike.
pub fn take(fs: &Ext4, part: &str, parts: &[String]) -> Result<Vec<Entry>> {
    let entries = collect(fs, part)?;
    for e in &entries {
        if let Kind::Link { target } = &e.kind {
            let inside = link_target(&e.path, target).is_some_and(|to| {
                parts
                    .iter()
                    .any(|p| to == *p || to.starts_with(&format!("{p}/")))
            });
            if !inside {
                return Err(anyhow!(
                    "{}: link to {target} points outside the vendor parts",
                    e.path
                )
                .context(OutsideLink));
            }
        }
    }
    Ok(entries)
}

/// Marks the error of take() for a link that leaves the vendor parts.
#[derive(Debug)]
pub struct OutsideLink;

impl std::fmt::Display for OutsideLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("link outside the vendor parts")
    }
}

pub fn is_outside_link(e: &anyhow::Error) -> bool {
    e.downcast_ref::<OutsideLink>().is_some()
}

/// Folders under /usr/lib/modules; the vendor rootfs carries one for an older kernel next to the running one.
pub fn module_dirs(fs: &Ext4) -> Result<Vec<String>> {
    names(fs, MODULES)
}

/// The vermagic string of a kernel module ("5.10.209 SMP mod_unload aarch64"), None when it has none.
pub fn vermagic(module: &[u8]) -> Option<String> {
    const MARK: &[u8] = b"vermagic=";
    let at = module.windows(MARK.len()).position(|w| w == MARK)? + MARK.len();
    let end = module[at..].iter().position(|&c| c == 0)?;
    String::from_utf8(module[at..at + end].to_vec()).ok()
}

/// True when `e` comes from a file with an unwritten extent (after fallocate), which reads as zeros on Linux but
/// would come back here with stale block contents.
pub fn is_unwritten(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<Ext4Error>(),
            Some(Ext4Error::UnwrittenExtent)
        )
    })
}

pub fn read(fs: &Ext4, path: &str) -> Result<Vec<u8>> {
    fs.read(path).with_context(|| format!("read {path}"))
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::process::Command;

    /// A small ext4 made by mke2fs from a folder (e2fsprogs, often only in /usr/sbin).
    pub fn ext4_from(dir: &Path, image: &Path) {
        mke2fs(dir, image, &[]);
    }

    /// Like the vendor partition "userdata": 128-byte inodes with metadata checksums.
    pub fn ext4_small_inodes(dir: &Path, image: &Path) {
        mke2fs(dir, image, &["-I", "128", "-O", "metadata_csum"]);
    }

    fn mke2fs(dir: &Path, image: &Path, extra: &[&str]) {
        let tool = ["/usr/sbin/mke2fs", "/sbin/mke2fs"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .unwrap_or("mke2fs");
        let ok = Command::new(tool)
            .args(["-q", "-t", "ext4", "-b", "1024", "-E", "root_owner=0:0"])
            .args(extra)
            .arg("-d")
            .arg(dir)
            .arg(image)
            .arg("4M")
            .status()
            .expect("these tests need mke2fs from e2fsprogs")
            .success();
        assert!(ok, "mke2fs failed");
    }

    /// Gives `path` in `image` unwritten blocks after its data, as fallocate does, and grows its size over them.
    pub fn fallocate(image: &Path, path: &str, blocks: u32) {
        let tool = ["/usr/sbin/debugfs", "/sbin/debugfs"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .unwrap_or("debugfs");
        for req in [
            format!("fallocate {path} 1 {blocks}"),
            format!("sif {path} size {}", (blocks + 1) * 1024),
        ] {
            let out = Command::new(tool)
                .args(["-w", "-R", &req])
                .arg(image)
                .output()
                .expect("these tests need debugfs from e2fsprogs");
            assert!(out.status.success(), "debugfs {req} failed");
        }
    }

    /// A tree like the vendor parts: a module folder for the running and for an older kernel, a link, odd modes.
    pub fn vendor_tree(root: &Path, vermagic: &str) {
        let m = root.join("usr/lib/modules/5.10.209");
        std::fs::create_dir_all(&m).unwrap();
        std::fs::write(
            m.join("bcmdhd.ko"),
            format!("\x7fELF..vermagic={vermagic}\0author=x\0"),
        )
        .unwrap();
        std::fs::write(m.join("modules.dep"), "bcmdhd.ko:\n").unwrap();
        let old = root.join("usr/lib/modules/5.10.160");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(
            old.join("bcmdhd.ko"),
            "vermagic=5.10.160 SMP mod_unload aarch64\0",
        )
        .unwrap();
        let lib = root.join("usr/lib/aarch64-linux-gnu");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("librga.so.2.1.0"), "lib").unwrap();
        symlink("librga.so.2.1.0", lib.join("librga.so.2")).unwrap();
        symlink("/userdata/RobotData/upgrade/v1.1.1", root.join("workspace")).unwrap();
        let iq = root.join("etc/iqfiles");
        std::fs::create_dir_all(&iq).unwrap();
        std::fs::write(iq.join("a.json"), "{}").unwrap();
        std::fs::set_permissions(iq.join("a.json"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        std::fs::set_permissions(&iq, std::fs::Permissions::from_mode(0o777)).unwrap();
    }

    pub const GOOD_VERMAGIC: &str = "5.10.209 SMP mod_unload aarch64";

    #[test]
    fn lists_parts_with_mode_owner_hash_and_link() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, GOOD_VERMAGIC);
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        let fs = open(&img, 0).unwrap();
        assert_eq!(module_dirs(&fs).unwrap(), ["5.10.160", "5.10.209"]);
        // mke2fs -d keeps the owner of the source files.
        let src = std::fs::metadata(tree.join("etc/iqfiles/a.json")).unwrap();
        let owner = format!("{} {}", src.uid(), src.gid());
        let iq: Vec<String> = collect(&fs, "/etc/iqfiles")
            .unwrap()
            .iter()
            .map(Entry::line)
            .collect();
        assert_eq!(iq[0], format!("/etc/iqfiles d 0777 {owner} - -"));
        assert_eq!(
            iq[1],
            format!(
                "/etc/iqfiles/a.json f 0644 {owner} 2 44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
            )
        );
        let link = collect(&fs, "/usr/lib/aarch64-linux-gnu/librga.so.2").unwrap();
        assert_eq!(
            link[0].kind,
            Kind::Link {
                target: "librga.so.2.1.0".into()
            }
        );
        let ko = read(&fs, "/usr/lib/modules/5.10.209/bcmdhd.ko").unwrap();
        assert_eq!(vermagic(&ko).as_deref(), Some(GOOD_VERMAGIC));
        assert!(collect(&fs, "/usr/lib/kernel/driver").is_err());
    }

    #[test]
    fn unwritten_extent_is_an_error_not_data() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, GOOD_VERMAGIC);
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        fallocate(&img, "/etc/iqfiles/a.json", 7);
        let fs = open(&img, 0).unwrap();
        let e = collect(&fs, "/etc/iqfiles").unwrap_err();
        assert!(is_unwritten(&e), "{e:#}");
        let sparse = fs.read_sparse("/etc/iqfiles/a.json").unwrap();
        assert_eq!(sparse.len(), 8 * 1024);
        assert_eq!(&sparse[..2], b"{}");
        assert!(sparse[2..].iter().all(|b| *b == 0));
        assert!(collect(&fs, "/usr/lib/modules").is_ok());
        let e = read(&fs, "/usr/lib/modules/5.10.209/nothing").unwrap_err();
        assert!(!is_unwritten(&e));
    }

    #[test]
    fn vermagic_needs_its_end() {
        assert_eq!(
            vermagic(b"x\0vermagic=5.10 SMP\0y"),
            Some("5.10 SMP".into())
        );
        assert_eq!(vermagic(b"vermagic=5.10 SMP"), None);
        assert_eq!(vermagic(b"nothing"), None);
    }

    #[test]
    fn link_targets_resolve_from_the_link_folder() {
        assert_eq!(
            link_target("/usr/lib/a/libx.so", "libx.so.2").as_deref(),
            Some("/usr/lib/a/libx.so.2")
        );
        assert_eq!(
            link_target("/usr/lib/a/b", "../c/./d").as_deref(),
            Some("/usr/lib/c/d")
        );
        assert_eq!(link_target("/etc/x", "../root").as_deref(), Some("/root"));
        assert_eq!(link_target("/etc/x", "../../../root"), None);
        assert_eq!(link_target("/etc/x", "/root"), None);
    }
}
