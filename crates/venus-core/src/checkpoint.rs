//! Checkpoints & rewind. A checkpoint opens at every user prompt; before the agent's file tools
//! modify a path for the first time within that checkpoint, the original bytes are saved.
//! Rewinding to checkpoint N restores every file touched since N and truncates the conversation.
//!
//! Scope note: changes made by shell commands are not tracked here; use `/snapshot` (git-based)
//! for whole-tree snapshots.

use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub index: usize,
    pub label: String,
    pub message_count: usize,
    pub created: String,
    /// path -> original content (base64) or None if the file did not exist.
    pub files: BTreeMap<PathBuf, Option<String>>,
}

pub struct CheckpointStore {
    file: Option<PathBuf>,
    cps: Mutex<Vec<Checkpoint>>,
}

impl CheckpointStore {
    pub fn new(file: Option<PathBuf>) -> Self {
        let cps = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            file,
            cps: Mutex::new(cps),
        }
    }

    fn persist(&self, cps: &[Checkpoint]) {
        if let Some(f) = &self.file {
            if let Some(d) = f.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(f, serde_json::to_string(cps).unwrap_or_default());
        }
    }

    pub fn begin(&self, label: &str, message_count: usize) {
        let mut cps = self.cps.lock().unwrap();
        let index = cps.len();
        cps.push(Checkpoint {
            index,
            label: label.chars().take(80).collect(),
            message_count,
            created: chrono::Local::now().format("%H:%M:%S").to_string(),
            files: BTreeMap::new(),
        });
        self.persist(&cps);
    }

    /// Call before modifying `path`.
    pub fn record(&self, path: &Path) {
        let mut cps = self.cps.lock().unwrap();
        let Some(cp) = cps.last_mut() else { return };
        if cp.files.contains_key(path) {
            return;
        }
        let orig = std::fs::read(path).ok().map(|b| B64.encode(b));
        cp.files.insert(path.to_path_buf(), orig);
        self.persist(&cps);
    }

    pub fn list(&self) -> Vec<Checkpoint> {
        self.cps.lock().unwrap().clone()
    }

    /// Restore files to their state at the start of checkpoint `index`. Returns the message
    /// count to truncate the conversation to and the list of restored paths.
    pub fn rewind(&self, index: usize) -> Result<(usize, Vec<PathBuf>)> {
        let mut cps = self.cps.lock().unwrap();
        if index >= cps.len() {
            bail!("no checkpoint #{index} (have {})", cps.len());
        }
        let mut restored = vec![];
        for cp in cps[index..].iter().rev() {
            for (path, orig) in &cp.files {
                match orig {
                    Some(b) => {
                        if let Some(d) = path.parent() {
                            std::fs::create_dir_all(d)?;
                        }
                        std::fs::write(path, B64.decode(b)?)?;
                    }
                    None => {
                        let _ = std::fs::remove_file(path);
                    }
                }
                if !restored.contains(path) {
                    restored.push(path.clone());
                }
            }
        }
        let mc = cps[index].message_count;
        cps.truncate(index);
        self.persist(&cps);
        Ok((mc, restored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewind_restores_and_deletes() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.txt");
        let b = d.path().join("b.txt");
        std::fs::write(&a, "v1").unwrap();
        let s = CheckpointStore::new(None);
        s.begin("first", 0);
        s.record(&a);
        std::fs::write(&a, "v2").unwrap();
        s.begin("second", 2);
        s.record(&a);
        std::fs::write(&a, "v3").unwrap();
        s.record(&b);
        std::fs::write(&b, "new").unwrap();
        let (mc, _) = s.rewind(0).unwrap();
        assert_eq!(mc, 0);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
        assert!(!b.exists());
    }
}
