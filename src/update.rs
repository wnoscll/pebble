//! Gets new versions of Pebble from GitHub. Only what was signed where Pebble
//! is made is let in, whoever can write to that page.

use aws_lc_rs::signature::{UnparsedPublicKey, ED25519};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

/// The number stays when the project or the account gets another name.
const RELEASE: &str = "https://api.github.com/repositories/1509483585/releases/latest";
/// The other half is in .env where Pebble is made, see release.mjs.
const KEY: &str = "Q/qVlM2Aj63+/+F2iQpB60nLFjGuOhQ8clR7ACTgrTo=";
const TIMEOUT: Duration = Duration::from_secs(300);
const LARGEST_ANSWER: u64 = 1024 * 1024;
const LARGEST_PROGRAM: u64 = 100 * 1024 * 1024;
const PROGRAM: &str = "Pebble.exe";

/// What `update.json` says about the program beside it.
#[derive(Debug, PartialEq)]
struct Offer {
    version: String,
    size: u64,
    sum: String,
}

/// Puts a version newer than `have` in the place of the program that runs, and
/// returns which one. It runs from the next start on; the program before it
/// stays beside it as `Pebble.old.exe`. `downloading` is called once there is one.
pub fn fetch(have: &str, downloading: impl FnOnce()) -> Result<Option<String>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // A Pebble somebody builds is called pebble.exe, and is theirs to change.
    if exe.file_name().is_none_or(|name| name != PROGRAM) {
        return Err("Only the finished Pebble.exe updates itself".into());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .https_only(true)
        .user_agent(concat!("Pebble/", env!("CARGO_PKG_VERSION")))
        .build()
        .into();
    let get = |url: &str, limit: u64| {
        let answer = agent.get(url).call();
        answer
            .and_then(|mut r| r.body_mut().with_config().limit(limit).read_to_vec())
            .map_err(|e| format!("Could not get the new version: {e}"))
    };
    let release: Value = serde_json::from_slice(&get(RELEASE, LARGEST_ANSWER)?).map_err(|e| e.to_string())?;
    // Older releases came without it.
    let Some(note) = address(&release, "update.json") else { return Ok(None) };
    let offer = read_offer(&get(note, LARGEST_ANSWER)?, KEY)?;
    if !is_newer(&offer.version, have) {
        return Ok(None);
    }
    let program = address(&release, PROGRAM).ok_or("The new version is not complete yet")?;
    downloading();
    let data = get(program, LARGEST_PROGRAM)?;
    if data.len() as u64 != offer.size || sum(&data) != offer.sum {
        return Err("The new version arrived damaged. Pebble tries again later".into());
    }
    replace(&exe, &data).map_err(|e| format!("Could not put the new version in its place: {e}"))?;
    Ok(Some(offer.version))
}

/// Where a file of a release is.
fn address<'a>(release: &'a Value, name: &str) -> Option<&'a str> {
    let files = release["assets"].as_array()?;
    files.iter().find(|file| file["name"] == name)?["browser_download_url"].as_str()
}

fn read_offer(note: &[u8], key: &str) -> Result<Offer, String> {
    let wrong = || "The new version is not signed by the maker of Pebble, so it was not installed".to_owned();
    let note: Value = serde_json::from_slice(note).map_err(|_| wrong())?;
    let data = note["data"].as_str().ok_or_else(wrong)?;
    let sign = note["sign"].as_str().and_then(|s| STANDARD.decode(s).ok()).ok_or_else(wrong)?;
    let key = STANDARD.decode(key).map_err(|_| wrong())?;
    UnparsedPublicKey::new(&ED25519, key).verify(data.as_bytes(), &sign).map_err(|_| wrong())?;
    let data: Value = serde_json::from_str(data).map_err(|_| wrong())?;
    Ok(Offer {
        version: data["version"].as_str().ok_or_else(wrong)?.to_owned(),
        size: data["size"].as_u64().ok_or_else(wrong)?,
        sum: data["sum"].as_str().ok_or_else(wrong)?.to_owned(),
    })
}

fn is_newer(version: &str, have: &str) -> bool {
    let parts = |text: &str| -> Option<Vec<u32>> { text.split('.').map(|part| part.parse().ok()).collect() };
    matches!((parts(version), parts(have)), (Some(new), Some(old)) if new > old)
}

fn sum(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Windows lets a program that runs be renamed, but not overwritten.
fn replace(exe: &Path, data: &[u8]) -> std::io::Result<()> {
    let (new, old) = (exe.with_extension("new.exe"), exe.with_extension("old.exe"));
    // On the disk before anything is renamed, or a power cut could leave half of it under the good name.
    let written = File::create(&new).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()
    });
    // Not possible when this Pebble was replaced before: then it is `old`
    // itself, and what is in its place does not run.
    let moved = written.is_ok() && fs::rename(exe, &old).is_ok();
    let result = written.and_then(|()| fs::rename(&new, exe));
    if result.is_err() {
        if moved {
            let _ = fs::rename(&old, exe);
        }
        let _ = fs::remove_file(&new);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

    #[test]
    fn only_a_higher_version_is_newer() {
        assert!(is_newer("0.15.0", "0.14.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.0"));
        assert!(!is_newer("0.14.0", "0.14.0"));
        assert!(!is_newer("0.13.9", "0.14.0"));
        assert!(!is_newer("", "0.14.0"));
        assert!(!is_newer("9.x.0", "0.14.0"));
    }

    #[test]
    fn takes_only_what_is_signed() {
        let pair = Ed25519KeyPair::generate().unwrap();
        let key = STANDARD.encode(pair.public_key());
        let data = r#"{"version":"0.15.0","size":3,"sum":"abc"}"#;
        let note = |data: &str, sign: &[u8]| {
            serde_json::json!({ "data": data, "sign": STANDARD.encode(sign) }).to_string().into_bytes()
        };
        let sign = pair.sign(data.as_bytes());
        let offer = Offer { version: "0.15.0".into(), size: 3, sum: "abc".into() };
        assert_eq!(read_offer(&note(data, sign.as_ref()), &key), Ok(offer));
        assert!(read_offer(&note(&data.replace("0.15.0", "0.16.0"), sign.as_ref()), &key).is_err());
        assert!(read_offer(&note(data, sign.as_ref()), KEY).is_err(), "signed by somebody else");
        assert!(read_offer(&note(data, b""), &key).is_err());
        assert!(read_offer(b"<html>", &key).is_err());
    }

    #[test]
    fn the_program_before_stays_beside_the_new_one() {
        let folder = std::env::temp_dir().join(format!("pebble-update-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let exe = folder.join(PROGRAM);
        fs::write(&exe, "one").unwrap();
        replace(&exe, b"two").unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"two");
        assert_eq!(fs::read(folder.join("Pebble.old.exe")).unwrap(), b"one");
        replace(&exe, b"three").unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"three");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 2, "nothing else is left");
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn finds_the_files_of_a_release() {
        let release = serde_json::json!({ "assets": [{ "name": "LICENSE" }, { "name": PROGRAM, "browser_download_url": "https://a/b" }] });
        assert_eq!(address(&release, PROGRAM), Some("https://a/b"));
        assert_eq!(address(&release, "update.json"), None);
        assert_eq!(address(&serde_json::json!({ "message": "Not Found" }), PROGRAM), None);
    }
}
