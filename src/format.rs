use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local};

#[inline]
pub fn pack_size(size: u64) -> u32 {
    const TWO_GIB: u64 = 1 << 31;
    if size < TWO_GIB {
        size as u32
    } else {
        let kib = (size >> 10).min(TWO_GIB - 1) as u32;
        kib | 0x8000_0000
    }
}

#[inline]
pub fn unpack_size(packed: u32) -> u64 {
    if (packed & 0x8000_0000) == 0 {
        packed as u64
    } else {
        ((packed & 0x7FFF_FFFF) as u64) << 10
    }
}

pub fn format_size(size: u64) -> String {
    if size >= 1_073_741_824 {
        format!("{:.1}G", size as f64 / 1_073_741_824.0)
    } else if size >= 1_048_576 {
        format!("{:.1}M", size as f64 / 1_048_576.0)
    } else {
        format!("{:.1}K", size as f64 / 1024.0)
    }
}

pub fn trunc_middle(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    let char_count = s.chars().count();
    if char_count <= max_chars {
        return s.to_string();
    }
    if max_chars < 5 {
        return s.chars().take(max_chars).collect();
    }

    let keep = (max_chars - 3) / 2;
    let start_idx = s.char_indices().nth(keep).map_or(0, |(i, _)| i);
    let end_idx = s
        .char_indices()
        .rev()
        .nth(keep - 1)
        .map_or(s.len(), |(i, _)| i);

    let mut out = String::with_capacity(start_idx + 3 + (s.len() - end_idx));
    out.push_str(&s[..start_idx]);
    out.push_str("...");
    out.push_str(&s[end_idx..]);
    out
}

pub fn get_pretty_date(ts: u64) -> String {
    let dt: DateTime<Local> = DateTime::from(UNIX_EPOCH + Duration::from_secs(ts));
    let now = Local::now();
    if dt.date_naive() == now.date_naive() {
        dt.format("%H:%M").to_string()
    } else if dt.year() == now.year() && dt.month() == now.month() {
        dt.format("%d %H:%M").to_string()
    } else if dt.year() == now.year() {
        dt.format("%b %d %H:%M").to_string()
    } else {
        dt.format("%b %d %Y").to_string()
    }
}

pub fn guess_gicon(path: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return "folder";
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => "image-x-generic",
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "video-x-generic",
        "mp3" | "flac" | "ogg" | "wav" | "opus" => "audio-x-generic",
        "pdf" => "application-pdf",
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" => "package-x-generic",
        "rs" | "py" | "sh" | "c" | "cpp" | "js" | "ts" | "toml" | "json" => "text-x-script",
        _ => "text-x-generic",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_roundtrip() {
        assert_eq!(unpack_size(pack_size(0)), 0);
        assert_eq!(unpack_size(pack_size(123_456)), 123_456);
        let big = 5_u64 * 1024 * 1024 * 1024 + 4096;
        assert_eq!(unpack_size(pack_size(big)), big & !1023);
    }

    #[test]
    fn trunc_middle_handles_small_and_utf8() {
        assert_eq!(trunc_middle("abcdef", 10), "abcdef");
        assert_eq!(trunc_middle("abcdef", 5), "a...f");
        assert_eq!(trunc_middle("abcdef", 3), "abc");
        assert_eq!(trunc_middle("abcdef", 0), "");
        assert_eq!(trunc_middle("αβγδεζηθ", 5), "α...θ");
    }
}
