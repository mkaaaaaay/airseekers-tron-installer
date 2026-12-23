//! The steps of a run in their order, kept in .run.json of the backup folder after each one, so a run goes on after
//! a crash or a closed program. What the backup is (table, files, fingerprint) is also kept in backup.json beside
//! the saved areas, listed in SHA256SUMS, so a lost .run.json does not lose the way back.
//!
//! Before the first written block a run starts again at Connect and keeps its backup (a module resumes it, never
//! replaces it); the device has to be the same mower. From the first written block until the read back passed only
//! "write again" or "back" are offered, whatever goal the owner starts with, never a half written system.

use crate::mower::{
    Backup, BaseImage, Ctx, Finding, Identity, Inputs, Mower, NothingWritten, StartSeen, WritePlan,
    Written, WrittenNotRestarted,
};
use crate::store::{Store, recorded_in};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const FILE: &str = ".run.json";
/// The backup described, in the store.
pub const BACKUP_FILE: &str = "backup.json";
/// 2: wrote and left_usb; 3: taken, kernel_writing and kernel_kept; 4: went_back. An older file reads with them
/// empty, went_back as far as its goal tells.
const VERSION: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Goal {
    Install,
    /// Backup and checks only, nothing is written; install later goes on from the backup.
    Check,
    /// An install over MowBite OS from the backup made before it; its run is kept as Install.
    #[serde(skip)]
    Repair,
    Back,
}

impl Goal {
    pub const ALL: [Goal; 4] = [Goal::Install, Goal::Check, Goal::Repair, Goal::Back];

    /// Its name on the command line and on the page.
    pub fn id(self) -> &'static str {
        match self {
            Goal::Install => "install",
            Goal::Check => "check",
            Goal::Repair => "repair",
            Goal::Back => "back",
        }
    }

    pub fn of(id: &str) -> Option<Goal> {
        Goal::ALL.into_iter().find(|goal| goal.id() == id)
    }

    /// Whether it writes MowBite OS.
    pub fn installs(self) -> bool {
        matches!(self, Goal::Install | Goal::Repair)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    Connect,
    Backup,
    Check,
    Agree,
    Prepare,
    Write,
    FirstStart,
    /// The mower starts the new kernel once from its spare partition; any later start is the old one again.
    KernelProbe,
    /// After a passed trial: the mower back on USB, the new kernel written as the one it starts.
    KernelWrite,
    /// The mower starts with the new kernel; the frame checks that it runs.
    KernelStart,
    Done,
    /// A check found a reason not to write; the backup stays. A new start checks again.
    Stopped,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub version: u32,
    pub mower: String,
    pub goal: Goal,
    pub step: Step,
    pub identity: Option<Identity>,
    pub backup: Option<Backup>,
    pub findings: Vec<Finding>,
    pub plan: Option<WritePlan>,
    /// The system on the device may be half written: set before writing, cleared once nothing was written or the
    /// read back passed.
    pub writing: bool,
    /// This folder wrote the device once (install or back).
    #[serde(default)]
    pub wrote: bool,
    /// Its last finished write put the backup back: the vendor system runs again and may change or be updated.
    #[serde(default)]
    pub went_back: bool,
    /// After the restart the mower was gone from USB once; only coming back after that is a failed start.
    #[serde(default)]
    pub left_usb: bool,
    /// Codes of the offers the owner took before the write.
    #[serde(default)]
    pub taken: Vec<String>,
    /// The kernel areas may be half written: set before write_kernel, cleared once it read them back.
    #[serde(default)]
    pub kernel_writing: bool,
    /// The trial start of the new kernel did not pass: the old kernel stays.
    #[serde(default)]
    pub kernel_kept: bool,
    /// This install writes over MowBite OS.
    #[serde(default)]
    pub repairs: bool,
}

/// backup.json: who the mower is and what its backup holds.
#[derive(Serialize, Deserialize)]
struct Described {
    mower: String,
    identity: Identity,
    backup: Backup,
}

impl Run {
    /// A write of the system or of the kernel began and did not finish.
    pub fn half_written(&self) -> bool {
        self.writing || self.kernel_writing
    }

    /// What this folder last wrote on the device.
    pub fn last_written(&self) -> Written {
        match (self.writing, self.wrote, self.went_back) {
            (true, ..) => Written::Half,
            (false, false, _) => Written::Nothing,
            (false, true, false) => Written::System,
            (false, true, true) => Written::Backup,
        }
    }

    pub fn new(mower: &str, goal: Goal) -> Self {
        Run {
            version: VERSION,
            mower: mower.to_owned(),
            goal,
            step: Step::Connect,
            identity: None,
            backup: None,
            findings: Vec::new(),
            plan: None,
            writing: false,
            wrote: false,
            went_back: false,
            left_usb: false,
            taken: Vec::new(),
            kernel_writing: false,
            kernel_kept: false,
            repairs: false,
        }
    }

