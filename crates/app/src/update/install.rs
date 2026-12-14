use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{self, Cursor, Read},
    path::Path,
};
use tempfile::TempDir;
use zip::ZipArchive;

// Move the running image last. Windows permits renaming it on the same
// volume, but keeps its file locked until this process exits.
const APP: &str = "loopcast.exe";
const PREVIOUS: &str = ".loopcast-previous.exe";
const FILES: [&str; 6] = [
    "README.md",
    "LICENSE.md",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "loopcast-cli.exe",
    APP,
];
const LIMIT: u64 = 256 * 1024 * 1024;

fn stage(dir: &Path, bytes: &[u8]) -> Result<TempDir> {
    let mut zip = ZipArchive::new(Cursor::new(bytes))?;
    ensure!(zip.len() == FILES.len(), "unexpected ZIP layout");
    let temp = tempfile::Builder::new().prefix(".loopcast-update-").tempdir_in(dir)?;
    let mut remaining = LIMIT;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let name = *FILES
            .iter()
            .find(|name| name.as_bytes() == file.name_raw())
            .context("unknown ZIP entry")?;
        ensure!(
            file.is_file() && !file.encrypted() && file.size() > 0 && file.size() <= remaining,
            "invalid ZIP entry"
        );
        let mut out = fs::File::create_new(temp.path().join(name))?;
        let written = io::copy(&mut file.by_ref().take(remaining + 1), &mut out)?;
        ensure!(written == file.size(), "incorrect ZIP entry size");
        remaining -= written;
        out.sync_all()?;
        if name.ends_with(".exe") {
            let mut magic = [0; 2];
            fs::File::open(temp.path().join(name))?.read_exact(&mut magic)?;
            ensure!(magic == *b"MZ", "invalid Windows binary");
        }
    }
    Ok(temp)
}

pub(super) fn apply(dir: &Path, bytes: &[u8]) -> Result<()> {
    let temp = stage(dir, bytes)?;
    let backup = temp.path().join("old");
    fs::create_dir(&backup)?;
    let mut touched = Vec::new();
    let result = (|| -> Result<()> {
        for name in FILES {
            let target = dir.join(name);
            let existed = target.try_exists()?;
            if existed {
                ensure!(target.symlink_metadata()?.is_file(), "unexpected destination {name}");
                fs::rename(&target, backup.join(name)).with_context(|| format!("backing up {name}"))?;
            }
            touched.push((name, existed));
            fs::rename(temp.path().join(name), &target).with_context(|| format!("installing {name}"))?;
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
                fs::remove_file(target)
            };
            if let Err(e) = result {
                log::error!("failed to restore {name}: {e}");
                restored = false;
            }
        }
        if !restored {
            let recovery = temp.keep();
            return Err(error.context(format!("backup retained in {}", recovery.display())));
        }
        return Err(error);
    }
    Ok(())
}
