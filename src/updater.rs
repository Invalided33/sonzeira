//! Updates from the releases of the project's repository.
//!
//! `scripts/release.sh` attaches `latest.json` to every release. It names the
//! version, and what there is to fetch for each system and processor. The link
//! to the latest release always leads to the newest one, and unlike GitHub's API
//! it has no hourly limit, which phones on a mobile network would share.
//!
//! A new version comes as one packed file with only what the device needs. The
//! app fetches it as soon as it knows about it, so that whoever wants it does
//! not have to wait.
//!
//! Android's package installer replaces the app. It refuses a file that was not
//! signed with the same key. On Windows the app replaces its own file, and
//! starts the new version as the last thing it does.

use anyhow::{Context, Result, ensure};
use brotli_decompressor::DecompressorWriter;
use ring::digest::{self, SHA256};
use serde::Deserialize;
use std::collections::HashMap;
use std::env::consts::{ARCH, OS};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::timeout;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const LATEST: &str = concat!(
    env!("CARGO_PKG_REPOSITORY"),
    "/releases/latest/download/latest.json"
);

#[derive(Debug, Deserialize)]
struct Latest {
    version: String,
    /// Devices that are not in here have to build the app. Versions before 0.6.0
    /// look for other files, under another name.
    #[serde(default)]
    updates: HashMap<String, Packed>,
}

#[derive(Debug, Default, Deserialize)]
struct Packed {
    /// Of what comes over the network. The rest is about the file in it.
    size: u64,
    unpacked: u64,
    sha256: String,
}

/// A newer version of the app.
#[derive(Debug, Default)]
pub struct Update {
    pub version: String,
    url: String,
    file: Packed,
}

/// `None` if this is the newest version.
pub async fn check(http: &reqwest::Client) -> Result<Option<Update>> {
    let latest: Latest = http
        .get(LATEST)
        .timeout(Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("read latest.json")?;
    newer(latest, VERSION, &format!("update-{OS}-{ARCH}.br"))
}

fn newer(mut latest: Latest, current: &str, file: &str) -> Result<Option<Update>> {
    let (Some(new), Some(old)) = (parse(&latest.version), parse(current)) else {
        anyhow::bail!("unknown version {:?}", latest.version);
    };
    let Some((name, file)) = latest.updates.remove_entry(file) else {
        return Ok(None);
    };
    Ok((new > old).then(|| Update {
        url: format!("{REPOSITORY}/releases/download/v{}/{name}", latest.version),
        version: latest.version,
        file,
    }))
}

fn parse(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

/// Fetch the new version, unless it is here already. Reports how much of it has
/// arrived, in percent. Whoever comes while it arrives only waits for the end.
pub async fn download(
    http: &reqwest::Client,
    update: &Update,
    path: &Path,
    progress: impl Fn(u8),
) -> Result<()> {
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _turn = ONE_AT_A_TIME.lock().await;
    let expected = &update.file;
    if is_here(path, expected) {
        progress(100);
        return Ok(());
    }
    // Without a place for the file there is no need to fetch it.
    let file = Checked::new(File::create(path)?, expected);
    let mut file = DecompressorWriter::new(file, 1 << 16);
    let mut response = http.get(&update.url).send().await?.error_for_status()?;
    let (mut received, mut told) = (0, 0);
    while let Some(chunk) = timeout(Duration::from_secs(30), response.chunk()).await?? {
        received += chunk.len() as u64;
        ensure!(received <= expected.size, "more data than announced");
        file.write_all(&chunk)?;
        let percent = (received * 100 / expected.size) as u8;
        if percent > told {
            told = percent;
            progress(percent);
        }
    }
    // Whether all of it is there is what the check says.
    let (Ok(file) | Err(file)) = file.into_inner();
    file.finish()?;
    // An antivirus examines a new program when it is opened for the first time.
    // Better now than when the listener waits for it.
    tokio::fs::File::open(path).await?;
    Ok(())
}

fn is_here(path: &Path, expected: &Packed) -> bool {
    let read = |mut file| {
        let mut check = Checked::new(io::sink(), expected);
        io::copy(&mut file, &mut check)?;
        check.finish()
    };
    File::open(path).is_ok_and(|file| read(file).is_ok())
}

/// Passes on the unpacked file, and knows in the end whether it is the right one.
struct Checked<'a, W> {
    to: W,
    expected: &'a Packed,
    size: u64,
    hash: digest::Context,
}

impl<'a, W> Checked<'a, W> {
    fn new(to: W, expected: &'a Packed) -> Self {
        Self {
            to,
            expected,
            size: 0,
            hash: digest::Context::new(&SHA256),
        }
    }

    fn finish(self) -> Result<W> {
        let Packed {
            unpacked, sha256, ..
        } = self.expected;
        ensure!(self.size == *unpacked, "{} of {unpacked} bytes", self.size);
        let hash = self.hash.finish();
        let digits = hash.as_ref().iter().flat_map(|byte| [byte >> 4, byte & 15]);
        let digits = digits.map(|digit| b"0123456789abcdef"[usize::from(digit)]);
        ensure!(digits.eq(sha256.bytes()), "the file is damaged");
        Ok(self.to)
    }
}

impl<W: Write> Write for Checked<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.size += data.len() as u64;
        if self.size > self.expected.unpacked {
            return Err(io::Error::other("more data than announced"));
        }
        self.to.write_all(data)?;
        self.hash.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

/// Where the new version waits until the listener wants it.
pub fn download_path(data: &Path) -> PathBuf {
    data.join(if cfg!(target_os = "android") {
        "update.apk"
    } else {
        "update"
    })
}

/// Delete what an update left behind.
pub fn clean_up(data: &Path) {
    let _ = std::fs::remove_file(download_path(data));
    if let Ok(exe) = std::env::current_exe() {
        for state in ["new", "old"] {
            let _ = std::fs::remove_file(exe.with_extension(state));
        }
    }
}

/// Returns `Ok(false)` if the user cancels. If it succeeds, the system ends
/// this process.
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
        _ => Err(Refused(status).into()),
    }
}

