use std::fs::{self, File};
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn log_dir() -> PathBuf {
    loopcast_core::settings::Settings::directory().join("logs")
}

fn new_log() -> io::Result<File> {
    let dir = log_dir();
    fs::create_dir_all(&dir)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = dir.join(format!("loopcast-{stamp:020}-{}.log", std::process::id()));
    // Other launches may prune old runs while this process is still logging.
    const FILE_SHARE_READ: u32 = 1;
    let file = File::options()
        .create_new(true)
        .append(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let mut logs: Vec<_> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with("loopcast-") && name.ends_with(".log")).then(|| entry.path())
        })
        .collect();
    logs.sort_unstable();
    for old in logs.iter().rev().skip(5) {
        let _ = fs::remove_file(old);
    }
    Ok(file)
}

struct Tee(File);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_all(buf)?;
        let _ = io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub fn init_logging() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let mut logger = env_logger::Builder::from_env(
            env_logger::Env::default().default_filter_or("info,libwebrtc=off,livekit=warn"),
        );
        let file = new_log().inspect_err(|e| eprintln!("无法打开日志文件：{e}")).ok();
        if let Some(writer) = file.as_ref().and_then(|f| f.try_clone().ok()) {
            logger.target(env_logger::Target::Pipe(Box::new(Tee(writer))));
        }
        let _ = logger.try_init();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            // Bypass the log filter and logger locks during unwinding.
            if let Some(mut file) = file.as_ref() {
                let _ = writeln!(
                    file,
                    "程序异常终止：{panic}\n{}",
                    std::backtrace::Backtrace::force_capture()
                );
            }
            previous(panic);
        }));
    });
}
