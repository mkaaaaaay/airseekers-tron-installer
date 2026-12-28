//! The release files from the release repo, chosen by its signed index.json (mowbite-index): the newest stable OS for
//! the platform, or the newest preview while there is no stable one, the planner and app its bundle.json names as
//! bundled, the planner only when the index has it (the OS bundle brings it along), and the highest base system of
//! its channel it fits. The index only chooses and bounds; each file is checked against its own signature afterwards,
//! as from a release folder.

use crate::mower::{Channel, Progress, Tables};
use crate::release;
use crate::sign::{Signers, signature};
use crate::tron::identity::firmware_number;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig};

pub const RELEASES: &str = "https://github.com/mkaaaaaay/mowbite-releases/releases/download/";
/// Where the newest installer is: GitHub leads from here to the page of its release.
pub const INSTALLER: &str =
    "https://github.com/mkaaaaaay/airseekers-tron-installer/releases/latest";
/// The release the index lies in, and its name there and in the release folder.
const INDEX_RELEASE: &str = "index";
pub const INDEX: &str = "index.json";
const SCHEMA: u64 = 1;
const MAX_INDEX: u64 = 256 << 10;
const MAX_SIG: u64 = 64 << 10;
const MAX_SIDECAR: u64 = 1 << 20;
const MAX_LOADER: u64 = 4 << 20;
const MAX_BUNDLE: u64 = 512 << 20;
const MAX_IMAGE: u64 = 4 << 30;
/// How long the question for a newer installer may take; the text mode waits for it.
const ANSWER: Duration = Duration::from_secs(5);

/// Where the files come from: a path below RELEASES, at most max bytes into out.
pub trait Source {
    fn get(&self, path: &str, max: u64, out: &mut dyn Write, progress: &dyn Progress)
    -> Result<()>;
}

pub struct Https {
    /// With the root certificates built into the installer.
    built_in: ureq::Agent,
    /// With those this PC trusts: a virus scanner or company network that reads the connection shows one of its own.
    of_the_pc: ureq::Agent,
    /// Once only those of the PC did, no request tries the others any more.
    needs_the_pc: Cell<bool>,
}

impl Https {
    pub fn new() -> Self {
        Self::trusting(RootCerts::PlatformVerifier)
    }

    fn trusting(pc: RootCerts) -> Self {
        let agent = |roots| -> ureq::Agent {
            ureq::Agent::config_builder()
                .https_only(true)
                .tls_config(TlsConfig::builder().root_certs(roots).build())
                .user_agent(concat!("mowbite-installer/", env!("CARGO_PKG_VERSION")))
                .timeout_connect(Some(Duration::from_secs(30)))
                .timeout_recv_response(Some(Duration::from_secs(60)))
                .timeout_per_read(Some(Duration::from_secs(60)))
                .build()
                .into()
        };
        Https {
            built_in: agent(RootCerts::WebPki),
            of_the_pc: agent(pc),
            needs_the_pc: Cell::new(false),
        }
    }

    /// Asks with the built-in roots, and where they refuse the certificate with those of the PC. What is downloaded
    /// is checked by its own signature either way.
    fn ask<T>(
        &self,
        call: impl Fn(&ureq::Agent) -> Result<T, ureq::Error>,
    ) -> Result<T, ureq::Error> {
        if self.needs_the_pc.get() {
            return call(&self.of_the_pc);
        }
        match call(&self.built_in) {
            Err(refused) if untrusted(&refused) => {
                let answer = call(&self.of_the_pc);
                self.needs_the_pc.set(answer.is_ok());
                answer
            }
            answer => answer,
        }
    }

    /// The version of the newest installer when it is newer than this one; None also without an answer.
    pub fn newer_installer(&self) -> Option<String> {
        let answer = self.ask(|agent| {
            let request = agent.get(INSTALLER).config();
            let request = request.max_redirects(0).timeout_global(Some(ANSWER));
            request.build().call()
        });
        let answer = answer.ok()?;
        let page = answer.headers().get("location")?.to_str().ok()?;
        newer(page, env!("CARGO_PKG_VERSION"))
    }
}

/// Whether the certificate of the other side was refused, also because this PC has none to check it with.
fn untrusted(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Rustls(_) => true,
        ureq::Error::Io(io) => matches!(
            io.get_ref().and_then(|e| e.downcast_ref()),
            Some(rustls::Error::InvalidCertificate(_))
        ),
        _ => false,
    }
}

