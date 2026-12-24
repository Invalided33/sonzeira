//! Updates from the releases of the project's repository.
//!
//! `scripts/release.sh` attaches `latest.json` to every release. It names the
//! version and the size and SHA-256 of each file. The link to the latest
//! release always leads to the newest one, and unlike GitHub's API it has no
//! hourly limit, which phones on a mobile network would share.
//!
//! Android's package installer replaces the app. It refuses a file that was not
//! signed with the same key. On Windows the app replaces its own file.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

/// The release file for this device. Others have to build the app.
const FILE: Option<&str> = if cfg!(target_os = "android") {
    Some("Sonzeira.apk")
} else if cfg!(all(windows, target_arch = "x86_64")) {
    Some("Sonzeira-windows-x64.exe")
} else {
    None
};

#[derive(Debug, Deserialize)]
struct Latest {
    version: String,
    files: HashMap<String, File>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct File {
    size: u64,
    sha256: String,
}

/// A newer version of the app.
#[derive(Debug, Clone, Default)]
pub struct Update {
    pub version: String,
    url: String,
    file: File,
}

/// `None` if this is the newest version.
pub async fn check(http: &reqwest::Client) -> Result<Option<Update>> {
    let latest: Latest = http
        .get(format!("{REPOSITORY}/releases/latest/download/latest.json"))
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("read latest.json")?;
    newer(latest, VERSION, FILE)
}

fn newer(latest: Latest, current: &str, file: Option<&str>) -> Result<Option<Update>> {
    let (Some(new), Some(old)) = (parse(&latest.version), parse(current)) else {
        anyhow::bail!("unknown version {:?}", latest.version);
    };
    let Some((name, file)) = file.and_then(|name| latest.files.get_key_value(name)) else {
        return Ok(None);
    };
    Ok((new > old).then(|| Update {
        url: format!("{REPOSITORY}/releases/download/v{}/{name}", latest.version),
        version: latest.version,
        file: file.clone(),
    }))
}

fn parse(version: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

/// Fetch the new version, or use the one that an earlier attempt fetched.
/// Reports the share of the file that has arrived.
pub async fn download(
    http: &reqwest::Client,
    update: &Update,
    path: &Path,
    progress: impl Fn(f32),
) -> Result<()> {
    if verify(path, &update.file).is_ok() {
        return Ok(());
    }
    let mut response = http.get(&update.url).send().await?.error_for_status()?;
    let mut file = tokio::fs::File::create(path).await?;
    let mut received = 0;
    while let Some(chunk) = timeout(Duration::from_secs(30), response.chunk()).await?? {
        received += chunk.len() as u64;
        ensure!(received <= update.file.size, "more data than announced");
        file.write_all(&chunk).await?;
        progress(received as f32 / update.file.size as f32);
    }
    file.flush().await?;
    drop(file);
    verify(path, &update.file).inspect_err(|_| drop(std::fs::remove_file(path)))
}

fn verify(path: &Path, expected: &File) -> Result<()> {
    let size = path.metadata()?.len();
    ensure!(size == expected.size, "incomplete: {size} bytes");
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0; 1 << 16];
    loop {
        match std::io::Read::read(&mut file, &mut buffer)? {
            0 => break,
            read => hash.update(&buffer[..read]),
        }
    }
    let hash = hash.finish();
    let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    ensure!(hex == expected.sha256, "the file is damaged");
    Ok(())
}

/// Where the new version waits. Windows can only swap files on one drive.
pub fn download_path(data: &Path) -> Result<PathBuf> {
    Ok(if cfg!(target_os = "android") {
        data.join("update.apk")
    } else {
        std::env::current_exe()?.with_extension("new")
    })
}

/// Delete what an update left behind.
pub fn clean_up(data: &Path) {
    let old = std::env::current_exe().map(|exe| exe.with_extension("old"));
    for path in [download_path(data), old.map_err(Into::into)]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Returns `Ok(false)` if the user cancels. If it succeeds, the system ends
/// this process and it does not return.
#[cfg(target_os = "android")]
pub async fn install(path: &Path) -> Result<bool> {
    const CANCELLED: i32 = 3;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    *INSTALLING.lock().unwrap() = Some(sender);
    crate::media_session::install_update(path)?;
    // Without an answer, a newer attempt replaced this one.
    let Ok(status) = receiver.await else {
        return Ok(false);
    };
    match status {
        0 => Ok(true),
        CANCELLED => Ok(false),
        _ => anyhow::bail!("the installer answered {status}"),
    }
}

#[cfg(target_os = "android")]
static INSTALLING: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<i32>>> =
    std::sync::Mutex::new(None);

/// Android's answer to the attempt in progress.
#[cfg(target_os = "android")]
pub(crate) fn finish_install(status: i32) {
    if let Some(sender) = INSTALLING.lock().unwrap().take() {
        let _ = sender.send(status);
    }
}

/// Swap the files and start the new version.
#[cfg(not(target_os = "android"))]
pub async fn install(path: &Path) -> Result<bool> {
    let exe = std::env::current_exe()?;
    replace(&exe, path)?;
    std::process::Command::new(&exe).spawn()?;
    std::process::exit(0);
}

/// A running program can be renamed but not overwritten.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn replace(exe: &Path, new: &Path) -> Result<()> {
    let old = exe.with_extension("old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(exe, &old).context("set the old version aside")?;
    if let Err(e) = std::fs::rename(new, exe) {
        std::fs::rename(&old, exe)?;
        return Err(e).context("put the new version in place");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    #[test]
    fn only_newer_versions_are_offered() {
        let latest = |version: &str| -> Latest {
            serde_json::from_value(serde_json::json!({
                "version": version,
                "files": {"Sonzeira.apk": {"size": 5, "sha256": HELLO}}
            }))
            .unwrap()
        };
        let offer = |version, file| newer(latest(version), "0.9.1", file);
        let apk = Some("Sonzeira.apk");
        for version in ["0.9.0", "0.9.1", "0.8.12"] {
            assert!(offer(version, apk).unwrap().is_none(), "{version}");
        }
        for version in ["0.9.2", "0.10.0", "1.0.0"] {
            let update = offer(version, apk).unwrap().unwrap();
            let end = format!("/releases/download/v{version}/Sonzeira.apk");
            assert!(update.url.ends_with(&end), "{}", update.url);
        }
        // No build for this system.
        assert!(offer("1.0.0", Some("Sonzeira.dmg")).unwrap().is_none());
        assert!(offer("1.0.0", None).unwrap().is_none());
        assert!(offer("../1.0.0", apk).is_err());
    }

    #[test]
    fn a_damaged_file_is_refused_and_a_good_one_replaces_the_app() {
        let dir = std::env::temp_dir().join(format!("sonzeira-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (exe, new) = (dir.join("app.exe"), dir.join("app.new"));
        std::fs::write(&exe, "old").unwrap();
        let expected = File {
            size: 5,
            sha256: HELLO.into(),
        };
        for damaged in ["hell", "hellO"] {
            std::fs::write(&new, damaged).unwrap();
            assert!(verify(&new, &expected).is_err(), "{damaged}");
        }
        std::fs::write(&new, "hello").unwrap();
        verify(&new, &expected).unwrap();
        replace(&exe, &new).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "hello");
        // Without a new version the app stays as it is.
        assert!(replace(&exe, &new).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
