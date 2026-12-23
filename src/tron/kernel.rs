//! The MowBite kernel for the Tron from a signed kernel package (mowbite-kernel-<release>.tar.gz of package.sh in
//! mowbite-os): kernel.json, boot.itb and modules.tar. It is offered only to a Tron whose saved U-Boot and vendor
//! device tree are among those the kernel was tried on, since the way back from a failed trial start lies in that
//! U-Boot and the drivers fit that board. Otherwise the vendor kernel stays and the owner is told why.

use super::pack::Archive;
use crate::mower::Bundle;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
#[cfg(test)]
use std::path::Path;

pub const SCHEMA: u64 = 1;
/// The boot and recovery partitions of the Tron have 256 MiB.
const MAX_ITB: u64 = 256 << 20;
const MAX_MODULES: u64 = 64 << 20;
const MAX_JSON: u64 = 64 << 10;
/// The kernel the installer put into recovery for the trial start: release, size and sha256 of boot.itb. The host
/// starts the trial only when the first size bytes of recovery have that sha256.
pub const TRIAL: &str = "etc/mowbite/kernel-trial.json";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approved {
    pub uboot: Vec<String>,
    pub fdt: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Meta {
    schema: u64,
    platform: String,
    release: String,
    inputs: String,
    boot_itb: File,
    modules_tar: File,
    approved: Approved,
}

/// A read and checked kernel package.
pub struct Kernel {
    pub release: String,
    pub approved: Approved,
    pub boot_itb: Vec<u8>,
    modules_tar: Vec<u8>,
}

/// Why the vendor kernel stays on a Tron; also the text key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// The loader may not fall back to the vendor kernel after a failed trial start.
    UBoot,
    /// Another board, or one nobody tried the kernel on.
    Board,
}

impl Kept {
    pub fn code(self) -> &'static str {
        match self {
            Kept::UBoot => "tron.kernel_kept_uboot",
            Kept::Board => "tron.kernel_kept_board",
        }
    }
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// "6.12.69-10-mowbite": a version, a build number and the ending the rootfs knows the MowBite kernel by.
pub(crate) fn release_fits(r: &str) -> bool {
    let Some(rest) = r.strip_suffix("-mowbite") else {
        return false;
    };
    let Some((version, build)) = rest.rsplit_once('-') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && !build.is_empty()
        && build.bytes().all(|b| b.is_ascii_digit())
}

fn take(entry: &mut impl Read, limit: u64, name: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    entry.take(limit + 1).read_to_end(&mut out)?;
    ensure!(
        out.len() as u64 <= limit,
        "{name} in the kernel package is too large"
    );
    Ok(out)
}

