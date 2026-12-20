use anyhow::{Context, Result, ensure};
use sevenz_rust2::{ArchiveEntry, ArchiveReader, EntryDecision, Password};
use std::{
    collections::HashSet,
    fmt, fs,
    io::{self, Cursor, ErrorKind, Read},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

/// Returned when an update fails mid-install AND restoring the backup files
/// also fails. Callers must NOT relaunch the installation in this state.
#[derive(Debug)]
pub(super) struct IncompleteRollback {
    pub cause: anyhow::Error,
    pub recovery: PathBuf,
}

impl fmt::Display for IncompleteRollback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "update rollback incomplete (backup retained in {}): {}",
            self.recovery.display(),
            self.cause
        )
    }
}

impl std::error::Error for IncompleteRollback {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

// Move the running image last. Windows permits renaming it on the same
// volume, but keeps its file locked until this process exits.
const APP: &str = "loopcast.exe";
const PREVIOUS: &str = ".loopcast-previous.exe";
// Portable data and package-manager markers that share the install directory.
// `.loopcast*` names (previous executable, staging directories) are reserved too.
const RESERVED: [&str; 6] = [
    "config",
    "logs",
    "profiles",
    "install.json",
    "manifest.json",
    "scoop-manifest.json",
];
const MAX_ENTRIES: usize = 256;
const LIMIT: u64 = 256 * 1024 * 1024;
// Bounds header parsing and per-decoder dictionary memory while comfortably
// supporting solid LZMA2 + BCJ2 release archives (`-md=32m` / `-md=64m`).
const MAX_MEMORY_KB: usize = 128 * 1024;

/// Release packages are flat: every entry is a regular file that lands beside
/// `loopcast.exe`. Rejecting separators also rules out absolute paths, `..`
/// and subdirectories, so rollback never has to recreate or prune directories.
fn file_name(name: &str) -> Option<&str> {
    let stem = name.split('.').next()?.trim_end().to_ascii_uppercase();
    let port = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || port.is_some_and(|s| {
            let mut chars = s.chars();
            matches!(chars.next(), Some('0'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
        });
    let valid = !name.is_empty()
        && !device
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c));
    valid.then_some(name)
}

fn regular_file(entry: &ArchiveEntry) -> bool {
    if entry.is_directory || entry.is_anti_item || (!entry.has_stream && entry.size != 0) {
        return false;
    }
    if entry.has_windows_attributes {
        let attrs = entry.windows_attributes;
        // Reject Windows directory (0x10), device (0x40), and reparse point/symlink (0x400).
        const NON_REGULAR_WIN: u32 = 0x0010 | 0x0040 | 0x0400;
        if attrs & NON_REGULAR_WIN != 0 {
            return false;
        }
        // 7-Zip stores Unix st_mode in the high 16 bits when bit 0x8000 is set.
        if attrs & 0x8000 != 0 {
            let file_type = (attrs >> 16) & 0o170000;
            if file_type != 0 && file_type != 0o100000 {
                return false;
            }
        }
    }
    true
}

fn reserved(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with(".loopcast") || RESERVED.contains(&name.as_str())
}

fn binary(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".exe") || name.ends_with(".dll")
}

fn extract_entry(new: &Path, entry: &ArchiveEntry, reader: &mut dyn Read, total: &mut u64) -> Result<()> {
    let name = entry.name();
    let size = entry.size;
    let remaining = LIMIT.checked_sub(*total).context("7z content too large")?;
    let max_bytes = remaining.min(size);
    let path = new.join(name);
    let mut out = fs::File::create_new(&path)?;
    let written = io::copy(&mut reader.take(max_bytes.saturating_add(1)), &mut out)?;
    ensure!(written <= remaining, "7z content too large");
    ensure!(written == size, "incorrect 7z entry size for {name:?}");
    *total += written;
    out.sync_all()?;
    if binary(name) {
        let mut magic = [0; 2];
        fs::File::open(&path)?.read_exact(&mut magic)?;
        ensure!(magic == *b"MZ", "invalid Windows binary {name:?}");
    }
    Ok(())
}

