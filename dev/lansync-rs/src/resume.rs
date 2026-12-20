//! 大文件块级续传与差分协商。
//!
//! 大文件按固定 1 MiB 块计算 BLAKE2b-256；重传前双方交换块哈希，
//! 只传缺失块。断点文件保存在 `<data_dir>/tmp/resume/`，按
//! (folder_id, relpath) 定位，用目标文件哈希/大小校验是否可复用。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use blake2::digest::Update;
use serde_json::json;

use crate::hashing::{self, new_hasher};
use crate::transfer::AtomicWriter;

pub const BLOCK_SIZE: usize = 1024 * 1024;
/// 小于该大小的文件直接整文件传，避免协商开销。
pub const MIN_RESUME_SIZE: i64 = 2 * 1024 * 1024;

/// 第 idx 块的字节数（最后一块可能不足 BLOCK_SIZE）。
pub fn block_len(size: i64, idx: usize) -> usize {
    let start = idx as i64 * BLOCK_SIZE as i64;
    (size - start).clamp(0, BLOCK_SIZE as i64) as usize
}

pub fn block_count(size: i64) -> usize {
    if size <= 0 {
        0
    } else {
        ((size as usize) + BLOCK_SIZE - 1) / BLOCK_SIZE
    }
}

/// 读取整个文件，同时算出每块哈希与整文件哈希。
pub fn scan_blocks(path: &Path) -> io::Result<(Vec<String>, String)> {
    let mut file = File::open(path)?;
    let mut whole = new_hasher();
    let mut blocks = Vec::new();
    let mut buf = vec![0u8; BLOCK_SIZE];
    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        Update::update(&mut whole, &buf[..filled]);
        blocks.push(hashing::hash_bytes(&buf[..filled]));
        if filled < buf.len() {
            break;
        }
    }
    Ok((blocks, hashing::finish(whole)))
}

/// 一个文件的断点接收器。只把对端要发的块写入断点文件，
/// 完成后再整文件组装进目标目录的临时文件。
pub struct PartialFile {
    part_path: PathBuf,
    meta_path: PathBuf,
    file: File,
    size: i64,
    expected_hash: String,
    need: Vec<usize>,
    need_pos: usize,
    block_written: usize,
    written_total: u64,
    discarded: bool,
}

