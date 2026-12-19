use super::*;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod, SourceReader};
use std::{
    fs,
    io::Cursor,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
};

fn release() -> Release {
    Release {
        tag_name: "v0.3.0".into(),
        draft: false,
        prerelease: false,
        assets: vec![Asset {
            name: "loopcast-v0.3.0-windows-x64.7z".into(),
            size: 3,
            digest: Some("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()),
        }],
    }
}

#[test]
fn accepts_only_newer_stable_releases_with_verified_assets() -> Result<()> {
    let old = Version::parse("0.3.0-rc.2")?;
    let package = release().newer_than(&old, GITHUB_DOWNLOAD)?.unwrap();
    assert_eq!(
        package.url,
        format!("{GITHUB_DOWNLOAD}/v0.3.0/loopcast-v0.3.0-windows-x64.7z")
    );
    let mirror_pkg = release().newer_than(&old, MIRROR_DOWNLOAD)?.unwrap();
    assert_eq!(
        mirror_pkg.url,
        format!("{MIRROR_DOWNLOAD}/v0.3.0/loopcast-v0.3.0-windows-x64.7z")
    );
    verify(b"abc", &package)?;
    assert!(verify(b"abd", &package).is_err());
    assert!(verify(b"ab", &package).is_err());
    assert!(release().newer_than(&package.version, GITHUB_DOWNLOAD)?.is_none());
    assert!(release().newer_than(&Version::new(1, 0, 0), GITHUB_DOWNLOAD)?.is_none());
    let mut r = release();
    r.prerelease = true;
    assert!(r.newer_than(&old, GITHUB_DOWNLOAD)?.is_none());
    let mut r = release();
    r.tag_name = "v0.4.0-beta.1".into();
    assert!(r.newer_than(&old, GITHUB_DOWNLOAD)?.is_none());
    let mut r = release();
    r.assets[0].name.push_str(".bad");
    assert!(r.newer_than(&old, GITHUB_DOWNLOAD).is_err());
    let mut r = release();
    r.assets[0].size = MAX_ARCHIVE + 1;
    assert!(r.newer_than(&old, GITHUB_DOWNLOAD).is_err());
    let mut r = release();
    r.assets[0].digest = Some("sha256:abc".into());
    assert!(r.newer_than(&old, GITHUB_DOWNLOAD).is_err());
    let mut r = release();
    r.assets[0].digest = None;
    assert!(r.newer_than(&old, GITHUB_DOWNLOAD).is_err());
    Ok(())
}

#[tokio::test]
async fn mirror_fallback_prefers_cachy_and_tolerates_blocked_github() {
    let v = Version::new(0, 5, 0);
    let (state, _rx) = watch::channel(Status::Checking);

    // 1. Mirror ready skips GitHub entirely.
    let mut called_github = false;
    let res = check_with(&state, |source| {
        let v = v.clone();
        if source.api == GITHUB_API {
            called_github = true;
        }
        async move {
            if source.api == MIRROR_API {
                Ok(Status::Ready(v, Arc::new(vec![1])))
            } else {
                Err(anyhow::anyhow!("should not be called"))
            }
        }
    })
    .await;
    assert!(!called_github);
    assert!(matches!(res, Ok(Status::Ready(ver, _)) if ver == v));

    // 2. Mirror current + blocked GitHub stays Current (never Failed).
    let res = check_with(&state, |source| async move {
        if source.api == MIRROR_API {
            Ok(Status::Current)
        } else {
            Err(anyhow::anyhow!("github blocked"))
        }
    })
    .await;
    assert!(matches!(res, Ok(Status::Current)));

    // 3. Mirror current + newer release on GitHub adopts GitHub.
    let res = check_with(&state, |source| {
        let v = v.clone();
        async move {
            if source.api == MIRROR_API {
                Ok(Status::Current)
            } else {
                Ok(Status::Ready(v, Arc::new(vec![2])))
            }
        }
    })
    .await;
    assert!(matches!(res, Ok(Status::Ready(ver, _)) if ver == v));

    // 4. Off-mesh mirror failure falls back to GitHub.
    let res = check_with(&state, |source| async move {
        if source.api == MIRROR_API {
            Err(anyhow::anyhow!("off-mesh"))
        } else {
            Ok(Status::Current)
        }
    })
    .await;
    assert!(matches!(res, Ok(Status::Current)));

    // 5. Both failing propagates error.
    let res = check_with(&state, |source| async move {
        if source.api == MIRROR_API {
            Err(anyhow::anyhow!("off-mesh"))
        } else {
            Err(anyhow::anyhow!("github down"))
        }
    })
    .await;
    assert!(res.is_err());
}

#[tokio::test]
#[ignore = "downloads the current release from the EasyTier cachy mirror into memory"]
async fn live_cachy_mirror_serves_verified_release() -> Result<()> {
    let (state, _rx) = watch::channel(Status::Checking);
    let old = Version::parse("0.0.1")?;
    let status = check_source(MIRROR_SOURCE, &old, &state).await?;
    let Status::Ready(version, bytes) = status else {
        anyhow::bail!("expected Ready from cachy mirror");
    };
    assert!(version >= Version::new(0, 4, 0));
    assert!(!bytes.is_empty());
    Ok(())
}

fn archive_with(entries: Vec<(ArchiveEntry, Option<&[u8]>)>) -> Result<Vec<u8>> {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new()))?;
    writer.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
    for (entry, data) in entries {
        writer.push_archive_entry(entry, data.map(Cursor::new))?;
    }
    Ok(writer.finish()?.into_inner())
}

