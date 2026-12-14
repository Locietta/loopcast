use super::*;
use std::{
    fs,
    io::{Cursor, Write},
    os::windows::process::CommandExt,
    process::{Command, Stdio},
};
use zip::{ZipWriter, write::SimpleFileOptions};

fn release() -> Release {
    Release {
        tag_name: "v0.3.0".into(),
        draft: false,
        prerelease: false,
        assets: vec![Asset {
            name: "loopcast-v0.3.0-windows-x64.zip".into(),
            size: 3,
            digest: Some("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()),
            browser_download_url: format!("{DOWNLOAD}/v0.3.0/loopcast-v0.3.0-windows-x64.zip"),
        }],
    }
}

#[test]
fn accepts_only_newer_stable_releases_with_verified_assets() -> Result<()> {
    let old = Version::parse("0.3.0-rc.2")?;
    let package = release().newer_than(&old)?.unwrap();
    verify(b"abc", &package)?;
    assert!(verify(b"abd", &package).is_err());
    assert!(verify(b"ab", &package).is_err());
    assert!(release().newer_than(&package.version)?.is_none());
    assert!(release().newer_than(&Version::new(1, 0, 0))?.is_none());
    let mut r = release();
    r.prerelease = true;
    assert!(r.newer_than(&old)?.is_none());
    let mut r = release();
    r.tag_name = "v0.4.0-beta.1".into();
    assert!(r.newer_than(&old)?.is_none());
    let mut r = release();
    r.assets[0].browser_download_url.push_str(".bad");
    assert!(r.newer_than(&old).is_err());
    let mut r = release();
    r.assets[0].digest = None;
    assert!(r.newer_than(&old).is_err());
    Ok(())
}

fn bundle(last: &str) -> Result<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for name in [
        "README.md",
        "LICENSE-APACHE",
        "LICENSE-MIT",
        "LICENSE.md",
        "loopcast-cli.exe",
        last,
    ] {
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(b"MZnew")?;
    }
    Ok(zip.finish()?.into_inner())
}

#[test]
fn invalid_archive_and_blocked_destination_leave_install_intact() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    fs::write(dir.join("README.md"), b"original")?;
    fs::write(dir.join("loopcast.exe"), b"MZold")?;
    assert!(install::apply(dir, &bundle("../outside")?).is_err());
    fs::create_dir(dir.join("loopcast-cli.exe"))?;
    assert!(install::apply(dir, &bundle("loopcast.exe")?).is_err());
    assert_eq!(fs::read(dir.join("README.md"))?, b"original");
    assert_eq!(fs::read(dir.join("loopcast.exe"))?, b"MZold");
    assert!(!dir.join("LICENSE.md").exists());
    assert!(!managed(dir));
    fs::write(dir.join("install.json"), b"{}")?;
    assert!(managed(dir));
    Ok(())
}

#[test]
fn replaces_running_windows_image_preserving_portable_data() -> Result<()> {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    fs::create_dir(dir.join("config"))?;
    fs::write(dir.join("config/config.toml"), b"keep")?;
    let app = dir.join("loopcast.exe");
    // A Windows image waiting for EOF gives the same file locking semantics as the GUI.
    let sort = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/sort.exe");
    fs::copy(&sort, &app)?;
    let mut child = Command::new(&app)
        .creation_flags(0x08000000)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let result = install::apply(dir, &bundle("loopcast.exe")?);
    let running = child.try_wait()?.is_none();
    child.wait()?;
    assert!(running);
    result?;
    assert_eq!(fs::read(&app)?, b"MZnew");
    assert_eq!(fs::read(dir.join(".loopcast-previous.exe"))?, fs::read(sort)?);
    assert_eq!(fs::read(dir.join("config/config.toml"))?, b"keep");
    Ok(())
}

#[tokio::test]
#[ignore = "downloads the current public stable release into an isolated directory"]
async fn portable_update_from_github() -> Result<()> {
    let (state, _rx) = watch::channel(Status::Idle);
    let Status::Ready(version, bytes) = check(&Version::new(0, 1, 0), &state).await? else {
        anyhow::bail!("expected a newer stable release");
    };
    let root = tempfile::tempdir()?;
    install::apply(root.path(), &bytes)?;
    assert!(root.path().join("loopcast.exe").is_file());
    println!("Verified and installed {version} ({} bytes)", bytes.len());
    Ok(())
}
