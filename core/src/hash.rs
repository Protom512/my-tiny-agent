//! Content hashing for specs, oracles, gates, and blobs. One function, one encoding: BLAKE3 hex.

use std::io::Read;
use std::path::Path;

use crate::Result;

pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Hash a file in chunks so large artifacts do not have to fit in memory.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Hash several labeled byte ranges in order. Labels keep concatenation unambiguous.
pub fn hash_parts(parts: &[(&str, &[u8])]) -> String {
    let mut hasher = blake3::Hasher::new();
    for (label, bytes) in parts {
        hasher.update(label.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_stable_and_hex() {
        let value = hash_bytes(b"abc");
        assert_eq!(value.len(), 64);
        assert_eq!(value, hash_bytes(b"abc"));
        assert_ne!(value, hash_bytes(b"abd"));
    }

    #[test]
    fn parts_do_not_alias_concatenation() {
        assert_ne!(hash_parts(&[("a", b"bc")]), hash_parts(&[("ab", b"c")]));
        assert_eq!(
            hash_parts(&[("spec", b"x")]),
            hash_parts(&[("spec", b"x")])
        );
    }
}
