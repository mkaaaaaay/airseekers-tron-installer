//! The network part of the first start: the mower announces _mowbite._tcp over mDNS (avahi of the base system), the
//! installer asks mowbite-host on its broker to confirm the start (host.confirm_start). The broker has no login, so
//! nothing secret goes over it: the answer proves the mower with an HMAC of a fresh challenge under the install id
//! that only the pack and the sheet hold.

use crate::secret::Secret;
use crate::text::FirstStart;
use anyhow::{Context, Result, bail, ensure};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, SubscribeFilter};
use serde_json::{Value, json};
use sha2::Sha256;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

pub const SERVICE: &str = "_mowbite._tcp.local.";
const BROWSE: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(10);
/// An address that takes no connection within this is not asked: a search round stays short.
const REACH: Duration = Duration::from_secs(2);
const RESOLVE: Duration = Duration::from_secs(3);
const BROKER: u16 = 1883;
/// More than any message of the mower takes; the library stops at 10 KiB otherwise.
const MAX_MESSAGE: usize = 1 << 20;
/// The mower on its setup Wi-Fi (shared mode of NetworkManager), tried beside what the search finds.
pub const SETUP_ADDR: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 42, 0, 1));

/// Where a mower may be.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// The name it announces or was looked up by, else the address.
    pub name: String,
    pub addr: IpAddr,
    pub port: u16,
    /// It announces itself as a mower, here with its platform; at any other address anything may answer.
    pub announced: Option<String>,
}

/// The mowers that announce themselves within wait, one row per IPv4 address.
async fn find(wait: Duration) -> Result<Vec<Candidate>> {
    let daemon = mdns_sd::ServiceDaemon::new()?;
    let events = daemon.browse(SERVICE)?;
    let mut found = Vec::new();
    let until = tokio::time::Instant::now() + wait;
    while let Ok(Ok(event)) = tokio::time::timeout_at(until, events.recv_async()).await {
        if let mdns_sd::ServiceEvent::ServiceResolved(info) = event {
            let host = info.get_hostname().trim_end_matches('.');
            let platform = info.get_property_val_str("platform").unwrap_or_default();
            for addr in info.get_addresses_v4() {
                found.push(Candidate {
                    name: host.strip_suffix(".local").unwrap_or(host).to_owned(),
                    addr: IpAddr::V4(*addr),
                    port: info.get_port(),
                    announced: Some(platform.to_owned()),
                });
            }
        }
    }
    let _ = daemon.shutdown();
    Ok(found)
}

/// HMAC-SHA256 (RFC 2104) in hex.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(message);
    crate::store::hex(&mac.finalize().into_bytes())
}

/// Ok(None) for {"trial": false} with the expected proof; Ok(Some(why)) for a refusal the owner can wait out or an
/// answer from another device; Err for a malformed answer.
pub fn judge(answer: &Value, proof: &str) -> Result<Option<String>> {
    if let Some(result) = answer.get("result") {
        return match result.get("trial") {
            Some(Value::Bool(false)) if result.get("proof").and_then(Value::as_str) == Some(proof) => Ok(None),
            Some(Value::Bool(false)) => Ok(Some(
                "an answer without the proof of this mower (another device, or a system not written from here)"
                    .into(),
            )),
            _ => bail!("unexpected answer of host.confirm_start: {result}"),
        };
    }
    let Some(error) = answer.get("error") else {
        bail!("an answer without result or error");
    };
    let data = error.get("data").unwrap_or(&Value::Null);
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    let message = data
        .get("message")
        .or_else(|| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Some(format!("{reason}: {message}")))
}

/// What a mower tells of its kernel in host.confirm_start, proven under the install id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernelSeen {
    pub release: String,
    /// The MowBite kernel runs, not the vendor's.
    pub own: bool,
    /// Checks the mower does not report ok, and the watchdog when it reports none.
    pub failed: Vec<String>,
    /// Every check the mower reports.
    pub checked: Vec<String>,
}

impl KernelSeen {
    /// Counts each of `checks` the mower did not report as failed: a host that leaves one out did not see it.
    pub fn require(&mut self, checks: &[&str]) {
        for name in checks {
            if !self.checked.iter().any(|c| c == name) && !self.failed.iter().any(|f| f == name) {
                self.failed.push((*name).to_owned());
            }
        }
        self.failed.sort();
    }