impl PartialFile {
    /// 打开/创建断点文件，并与对端给出的块哈希比对：
    /// 已存在且哈希一致的块跳过，只保留缺失块到 `need`。
    pub fn prepare(
        root: &Path,
        folder_id: &str,
        relpath: &str,
        expected_hash: &str,
        size: i64,
        blocks: &[String],
    ) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let key = hashing::hash_bytes(format!("{folder_id}\0{relpath}").as_bytes());
        let part_path = root.join(format!("{key}.part"));
        let meta_path = root.join(format!("{key}.json"));
        let meta_ok = fs::read_to_string(&meta_path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|value| {
                value.get("hash").and_then(|v| v.as_str()) == Some(expected_hash)
                    && value.get("size").and_then(|v| v.as_i64()) == Some(size)
                    && value.get("block_size").and_then(|v| v.as_i64())
                        == Some(BLOCK_SIZE as i64)
            });
        if !meta_ok || !part_path.is_file() {
            let _ = fs::remove_file(&part_path);
            let _ = fs::remove_file(&meta_path);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part_path)?;
            let meta = json!({
                "hash": expected_hash,
                "size": size,
                "block_size": BLOCK_SIZE,
                "relpath": relpath,
            });
            let tmp = root.join(format!("{key}.json.tmp"));
            let _ = fs::write(&tmp, meta.to_string());
            let _ = fs::rename(&tmp, &meta_path);
            return Ok(Self {
                part_path,
                meta_path,
                file,
                size,
                expected_hash: expected_hash.to_string(),
                need: (0..blocks.len()).collect(),
                need_pos: 0,
                block_written: 0,
                written_total: 0,
                discarded: false,
            });
        }
        let mut file = OpenOptions::new().read(true).write(true).open(&part_path)?;
        let mut need = Vec::new();
        let mut buf = vec![0u8; BLOCK_SIZE];
        for (idx, expected) in blocks.iter().enumerate() {
            let len = block_len(size, idx);
            let mut ok = false;
            if len > 0 {
                let offset = idx as u64 * BLOCK_SIZE as u64;
                if file.seek(SeekFrom::Start(offset)).is_ok()
                    && file.read_exact(&mut buf[..len]).is_ok()
                    && hashing::hash_bytes(&buf[..len]) == *expected
                {
                    ok = true;
                }
            }
            if !ok {
                need.push(idx);
            }
        }
        Ok(Self {
            part_path,
            meta_path,
            file,
            size,
            expected_hash: expected_hash.to_string(),
            need,
            need_pos: 0,
            block_written: 0,
            written_total: 0,
            discarded: false,
        })
    }

    pub fn expected_hash(&self) -> &str {
        &self.expected_hash
    }

    pub fn size(&self) -> i64 {
        self.size
    }

    pub fn need(&self) -> &[usize] {
        &self.need
    }

    /// 已可复用的字节数（已有块），用于进度初始值。
    pub fn progress_base(&self) -> i64 {
        let need_bytes: i64 = self
            .need
            .iter()
            .map(|&idx| block_len(self.size, idx) as i64)
            .sum();
        self.size - need_bytes
    }

    /// 本次会话通过线路收到的断点块字节数。
    pub fn written_total(&self) -> u64 {
        self.written_total
    }

    pub fn is_complete(&self) -> bool {
        self.need_pos >= self.need.len()
    }

    /// 按“发送顺序”写入缺失块数据（调用方必须先发送 need 列表中的块）。
    pub fn write_chunk(&mut self, data: &[u8]) -> io::Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            if self.need_pos >= self.need.len() {
                return Err(io::Error::other("收到多余的块数据"));
            }
            let idx = self.need[self.need_pos];
            let len = block_len(self.size, idx);
            let remaining = len - self.block_written;
            let take = remaining.min(data.len() - offset);
            if self.block_written == 0 {
                self.file
                    .seek(SeekFrom::Start(idx as u64 * BLOCK_SIZE as u64))?;
            }
            self.file.write_all(&data[offset..offset + take])?;
            self.block_written += take;
            self.written_total += take as u64;
            offset += take;
            if self.block_written == len {
                self.need_pos += 1;
                self.block_written = 0;
            }
        }
        Ok(())
    }

    /// 把断点文件组装到目标位置的临时写入器，并复核整文件哈希。
    pub fn copy_into(&mut self, writer: &mut AtomicWriter) -> io::Result<()> {
        if !self.is_complete() {
            return Err(io::Error::other("断点文件尚未收齐"));
        }
        self.file.flush()?;
        self.file.seek(SeekFrom::Start(0))?;
        let mut hasher = new_hasher();
        let mut remaining = self.size;
        let mut buf = vec![0u8; 256 * 1024];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            let n = self.file.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::other("断点文件长度不足"));
            }
            Update::update(&mut hasher, &buf[..n]);
            writer.write(&buf[..n])?;
            remaining -= n as i64;
        }
        let digest = hashing::finish(hasher);
        if digest != self.expected_hash {
            return Err(io::Error::other("哈希校验失败"));
        }
        Ok(())
    }

    /// 连接中断：保留断点文件供下次续传。
    pub fn keep(&mut self) {
        let _ = self.file.flush();
    }

    /// 传输完成或确认损坏：删除断点文件与元数据。
    pub fn discard(&mut self) {
        if self.discarded {
            return;
        }
        self.discarded = true;
        let _ = self.file.flush();
        let _ = fs::remove_file(&self.part_path);
        let _ = fs::remove_file(&self.meta_path);
    }
}

