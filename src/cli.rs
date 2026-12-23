//! The command line of the text mode: the goal, the backup folder and the folder with the release files, which the
//! installer downloads into the backup folder when none is given. Loads the release files against the built-in keys
//! and asks the owner for the Wi-Fi.

use crate::fetch::{self, Index};
use crate::mower::{
    BaseImage, Bundle, Cancel, Inputs, Mower, Progress, Space, Tables, Wifi, WorkDir,
};
use crate::net::Confirm;
use crate::release;
use crate::run::{Goal, Run};
use crate::secret::Secret;
use crate::sign::{Signers, signature};
use crate::store::Store;
use crate::text::{self, Bar, Owner, Terminal, Typed};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use sha2::Digest;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "usage: mowbite-installer install|check|repair|back <backup folder> [<release folder>] [--work <folder>]\n\
     or: mowbite-installer status [<backup folder>|<name or address>]\n\
     check saves the mower and checks it, it writes nothing. repair writes MowBite OS again from the backup folder it \
     was installed with. Without a release folder the installer downloads the newest release into the backup folder. \
     status looks for mowers with MowBite OS on your network and tells how they are, it changes nothing.";
/// The release folder inside the backup folder when the installer downloads it.
pub const DOWNLOADED: &str = "release";

/// What a new system takes from its inbox: one bundle each.
const BUNDLES: [&str; 3] = ["os", "planner", "app"];
/// Name of the mower and key of its setup Wi-Fi, beside the backup.
pub const SHEET: &str = "setup-wifi.txt";
/// No 0/o, 1/l/i: the key is read off a sheet and typed on a phone.
const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
const KEY_LEN: usize = 16;

#[derive(Debug, PartialEq)]
pub struct Args {
    pub goal: Goal,
    pub store: PathBuf,
    pub release: PathBuf,
    /// The release folder is DOWNLOADED in the backup folder, filled from the release repo.
    pub download: bool,
    /// Holds the work images with keys; emptied after the read back. Default: work in the backup folder.
    pub work: PathBuf,
}

pub fn parse(args: &[String]) -> Result<Args> {
    let mut plain = Vec::new();
    let mut work = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--work" => work = Some(PathBuf::from(it.next().context(USAGE)?)),
            other if other.starts_with('-') => bail!("unknown option {other}\n{USAGE}"),
            _ => plain.push(arg),
        }
    }
    let (goal, store, release) = match plain.as_slice() {
        [goal, store] => (goal, PathBuf::from(store), None),
        [goal, store, release] => (goal, PathBuf::from(store), Some(PathBuf::from(release))),
        _ => bail!(USAGE),
    };
    Ok(Args {
        goal: Goal::of(goal).context(USAGE)?,
        work: work.unwrap_or_else(|| store.join("work")),
        download: release.is_none(),
        release: release.unwrap_or_else(|| store.join(DOWNLOADED)),
        store,
    })
}

/// The name of a new backup folder.
pub fn store_name() -> &'static str {
    if text::german() {
        "MowBite-Sicherung"
    } else {
        "MowBite-Backup"
    }
}

/// Whether dir can be the backup folder: missing, empty or made by the installer. The installer limits its rights to
/// the owner and clears files it does not know in it, so a folder of other files (Documents, a USB stick) is never
/// taken, whatever names it holds.
pub fn store_fits(dir: &Path) -> bool {
    let mut entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    entries.next().is_none()
        || dir.join(crate::store::MARK).is_file()
        // Made before the mark: a run or a finished backup of the installer.
        || dir.join(crate::run::FILE).is_file()
        || crate::store::recorded_in(dir, crate::run::BACKUP_FILE).is_ok_and(|r| r.is_some())
}

/// The backup folder for a folder the owner picked: the folder itself when it fits, else a new one inside it.
pub fn store_in(picked: &Path) -> PathBuf {
    if store_fits(picked) {
        picked.to_path_buf()
    } else {
        picked.join(store_name())
    }
}