    pub fn path(store_root: &Path) -> PathBuf {
        store_root.join(FILE)
    }

    pub fn load(store_root: &Path) -> Result<Option<Run>> {
        let path = Self::path(store_root);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut run: Run = serde_json::from_str(&text)?;
        if run.version > VERSION {
            bail!(
                "{} is of version {}, this program reads up to {VERSION}: use a newer installer",
                path.display(),
                run.version
            );
        }
        if run.version < 4 {
            run.went_back = run.goal == Goal::Back && run.step == Step::Done;
        }
        run.version = VERSION;
        Ok(Some(run))
    }

    /// The run kept in this backup folder, else one made from its backup.json. Refuses a folder that does not fit the
    /// goal; a missing one is not made.
    pub fn kept(store_root: &Path, goal: Goal) -> Result<Option<Run>> {
        let run = match Run::load(store_root)? {
            Some(run) => Some(run),
            None => Run::described(store_root, goal)?,
        };
        match goal {
            Goal::Check if run.as_ref().is_some_and(|run| run.writing) => {
                bail!("frame.half_written_check")
            }
            Goal::Repair | Goal::Back if run.as_ref().is_none_or(|run| run.backup.is_none()) => {
                bail!("frame.no_backup")
            }
            _ => Ok(run),
        }
    }

    /// A run made again from backup.json when .run.json is gone: the backup and the mower it belongs to.
    fn described(store_root: &Path, goal: Goal) -> Result<Option<Run>> {
        if recorded_in(store_root, BACKUP_FILE)?.is_none() {
            return Ok(None);
        }
        let store = Store::open(store_root)?;
        store.verify(BACKUP_FILE, &mut |_| Ok(()))?;
        let text = std::fs::read(store.path(BACKUP_FILE)?)?;
        let d: Described = serde_json::from_slice(&text).context(BACKUP_FILE)?;
        let mut run = Run::new(&d.mower, goal);
        run.identity = Some(d.identity);
        run.backup = Some(d.backup);
        Ok(Some(run))
    }

    /// Whole or not at all: a new file, synced, then renamed over the old one.
    pub fn save(&self, store_root: &Path) -> Result<()> {
        let path = Self::path(store_root);
        let tmp = path.with_extension("json.new");
        {
            let mut file = std::fs::File::create(&tmp)?;
            serde_json::to_writer_pretty(&mut file, self)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// The step after a restart of the program. A half written device gets "write again or back" whatever the goal.
    /// Another goal, a finished or stopped run start again at Connect with the backup kept, so the checks run again.
    fn resumed(mut self, goal: Goal) -> Self {
        if self.writing {
            self.step = Step::Write;
            return self;
        }
        if self.kernel_writing && goal == Goal::Install {
            self.step = Step::KernelWrite;
            return self;
        }
        if self.goal != goal || matches!(self.step, Step::Done | Step::Stopped) {
            self.goal = goal;
            self.step = Step::Connect;
            self.findings.clear();
            self.discard_plan();
            return self;
        }
        if !matches!(
            self.step,
            Step::FirstStart | Step::KernelProbe | Step::KernelWrite | Step::KernelStart
        ) {
            self.step = Step::Connect;
        }
        self
    }

    /// The prepared images hold the Wi-Fi keys: gone once no write needs them any more.
    fn discard_plan(&mut self) {
        if let Some(plan) = self.plan.take() {
            for image in plan.images() {
                let _ = std::fs::remove_file(image);
            }
        }
    }
}

/// What the frame has to do or ask before the next step.
#[derive(Debug, PartialEq)]
pub enum Next {
    Go,
    /// The owner connects the mower in USB mode (photo guide).
    Connect,
    /// The mower is on USB, but the system has no driver for it yet: the owner lets the frame install it.
    UsbDriver,
    /// The owner reads what the checks found (warnings and notes, or nothing) and agrees to the write, or ends the
    /// run.
    Agree(Vec<Finding>),
    /// Writing began and did not finish, or the new system did not start: write again or go back.
    WriteOrBack,
    /// Written and read back, but the restart failed: the owner switches the mower off and on.
    SwitchOffAndOn,
    /// The mower left USB mode: the frame finds it on the network and confirms its start.
    Network,
    /// The frame asks the mower for the trial start of its new kernel and tells kernel_probed what came back.
    KernelProbe,
    /// The frame asks the mower to go into USB mode, for the kernel to be written; then steps on.
    UsbMode,
    /// The frame finds the mower on the network and tells kernel_started which kernel it runs.
    KernelNetwork,
    Stopped(Vec<Finding>),
    /// check: backup and checks are done, nothing was written; the findings for the owner.
    Checked(Vec<Finding>),
    Done,
}

pub struct Driver<'m, M: Mower> {
    mower: &'m M,
    pub run: Run,
    root: PathBuf,
    dev: Option<M::Device>,
    /// The owner chose "write again" or "back" in this start of the program.
    chosen: bool,
}

impl<'m, M: Mower> Driver<'m, M> {
    /// The kept run of this backup folder, else one made from its backup.json, else a new one.
    pub fn open(mower: &'m M, store_root: &Path, goal: Goal) -> Result<Self> {
        let kept = Run::kept(store_root, goal)?;
        let repair = goal == Goal::Repair;
        let goal = if repair { Goal::Install } else { goal };
        let mut run = match kept {
            Some(run) if run.mower != mower.id() => {
                bail!("frame.other_kind: the backup is of a {}", run.mower)
            }
            Some(run) => run.resumed(goal),
            None => Run::new(mower.id(), goal),
        };
        if run.step == Step::Connect {
            run.repairs = repair || run.last_written() == Written::System;
        }
        let driver = Driver {
            mower,
            run,
            root: store_root.to_path_buf(),
            dev: None,
            chosen: false,
        };
        driver.run.save(&driver.root)?;
        Ok(driver)
    }