/// Code of the text for a download that failed.
pub fn failed(error: &anyhow::Error) -> &'static str {
    if error.downcast_ref().is_some_and(untrusted) {
        "frame.download_untrusted"
    } else {
        "frame.download_failed"
    }
}

/// The version of the release at page when it is newer than own.
fn newer(page: &str, own: &str) -> Option<String> {
    let (_, version) = page.rsplit_once("/releases/tag/v")?;
    (firmware_number(version)? > firmware_number(own)?).then(|| version.to_owned())
}

impl Default for Https {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for Https {
    fn get(
        &self,
        path: &str,
        max: u64,
        out: &mut dyn Write,
        progress: &dyn Progress,
    ) -> Result<()> {
        let url = format!("{RELEASES}{path}");
        let response = self
            .ask(|agent| agent.get(&url).call())
            .with_context(|| url.clone())?;
        let total = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        if let Some(total) = total {
            ensure!(total <= max, "{url} has {total} bytes, more than {max}");
        }
        let mut reader = response.into_body().into_with_config().limit(max).reader();
        copy(&mut reader, out, total, progress).with_context(|| url.clone())
    }
}

fn copy(
    from: &mut dyn Read,
    out: &mut dyn Write,
    total: Option<u64>,
    progress: &dyn Progress,
) -> Result<()> {
    let mut buf = vec![0u8; 1 << 16];
    let mut done = 0u64;
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        out.write_all(&buf[..n])?;
        done += n as u64;
        if let Some(total) = total.filter(|&t| t > MAX_SIDECAR) {
            progress.bytes(done, total);
        }
    }
}

#[derive(Deserialize)]
pub struct Index {
    schema: u64,
    bundles: Vec<Entry>,
}

impl Index {
    /// The index at path, once the signature beside it is checked.
    pub fn read(path: &Path, signers: &Signers) -> Result<Self> {
        let data = std::fs::read(path).with_context(|| path.display().to_string())?;
        signers
            .verify(&data, &signature(path)?, "mowbite-index")
            .context(INDEX)?;
        let index: Index = serde_json::from_slice(&data).context(INDEX)?;
        ensure!(
            index.schema == SCHEMA,
            "index.json is not of schema {SCHEMA}"
        );
        Ok(index)
    }

    /// The channel of the OS bundle with this sha256.
    pub fn channel_of(&self, sha256: &str) -> Option<Channel> {
        self.bundles
            .iter()
            .find(|e| e.component == "os" && e.sha256 == sha256)?
            .channel
    }
}

/// A channel this program does not know reads as none, as at the mower.
fn known_channel<'de, D: Deserializer<'de>>(
    from: D,
) -> std::result::Result<Option<Channel>, D::Error> {
    Ok(Channel::deserialize(serde_json::Value::deserialize(from)?).ok())
}

#[derive(Clone, Debug, Deserialize)]
struct Entry {
    component: String,
    revision: String,
    serial: u64,
    size: u64,
    sha256: String,
    file: String,
    url: String,
    #[serde(default)]
    platforms: Vec<String>,
    /// Of a base system: its number.
    #[serde(default)]
    base: Option<u32>,
    #[serde(default, deserialize_with = "known_channel")]
    channel: Option<Channel>,
}

impl Entry {
    /// The release folder below RELEASES the file lies in.
    fn release(&self) -> Result<&str> {
        let (release, file) = self
            .url
            .split_once('/')
            .with_context(|| format!("index.json: {} is no release/file", self.url))?;
        ensure!(
            plain(release) && file == self.file && plain(file),
            "index.json: {} is no release/{}",
            self.url,
            self.file
        );
        Ok(release)
    }
}

/// A name that stays in its folder.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// What the OS bundle needs beside itself, from its bundle.json.
#[derive(Default, Deserialize)]
pub struct Needs {
    pub base: Option<u32>,
    #[serde(default)]
    bundled: std::collections::BTreeMap<String, Bundled>,
}

impl Needs {
    /// Whether the OS bundle has a component of its own of this name.
    pub fn brings(&self, component: &str) -> bool {
        self.bundled.contains_key(component)
    }
}

#[derive(Deserialize)]
struct Bundled {
    revision: String,
}

/// New files land here below the release folder; they replace the set before only once all of them are there.
const NEXT: &str = ".next";