    /// The kernel of `release` runs with all checks passed.
    pub fn passed(&self, release: Option<&str>) -> bool {
        self.own && self.failed.is_empty() && release == Some(self.release.as_str())
    }
}

/// JSON with the keys of every object sorted and no spaces, as the mower proves it; ASCII only, so both sides
/// write every character the same way.
fn canonical(v: &Value) -> Result<String> {
    Ok(match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut parts = Vec::new();
            for k in keys {
                parts.push(format!(
                    "{}:{}",
                    serde_json::to_string(k)?,
                    canonical(&map[k])?
                ));
            }
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Result<Vec<String>> = items.iter().map(canonical).collect();
            format!("[{}]", parts?.join(","))
        }
        other => serde_json::to_string(other)?,
    })
    .and_then(|text: String| {
        ensure!(
            text.is_ascii(),
            "the kernel report has characters outside ASCII"
        );
        Ok(text)
    })
}

/// The kernel report of a confirm_start answer that judge() accepted: kernel_proof is the HMAC under the install
/// id of the challenge, ":" and the canonical JSON of {kernel, checks}, so nobody can swap the report beside a
/// genuine proof.
pub fn judge_kernel(answer: &Value, key: &[u8], challenge: &str) -> Result<KernelSeen> {
    let result = answer.get("result").context("no result")?;
    let kernel = result.get("kernel").context("the mower tells no kernel")?;
    let checks = result.get("checks").context("the mower tells no checks")?;
    let report = canonical(&json!({"kernel": kernel, "checks": checks}))?;
    let want = hmac_sha256(key, format!("{challenge}:{report}").as_bytes());
    ensure!(
        result.get("kernel_proof").and_then(Value::as_str) == Some(want.as_str()),
        "the kernel report is not proven by this mower"
    );
    let release = kernel
        .get("release")
        .and_then(Value::as_str)
        .context("kernel without release")?
        .to_owned();
    let own = match kernel.get("kind").and_then(Value::as_str) {
        Some("mowbite") => true,
        Some("vendor") => false,
        other => bail!("kernel kind {other:?}"),
    };
    let checks = checks.as_object().context("checks is no object")?;
    // Only "ok" passes: another word, or a value that is no text, is a check that did not pass.
    let failed = checks
        .iter()
        .filter(|(_, v)| v.as_str() != Some("ok"))
        .map(|(k, _)| k.clone())
        .collect();
    let mut seen = KernelSeen {
        release,
        own,
        failed,
        checked: checks.keys().cloned().collect(),
    };
    seen.require(&["watchdog"]);
    Ok(seen)
}

