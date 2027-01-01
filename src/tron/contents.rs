//! What goes into the pack of one Tron: the vendor parts from its backup, its name, the home Wi-Fi, the setup
//! access point and the signed bundles for the update inbox. Paths are relative to / on the Tron.

use super::checks::Known;
use super::pack::Archive;
use super::rootfs;
use crate::mower::Inputs;
use anyhow::{Context, Result, ensure};
use ext4_view::Ext4;
use sha2::{Digest, Sha256};

pub const CONNECTIONS: &str = "etc/NetworkManager/system-connections";
pub const INBOX: &str = "userdata/mowbite-update/inbox";
/// Random value of this install, 32 hex digits.
pub const INSTALL_ID: &str = "etc/mowbite/install-id";
/// Interface of the setup access point; wlan0 stays for the home Wi-Fi.
pub const SETUP_IFACE: &str = "wlan1";

/// An SSID as the byte list NetworkManager keyfiles accept for any name ("72;101;105;109;").
fn ssid(name: &str) -> String {
    name.bytes().map(|b| format!("{b};")).collect()
}

/// A WPA key as a keyfile string: a passphrase of 8 to 63 printable ASCII characters (spaces and backslashes
/// escaped) or the 64 hex digits of the key itself, as the standard has it. The frame checks typed keys with it too.
pub fn psk(key: &str) -> Result<String> {
    let phrase = (8..=63).contains(&key.len()) && key.bytes().all(|b| (0x20..0x7f).contains(&b));
    let raw = key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit());
    ensure!(phrase || raw, "tron.wifi_key_bad");
    Ok(key.replace('\\', "\\\\").replace(' ', "\\s"))
}

/// The way into the home Wi-Fi. NetworkManager skips a profile the router has no security for: wpa-psk does not fit a
/// router with WPA3 only, sae none with WPA2 only. Where both fit, the one of WPA2 goes first.
#[derive(Clone, Copy, PartialEq)]
enum Security {
    Wpa2,
    Wpa3Only,
}

fn home_wifi(id: &str, name: &str, key: &str, hidden: bool, security: Security) -> Result<String> {
    let (priority, management) = match security {
        Security::Wpa2 => ("", "key-mgmt=wpa-psk\n"),
        // Protected management frames are required, as WPA3 has it.
        Security::Wpa3Only => ("autoconnect-priority=-1\n", "key-mgmt=sae\npmf=3\n"),
    };
    Ok(format!(
        "[connection]\nid={id}\ntype=wifi\ninterface-name=wlan0\nautoconnect=true\n{priority}\n\
         [wifi]\nmode=infrastructure\nssid={}\n{}\n\
         [wifi-security]\n{management}psk={}\n\n\
         [ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n",
        ssid(name),
        if hidden { "hidden=true\n" } else { "" },
        psk(key)?
    ))
}

/// The profiles of the home Wi-Fi, file name without extension and text. WPA3 takes a passphrase only, not the 64 hex
/// digits of a key. The host drops all of them (mowbite-wifi-*) once another network is set.
fn home_profiles(name: &str, key: &str, hidden: bool) -> Result<Vec<(String, String)>> {
    let tag = &format!("{:x}", Sha256::digest(name.as_bytes()))[..8];
    let id = format!("mowbite-wifi-{tag}");
    let first = home_wifi(&id, name, key, hidden, Security::Wpa2)?;
    let mut profiles = vec![(id.clone(), first)];
    if key.len() < 64 {
        let id = format!("{id}-wpa3");
        let text = home_wifi(&id, name, key, hidden, Security::Wpa3Only)?;
        profiles.push((id, text));
    }
    Ok(profiles)
}

/// The access point for setup; it does not start by itself, the base system raises it when wlan0 has no network.
fn setup_ap(name: &str, key: &str) -> Result<String> {
    Ok(format!(
        "[connection]\nid=mowbite-setup\ntype=wifi\ninterface-name={SETUP_IFACE}\nautoconnect=false\n\n\
         [wifi]\nmode=ap\nband=bg\nssid={}\n\n\
         [wifi-security]\nkey-mgmt=wpa-psk\nproto=rsn\npairwise=ccmp\ngroup=ccmp\npsk={}\n\n\
         [ipv4]\nmethod=shared\n\n[ipv6]\nmethod=disabled\n",
        ssid(name),
        psk(key)?
    ))
}

