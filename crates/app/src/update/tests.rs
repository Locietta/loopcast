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
        }],
    }
}

#[test]
fn accepts_only_newer_stable_releases_with_verified_assets() -> Result<()> {
    let old = Version::parse("0.3.0-rc.2")?;
    let package = release().newer_than(&old)?.unwrap();
    assert_eq!(
        package.url,
        format!("{DOWNLOAD}/v0.3.0/loopcast-v0.3.0-windows-x64.zip")
    );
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
    r.assets[0].name.push_str(".bad");
    assert!(r.newer_than(&old).is_err());
    let mut r = release();
    r.assets[0].size = MAX_ZIP + 1;
    assert!(r.newer_than(&old).is_err());
    let mut r = release();
    r.assets[0].digest = Some("sha256:abc".into());
    assert!(r.newer_than(&old).is_err());
    let mut r = release();
    r.assets[0].digest = None;
    assert!(r.newer_than(&old).is_err());
    Ok(())
}

fn archive(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        zip.start_file(
            *name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        zip.write_all(data)?;
    }
    Ok(zip.finish()?.into_inner())
}

// The v0.3.0 layout, which v0.3.0 updaters still require verbatim.
fn bundle(last: &str) -> Result<Vec<u8>> {
    archive(&[
        ("README.md", b"MZnew"),
        ("LICENSE-APACHE", b"MZnew"),
        ("LICENSE-MIT", b"MZnew"),
        ("LICENSE.md", b"MZnew"),
        ("loopcast-cli.exe", b"MZnew"),
        (last, b"MZnew"),
    ])
}

fn installed() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("README.md"), b"original")?;
    fs::write(root.path().join("loopcast.exe"), b"MZold")?;
    fs::create_dir(root.path().join("config"))?;
    fs::write(root.path().join("config/config.toml"), b"keep")?;
    Ok(root)
}

