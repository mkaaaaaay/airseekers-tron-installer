//! A mower and the things around a run for the tests of the frame.

use crate::mower::*;
use crate::run::{Driver, Goal, Next};
use crate::secret::Secret;
use crate::store::Store;
use anyhow::{Result, bail};
use std::cell::RefCell;
use std::path::PathBuf;

pub struct Quiet;
impl Progress for Quiet {
    fn step(&self, _: &'static str) {}
    fn bytes(&self, _: u64, _: u64) {}
}
impl Log for Quiet {
    fn info(&self, _: &'static str, _: &str) {}
}

/// Keeps how far each step came: its code, then its bars.
#[derive(Default)]
pub struct Bars(RefCell<Vec<Bar>>);
enum Bar {
    Step(&'static str),
    Bytes(u64, u64),
}
impl Progress for Bars {
    fn step(&self, code: &'static str) {
        self.0.borrow_mut().push(Bar::Step(code));
    }
    fn bytes(&self, done: u64, total: u64) {
        self.0.borrow_mut().push(Bar::Bytes(done, total));
    }
}
impl Bars {
    /// The last bar of the step when it ran last, None without one.
    pub fn last(&self, code: &str) -> Option<(u64, u64)> {
        let bars = self.0.borrow();
        let at = bars
            .iter()
            .rposition(|b| matches!(b, Bar::Step(c) if *c == code))?;
        bars[at + 1..]
            .iter()
            .map_while(|b| match b {
                Bar::Bytes(done, total) => Some((*done, *total)),
                Bar::Step(_) => None,
            })
            .last()
    }
}

/// A mower whose answers the test sets; calls lists what ran.
#[derive(Default)]
pub struct Fake {
    pub calls: RefCell<Vec<&'static str>>,
    pub absent: RefCell<bool>,
    pub serial: RefCell<String>,
    pub findings: RefCell<Vec<Finding>>,
    pub fail_write: RefCell<bool>,
    pub usb_again: RefCell<bool>,
    /// Answers of start_seen in turn (true: back in USB mode); usb_again once they are used up.
    pub seen: RefCell<Vec<bool>>,
    /// The error the next write or back ends with.
    pub write_error: RefCell<Option<anyhow::Error>>,
    /// detect finds the mower without its driver until install_usb_driver ran.
    pub no_driver: RefCell<bool>,
    /// Where prepare leaves its image, with a second one beside it; nowhere when empty.
    pub image: RefCell<PathBuf>,
    /// The error the next write of the kernel ends with.
    pub kernel_error: RefCell<Option<anyhow::Error>>,
    pub before_backup: RefCell<Option<Finding>>,
    /// What each check was told the folder wrote last.
    pub told_written: RefCell<Vec<Written>>,
}

impl Fake {
    pub fn ran(&self, call: &'static str) -> usize {
        self.calls.borrow().iter().filter(|c| **c == call).count()
    }
}

impl Mower for Fake {
    type Device = ();
    fn id(&self) -> &'static str {
        "fake"
    }
    fn guide(&self) -> Guide {
        Guide { steps: vec![] }
    }
    fn texts(&self) -> &'static [(&'static str, &'static str, &'static str)] {
        &[]
    }
    fn after(&self, goal: Goal) -> &'static [&'static str] {
        match goal {
            Goal::Repair => &["fake.after_repair", "fake.after"],
            _ => &["fake.after"],
        }
    }
    fn space_needed(&self) -> Space {
        Space::default()
    }
    async fn detect(&self) -> Result<Option<Found>> {
        Ok((!*self.absent.borrow()).then(|| Found {
            mode: UsbMode::Loader,
            bus_path: "1-1".into(),
            needs_driver: *self.no_driver.borrow(),
        }))
    }
    async fn install_usb_driver(&self) -> Result<()> {
        self.calls.borrow_mut().push("install_usb_driver");
        *self.no_driver.borrow_mut() = false;
        Ok(())
    }
    async fn open(&self, _: &Found, _: &mut Ctx<'_>) -> Result<((), Identity)> {
        self.calls.borrow_mut().push("open");
        let table = vec![Part {
            name: "rootfs".into(),
            first_sector: 100,
            last_sector: 199,
        }];
        Ok((
            (),
            Identity {
                model: "fake".into(),
                board: None,
                serial_hash: self.serial.borrow().clone(),
                vendor_version: None,
                flash_sectors: 1000,
                table,
            },
        ))
    }
    async fn before_backup(&self, _: &mut ()) -> Result<Option<Finding>> {
        Ok(self.before_backup.borrow().clone())
    }
    async fn backup(&self, _: &mut (), _: &mut Ctx<'_>) -> Result<Backup> {
        self.calls.borrow_mut().push("backup");
        Ok(Backup {
            table: vec![],
            files: vec![],
            fingerprint: vec![],
        })
    }
    async fn check(
        &self,
        _: &mut (),
        _: &Backup,
        _: &Inputs,
        ctx: &mut Ctx<'_>,
    ) -> Result<Vec<Finding>> {
        self.calls.borrow_mut().push("check");
        self.told_written.borrow_mut().push(ctx.written);
        Ok(self.findings.borrow().clone())
    }
    async fn prepare(
        &self,
        _: &Backup,
        _: &BaseImage,
        _: &Inputs,
        _: &mut Ctx<'_>,
    ) -> Result<WritePlan> {
        self.calls.borrow_mut().push("prepare");
        let mut plan = WritePlan {
            partition: "rootfs".into(),
            first_sector: 100,
            sectors: 100,
            partition_sectors: 100,
            image: self.image.borrow().clone(),
            sha256: String::new(),
            also: Vec::new(),
        };
        if !plan.image.as_os_str().is_empty() {
            let mut more = plan.clone();
            more.image.set_extension("more");
            plan.also.push(more);
            for image in plan.images() {
                std::fs::write(image, b"image")?;
            }
        }
        Ok(plan)
    }
    async fn write(&self, _: (), _: &Backup, _: &WritePlan, _: &mut Ctx<'_>) -> Result<()> {
        self.calls.borrow_mut().push("write");
        if *self.fail_write.borrow() {
            bail!("the cable came off");
        }
        self.write_error.borrow_mut().take().map_or(Ok(()), Err)
    }
    async fn start_seen(&self) -> Result<StartSeen> {
        let next = {
            let mut seen = self.seen.borrow_mut();
            if seen.is_empty() {
                *self.usb_again.borrow()
            } else {
                seen.remove(0)
            }
        };
        Ok(if next {
            StartSeen::UsbAgain(Found {
                mode: UsbMode::Loader,
                bus_path: "1-1".into(),
                needs_driver: false,
            })
        } else {
            StartSeen::NotSeen
        })
    }
    async fn back(&self, _: (), _: &Backup, _: &mut Ctx<'_>) -> Result<()> {
        self.calls.borrow_mut().push("back");
        self.write_error.borrow_mut().take().map_or(Ok(()), Err)
    }
    fn kernel_offer(&self) -> Option<&'static str> {
        Some("fake.kernel")
    }
    fn kernel_checks(&self) -> &'static [&'static str] {
        &["fake_check"]
    }
    async fn write_kernel(&self, _: (), _: &Backup, _: &Inputs, _: &mut Ctx<'_>) -> Result<()> {
        self.calls.borrow_mut().push("write_kernel");
        self.kernel_error.borrow_mut().take().map_or(Ok(()), Err)
    }
}

