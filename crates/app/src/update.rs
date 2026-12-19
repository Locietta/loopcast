//! Portable builds follow stable GitHub releases. A verified update is applied
//! only after the GUI has exited, never while a room is active.
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use ring::digest::{SHA256, digest};
use semver::Version;
use serde::Deserialize;
use tokio::sync::watch;

#[path = "update/install.rs"]
mod install;

const MIRROR_API: &str = "https://relay.wg.locietta.xyz/releases/latest.json";
const MIRROR_DOWNLOAD: &str = "https://relay.wg.locietta.xyz/releases";
const GITHUB_API: &str = "https://api.github.com/repos/Locietta/loopcast/releases/latest";
const GITHUB_DOWNLOAD: &str = "https://github.com/Locietta/loopcast/releases/download";
const MAX_ARCHIVE: usize = 160 * 1024 * 1024;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: usize,
    digest: Option<String>,
}

struct Package {
    version: Version,
    url: String,
    size: usize,
    sha256: String,
}

#[derive(Clone, Copy)]
struct UpdateSource {
    name: &'static str,
    api: &'static str,
    download_base: &'static str,
    direct: bool,
    connect_timeout: Duration,
    timeout: Duration,
}

const MIRROR_SOURCE: UpdateSource = UpdateSource {
    name: "cachy mirror",
    api: MIRROR_API,
    download_base: MIRROR_DOWNLOAD,
    // EasyTier intranet hosts must bypass public system proxies and fail fast off-mesh.
    direct: true,
    connect_timeout: Duration::from_secs(4),
    timeout: Duration::from_secs(120),
};

const GITHUB_SOURCE: UpdateSource = UpdateSource {
    name: "GitHub Releases",
    api: GITHUB_API,
    download_base: GITHUB_DOWNLOAD,
    direct: false,
    connect_timeout: Duration::from_secs(15),
    timeout: Duration::from_secs(300),
};

impl Release {
    fn newer_than(self, current: &Version, download_base: &str) -> Result<Option<Package>> {
        if self.draft || self.prerelease {
            return Ok(None);
        }
        let tag = self.tag_name;
        let version = Version::parse(tag.strip_prefix('v').context("invalid version tag")?)?;
        if !version.pre.is_empty() || !version.build.is_empty() || version.cmp_precedence(current).is_le() {
            return Ok(None);
        }
        let name = format!("loopcast-{tag}-windows-x64.7z");
        // Download from the pinned base URL rather than an API-supplied URL;
        // the manifest's digest still authenticates the bytes.
        let url = format!("{download_base}/{tag}/{name}");
        let asset = self
            .assets
            .into_iter()
            .find(|a| a.name == name)
            .context("missing Windows 7z archive")?;
        ensure!((1..=MAX_ARCHIVE).contains(&asset.size), "unexpected release asset size");
        let hash = asset
            .digest
            .as_deref()
            .and_then(|s| s.strip_prefix("sha256:"))
            .context("missing release SHA-256")?;
        ensure!(
            hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid release SHA-256"
        );
        Ok(Some(Package {
            version,
            url,
            size: asset.size,
            sha256: hash.to_ascii_lowercase(),
        }))
    }
}

fn verify(data: &[u8], package: &Package) -> Result<()> {
    use std::fmt::Write;
    ensure!(data.len() == package.size, "incomplete download");
    let mut hash = String::with_capacity(64);
    for byte in digest(&SHA256, data).as_ref() {
        write!(hash, "{byte:02x}")?;
    }
    ensure!(hash == package.sha256, "release SHA-256 mismatch");
    Ok(())
}