/// Android did not install the new version, for one of the reasons of its
/// `PackageInstaller`.
#[derive(Debug, thiserror::Error)]
#[error("the installer answered {0}")]
pub struct Refused(pub i32);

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

/// Swap the files. The app has to end after that.
#[cfg(not(target_os = "android"))]
pub async fn install(path: &Path) -> Result<bool> {
    let exe = std::env::current_exe()?;
    replace(&exe, path)?;
    let _ = INSTALLED.set(exe);
    Ok(true)
}

/// Where the new version is, once it is installed.
#[cfg(not(target_os = "android"))]
static INSTALLED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// The new version takes over if there is one. By now, this process has saved
/// everything and works no longer with the library.
#[cfg(not(target_os = "android"))]
pub fn start_new() {
    if let Some(exe) = INSTALLED.get()
        && let Err(e) = std::process::Command::new(exe).spawn()
    {
        log::warn!("start the new version: {e}");
    }
}

/// A running program can be renamed but not overwritten. To take its name, the
/// new one has to be on the same drive.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn replace(exe: &Path, new: &Path) -> Result<()> {
    let [next, old] = ["new", "old"].map(|state| exe.with_extension(state));
    let swap = || {
        std::fs::copy(new, &next).context("copy the new version")?;
        // It has to survive a power cut right after it has become the app.
        File::options().write(true).open(&next)?.sync_all()?;
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old).context("set the old version aside")?;
        if let Err(e) = std::fs::rename(&next, exe) {
            std::fs::rename(&old, exe)?;
            return Err(e).context("put the new version in place");
        }
        Ok(())
    };
    swap().inspect_err(|_| _ = std::fs::remove_file(&next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_newer_versions_are_offered() {
        let phone = "update-android-aarch64.br";
        let latest = |version: &str| -> Latest {
            serde_json::from_value(serde_json::json!({
                "version": version,
                "files": {"Sonzeira.apk": {"size": 5, "sha256": ""}},
                "updates": {phone: {"size": 3, "unpacked": 5, "sha256": ""}}
            }))
            .unwrap()
        };
        let offer = |version, file| newer(latest(version), "0.9.1", file);
        for version in ["0.9.0", "0.9.1", "0.8.12"] {
            assert!(offer(version, phone).unwrap().is_none(), "{version}");
        }
        for version in ["0.9.2", "0.10.0", "1.0.0"] {
            let update = offer(version, phone).unwrap().unwrap();
            let end = format!("/releases/download/v{version}/{phone}");
            assert!(update.url.ends_with(&end), "{}", update.url);
        }
        // No build for this system.
        let other = "update-macos-aarch64.br";
        assert!(offer("1.0.0", other).unwrap().is_none());
        for unknown in ["../1.0.0", "1.0", "1.0.0.0", "1.0.x", ""] {
            assert!(offer(unknown, phone).is_err(), "{unknown}");
        }
        // As the releases before 0.6.0 have it.
        let old = r#"{"version": "0.5.0", "files": {}}"#;
        let old = serde_json::from_str(old).unwrap();
        assert!(newer(old, "0.4.0", phone).unwrap().is_none());
    }

    /// Something to download, packed as `scripts/release.sh` does it.
    fn pack(file: &[u8]) -> (Vec<u8>, Packed) {
        let mut packed = Vec::new();
        brotli::BrotliCompress(&mut &*file, &mut packed, &Default::default()).unwrap();
        let hash = digest::digest(&SHA256, file);
        let digits = hash.as_ref().iter().map(|byte| format!("{byte:02x}"));
        let expected = Packed {
            size: packed.len() as u64,
            unpacked: file.len() as u64,
            sha256: digits.collect(),
        };
        (packed, expected)
    }

    /// Answers every request with `body`, and tells how many there were.
    async fn serve(body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", server.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut link, _)) = server.accept().await {
                count.fetch_add(1, Relaxed);
                let _ = link.read(&mut [0; 1 << 12]).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                link.write_all(head.as_bytes()).await.unwrap();
                let _ = link.write_all(&body).await;
            }
        });
        (url, asked)
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sonzeira-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_new_version_is_fetched_once_and_unpacked() {
        let dir = folder("fetch");
        let path = dir.join("new");
        // Too much for a single read, and nothing that packs to almost nothing.
        let app: Vec<_> = (0..300_000_u32)
            .map(|n| (n.wrapping_mul(n) >> 7) as u8)
            .collect();
        let (packed, file) = pack(&app);
        let (url, asked) = serve(packed).await;
        let update = Update {
            version: "1.0.0".into(),
            url,
            file,
        };
        let http = crate::http::client().unwrap();
        let told = std::cell::RefCell::new(Vec::new());
        // The app fetches it, and meanwhile the listener wants it.
        let first = download(&http, &update, &path, |percent| {
            told.borrow_mut().push(percent);
        });
        let second = download(&http, &update, &path, |_| {});
        let (first, second) = tokio::join!(first, second);
        first.unwrap();
        second.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), app);
        let told = told.into_inner();
        assert!(told.is_sorted_by(|a, b| a < b), "{told:?}");
        assert_eq!(told.last(), Some(&100));
        // It is there for the next start of the app too, unless somebody
        // touches it.
        download(&http, &update, &path, |_| {}).await.unwrap();
        assert_eq!(asked.load(Relaxed), 1);
        std::fs::write(&path, &app[1..]).unwrap();
        download(&http, &update, &path, |_| {}).await.unwrap();
        assert_eq!(asked.load(Relaxed), 2);
        assert_eq!(std::fs::read(&path).unwrap(), app);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_file_that_is_not_the_announced_one_is_refused() {
        let dir = folder("refuse");
        let path = dir.join("new");
        let http = crate::http::client().unwrap();
        let (good, _) = pack(b"hello");
        let (other, _) = pack(b"hellO");
        let (short, _) = pack(b"hell");
        let (long, _) = pack(b"hello world");
        let cut = good[..good.len() - 2].to_vec();
        for (what, body) in [
            ("another", other),
            ("shorter", short),
            ("longer", long),
            ("cut off", cut),
            ("not packed", b"hello".to_vec()),
            ("empty", Vec::new()),
        ] {
            let (_, mut file) = pack(b"hello");
            // Only so that the size on the way does not tell already.
            file.size = body.len() as u64;
            let (url, _) = serve(body).await;
            let update = Update {
                version: "1.0.0".into(),
                url,
                file,
            };
            let result = download(&http, &update, &path, |_| {}).await;
            assert!(result.is_err(), "{what}");
            assert!(!is_here(&path, &update.file), "{what}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_new_version_replaces_the_app() {
        let dir = folder("replace");
        let [exe, next, old] =
            ["exe", "new", "old"].map(|state| dir.join("app").with_extension(state));
        let new = download_path(&dir);
        std::fs::write(&exe, "old").unwrap();
        std::fs::write(&new, "hello").unwrap();
        replace(&exe, &new).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "hello");
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
        // Without a new version the app stays as it is.
        std::fs::remove_file(&new).unwrap();
        assert!(replace(&exe, &new).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "hello");
        assert!(!next.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
