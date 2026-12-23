//! The status of the mowers in the home network: finds them and reads what MowBite OS shows anyone there, the retained
//! topics of mowbite-host and the version of the app. It asks nothing of a mower, so it changes nothing, needs no
//! cable and no login.

use crate::cli;
use crate::net::{self, Candidate};
use crate::text::{self, text_of};
use anyhow::{Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

/// The goal of the page and the command of the text mode.
pub const GOAL: &str = "status";

const HOST: &str = "mowbite/host/status";
const UPDATE: &str = "mowbite/update/status";
const BRIDGE: &str = "mowbite/bridge/status";
const AUTH: &str = "mowbite/auth/status";
/// The app for the updater, and its name for a mower whose updater does not tell of it.
const APP: &str = "app";
const APP_NAME: &str = "MowBite App";
const APP_PORT: u16 = 80;
const APP_ANSWER: Duration = Duration::from_secs(5);
const MAX_APP_JSON: u64 = 64 << 10;
/// Longer words of a mower are cut on the page and in the terminal.
const MAX_WORDS: usize = 200;

/// The worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    Bad,
    Warn,
    Good,
    Note,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Line {
    pub tone: Tone,
    pub text: &'static str,
    /// In the words of the mower: a version, a reason.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub details: String,
    /// What the owner does about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<&'static str>,
}

/// One mower that was found.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Report {
    pub name: String,
    pub address: String,
    /// The app on the mower, when it is there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
    pub mowers: Vec<Report>,
    /// What to check when no mower was found.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<&'static str>,
}

impl Status {
    /// For the terminal.
    pub fn text(&self) -> String {
        let mut out: Vec<String> = self.hints.iter().map(|hint| (*hint).to_owned()).collect();
        for mower in &self.mowers {
            let at = mower.link.as_ref().unwrap_or(&mower.address);
            out.push(match &mower.name {
                name if *name == mower.address => at.clone(),
                name => format!("{name}: {at}"),
            });
            for line in &mower.lines {
                let kind = text::word(match line.tone {
                    Tone::Bad => "frame.error",
                    Tone::Warn => "frame.warn",
                    Tone::Good => "frame.fine",
                    Tone::Note => "frame.note",
                });
                out.push(format!("  {kind}: {}", line.text));
                if !line.details.is_empty() {
                    out.push(format!("    {}", line.details));
                }
                out.extend(line.next.map(|next| format!("    → {next}")));
            }
        }
        out.join("\n")
    }

    /// A mower was found, and nothing is wrong with any.
    pub fn good(&self) -> bool {
        let mut lines = self.mowers.iter().flat_map(|m| &m.lines);
        !self.mowers.is_empty() && !lines.any(|line| line.tone == Tone::Bad)
    }
}

#[derive(Debug, PartialEq)]
enum App {
    Version(String),
    Missing,
    Silent,
}

/// What answered at one address.
struct Seen {
    app: App,
    told: HashMap<String, Value>,
}

/// The mowers of platform on the network: those that announce themselves, the one typed and that of the backup folder.
pub async fn look(platform: &str, typed: &str, store: &Path) -> Result<Status> {
    let (names, address) = places(typed, store);
    let mut asked = Vec::new();
    let mut answers = Vec::new();
    for at in net::candidates(&names, address).await? {
        let other = at
            .announced
            .as_ref()
            .is_some_and(|p| !p.is_empty() && p != platform);
        if !other && !asked.contains(&at.addr) {
            asked.push(at.addr);
            answers.push(tokio::spawn(
                async move { (read(at.addr, at.port).await, at) },
            ));
        }
    }
    let mut seen = Vec::new();
    for answer in answers {
        seen.push(answer.await?);
    }
    let mowers = reports(seen);
    let hints = if mowers.is_empty() { HINTS } else { &[] };
    Ok(Status {
        mowers,
        hints: hints.iter().map(|code| word(code)).collect(),
    })
}

fn places(typed: &str, store: &Path) -> (Vec<String>, Option<IpAddr>) {
    let typed = typed.trim().trim_start_matches("http://");
    let typed = typed.trim_end_matches('/').trim_end_matches(".local");
    let address = typed.parse().ok();
    // A folder or a typo is asked of no name server.
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-.".contains(&b);
    let is_name = address.is_none() && !typed.is_empty() && typed.bytes().all(plain);
    let name = is_name.then(|| typed.to_owned());
    (
        name.into_iter().chain(cli::name_in(store)).collect(),
        address,
    )
}

/// Asks one address: its broker at port, and the app.
async fn read(addr: IpAddr, port: u16) -> Seen {
    let told = async {
        if !net::reachable(addr, port).await {
            return HashMap::new();
        }
        net::retained(addr, port, &[HOST, UPDATE, BRIDGE, AUTH])
            .await
            .unwrap_or_default()
    };
    let app = SocketAddr::new(addr, APP_PORT);
    let app = tokio::task::spawn_blocking(move || app_at(app).unwrap_or(App::Silent));
    let (told, app) = tokio::join!(told, app);
    Seen {
        app: app.unwrap_or(App::Silent),
        told,
    }
}

