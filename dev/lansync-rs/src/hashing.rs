//! 哈希：流式 BLAKE2b（32 字节摘要），与 Python `hashlib.blake2b(digest_size=32)` 一致。

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use blake2::digest::consts::U32;
use blake2::digest::Update;
use blake2::{Blake2b, Digest};

pub const DIGEST_SIZE: usize = 32;
pub const CHUNK: usize = 1024 * 1024;

pub type Hasher = Blake2b<U32>;

#[derive(Debug)]
pub enum HashError {
    Cancelled,
    Io(io::Error),
}

impl std::fmt::Display for HashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HashError::Cancelled => write!(f, "cancelled"),
            HashError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for HashError {}

pub fn new_hasher() -> Hasher {
    Blake2b::<U32>::new()
}

pub fn finish(hasher: Hasher) -> String {
    hex::encode(hasher.finalize())
}

pub fn hash_bytes(data: &[u8]) -> String {
    let mut h = new_hasher();
    Update::update(&mut h, data);
    finish(h)
}

/// 流式读取文件并计算摘要；`cancel` 返回 true 时立即中止。
pub fn hash_file(
    path: &Path,
    chunk_size: usize,
    cancel: &AtomicBool,
) -> Result<String, HashError> {
    let mut file = File::open(path).map_err(HashError::Io)?;
    let mut hasher = new_hasher();
    let mut buf = vec![0u8; chunk_size.max(4096)];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(HashError::Cancelled);
        }
        let n = file.read(&mut buf).map_err(HashError::Io)?;
        if n == 0 {
            break;
        }
        Update::update(&mut hasher, &buf[..n]);
    }
    Ok(finish(hasher))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn empty_digest_matches_python() {
        // python -c "import hashlib; print(hashlib.blake2b(digest_size=32).hexdigest())"
        assert_eq!(
            hash_bytes(b""),
            "0e5751c026e543b2e8ab2eb06099daa1d1e5df47778f7787faab45cdf12fe3a8"
        );
    }

    #[test]
    fn file_digest_matches_bytes() {
        let dir = crate::testutil::test_dir("hash-file");
        let path = dir.join("a.bin");
        std::fs::write(&path, b"hello world").unwrap();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            hash_file(&path, 4, &cancel).unwrap(),
            hash_bytes(b"hello world")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}