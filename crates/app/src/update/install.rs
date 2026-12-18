use anyhow::{Context, Result, ensure};
use std::{
    collections::HashSet,
    fmt, fs,
    io::{self, Cursor, ErrorKind, Read},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use zip::ZipArchive;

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

/// Release packages are flat: every entry is a regular file that lands beside
/// `loopcast.exe`. Rejecting separators also rules out absolute paths, `..`
/// and subdirectories, so rollback never has to recreate or prune directories.
fn file_name(raw: &[u8]) -> Option<&str> {
    let name = std::str::from_utf8(raw).ok()?;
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

fn reserved(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with(".loopcast") || RESERVED.contains(&name.as_str())
}

fn binary(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".exe") || name.ends_with(".dll")
}

/// Extracts the archive into a staging directory and returns the file names
/// in installation order, with `loopcast.exe` last.
fn stage(dir: &Path, bytes: &[u8]) -> Result<(TempDir, Vec<String>)> {
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    ensure!(!zip.has_duplicate_names(), "duplicate ZIP entry");
    ensure!(zip.len() <= MAX_ENTRIES, "too many ZIP entries");
    let mut entries = Vec::with_capacity(zip.len());
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for i in 0..zip.len() {
        let entry = zip.by_index_data(i)?;
        let raw = entry.name_raw();
        let name =
            file_name(raw).with_context(|| format!("unsupported ZIP entry {:?}", String::from_utf8_lossy(raw)))?;
        ensure!(entry.is_file() && !entry.encrypted(), "unsupported ZIP entry {name:?}");
        ensure!(!reserved(name), "ZIP entry {name:?} would overwrite portable data");
        // NTFS names are case-insensitive.
        ensure!(seen.insert(name.to_uppercase()), "duplicate ZIP entry {name:?}");
        total = total
            .checked_add(entry.size())
            .filter(|&n| n <= LIMIT)
            .context("ZIP content too large")?;
        entries.push((i, name.to_owned()));
    }
    ensure!(entries.iter().any(|(_, name)| name == APP), "missing {APP}");
    entries.sort_by_key(|(_, name)| name == APP);

    let temp = tempfile::Builder::new().prefix(".loopcast-update-").tempdir_in(dir)?;
    let new = temp.path().join("new");
    fs::create_dir(&new)?;
    let mut names = Vec::with_capacity(entries.len());
    for (i, name) in entries {
        let mut file = zip.by_index(i)?;
        let size = file.size();
        let path = new.join(&name);
        let mut out = fs::File::create_new(&path)?;
        let written = io::copy(&mut file.by_ref().take(size + 1), &mut out)?;
        ensure!(written == size, "incorrect ZIP entry size for {name:?}");
        out.sync_all()?;
        if binary(&name) {
            let mut magic = [0; 2];
            fs::File::open(&path)?.read_exact(&mut magic)?;
            ensure!(magic == *b"MZ", "invalid Windows binary {name:?}");
        }
        names.push(name);
    }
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