/// Extracts the archive into a staging directory and returns the file names
/// in installation order, with `loopcast.exe` last.
fn stage(dir: &Path, bytes: &[u8]) -> Result<(TempDir, Vec<String>)> {
    let mut archive = ArchiveReader::new_with_memory_limit(Cursor::new(bytes), Password::empty(), MAX_MEMORY_KB)?;
    let files = &archive.archive().files;
    ensure!(files.len() <= MAX_ENTRIES, "too many 7z entries");
    let mut names = Vec::with_capacity(files.len());
    let mut seen = HashSet::with_capacity(files.len());
    let mut declared_total = 0u64;
    for (idx, entry) in files.iter().enumerate() {
        let name = file_name(entry.name()).with_context(|| format!("unsupported 7z entry {:?}", entry.name()))?;
        ensure!(
            regular_file(entry) && !archive.archive().is_file_encrypted(idx),
            "unsupported 7z entry {name:?}"
        );
        ensure!(!reserved(name), "7z entry {name:?} would overwrite portable data");
        // NTFS names are case-insensitive.
        ensure!(seen.insert(name.to_uppercase()), "duplicate 7z entry {name:?}");
        declared_total = declared_total
            .checked_add(entry.size)
            .filter(|&n| n <= LIMIT)
            .context("7z content too large")?;
        names.push(name.to_owned());
    }
    ensure!(names.iter().any(|name| name == APP), "missing {APP}");
    names.sort_by_key(|name| name == APP);

    let temp = tempfile::Builder::new().prefix(".loopcast-update-").tempdir_in(dir)?;
    let new = temp.path().join("new");
    fs::create_dir(&new)?;
    let mut extracted_total = 0u64;
    let mut extracted_count = 0usize;
    let mut failure: Option<anyhow::Error> = None;
    let extract = archive.for_each_entries_with_decision(|entry, reader| {
        if let Err(err) = extract_entry(&new, entry, reader, &mut extracted_total) {
            failure = Some(err);
            return Ok(EntryDecision::Stop);
        }
        extracted_count += 1;
        Ok(EntryDecision::Continue)
    });
    if let Some(err) = failure {
        return Err(err);
    }
    extract?;
    ensure!(extracted_count == names.len(), "incomplete 7z extraction");
    Ok((temp, names))
}

pub(super) fn apply(dir: &Path, bytes: &[u8]) -> Result<()> {
    let (temp, names) = stage(dir, bytes)?;
    let new = temp.path().join("new");
    let backup = temp.path().join("old");
    fs::create_dir(&backup)?;
    let mut touched = Vec::new();
    let result = (|| -> Result<()> {
        for name in &names {
            let target = dir.join(name);
            let existed = match target.symlink_metadata() {
                Ok(meta) => {
                    ensure!(meta.is_file(), "unexpected destination {name}");
                    true
                }
                Err(e) if e.kind() == ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if existed {
                fs::rename(&target, backup.join(name)).with_context(|| format!("backing up {name}"))?;
            }
            touched.push((name, existed));
            fs::rename(new.join(name), &target).with_context(|| format!("installing {name}"))?;
        }
        if backup.join(APP).exists() {
            fs::rename(backup.join(APP), dir.join(PREVIOUS)).context("retaining previous executable")?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut restored = true;
        for (name, existed) in touched.into_iter().rev() {
            let target = dir.join(name);
            let result = if existed {
                fs::rename(backup.join(name), target)
            } else {
                // The failed step may not have created the file at all.
                fs::remove_file(target).or_else(|e| {
                    if e.kind() == ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })
            };
            if let Err(e) = result {
                log::error!("failed to restore {name}: {e}");
                restored = false;
            }
        }
        if !restored {
            let recovery = temp.keep();
            return Err(anyhow::Error::new(IncompleteRollback { cause: error, recovery }));
        }
        return Err(error);
    }
    Ok(())
}

#[test]
fn rejects_unsafe_and_reserved_file_names() {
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
        assert!(file_name(name).is_none(), "{name:?}");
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
        assert!(reserved(name), "{name:?}");
    }
}