/// The files of one release for platform into folder; files of an earlier download that are no longer chosen go.
/// Until the whole set is there, the set before stays as it was.
pub fn fetch(
    source: &dyn Source,
    signers: &Signers,
    platform: &str,
    folder: &Path,
    progress: &dyn Progress,
) -> Result<()> {
    let next = folder.join(NEXT);
    if next.exists() {
        std::fs::remove_dir_all(&next).with_context(|| next.display().to_string())?;
    }
    std::fs::create_dir_all(&next).with_context(|| next.display().to_string())?;
    let result = fetch_set(source, signers, platform, folder, progress);
    let _ = std::fs::remove_dir_all(&next);
    result
}

fn fetch_set(
    source: &dyn Source,
    signers: &Signers,
    platform: &str,
    folder: &Path,
    progress: &dyn Progress,
) -> Result<()> {
    progress.step("release.download");
    let mut kept = Vec::new();
    // The index stays beside the files it chose: it tells their channel.
    let index = file(
        source,
        folder,
        INDEX_RELEASE,
        INDEX,
        MAX_INDEX,
        None,
        progress,
        &mut kept,
    )?;
    signed(source, folder, INDEX_RELEASE, INDEX, progress, &mut kept)?;
    let index = Index::read(&index, signers)?;

    let os = index
        .bundles
        .iter()
        .filter(|e| e.component == "os" && e.platforms.iter().any(|p| p == platform))
        .filter(|e| e.channel.is_some())
        .max_by_key(|e| (e.channel, e.serial))
        .with_context(|| format!("index.json names no MowBite OS for {platform}"))?;
    let os_path = bundle(source, folder, os, progress, &mut kept)?;
    let needs = needs(&os_path)?;
    for component in ["planner", "app"] {
        let revision = &needs
            .bundled
            .get(component)
            .with_context(|| format!("the OS bundle {} names no {component}", os.revision))?
            .revision;
        let entry = index
            .bundles
            .iter()
            .find(|e| e.component == component && &e.revision == revision);
        match entry {
            Some(entry) => {
                bundle(source, folder, entry, progress, &mut kept)?;
            }
            // The mower runs the one in the OS bundle.
            None if component == "planner" => {}
            None => bail!("index.json has no {component} {revision}, which the OS bundle needs"),
        }
    }

    let kind = format!("{platform}-base");
    let least = needs.base.unwrap_or(0);
    // One of another channel only when the channel of the OS has none that fits.
    let base = index
        .bundles
        .iter()
        .filter(|e| e.component == kind && e.base.is_some_and(|b| b >= least))
        .max_by_key(|e| (e.channel >= os.channel, e.base, e.serial))
        .with_context(|| {
            format!("index.json has no base system {least} or newer for {platform}")
        })?;
    let release = base.release()?;
    let sidecar = file(
        source,
        folder,
        release,
        &base.file,
        MAX_SIDECAR,
        Some(&base.sha256),
        progress,
        &mut kept,
    )?;
    signed(source, folder, release, &base.file, progress, &mut kept)?;
    let image = sidecar_file(&std::fs::read(&sidecar)?)?;
    ensure!(plain(&image), "{image:?} is no plain file name");
    // An unchanged base.json (its sha256 is in the signed index) names the image already here; release::base checks
    // it before it is used.
    let here = folder.join(&image);
    if sidecar == folder.join(&base.file) && here.is_file() {
        kept.push(here);
    } else {
        file(
            source, folder, release, &image, MAX_IMAGE, None, progress, &mut kept,
        )?;
    }
    let tables = file(
        source,
        folder,
        release,
        "tables.json",
        MAX_SIDECAR,
        None,
        progress,
        &mut kept,
    )?;
    let tables_sig = signed(source, folder, release, "tables.json", progress, &mut kept)?;
    let tables = release::tables(
        &std::fs::read(&tables)?,
        &std::fs::read_to_string(&tables_sig)?,
        signers,
        platform,
    )?;
    let loader = loader(platform, &tables)?;
    file(
        source,
        folder,
        release,
        &loader.0,
        MAX_LOADER,
        Some(&loader.1),
        progress,
        &mut kept,
    )?;
    signed(source, folder, release, &loader.0, progress, &mut kept)?;

    let next = folder.join(NEXT);
    for path in &kept {
        let new = next.join(path.file_name().context("no file name")?);
        if new.is_file() {
            std::fs::rename(&new, path).with_context(|| path.display().to_string())?;
        }
    }
    for entry in std::fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_file() && !kept.contains(&path) {
            std::fs::remove_file(&path).with_context(|| path.display().to_string())?;
        }
    }
    Ok(())
}

