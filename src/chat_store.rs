use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// A single chat entry as persisted locally to disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatEntry {
    pub id: u64,
    pub sender: String,
    pub is_self: bool,
    pub at_ms: u64,
    pub body: ChatBody,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatBody {
    Text {
        text: String,
    },
    Sticker {
        label: String,
        path: PathBuf,
        hash: String,
    },
    Media {
        name: String,
        path: PathBuf,
        size: u64,
        is_image: bool,
    },
    System {
        text: String,
    },
}

/// Stores chat history as JSON-lines, one file per squad group.
pub struct ChatStore {
    dir: PathBuf,
}

impl ChatStore {
    pub fn new(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }

    #[allow(dead_code)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn history_file(&self, group: &str) -> PathBuf {
        self.dir.join(format!("{}.jsonl", sanitize_group(group)))
    }

    pub fn load(&self, group: &str) -> Vec<ChatEntry> {
        let path = self.history_file(group);
        let Ok(file) = fs::File::open(path) else {
            return Vec::new();
        };
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line in reader.lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<ChatEntry>(line) {
                out.push(entry);
            }
        }
        if out.len() > 1000 {
            out.drain(..out.len() - 1000);
        }
        out
    }

    pub fn append(&self, group: &str, entry: &ChatEntry) -> std::io::Result<()> {
        let path = self.history_file(group);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let json = serde_json::to_string(entry).map_err(std::io::Error::other)?;
        writeln!(file, "{json}")
    }

    #[allow(dead_code)]
    pub fn clear(&self, group: &str) -> std::io::Result<()> {
        let path = self.history_file(group);
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn sanitize_group(group: &str) -> String {
    let mut out = String::with_capacity(group.len());
    for c in group.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
            out.push(c.to_ascii_lowercase());
        } else if c.is_whitespace() {
            out.push('-');
        }
    }
    if out.is_empty() {
        "squad".into()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_and_reload() {
        let dir = std::env::temp_dir().join(format!("tailvoice_chat_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.clone());
        let entry = ChatEntry {
            id: 1,
            sender: "Rio".into(),
            is_self: true,
            at_ms: 1234,
            body: ChatBody::Text {
                text: "hello".into(),
            },
        };
        store.append("Main Squad", &entry).unwrap();
        let loaded = store.load("Main Squad");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].sender, "Rio");
        let _ = fs::remove_dir_all(&dir);
    }
}