    /// The goal as the owner sees it: an install over MowBite OS is a repair.
    pub fn seen(&self) -> Goal {
        if self.run.goal == Goal::Install && self.run.repairs {
            Goal::Repair
        } else {
            self.run.goal
        }
    }

    fn to(&mut self, step: Step) -> Result<()> {
        self.run.step = step;
        self.run.save(&self.root)
    }

    fn describe(&self) -> Result<()> {
        let mut store = Store::open(&self.root)?;
        if store.recorded(BACKUP_FILE)?.is_some() {
            return Ok(());
        }
        store.discard_unfinished(BACKUP_FILE)?;
        let described = Described {
            mower: self.run.mower.clone(),
            identity: self
                .run
                .identity
                .clone()
                .context("the mower is known at Backup")?,
            backup: self.run.backup.clone().context("made at Backup")?,
        };
        let mut file = store.create_new(BACKUP_FILE)?;
        file.write(&serde_json::to_vec_pretty(&described)?)?;
        file.finish()?;
        Ok(())
    }

    /// Runs the current step; Next tells what the frame does before calling again.
    pub async fn step(
        &mut self,
        ctx: &mut Ctx<'_>,
        base: &BaseImage,
        inputs: &Inputs,
    ) -> Result<Next> {
        match self.run.step {
            Step::Connect => self.connect(ctx).await,
            Step::Backup => {
                let dev = self.dev.as_mut().expect("opened at Connect");
                let backup = self.mower.backup(dev, ctx).await?;
                self.run.backup = Some(backup);
                self.describe()?;
                self.to(Step::Check)?;
                Ok(Next::Go)
            }
            Step::Check => {
                let dev = self.dev.as_mut().expect("opened at Connect");
                let backup = self.run.backup.as_ref().expect("made at Backup");
                let findings = self.mower.check(dev, backup, inputs, ctx).await?;
                if findings.iter().any(|f| matches!(f, Finding::Stop { .. })) {
                    return self.stopped(findings);
                }
                self.run.findings = findings;
                if self.run.goal == Goal::Check {
                    self.to(Step::Done)?;
                    return Ok(Next::Checked(self.run.findings.clone()));
                }
                self.to(Step::Agree)?;
                Ok(Next::Go)
            }
            Step::Agree => {
                // Chosen after a write of this folder: the owner agreed before that write.
                if self.chosen {
                    self.to(Step::Prepare)?;
                    return Ok(Next::Go);
                }
                Ok(Next::Agree(self.run.findings.clone()))
            }
            Step::Prepare => {
                inputs.unchanged()?;
                let backup = self.run.backup.as_ref().expect("made at Backup");
                let plan = self.mower.prepare(backup, base, inputs, ctx).await?;
                if !plan.fits() {
                    bail!("the prepared image does not fit its partition");
                }
                self.run.plan = Some(plan);
                self.to(Step::Write)?;
                Ok(Next::Go)
            }
            Step::Write => {
                if self.run.writing && !self.chosen {
                    return Ok(Next::WriteOrBack);
                }
                self.write(ctx).await
            }
            Step::FirstStart => Ok(Next::Network),
            Step::KernelProbe => Ok(Next::KernelProbe),
            Step::KernelWrite => self.write_kernel(ctx, inputs).await,
            Step::KernelStart => Ok(Next::KernelNetwork),
            Step::Done => Ok(Next::Done),
            Step::Stopped => Ok(Next::Stopped(self.run.findings.clone())),
        }
    }

