//! One bridge per directory. Archive only files produced by this writer.
use super::setting;
use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::mpsc, task::JoinHandle};

const ACTIVE: &str = "bridge.log";

#[derive(Clone)]
pub(super) struct Log {
    dir: PathBuf,
    max_bytes: u64,
    max_files: usize,
    retention: Duration,
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o640);
    }
    options.create(true).append(true).open(path)
}

fn archive(name: &str) -> bool {
    let name = name.strip_suffix(".gz").unwrap_or(name);
    name.strip_prefix("bridge.")
        .and_then(|s| s.strip_suffix(".log"))
        .is_some_and(|stamp| !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()))
}

impl Log {
    pub fn load() -> io::Result<Option<Self>> {
        let Some(dir) = env::var_os("RTP_LOG_DIR") else {
            return Ok(None);
        };
        let log = Self {
            dir: PathBuf::from(dir),
            max_bytes: setting("RTP_LOG_MAX_BYTES", 10_485_760, 1..=u64::MAX)?,
            max_files: setting("RTP_LOG_MAX_FILES", 10, 1..=10_000)?,
            retention: Duration::from_secs(
                86_400 * setting::<u64>("RTP_LOG_RETENTION_DAYS", 30, 1..=3650)?,
            ),
        };
        fs::create_dir_all(&log.dir)?;
        open(&log.dir.join(ACTIVE))?;
        log.prune()?;
        Ok(Some(log))
    }

    pub fn start(self) -> (mpsc::Sender<String>, JoinHandle<()>) {
        let (tx, mut rx) = mpsc::channel::<String>(2048);
        let task = tokio::task::spawn_blocking(move || {
            while let Some(line) = rx.blocking_recv() {
                if let Err(e) = self.append(&line) {
                    eprintln!("RTP log write: {e}");
                }
            }
        });
        (tx, task)
    }

    fn append(&self, line: &str) -> io::Result<()> {
        let active = self.dir.join(ACTIVE);
        let mut file = open(&active)?;
        let meta = file.metadata()?;
        if meta.len() > 0
            && (meta.len() + line.len() as u64 + 1 > self.max_bytes
                || meta.modified()?.elapsed().unwrap_or_default() >= self.retention)
        {
            drop(file);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let old = self.dir.join(format!("bridge.{stamp}.log"));
            fs::rename(&active, &old)?;
            file = open(&active)?;
            // Preserve the raw archive if compression or publishing fails.
            if let Err(e) = compress(&old) {
                eprintln!("RTP log compression: {e}");
            }
            if let Err(e) = self.prune() {
                eprintln!("RTP log retention: {e}");
            }
        }
        writeln!(file, "{line}")
    }

    fn files(&self) -> io::Result<Vec<(String, fs::Metadata)>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if (name == ACTIVE || archive(&name)) && entry.file_type()?.is_file() {
                files.push((name, entry.metadata()?));
            }
        }
        files.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(files)
    }

    fn prune(&self) -> io::Result<()> {
        for (index, (name, meta)) in self
            .files()?
            .into_iter()
            .filter(|(n, _)| n != ACTIVE)
            .enumerate()
        {
            if index >= self.max_files
                || meta.modified()?.elapsed().unwrap_or_default() >= self.retention
            {
                fs::remove_file(self.dir.join(name))?;
            }
        }
        Ok(())
    }

    pub fn list(&self) -> io::Result<Value> {
        Ok(Value::Array(
            self.files()?
                .into_iter()
                .map(|(name, meta)| json!({"name":name, "bytes":meta.len()}))
                .collect(),
        ))
    }
}

fn compress(old: &Path) -> io::Result<()> {
    let temp = old.with_extension("gz.tmp");
    let mut file = GzEncoder::new(open(&temp)?, Compression::default());
    io::copy(&mut File::open(old)?, &mut file)?;
    file.finish()?;
    fs::rename(temp, old.with_extension("log.gz"))?;
    fs::remove_file(old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn gzip_rotation_enforces_count_and_age_without_touching_other_files() {
        let log = Log {
            dir: env::temp_dir().join(format!("rtp-test-{:032x}", rand::random::<u128>())),
            max_bytes: 5,
            max_files: 1,
            retention: Duration::from_secs(60),
        };
        fs::create_dir(&log.dir).unwrap();
        let other = log.dir.join("bridge.other.log");
        fs::write(&other, "not ours").unwrap();
        for name in ["one", "two", "three"] {
            log.append(name).unwrap();
        }
        let files = log.files().unwrap();
        assert_eq!(files.len(), 2);
        let path = log
            .dir
            .join(&files.iter().find(|(n, _)| n.ends_with(".gz")).unwrap().0);
        let file = File::open(&path).unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(&file)
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "two\n");
        file.set_modified(SystemTime::now() - Duration::from_secs(70))
            .unwrap();
        log.prune().unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(other).unwrap(), "not ours");
        assert_eq!(fs::read_to_string(log.dir.join(ACTIVE)).unwrap(), "three\n");
        fs::remove_dir_all(&log.dir).unwrap();
    }
}