fn listing(dir: &std::path::Path) -> Result<Vec<String>> {
    let mut names = fs::read_dir(dir)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

fn assert_untouched(dir: &std::path::Path) -> Result<()> {
    assert_eq!(listing(dir)?, ["README.md", "config", "loopcast.exe"]);
    assert_eq!(fs::read(dir.join("README.md"))?, b"original");
    assert_eq!(fs::read(dir.join("loopcast.exe"))?, b"MZold");
    assert_eq!(fs::read(dir.join("config/config.toml"))?, b"keep");
    Ok(())
}

#[test]
fn rejects_unsafe_or_incomplete_archives_without_touching_install() -> Result<()> {
    let root = installed()?;
    let dir = root.path();
    let app: (&str, &[u8]) = ("loopcast.exe", b"MZnew");
    let mut cases = vec![
        // Missing app, or executables that are not PE images.
        vec![("README.md", &b"new"[..])],
        vec![("loopcast.exe", b"not a binary")],
        vec![app, ("helper.DLL", b"text")],
        vec![app, ("loopcast-cli.exe", b"")],
        // NTFS names are case-insensitive.
        vec![app, ("README.md", b"a"), ("readme.MD", b"b")],
        vec![app, ("LOOPCAST.EXE", b"MZnew")],
    ];
    // Zip Slip, subdirectories, Windows device aliases and alternate streams.
    for name in [
        "../outside",
        "..",
        "/root.txt",
        "C:/root.txt",
        "C:root.txt",
        "docs/readme.txt",
        r"docs\readme.txt",
        r"..\outside",
        "notes.txt:stream",
        "nul",
        "CON.txt",
        "com1.log",
        "COM¹.txt",
        "LPT².log",
        "trailing.",
        "trailing ",
        "bad\u{1}name",
        "bad\0name",
        "wild*card",
    ] {
        cases.push(vec![app, (name, b"x")]);
    }
    // Portable data, updater state and package-manager markers.
    for name in [
        "config",
        "Logs",
        "profiles",
        ".loopcast-previous.exe",
        ".LOOPCAST-update-x",
        "install.json",
        "manifest.json",
        "scoop-manifest.json",
    ] {
        cases.push(vec![app, (name, b"x")]);
    }
    for entries in &cases {
        // Some names are refused by the ZIP writer itself; that is fine too.
        let Ok(bytes) = archive(entries) else { continue };
        assert!(install::apply(dir, &bytes).is_err(), "accepted {entries:?}");
        assert_untouched(dir)?;
    }

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_directory("docs/", SimpleFileOptions::default())?;
    zip.start_file("loopcast.exe", SimpleFileOptions::default())?;
    zip.write_all(b"MZnew")?;
    assert!(install::apply(dir, &zip.finish()?.into_inner()).is_err());
    assert_untouched(dir)?;

    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.add_symlink("README.md", "../outside", SimpleFileOptions::default())?;
    zip.start_file("loopcast.exe", SimpleFileOptions::default())?;
    zip.write_all(b"MZnew")?;
    assert!(install::apply(dir, &zip.finish()?.into_inner()).is_err());
    assert_untouched(dir)?;

    // Exact duplicate raw filenames coalesced by the ZIP central directory.
    // ZipWriter refuses duplicates directly, so patch a distinct name in-place
    // (ZIP CRC covers file payload only, not the filename bytes).
    let mut dup = archive(&[("loopcast.exe", b"MZnew"), ("README.md", b"one"), ("README.m1", b"two")])?;
    let needle = b"README.m1";
    let mut i = 0;
    while i + needle.len() <= dup.len() {
        if &dup[i..i + needle.len()] == needle {
            dup[i..i + needle.len()].copy_from_slice(b"README.md");
            i += needle.len();
        } else {
            i += 1;
        }
    }
    assert!(install::apply(dir, &dup).is_err());
    assert_untouched(dir)?;

    let names: Vec<_> = (0..256).map(|i| format!("{i}.txt")).collect();
    let mut entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
    entries.push(app);
    assert!(install::apply(dir, &archive(&entries)?).is_err());
    assert_untouched(dir)?;

    assert!(!managed(dir));
    fs::write(dir.join("install.json"), b"{}")?;
    assert!(managed(dir));
    Ok(())
}

#[test]
fn installs_any_flat_layout_with_the_app() -> Result<()> {
    // Fewer files than v0.3.0 shipped.
    let root = installed()?;
    let dir = root.path();
    install::apply(dir, &archive(&[("loopcast.exe", b"MZnew")])?)?;
    assert_eq!(fs::read(dir.join("loopcast.exe"))?, b"MZnew");
    assert_eq!(fs::read(dir.join(".loopcast-previous.exe"))?, b"MZold");
    assert_eq!(fs::read(dir.join("README.md"))?, b"original");
    assert_eq!(fs::read(dir.join("config/config.toml"))?, b"keep");

    // Extra documents, empty files and DLLs, in any order.
    install::apply(
        dir,
        &archive(&[
            ("loopcast.exe", b"MZnewer"),
            ("README.md", b"docs"),
            ("NOTICE", b""),
            ("第三方许可.txt", b"licenses"),
            ("helper.dll", b"MZdll"),
        ])?,
    )?;
    assert_eq!(fs::read(dir.join("loopcast.exe"))?, b"MZnewer");
    assert_eq!(fs::read(dir.join(".loopcast-previous.exe"))?, b"MZnew");
    assert_eq!(fs::read(dir.join("README.md"))?, b"docs");
    assert_eq!(fs::read(dir.join("NOTICE"))?, b"");
    assert_eq!(fs::read(dir.join("第三方许可.txt"))?, b"licenses");
    assert_eq!(fs::read(dir.join("helper.dll"))?, b"MZdll");
    assert_eq!(fs::read(dir.join("config/config.toml"))?, b"keep");
    assert!(
        !listing(dir)?.iter().any(|n| n.starts_with(".loopcast-update-")),
        "staging directory left behind"
    );

    // The v0.3.0 layout still installs.
    install::apply(dir, &bundle("loopcast.exe")?)?;
    assert_eq!(fs::read(dir.join("LICENSE.md"))?, b"MZnew");
    Ok(())
}

#[test]
fn failed_install_rolls_back_every_file() -> Result<()> {
    for blocked in ["loopcast-cli.exe", "loopcast.exe"] {
        let root = installed()?;
        let dir = root.path();
        fs::write(dir.join("loopcast-cli.exe"), b"MZcli")?;
        fs::remove_file(dir.join(blocked))?;
        fs::create_dir(dir.join(blocked))?;
        // The app comes first in the archive but is still installed last.
        let result = install::apply(
            dir,
            &archive(&[
                ("loopcast.exe", b"MZnew"),
                ("README.md", b"new"),
                ("LICENSE-MIT", b"new"),
                ("loopcast-cli.exe", b"MZnew"),
                ("extra.txt", b"new"),
            ])?,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(dir.join("README.md"))?, b"original");
        assert!(dir.join(blocked).is_dir());
        if blocked == "loopcast.exe" {
            assert_eq!(fs::read(dir.join("loopcast-cli.exe"))?, b"MZcli");
        } else {
            assert_eq!(fs::read(dir.join("loopcast.exe"))?, b"MZold");
        }
        assert_eq!(
            listing(dir)?,
            ["README.md", "config", "loopcast-cli.exe", "loopcast.exe"]
        );
    }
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