fn archive(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let items = entries
        .iter()
        .map(|&(name, data)| {
            let mut entry = ArchiveEntry::new_file(name);
            entry.has_stream = !data.is_empty();
            let reader = (!data.is_empty()).then_some(data);
            (entry, reader)
        })
        .collect();
    archive_with(items)
}

fn solid_archive(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new()))?;
    let mut meta = Vec::with_capacity(entries.len());
    let mut readers = Vec::with_capacity(entries.len());
    for &(name, data) in entries {
        let mut entry = ArchiveEntry::new_file(name);
        entry.has_stream = !data.is_empty();
        meta.push(entry);
        readers.push(SourceReader::new(Cursor::new(data)));
    }
    writer.push_archive_entries(meta, readers)?;
    Ok(writer.finish()?.into_inner())
}

fn bundle(last: &str) -> Result<Vec<u8>> {
    archive(&[
        ("README.md", b"MZnew"),
        ("LICENSE-APACHE", b"MZnew"),
        ("LICENSE-MIT", b"MZnew"),
        ("loopcast-cli.exe", b"MZnew"),
        (last, b"MZnew"),
    ])
}

/// Builds a minimal valid 7z archive whose header declares a single file with
/// `declared_size` uncompressed bytes backed by a tiny COPY stream.
fn declared_size_bomb(declared_size: u64) -> Vec<u8> {
    fn push_var_u64(out: &mut Vec<u8>, value: u64) {
        if value < 0x80 {
            out.push(value as u8);
            return;
        }
        out.push(0xFF);
        out.extend_from_slice(&value.to_le_bytes());
    }

    let payload = b"MZ";
    let mut header = Vec::new();
    header.push(0x01); // kHeader
    header.push(0x04); // kMainStreamsInfo
    // PackInfo
    header.push(0x06); // kPackInfo
    push_var_u64(&mut header, 0); // pack_pos
    push_var_u64(&mut header, 1); // num_pack_streams
    header.push(0x09); // kSize
    push_var_u64(&mut header, payload.len() as u64);
    header.push(0x00); // kEnd PackInfo
    // UnpackInfo
    header.push(0x07); // kUnpackInfo
    header.push(0x0B); // kFolder
    push_var_u64(&mut header, 1); // num_folders
    header.push(0x00); // external = false
    push_var_u64(&mut header, 1); // num_coders
    header.push(0x01); // id_size=1, simple, no attributes
    header.push(0x00); // COPY method ID
    header.push(0x0C); // kCodersUnpackSize
    push_var_u64(&mut header, declared_size);
    header.push(0x00); // kEnd UnpackInfo
    header.push(0x00); // kEnd MainStreamsInfo
    // FilesInfo
    header.push(0x05); // kFilesInfo
    push_var_u64(&mut header, 1); // num_files
    header.push(0x11); // kName
    let mut name_bytes = vec![0x00]; // external = false
    for unit in "loopcast.exe".encode_utf16().chain([0u16]) {
        name_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    push_var_u64(&mut header, name_bytes.len() as u64);
    header.extend_from_slice(&name_bytes);
    header.push(0x00); // kEnd FilesInfo
    header.push(0x00); // kEnd Header

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
        !crc
    }

    let header_crc = crc32(&header);
    let mut start_header = Vec::with_capacity(20);
    start_header.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    start_header.extend_from_slice(&(header.len() as u64).to_le_bytes());
    start_header.extend_from_slice(&header_crc.to_le_bytes());
    let start_crc = crc32(&start_header);

    let mut bytes = Vec::with_capacity(32 + payload.len() + header.len());
    bytes.extend_from_slice(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04]);
    bytes.extend_from_slice(&start_crc.to_le_bytes());
    bytes.extend_from_slice(&start_header);
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(&header);
    bytes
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
        // Exact and case-insensitive duplicates (NTFS is case-insensitive).
        vec![app, ("README.md", b"a"), ("README.md", b"b")],
        vec![app, ("README.md", b"a"), ("readme.MD", b"b")],
        vec![app, ("LOOPCAST.EXE", b"MZnew")],
    ];
    // Path traversal, subdirectories, Windows device aliases and alternate streams.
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
        let Ok(bytes) = archive(entries) else { continue };
        assert!(install::apply(dir, &bytes).is_err(), "accepted {entries:?}");
        assert_untouched(dir)?;
    }

    // Directory entry.
    let dir_archive = archive_with(vec![
        (ArchiveEntry::new_directory("docs"), None),
        (ArchiveEntry::new_file("loopcast.exe"), Some(b"MZnew")),
    ])?;
    assert!(install::apply(dir, &dir_archive).is_err());
    assert_untouched(dir)?;

    // Windows reparse point / symlink attribute.
    let mut win_symlink = ArchiveEntry::new_file("README.md");
    win_symlink.has_windows_attributes = true;
    win_symlink.windows_attributes = 0x0400;
    let win_symlink_archive = archive_with(vec![
        (win_symlink, Some(b"../outside")),
        (ArchiveEntry::new_file("loopcast.exe"), Some(b"MZnew")),
    ])?;
    assert!(install::apply(dir, &win_symlink_archive).is_err());
    assert_untouched(dir)?;

    // Unix symlink mode stored in high 16 bits of Windows attributes (7-Zip convention).
    let mut unix_symlink = ArchiveEntry::new_file("README.md");
    unix_symlink.has_windows_attributes = true;
    unix_symlink.windows_attributes = 0x8000 | (0o120777 << 16);
    let unix_symlink_archive = archive_with(vec![
        (unix_symlink, Some(b"../outside")),
        (ArchiveEntry::new_file("loopcast.exe"), Some(b"MZnew")),
    ])?;
    assert!(install::apply(dir, &unix_symlink_archive).is_err());
    assert_untouched(dir)?;

    // Anti-item entry.
    let mut anti = ArchiveEntry::new_file("README.md");
    anti.is_anti_item = true;
    anti.has_stream = false;
    let anti_archive = archive_with(vec![
        (anti, None),
        (ArchiveEntry::new_file("loopcast.exe"), Some(b"MZnew")),
    ])?;
    assert!(install::apply(dir, &anti_archive).is_err());
    assert_untouched(dir)?;

    // Entry count limit (> 256 entries).
    let names: Vec<_> = (0..256).map(|i| format!("{i}.txt")).collect();
    let mut entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
    entries.push(app);
    assert!(install::apply(dir, &archive(&entries)?).is_err());
    assert_untouched(dir)?;

    // Decompression bomb (> 256 MiB total extracted size) rejected before extraction.
    let bomb = declared_size_bomb(256 * 1024 * 1024 + 1);
    assert!(install::apply(dir, &bomb).is_err());
    assert_untouched(dir)?;

    // Truncated stream (declared size larger than packed payload) rejected.
    let truncated = declared_size_bomb(1024);
    assert!(install::apply(dir, &truncated).is_err());
    assert_untouched(dir)?;

    assert!(!managed(dir));
    fs::write(dir.join("install.json"), b"{}")?;
    assert!(managed(dir));
    Ok(())
}