async fn fetch(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    ensure!(
        response.content_length().is_none_or(|n| n <= limit as u64),
        "response too large"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= limit - bytes.len(), "response too large");
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn check_source(source: UpdateSource, current: &Version, state: &watch::Sender<Status>) -> Result<Status> {
    let mut builder = Client::builder()
        .https_only(true)
        .user_agent(concat!("Loopcast/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(source.connect_timeout)
        .timeout(source.timeout);
    if source.direct {
        builder = builder.no_proxy();
    }
    let client = builder.build()?;
    let release: Release = serde_json::from_slice(&fetch(&client, source.api, 1024 * 1024).await?)?;
    let Some(package) = release.newer_than(current, source.download_base)? else {
        return Ok(Status::Current);
    };
    state.send_replace(Status::Downloading);
    let bytes = fetch(&client, &package.url, package.size).await?;
    verify(&bytes, &package)?;
    log::info!("verified update {} from {}", package.version, source.name);
    Ok(Status::Ready(package.version, Arc::new(bytes)))
}

async fn check_with<F, Fut>(state: &watch::Sender<Status>, mut probe: F) -> Result<Status>
where
    F: FnMut(UpdateSource) -> Fut,
    Fut: std::future::Future<Output = Result<Status>>,
{
    match probe(MIRROR_SOURCE).await {
        Ok(ready @ Status::Ready(..)) => Ok(ready),
        Ok(Status::Current) => {
            // Best-effort check against GitHub in case the mirror lags a fresh tag;
            // never fail if GitHub is blocked when the intranet mirror already succeeded.
            match probe(GITHUB_SOURCE).await {
                Ok(ready @ Status::Ready(..)) => Ok(ready),
                _ => Ok(Status::Current),
            }
        }
        Ok(other) => Ok(other),
        Err(mirror_err) => {
            log::debug!(
                "{} check unavailable ({mirror_err}); falling back to GitHub",
                MIRROR_SOURCE.name
            );
            state.send_replace(Status::Checking);
            probe(GITHUB_SOURCE).await
        }
    }
}

async fn check(current: &Version, state: &watch::Sender<Status>) -> Result<Status> {
    check_with(state, |source| check_source(source, current, state)).await
}

#[derive(Clone)]
pub enum Status {
    Development,
    Scoop,
    Idle,
    Checking,
    Downloading,
    Current,
    Failed,
    Ready(Version, Arc<Vec<u8>>),
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Development => "开发版",
            Self::Scoop => "由 Scoop 管理",
            Self::Idle => "检查并更新",
            Self::Checking => "检查中…",
            Self::Downloading => "下载中…",
            Self::Current => "已是最新版",
            Self::Failed => "更新失败，重试",
            Self::Ready(..) => "退出后安装",
        }
    }
}

#[derive(Clone, Copy)]
enum Request {
    Disabled,
    Automatic,
    Manual,
}

#[derive(Clone)]
pub struct Updater {
    request: watch::Sender<Request>,
    pub status: watch::Receiver<Status>,
    restart: Arc<AtomicBool>,
}

fn managed(dir: &Path) -> bool {
    dir.join("install.json").exists() || dir.join("scoop-manifest.json").exists() || dir.join("manifest.json").exists()
}

impl Updater {
    pub fn start(rt: &tokio::runtime::Handle, enabled: bool) -> Self {
        let (request, mut requests) = watch::channel(if enabled { Request::Automatic } else { Request::Disabled });
        let (state, status) = watch::channel(Status::Idle);
        let this = Self {
            request,
            status,
            restart: Arc::default(),
        };
        let Ok(exe) = std::env::current_exe() else { return this };
        if cfg!(debug_assertions) || exe.file_name().is_none_or(|f| !f.eq_ignore_ascii_case("loopcast.exe")) {
            state.send_replace(Status::Development);
        } else if exe.parent().is_none_or(managed) {
            state.send_replace(Status::Scoop);
        } else {
            rt.spawn(async move {
                let current = Version::parse(VERSION).expect("Cargo version");
                let mut automatic = enabled;
                loop {
                    let request = *requests.borrow_and_update();
                    match request {
                        Request::Disabled => automatic = false,
                        Request::Automatic => automatic = true,
                        Request::Manual => {}
                    }
                    if matches!(request, Request::Disabled) {
                        state.send_replace(Status::Idle);
                    } else {
                        state.send_replace(Status::Checking);
                        let result = tokio::select! {
                            changed=requests.changed()=>{if changed.is_err(){break} continue},
                            result=check(&current, &state)=>result,
                        };
                        let outcome = result.unwrap_or_else(|e| {
                            // Avoid redirect URLs and temporary asset query strings in logs.
                            if let Some(http) = e.downcast_ref::<reqwest::Error>() {
                                log::warn!(
                                    "update request failed: status {:?}, timeout {}",
                                    http.status(),
                                    http.is_timeout()
                                );
                            } else {
                                log::warn!("update failed: {e}");
                            }
                            Status::Failed
                        });
                        state.send_replace(outcome);
                    }
                    let periodic = automatic && !matches!(*state.borrow(), Status::Ready(..));
                    tokio::select! {
                        changed=requests.changed()=>if changed.is_err(){break},
                        _=tokio::time::sleep(Duration::from_secs(6*3600)), if periodic=>{}
                    }
                }
            });
        }
        this
    }

    pub fn enable(&self, on: bool) {
        self.request
            .send_replace(if on { Request::Automatic } else { Request::Disabled });
    }

    pub fn check_now(&self) {
        self.request.send_replace(Request::Manual);
    }

    pub fn restart_on_exit(&self) {
        self.restart.store(true, Ordering::Relaxed);
    }

    pub fn finish(&self) -> Result<()> {
        let restart = self.restart.load(Ordering::Relaxed);
        let exe = std::env::current_exe()?;
        let dir = exe.parent().context("missing app directory")?;
        if !matches!(*self.request.borrow(), Request::Disabled)
            && let Status::Ready(version, bytes) = &*self.status.borrow()
        {
            ensure!(!managed(dir), "installation is now managed by Scoop");
            match install::apply(dir, bytes) {
                Ok(()) => log::info!("installed Loopcast {version}"),
                Err(e) => {
                    log::error!("could not install {version}: {e:#}");
                    // Never relaunch a potentially half-replaced directory when
                    // rollback failed; leave the recovery folder path in the log.
                    if restart && e.downcast_ref::<install::IncompleteRollback>().is_none() {
                        relaunch(&exe, "--update-failed")?;
                    }
                    return Err(e);
                }
            }
        }
        if restart {
            relaunch(&exe, "--updated")?;
        }
        Ok(())
    }
}

fn relaunch(exe: &Path, flag: &str) -> Result<()> {
    std::process::Command::new(exe)
        .arg(flag)
        .arg(std::process::id().to_string())
        .spawn()?;
    Ok(())
}

// Let the old instance release the desktop mutex and the invitation pipe.
pub fn wait_for_previous() -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    let mut args = std::env::args_os().skip(1);
    let Some(flag) = args.next() else { return false };
    if flag != "--updated" && flag != "--update-failed" {
        return false;
    }
    if let Some(pid) = args.next().and_then(|v| v.to_str()?.parse::<u32>().ok()) {
        // SAFETY: only request wait access, and close the handle we own.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if !process.is_null() {
                WaitForSingleObject(process, 10000);
                CloseHandle(process);
            }
        }
    }
    flag == "--update-failed"
}

#[cfg(test)]
#[path = "update/tests.rs"]
mod tests;
