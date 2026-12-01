use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::time::{Instant, UNIX_EPOCH};

use crate::index::{FileEntry, FileIndex, NAME_CHUNK_BITS, NAME_CHUNK_MASK, NAME_CHUNK_SIZE};

const CACHE_MAGIC: &[u8; 8] = b"FFSX0001";

pub fn cache_file_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("fast-file-search/index.zst"));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".cache/fast-file-search/index.zst"))
}

pub(crate) fn write_cache<W: Write>(index: &FileIndex, w: W) -> std::io::Result<W> {
    let mut enc = zstd::stream::Encoder::new(w, 3)?;
    enc.write_all(CACHE_MAGIC)?;
    enc.write_all(&(index.entries.len() as u64).to_le_bytes())?;
    enc.write_all(&(index.name_chunks.len() as u32).to_le_bytes())?;
    enc.write_all(&(index.dirs_buf.len() as u64).to_le_bytes())?;
    enc.write_all(&(index.dir_offsets.len() as u64).to_le_bytes())?;

    for e in &index.entries {
        enc.write_all(&e.size_packed.to_le_bytes())?;
        enc.write_all(&e.mtime.to_le_bytes())?;
        enc.write_all(&e.name_offset.to_le_bytes())?;
        enc.write_all(&e.meta_bits.to_le_bytes())?;
    }
    for chunk in &index.name_chunks {
        enc.write_all(&(chunk.len() as u32).to_le_bytes())?;
        enc.write_all(chunk.as_bytes())?;
    }
    enc.write_all(index.dirs_buf.as_bytes())?;
    for &off in &index.dir_offsets {
        enc.write_all(&off.to_le_bytes())?;
    }
    enc.finish()
}

pub fn save_index_cache(index: &FileIndex) -> std::io::Result<()> {
    let Some(path) = cache_file_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("zst.tmp");
    let file = File::create(&tmp_path)?;
    let writer = write_cache(index, BufWriter::new(file))?;
    writer.into_inner()?.sync_all()?;
    std::fs::rename(tmp_path, path)?;
    Ok(())
}

fn read_u32_le<R: Read>(r: &mut R) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64_le<R: Read>(r: &mut R) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

pub(crate) fn read_cache<R: Read>(r: R, cached_ts: u64) -> Option<FileIndex> {
    let mut dec = zstd::stream::Decoder::new(r).ok()?;

    let mut magic = [0u8; 8];
    dec.read_exact(&mut magic).ok()?;
    if &magic != CACHE_MAGIC {
        return None;
    }

    let entries_len = read_u64_le(&mut dec).ok()? as usize;
    let chunks_len = read_u32_le(&mut dec).ok()? as usize;
    let dirs_buf_len = read_u64_le(&mut dec).ok()? as usize;
    let dir_offsets_len = read_u64_le(&mut dec).ok()? as usize;

    if entries_len > 50_000_000
        || chunks_len > 65_536
        || dirs_buf_len > 1_073_741_824
        || dir_offsets_len == 0
        || dir_offsets_len > 8_500_000
    {
        return None;
    }

    let mut entries = Vec::with_capacity(entries_len);
    for _ in 0..entries_len {
        entries.push(FileEntry {
            size_packed: read_u32_le(&mut dec).ok()?,
            mtime: read_u32_le(&mut dec).ok()?,
            name_offset: read_u32_le(&mut dec).ok()?,
            meta_bits: read_u32_le(&mut dec).ok()?,
        });
    }

    let mut name_chunks = Vec::with_capacity(chunks_len);
    for _ in 0..chunks_len {
        let len = read_u32_le(&mut dec).ok()? as usize;
        if len > NAME_CHUNK_SIZE {
            return None;
        }
        let mut buf = vec![0u8; len];
        dec.read_exact(&mut buf).ok()?;
        name_chunks.push(String::from_utf8(buf).ok()?);
    }

    let mut dirs_raw = vec![0u8; dirs_buf_len];
    dec.read_exact(&mut dirs_raw).ok()?;
    let dirs_buf = String::from_utf8(dirs_raw).ok()?;

    let mut dir_offsets = Vec::with_capacity(dir_offsets_len);
    let mut prev_off = 0u32;
    for _ in 0..dir_offsets_len {
        let off = read_u32_le(&mut dec).ok()?;
        if off < prev_off || off as usize > dirs_buf.len() {
            return None;
        }
        prev_off = off;
        dir_offsets.push(off);
    }

    let num_dirs = dir_offsets.len() - 1;
    for e in &entries {
        if e.dir_idx() >= num_dirs {
            return None;
        }
        let cidx = (e.name_offset >> NAME_CHUNK_BITS) as usize;
        let start_off = (e.name_offset & NAME_CHUNK_MASK) as usize;
        let end_off = start_off + e.name_len();
        if cidx >= name_chunks.len() || end_off > name_chunks[cidx].len() {
            return None;
        }
    }

    Some(FileIndex {
        entries,
        name_chunks,
        dirs_buf,
        dir_offsets,
        dir_meta: Vec::new(),
        max_dir_root_bonus: 0,
        last_indexed_ts: cached_ts,
        last_scan_ms: 0,
    })
}

