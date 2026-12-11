//! Append-only JSONL transcripts in ~/.vmax/projects/<project>/sessions/<id>.jsonl.
//! Records: `message` (append) and `reset` (full replacement after compaction / rewind).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::types::Message;

#[derive(Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum Record {
    Meta {
        id: String,
        cwd: String,
        model: String,
        created: String,
    },
    Message {
        message: Message,
    },
    Reset {
        messages: Vec<Message>,
    },
}

pub struct SessionStore {
    pub id: String,
    path: PathBuf,
    lock: Mutex<()>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub modified: String,
    pub preview: String,
}

impl SessionStore {
    fn dir(project_dir: &Path) -> PathBuf {
        project_dir.join("sessions")
    }

    pub fn create(project_dir: &Path, cwd: &Path, model: &str) -> Result<Self> {
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::create_dir_all(Self::dir(project_dir))?;
        let s = Self {
            path: Self::dir(project_dir).join(format!("{id}.jsonl")),
            id: id.clone(),
            lock: Mutex::new(()),
        };
        s.write(&Record::Meta {
            id,
            cwd: cwd.display().to_string(),
            model: model.into(),
            created: chrono::Utc::now().to_rfc3339(),
        })?;
        Ok(s)
    }

    pub fn open(project_dir: &Path, id: &str) -> Result<Self> {
        let path = Self::dir(project_dir).join(format!("{id}.jsonl"));
        anyhow::ensure!(
            path.exists(),
            "no session '{id}' for this project (see `vmax sessions`)"
        );
        Ok(Self {
            id: id.into(),
            path,
            lock: Mutex::new(()),
        })
    }

    /// The first message of session `id` in any project on this computer, for listings
    /// such as `/usage`'s top sessions.
    pub fn preview_any(id: &str) -> Option<String> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        let projects = crate::config::vmax_home().join("projects");
        for e in std::fs::read_dir(projects).ok()?.flatten() {
            let p = e.path().join("sessions").join(format!("{id}.jsonl"));
            if p.is_file() {
                let text = Self::load_path(&p)
                    .ok()?
                    .into_iter()
                    .map(|m| m.text())
                    .find(|t| !t.trim().is_empty())?;
                return Some(text.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        None
    }

    pub fn latest_id(project_dir: &Path) -> Option<String> {
        Self::list(project_dir).into_iter().next().map(|s| s.id)
    }

    pub fn list(project_dir: &Path) -> Vec<SessionInfo> {
        let Ok(rd) = std::fs::read_dir(Self::dir(project_dir)) else {
            return vec![];
        };
        let mut v: Vec<(std::time::SystemTime, SessionInfo)> = rd
            .flatten()
            .filter(|e| e.path().extension().map(|x| x == "jsonl").unwrap_or(false))
            .filter_map(|e| {
                let m = e.metadata().ok()?.modified().ok()?;
                let id = e.path().file_stem()?.to_string_lossy().to_string();
                let preview = Self::load_path(&e.path())
                    .ok()
                    .and_then(|msgs| {
                        msgs.into_iter()
                            .find(|m| !m.text().is_empty())
                            .map(|m| m.text())
                    })
                    .unwrap_or_default();
                let preview: String = preview.chars().take(70).collect();
                let modified: chrono::DateTime<chrono::Local> = m.into();
                Some((
                    m,
                    SessionInfo {
                        id,
                        modified: modified.format("%Y-%m-%d %H:%M").to_string(),
                        preview,
                    },
                ))
            })
            .collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.0));
        v.into_iter().map(|x| x.1).collect()
    }

    fn write(&self, r: &Record) -> Result<()> {
        let _g = self.lock.lock().unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        writeln!(f, "{}", serde_json::to_string(r)?)?;
        Ok(())
    }

    pub fn append(&self, m: &Message) -> Result<()> {
        self.write(&Record::Message { message: m.clone() })
    }

    pub fn reset(&self, msgs: &[Message]) -> Result<()> {
        self.write(&Record::Reset {
            messages: msgs.to_vec(),
        })
    }

    pub fn load(&self) -> Result<Vec<Message>> {
        Self::load_path(&self.path)
    }

    fn load_path(p: &Path) -> Result<Vec<Message>> {
        let mut msgs = vec![];
        for line in std::fs::read_to_string(p)?.lines() {
            match serde_json::from_str::<Record>(line) {
                Ok(Record::Message { message }) => msgs.push(message),
                Ok(Record::Reset { messages }) => msgs = messages,
                _ => {}
            }
        }
        Ok(msgs)
    }
}
