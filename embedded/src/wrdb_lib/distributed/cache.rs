use crate::wrdb_lib::core::storage_format::DocumentValue;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE_META_FILE: &str = ".wardrobe-cache-meta";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheCompleteness {
    Record,
    Query,
    Drawer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedRecord {
    pub record: DocumentValue,
    pub source_id: String,
    pub revision: u64,
    pub last_validated_unix_ms: u64,
    pub requires_validation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedQuery {
    pub result_json: String,
    pub source_id: String,
    pub revision: u64,
    pub last_validated_unix_ms: u64,
    pub requires_validation: bool,
    pub completeness: CacheCompleteness,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DrawerCacheState {
    pub source_id: String,
    pub revision: u64,
    pub completeness: Option<CacheCompleteness>,
    pub last_validated_unix_ms: u64,
    pub requires_validation: bool,
    pub records: BTreeMap<String, CachedRecord>,
    pub queries: BTreeMap<String, CachedQuery>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheMetadata {
    pub drawers: BTreeMap<String, DrawerCacheState>,
}

#[derive(Debug, Clone)]
pub struct PersistentCache {
    path: PathBuf,
    writable: bool,
    metadata: CacheMetadata,
}

impl PersistentCache {
    pub fn open(root: &Path, writable: bool) -> Result<Self> {
        let dir = root.join(".wardrobe-cache");
        if writable {
            fs::create_dir_all(&dir)?;
        }
        let path = dir.join(CACHE_META_FILE);
        let metadata = if path.exists() {
            let bytes = fs::read(&path)?;
            serde_json::from_slice(&bytes).map_err(|error| {
                Error::new(
                    ErrorKind::InvalidData,
                    format!("Failed to parse cache metadata: {error}"),
                )
            })?
        } else {
            CacheMetadata::default()
        };
        Ok(Self {
            path,
            writable,
            metadata,
        })
    }

    pub fn metadata(&self) -> &CacheMetadata {
        &self.metadata
    }

    pub fn drawer(&self, key: &str) -> Option<&DrawerCacheState> {
        self.metadata.drawers.get(key)
    }

    pub fn drawer_mut(&mut self, key: &str) -> &mut DrawerCacheState {
        self.metadata.drawers.entry(key.to_string()).or_default()
    }

    pub fn persist(&self) -> Result<()> {
        if !self.writable {
            return Err(Error::new(
                ErrorKind::ReadOnlyFilesystem,
                "persistent cache updates require writable storage",
            ));
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(&self.metadata).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Failed to encode cache metadata: {error}"),
            )
        })?;
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn invalidate_drawer(&mut self, key: &str) -> Result<()> {
        if let Some(drawer) = self.metadata.drawers.get_mut(key) {
            drawer.requires_validation = true;
            drawer.completeness = None;
            drawer.queries.clear();
            for record in drawer.records.values_mut() {
                record.requires_validation = true;
            }
        }
        if self.writable {
            self.persist()?;
        }
        Ok(())
    }

    pub fn mark_requires_validation(&mut self, key: &str) -> Result<()> {
        self.invalidate_drawer(key)
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn read_only_cache_rejects_persist() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wardrobe_cache_ro_{nanos}"));
        std::fs::create_dir_all(&root).unwrap();
        let cache = PersistentCache::open(&root, false).unwrap();
        let error = cache.persist().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ReadOnlyFilesystem);
        let mut writable = PersistentCache::open(&root, true).unwrap();
        writable.drawer_mut("book").revision = 4;
        writable.persist().unwrap();
        writable.invalidate_drawer("book").unwrap();
        writable.mark_requires_validation("book").unwrap();
        let reloaded = PersistentCache::open(&root, true).unwrap();
        assert!(reloaded.drawer("book").unwrap().requires_validation);
        assert!(now_unix_ms() > 0);
        let _ = std::fs::remove_dir_all(root);
    }
}