pub fn load_index_cache() -> Option<FileIndex> {
    let start = Instant::now();
    let path = cache_file_path()?;
    let file = File::open(&path).ok()?;
    let cached_ts = file
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let idx = read_cache(BufReader::new(file), cached_ts)?;
    eprintln!(
        "Loaded {} cached entries from {:?} in {:?}",
        idx.entries.len(),
        path,
        start.elapsed()
    );
    Some(idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::pack_size;

    fn sample_index() -> FileIndex {
        let name_chunks = vec!["alpha".to_string(), "beta".to_string()];
        let dirs_buf = "/home/u/docs".to_string();
        let dir_offsets = vec![0, 7, 12]; // "/home/u", "/docs"
        let entries = vec![
            FileEntry::new_packed(pack_size(5_000_000_000), 1700, 0, 0, 5, false),
            FileEntry::new_packed(pack_size(0), 1600, 1, 1 << NAME_CHUNK_BITS, 4, true),
        ];
        FileIndex {
            entries,
            name_chunks,
            dirs_buf,
            dir_offsets,
            dir_meta: Vec::new(),
            max_dir_root_bonus: 0,
            last_indexed_ts: 999,
            last_scan_ms: 42,
        }
    }

    #[test]
    fn cache_roundtrip_preserves_chunks_dirs_and_flags() {
        let idx = sample_index();
        let buf = write_cache(&idx, Vec::new()).unwrap();
        let loaded = read_cache(&buf[..], 12345).expect("valid cache should load");

        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.last_indexed_ts, 12345);
        assert_eq!(loaded.get_full_path(&loaded.entries[0]), "/home/u/alpha");
        assert!(!loaded.entries[0].is_dir());
        assert_eq!(
            loaded.entries[0].size(),
            (pack_size(5_000_000_000) as u64 & 0x7FFF_FFFF) << 10
        );
        assert_eq!(loaded.get_full_path(&loaded.entries[1]), "/docs/beta");
        assert!(loaded.entries[1].is_dir());
    }

    #[test]
    fn cache_rejects_bad_magic_and_truncated_stream() {
        let raw = zstd::encode_all(&b"BADMAGIC"[..], 1).unwrap();
        assert!(read_cache(&raw[..], 0).is_none());

        let valid = write_cache(&sample_index(), Vec::new()).unwrap();
        assert!(read_cache(&valid[..valid.len() / 2], 0).is_none());
    }

    #[test]
    fn cache_rejects_out_of_bounds_entry_and_bad_offsets() {
        let mut idx = sample_index();
        idx.entries[0] = FileEntry::new_packed(0, 10, 99, 0, 5, false); // bad dir_idx
        let buf = write_cache(&idx, Vec::new()).unwrap();
        assert!(read_cache(&buf[..], 0).is_none());

        let mut idx2 = sample_index();
        idx2.entries[0] = FileEntry::new_packed(0, 10, 0, 3, 10, false); // name past chunk len
        let buf2 = write_cache(&idx2, Vec::new()).unwrap();
        assert!(read_cache(&buf2[..], 0).is_none());

        let mut idx3 = sample_index();
        idx3.dir_offsets = vec![0, 10, 5]; // non-monotonic
        let buf3 = write_cache(&idx3, Vec::new()).unwrap();
        assert!(read_cache(&buf3[..], 0).is_none());
    }

    #[test]
    fn cache_rejects_corrupt_header_counts() {
        let mut raw = Vec::new();
        raw.extend_from_slice(CACHE_MAGIC);
        raw.extend_from_slice(&(60_000_000u64).to_le_bytes()); // > 50M cap
        raw.extend_from_slice(&(1u32).to_le_bytes());
        raw.extend_from_slice(&(0u64).to_le_bytes());
        raw.extend_from_slice(&(1u64).to_le_bytes());
        let compressed = zstd::encode_all(&raw[..], 1).unwrap();
        assert!(read_cache(&compressed[..], 0).is_none());
    }
}