/// Ok(None) when the mower took the call, Ok(Some(reason: message)) when it refused it.
pub fn judge_request(answer: &Value) -> Result<Option<String>> {
    if answer.get("result").is_some() {
        return Ok(None);
    }
    let Some(error) = answer.get("error") else {
        bail!("an answer without result or error");
    };
    let data = error.get("data").unwrap_or(&Value::Null);
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    let message = data
        .get("message")
        .or_else(|| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(Some(format!("{reason}: {message}")))
}

/// One JSON-RPC call on the broker at addr; the host answers on rpc/response with the id of the request.
pub async fn call(addr: IpAddr, port: u16, method: &str, params: Value) -> Result<Value> {
    let id = format!("installer-{:016x}", rand_id());
    let mut options = MqttOptions::new(id.clone(), addr.to_string(), port);
    options.set_keep_alive(Duration::from_secs(15));
    let (client, mut events) = AsyncClient::new(options, 10);
    let work = async {
        let mut sent = false;
        loop {
            match events.poll().await.context("broker of the mower")? {
                Event::Incoming(Packet::ConnAck(_)) => {
                    client.subscribe("rpc/response", QoS::AtLeastOnce).await?
                }
                Event::Incoming(Packet::SubAck(_)) if !sent => {
                    let request =
                        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
                    client
                        .publish("rpc/request", QoS::AtLeastOnce, false, request.to_string())
                        .await?;
                    sent = true;
                }
                Event::Incoming(Packet::Publish(p)) if p.topic == "rpc/response" => {
                    if let Ok(answer) = serde_json::from_slice::<Value>(&p.payload)
                        && answer.get("id").and_then(Value::as_str) == Some(id.as_str())
                    {
                        return Ok(answer);
                    }
                }
                _ => {}
            }
        }
    };
    let answer = tokio::time::timeout(ANSWER, work)
        .await
        .unwrap_or_else(|_| bail!("no answer within 10 s"));
    let _ = client.disconnect().await;
    answer
}

/// The retained messages of topics that the broker at addr gives anyone, as JSON; one it keeps back is left out.
pub async fn retained(addr: IpAddr, port: u16, topics: &[&str]) -> Result<HashMap<String, Value>> {
    let id = format!("installer-{:016x}", rand_id());
    let mut options = MqttOptions::new(id, addr.to_string(), port);
    options.set_max_packet_size(MAX_MESSAGE, MAX_MESSAGE);
    let (client, mut events) = AsyncClient::new(options, 10);
    let work = async {
        let mut told = HashMap::new();
        let mut answers = 0;
        loop {
            match events.poll().await.context("broker of the mower")? {
                Event::Incoming(Packet::ConnAck(_)) => {
                    let all = topics
                        .iter()
                        .map(|t| SubscribeFilter::new((*t).to_owned(), QoS::AtMostOnce));
                    client.subscribe_many(all).await?;
                    // The broker sends what the first one brings before it answers the second.
                    client.subscribe(topics[0], QoS::AtMostOnce).await?;
                }
                Event::Incoming(Packet::SubAck(_)) => {
                    answers += 1;
                    if answers == 2 {
                        return Ok(told);
                    }
                }
                Event::Incoming(Packet::Publish(p)) => {
                    if let Ok(message) = serde_json::from_slice(&p.payload) {
                        told.insert(p.topic, message);
                    }
                }
                _ => {}
            }
        }
    };
    tokio::time::timeout(ANSWER, work)
        .await
        .unwrap_or_else(|_| bail!("no answer within 10 s"))
}

/// The Wi-Fi this PC is on, as the system tells it (NetworkManager, on Windows netsh); None on a cable or when it
/// does not tell. The page starts from it, the owner may type another one.
pub fn current_wifi() -> Option<String> {
    let asked = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        String::from_utf8(out.stdout).ok()
    };
    if cfg!(windows) {
        wifi_of_netsh(&asked("netsh", &["wlan", "show", "interfaces"])?)
    } else {
        wifi_of_nmcli(&asked(
            "nmcli",
            &[
                "-t",
                "-f",
                "ACTIVE,SSID",
                "device",
                "wifi",
                "list",
                "--rescan",
                "no",
            ],
        )?)
    }
}

/// The active row of "ACTIVE,SSID" in the terse form of nmcli, where a colon in a name comes escaped.
fn wifi_of_nmcli(out: &str) -> Option<String> {
    out.lines()
        .find_map(|line| line.strip_prefix("yes:"))
        .map(|name| name.replace("\\:", ":").replace("\\\\", "\\"))
        .filter(|name| !name.is_empty())
}

/// The SSID row of a connected interface. netsh writes in the code page of the console, so only a plain ASCII name
/// is taken as it stands.
fn wifi_of_netsh(out: &str) -> Option<String> {
    out.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.trim() == "SSID")
        .map(|(_, name)| name.trim().to_owned())
        .filter(|name| !name.is_empty() && name.is_ascii())
}

fn rand_id() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    (t as u64) ^ u64::from(std::process::id()).rotate_left(32)
}

/// IPv4 addresses the resolver of the system has for name: its own mDNS or the name the router keeps for the mower
/// find it where the browse above is blocked (a firewall on this PC).
async fn resolve(name: String) -> Vec<IpAddr> {
    let lookup = tokio::task::spawn_blocking(move || {
        (name.as_str(), BROKER)
            .to_socket_addrs()
            .map(|found| found.map(|a| a.ip()).filter(IpAddr::is_ipv4).collect())
            .unwrap_or_default()
    });
    match tokio::time::timeout(RESOLVE, lookup).await {
        Ok(Ok(found)) => found,
        _ => Vec::new(),
    }
}