/// A bundle of the index and its .sig; sha256 and size as the index says.
fn bundle(
    source: &dyn Source,
    folder: &Path,
    entry: &Entry,
    progress: &dyn Progress,
    kept: &mut Vec<PathBuf>,
) -> Result<PathBuf> {
    ensure!(
        entry.size <= MAX_BUNDLE,
        "index.json: {} has {} bytes, more than a bundle may",
        entry.file,
        entry.size
    );
    let release = entry.release()?;
    let path = file(
        source,
        folder,
        release,
        &entry.file,
        entry.size,
        Some(&entry.sha256),
        progress,
        kept,
    )?;
    signed(source, folder, release, &entry.file, progress, kept)?;
    Ok(path)
}

fn signed(
    source: &dyn Source,
    folder: &Path,
    release: &str,
    name: &str,
    progress: &dyn Progress,
    kept: &mut Vec<PathBuf>,
) -> Result<PathBuf> {
    file(
        source,
        folder,
        release,
        &format!("{name}.sig"),
        MAX_SIG,
        None,
        progress,
        kept,
    )
}

/// release/name for folder/name, kept when it is there with the sha256 the index names, else loaded into folder/.next
/// through name.part, so an interrupted download never counts. The path where the file is now.
#[allow(clippy::too_many_arguments)]
fn file(
    source: &dyn Source,
    folder: &Path,
    release: &str,
    name: &str,
    max: u64,
    sha256: Option<&str>,
    progress: &dyn Progress,
    kept: &mut Vec<PathBuf>,
) -> Result<PathBuf> {
    ensure!(plain(name), "{name:?} is no plain file name");
    let path = folder.join(name);
    kept.push(path.clone());
    if let Some(want) = sha256
        && path.is_file()
        && crate::store::sha256_file(&path)? == want
    {
        return Ok(path);
    }
    if max > MAX_SIDECAR {
        println!("Downloading {name}");
    }
    let new = folder.join(NEXT).join(name);
    let part = folder.join(NEXT).join(format!("{name}.part"));
    let mut out = HashingFile {
        file: std::fs::File::create(&part).with_context(|| part.display().to_string())?,
        hash: Sha256::new(),
    };
    source.get(&format!("{release}/{name}"), max, &mut out, progress)?;
    out.file.sync_all()?;
    let got = crate::store::hex(&out.hash.finalize());
    if let Some(want) = sha256
        && got != want
    {
        let _ = std::fs::remove_file(&part);
        bail!("{name} does not have the sha256 index.json names");
    }
    std::fs::rename(&part, &new).with_context(|| new.display().to_string())?;
    Ok(new)
}

struct HashingFile {
    file: std::fs::File,
    hash: Sha256,
}

impl Write for HashingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// What an OS bundle needs, from its bundle.json.
pub fn needs(bundle: &Path) -> Result<Needs> {
    let file = std::fs::File::open(bundle).with_context(|| bundle.display().to_string())?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if path.components().count() == 2 && path.file_name() == Some("bundle.json".as_ref()) {
            return serde_json::from_reader(&mut entry)
                .with_context(|| format!("bundle.json of {}", bundle.display()));
        }
    }
    bail!("{} has no bundle.json", bundle.display())
}

/// The image base.json names; base.json itself is checked with its signature later.
fn sidecar_file(sidecar: &[u8]) -> Result<String> {
    #[derive(Deserialize)]
    struct Named {
        file: String,
    }
    let named: Named = serde_json::from_slice(sidecar).context("base.json")?;
    Ok(named.file)
}