/// The app the mower serves.
fn app_at(addr: SocketAddr) -> Result<App> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // The mower is in the home network, never behind the proxy of the PC.
        .proxy(None)
        .max_redirects(0)
        .timeout_connect(Some(net::REACH))
        .timeout_global(Some(APP_ANSWER))
        .http_status_as_error(false)
        .build()
        .into();
    let mut answer = agent.get(format!("http://{addr}/app.json")).call()?;
    match answer.status().as_u16() {
        200 => {
            let body = answer.body_mut().with_config().limit(MAX_APP_JSON);
            let app: Value = serde_json::from_slice(&body.read_to_vec()?)?;
            match app["version"].as_str() {
                Some(version) if app["owner"] == "mowbite-app" => Ok(App::Version(words(version))),
                _ => bail!("another page"),
            }
        }
        503 => Ok(App::Missing),
        other => bail!("HTTP {other}"),
    }
}

/// One row for each mower: of its addresses the first that answers, else the first.
fn reports(mut seen: Vec<(Seen, Candidate)>) -> Vec<Report> {
    seen.sort_by_key(|(seen, _)| seen.told.is_empty() && seen.app == App::Silent);
    let mut mowers: Vec<Report> = Vec::new();
    for (seen, at) in &seen {
        if mowers.iter().all(|mower| mower.name != at.name) {
            mowers.extend(report(at, seen));
        }
    }
    mowers
}

/// None for an address that was only tried and has nothing of MowBite OS.
fn report(at: &Candidate, seen: &Seen) -> Option<Report> {
    let there = matches!(seen.app, App::Version(_));
    if at.announced.is_none() && seen.told.is_empty() && !there {
        return None;
    }
    Some(Report {
        name: words(&at.name),
        address: at.addr.to_string(),
        link: there.then(|| format!("http://{}/", at.addr)),
        lines: judge(seen),
    })
}

/// What the updater of the mower does now.
#[derive(Clone, Copy, PartialEq)]
enum Work {
    Nothing,
    /// The first installation: MowBite OS, the planner and the app from what the installer gave the mower.
    Installing,
    Updating,
}

impl Work {
    fn of(update: &Value, missing: &[&str]) -> Self {
        let busy = update["phase"].as_str().is_some_and(|p| p != "idle");
        // The updater takes the next one by itself, within half a minute.
        let waits = components(update).any(|part| {
            let next = &part["available"];
            part["running"].is_null() && next["from"] == "inbox" && next["blocked"].is_null()
        });
        if !missing.is_empty() && (busy || waits) {
            Work::Installing
        } else if busy {
            Work::Updating
        } else {
            Work::Nothing
        }
    }
}

fn components(update: &Value) -> impl Iterator<Item = &Value> {
    update["components"].as_array().into_iter().flatten()
}

/// The names of what belongs on the mower and is not there.
fn missing<'a>(update: &'a Value, app: &App) -> Vec<&'a str> {
    let gaps = || components(update).filter(|part| part["running"].is_null());
    let mut names: Vec<&str> = gaps().filter_map(|part| part["name"].as_str()).collect();
    if *app == App::Missing && !gaps().any(|part| part["id"] == APP) {
        names.push(APP_NAME);
    }
    names
}

fn judge(seen: &Seen) -> Vec<Line> {
    let told = |topic: &str| seen.told.get(topic).unwrap_or(&Value::Null);
    let (host, update) = (told(HOST), told(UPDATE));
    let answers = host["online"] == true;
    let login = matches!(told(AUTH)["state"].as_str(), Some("unset" | "set"));
    let no_os = answers && !host["os"]["revision"].is_string();
    let missing = missing(update, &seen.app);
    let work = Work::of(update, &missing);
    let mut lines = Vec::new();
    if answers {
        lines.extend((!no_os || work != Work::Nothing).then(|| system(host, update, work)));
        lines.extend(around(host, update, told(BRIDGE), work));
    } else if login {
        lines.push(line(Tone::Note, "status.login"));
    } else {
        lines.push(line(Tone::Bad, "status.silent").next("status.restart"));
    }
    if !missing.is_empty() && work != Work::Installing {
        let help = if no_os { "status.repair" } else { "status.add" };
        lines.push(
            line(Tone::Bad, "status.missing")
                .details(&missing.join(", "))
                .next(help),
        );
    }
    match &seen.app {
        App::Version(version) => lines.push(line(Tone::Good, "status.app").details(version)),
        // One line is enough for a mower that says nothing at all.
        App::Silent if answers || login => {
            lines.push(line(Tone::Bad, "status.app_silent").next("status.restart"));
        }
        App::Missing | App::Silent => {}
    }
    lines.sort_by_key(|line| line.tone);
    lines
}