/// Whether addr takes a connection at all, so a silent address costs REACH and not ANSWER.
pub async fn reachable(addr: IpAddr, port: u16) -> bool {
    let probe = tokio::net::TcpStream::connect(SocketAddr::new(addr, port));
    matches!(tokio::time::timeout(REACH, probe).await, Ok(Ok(_)))
}

/// Where mowers may be: announced, known to the resolver of the system under one of names, at one of addresses, and on
/// their setup Wi-Fi. An address may come more than once.
pub async fn candidates(names: &[String], addresses: &[IpAddr]) -> Result<Vec<Candidate>> {
    let resolved = async {
        let mut out = Vec::new();
        for name in names {
            let (local, plain) =
                tokio::join!(resolve(format!("{name}.local")), resolve(name.clone()));
            out.extend(local.into_iter().chain(plain).map(|a| (name.clone(), a)));
        }
        out
    };
    let (announced, resolved) = tokio::join!(find(BROWSE), resolved);
    let given = addresses
        .iter()
        .chain([&SETUP_ADDR])
        .map(|a| (a.to_string(), *a));
    let mut out = announced?;
    out.extend(
        resolved
            .into_iter()
            .chain(given)
            .map(|(name, addr)| Candidate {
                name,
                addr,
                port: BROKER,
                announced: None,
            }),
    );
    Ok(out)
}

/// Finds the mower by its name (from the pack) and confirms its start; remembers the address that answered and
/// looks again once it does not. Whatever answers has to prove the install id, so a wrong address does no harm.
pub struct Confirm {
    name: RefCell<String>,
    install_id: RefCell<Secret<String>>,
    at: RefCell<Vec<(IpAddr, u16)>>,
    given: Cell<Option<IpAddr>>,
    reached: Cell<Option<IpAddr>>,
}

impl Confirm {
    pub fn new(name: &str, install_id: Secret<String>) -> Self {
        Confirm {
            name: RefCell::new(name.to_owned()),
            install_id: RefCell::new(install_id),
            at: RefCell::new(Vec::new()),
            given: Cell::new(None),
            reached: Cell::new(None),
        }
    }

    /// Another mower to look for: a check that goes on to install learns name and id only then.
    pub fn aim(&self, name: &str, install_id: Secret<String>) {
        *self.name.borrow_mut() = name.to_owned();
        *self.install_id.borrow_mut() = install_id;
        self.at.borrow_mut().clear();
    }

    async fn ask(&self, addr: IpAddr, port: u16) -> Result<Option<String>> {
        Ok(self.ask_kernel(addr, port).await?.err())
    }

    /// confirm_start; with the proof right, the kernel report as far as it is proven too.
    async fn ask_kernel(
        &self,
        addr: IpAddr,
        port: u16,
    ) -> Result<std::result::Result<Result<KernelSeen>, String>> {
        let challenge = crate::secret::random_hex(32)?;
        let key = self.install_id.borrow().expose().as_bytes().to_vec();
        let proof = hmac_sha256(&key, challenge.as_bytes());
        let answer = call(
            addr,
            port,
            "host.confirm_start",
            json!({"challenge": challenge}),
        )
        .await?;
        Ok(match judge(&answer, &proof)? {
            Some(why) => Err(why),
            None => Ok(judge_kernel(&answer, &key, &challenge)),
        })
    }

    /// Where the mower may be; what announces itself under another name is another one.
    async fn candidates(&self) -> Result<Vec<(IpAddr, u16)>> {
        let name = self.name.borrow().clone();
        let mut out: Vec<(IpAddr, u16)> =
            candidates(std::slice::from_ref(&name), self.given.get().as_slice())
                .await?
                .into_iter()
                .filter(|c| c.announced.is_none() || c.name.eq_ignore_ascii_case(&name))
                .map(|c| (c.addr, c.port))
                .collect();
        let mut seen = std::collections::HashSet::new();
        out.retain(|c| seen.insert(*c));
        Ok(out)
    }

