//! The installer: without arguments on a page in the browser, else in text mode:
//! mowbite-installer install|check|repair|back <backup folder> [<release folder>], or status for the mowers on the
//! network.

use anyhow::{Context, Result};
use mowbite_installer::cli::{self, Args};
use mowbite_installer::mower::{Mower, Progress, Tables, Wifi};
use mowbite_installer::run::Goal;
use mowbite_installer::run::Run;
use mowbite_installer::sign::{Signers, signature};
use mowbite_installer::store::Store;
use mowbite_installer::text::{Bar, Owner, explain, german, stopped, text_of, word};
use mowbite_installer::tron::module::{SPACE, Tron, before, check_wifi};
use mowbite_installer::tron::port::UsbPort;
use mowbite_installer::tron::{tables, texts::TEXTS};
use mowbite_installer::web::{Input, Note, PageOwner, Server, Shared, wifi_of};
use mowbite_installer::{fetch, release, status};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

/// The mower module of this installer, as its release files, its tables and the mowers themselves name it.
const PLATFORM: &str = "tron";
/// The page reads the end before the installer goes.
const LAST_LOOK: Duration = Duration::from_secs(3);

/// The release files (downloaded first when asked) and the Tron module over its loader.
fn tron(
    args: &Args,
    signers: &Signers,
    progress: &dyn Progress,
) -> Result<(Tron<UsbPort>, Tables)> {
    // Marked as ours before the release goes into it.
    Store::open(&args.store)?;
    if args.download
        && let Err(error) = fetch::fetch(
            &fetch::Https::new(),
            signers,
            PLATFORM,
            &args.release,
            progress,
        )
    {
        // Without a way to GitHub a release loaded before serves; each of its files is checked again below.
        if cli::tables(&args.release, signers, PLATFORM).is_err() {
            let why = fetch::failed(&error);
            return Err(error.context(why));
        }
        progress.step("release.kept");
    }
    let tables = cli::tables(&args.release, signers, PLATFORM)?;
    let named = tables::loader(&tables.raw)?;
    let path = cli::release_file(&args.release, &named.file)?;
    let bytes = std::fs::read(&path).with_context(|| path.display().to_string())?;
    let loader = release::loader(&bytes, &signature(&path)?, signers)?;
    Ok((
        Tron {
            port: UsbPort { loader },
        },
        tables,
    ))
}

/// at: the backup folder of a mower, its name or its address.
async fn status_mode(at: &str) -> Result<bool> {
    println!("{}", word("frame.looking"));
    let found = status::look(PLATFORM, at, Path::new(at)).await?;
    println!("{}", found.text());
    Ok(found.good())
}

async fn text_mode(list: &[String]) -> Result<bool> {
    match list {
        [goal] if goal == status::GOAL => return status_mode("").await,
        [goal, at] if goal == status::GOAL => return status_mode(at).await,
        _ => {}
    }
    let args = cli::parse(list)?;
    anyhow::ensure!(
        cli::store_fits(&args.store),
        "{}",
        word("frame.store_foreign")
    );
    cli::check_folder(&args, SPACE)?;
    if args.download
        && let Some(note) = newer_installer()
    {
        println!("{}\n{}", note.text, fetch::INSTALLER);
    }
    let signers = Signers::builtin();
    let (tron, tables) = tron(&args, &signers, &Bar::new(TEXTS))?;
    cli::run(&tron, &args, &signers, &tables).await
}

/// Where the page suggests the backup folder: in the home folder.
fn default_store() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map_or_else(PathBuf::new, PathBuf::from);
    home.join(cli::store_name())
}

fn open_browser(url: &str) {
    #[cfg(windows)]
    let opened = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let opened = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let opened = std::process::Command::new("xdg-open").arg(url).spawn();
    if opened.is_err() {
        println!("{}", word("frame.page").replace("{url}", url));
    }
}