    async fn connect(&mut self, ctx: &mut Ctx<'_>) -> Result<Next> {
        let Some(found) = self.mower.detect().await? else {
            return Ok(Next::Connect);
        };
        if found.needs_driver {
            return Ok(Next::UsbDriver);
        }
        let (mut dev, identity) = self.mower.open(&found, ctx).await?;
        if let Some(known) = &self.run.identity
            && (known.serial_hash != identity.serial_hash || known.table != identity.table)
        {
            bail!("frame.other_mower");
        }
        self.run.identity = Some(identity);
        let prepared = self.run.plan.as_ref().is_some_and(|p| p.image.exists());
        let next = match self.run.goal {
            Goal::Back => Step::Write,
            Goal::Install if self.run.writing && prepared => Step::Write,
            _ if self.run.backup.is_some() => Step::Check,
            _ => Step::Backup,
        };
        if next == Step::Backup && self.mower.runs_mowbite(&mut dev).await? {
            return self.stopped(vec![Finding::Stop {
                code: "frame.runs_mowbite".into(),
                details: String::new(),
            }]);
        }
        self.dev = Some(dev);
        self.to(next)?;
        Ok(Next::Go)
    }

    fn stopped(&mut self, findings: Vec<Finding>) -> Result<Next> {
        self.run.findings = findings;
        self.to(Step::Stopped)?;
        Ok(Next::Stopped(self.run.findings.clone()))
    }