    /// The candidates asked in turn; the known address first when there is one.
    async fn ask_each<T, F, Fut>(&self, ask: F) -> Result<Asked<T>>
    where
        F: Fn(IpAddr, u16) -> Fut,
        Fut: std::future::Future<Output = Result<std::result::Result<T, String>>>,
    {
        if self.at.borrow().is_empty() {
            let found = self.candidates().await?;
            *self.at.borrow_mut() = found;
        }
        let candidates = self.at.borrow().clone();
        let last = format!("{} not seen on the network yet", self.name.borrow());
        let ask = &ask;
        Ok(ask_each(candidates, last, |addr, port| async move {
            if !reachable(addr, port).await {
                return None;
            }
            Some(ask(addr, port).await)
        })
        .await)
    }

    /// Only a proven answer keeps its address for the next questions; a refusal is shown with its address, and all
    /// candidates are looked for again.
    fn settle<T>(&self, asked: Asked<T>) -> std::result::Result<T, String> {
        match asked {
            Asked::Proven(at, answer) => {
                *self.at.borrow_mut() = vec![at];
                self.reached.set(Some(at.0));
                Ok(answer)
            }
            Asked::Refused(addr, why) => {
                self.at.borrow_mut().clear();
                self.reached.set(Some(addr));
                Err(why)
            }
            Asked::Nothing(last) => {
                self.at.borrow_mut().clear();
                self.reached.set(None);
                Err(last)
            }
        }
    }
}

/// What the candidates answered: the first with the proof of this mower, else the first refusal or wrong proof (shown,
/// but not taken for the mower), else why none answered.
#[derive(Debug, PartialEq)]
enum Asked<T> {
    Proven((IpAddr, u16), T),
    Refused(IpAddr, String),
    Nothing(String),
}

/// Asks each candidate that takes a connection in turn, until one answers with its proof.
async fn ask_each<T, F, Fut>(
    candidates: Vec<(IpAddr, u16)>,
    mut last: String,
    mut ask: F,
) -> Asked<T>
where
    F: FnMut(IpAddr, u16) -> Fut,
    Fut: std::future::Future<Output = Option<Result<std::result::Result<T, String>>>>,
{
    let mut refused = None;
    for (addr, port) in candidates {
        match ask(addr, port).await {
            None => {}
            Some(Ok(Ok(answer))) => return Asked::Proven((addr, port), answer),
            Some(Ok(Err(why))) => {
                refused.get_or_insert((addr, why));
            }
            Some(Err(e)) => last = format!("{addr}: {e:#}"),
        }
    }
    match refused {
        Some((addr, why)) => Asked::Refused(addr, why),
        None => Asked::Nothing(last),
    }
}

impl FirstStart for Confirm {
    async fn confirm(&self) -> Result<Option<String>> {
        let asked = self
            .ask_each(|addr, port| async move {
                Ok(match self.ask(addr, port).await? {
                    None => Ok(()),
                    Some(why) => Err(why),
                })
            })
            .await?;
        Ok(self.settle(asked).err())
    }

    fn reached(&self) -> Option<IpAddr> {
        self.reached.get()
    }

    fn also_at(&self, addr: IpAddr) {
        self.given.set(Some(addr));
        self.at.borrow_mut().clear();
    }

    async fn kernel(&self) -> Result<std::result::Result<KernelSeen, String>> {
        let asked = self
            .ask_each(|addr, port| self.ask_kernel(addr, port))
            .await?;
        Ok(self
            .settle(asked)
            .and_then(|seen| seen.map_err(|e| format!("{e:#}"))))
    }

