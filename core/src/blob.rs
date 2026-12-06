//! Content-addressed blob store. Records keep hashes; raw oracle output lives here.

use std::fs;
use std::path::{Path, PathBuf};

use crate::hash;
use crate::Result;

pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Store bytes under their hash and return it. Existing content is left untouched.
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let digest = hash::hash_bytes(bytes);
        let path = self.path(&digest);
        if path.exists() {
            return Ok(digest);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension("tmp");
        fs::write(&temp, bytes)?;
        fs::rename(&temp, &path)?;
        Ok(digest)
    }

    pub fn get(&self, digest: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.path(digest))?)
    }

    fn path(&self, digest: &str) -> PathBuf {
        let (prefix, rest) = digest.split_at(digest.len().min(2));
        self.root.join(prefix).join(rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn put_is_idempotent_and_round_trips() {
        let root = std::env::temp_dir().join(format!("harness-blobs-{}", Uuid::new_v4()));
        let store = BlobStore::new(&root);
        let digest = store.put(b"hello").unwrap();
        assert_eq!(store.put(b"hello").unwrap(), digest);
        assert_eq!(store.get(&digest).unwrap(), b"hello");
        fs::remove_dir_all(root).unwrap();
    }
}