/// What a goal needs for the backup and the work files; repair and the way back only read the backup.
pub fn needs(goal: Goal, space: Space) -> Space {
    match goal {
        Goal::Install => space,
        Goal::Repair => Space {
            backup_bytes: 0,
            ..space
        },
        Goal::Check => Space {
            backup_bytes: space.backup_bytes,
            ..Space::default()
        },
        Goal::Back => Space::default(),
    }
}

/// The backup folder for the goal and the room in it: checked before the download and again before the mower is read.
pub fn check_folder(args: &Args, space: Space) -> Result<()> {
    Run::kept(&args.store, args.goal)?;
    if args.goal == Goal::Back {
        return Ok(());
    }
    crate::space::check(&args.store, &args.work, needs(args.goal, space))
}

/// name in the release folder; the name may come from a file not yet verified, so only a plain one is taken.
pub fn release_file(release: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\', ':']),
        "{name:?} is no plain file name"
    );
    Ok(release.join(name))
}

pub fn tables(release: &Path, signers: &Signers, module: &str) -> Result<Tables> {
    let path = release.join("tables.json");
    let json = std::fs::read(&path).with_context(|| path.display().to_string())?;
    release::tables(&json, &signature(&path)?, signers, module)
}

/// The base image and its number.
pub fn base(
    release: &Path,
    signers: &Signers,
    platform: &str,
    progress: &dyn Progress,
) -> Result<(BaseImage, u32)> {
    #[derive(Deserialize)]
    struct Named {
        file: String,
    }
    let path = release.join("base.json");
    let sidecar = std::fs::read(&path).with_context(|| path.display().to_string())?;
    let named: Named = serde_json::from_slice(&sidecar).context("base.json")?;
    let image = release_file(release, &named.file)?;
    release::base(
        &sidecar,
        &signature(&path)?,
        signers,
        &image,
        platform,
        progress,
    )
}

/// The base number an OS bundle needs, from its bundle.json; None when it names none.
pub fn os_needs_base(bundle: &Path) -> Result<Option<u32>> {
    Ok(fetch::needs(bundle)?.base)
}

/// The bundles for the inbox, that of the OS first, each checked against its component's key; each comes with its
/// .sig, which the mower checks again. With the sha256 of each file as checked.
pub fn bundles(release: &Path, signers: &Signers) -> Result<Vec<Bundle>> {
    let mut names: Vec<String> = std::fs::read_dir(release)
        .with_context(|| release.display().to_string())?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".tar.gz"))
        .collect();
    names.sort();
    let mut out = Vec::new();
    let hex = |data: &[u8]| crate::store::hex(&sha2::Sha256::digest(data));
    for component in BUNDLES {
        let prefix = format!("mowbite-{component}-");
        let found: Vec<&String> = names.iter().filter(|n| n.starts_with(&prefix)).collect();
        let [name] = found.as_slice() else {
            bail!(
                "the release folder needs one {prefix}*.tar.gz, it has {}",
                found.len()
            );
        };
        let path = release.join(name);
        let data = std::fs::read(&path).with_context(|| path.display().to_string())?;
        let sig_text = signature(&path)?;
        signers
            .verify(&data, &sig_text, &format!("mowbite-{component}"))
            .with_context(|| name.to_string())?;
        let mut sig = path.clone().into_os_string();
        sig.push(".sig");
        out.push(Bundle {
            path,
            sha256: hex(&data),
        });
        out.push(Bundle {
            path: sig.into(),
            sha256: hex(sig_text.as_bytes()),
        });
    }
    Ok(out)
}

/// What the release folder holds beside the base system. The index a download keeps there tells the channel of its
/// OS; without one it stays open.
fn loaded(release: &Path, signers: &Signers) -> Result<Inputs> {
    let bundles = bundles(release, signers)?;
    let index = release.join(fetch::INDEX);
    let channel = if index.is_file() {
        Index::read(&index, signers)?.channel_of(&bundles[0].sha256)
    } else {
        None
    };
    Ok(Inputs {
        channel,
        bundles,
        kernel: kernel_package(release, signers)?,
        ..Inputs::none()
    })
}