fn hostname(name: &str) -> Result<String> {
    ensure!(
        (1..=63).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !name.starts_with('-')
            && !name.ends_with('-'),
        "the device name {name:?} is no host name"
    );
    Ok(format!("{name}\n"))
}

/// The archive for one Tron. `vendor` is its saved rootfs, `mtime` the time stamp of every entry.
pub fn build(vendor: &Ext4, known: &Known, inputs: &Inputs, mtime: u64) -> Result<Vec<u8>> {
    let mut a = Archive::new(mtime);
    let parts = known.parts();
    for part in &known.required {
        a.vendor_part(vendor, &rootfs::take(vendor, part, &parts)?)?;
    }
    // As check: an optional part that cannot be taken whole stays out.
    for part in &known.optional {
        if let Ok(entries) = rootfs::take(vendor, part, &parts) {
            a.vendor_part(vendor, &entries)?;
        }
    }
    a.file(
        "etc/hostname",
        0o644,
        (0, 0),
        hostname(&inputs.device_name)?.as_bytes(),
    )?;
    // The host proves its first-start answers with it, so the PC knows it reached this Tron.
    let id = inputs.install_id.expose();
    ensure!(
        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "the install id has 32 hex digits"
    );
    a.file(INSTALL_ID, 0o600, (0, 0), format!("{id}\n").as_bytes())?;
    let wifi = &inputs.wifi;
    for (id, text) in home_profiles(&wifi.name, wifi.key.expose(), wifi.hidden)? {
        a.file(
            &format!("{CONNECTIONS}/{id}.nmconnection"),
            0o600,
            (0, 0),
            text.as_bytes(),
        )?;
    }
    a.file(
        &format!("{CONNECTIONS}/mowbite-setup.nmconnection"),
        0o600,
        (0, 0),
        setup_ap(&inputs.device_name, inputs.setup_wifi_key.expose())?.as_bytes(),
    )?;
    for bundle in inputs.bundles.iter().map(|b| &b.path) {
        let name = bundle
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("bundle without a plain name: {}", bundle.display()))?;
        let data = std::fs::read(bundle).with_context(|| format!("read {}", bundle.display()))?;
        a.file(&format!("{INBOX}/{name}"), 0o644, (0, 0), &data)?;
    }
    Ok(a.finish())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::secret::Secret;
    use crate::tron::rootfs::tests::{GOOD_VERMAGIC, ext4_from, vendor_tree};
    use std::process::Command;

    fn inputs(dir: &std::path::Path) -> Inputs {
        let bundle = dir.join("os-1.bundle");
        std::fs::write(&bundle, b"signed").unwrap();
        Inputs {
            wifi: crate::mower::Wifi {
                name: "Heim; Netz".into(),
                key: Secret::new("ge heim\\123".into()),
                hidden: false,
            },
            device_name: "mowbite-ab12".into(),
            setup_wifi_key: Secret::new("setup-key-1".into()),
            install_id: Secret::new("0123456789abcdef0123456789abcdef".into()),
            bundles: vec![crate::mower::Bundle {
                path: bundle,
                sha256: String::new(),
            }],
            ..Inputs::none()
        }
    }

    #[test]
    fn the_pack_holds_parts_name_wifi_and_bundles() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, GOOD_VERMAGIC);
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        let fs = crate::tron::rootfs::open(&img, 0).unwrap();
        let known = Known {
            tables: vec![],
            required: vec!["/usr/lib/modules/5.10.209".into()],
            optional: vec!["/etc/iqfiles".into(), "/not/there".into()],
            vendor_versions: vec![],
        };
        let archive = build(&fs, &known, &inputs(dir.path()), 0).unwrap();
        let tar = dir.path().join("a.tar");
        std::fs::write(&tar, &archive).unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let ok = Command::new("tar")
            .args(["-xf"])
            .arg(&tar)
            .arg("-C")
            .arg(&out)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        assert!(out.join("usr/lib/modules/5.10.209/bcmdhd.ko").exists());
        assert!(out.join("etc/iqfiles/a.json").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("etc/hostname")).unwrap(),
            "mowbite-ab12\n"
        );
        assert_eq!(
            std::fs::read(out.join(INBOX).join("os-1.bundle")).unwrap(),
            b"signed"
        );
        let mut wifi: Vec<_> = std::fs::read_dir(out.join(CONNECTIONS))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        wifi.sort();
        assert_eq!(
            wifi,
            [
                "mowbite-setup.nmconnection",
                "mowbite-wifi-dd44d820-wpa3.nmconnection",
                "mowbite-wifi-dd44d820.nmconnection"
            ]
        );
        use std::os::unix::fs::PermissionsExt;
        for (home, management) in [
            (&wifi[1], "key-mgmt=sae\n"),
            (&wifi[2], "key-mgmt=wpa-psk\n"),
        ] {
            let text = std::fs::read_to_string(out.join(CONNECTIONS).join(home)).unwrap();
            assert!(text.contains(&format!("ssid={}\n", ssid("Heim; Netz"))));
            assert!(text.contains("psk=ge\\sheim\\\\123\n"));
            assert!(text.contains(management));
            let mode = std::fs::metadata(out.join(CONNECTIONS).join(home))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let id = std::fs::read_to_string(out.join(INSTALL_ID)).unwrap();
        assert!(
            id.len() == 33 && id.ends_with('\n') && id[..32].bytes().all(|b| b.is_ascii_hexdigit())
        );
        let mode = std::fs::metadata(out.join(INSTALL_ID))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn an_optional_part_that_check_leaves_out_stays_out() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        vendor_tree(&tree, GOOD_VERMAGIC);
        std::os::unix::fs::symlink("/etc/shadow", tree.join("etc/iqfiles/x")).unwrap();
        let img = dir.path().join("rootfs.img");
        ext4_from(&tree, &img);
        let fs = crate::tron::rootfs::open(&img, 0).unwrap();
        let known = Known {
            tables: vec![],
            required: vec!["/usr/lib/modules/5.10.209".into()],
            optional: vec!["/etc/iqfiles".into()],
            vendor_versions: vec![],
        };
        let archive = build(&fs, &known, &inputs(dir.path()), 0).unwrap();
        assert!(
            !archive
                .windows(b"etc/iqfiles".len())
                .any(|w| w == b"etc/iqfiles")
        );
    }

    #[test]
    fn bad_names_and_keys_are_refused() {
        assert!(psk("short").is_err());
        assert!(psk("schlüssel123").is_err());
        assert!(psk(&"a1".repeat(32)).is_ok());
        assert!(psk(&"g1".repeat(32)).is_err());
        assert!(psk("tab\tinside1").is_err());
        assert!(psk(&"x".repeat(64)).is_err());
        assert!(hostname("MowBite").is_err());
        assert!(hostname("-a").is_err());
        assert!(hostname("a b").is_err());
        assert_eq!(ssid("Ab"), "65;98;");
    }

    #[test]
    fn the_home_wifi_has_a_profile_for_wpa2_and_one_for_wpa3_only() {
        let profiles = home_profiles("Heim", "geheim123", false).unwrap();
        let [(first, wpa2), (second, wpa3)] = &profiles[..] else {
            panic!("{} profiles", profiles.len());
        };
        assert_eq!(*second, format!("{first}-wpa3"));
        assert!(wpa2.contains("[wifi-security]\nkey-mgmt=wpa-psk\npsk=geheim123\n"));
        assert!(wpa3.contains("[wifi-security]\nkey-mgmt=sae\npmf=3\npsk=geheim123\n"));
        // WPA2 first where the router offers both: the access point of the mower can repeat only that one.
        assert!(!wpa2.contains("autoconnect-priority"));
        assert!(wpa3.contains("autoconnect=true\nautoconnect-priority=-1\n\n[wifi]"));
        assert!(!wpa2.contains("hidden") && !wpa3.contains("hidden"));
        for (_, text) in home_profiles("Heim", "geheim123", true).unwrap() {
            assert!(text.contains(
                "[wifi]\nmode=infrastructure\nssid=72;101;105;109;\nhidden=true\n\n[wifi-security]"
            ));
        }
    }

    #[test]
    fn the_hex_digits_of_a_key_are_for_wpa2_only() {
        let profiles = home_profiles("Heim", &"a1".repeat(32), false).unwrap();
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].1.contains("key-mgmt=wpa-psk"));
    }
}
