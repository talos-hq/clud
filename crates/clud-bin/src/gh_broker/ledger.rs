//! Append-only JSONL ledger for the `gh` read broker (#3412).
//!
//! Kept separate from the SQLite cache database so diagnostic read-path
//! appends never block behind cache writes or `fsync`s.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use super::store::LedgerEntry;

/// Ledger rows kept before the oldest are pruned.
pub(super) const MAX_LEDGER: usize = 20_000;
pub(super) const PRUNE_LEDGER: usize = 2_000;

pub(super) struct LedgerLog {
    path: PathBuf,
    file: File,
    entries: VecDeque<LedgerEntry>,
}

fn err(error: impl std::fmt::Display) -> String {
    format!("gh broker ledger: {error}")
}

/// Derive the sibling JSONL ledger path for a given store path.
pub(super) fn ledger_path_for(store_path: &Path) -> PathBuf {
    let stem = store_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("gh-broker");
    let filename = format!("{stem}-ledger.jsonl");
    match store_path.parent() {
        Some(parent) => parent.join(filename),
        None => PathBuf::from(filename),
    }
}

impl LedgerLog {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(err)?;
        }
        let entries = load_existing(path)?;
        let file = open_append(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            entries,
        })
    }

    pub(super) fn append(&mut self, entry: &LedgerEntry) -> Result<(), String> {
        let line = serde_json::to_string(entry).map_err(err)?;
        writeln!(self.file, "{line}").map_err(err)?;
        self.entries.push_back(entry.clone());
        if self.entries.len() > MAX_LEDGER {
            let drop_count = PRUNE_LEDGER.min(self.entries.len());
            self.entries.drain(..drop_count);
            self.compact_file()?;
        }
        Ok(())
    }

    pub(super) fn entries(&self) -> Vec<LedgerEntry> {
        self.entries.iter().cloned().collect()
    }

    pub(super) fn tail(&self, limit: usize) -> Vec<LedgerEntry> {
        let len = self.entries.len();
        let skip = len.saturating_sub(limit);
        self.entries.iter().skip(skip).cloned().collect()
    }

    fn compact_file(&mut self) -> Result<(), String> {
        let tmp = temp_path_for(&self.path);
        {
            let mut out = File::create(&tmp).map_err(err)?;
            for entry in &self.entries {
                let line = serde_json::to_string(entry).map_err(err)?;
                writeln!(out, "{line}").map_err(err)?;
            }
            out.flush().map_err(err)?;
        }
        // On Windows, replacing an open file requires closing the append handle
        // first; rewrite in place if atomic rename fails.
        if std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            let mut out = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.path)
                .map_err(err)?;
            for entry in &self.entries {
                let line = serde_json::to_string(entry).map_err(err)?;
                writeln!(out, "{line}").map_err(err)?;
            }
            out.flush().map_err(err)?;
        }
        self.file = open_append(&self.path)?;
        Ok(())
    }
}

fn open_append(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(err)
}

fn load_existing(path: &Path) -> Result<VecDeque<LedgerEntry>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(VecDeque::new()),
        Err(error) => return Err(err(error)),
    };
    let mut entries = VecDeque::new();
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<LedgerEntry>(trimmed) {
            entries.push_back(entry);
            if entries.len() > MAX_LEDGER {
                entries.pop_front();
            }
        }
    }
    Ok(entries)
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".tmp.{}", std::process::id()));
    PathBuf::from(os)
}