/// The kernel package of the release folder, if it has one, checked against the key for kernels: no key of the
/// bundles takes it, and its key takes no bundle.
pub fn kernel_package(release: &Path, signers: &Signers) -> Result<Option<Bundle>> {
    let found: Vec<PathBuf> = std::fs::read_dir(release)
        .with_context(|| release.display().to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("mowbite-kernel-") && n.ends_with(".tar.gz"))
        })
        .collect();
    let path = match found.as_slice() {
        [] => return Ok(None),
        [one] => one.clone(),
        _ => bail!(
            "the release folder has {} kernel packages, at most one goes",
            found.len()
        ),
    };
    let data = std::fs::read(&path).with_context(|| path.display().to_string())?;
    signers
        .verify(&data, &signature(&path)?, "mowbite-kernel")
        .with_context(|| path.display().to_string())?;
    Ok(Some(Bundle {
        sha256: crate::store::hex(&sha2::Sha256::digest(&data)),
        path,
    }))
}

fn random(len: usize) -> Result<String> {
    let mut out = String::with_capacity(len);
    let mut byte = [0u8; 1];
    // Only bytes below a whole multiple of the alphabet, so every letter is as likely.
    let limit = 256 - 256 % ALPHABET.len();
    while out.len() < len {
        getrandom::getrandom(&mut byte)
            .map_err(|e| anyhow!("no randomness from the system: {e}"))?;
        if usize::from(byte[0]) < limit {
            out.push(char::from(ALPHABET[usize::from(byte[0]) % ALPHABET.len()]));
        }
    }
    Ok(out)
}

/// What the sheet beside the backup holds for one mower.
pub struct Setup {
    pub name: String,
    pub key: Secret<String>,
    /// The mower proves its answers on the network with it.
    pub install_id: Secret<String>,
}

/// The name of the mower a backup folder belongs to, once it has a sheet.
pub fn name_in(store: &Path) -> Option<String> {
    if !store.join(SHEET).is_file() {
        return None;
    }
    setup(store).ok().map(|setup| setup.name)
}

/// The mower's name, the key of its setup Wi-Fi and its install id: made once per backup folder, then read from the
/// sheet, so a written mower and its sheet always agree.
pub fn setup(store: &Path) -> Result<Setup> {
    let path = store.join(SHEET);
    if !path.exists() {
        let text = format!(
            "MowBite setup Wi-Fi of this mower. Keep this sheet to yourself.\nname={}\nkey={}\nid={}\n",
            format_args!("mowbite-{}", random(4)?),
            random(KEY_LEN)?,
            crate::secret::random_hex(16)?
        );
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&path)
            .with_context(|| path.display().to_string())?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::to_owned)
            .with_context(|| format!("{} has no {key}", path.display()))
    };
    Ok(Setup {
        name: field("name=")?,
        key: Secret::new(field("key=")?),
        install_id: Secret::new(field("id=")?),
    })
}

/// Wi-Fi name and key of the home network, checked by the rules of the mower; the key is not shown while typed.
fn ask_wifi<M: Mower>(mower: &M) -> Result<Wifi> {
    let typed = |ask: &str| -> Result<String> {
        print!("{} ", text::word(ask));
        std::io::stdout().flush()?;
        let mut line = String::new();
        ensure!(
            std::io::stdin().read_line(&mut line)? > 0,
            "no input: the Wi-Fi is needed"
        );
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    };
    loop {
        let name = typed("frame.ask_wifi_name")?;
        if name.is_empty() {
            continue;
        }
        let key = Secret::new(rpassword::prompt_password(format!(
            "{} ",
            text::word("frame.ask_wifi_key")
        ))?);
        match mower.check_wifi(&name, key.expose()) {
            Ok(()) => {
                let hidden = ["j", "y", "ja", "yes"].contains(
                    &typed("frame.ask_wifi_hidden")?
                        .trim()
                        .to_lowercase()
                        .as_str(),
                );
                return Ok(Wifi { name, key, hidden });
            }
            Err(e) => println!("{}", text::explain(mower.texts(), &e)),
        }
    }
}