    async fn write(&mut self, ctx: &mut Ctx<'_>) -> Result<Next> {
        let Some(dev) = self.dev.take() else {
            self.to(Step::Connect)?;
            return Ok(Next::Connect);
        };
        ensure!(self.run.goal != Goal::Check, "check never writes");
        let was_writing = self.run.writing;
        self.run.writing = true;
        self.run.save(&self.root)?;
        let backup = self.run.backup.as_ref().expect("the backup of this mower");
        let (result, after) = if self.run.goal == Goal::Back {
            (self.mower.back(dev, backup, ctx).await, Step::Done)
        } else {
            let plan = self.run.plan.as_ref().expect("made at Prepare");
            (
                self.mower.write(dev, backup, plan, ctx).await,
                Step::FirstStart,
            )
        };
        match result {
            Ok(()) => {
                self.written(after)?;
                Ok(Next::Go)
            }
            Err(e) if e.downcast_ref::<WrittenNotRestarted>().is_some() => {
                self.written(after)?;
                Ok(Next::SwitchOffAndOn)
            }
            Err(e) if e.downcast_ref::<NothingWritten>().is_some() => {
                self.run.writing = was_writing;
                self.to(Step::Connect)?;
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Opens the mower once it is back on USB, the same one as before, and writes its new kernel.
    async fn write_kernel(&mut self, ctx: &mut Ctx<'_>, inputs: &Inputs) -> Result<Next> {
        let dev = match self.dev.take() {
            Some(dev) => dev,
            None => {
                let Some(found) = self.mower.detect().await? else {
                    return Ok(Next::UsbMode);
                };
                if found.needs_driver {
                    return Ok(Next::UsbDriver);
                }
                let (dev, identity) = self.mower.open(&found, ctx).await?;
                let known = self
                    .run
                    .identity
                    .as_ref()
                    .context("the mower is known at Connect")?;
                if known.serial_hash != identity.serial_hash || known.table != identity.table {
                    bail!("frame.other_mower");
                }
                dev
            }
        };
        let backup = self.run.backup.clone().context("made at Backup")?;
        let was_writing = self.run.kernel_writing;
        self.run.kernel_writing = true;
        self.run.save(&self.root)?;
        match self.mower.write_kernel(dev, &backup, inputs, ctx).await {
            Ok(()) => self.kernel_written(Next::Go),
            Err(e) if e.downcast_ref::<WrittenNotRestarted>().is_some() => {
                self.kernel_written(Next::SwitchOffAndOn)
            }
            Err(e) if e.downcast_ref::<NothingWritten>().is_some() => {
                self.run.kernel_writing = was_writing;
                self.run.save(&self.root)?;
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    fn kernel_written(&mut self, next: Next) -> Result<Next> {
        self.run.kernel_writing = false;
        self.run.left_usb = false;
        self.to(Step::KernelStart)?;
        Ok(next)
    }

    fn written(&mut self, after: Step) -> Result<()> {
        self.run.writing = false;
        self.run.kernel_writing = false;
        self.run.wrote = true;
        self.run.went_back = self.run.goal == Goal::Back;
        self.run.left_usb = false;
        self.run.discard_plan();
        self.to(after)
    }

    /// While the frame waits for the network: whether the mower came back in USB mode after it had left it (a
    /// failed start, or the end of its trial period); then the frame offers write again or back.
    pub async fn back_in_usb(&mut self) -> Result<bool> {
        match self.mower.start_seen().await? {
            StartSeen::NotSeen => {
                if !self.run.left_usb {
                    self.run.left_usb = true;
                    self.run.save(&self.root)?;
                }
                Ok(false)
            }
            StartSeen::UsbAgain(_) => Ok(self.run.left_usb),
        }
    }

    /// The owner agreed to the write.
    pub fn agree(&mut self) -> Result<()> {
        self.agree_taking(Vec::new())
    }

    /// The release of the new kernel when the owner took the kernel offer.
    pub fn kernel_release(&self) -> Option<&str> {
        let code = self.mower.kernel_offer()?;
        if !self.run.taken.iter().any(|c| c == code) {
            return None;
        }
        self.run.findings.iter().find_map(|f| match f {
            Finding::Offer { code: c, details } if c == code => Some(details.as_str()),
            _ => None,
        })
    }

    /// The owner agreed to the write and took these offers of the checks.
    pub fn agree_taking(&mut self, taken: Vec<String>) -> Result<()> {
        if self.run.step != Step::Agree {
            bail!("nothing to agree to now");
        }
        for code in &taken {
            ensure!(
                self.run
                    .findings
                    .iter()
                    .any(|f| matches!(f, Finding::Offer { code: c, .. } if c == code)),
                "{code} was not offered"
            );
        }
        self.run.taken = taken;
        self.to(Step::Prepare)
    }

    /// After WriteOrBack: write MowBite OS again (through Prepare, the image was removed after the read back), or
    /// the backed up system.
    pub fn choose(&mut self, back: bool) -> Result<()> {
        self.run.goal = if back { Goal::Back } else { Goal::Install };
        if back || self.run.plan.as_ref().is_some_and(|p| !p.image.exists()) {
            self.run.discard_plan();
        }
        self.chosen = true;
        self.to(Step::Connect)
    }

    /// After WriteOrBack: write MowBite OS again with other inputs (another Wi-Fi), so a prepared image goes.
    pub fn choose_changed(&mut self) -> Result<()> {
        self.run.discard_plan();
        self.choose(false)
    }

    /// Whether an error here is mended by plugging in again: before writing a lost cable or a time out is.
    pub fn mendable(&self) -> bool {
        !self.run.writing
            && matches!(
                self.run.step,
                Step::Connect | Step::Backup | Step::Check | Step::Write | Step::KernelWrite
            )
    }

    /// After an error before writing: the device is opened again from Connect.
    pub fn reconnect(&mut self) -> Result<()> {
        if self.run.writing {
            bail!("the system on the device is not complete: write again or go back");
        }
        self.dev = None;
        if self.run.step == Step::KernelWrite {
            return Ok(());
        }
        self.to(Step::Connect)
    }

    /// The frame ends the run: without writing the prepared image goes. Ok(true) when nothing was written.
    pub fn leave(&mut self) -> Result<bool> {
        if self.run.half_written() {
            return Ok(false);
        }
        self.run.discard_plan();
        self.run.save(&self.root)?;
        Ok(true)
    }

    /// After a finished check: go on to the write with the same device and backup. The owner is asked before the
    /// write as in every install.
    pub fn install_now(&mut self) -> Result<()> {
        ensure!(
            self.run.goal == Goal::Check && self.run.step == Step::Done && self.dev.is_some(),
            "no finished check to go on from"
        );
        self.run.goal = Goal::Install;
        self.to(Step::Agree)
    }

    /// The frame confirmed the first start on the network.
    pub fn started(&mut self) -> Result<()> {
        if self.run.step != Step::FirstStart {
            bail!("no first start to confirm now");
        }
        if self.run.goal == Goal::Install && self.kernel_release().is_some() {
            return self.to(Step::KernelProbe);
        }
        self.to(Step::Done)
    }

    /// The trial start came back: passed with the new kernel running and its checks good, else the old kernel
    /// stays and the run ends there.
    pub fn kernel_probed(&mut self, passed: bool) -> Result<()> {
        if self.run.step != Step::KernelProbe {
            bail!("no trial start now");
        }
        if passed {
            self.run.left_usb = false;
            return self.to(Step::KernelWrite);
        }
        self.run.kernel_kept = true;
        self.to(Step::Done)
    }

    /// The frame saw the mower run its new kernel after the write.
    pub fn kernel_started(&mut self) -> Result<()> {
        if self.run.step != Step::KernelStart {
            bail!("no kernel start to confirm now");
        }
        self.to(Step::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fake, World};

    fn warn() -> Finding {
        Finding::Warn {
            code: "tron.vendor_unknown".into(),
            details: String::new(),
        }
    }

    #[tokio::test]
    async fn a_whole_run() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.absent.borrow_mut() = true;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Connect);
        *fake.absent.borrow_mut() = false;
        // Without any finding the owner is still asked before the write.
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Agree(vec![]));
        assert_eq!(fake.ran("prepare"), 0);
        d.agree().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert_eq!(
            *fake.calls.borrow(),
            ["open", "backup", "check", "prepare", "write"]
        );
        assert_eq!(Run::load(&w.root()).unwrap().unwrap().step, Step::Done);
        drop(w.dir);
    }

    #[tokio::test]
    async fn warnings_wait_for_the_owner_and_a_stop_ends_before_writing() {
        let mut w = World::new();
        let fake = Fake::default();
        let note = Finding::Info {
            code: "tron.report".into(),
            details: String::new(),
        };
        *fake.findings.borrow_mut() = vec![warn(), note.clone()];
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        for _ in 0..2 {
            assert_eq!(
                w.until_asked(&mut d).await.unwrap(),
                Next::Agree(vec![warn(), note.clone()])
            );
        }
        assert_eq!(fake.ran("prepare"), 0);
        d.agree().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);

        let mut w = World::new();
        let fake = Fake::default();
        let stop = Finding::Stop {
            code: "tron.root_verified".into(),
            details: String::new(),
        };
        *fake.findings.borrow_mut() = vec![warn(), stop.clone()];
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(
            matches!(w.until_asked(&mut d).await.unwrap(), Next::Stopped(f) if f.contains(&stop))
        );
        assert!(d.agree().is_err());
        assert_eq!(fake.ran("write"), 0);
        let mut again = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.after_yes(&mut again).await.unwrap(),
            Next::Stopped(_)
        ));
    }

    #[tokio::test]
    async fn a_restart_before_writing_keeps_the_backup_and_wants_the_same_mower() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.findings.borrow_mut() = vec![warn()];
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        w.until_asked(&mut d).await.unwrap();
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(d.run.step, Step::Connect);
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        assert_eq!(fake.ran("backup"), 1);
        assert_eq!(fake.ran("check"), 2);

        drop(d);
        *fake.serial.borrow_mut() = "another".into();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        assert_eq!(fake.ran("prepare"), 0);
    }