/// The loader file and its sha256, from the section of the module.
fn loader(platform: &str, tables: &Tables) -> Result<(String, String)> {
    match platform {
        "tron" => {
            let l = crate::tron::tables::loader(&tables.raw)?;
            Ok((l.file, l.sha256))
        }
        other => bail!("no loader known for {other}"),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testing::{Quiet as NoProgress, signed};
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Files {
        files: RefCell<HashMap<String, Vec<u8>>>,
        asked: RefCell<Vec<String>>,
    }

    impl Files {
        fn put(&self, path: &str, data: impl Into<Vec<u8>>) {
            self.files.borrow_mut().insert(path.to_owned(), data.into());
        }
        fn asked(&self, path: &str) -> usize {
            self.asked.borrow().iter().filter(|p| *p == path).count()
        }
    }

    impl Source for Files {
        fn get(&self, path: &str, max: u64, out: &mut dyn Write, _: &dyn Progress) -> Result<()> {
            self.asked.borrow_mut().push(path.to_owned());
            let data = self
                .files
                .borrow()
                .get(path)
                .cloned()
                .with_context(|| format!("404 {path}"))?;
            ensure!(data.len() as u64 <= max, "{path} too large");
            out.write_all(&data)?;
            Ok(())
        }
    }

    fn targz(meta: &str) -> Vec<u8> {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (name, data) in [("x/install/a", "1"), ("x/bundle.json", meta)] {
            let mut header = tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, data.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn sha(data: &[u8]) -> String {
        crate::store::hex(&Sha256::digest(data))
    }

    /// Of 127.0.0.1, signed by nobody else; like its key only for the tests here.
    const CERT: &str = "-----BEGIN CERTIFICATE-----
MIIBYTCCAQigAwIBAgIUfbZM/e+aepT3QhSjh6Pd6Q8rP6swCgYIKoZIzj0EAwIw
DzENMAsGA1UEAwwEdGVzdDAgFw0yNjEyMjMxOTQxNTNaGA8yMTI2MTEyOTE5NDE1
M1owDzENMAsGA1UEAwwEdGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABLzN
9XJx5NOxI+5qBhs0XaAhMFO5tJic3E/tAsQCLS0EIQYDcgA+KkdZADhIGCgzlgtq
4cZOG7tRVq4miqJVK1ujQDA+MAwGA1UdEwEB/wQCMAAwDwYDVR0RBAgwBocEfwAA
ATAdBgNVHQ4EFgQUJqN4pQB+WVvY+hd7rVjS4PmS//4wCgYIKoZIzj0EAwIDRwAw
RAIgGOcFVE+ay4hi2B7mULfA3+0ALih+uJZ9Ri/FInDpn9cCICsrwGIl1RuzhdPJ
UQRofRcNS1gB+Y7TWCBh+N62MsIF
-----END CERTIFICATE-----";
    const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgwzBy5PTI+qxEko37
vPcV7JtvSocGdoye50ftXX4Cy2mhRANCAAS8zfVyceTTsSPuagYbNF2gITBTubSY
nNxP7QLEAi0tBCEGA3IAPipHWQA4SBgoM5YLauHGThu7UVauJoqiVStb
-----END PRIVATE KEY-----";

    /// Answers every request with that certificate; the address of the server.
    fn https_server() -> String {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let cert = CertificateDer::from_pem_slice(CERT.as_bytes()).unwrap();
        let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        let config = std::sync::Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("https://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let tls = rustls::ServerConnection::new(config.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(tls, stream.unwrap());
                // A client that refuses the certificate hangs up here.
                if stream.read(&mut [0; 4096]).is_ok() {
                    let _ =
                        stream.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n");
                }
            }
        });
        address
    }

    #[test]
    fn a_connection_someone_reads_works_with_the_certificates_of_the_pc() {
        let server = https_server();
        let known = ureq::tls::Certificate::from_pem(CERT.as_bytes()).unwrap();
        let https = Https::trusting([known].into());
        let calls = Cell::new(0);
        let get = |agent: &ureq::Agent| {
            calls.set(calls.get() + 1);
            agent.get(&server).call()
        };
        https.ask(get).unwrap();
        assert_eq!(calls.get(), 2);
        https.ask(get).unwrap();
        assert_eq!(calls.get(), 3, "the built-in ones are not asked again");
    }

    #[test]
    fn a_certificate_nobody_knows_is_told_apart_from_no_connection() {
        let why = |https: &Https, url: &str| {
            let answer = https.ask(|agent| agent.get(url).call());
            failed(&answer.with_context(|| url.to_owned()).unwrap_err())
        };
        let server = https_server();
        let https = Https::trusting([].into());
        assert_eq!(why(&https, &server), "frame.download_untrusted");
        assert!(
            !https.needs_the_pc.get(),
            "the next request tries both again"
        );
        let nobody = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert_eq!(
            why(&https, &format!("https://{nobody}/")),
            "frame.download_failed"
        );
    }

    struct Release {
        files: Files,
        signers: Signers,
        entries: Vec<serde_json::Value>,
        keys: tempfile::TempDir,
    }

    impl Release {
        fn sign(&self, data: &[u8], namespace: &str) -> String {
            signed(self.keys.path(), "k", data, namespace).1
        }

        /// A bundle in its release, named in the index.
        fn bundle(
            &mut self,
            component: &str,
            revision: &str,
            serial: u64,
            extra: serde_json::Value,
            data: &[u8],
        ) {
            let file = format!("mowbite-{component}-{revision}.tar.gz");
            let url = format!("{component}-{revision}/{file}");
            self.files.put(&url, data);
            self.files.put(&format!("{url}.sig"), "sig");
            let mut entry = serde_json::json!({"component": component, "revision": revision, "serial": serial,
                "date": serial, "size": data.len(), "sha256": sha(data), "file": file, "url": url,
                "channel": "preview"});
            entry
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            self.entries.push(entry);
        }

        fn set_channel(&mut self, revision: &str, channel: &str) {
            let mut entries = self.entries.iter_mut();
            entries.find(|e| e["revision"] == revision).unwrap()["channel"] = channel.into();
        }

        fn index(&self) {
            let index =
                serde_json::to_vec(&serde_json::json!({"schema": 1, "serial": 9, "date": 9,
                "bundles": self.entries}))
                .unwrap();
            self.files.put("index/index.json", index.clone());
            self.files
                .put("index/index.json.sig", self.sign(&index, "mowbite-index"));
        }
    }

    /// Two OS for the Tron and one for another platform, two planners, an app, two base systems; signed index,
    /// tables, loader and base.json.
    fn release() -> Release {
        let keys = tempfile::tempdir().unwrap();
        let (public, _) = signed(keys.path(), "k", b"x", "mowbite-index");
        let signers = Signers::parse(&format!(
            "mowbite namespaces=\"mowbite-index,mowbite-tables,mowbite-base\" {public}\n"
        ))
        .unwrap();
        let mut r = Release {
            files: Files::default(),
            signers,
            entries: Vec::new(),
            keys,
        };
        let os = |planner: &str| {
            targz(&format!(
                r#"{{"component": "os", "base": 2, "bundled": {{"planner": {{"revision": "{planner}"}},
                "app": {{"revision": "a1"}}}}}}"#
            ))
        };
        let tron = serde_json::json!({"platforms": ["tron"]});
        r.bundle("os", "o1", 1, tron.clone(), &os("p1"));
        r.bundle("os", "o2", 2, tron, &os("p1"));
        r.bundle(
            "os",
            "o3",
            3,
            serde_json::json!({"platforms": ["yf"]}),
            &os("p2"),
        );
        r.bundle("planner", "p1", 1, serde_json::json!({}), b"planner 1");
        r.bundle("planner", "p2", 2, serde_json::json!({}), b"planner 2");
        r.bundle("app", "a1", 1, serde_json::json!({}), b"app");

        let loader = b"loader".to_vec();
        let mut section: serde_json::Value =
            serde_json::from_slice(crate::tron::tables::SHIPPED).unwrap();
        section["loader"] = serde_json::json!({"file": "loader.bin", "sha256": sha(&loader)});
        let tables =
            serde_json::to_vec(&serde_json::json!({"schema": 1, "tron": section})).unwrap();
        let base = br#"{"file": "base-2.img.zst"}"#.to_vec();
        for (release, number, serial) in [
            ("tron-base-2", 2, 5),
            ("tron-base-1", 1, 9),
            ("tron-base-3", 3, 1),
        ] {
            r.files.put(&format!("{release}/base.json"), base.clone());
            r.files.put(&format!("{release}/base.json.sig"), "sig");
            r.files.put(&format!("{release}/base-2.img.zst"), "image");
            r.files
                .put(&format!("{release}/tables.json"), tables.clone());
            r.files.put(
                &format!("{release}/tables.json.sig"),
                r.sign(&tables, "mowbite-tables"),
            );
            r.files
                .put(&format!("{release}/loader.bin"), loader.clone());
            r.files.put(&format!("{release}/loader.bin.sig"), "sig");
            r.entries.push(serde_json::json!({"component": "tron-base", "revision": release, "serial": serial,
                "size": base.len(), "sha256": sha(&base), "file": "base.json", "url": format!("{release}/base.json"),
                "base": number, "channel": "preview"}));
        }
        r.index();
        r
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_newest_os_of_the_platform_with_what_it_bundles_and_a_base_it_fits() {
        let r = release();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mowbite-os-o1.tar.gz"), "from before").unwrap();
        fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap();
        assert_eq!(
            names(dir.path()),
            [
                "base-2.img.zst",
                "base.json",
                "base.json.sig",
                "index.json",
                "index.json.sig",
                "loader.bin",
                "loader.bin.sig",
                "mowbite-app-a1.tar.gz",
                "mowbite-app-a1.tar.gz.sig",
                "mowbite-os-o2.tar.gz",
                "mowbite-os-o2.tar.gz.sig",
                "mowbite-planner-p1.tar.gz",
                "mowbite-planner-p1.tar.gz.sig",
                "tables.json",
                "tables.json.sig",
            ]
        );
        assert!(Index::read(&dir.path().join(INDEX), &r.signers).is_ok());
        assert_eq!(r.files.asked("tron-base-3/base.json"), 1);
        assert_eq!(
            r.files.asked("tron-base-1/base.json") + r.files.asked("tron-base-2/base.json"),
            0
        );
        // Again: the bundles with the right sha256 and the image of the same base.json stay, nothing else is left.
        fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap();
        assert_eq!(r.files.asked("os-o2/mowbite-os-o2.tar.gz"), 1);
        assert_eq!(r.files.asked("tron-base-3/base-2.img.zst"), 1);
        assert_eq!(names(dir.path()).len(), 15);
    }

    #[test]
    fn only_the_planner_may_miss_in_the_index() {
        let without = |component: &str| {
            let mut r = release();
            r.entries.retain(|e| e["component"] != component);
            r.index();
            r
        };
        let dir = tempfile::tempdir().unwrap();
        let load = |r: &Release| fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress);
        load(&release()).unwrap();
        assert_eq!(names(dir.path()).len(), 15);
        // The planner of the release before goes too.
        load(&without("planner")).unwrap();
        let left = names(dir.path());
        assert_eq!(left.len(), 13);
        assert!(!left.iter().any(|n| n.contains("planner")), "{left:?}");

        let error = load(&without("app")).unwrap_err();
        assert!(format!("{error:#}").contains("no app a1"), "{error:#}");
    }

    #[test]
    fn an_os_without_a_planner_is_refused() {
        let mut r = release();
        r.entries.retain(|e| e["component"] != "planner");
        let os = targz(r#"{"component": "os", "base": 2, "bundled": {"app": {"revision": "a1"}}}"#);
        let tron = serde_json::json!({"platforms": ["tron"]});
        r.bundle("os", "o4", 4, tron, &os);
        r.index();
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap_err();
        assert!(
            format!("{error:#}").contains("names no planner"),
            "{error:#}"
        );
    }

    #[test]
    fn a_stable_release_goes_before_newer_previews() {
        let mut r = release();
        // The releases the OS and the base system came from.
        let chosen = |r: &Release| {
            r.index();
            r.files.asked.borrow_mut().clear();
            let dir = tempfile::tempdir().unwrap();
            fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap();
            let asked = r.files.asked.borrow();
            ["os-", "tron-base-"].map(|kind| {
                let path = asked.iter().find(|p| p.starts_with(kind)).unwrap();
                path.split_once('/').unwrap().0.to_owned()
            })
        };
        assert_eq!(chosen(&r), ["os-o2", "tron-base-3"]);

        // A preview takes the highest base system, stable or not.
        for stable in ["tron-base-2", "tron-base-3"] {
            r.set_channel(stable, "stable");
            assert_eq!(chosen(&r), ["os-o2", "tron-base-3"], "{stable}");
            r.set_channel(stable, "preview");
        }

        // The bundled planner and the base system come from the previews while they have no stable release.
        r.set_channel("o1", "stable");
        r.set_channel("a1", "stable");
        assert_eq!(chosen(&r), ["os-o1", "tron-base-3"]);
        r.set_channel("tron-base-2", "stable");
        assert_eq!(chosen(&r), ["os-o1", "tron-base-2"]);
        // A stable base system older than the OS needs does not count.
        r.set_channel("tron-base-2", "preview");
        r.set_channel("tron-base-1", "stable");
        assert_eq!(chosen(&r), ["os-o1", "tron-base-3"]);

        // A channel this program does not know is none, as at the mower.
        r.set_channel("o1", "nightly");
        assert_eq!(chosen(&r), ["os-o2", "tron-base-3"]);
        r.set_channel("o2", "nightly");
        r.index();
        let dir = tempfile::tempdir().unwrap();
        let error = fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap_err();
        assert!(format!("{error:#}").contains("no MowBite OS"), "{error:#}");
    }

    #[test]
    fn a_failed_image_download_leaves_the_set_before() {
        let mut r = release();
        let dir = tempfile::tempdir().unwrap();
        fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap();
        let before = names(dir.path());
        // A newer OS on a newer base system whose image cannot be had.
        let os = targz(
            r#"{"component": "os", "base": 4, "bundled": {"planner": {"revision": "p1"}, "app": {"revision": "a1"}}}"#,
        );
        r.bundle(
            "os",
            "o4",
            4,
            serde_json::json!({"platforms": ["tron"]}),
            &os,
        );
        let base = br#"{"file": "base-4.img.zst"}"#.to_vec();
        r.files.put("tron-base-4/base.json", base.clone());
        r.files.put("tron-base-4/base.json.sig", "sig");
        r.entries.push(serde_json::json!({"component": "tron-base", "revision": "tron-base-4", "serial": 10,
            "size": base.len(), "sha256": sha(&base), "file": "base.json", "url": "tron-base-4/base.json", "base": 4,
            "channel": "preview"}));
        r.index();
        let error = fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap_err();
        assert!(
            format!("{error:#}").contains("404 tron-base-4/base-4.img.zst"),
            "{error:#}"
        );
        assert_eq!(r.files.asked("os-o4/mowbite-os-o4.tar.gz"), 1);
        assert_eq!(names(dir.path()), before);
        assert!(crate::store::sha256_file(&dir.path().join("base.json")).unwrap() != sha(&base));
    }

    #[test]
    fn a_wrong_index_signature_or_file_stops_the_download() {
        let mut r = release();
        let dir = tempfile::tempdir().unwrap();
        r.files
            .put("index/index.json.sig", r.sign(b"other", "mowbite-index"));
        assert!(fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).is_err());

        r.index();
        r.files.put("app-a1/mowbite-app-a1.tar.gz", "ppa");
        let error = fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap_err();
        assert!(format!("{error:#}").contains("sha256"), "{error:#}");
        assert!(!dir.path().join("mowbite-app-a1.tar.gz").exists());
        assert!(!dir.path().join("mowbite-app-a1.tar.gz.part").exists());

        r.entries.retain(|e| e["component"] != "app");
        r.index();
        let error = fetch(&r.files, &r.signers, "tron", dir.path(), &NoProgress).unwrap_err();
        assert!(format!("{error:#}").contains("no app a1"), "{error:#}");
        assert!(fetch(&r.files, &r.signers, "nx60i", dir.path(), &NoProgress).is_err());
    }

    #[test]
    fn only_a_higher_version_is_a_newer_installer() {
        let page = |tag: &str| {
            format!("https://github.com/mkaaaaaay/airseekers-tron-installer/releases/tag/{tag}")
        };
        for version in ["0.3.10", "0.4.0", "1.0.0"] {
            let found = newer(&page(&format!("v{version}")), "0.3.9");
            assert_eq!(found.as_deref(), Some(version));
        }
        for tag in [
            "v0.3.9",
            "v0.3.8",
            "v0.2.10",
            "v+1.0.0",
            "v1.0.0-rc1",
            "v",
            "1.0.0",
        ] {
            assert_eq!(newer(&page(tag), "0.3.9"), None, "{tag}");
        }
        assert_eq!(newer("https://github.com/login", "0.3.9"), None);
        // The version of this build is one that can be compared.
        assert!(newer(&page("v9999.0.0"), env!("CARGO_PKG_VERSION")).is_some());
    }

    #[test]
    fn index_urls_stay_in_their_release() {
        let entry = |url: &str, file: &str| Entry {
            component: "os".into(),
            revision: "r".into(),
            serial: 1,
            size: 1,
            sha256: String::new(),
            file: file.into(),
            url: url.into(),
            platforms: vec![],
            base: None,
            channel: None,
        };
        assert_eq!(
            entry("os-r/f.tar.gz", "f.tar.gz").release().unwrap(),
            "os-r"
        );
        for (url, file) in [
            ("../f", "f"),
            ("os-r/../f", "f"),
            ("os-r/f", "g"),
            ("f", "f"),
            ("https://x/f", "f"),
            ("/os-r/f", "f"),
            ("os-r/.f", ".f"),
        ] {
            assert!(entry(url, file).release().is_err(), "{url}");
        }
    }
}