/// What a run needs besides the mower: read and checked before anything touches the mower.
pub struct Prepared {
    pub store: Store,
    pub work: WorkDir,
    pub base: BaseImage,
    pub inputs: Inputs,
}

/// Opens the backup folder, checks it and the release, and takes the Wi-Fi of the owner (install and repair only).
pub fn prepare<M: Mower>(
    mower: &M,
    args: &Args,
    signers: &Signers,
    owner: &dyn Owner,
    progress: &dyn Progress,
    wifi: &mut dyn FnMut() -> Result<Wifi>,
) -> Result<Prepared> {
    let store = Store::open(&args.store)?;
    crate::store::private_dir(&args.work)?;
    check_folder(args, mower.space_needed())?;
    owner.say(
        &text::word("frame.keep_backup").replace("{folder}", &args.store.display().to_string()),
    );
    let (base, inputs) = match args.goal {
        Goal::Install | Goal::Repair | Goal::Check => {
            let (base, base_number) = base(&args.release, signers, mower.id(), progress)?;
            let mut inputs = loaded(&args.release, signers)?;
            if let Some(needs) = os_needs_base(&inputs.bundles[0].path)? {
                ensure!(
                    base_number >= needs,
                    "the OS bundle needs base system {needs}, the release folder has {base_number}"
                );
            }
            if args.goal.installs() {
                for_install(&args.store, owner, wifi, &mut inputs)?;
            }
            mower.check_inputs(&base, &inputs)?;
            (base, inputs)
        }
        // The way back writes the backup only; base and inputs are never used on it.
        Goal::Back => (
            BaseImage {
                path: PathBuf::new(),
                sha256: String::new(),
                pack: vec![],
            },
            Inputs::none(),
        ),
    };
    Ok(Prepared {
        store,
        work: WorkDir {
            path: args.work.clone(),
        },
        base,
        inputs,
    })
}

/// What an install needs beside a check, into inputs: name and keys of the mower from the sheet of the backup
/// folder and the Wi-Fi of the owner.
fn for_install(
    store: &Path,
    owner: &dyn Owner,
    wifi: &mut dyn FnMut() -> Result<Wifi>,
    inputs: &mut Inputs,
) -> Result<()> {
    let setup = setup(store)?;
    owner.say(
        &text::word("frame.mower_name")
            .replace("{name}", &setup.name)
            .replace("{sheet}", &store.join(SHEET).display().to_string()),
    );
    inputs.wifi = wifi()?;
    inputs.device_name = setup.name;
    inputs.setup_wifi_key = setup.key;
    inputs.install_id = setup.install_id;
    Ok(())
}

/// What a run asks beyond its questions, through the Wi-Fi question of the terminal or the page.
struct Asked<'a, M: Mower> {
    mower: &'a M,
    store: PathBuf,
    work: &'a Path,
    base: &'a BaseImage,
    owner: &'a dyn Owner,
    first: &'a Confirm,
    wifi: &'a mut dyn FnMut() -> Result<Wifi>,
}

impl<M: Mower> Typed for Asked<'_, M> {
    fn wifi(&mut self) -> Result<Wifi> {
        (self.wifi)()
    }

    fn for_install(&mut self, inputs: &mut Inputs) -> Result<()> {
        // The check before asked for no room for the work files.
        crate::space::check(&self.store, self.work, self.mower.space_needed())?;
        for_install(&self.store, self.owner, self.wifi, inputs)?;
        self.mower.check_inputs(self.base, inputs)?;
        self.first.aim(
            &inputs.device_name,
            Secret::new(inputs.install_id.expose().clone()),
        );
        Ok(())
    }
}