    async fn request(&self, method: &str, params: Value) -> Result<Option<String>> {
        let (addr, port) = *self
            .at
            .borrow()
            .first()
            .context("the mower was not reached on the network")?;
        judge_request(&call(addr, port, method, params).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_of_host_confirm_start() {
        assert_eq!(
            judge(
                &json!({"id": "1", "result": {"trial": false, "proof": "ab"}}),
                "ab"
            )
            .unwrap(),
            None
        );
        // Another device on the network knows the name, not the install id.
        for result in [
            json!({"trial": false}),
            json!({"trial": false, "proof": "cd"}),
        ] {
            assert!(judge(&json!({"result": result}), "ab").unwrap().is_some());
        }
        let refused = json!({"error": {"code": -32600, "message": "x",
            "data": {"event": "UPDATE_REFUSED", "reason": "START_NOT_OK", "message": "no WLAN connection"}}});
        assert_eq!(
            judge(&refused, "ab").unwrap().unwrap(),
            "START_NOT_OK: no WLAN connection"
        );
        assert!(judge(&json!({"result": {"trial": true}}), "ab").is_err());
        assert!(judge(&json!({"id": "1"}), "ab").is_err());
    }

    #[test]
    fn the_wifi_of_this_pc() {
        assert_eq!(
            wifi_of_nmcli("no:Nachbar\nyes:Heim\\: oben\nno:Gast\n").as_deref(),
            Some("Heim: oben")
        );
        assert_eq!(wifi_of_nmcli("no:Nachbar\n"), None);
        assert_eq!(wifi_of_nmcli(""), None);
        let netsh = "\r\n    Name                   : WLAN\r\n    Status                 : Verbunden\r\n    \
                     SSID                   : Heim 5\r\n    BSSID                  : 12:34:56:78:9a:bc\r\n";
        assert_eq!(wifi_of_netsh(netsh).as_deref(), Some("Heim 5"));
        assert_eq!(wifi_of_netsh("    Status : getrennt\r\n"), None);
        assert_eq!(wifi_of_netsh("    SSID : Caf\u{e9}\r\n"), None);
    }

    #[test]
    fn hmac_of_rfc_4231() {
        assert_eq!(
            hmac_sha256(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    /// The broker of a mower in short: takes one client, answers its two subscriptions and sends the retained
    /// messages in between.
    fn broker(retained: Vec<(&'static str, String)>) -> u16 {
        use std::io::{Read, Write};
        fn packet(stream: &mut std::net::TcpStream) -> Vec<u8> {
            let mut head = [0; 2];
            stream.read_exact(&mut head).unwrap();
            // Every packet of the client is shorter than 128 bytes, so its length takes one.
            let mut body = vec![0; usize::from(head[1])];
            stream.read_exact(&mut body).unwrap();
            body
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            packet(&mut stream);
            stream.write_all(&[0x20, 2, 0, 0]).unwrap();
            let first = packet(&mut stream);
            // Not given to anyone, as with the login on: the code for a refused topic.
            stream
                .write_all(&[0x90, 4, first[0], first[1], 0, 0x80])
                .unwrap();
            for (topic, message) in retained {
                let mut out = (topic.len() as u16).to_be_bytes().to_vec();
                out.extend([topic.as_bytes(), message.as_bytes()].concat());
                let mut length = out.len();
                let mut head = vec![0x31];
                while length > 127 {
                    head.push((length % 128) as u8 | 0x80);
                    length /= 128;
                }
                head.push(length as u8);
                stream.write_all(&[head, out].concat()).unwrap();
            }
            let second = packet(&mut stream);
            stream
                .write_all(&[0x90, 3, second[0], second[1], 0])
                .unwrap();
            let _ = stream.read(&mut [0; 16]);
        });
        port
    }

    // The status of the updater is longer than the library takes by itself, and the wait ends with the last message.
    #[tokio::test]
    async fn the_retained_messages_of_a_broker() {
        let long = json!({"notes": "x".repeat(30_000)});
        let port = broker(vec![
            ("a/status", long.to_string()),
            ("a/text", "no JSON".into()),
        ]);
        let start = std::time::Instant::now();
        let home = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let told = retained(home, port, &["a/status", "a/kept"]).await.unwrap();
        assert_eq!(told, HashMap::from([("a/status".to_owned(), long)]));
        assert!(start.elapsed() < ANSWER / 2);
    }

    // A device with a wrong proof is shown, but the next candidate is asked and the mower found there.
    #[tokio::test]
    async fn a_candidate_with_a_wrong_proof_is_not_taken_for_the_mower() {
        let other: IpAddr = "192.168.1.20".parse().unwrap();
        let mower: IpAddr = "192.168.1.21".parse().unwrap();
        let none: IpAddr = "192.168.1.22".parse().unwrap();
        let asked = ask_each(
            vec![(none, 1883), (other, 1883), (mower, 1883)],
            "not seen".into(),
            |addr, _| async move {
                if addr == none {
                    None
                } else if addr == other {
                    Some(Ok(Err("an answer without the proof of this mower".into())))
                } else {
                    Some(Ok(Ok(())))
                }
            },
        )
        .await;
        assert_eq!(asked, Asked::Proven((mower, 1883), ()));
        let asked = ask_each(
            vec![(other, 1883), (mower, 1883)],
            "not seen".into(),
            |addr, _| async move {
                if addr == other {
                    Some(Ok(Err::<(), _>("BUSY: writing".into())))
                } else {
                    Some(Err(anyhow::anyhow!("timeout")))
                }
            },
        )
        .await;
        assert_eq!(asked, Asked::Refused(other, "BUSY: writing".into()));
        let asked =
            ask_each::<(), _, _>(vec![(none, 1883)], "not seen".into(), |_, _| async { None })
                .await;
        assert_eq!(asked, Asked::Nothing("not seen".into()));
    }

    /// The proof as the mower makes it: json.dumps(sort_keys=True, separators=(",", ":")).
    #[test]
    fn the_kernel_report_counts_only_with_its_proof() {
        let key = b"0123456789abcdef0123456789abcdef";
        let mut answer = json!({"id": "1", "result": {
            "trial": false,
            "proof": "ab",
            "kernel": {"release": "6.12.69-10-mowbite", "kind": "mowbite"},
            "checks": {"wlan": "ok", "mcu": "ok", "cameras": "ok", "npu": "unknown", "modem": "missing",
                       "watchdog": "ok"},
            "kernel_proof": "71dae8b1f2470e4fd4d2d7dff1848b5cee1340ab2fb688689d67257bf746ff7d",
        }});
        let seen = judge_kernel(&answer, key, "c1").unwrap();
        assert_eq!(seen.release, "6.12.69-10-mowbite");
        assert!(seen.own);
        assert_eq!(seen.failed, ["modem", "npu"]);
        assert!(!seen.passed(Some("6.12.69-10-mowbite")));
        let mut fine = seen.clone();
        fine.failed.clear();
        assert!(fine.passed(Some("6.12.69-10-mowbite")));
        assert!(!fine.passed(Some("6.12.69-11-mowbite")));
        assert!(!fine.passed(None));
        // Another challenge, or a report changed beside the proof, is refused.
        assert!(judge_kernel(&answer, key, "c2").is_err());
        answer["result"]["checks"]["modem"] = json!("ok");
        assert!(judge_kernel(&answer, key, "c1").is_err());
        // A watchdog that is not ok fails the trial, even as unknown.
        let checks = json!({"wlan": "ok", "watchdog": "unknown"});
        let kernel = json!({"release": "5.10.209", "kind": "vendor"});
        let report = canonical(&json!({"kernel": kernel, "checks": checks})).unwrap();
        let answer = json!({"result": {"kernel": kernel, "checks": checks,
            "kernel_proof": hmac_sha256(key, format!("c1:{report}").as_bytes())}});
        let seen = judge_kernel(&answer, key, "c1").unwrap();
        assert!(!seen.own);
        assert_eq!(seen.failed, ["watchdog"]);
        // A word other than ok, a value that is no text and a check left out all fail the trial.
        let proven = |checks: Value| {
            let kernel = json!({"release": "6.12.69-10-mowbite", "kind": "mowbite"});
            let report = canonical(&json!({"kernel": kernel, "checks": checks})).unwrap();
            let answer = json!({"result": {"kernel": kernel, "checks": checks,
                "kernel_proof": hmac_sha256(key, format!("c1:{report}").as_bytes())}});
            judge_kernel(&answer, key, "c1").unwrap()
        };
        let seen = proven(json!({"mcu": "error", "cameras": 1, "wlan": "ok", "watchdog": "ok"}));
        assert_eq!(seen.failed, ["cameras", "mcu"]);
        assert!(!seen.passed(Some("6.12.69-10-mowbite")));
        let mut seen = proven(json!({"wlan": "ok", "watchdog": "ok"}));
        assert!(seen.passed(Some("6.12.69-10-mowbite")));
        seen.require(&["mcu", "wlan"]);
        assert_eq!(seen.failed, ["mcu"]);
        assert!(!seen.passed(Some("6.12.69-10-mowbite")));
        assert_eq!(proven(json!({})).failed, ["watchdog"]);
        assert!(canonical(&json!({"release": "ä"})).is_err());
    }
}