#[test]
fn installs_any_flat_layout_with_the_app() -> Result<()> {
    // Minimal archive with only loopcast.exe.
    let root = installed()?;
    let dir = root.path();
    install::apply(dir, &archive(&[("loopcast.exe", b"MZnew")])?)?;
    assert_eq!(fs::read(dir.join("loopcast.exe"))?, b"MZnew");
    assert_eq!(fs::read(dir.join(".loopcast-previous.exe"))?, b"MZold");
    assert_eq!(fs::read(dir.join("README.md"))?, b"original");
    assert_eq!(fs::read(dir.join("config/config.toml"))?, b"keep");

    // Solid LZMA2 archive with extra documents, empty files, Unicode names, and DLLs.
    install::apply(
        dir,
        &solid_archive(&[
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

#[test]
fn decodes_real_7z_cli_solid_lzma2_bcj2_and_rejects_encrypted() -> Result<()> {
    if Command::new("7z")
        .arg("--help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_err()
    {
        eprintln!("skipping 7z.exe interoperability test: 7z not found on PATH");
        return Ok(());
    }

    let work = tempfile::tempdir()?;
    let src = work.path().join("src");
    fs::create_dir(&src)?;
    let system32 = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    // Two real x64 PE images trigger 7-Zip's solid BCJ2 + LZMA2 + LZMA filter chain.
    let exe_a = fs::read(system32.join("cmd.exe"))?;
    let exe_b = fs::read(system32.join("sort.exe"))?;
    let readme = b"Loopcast portable README\r\n".repeat(64);
    fs::write(src.join("loopcast.exe"), &exe_a)?;
    fs::write(src.join("loopcast-cli.exe"), &exe_b)?;
    fs::write(src.join("README.md"), &readme)?;
    fs::write(src.join("NOTICE"), b"")?;

    let archive_path = work.path().join("release.7z");
    let status = Command::new("7z")
        .args(["a", "-t7z", "-m0=lzma2", "-mx=9", "-mfb=64", "-md=32m", "-ms=on"])
        .arg(&archive_path)
        .arg(src.join("loopcast.exe"))
        .arg(src.join("loopcast-cli.exe"))
        .arg(src.join("README.md"))
        .arg(src.join("NOTICE"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    assert!(status.success(), "7z failed to create release archive");

    let bytes = fs::read(&archive_path)?;
    let install_root = installed()?;
    let dir = install_root.path();
    install::apply(dir, &bytes)?;
    assert_eq!(fs::read(dir.join("loopcast.exe"))?, exe_a);
    assert_eq!(fs::read(dir.join("loopcast-cli.exe"))?, exe_b);
    assert_eq!(fs::read(dir.join("README.md"))?, readme);
    assert_eq!(fs::read(dir.join("NOTICE"))?, b"");
    assert_eq!(fs::read(dir.join(".loopcast-previous.exe"))?, b"MZold");
    assert_eq!(fs::read(dir.join("config/config.toml"))?, b"keep");

    // Encrypted archives (both data-only and header-encrypted) must be rejected.
    for (name, extra) in [
        ("enc-data.7z", &["-psecret"][..]),
        ("enc-header.7z", &["-psecret", "-mhe=on"][..]),
    ] {
        let enc_path = work.path().join(name);
        let status = Command::new("7z")
            .args(["a", "-t7z"])
            .args(extra)
            .arg(&enc_path)
            .arg(src.join("loopcast.exe"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        assert!(status.success(), "7z failed to create {name}");
        let enc_bytes = fs::read(&enc_path)?;
        let fresh = installed()?;
        assert!(install::apply(fresh.path(), &enc_bytes).is_err(), "accepted {name}");
        assert_untouched(fresh.path())?;
    }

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