impl Kernel {
    /// Reads the package whose signature the frame checked, once, and only when its bytes still have the sha256
    /// taken then; every file has the size and sha256 that kernel.json names, and modules.tar holds only the module
    /// folder of the release.
    pub fn read(package: &Bundle) -> Result<Self> {
        let path = &package.path;
        let len = std::fs::metadata(path)
            .with_context(|| path.display().to_string())?
            .len();
        ensure!(
            len <= MAX_JSON + MAX_ITB + MAX_MODULES,
            "the kernel package is too large"
        );
        let data = std::fs::read(path).with_context(|| path.display().to_string())?;
        ensure!(
            crate::store::hex(&Sha256::digest(&data)) == package.sha256,
            "{} changed since its signature was checked",
            path.display()
        );
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&data[..]));
        let (mut json, mut itb, mut modules) = (None, None, None);
        for entry in tar.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            let slot = match name.as_str() {
                "kernel.json" => (&mut json, MAX_JSON),
                "boot.itb" => (&mut itb, MAX_ITB),
                "modules.tar" => (&mut modules, MAX_MODULES),
                other => bail!("{other} does not belong in a kernel package"),
            };
            ensure!(slot.0.is_none(), "{name} twice in the kernel package");
            ensure!(
                entry.header().entry_type().is_file(),
                "{name} is no plain file"
            );
            *slot.0 = Some(take(&mut entry, slot.1, &name)?);
        }
        let (Some(json), Some(boot_itb), Some(modules_tar)) = (json, itb, modules) else {
            bail!("the kernel package needs kernel.json, boot.itb and modules.tar");
        };
        let meta: Meta = serde_json::from_slice(&json).context("kernel.json")?;
        ensure!(
            meta.schema == SCHEMA,
            "kernel.json is not of schema {SCHEMA}"
        );
        ensure!(
            meta.platform == super::ID,
            "the kernel is for {}",
            meta.platform
        );
        ensure!(
            release_fits(&meta.release),
            "kernel release {} has no build number or ending -mowbite",
            meta.release
        );
        ensure!(is_sha256(&meta.inputs), "kernel.json: inputs is no sha256");
        ensure!(
            !meta.approved.uboot.is_empty()
                && !meta.approved.fdt.is_empty()
                && meta
                    .approved
                    .uboot
                    .iter()
                    .chain(&meta.approved.fdt)
                    .all(|s| is_sha256(s)),
            "kernel.json: approved needs sha256 values for uboot and fdt"
        );
        for (name, data, want) in [
            ("boot.itb", &boot_itb, &meta.boot_itb),
            ("modules.tar", &modules_tar, &meta.modules_tar),
        ] {
            ensure!(
                data.len() as u64 == want.size
                    && crate::store::hex(&Sha256::digest(data)) == want.sha256,
                "{name} is not the one kernel.json names"
            );
        }
        let prefix = format!("lib/modules/{}/", meta.release);
        let mut list = tar::Archive::new(&modules_tar[..]);
        let mut any_module = false;
        for entry in list.entries()? {
            let entry = entry?;
            let path = entry.path()?.to_string_lossy().into_owned();
            let name = path.trim_end_matches('/');
            let kind = entry.header().entry_type();
            ensure!(
                ["lib", "lib/modules", prefix.trim_end_matches('/')].contains(&name)
                    || name.starts_with(&prefix),
                "modules.tar holds {name}, outside {prefix}"
            );
            ensure!(
                kind.is_file() || kind.is_dir(),
                "modules.tar: {name} is neither file nor folder"
            );
            any_module |= name.ends_with(".ko");
        }
        ensure!(any_module, "modules.tar holds no module");
        Ok(Kernel {
            release: meta.release,
            approved: meta.approved,
            boot_itb,
            modules_tar,
        })
    }

    /// Whether this Tron may get the kernel: its saved uboot partition and the device tree of its vendor kernel.
    pub fn fits(&self, uboot_sha256: &str, fdt_sha256: Option<&str>) -> Result<(), Kept> {
        if !self.approved.uboot.iter().any(|s| s == uboot_sha256) {
            return Err(Kept::UBoot);
        }
        match fdt_sha256 {
            Some(fdt) if self.approved.fdt.iter().any(|s| s == fdt) => Ok(()),
            _ => Err(Kept::Board),
        }
    }

    /// Into the pack: the modules below usr/lib/modules (/lib is a link to usr/lib on the Tron), and TRIAL, by
    /// which the host knows the kernel in recovery before it starts it on trial.
    pub fn add_to_pack(&self, a: &mut Archive) -> Result<()> {
        let trial = serde_json::json!({
            "release": self.release,
            "boot_itb": {
                "size": self.boot_itb.len(),
                "sha256": crate::store::hex(&Sha256::digest(&self.boot_itb)),
            },
        });
        a.file(TRIAL, 0o644, (0, 0), format!("{trial}\n").as_bytes())?;
        let mut list = tar::Archive::new(&self.modules_tar[..]);
        for entry in list.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            let Some(rest) = name.trim_end_matches('/').strip_prefix("lib/modules/") else {
                continue;
            };
            let path = format!("usr/lib/modules/{rest}");
            if entry.header().entry_type().is_dir() {
                a.dir(&path, 0o755, (0, 0))?;
            } else {
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                a.file(&path, 0o644, (0, 0), &data)?;
            }
        }
        Ok(())
    }

    /// boot.itb padded with zeros to whole sectors, as it goes onto boot or recovery.
    pub fn image(&self) -> Vec<u8> {
        let mut out = self.boot_itb.clone();
        out.resize(out.len().next_multiple_of(crate::disk::SECTOR as usize), 0);
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub const RELEASE: &str = "6.12.69-10-mowbite";
    pub const UBOOT: &str = "8ca154d9fcccb0d3f8d465bbe703eee7a9073e98358b9102faa2f8cd2c970349";

    fn add(t: &mut tar::Builder<Vec<u8>>, name: &str, data: &[u8], dir: bool) {
        let mut h = tar::Header::new_ustar();
        h.set_size(data.len() as u64);
        h.set_mode(if dir { 0o755 } else { 0o644 });
        h.set_entry_type(if dir {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        t.append_data(&mut h, name, data).unwrap();
    }

    pub fn modules(release: &str) -> Vec<u8> {
        let mut t = tar::Builder::new(Vec::new());
        add(&mut t, "lib/", b"", true);
        add(&mut t, "lib/modules/", b"", true);
        add(&mut t, &format!("lib/modules/{release}/"), b"", true);
        add(
            &mut t,
            &format!("lib/modules/{release}/kernel/a.ko"),
            b"module",
            false,
        );
        add(
            &mut t,
            &format!("lib/modules/{release}/modules.dep"),
            b"kernel/a.ko:\n",
            false,
        );
        t.into_inner().unwrap()
    }

    /// A package as package.sh makes it; `change` edits kernel.json before it is written.
    pub fn package(
        dir: &Path,
        itb: &[u8],
        modules: &[u8],
        fdt: &str,
        change: impl FnOnce(&mut serde_json::Value),
    ) -> std::path::PathBuf {
        let hex = |d: &[u8]| crate::store::hex(&Sha256::digest(d));
        let mut meta = serde_json::json!({
            "schema": 1, "platform": "tron", "release": RELEASE, "inputs": hex(b"inputs"),
            "boot_itb": {"size": itb.len(), "sha256": hex(itb)},
            "modules_tar": {"size": modules.len(), "sha256": hex(modules)},
            "approved": {"uboot": [UBOOT], "fdt": [fdt]},
        });
        change(&mut meta);
        let json = serde_json::to_vec(&meta).unwrap();
        let mut t = tar::Builder::new(Vec::new());
        add(&mut t, "kernel.json", &json, false);
        add(&mut t, "boot.itb", itb, false);
        add(&mut t, "modules.tar", modules, false);
        let raw = t.into_inner().unwrap();
        let path = dir.join(format!("mowbite-kernel-{RELEASE}.tar.gz"));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &raw).unwrap();
        std::fs::write(&path, gz.finish().unwrap()).unwrap();
        path
    }

    /// The package at path as the frame found it.
    pub(crate) fn found(path: std::path::PathBuf) -> Bundle {
        let sha256 = crate::store::hex(&Sha256::digest(std::fs::read(&path).unwrap()));
        Bundle { path, sha256 }
    }

    fn fdt() -> String {
        crate::store::hex(&Sha256::digest(b"board"))
    }

    #[test]
    fn a_package_is_read_and_fits_only_the_tried_board() {
        let dir = tempfile::tempdir().unwrap();
        let k = Kernel::read(&found(package(
            dir.path(),
            b"itb",
            &modules(RELEASE),
            &fdt(),
            |_| {},
        )))
        .unwrap();
        assert_eq!(k.release, RELEASE);
        assert_eq!(k.fits(UBOOT, Some(&fdt())), Ok(()));
        assert_eq!(k.fits(&fdt(), Some(&fdt())), Err(Kept::UBoot));
        assert_eq!(k.fits(UBOOT, Some(UBOOT)), Err(Kept::Board));
        assert_eq!(k.fits(UBOOT, None), Err(Kept::Board));
        assert_eq!(k.image().len(), 512);
        assert_eq!(&k.image()[..3], b"itb");
    }

    #[test]
    fn a_package_that_does_not_hold_what_it_names_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let read = |change: fn(&mut serde_json::Value), modules: &[u8]| {
            let d = dir.path().join(format!("{}", rand_dir()));
            std::fs::create_dir(&d).unwrap();
            Kernel::read(&found(package(&d, b"itb", modules, &fdt(), change)))
        };
        let good = modules(RELEASE);
        assert!(read(|m| m["boot_itb"]["size"] = 4.into(), &good).is_err());
        assert!(read(|m| m["release"] = "6.12.69-mowbite".into(), &good).is_err());
        assert!(read(|m| m["platform"] = "nx60i".into(), &good).is_err());
        assert!(read(|m| m["approved"]["fdt"] = serde_json::json!([]), &good).is_err());
        assert!(read(|m| m["extra"] = 1.into(), &good).is_err());
        // Modules of another build would not load under this kernel.
        assert!(read(|_| {}, &modules("6.12.69-9-mowbite")).is_err());
        assert!(read(|_| {}, &good).is_ok());
        // A package swapped after its signature was checked.
        let mut swapped = found(package(dir.path(), b"itb", &good, &fdt(), |_| {}));
        swapped.sha256 = fdt();
        let Err(err) = Kernel::read(&swapped) else {
            panic!("a swapped package was read");
        };
        assert!(err.to_string().contains("changed since"), "{err}");
    }

    fn rand_dir() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::SeqCst)
    }

    #[test]
    fn release_names_carry_a_build_number() {
        assert!(release_fits("6.12.69-10-mowbite"));
        assert!(!release_fits("6.12.69-mowbite"));
        assert!(!release_fits("6.12.69-10"));
        assert!(!release_fits("-10-mowbite"));
        assert!(!release_fits("6.12.69-1a-mowbite"));
    }

    #[test]
    fn the_modules_and_the_trial_note_go_into_the_pack() {
        let dir = tempfile::tempdir().unwrap();
        let k = Kernel::read(&found(package(
            dir.path(),
            b"itb",
            &modules(RELEASE),
            &fdt(),
            |_| {},
        )))
        .unwrap();
        let mut a = Archive::new(0);
        k.add_to_pack(&mut a).unwrap();
        let data = a.finish();
        let mut names: Vec<String> = tar::Archive::new(&data[..])
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                TRIAL.to_string(),
                format!("usr/lib/modules/{RELEASE}/"),
                format!("usr/lib/modules/{RELEASE}/kernel/a.ko"),
                format!("usr/lib/modules/{RELEASE}/modules.dep"),
            ]
        );
        let trial: serde_json::Value = tar::Archive::new(&data[..])
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| e.path().unwrap().to_string_lossy() == TRIAL)
            .map(|e| serde_json::from_reader(e).unwrap())
            .unwrap();
        assert_eq!(
            trial,
            serde_json::json!({"release": RELEASE, "boot_itb": {"size": 3,
                "sha256": crate::store::hex(&Sha256::digest(b"itb"))}})
        );
    }
}