pub struct World {
    pub dir: tempfile::TempDir,
    pub store: Store,
    pub work: WorkDir,
    pub tables: Tables,
    pub cancel: Cancel,
    pub base: BaseImage,
    pub inputs: Inputs,
    pub bars: Bars,
}

impl World {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("backup")).unwrap();
        World {
            work: WorkDir {
                path: dir.path().join("work"),
            },
            store,
            dir,
            tables: Tables { raw: vec![] },
            cancel: Cancel::default(),
            base: BaseImage {
                path: PathBuf::new(),
                sha256: String::new(),
                pack: vec![],
            },
            inputs: Inputs {
                wifi: Wifi {
                    name: "Heim".into(),
                    key: Secret::new("geheim123".into()),
                    hidden: false,
                },
                device_name: "mowbite-ab12".into(),
                setup_wifi_key: Secret::new("x".into()),
                install_id: Secret::new("0123456789abcdef0123456789abcdef".into()),
                ..Inputs::none()
            },
            bars: Bars::default(),
        }
    }

    pub fn root(&self) -> PathBuf {
        self.store.root().to_path_buf()
    }

    pub async fn step<M: Mower>(&mut self, driver: &mut Driver<'_, M>) -> Result<Next> {
        let taken = driver.run.taken.clone();
        let mut ctx = Ctx {
            store: &mut self.store,
            work: &self.work,
            tables: &self.tables,
            progress: &self.bars,
            cancel: &self.cancel,
            log: &Quiet,
            written: driver.run.last_written(),
            taken: &taken,
        };
        driver.step(&mut ctx, &self.base, &self.inputs).await
    }

    // Steps until the run needs the frame or the owner.
    pub async fn until_asked<M: Mower>(&mut self, driver: &mut Driver<'_, M>) -> Result<Next> {
        loop {
            match self.step(driver).await? {
                Next::Go => continue,
                other => return Ok(other),
            }
        }
    }

    // As until_asked, with a yes to the question before the write.
    pub async fn after_yes<M: Mower>(&mut self, driver: &mut Driver<'_, M>) -> Result<Next> {
        loop {
            match self.until_asked(driver).await? {
                Next::Agree(_) => driver.agree()?,
                other => return Ok(other),
            }
        }
    }
}

#[cfg(unix)]
// A key of its own and a signature of data, made by ssh-keygen.
pub fn signed(dir: &std::path::Path, name: &str, data: &[u8], namespace: &str) -> (String, String) {
    let key = dir.join(name);
    if !key.exists() {
        let made = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f"])
            .arg(&key)
            .status()
            .expect("these tests need ssh-keygen from OpenSSH");
        assert!(made.success());
    }
    let file = dir.join(format!("{name}-{namespace}.data"));
    std::fs::write(&file, data).unwrap();
    let _ = std::fs::remove_file(file.with_extension("data.sig"));
    let done = std::process::Command::new("ssh-keygen")
        .args(["-q", "-Y", "sign", "-n", namespace, "-f"])
        .arg(&key)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let public = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let sig = std::fs::read_to_string(file.with_extension("data.sig")).unwrap();
    (public.trim().to_owned(), sig)
}