/// Whether MowBite OS runs, from os of mowbite/host/status.
fn system(host: &Value, update: &Value, work: Work) -> Line {
    let os = &host["os"];
    if work != Work::Nothing {
        let name = named(update, &update["component"]);
        let percent = update["percent"].as_f64().map(|p| format!("{p:.0} %"));
        let details: Vec<String> = name.into_iter().chain(percent).collect();
        let text = if work == Work::Installing {
            "status.installing"
        } else {
            "status.updating"
        };
        return line(Tone::Warn, text)
            .details(&details.join(", "))
            .next("status.wait");
    }
    let state = os["state"].as_str().unwrap_or_default();
    match state {
        "running" => line(Tone::Good, "status.os"),
        "starting" => line(Tone::Warn, "status.starting").next("status.wait"),
        "updating" => line(Tone::Warn, "status.updating").next("status.wait"),
        "halted" => line(Tone::Bad, "status.halted")
            .details(os["reason"].as_str().unwrap_or_default())
            .next("status.see_app"),
        "down" => line(Tone::Bad, "status.down").next("status.back"),
        _ => line(Tone::Bad, "status.stopped")
            .details(state)
            .next("status.restart"),
    }
}

/// What else the mower tells of itself.
fn around(host: &Value, update: &Value, bridge: &Value, work: Work) -> Vec<Line> {
    let mut lines = Vec::new();
    let os = &host["os"];
    let still = work == Work::Nothing;
    let runs = still && os["state"] == "running";
    if runs && bridge["online"] == false {
        lines.push(line(Tone::Bad, "status.bridge").next("status.restart"));
    }
    if runs && os["restarts"].as_u64().is_some_and(|n| n > 0) {
        lines.push(line(Tone::Warn, "status.crashed").next("status.back"));
    }
    if host["trial"] == true {
        lines.push(line(Tone::Warn, "status.trial").next("status.confirm"));
    }
    if host["hardware"] == false && work != Work::Installing {
        lines.push(line(Tone::Warn, "status.hardware").next("status.switch_on"));
    }
    let last = &update["last"];
    if still && matches!(last["result"].as_str(), Some("failed" | "rolled_back")) {
        let why = ["name", "revision", "reason"].map(|key| last[key].as_str().unwrap_or("-"));
        lines.push(
            line(Tone::Warn, "status.update_failed")
                .details(&why.join(", "))
                .next("status.updates"),
        );
    }
    let newer = versions(update, "available");
    if still && !newer.is_empty() {
        lines.push(
            line(Tone::Note, "status.newer")
                .details(&newer)
                .next("status.updates"),
        );
    }
    let running = versions(update, "running");
    if !running.is_empty() {
        lines.push(line(Tone::Note, "status.versions").details(&running));
    }
    lines
}

/// Name and version of every component the updater tells one for under key; a blocked update is none.
fn versions(update: &Value, key: &str) -> String {
    let told = components(update).filter_map(|component| {
        let (name, part) = (component["name"].as_str()?, &component[key]);
        let version = part["version"].as_str().or(part["revision"].as_str())?;
        let free = part["blocked"].is_null();
        free.then(|| format!("{name} {version}"))
    });
    told.collect::<Vec<_>>().join(", ")
}

/// The name of the component with this id.
fn named(update: &Value, id: &Value) -> Option<String> {
    let part = components(update).find(|part| part["id"] == *id)?;
    Some(part["name"].as_str()?.to_owned())
}

fn line(tone: Tone, code: &'static str) -> Line {
    Line {
        tone,
        text: word(code),
        details: String::new(),
        next: None,
    }
}

impl Line {
    fn details(mut self, text: &str) -> Self {
        self.details = words(text);
        self
    }

    fn next(mut self, code: &'static str) -> Self {
        self.next = Some(word(code));
        self
    }
}

/// What a mower sent, fit to be shown: one line without control characters, not longer than MAX_WORDS.
fn words(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_WORDS)
        .collect()
}