/// 清理超过 `max_age` 的残留断点文件，返回删除的文件数。
pub fn cleanup_old(root: &Path, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > max_age);
        if old && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        crate::testutil::test_dir(name)
    }

    #[test]
    fn scan_blocks_matches_per_block_and_whole_hashes() {
        let dir = test_dir("resume-scan");
        let path = dir.join("big.bin");
        let size = BLOCK_SIZE * 2 + 12345;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &data).unwrap();
        let (blocks, whole) = scan_blocks(&path).unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(block_len(size as i64, 0), BLOCK_SIZE);
        assert_eq!(block_len(size as i64, 2), 12345);
        assert_eq!(blocks[0], hashing::hash_bytes(&data[..BLOCK_SIZE]));
        assert_eq!(blocks[2], hashing::hash_bytes(&data[BLOCK_SIZE * 2..]));
        assert_eq!(whole, hashing::hash_bytes(&data));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_resumes_only_missing_blocks_and_verifies_hash() {
        let dir = test_dir("resume-partial");
        let root = dir.join("resume");
        let src = dir.join("src.bin");
        let size = BLOCK_SIZE * 2 + 5000;
        let data: Vec<u8> = (0..size).map(|i| ((i * 7) % 253) as u8).collect();
        fs::write(&src, &data).unwrap();
        let (blocks, whole) = scan_blocks(&src).unwrap();

        // 第一次会话只收到第 0 块，然后连接中断（保留断点）。
        {
            let mut partial =
                PartialFile::prepare(&root, "folder", "sub/big.bin", &whole, size as i64, &blocks)
                    .unwrap();
            assert_eq!(partial.need(), &[0, 1, 2]);
            assert_eq!(partial.progress_base(), 0);
            partial.write_chunk(&data[..BLOCK_SIZE]).unwrap();
            assert!(!partial.is_complete());
            partial.keep();
        }

        // 第二次会话：第 0 块被识别并复用，只请求 1、2 块。
        let mut partial =
            PartialFile::prepare(&root, "folder", "sub/big.bin", &whole, size as i64, &blocks)
                .unwrap();
        assert_eq!(partial.need(), &[1, 2]);
        assert_eq!(
            partial.progress_base(),
            (size - BLOCK_SIZE - 5000) as i64,
            "已复用的第 0 块应计入进度初始值"
        );
        let need_bytes: Vec<u8> = data[BLOCK_SIZE..].to_vec();
        // 分片写入，模拟按 chunk_size 到达。
        for piece in need_bytes.chunks(300_000) {
            partial.write_chunk(piece).unwrap();
        }
        assert!(partial.is_complete());
        let dest = dir.join("dest.bin");
        let mut writer = AtomicWriter::new(&dest).unwrap();
        partial.copy_into(&mut writer).unwrap();
        writer.commit(None).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), data);
        partial.discard();
        assert!(!PartialFile::prepare(&root, "folder", "sub/big.bin", &whole, size as i64, &blocks)
            .unwrap()
            .need()
            .is_empty());

        // 目标哈希变化：旧断点作废，重新请求全部块。
        let other_hash = hashing::hash_bytes(b"other");
        let fresh =
            PartialFile::prepare(&root, "folder", "sub/big.bin", &other_hash, size as i64, &blocks)
                .unwrap();
        assert_eq!(fresh.need(), &[0, 1, 2]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_rejects_wrong_hash_when_assembling() {
        let dir = test_dir("resume-badhash");
        let root = dir.join("resume");
        let data = vec![7u8; BLOCK_SIZE];
        let blocks = vec![hashing::hash_bytes(&data)];
        let wrong = hashing::hash_bytes(b"different");
        let mut partial =
            PartialFile::prepare(&root, "f", "a.bin", &wrong, data.len() as i64, &blocks).unwrap();
        partial.write_chunk(&data).unwrap();
        let mut writer = AtomicWriter::new(&dir.join("out.bin")).unwrap();
        assert!(partial.copy_into(&mut writer).is_err());
        writer.abort();
        partial.discard();
        let _ = fs::remove_dir_all(&dir);
    }
}