/// Runs a prepared goal with this owner; wifi asks for the Wi-Fi after a failed start or a check that goes on to
/// install. Ok(true) when the goal was reached.
#[allow(clippy::too_many_arguments)]
pub async fn go<M: Mower>(
    mower: &M,
    prepared: &mut Prepared,
    tables: &Tables,
    goal: Goal,
    owner: &dyn Owner,
    progress: &dyn Progress,
    cancel: &Cancel,
    wifi: &mut dyn FnMut() -> Result<Wifi>,
) -> Result<bool> {
    let first = Confirm::new(
        &prepared.inputs.device_name,
        Secret::new(prepared.inputs.install_id.expose().clone()),
    );
    let mut typed = Asked {
        mower,
        store: prepared.store.root().to_path_buf(),
        work: &prepared.work.path,
        base: &prepared.base,
        owner,
        first: &first,
        wifi,
    };
    text::run(
        mower,
        &mut prepared.store,
        &prepared.work,
        tables,
        &prepared.base,
        &mut prepared.inputs,
        goal,
        &first,
        owner,
        progress,
        cancel,
        &mut typed,
    )
    .await
}

/// Reads everything a goal needs, then runs it in the terminal. Ok(true) when the goal was reached.
pub async fn run<M: Mower>(
    mower: &M,
    args: &Args,
    signers: &Signers,
    tables: &Tables,
) -> Result<bool> {
    // Started without any terminal (a double click): stop at once, not after minutes at the first question.
    ensure!(
        std::io::stdin().is_terminal() || std::io::stdout().is_terminal(),
        "the installer needs a terminal: it asks there for your Wi-Fi and what to do next. Open a terminal and \
         start it there.\n{USAGE}"
    );
    let before = mower.before(args.goal);
    if !before.is_empty() {
        let need = needs(args.goal, mower.space_needed());
        println!(
            "{}",
            crate::space::fill(text::text_of(mower.texts(), before), need)
        );
    }
    let bar = Bar::new(mower.texts());
    let mut wifi = || ask_wifi(mower);
    let mut prepared = prepare(mower, args, signers, &Terminal, &bar, &mut wifi)?;
    go(
        mower,
        &mut prepared,
        tables,
        args.goal,
        &Terminal,
        &bar,
        &Cancel::default(),
        &mut wifi,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args> {
        parse(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_backup_folder_is_new_empty_or_made_by_the_installer() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        assert!(store_fits(&at("new")));
        std::fs::create_dir(at("empty")).unwrap();
        assert!(store_fits(&at("empty")));
        let sums_of_ours = format!("{}  {}\n", "0".repeat(64), crate::run::BACKUP_FILE);
        for (ours, data) in [
            (crate::store::MARK, ""),
            (crate::run::FILE, "{}"),
            (crate::store::SUMS, sums_of_ours.as_str()),
        ] {
            let folder = at(&format!("with-{ours}"));
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("other.txt"), "").unwrap();
            std::fs::write(folder.join(ours), data).unwrap();
            assert!(store_fits(&folder), "{ours}");
            assert_eq!(store_in(&folder), folder);
        }
        let opened = at("opened");
        crate::store::Store::open(&opened).unwrap();
        std::fs::write(opened.join("x"), "").unwrap();
        assert!(store_fits(&opened));
        // Names a folder of other files may hold too.
        for name in [crate::store::SUMS, DOWNLOADED, "work", SHEET] {
            let folder = at(&format!("other-{name}"));
            std::fs::create_dir_all(folder.join("x")).unwrap();
            std::fs::write(folder.join("brief.txt"), "").unwrap();
            if name == crate::store::SUMS {
                std::fs::write(
                    folder.join(name),
                    format!("{}  ubuntu.iso\n", "0".repeat(64)),
                )
                .unwrap();
            } else {
                std::fs::create_dir(folder.join(name)).unwrap();
            }
            assert!(!store_fits(&folder), "{name}");
            assert_eq!(store_in(&folder), folder.join(store_name()));
        }
        std::fs::create_dir(at("documents")).unwrap();
        std::fs::write(at("documents").join("letter.txt"), "").unwrap();
        assert!(!store_fits(&at("documents")));
        assert_eq!(
            store_in(&at("documents")),
            at("documents").join(store_name())
        );
        assert!(!store_fits(&at("documents").join("letter.txt")));
    }

    #[test]
    fn the_command_line() {
        let a = args(&["install", "b", "r"]).unwrap();
        assert_eq!(
            a,
            Args {
                goal: Goal::Install,
                store: "b".into(),
                release: "r".into(),
                download: false,
                work: Path::new("b").join("work"),
            }
        );
        let a = args(&["back", "b", "r", "--work", "w"]).unwrap();
        assert_eq!((a.goal, a.work), (Goal::Back, PathBuf::from("w")));
        assert_eq!(args(&["repair", "b"]).unwrap().goal, Goal::Repair);
        let a = args(&["check", "b"]).unwrap();
        assert_eq!(
            (a.goal, a.release, a.download),
            (Goal::Check, Path::new("b").join(DOWNLOADED), true)
        );
        for bad in [
            &["install"][..],
            &["install", "b", "r", "x"],
            &["remove", "b", "r"],
            &["install", "b", "r", "--yes"],
            &["install", "b", "r", "--work"],
        ] {
            assert!(args(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn release_names_stay_in_the_folder() {
        assert!(release_file(Path::new("r"), "base-2.img").is_ok());
        for bad in ["", "../x", "a/b", "a\\b", ".hidden", "c:x"] {
            assert!(release_file(Path::new("r"), bad).is_err(), "{bad}");
        }
    }

    fn bundle_with(dir: &Path, meta: &str) -> PathBuf {
        let path = dir.join("mowbite-os-abc.tar.gz");
        let gz = flate2::write::GzEncoder::new(
            std::fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut tar = tar::Builder::new(gz);
        for (name, data) in [("abc/install/x", "1"), ("abc/bundle.json", meta)] {
            let mut header = tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, data.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        path
    }

    #[test]
    fn the_base_an_os_bundle_needs() {
        let dir = tempfile::tempdir().unwrap();
        let path = bundle_with(dir.path(), r#"{"component": "os", "base": 2}"#);
        assert_eq!(os_needs_base(&path).unwrap(), Some(2));
        let path = bundle_with(dir.path(), r#"{"component": "os"}"#);
        assert_eq!(os_needs_base(&path).unwrap(), None);
    }

    #[test]
    fn a_bundle_changed_after_its_check_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b");
        std::fs::write(&path, b"signed").unwrap();
        let mut inputs = crate::testing::World::new().inputs;
        inputs.bundles = vec![Bundle {
            path: path.clone(),
            sha256: format!("{:x}", sha2::Sha256::digest(b"signed")),
        }];
        assert!(inputs.unchanged().is_ok());
        std::fs::write(&path, b"swapped").unwrap();
        assert!(inputs.unchanged().is_err());
    }

    #[test]
    fn the_sheet_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let Setup {
            name,
            key,
            install_id,
        } = setup(dir.path()).unwrap();
        assert!(name.starts_with("mowbite-") && name.len() == 12);
        assert_eq!(key.expose().len(), KEY_LEN);
        assert!(key.expose().bytes().all(|b| ALPHABET.contains(&b)));
        let id = install_id.expose();
        assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        let again = setup(dir.path()).unwrap();
        assert_eq!(
            (again.name, again.key.expose(), again.install_id.expose()),
            (name, key.expose(), id)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(SHEET))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let other = tempfile::tempdir().unwrap();
        assert_ne!(setup(other.path()).unwrap().key.expose(), key.expose());
    }

    /// data with its .sig as name in dir/release, signed by the key "k" in dir/keys. That key.
    #[cfg(unix)]
    fn put_signed(dir: &Path, name: &str, data: &[u8], namespace: &str) -> String {
        let (public, sig) = crate::testing::signed(&dir.join("keys"), "k", data, namespace);
        let release = dir.join("release");
        std::fs::write(release.join(name), data).unwrap();
        std::fs::write(release.join(format!("{name}.sig")), sig).unwrap();
        public
    }

    /// dir/release with one bundle per component by put_signed(), that of the OS with `os` as bundle.json, and the
    /// signers that take them, an index and a base system.
    #[cfg(unix)]
    fn signed_bundles(dir: &Path, os: &str) -> (PathBuf, Signers) {
        let release = dir.join("release");
        std::fs::create_dir(&release).unwrap();
        std::fs::create_dir(dir.join("keys")).unwrap();
        let mut public = String::new();
        for component in BUNDLES {
            let name = format!("mowbite-{component}-abc.tar.gz");
            let data = match component {
                "os" => std::fs::read(bundle_with(dir, os)).unwrap(),
                _ => format!("{component} bundle").into_bytes(),
            };
            public = put_signed(dir, &name, &data, &format!("mowbite-{component}"));
        }
        let names = "mowbite-os,mowbite-planner,mowbite-app,mowbite-index,mowbite-base";
        let signers = format!("mowbite namespaces=\"{names}\" {public}\n");
        (release, Signers::parse(&signers).unwrap())
    }

    /// prepare() for a check with dir/release and base system `number`.
    #[cfg(unix)]
    fn prepared(dir: &Path, signers: &Signers, number: u32) -> Result<Prepared> {
        use crate::testing::{Fake, Quiet};
        let (release, image) = (dir.join("release"), [0u8; 8192]);
        std::fs::write(release.join("base.img"), image).unwrap();
        let sidecar = serde_json::json!({
            "schema": 1, "platform": "fake", "base": number, "file": "base.img", "size": image.len(),
            "sha256": crate::store::hex(&sha2::Sha256::digest(image)), "pack": [[4096, 4096]],
        });
        put_signed(
            dir,
            "base.json",
            sidecar.to_string().as_bytes(),
            "mowbite-base",
        );
        let args = Args {
            goal: Goal::Check,
            store: dir.join("backup"),
            release,
            download: false,
            work: dir.join("work"),
        };
        let mut no_wifi = || bail!("a check asks for no Wi-Fi");
        prepare(
            &Fake::default(),
            &args,
            signers,
            &Terminal,
            &Quiet,
            &mut no_wifi,
        )
    }

    #[cfg(unix)]
    #[test]
    fn an_os_does_not_go_on_a_base_system_older_than_it_needs() {
        let dir = tempfile::tempdir().unwrap();
        let os = r#"{"component": "os", "base": 2}"#;
        let (_, signers) = signed_bundles(dir.path(), os);
        let found = prepared(dir.path(), &signers, 2).unwrap();
        assert_eq!(found.inputs.bundles.len(), 6);
        let error = prepared(dir.path(), &signers, 1).err().unwrap();
        assert!(
            format!("{error:#}").contains("needs base system 2"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bundles_need_one_good_signature_each() {
        let dir = tempfile::tempdir().unwrap();
        let (release, signers) = signed_bundles(dir.path(), r#"{"component": "os"}"#);
        let found = bundles(&release, &signers).unwrap();
        let names: Vec<_> = found
            .iter()
            .map(|b| b.path.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "mowbite-os-abc.tar.gz",
                "mowbite-os-abc.tar.gz.sig",
                "mowbite-planner-abc.tar.gz",
                "mowbite-planner-abc.tar.gz.sig",
                "mowbite-app-abc.tar.gz",
                "mowbite-app-abc.tar.gz.sig"
            ]
        );

        // An app bundle signed as os is refused.
        let app = |namespace| {
            put_signed(
                dir.path(),
                "mowbite-app-abc.tar.gz",
                b"app bundle",
                namespace,
            )
        };
        app("mowbite-os");
        assert!(bundles(&release, &signers).is_err());

        // Two os bundles are refused.
        app("mowbite-app");
        std::fs::write(release.join("mowbite-os-def.tar.gz"), b"x").unwrap();
        assert!(bundles(&release, &signers).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_index_beside_the_bundles_tells_the_channel_of_the_os() {
        use crate::mower::Channel;
        let dir = tempfile::tempdir().unwrap();
        let (release, signers) = signed_bundles(dir.path(), r#"{"component": "os"}"#);
        // A folder put together by hand, or loaded by an installer that did not keep the index.
        let found = loaded(&release, &signers).unwrap();
        assert_eq!((found.channel, found.bundles.len()), (None, 6));
        let os = found.bundles[0].sha256.as_str();
        let entry = |component: &str, sha256: &str, channel: &str| {
            serde_json::json!({"component": component, "revision": "abc", "serial": 1, "size": 1,
                "sha256": sha256, "file": "f", "url": "r/f", "channel": channel})
        };
        for (entries, channel) in [
            (vec![entry("os", os, "preview")], Some(Channel::Preview)),
            (vec![entry("os", os, "stable")], Some(Channel::Stable)),
            // Only the OS counts, and only the one in the folder.
            (
                vec![entry("app", os, "stable"), entry("os", "0", "stable")],
                None,
            ),
        ] {
            let index = serde_json::json!({"schema": 1, "bundles": entries}).to_string();
            put_signed(dir.path(), "index.json", index.as_bytes(), "mowbite-index");
            assert_eq!(loaded(&release, &signers).unwrap().channel, channel);
        }
        std::fs::write(release.join("index.json"), "{}").unwrap();
        assert!(loaded(&release, &signers).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_kernel_package_needs_the_kernel_key_and_that_key_takes_no_bundle() {
        use crate::testing::signed;
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir(&keys).unwrap();
        let release = dir.path().join("release");
        std::fs::create_dir(&release).unwrap();
        let name = release.join("mowbite-kernel-6.12.69-10-mowbite.tar.gz");
        std::fs::write(&name, b"kernel").unwrap();
        let sig = |ns: &str| signed(&keys, "k", b"kernel", ns);
        let (public, as_kernel) = sig("mowbite-kernel");
        let both = Signers::parse(&format!(
            "mowbite namespaces=\"mowbite-os,mowbite-kernel\" {public}\n"
        ))
        .unwrap();
        let bundles_only = Signers::parse(&format!(
            "mowbite namespaces=\"mowbite-os,mowbite-host\" {public}\n"
        ))
        .unwrap();
        let sig_path = release.join("mowbite-kernel-6.12.69-10-mowbite.tar.gz.sig");
        std::fs::write(&sig_path, &as_kernel).unwrap();
        let found = kernel_package(&release, &both).unwrap().unwrap();
        assert_eq!(found.path, name);
        // The key without the kernel namespace takes no kernel.
        assert!(kernel_package(&release, &bundles_only).is_err());
        // Signed as an OS or host bundle, it is no kernel.
        for ns in ["mowbite-os", "mowbite-host"] {
            std::fs::write(&sig_path, sig(ns).1).unwrap();
            assert!(kernel_package(&release, &both).is_err(), "{ns}");
        }
        // A kernel signature makes no OS bundle.
        let os = b"os bundle";
        let (_, kernel_sig) = signed(&keys, "k", os, "mowbite-kernel");
        assert!(both.verify(os, &kernel_sig, "mowbite-os").is_err());
        // Without a package the release has no kernel; two are refused.
        std::fs::remove_file(&name).unwrap();
        assert!(kernel_package(&release, &both).unwrap().is_none());
        std::fs::write(release.join("mowbite-kernel-a.tar.gz"), b"a").unwrap();
        std::fs::write(release.join("mowbite-kernel-b.tar.gz"), b"b").unwrap();
        assert!(kernel_package(&release, &both).is_err());
    }
}
