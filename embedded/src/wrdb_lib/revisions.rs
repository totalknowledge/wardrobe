use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const REVISION_FILE_NAME: &str = ".wardrobe-revisions";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionSnapshot {
    pub source_id: String,
    pub wardrobe: u64,
    #[serde(default)]
    pub bays: BTreeMap<String, u64>,
    #[serde(default)]
    pub drawers: BTreeMap<String, u64>,
    #[serde(default)]
    pub records: BTreeMap<String, u64>,
}

impl RevisionSnapshot {
    pub fn revision_for_path(&self, path: Option<&str>) -> u64 {
        let Some(path) = path
            .map(str::trim)
            .map(|value| value.trim_start_matches('@'))
            .filter(|value| !value.is_empty())
        else {
            return self.wardrobe;
        };
        if let Some(revision) = self.records.get(path) {
            return *revision;
        }
        if let Some(revision) = self.drawers.get(path) {
            return *revision;
        }
        if let Some(revision) = self.bays.get(path) {
            return *revision;
        }
        if path.contains(':') {
            return 0;
        }
        self.wardrobe
    }
}

#[derive(Debug, Clone)]
pub struct RevisionStore {
    path: PathBuf,
    writable: bool,
    snapshot: RevisionSnapshot,
}

impl RevisionStore {
    pub fn open(root: &Path, writable: bool) -> Result<Self> {
        let path = root.join(REVISION_FILE_NAME);
        let snapshot = if path.exists() {
            let bytes = fs::read(&path)?;
            serde_json::from_slice(&bytes).map_err(|error| {
                Error::new(
                    ErrorKind::InvalidData,
                    format!("Failed to parse {}: {error}", path.display()),
                )
            })?
        } else if writable {
            let snapshot = RevisionSnapshot {
                source_id: Uuid::new_v4().to_string(),
                wardrobe: 1,
                bays: BTreeMap::new(),
                drawers: BTreeMap::new(),
                records: BTreeMap::new(),
            };
            persist(&path, &snapshot)?;
            snapshot
        } else {
            RevisionSnapshot {
                source_id: String::new(),
                wardrobe: 0,
                bays: BTreeMap::new(),
                drawers: BTreeMap::new(),
                records: BTreeMap::new(),
            }
        };
        Ok(Self {
            path,
            writable,
            snapshot,
        })
    }

    pub fn snapshot(&self) -> &RevisionSnapshot {
        &self.snapshot
    }

    pub fn bump_record(&mut self, drawer: &str, record_key: &str) -> Result<()> {
        self.bump_drawer(drawer)?;
        let pointer = format_record_key(drawer, record_key);
        let next = self.snapshot.wardrobe;
        self.snapshot.records.insert(pointer, next);
        self.persist()
    }

    pub fn bump_drawer(&mut self, drawer: &str) -> Result<()> {
        self.bump_wardrobe()?;
        let next = self.snapshot.wardrobe;
        self.snapshot.drawers.insert(drawer.to_string(), next);
        if let Some((bay, _)) = drawer.rsplit_once('/') {
            if !bay.is_empty() {
                self.snapshot.bays.insert(bay.to_string(), next);
            }
        }
        self.persist()
    }

    pub fn bump_wardrobe(&mut self) -> Result<()> {
        self.snapshot.wardrobe = self.snapshot.wardrobe.saturating_add(1);
        self.persist()
    }

    pub fn bump_bay(&mut self, bay: &str) -> Result<()> {
        self.bump_wardrobe()?;
        let next = self.snapshot.wardrobe;
        self.snapshot.bays.insert(bay.to_string(), next);
        self.persist()
    }

    fn persist(&self) -> Result<()> {
        if !self.writable {
            return Err(Error::new(
                ErrorKind::ReadOnlyFilesystem,
                "Read-only storage cannot persist revision metadata",
            ));
        }
        persist(&self.path, &self.snapshot)
    }
}

fn persist(path: &Path, snapshot: &RevisionSnapshot) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let bytes = serde_json::to_vec_pretty(snapshot).map_err(|error| {
        Error::new(
            ErrorKind::InvalidData,
            format!("Failed to encode revision metadata: {error}"),
        )
    })?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn format_record_key(drawer: &str, record_key: &str) -> String {
    if record_key.contains(':') {
        record_key.to_string()
    } else {
        format!("{drawer}:{record_key}")
    }
}

pub fn drawer_from_pointer(pointer: &str) -> Option<String> {
    let pointer = pointer.trim_start_matches('@');
    pointer.split_once(':').map(|(drawer, _)| drawer.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn revisions_advance_for_records_drawers_and_paths() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wardrobe_revisions_{nanos}"));
        std::fs::create_dir_all(&root).unwrap();
        let mut store = RevisionStore::open(&root, true).unwrap();
        let start = store.snapshot().wardrobe;
        store.bump_record("book", "a").unwrap();
        let snapshot = store.snapshot();
        assert!(snapshot.wardrobe > start);
        assert_eq!(snapshot.revision_for_path(Some("@book:a")), snapshot.wardrobe);
        assert_eq!(snapshot.revision_for_path(Some("book")), snapshot.wardrobe);
        store.bump_bay("public").unwrap();
        store.bump_drawer("notes").unwrap();
        assert!(store.snapshot().revision_for_path(Some("public")) > 0);
        assert_eq!(store.snapshot().revision_for_path(Some("missing:record")), 0);
        assert_eq!(
            store.snapshot().revision_for_path(None),
            store.snapshot().wardrobe
        );
        assert_eq!(drawer_from_pointer("@book:a").as_deref(), Some("book"));
        assert_eq!(format_record_key("book", "a"), "book:a");
        assert_eq!(format_record_key("book", "book:a"), "book:a");
        let readonly = RevisionStore::open(&root, false).unwrap();
        assert_eq!(readonly.snapshot().source_id, store.snapshot().source_id);
        let _ = std::fs::remove_dir_all(root);
    }
}