    #[tokio::test]
    async fn an_unfinished_write_offers_only_write_again_or_back() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.fail_write.borrow_mut() = true;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(d.run.step, Step::Write);
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        assert!(d.agree().is_err());
        d.choose(true).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert_eq!(fake.ran("back"), 1);
        assert_eq!(fake.ran("write"), 1);
    }

    // They stay after a failed write for writing again, and go with the choice of the way back or a finished write.
    #[tokio::test]
    async fn prepared_images_go_once_nothing_writes_them() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.fail_write.borrow_mut() = true;
        let work = tempfile::tempdir().unwrap();
        *fake.image.borrow_mut() = work.path().join("system.img");
        let images = || std::fs::read_dir(work.path()).unwrap().count();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        assert!(!d.leave().unwrap());
        assert_eq!(images(), 2);
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(true).unwrap();
        assert_eq!(images(), 0);
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        *fake.fail_write.borrow_mut() = false;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        assert_eq!((fake.ran("prepare"), images()), (2, 0));
    }

    // The install after a way back was cut off: what is on the device is half ours, so it is not compared.
    #[tokio::test]
    async fn a_write_cut_off_after_the_way_back_is_written_again() {
        let mut w = World::new();
        let fake = Fake::default();
        for goal in [Goal::Install, Goal::Back] {
            let mut d = Driver::open(&fake, &w.root(), goal).unwrap();
            w.after_yes(&mut d).await.unwrap();
        }
        *fake.fail_write.borrow_mut() = true;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        *fake.fail_write.borrow_mut() = false;
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(false).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        assert_eq!(
            *fake.told_written.borrow(),
            [Written::Nothing, Written::Backup, Written::Half]
        );
    }

    // Nothing written in a second attempt leaves the first one half written.
    #[tokio::test]
    async fn nothing_written_again_keeps_a_half_written_device() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.fail_write.borrow_mut() = true;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        *fake.fail_write.borrow_mut() = false;
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(false).unwrap();
        *fake.write_error.borrow_mut() = Some(anyhow::anyhow!("cancelled").context(NothingWritten));
        assert!(w.after_yes(&mut d).await.is_err());
        assert!(d.run.writing);
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        assert_eq!(fake.ran("write"), 2);
    }

    #[tokio::test]
    async fn nothing_written_again_keeps_a_half_written_kernel() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.findings.borrow_mut() = vec![Finding::Offer {
            code: "fake.kernel".into(),
            details: "6.12.69-10-mowbite".into(),
        }];
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Agree(_)
        ));
        d.agree_taking(vec!["fake.kernel".into()]).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        d.kernel_probed(true).unwrap();
        *fake.kernel_error.borrow_mut() = Some(anyhow::anyhow!("cut off"));
        assert!(w.until_asked(&mut d).await.is_err());
        assert!(d.run.kernel_writing);
        *fake.kernel_error.borrow_mut() =
            Some(anyhow::anyhow!("cancelled").context(NothingWritten));
        assert!(w.until_asked(&mut d).await.is_err());
        assert!(d.run.kernel_writing);
        assert!(!d.leave().unwrap());
        drop(d);
        assert!(Run::load(&w.root()).unwrap().unwrap().half_written());
        let d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(d.run.step, Step::KernelWrite);
    }

    #[tokio::test]
    async fn install_goes_on_from_a_finished_check_without_checking_again() {
        let mut w = World::new();
        let fake = Fake::default();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(d.install_now().is_err());
        let mut d = Driver::open(&fake, &w.root(), Goal::Check).unwrap();
        assert!(matches!(
            w.until_asked(&mut d).await.unwrap(),
            Next::Checked(_)
        ));
        d.install_now().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Agree(vec![]));
        d.agree().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        assert_eq!(
            *fake.calls.borrow(),
            ["open", "backup", "check", "prepare", "write"]
        );
    }

    #[tokio::test]
    async fn a_failed_start_offers_write_again() {
        let mut w = World::new();
        let fake = Fake::default();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        // Still listed right after the restart, gone, then back: only the last counts.
        *fake.seen.borrow_mut() = vec![true, false, true];
        assert!(!d.back_in_usb().await.unwrap());
        assert!(!d.back_in_usb().await.unwrap());
        assert!(d.back_in_usb().await.unwrap());
        // The owner chose to write again: no second question before that write.
        d.choose(false).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        assert_eq!(fake.ran("write"), 2);
        assert!(!d.run.left_usb);
        assert_eq!(fake.ran("backup"), 1);
    }

    // Another Wi-Fi after a failed start: the prepared image with the old one goes, a new one is made.
    #[tokio::test]
    async fn changed_inputs_prepare_again() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.fail_write.borrow_mut() = true;
        let image = w.dir.path().join("prepared.img");
        *fake.image.borrow_mut() = image.clone();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        assert!(image.exists());
        *fake.fail_write.borrow_mut() = false;
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose_changed().unwrap();
        assert!(!image.exists());
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        assert_eq!((fake.ran("prepare"), fake.ran("write")), (2, 2));
    }

    // A copy without dot files or a deleted .run.json: the way back comes from backup.json.
    #[tokio::test]
    async fn a_lost_run_file_is_made_again_from_the_backup() {
        let mut w = World::new();
        let fake = Fake::default();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        drop(d);
        std::fs::remove_file(Run::path(&w.root())).unwrap();
        let mut d = Driver::open(&fake, &w.root(), Goal::Back).unwrap();
        assert!(d.run.backup.is_some() && d.run.identity.is_some());
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert_eq!((fake.ran("backup"), fake.ran("back")), (1, 1));
    }

    // A run file of version 1 reads; one of a newer installer does not.
    #[test]
    fn older_run_files_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut run = serde_json::to_value(Run::new("tron", Goal::Install)).unwrap();
        run["version"] = 1.into();
        run.as_object_mut().unwrap().remove("wrote");
        run.as_object_mut().unwrap().remove("left_usb");
        std::fs::write(Run::path(dir.path()), run.to_string()).unwrap();
        let read = Run::load(dir.path()).unwrap().unwrap();
        assert_eq!((read.version, read.wrote), (VERSION, false));
        run["version"] = (VERSION + 1).into();
        std::fs::write(Run::path(dir.path()), run.to_string()).unwrap();
        assert!(Run::load(dir.path()).is_err());
    }

    #[tokio::test]
    async fn a_repair_writes_from_the_kept_backup_and_is_kept_as_an_install() {
        let mut w = World::new();
        let fake = Fake::default();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        let mut d = Driver::open(&fake, &w.root(), Goal::Repair).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Agree(vec![]));
        d.agree().unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Network);
        assert_eq!((fake.ran("backup"), fake.ran("write")), (1, 2));
        // Closed before the first start was confirmed: either goal goes on there.
        for goal in [Goal::Install, Goal::Repair] {
            let d = Driver::open(&fake, &w.root(), goal).unwrap();
            assert_eq!((d.run.goal, d.run.step), (Goal::Install, Step::FirstStart));
            assert_eq!(d.seen(), Goal::Repair);
        }
    }

    #[tokio::test]
    async fn a_mower_not_to_be_backed_up_stops_before_the_long_backup() {
        let mut w = World::new();
        let fake = Fake::default();
        fake.runs_mowbite.set(true);
        for goal in [Goal::Install, Goal::Check] {
            let mut d = Driver::open(&fake, &w.root(), goal).unwrap();
            let next = w.until_asked(&mut d).await.unwrap();
            assert!(
                matches!(&next, Next::Stopped(f) if matches!(&f[..], [Finding::Stop { code, .. }]
                    if code == "frame.runs_mowbite"))
            );
            assert!(d.leave().unwrap());
        }
        assert_eq!(fake.ran("backup"), 0);
        // With a backup of the time before, what the mower runs now is a matter of the checks.
        fake.runs_mowbite.set(false);
        let mut d = Driver::open(&fake, &w.root(), Goal::Check).unwrap();
        w.until_asked(&mut d).await.unwrap();
        fake.runs_mowbite.set(true);
        let mut d = Driver::open(&fake, &w.root(), Goal::Repair).unwrap();
        assert_eq!(w.until_asked(&mut d).await.unwrap(), Next::Agree(vec![]));
    }

    #[tokio::test]
    async fn back_and_repair_need_a_whole_backup_in_their_folder() {
        let mut w = World::new();
        let root = w.root();
        let fake = Fake::default();
        let back = |root: &Path| {
            let [back, repair] = [Goal::Back, Goal::Repair].map(|g| Run::kept(root, g).is_ok());
            assert_eq!(back, repair);
            back
        };
        let missing = w.dir.path().join("missing");
        assert!(!back(&missing) && !missing.exists());
        assert!(Driver::open(&fake, &root, Goal::Back).is_err());
        assert!(Run::load(&root).unwrap().is_none());
        // A run that ended before its backup was whole.
        Driver::open(&fake, &root, Goal::Install).unwrap();
        assert!(!back(&root));
        let mut d = Driver::open(&fake, &root, Goal::Check).unwrap();
        w.after_yes(&mut d).await.unwrap();
        assert!(back(&root));
        std::fs::remove_file(Run::path(&root)).unwrap();
        assert!(back(&root));
        let described = root.join(BACKUP_FILE);
        let text = std::fs::read_to_string(&described).unwrap();
        std::fs::write(&described, text + "\n").unwrap();
        assert!(!back(&root));
    }

    #[tokio::test]
    async fn back_and_install_again_after_a_finished_run() {
        let mut w = World::new();
        let fake = Fake::default();
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        d.started().unwrap();
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Back).unwrap();
        assert_eq!((d.run.goal, d.run.step), (Goal::Back, Step::Connect));
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert_eq!(fake.ran("back"), 1);
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        assert_eq!((fake.ran("backup"), fake.ran("write")), (1, 2));
        // The vendor system ran in between: its areas are compared again, those of an own system are not.
        d.started().unwrap();
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        assert_eq!(
            *fake.told_written.borrow(),
            [Written::Nothing, Written::Backup, Written::System]
        );
    }

    // An installer before version 4 left only the finished goal behind.
    #[test]
    fn a_finished_way_back_of_an_older_installer_leaves_the_vendor_system() {
        let dir = tempfile::tempdir().unwrap();
        for (goal, step, written) in [
            (Goal::Back, Step::Done, Written::Backup),
            (Goal::Back, Step::Check, Written::System),
            (Goal::Install, Step::Done, Written::System),
        ] {
            let mut run = serde_json::to_value(Run {
                version: 3,
                step,
                wrote: true,
                ..Run::new("fake", goal)
            })
            .unwrap();
            run.as_object_mut().unwrap().remove("went_back");
            std::fs::write(Run::path(dir.path()), run.to_string()).unwrap();
            let run = Run::load(dir.path()).unwrap().unwrap();
            assert_eq!(run.last_written(), written, "{goal:?} {step:?}");
        }
    }

    #[tokio::test]
    async fn back_after_a_stop_and_during_an_unfinished_write() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.fail_write.borrow_mut() = true;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        drop(d);
        // Half written: a check alone is refused, the other goals ask first: write again or back.
        assert!(Driver::open(&fake, &w.root(), Goal::Check).is_err());
        let mut d = Driver::open(&fake, &w.root(), Goal::Back).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(true).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert_eq!(fake.ran("back"), 1);

        let mut w = World::new();
        let fake = Fake::default();
        *fake.findings.borrow_mut() = vec![Finding::Stop {
            code: "tron.root_verified".into(),
            details: String::new(),
        }];
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(matches!(
            w.after_yes(&mut d).await.unwrap(),
            Next::Stopped(_)
        ));
        drop(d);
        let mut d = Driver::open(&fake, &w.root(), Goal::Back).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Done);
        assert_eq!((fake.ran("back"), fake.ran("write")), (1, 0));
    }

    // The way back was cut off too: the owner may still take MowBite OS.
    #[tokio::test]
    async fn write_again_after_an_unfinished_way_back_installs() {
        let mut w = World::new();
        let fake = Fake::default();
        *fake.fail_write.borrow_mut() = true;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert!(w.after_yes(&mut d).await.is_err());
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(true).unwrap();
        *fake.write_error.borrow_mut() = Some(anyhow::anyhow!("the cable came off"));
        assert!(w.after_yes(&mut d).await.is_err());
        *fake.fail_write.borrow_mut() = false;
        let mut d = Driver::open(&fake, &w.root(), Goal::Install).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::WriteOrBack);
        d.choose(false).unwrap();
        assert_eq!(w.after_yes(&mut d).await.unwrap(), Next::Network);
        assert_eq!((fake.ran("write"), fake.ran("back")), (2, 1));
        assert_eq!(d.run.last_written(), Written::System);
    }

    #[test]
    fn another_module_does_not_take_this_backup() {
        let dir = tempfile::tempdir().unwrap();
        Run::new("other", Goal::Install).save(dir.path()).unwrap();
        assert!(Driver::open(&Fake::default(), dir.path(), Goal::Install).is_err());
    }
}