/// Tells of a newer installer; a hint only, so without an answer from GitHub nothing is said.
fn newer_installer() -> Option<Note> {
    let version = fetch::Https::new().newer_installer()?;
    let text = word("frame.newer_installer")
        .replace("{version}", &version)
        .replace("{own}", env!("CARGO_PKG_VERSION"));
    Some(Note {
        tone: "warn",
        text,
        link: Some(fetch::INSTALLER.to_owned()),
        ..Note::default()
    })
}

/// What the page sent to start: the goal and the backup folder, for install and repair the Wi-Fi.
fn start_args(params: &Value) -> Result<(Args, Option<Wifi>), &'static str> {
    let goal =
        Goal::of(params["goal"].as_str().unwrap_or_default()).ok_or("frame.store_missing")?;
    let store = PathBuf::from(params["store"].as_str().unwrap_or_default().trim());
    if store.as_os_str().is_empty() {
        return Err("frame.store_missing");
    }
    if !cli::store_fits(&store) {
        return Err("frame.store_foreign");
    }
    let wifi = goal.installs().then(|| wifi_of(params));
    if wifi.as_ref().is_some_and(|wifi| wifi.name.is_empty()) {
        return Err("frame.wifi_missing");
    }
    let release = store.join(cli::DOWNLOADED);
    // The way back needs only the tables and the loader; without a release folder they are loaded too.
    let download = goal != Goal::Back || !release.join("tables.json").is_file();
    Ok((
        Args {
            goal,
            work: store.join("work"),
            release,
            download,
            store,
        },
        wifi,
    ))
}

/// One start from the page. Err: back to the start with this note, nothing touched the mower.
async fn page_run(shared: &Arc<Shared>, params: &Value) -> Result<bool, Note> {
    let refused = |text: String| Note {
        tone: "bad",
        text,
        ..Note::default()
    };
    let (args, wifi) = start_args(params).map_err(|code| refused(word(code).to_owned()))?;
    // Before the download: a typo in the key costs no wait.
    if let Some(wifi) = &wifi {
        check_wifi(&wifi.name, wifi.key.expose())
            .map_err(|error| refused(explain(TEXTS, &error)))?;
    }
    cli::check_folder(&args, SPACE).map_err(|error| refused(explain(TEXTS, &error)))?;
    let signers = Signers::builtin();
    let owner = PageOwner::new(shared.clone(), args.goal, TEXTS);
    let ended = |error: anyhow::Error| {
        owner.error(&explain(TEXTS, &error));
        let half_written = Run::load(&args.store)
            .ok()
            .flatten()
            .is_some_and(|run| run.half_written());
        owner.end(false, stopped(!half_written), &[]);
        Ok(false)
    };
    let (tron, tables) = match tron(&args, &signers, &owner) {
        Ok(found) => found,
        Err(error) => return ended(error),
    };
    // The Wi-Fi typed at the start once; after a failed start the page asks for another one.
    let mut typed = wifi;
    let mut last = String::new();
    let mut take_wifi = || {
        // Checked above, before the download.
        if let Some(wifi) = typed.take() {
            last = wifi.name.clone();
            return Ok(wifi);
        }
        let mut refused: Option<String> = None;
        loop {
            let wifi = owner.wifi(&last, refused.as_deref()).context("no Wi-Fi")?;
            last = wifi.name.clone();
            match tron.check_wifi(&wifi.name, wifi.key.expose()) {
                Ok(()) => return Ok(wifi),
                Err(error) => refused = Some(explain(TEXTS, &error)),
            }
        }
    };
    let mut prepared = match cli::prepare(&tron, &args, &signers, &owner, &owner, &mut take_wifi) {
        Ok(prepared) => prepared,
        Err(error) => {
            shared.update(|v| v.view = "start");
            return Err(refused(explain(TEXTS, &error)));
        }
    };
    cli::go(
        &tron,
        &mut prepared,
        &tables,
        args.goal,
        &owner,
        &owner,
        &shared.cancel,
        &mut take_wifi,
    )
    .await
    .or_else(ended)
}

