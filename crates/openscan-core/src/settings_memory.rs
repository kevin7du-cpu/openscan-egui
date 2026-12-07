//! Last-used scanner choices, independent of named presets and held documents.
use crate::settings::ScanSettings;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::JoinHandle,
};

pub const FILE_NAME: &str = "last-settings-v3.json";
const MAX_BYTES: usize = 65_536;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    settings: ScanSettings,
}

pub fn read(path: &Path) -> Result<Option<ScanSettings>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Could not read remembered scanner settings"),
    };
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        bail!("Remembered scanner settings exceed 64 KB");
    }
    let stored: Stored =
        serde_json::from_slice(&bytes).context("Invalid remembered scanner settings")?;
    if stored.version != 1 {
        bail!(
            "Unsupported remembered scanner settings version {}",
            stored.version
        );
    }
    Ok(Some(stored.settings))
}

fn write(path: &Path, settings: &ScanSettings) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(&Stored {
        version: 1,
        settings: settings.clone(),
    })?;
    if bytes.len() > MAX_BYTES {
        bail!("Remembered scanner settings exceed 64 KB");
    }
    let parent = path
        .parent()
        .context("Scanner settings need a parent directory")?;
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

enum Message {
    Write,
    Flush(ScanSettings, SyncSender<std::result::Result<(), String>>),
}

/// Coalesces edits on one worker so disk writes never delay control interaction.
/// Drop drains queued changes; `flush` also reports write errors at normal shutdown.
pub struct SettingsMemory {
    current: ScanSettings,
    remembered: bool,
    pending: Arc<Mutex<Option<ScanSettings>>>,
    sender: Option<SyncSender<Message>>,
    errors: Receiver<String>,
    worker: Option<JoinHandle<()>>,
}

impl SettingsMemory {
    pub fn open(path: PathBuf) -> Result<Self> {
        let saved = read(&path)?;
        let remembered = saved.is_some();
        let current = saved.unwrap_or_default();
        let pending = Arc::new(Mutex::new(None));
        let work = Arc::clone(&pending);
        let (sender, receiver) = mpsc::sync_channel(1);
        let (error_tx, errors) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("openscan-settings".into())
            .spawn(move || {
                while let Ok(message) = receiver.recv() {
                    let result = (|| -> Result<()> {
                        let settings = match &message {
                            Message::Write => work
                                .lock()
                                .map_err(|_| anyhow::anyhow!("Scanner settings lock failed"))?
                                .take(),
                            Message::Flush(settings, _) => Some(settings.clone()),
                        };
                        if let Some(settings) = settings {
                            write(&path, &settings)?;
                        }
                        Ok(())
                    })();
                    let last_error = if let Err(error) = result {
                        let message = format!("Could not remember scanner settings: {error:#}");
                        let _ = error_tx.try_send(message.clone());
                        Some(message)
                    } else {
                        None
                    };
                    if let Message::Flush(_, reply) = message {
                        let _ = reply.send(last_error.map_or(Ok(()), Err));
                    }
                }
            })?;
        Ok(Self {
            current,
            remembered,
            pending,
            sender: Some(sender),
            errors,
            worker: Some(worker),
        })
    }

    pub fn current(&self) -> &ScanSettings {
        &self.current
    }
    pub fn has_remembered(&self) -> bool {
        self.remembered
    }

    pub fn update(&mut self, settings: ScanSettings) -> Result<()> {
        if settings == self.current {
            return Ok(());
        }
        *self
            .pending
            .lock()
            .map_err(|_| anyhow::anyhow!("Scanner settings lock failed"))? = Some(settings.clone());
        let sender = self
            .sender
            .as_ref()
            .context("Scanner settings worker is closed")?;
        match sender.try_send(Message::Write) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => bail!("Scanner settings worker stopped"),
        }
        self.current = settings;
        self.remembered = true;
        Ok(())
    }

    pub fn take_error(&self) -> Option<String> {
        self.errors.try_iter().last()
    }

    pub fn flush(&self) -> Result<()> {
        // Queue the latest snapshot again so a previously failed write can be retried.
        let (reply, result) = mpsc::sync_channel(1);
        self.sender
            .as_ref()
            .context("Scanner settings worker is closed")?
            .send(Message::Flush(self.current.clone(), reply))?;
        result.recv()?.map_err(anyhow::Error::msg)
    }
}

impl Drop for SettingsMemory {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ColorMode, Sides};

    #[test]
    fn selections_survive_restart_without_a_scan_or_a_named_preset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let expected = ScanSettings {
            device: "sane|test:second-scanner".into(),
            sides: Sides::Both,
            color_mode: ColorMode::Grayscale,
            resolution: 600,
            ocr: true,
            ..Default::default()
        };
        let mut memory = SettingsMemory::open(path.clone()).unwrap();
        assert!(!memory.has_remembered());
        for quality in 20..=90 {
            let mut edited = expected.clone();
            edited.optimize_opts.jpeg_quality = quality;
            memory.update(edited).unwrap();
        }
        memory.update(expected.clone()).unwrap();
        drop(memory);
        let reopened = SettingsMemory::open(path).unwrap();
        assert_eq!(reopened.current(), &expected);
        assert!(reopened.has_remembered());
    }

    #[test]
    fn invalid_future_and_oversized_files_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for text in [
            "not json".to_owned(),
            r#"{"version":2,"settings":{}}"#.to_owned(),
            " ".repeat(MAX_BYTES + 1),
        ] {
            std::fs::write(&path, &text).unwrap();
            assert!(SettingsMemory::open(path.clone()).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn flush_reports_a_failed_write_and_keeps_the_previous_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut memory = SettingsMemory::open(path.clone()).unwrap();
        memory.flush().unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut oversized = memory.current().clone();
        oversized.multi.prefix = "x".repeat(MAX_BYTES + 1);
        memory.update(oversized).unwrap();
        assert!(memory.flush().is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}