fn word(code: &'static str) -> &'static str {
    text_of(TEXTS, code)
}

/// What to check when no mower was found, in this order.
const HINTS: &[&str] = &[
    "status.none",
    "status.none_on",
    "status.none_net",
    "status.none_firewall",
    "status.none_address",
    "status.none_setup",
    "status.none_usb",
];

/// The texts of the status: (key, de, en).
const TEXTS: &[(&str, &str, &str)] = &[
    ("status.os", "MowBite OS läuft.", "MowBite OS runs."),
    (
        "status.starting",
        "MowBite OS startet gerade.",
        "MowBite OS is starting.",
    ),
    (
        "status.updating",
        "Ein Update läuft gerade.",
        "An update is running.",
    ),
    (
        "status.installing",
        "Der Mäher richtet MowBite OS gerade ein.",
        "The mower is setting up MowBite OS.",
    ),
    (
        "status.stopped",
        "MowBite OS läuft nicht.",
        "MowBite OS does not run.",
    ),
    (
        "status.halted",
        "MowBite OS hält beim Start an.",
        "MowBite OS stops at its start.",
    ),
    (
        "status.down",
        "MowBite OS ist mehrmals abgestürzt und bleibt aus.",
        "MowBite OS crashed several times and stays off.",
    ),
    (
        "status.crashed",
        "MowBite OS ist vor Kurzem abgestürzt und hat sich selbst neu gestartet.",
        "MowBite OS crashed a short while ago and started again by itself.",
    ),
    (
        "status.bridge",
        "MowBite OS läuft, antwortet der App aber nicht.",
        "MowBite OS runs, but does not answer the app.",
    ),
    (
        "status.silent",
        "Der Mäher ist im Netz, MowBite OS antwortet aber nicht.",
        "The mower is on the network, but MowBite OS does not answer.",
    ),
    (
        "status.login",
        "Der Login ist an: wie es MowBite OS geht, zeigt der Mäher nur in der App nach dem Anmelden.",
        "The login is on: how MowBite OS is doing the mower shows only in the app, once you are logged in.",
    ),
    (
        "status.app",
        "Die App auf dem Mäher ist da.",
        "The app on the mower is there.",
    ),
    (
        "status.missing",
        "Auf dem Mäher fehlt etwas:",
        "Something is missing on the mower:",
    ),
    (
        "status.app_silent",
        "Die App auf dem Mäher antwortet nicht.",
        "The app on the mower does not answer.",
    ),
    (
        "status.trial",
        "Der erste Start ist noch nicht bestätigt. Ohne Bestätigung geht der Mäher nach etwa 10 Minuten zurück in den \
         USB-Modus.",
        "The first start is not confirmed yet. Without it the mower goes back into USB mode after about 10 minutes.",
    ),
    (
        "status.hardware",
        "Die Hardware ist aus: der Mäher fährt und mäht nicht.",
        "The hardware is off: the mower neither drives nor mows.",
    ),
    (
        "status.update_failed",
        "Das letzte Update ging schief.",
        "The last update went wrong.",
    ),
    (
        "status.newer",
        "Es gibt neuere Versionen.",
        "There are newer versions.",
    ),
    (
        "status.versions",
        "Versionen auf dem Mäher:",
        "Versions on the mower:",
    ),
    (
        "status.wait",
        "Den Mäher eingeschaltet lassen und in ein paar Minuten noch einmal nachsehen.",
        "Leave the mower on and look again in a few minutes.",
    ),
    (
        "status.restart",
        "Den Mäher aus- und wieder einschalten und nach drei Minuten noch einmal nachsehen. Bleibt es dabei, MowBite \
         OS mit diesem Installer reparieren; Karte und Einstellungen bleiben.",
        "Switch the mower off and on and look again after three minutes. If it stays like this, repair MowBite OS \
         with this installer; map and settings stay.",
    ),
    (
        "status.repair",
        "Kurz nach einer Installation ist das normal: in ein paar Minuten noch einmal nachsehen. Bleibt es dabei, \
         MowBite OS mit diesem Installer reparieren; Karte und Einstellungen bleiben.",
        "Shortly after an installation this is normal: look again in a few minutes. If it stays like this, repair \
         MowBite OS with this installer; map and settings stay.",
    ),
    (
        "status.add",
        "Kurz nach einer Installation ist das normal: in ein paar Minuten noch einmal nachsehen. Bleibt es dabei, in \
         der App unter Einstellungen › Software und Daten › Updates installieren. Fehlt die App selbst, geht das mit \
         der MowBite App für Android.",
        "Shortly after an installation this is normal: look again in a few minutes. If it stays like this, install it \
         in the app under Settings › Software and data › Updates. If the app itself is missing, use the MowBite app \
         for Android.",
    ),
    (
        "status.back",
        "In der App unter Einstellungen › Software und Daten › Updates zur Version davor zurückgehen. Hilft das \
         nicht, MowBite OS mit diesem Installer reparieren; Karte und Einstellungen bleiben.",
        "Go back to the version before in the app under Settings › Software and data › Updates. If that does not \
         help, repair MowBite OS with this installer; map and settings stay.",
    ),
    (
        "status.see_app",
        "Die App auf dem Mäher zeigt den Grund und was hilft.",
        "The app on the mower shows why and what helps.",
    ),
    (
        "status.confirm",
        "Mit diesem Installer und demselben Sicherungsordner noch einmal installieren: er macht beim ersten Start \
         weiter. Oder in der App „Start bestätigen“ drücken.",
        "Install once more with this installer and the same backup folder: it goes on at the first start. Or press \
         \"Confirm the start\" in the app.",
    ),
    (
        "status.switch_on",
        "In der App einschalten; bei einem neuen Mäher gehört das zur Einrichtung.",
        "Switch it on in the app; on a new mower this is part of the setup.",
    ),
    (
        "status.updates",
        "Mehr dazu in der App unter Einstellungen › Software und Daten › Updates.",
        "More on it in the app under Settings › Software and data › Updates.",
    ),
    (
        "status.none",
        "Kein Mäher mit MowBite OS gefunden. Das kannst du prüfen:",
        "No mower with MowBite OS found. What you can check:",
    ),
    (
        "status.none_on",
        "Ist der Mäher eingeschaltet? Nach dem Einschalten dauert es etwa eine Minute, bis er im Netz ist.",
        "Is the mower switched on? It takes about a minute after that until it is on the network.",
    ),
    (
        "status.none_net",
        "Ist dieser PC im selben Netz wie der Mäher? Aus einem Gast-WLAN oder einem anderen Netz findet der \
         Installer ihn nicht.",
        "Is this PC on the same network as the mower? From a guest Wi-Fi or another network the installer does not \
         find it.",
    ),
    (
        "status.none_firewall",
        "Hat die Firewall dieses PCs den Installer gesperrt? Er muss in privaten Netzen erlaubt sein.",
        "Did the firewall of this PC block the installer? It has to be allowed on private networks.",
    ),
    (
        "status.none_address",
        "Zeigt dein Router den Mäher? Dann seine Adresse dort ablesen und hier angeben.",
        "Does your router show the mower? Then read its address there and give it here.",
    ),
    (
        "status.none_setup",
        "Erreicht der Mäher dein WLAN nicht, öffnet er etwa 3 Minuten nach seinem Start sein eigenes; Name und \
         Schlüssel stehen in setup-wifi.txt im Sicherungsordner. Diesen PC damit verbinden und noch einmal nachsehen.",
        "Should the mower not reach your Wi-Fi, it opens its own about 3 minutes after its start; name and key are in \
         setup-wifi.txt in the backup folder. Join it with this PC and look again.",
    ),
    (
        "status.none_usb",
        "Wurde sein erster Start nie bestätigt, ist er wieder im USB-Modus: mit demselben Sicherungsordner noch \
         einmal installieren.",
        "If its first start was never confirmed, it is back in USB mode: install once more with the same backup \
         folder.",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// What a Tron tells when all is well, as read from one.
    fn healthy() -> Seen {
        let part = |id: &str, name: &str, running: Value| json!({"id": id, "name": name, "running": running, "available": null});
        let host = json!({"schema": 1, "online": true, "trial": false, "hardware": true, "os": {"state": "running",
            "reason": null, "restarts": 0, "revision": "91a58058eac5"}});
        let update = json!({"phase": "idle", "component": null, "percent": null, "last": {"result": "installed",
            "name": "MowBite App", "revision": "63b65b6f1521", "reason": null}, "components": [
            part("os", "MowBite OS", json!({"revision": "91a58058eac5", "version": null})),
            part("app", "MowBite App", json!({"revision": "63b65b6f1521", "version": "1.5.0-preview.30"})),
            part("planner", "MowBite Planner", json!({"revision": "2f7e8d0de7a0", "version": "0.5.0"}))]});
        Seen {
            app: App::Version("1.5.0-preview.30".into()),
            told: HashMap::from([
                (HOST.to_owned(), host),
                (UPDATE.to_owned(), update),
                (BRIDGE.to_owned(), json!({"online": true})),
            ]),
        }
    }

    fn with(change: impl Fn(&mut Seen)) -> Vec<Line> {
        let mut seen = healthy();
        change(&mut seen);
        judge(&seen)
    }

    /// The lines but the good ones and the notes, by their codes.
    fn problems(lines: &[Line]) -> Vec<(Tone, &'static str)> {
        let code = |text: &str| TEXTS.iter().find(|t| t.1 == text || t.2 == text).unwrap().0;
        let bad = lines.iter().filter(|line| line.tone <= Tone::Warn);
        let found: Vec<_> = bad.map(|line| (line.tone, code(line.text))).collect();
        assert!(
            lines
                .iter()
                .all(|l| l.tone > Tone::Warn || l.next.is_some()),
            "a problem without what to do: {found:?}"
        );
        found
    }

    #[test]
    fn a_mower_that_is_well_has_no_problems() {
        let lines = with(|_| {});
        assert_eq!(problems(&lines), []);
        let shown: Vec<_> = lines
            .iter()
            .map(|l| (l.tone, l.text, l.details.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (Tone::Good, word("status.os"), ""),
                (Tone::Good, word("status.app"), "1.5.0-preview.30"),
                (
                    Tone::Note,
                    word("status.versions"),
                    "MowBite OS 91a58058eac5, MowBite App 1.5.0-preview.30, MowBite Planner 0.5.0"
                ),
            ]
        );
    }

    #[test]
    fn a_problem_comes_first_and_with_what_to_do() {
        let os = |state: Value| {
            move |seen: &mut Seen| seen.told.get_mut(HOST).unwrap()["os"]["state"] = state.clone()
        };
        for (state, tone, code) in [
            (json!("starting"), Tone::Warn, "status.starting"),
            (json!("updating"), Tone::Warn, "status.updating"),
            (json!("stopped"), Tone::Bad, "status.stopped"),
            (json!("down"), Tone::Bad, "status.down"),
            (json!("halted"), Tone::Bad, "status.halted"),
            (Value::Null, Tone::Bad, "status.stopped"),
        ] {
            let lines = with(os(state));
            assert_eq!(problems(&lines), [(tone, code)]);
            assert_eq!(lines[0].tone, tone);
        }
        let host = |key: &'static str, value: Value| {
            move |seen: &mut Seen| seen.told.get_mut(HOST).unwrap()[key] = value.clone()
        };
        let lines = with(host("hardware", json!(false)));
        assert_eq!(problems(&lines), [(Tone::Warn, "status.hardware")]);
        let lines = with(host("trial", json!(true)));
        assert_eq!(problems(&lines), [(Tone::Warn, "status.trial")]);
        let lines = with(|seen| seen.told.get_mut(HOST).unwrap()["os"]["restarts"] = json!(2));
        assert_eq!(problems(&lines), [(Tone::Warn, "status.crashed")]);
        let lines = with(|seen| seen.told.get_mut(BRIDGE).unwrap()["online"] = json!(false));
        assert_eq!(problems(&lines), [(Tone::Bad, "status.bridge")]);
        let lines = with(|seen| {
            seen.told.get_mut(UPDATE).unwrap()["last"] = json!({"result": "rolled_back", "name": "MowBite OS",
                "revision": "4d745331", "reason": "UNHEALTHY"});
        });
        assert_eq!(problems(&lines), [(Tone::Warn, "status.update_failed")]);
        assert_eq!(lines[0].details, "MowBite OS, 4d745331, UNHEALTHY");
    }

    /// A Tron at its first start: MowBite OS and the app still wait in what the installer gave it.
    fn new(seen: &mut Seen) {
        seen.app = App::Missing;
        seen.told.remove(BRIDGE);
        let host = seen.told.get_mut(HOST).unwrap();
        host["trial"] = json!(true);
        host["hardware"] = json!(false);
        host["os"] = json!({"state": "stopped", "reason": null, "restarts": 0, "revision": null});
        let update = seen.told.get_mut(UPDATE).unwrap();
        update["last"] = Value::Null;
        for (i, blocked) in [(0, Value::Null), (1, json!({"reason": "OS_TOO_OLD"}))] {
            update["components"][i]["running"] = Value::Null;
            update["components"][i]["available"] =
                json!({"revision": "aa", "version": null, "from": "inbox", "blocked": blocked});
        }
    }

    #[test]
    fn a_new_mower_is_setting_up_and_lacks_nothing() {
        let setting_up = [
            (Tone::Warn, "status.installing"),
            (Tone::Warn, "status.trial"),
        ];
        let lines = with(new);
        assert_eq!(problems(&lines), setting_up);
        // What it takes from the installer is no newer version.
        assert!(lines.iter().all(|line| line.text != word("status.newer")));
        let lines = with(|seen| {
            new(seen);
            let update = seen.told.get_mut(UPDATE).unwrap();
            update["phase"] = json!("unpacking");
            update["component"] = json!("os");
            update["percent"] = json!(42.4);
        });
        assert_eq!(problems(&lines), setting_up);
        assert_eq!(lines[0].details, "MowBite OS, 42 %");
        // MowBite OS is there, its first start is looked at, and the app comes last.
        let os_there = |seen: &mut Seen| {
            new(seen);
            seen.told.get_mut(HOST).unwrap()["os"]["revision"] = json!("aa");
            seen.told.get_mut(UPDATE).unwrap()["components"][0]["running"] =
                json!({"revision": "aa"});
        };
        let lines = with(|seen| {
            os_there(seen);
            seen.told.get_mut(UPDATE).unwrap()["phase"] = json!("checking");
        });
        assert_eq!(problems(&lines), setting_up);
        let lines = with(|seen| {
            os_there(seen);
            seen.told.get_mut(UPDATE).unwrap()["components"][1]["available"]["blocked"] =
                Value::Null;
        });
        assert_eq!(problems(&lines), setting_up);
    }

    #[test]
    fn a_first_installation_that_failed_is_no_wait() {
        let lines = with(|seen| {
            new(seen);
            let update = seen.told.get_mut(UPDATE).unwrap();
            update["last"] = json!({"result": "failed", "name": "MowBite OS", "revision": "aa", "reason": "BAD"});
            update["components"][0]["available"]["blocked"] = json!({"reason": "FAILED"});
        });
        let found = problems(&lines);
        assert_eq!(found[0], (Tone::Bad, "status.missing"));
        assert!(
            found.contains(&(Tone::Warn, "status.update_failed")),
            "{found:?}"
        );
        assert_eq!(lines[0].details, "MowBite OS, MowBite App");
        assert_eq!(lines[0].next, Some(word("status.repair")));
    }

    #[test]
    fn the_planner_or_the_app_is_missing() {
        let one = |lines: Vec<Line>| {
            assert_eq!(problems(&lines), [(Tone::Bad, "status.missing")]);
            assert_eq!(lines[0].next, Some(word("status.add")));
            lines[0].details.clone()
        };
        let gap = |seen: &mut Seen, i: usize| {
            seen.told.get_mut(UPDATE).unwrap()["components"][i]["running"] = Value::Null;
        };
        assert_eq!(one(with(|seen| gap(seen, 2))), "MowBite Planner");
        // One on the net comes only when the owner takes it.
        let on_the_net = with(|seen| {
            gap(seen, 2);
            seen.told.get_mut(UPDATE).unwrap()["components"][2]["available"] =
                json!({"revision": "bb", "version": null, "from": "net", "blocked": null});
        });
        assert_eq!(on_the_net[0].text, word("status.missing"));
        assert_eq!(one(with(|seen| seen.app = App::Missing)), "MowBite App");
        let both = with(|seen| {
            seen.app = App::Missing;
            gap(seen, 1);
            gap(seen, 2);
        });
        assert_eq!(one(both), "MowBite App, MowBite Planner");
    }

    #[test]
    fn an_update_that_runs_is_no_fault() {
        let newer = json!({"revision": "aa", "version": "1.5.0", "from": "net", "blocked": null});
        let lines = with(|seen| {
            let update = seen.told.get_mut(UPDATE).unwrap();
            update["phase"] = json!("switching");
            update["component"] = json!("app");
            update["components"][1]["available"] = newer.clone();
            seen.told.get_mut(BRIDGE).unwrap()["online"] = json!(false);
        });
        assert_eq!(problems(&lines), [(Tone::Warn, "status.updating")]);
        assert_eq!(lines[0].details, "MowBite App");
        let found = |blocked: Value| {
            let lines = with(|seen| {
                let app = &mut seen.told.get_mut(UPDATE).unwrap()["components"][1];
                app["available"] = newer.clone();
                app["available"]["blocked"] = blocked.clone();
            });
            assert_eq!(problems(&lines), []);
            let newer = lines
                .into_iter()
                .find(|line| line.text == word("status.newer"));
            newer.map(|line| line.details)
        };
        assert_eq!(found(Value::Null).as_deref(), Some("MowBite App 1.5.0"));
        assert_eq!(found(json!({"reason": "OS_TOO_OLD"})), None);
    }

    // With the login on the broker gives nobody more than the state of the login.
    #[test]
    fn with_the_login_on_the_app_still_tells() {
        let login = |app: fn() -> App| {
            with(|seen| {
                seen.app = app();
                seen.told = HashMap::from([(AUTH.to_owned(), json!({"state": "set"}))]);
            })
        };
        let lines = login(|| App::Version("1.5.0".into()));
        assert_eq!(problems(&lines), []);
        assert!(lines.iter().any(|l| l.text == word("status.login")));
        let lines = login(|| App::Silent);
        assert_eq!(problems(&lines), [(Tone::Bad, "status.app_silent")]);
    }

    #[test]
    fn a_mower_without_an_answer_and_an_address_with_another_device() {
        let at = |announced: Option<&str>| Candidate {
            name: "mowbite-ab12".into(),
            addr: "192.168.1.5".parse().unwrap(),
            port: 1883,
            announced: announced.map(str::to_owned),
        };
        let silent = Seen {
            app: App::Silent,
            told: HashMap::new(),
        };
        let found = report(&at(Some("tron")), &silent).unwrap();
        assert_eq!(problems(&found.lines), [(Tone::Bad, "status.silent")]);
        assert_eq!((found.link, found.address.as_str()), (None, "192.168.1.5"));
        assert_eq!(report(&at(None), &silent), None);
        // The host is gone, its last will is still there.
        let gone = with(|seen| {
            seen.told = HashMap::from([(HOST.to_owned(), json!({"schema": 1, "online": false}))]);
        });
        assert_eq!(problems(&gone), [(Tone::Bad, "status.silent")]);
        let found = report(&at(None), &healthy()).unwrap();
        assert_eq!(found.link.as_deref(), Some("http://192.168.1.5/"));
    }

    #[test]
    fn a_mower_with_two_addresses_is_shown_once_and_where_it_answers() {
        let at = |name: &str, addr: &str| Candidate {
            name: name.into(),
            addr: addr.parse().unwrap(),
            port: 1883,
            announced: Some("tron".into()),
        };
        let silent = || Seen {
            app: App::Silent,
            told: HashMap::new(),
        };
        let shown = |seen| {
            let shown = reports(seen).into_iter().map(|m| (m.name, m.address));
            shown.collect::<Vec<_>>()
        };
        let row = |name: &str, addr: &str| (name.to_owned(), addr.to_owned());
        let (one, two) = ("mowbite-ab12", "mowbite-cd34");
        let seen = vec![
            (silent(), at(one, "10.0.0.1")),
            (silent(), at(two, "192.168.1.6")),
            (healthy(), at(one, "192.168.1.5")),
            (healthy(), at(one, "192.168.1.7")),
        ];
        assert_eq!(
            shown(seen),
            [row(one, "192.168.1.5"), row(two, "192.168.1.6")]
        );
        let seen = vec![
            (silent(), at(one, "10.0.0.1")),
            (silent(), at(one, "192.168.1.5")),
        ];
        assert_eq!(shown(seen), [row(one, "10.0.0.1")]);
    }

    #[test]
    fn the_end_is_good_only_with_a_mower_and_without_a_fault() {
        let end = |lines: Vec<Vec<Line>>| Status {
            mowers: lines
                .into_iter()
                .map(|lines| Report {
                    name: "mowbite-ab12".into(),
                    address: "192.168.1.5".into(),
                    link: None,
                    lines,
                })
                .collect(),
            hints: Vec::new(),
        };
        let well = with(|_| {});
        let down = with(|seen| seen.told.get_mut(HOST).unwrap()["os"]["state"] = json!("down"));
        assert!(!end(vec![]).good());
        assert!(end(vec![well.clone()]).good());
        assert!(!end(vec![well, down.clone()]).good());
        let mut end = end(vec![down]);
        let text = end.text();
        assert!(text.starts_with("mowbite-ab12: 192.168.1.5\n  "), "{text}");
        end.mowers[0].name = "192.168.1.5".into();
        assert!(end.text().starts_with("192.168.1.5\n  "), "{}", end.text());
        for part in [
            text::word("frame.error"),
            word("status.down"),
            word("status.back"),
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    /// One answer for every request on a port of its own.
    fn page(answer: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        addr
    }

    #[test]
    fn the_app_by_its_version_file() {
        let app = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{\"owner\":\"mowbite-app\",\"version\":\"1.5.0\\n\"}";
        assert_eq!(app_at(page(app)).unwrap(), App::Version("1.5.0".into()));
        let none = "HTTP/1.1 503 Service Unavailable\r\nconnection: close\r\n\r\nnot installed";
        assert_eq!(app_at(page(none)).unwrap(), App::Missing);
        // A router or another device at an address the owner typed.
        for other in [
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n<html></html>",
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{\"version\":\"7.57\"}",
            "HTTP/1.1 302 Found\r\nlocation: /login\r\nconnection: close\r\n\r\n",
            "HTTP/1.1 404 Not Found\r\nconnection: close\r\n\r\n",
        ] {
            assert!(app_at(page(other)).is_err(), "{other}");
        }
    }

    #[test]
    fn the_mower_the_owner_means() {
        let folder = tempfile::tempdir().unwrap();
        let name = |name: &str| (vec![name.to_owned()], None);
        for typed in [
            "mowbite-ab12",
            " mowbite-ab12.local ",
            "http://mowbite-ab12.local/",
        ] {
            assert_eq!(
                places(typed, folder.path()),
                name("mowbite-ab12"),
                "{typed}"
            );
        }
        let address = Some("192.168.1.5".parse().unwrap());
        for typed in ["192.168.1.5", "http://192.168.1.5/"] {
            assert_eq!(places(typed, folder.path()), (vec![], address));
        }
        // Neither a folder nor a typo is asked of a name server.
        for typed in [
            "",
            "/home/me/MowBite-Backup",
            "D:\\MowBite-Backup",
            "my mower",
        ] {
            assert_eq!(places(typed, folder.path()), (vec![], None), "{typed}");
        }
        // Looking makes no sheet, and one that is there tells the name.
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
        let mine = cli::setup(folder.path()).unwrap().name;
        let typed = folder.path().to_str().unwrap();
        assert_eq!(places(typed, folder.path()), name(&mine));
    }

    #[test]
    fn every_code_has_a_text_and_every_text_a_code() {
        let (code, _) = include_str!("status.rs").split_once("const TEXTS").unwrap();
        testing::codes_match("status.", &[code], TEXTS);
    }

    #[test]
    fn the_preview_of_the_page_shows_these_texts() {
        let shown = testing::preview("\"Netz: sucht\"", "\"Verbinden\"");
        assert!(shown.len() > 20, "{}", shown.len());
        for (de, en) in shown {
            let known = TEXTS.iter().any(|t| (t.1, t.2) == (&de, &en));
            assert!(known, "{de}\n{en}");
        }
    }
}