/// A look at the network from the page, which stays at the start meanwhile.
async fn page_status(shared: &Shared, params: &Value) {
    let typed = |key: &str| params[key].as_str().unwrap_or_default();
    shared.update(|v| {
        v.looking = true;
        v.status = None;
        v.start_error = None;
    });
    let found = status::look(PLATFORM, typed("at"), Path::new(typed("store"))).await;
    shared.update(|v| {
        v.looking = false;
        match found {
            Ok(found) => v.status = Some(found),
            Err(error) => {
                v.start_error = Some(Note {
                    tone: "bad",
                    text: explain(TEXTS, &error),
                    ..Note::default()
                })
            }
        }
    });
}

async fn page_mode() -> Result<bool> {
    let shared = Arc::new(Shared::default());
    let server = Server::start(shared.clone())?;
    let wifi_now = mowbite_installer::net::current_wifi();
    shared.update(|v| {
        v.lang = if german() { "de" } else { "en" };
        v.view = "start";
        for goal in Goal::ALL {
            v.before
                .insert(goal.id(), text_of(TEXTS, before(goal)).to_owned());
        }
        v.store = default_store().display().to_string();
        v.wifi_now = wifi_now;
        v.space = SPACE;
    });
    let page = shared.clone();
    std::thread::spawn(move || {
        let note = newer_installer();
        page.update(|v| v.newer = note);
    });
    let url = server.url();
    println!("{}", word("frame.page").replace("{url}", &url));
    open_browser(&url);
    loop {
        let Some(Input::Start(params)) = shared.next(None) else {
            continue;
        };
        if params["goal"] == status::GOAL {
            page_status(&shared, &params).await;
            continue;
        }
        match page_run(&shared, &params).await {
            Ok(done) => {
                shared.update(|v| v.closed = true);
                std::thread::sleep(LAST_LOOK);
                return Ok(done);
            }
            Err(note) => shared.update(|v| {
                v.view = "start";
                v.steps.clear();
                v.start_error = Some(note);
            }),
        }
    }
}

fn main() -> ExitCode {
    println!("mowbite-installer {}", env!("CARGO_PKG_VERSION"));
    let list: Vec<String> = std::env::args().skip(1).collect();
    let done = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("no runtime")
        .and_then(|rt| {
            rt.block_on(async {
                if list.is_empty() {
                    page_mode().await
                } else {
                    text_mode(&list).await
                }
            })
        });
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("{}", explain(TEXTS, &error));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Before the download: a folder that does not fit the goal is told at the start and stays as it was.
    #[tokio::test]
    async fn a_folder_that_does_not_fit_the_goal_ends_at_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let refused = async |goal: &str, store: &Path| {
            let params = serde_json::json!({
                "goal": goal, "store": store.to_str().unwrap(), "wifi_name": "Heim", "wifi_key": "geheim123",
            });
            let shared = Arc::new(Shared::default());
            page_run(&shared, &params).await.unwrap_err().text
        };
        for store in [dir.path(), &dir.path().join("missing")] {
            for goal in ["back", "repair"] {
                assert_eq!(refused(goal, store).await, word("frame.no_backup"));
            }
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let mut run = Run::new(PLATFORM, Goal::Install);
        run.writing = true;
        run.save(dir.path()).unwrap();
        let text = refused("check", dir.path()).await;
        assert_eq!(text, word("frame.half_written_check"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn back_downloads_only_without_a_release_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("backup");
        let params = serde_json::json!({"goal": "back", "store": store.to_str().unwrap()});
        assert!(start_args(&params).unwrap().0.download);
        std::fs::create_dir_all(store.join(cli::DOWNLOADED)).unwrap();
        std::fs::write(store.join(mowbite_installer::store::MARK), "").unwrap();
        std::fs::write(store.join(cli::DOWNLOADED).join("tables.json"), "{}").unwrap();
        assert!(!start_args(&params).unwrap().0.download);
    }
}
