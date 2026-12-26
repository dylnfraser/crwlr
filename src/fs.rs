use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{Result, ScrapeError};
use crate::normalize::normalize_url;
use crate::types::Manifest;

const MAX_SEGMENT_LEN: usize = 100;
const MANIFEST_FILENAME: &str = ".manifest.json";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Deterministic URL-to-relative-path mapping using the `<dir>/index.md` convention
/// so routes like `/docs/api` and `/docs/api/auth` never collide on disk.
pub fn url_to_relative_path(url: &Url) -> PathBuf {
    let normalized = normalize_url(url);
    url_to_relative_path_normalized(&normalized)
}

/// Fast path when `normalized` has already been passed through `normalize_url`.
pub fn url_to_relative_path_normalized(normalized: &Url) -> PathBuf {
    let mut rel = PathBuf::new();

    if let Some(segments) = normalized.path_segments() {
        for seg in segments {
            if seg.is_empty() {
                continue;
            }
            rel.push(sanitize_segment(seg));
        }
    }

    if let Some(query) = normalized.query()
        && !query.is_empty()
    {
        let digest = hex::encode(Sha256::digest(query.as_bytes()));
        rel.push(format!("q-{}", &digest[..12]));
    }

    rel.push("index.md");
    rel
}

pub fn sanitize_segment(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();

    cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        cleaned = "_".to_string();
    }

    if is_windows_reserved_name(&cleaned) {
        cleaned = format!("_{cleaned}");
    }

    if cleaned.len() > MAX_SEGMENT_LEN {
        let digest = hex::encode(Sha256::digest(raw.as_bytes()));
        let prefix_budget = MAX_SEGMENT_LEN.saturating_sub(9);
        let mut prefix = String::new();
        for ch in cleaned.chars() {
            if prefix.len() + ch.len_utf8() > prefix_budget {
                break;
            }
            prefix.push(ch);
        }
        cleaned = format!("{prefix}-{}", &digest[..8]);
    }

    cleaned
}

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    WINDOWS_RESERVED
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// Compute a POSIX-style relative path from one file (e.g. `docs/api/index.md`)
/// to another file (e.g. `docs/guide/index.md` -> `../guide/index.md`).
pub fn relative_path_between_files(from_file: &Path, to_file: &Path) -> String {
    let from_dir = from_file.parent().unwrap_or_else(|| Path::new(""));
    let from_parts: Vec<&std::ffi::OsStr> = from_dir
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let to_parts: Vec<&std::ffi::OsStr> = to_file
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();

    let common = from_parts
        .iter()
        .zip(to_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let ups = from_parts.len() - common;
    let downs = &to_parts[common..];
    if ups == 0 && downs.is_empty() {
        return "index.md".to_string();
    }

    let mut out = String::with_capacity(ups * 3 + downs.len() * 12);
    for idx in 0..ups {
        if idx > 0 {
            out.push('/');
        }
        out.push_str("..");
    }
    for part in downs {
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&part.to_string_lossy());
    }
    out
}

/// Atomically write `data` to `path` by writing to a sibling `.tmp` file and renaming.
pub async fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| ScrapeError::Io {
                path: parent.display().to_string(),
                source,
            })?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.{}.{seq}.tmp", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    tokio::fs::write(&tmp_path, data)
        .await
        .map_err(|source| ScrapeError::Io {
            path: tmp_path.display().to_string(),
            source,
        })?;

    if let Err(source) = tokio::fs::rename(&tmp_path, path).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(ScrapeError::Io {
            path: path.display().to_string(),
            source,
        });
    }

    Ok(())
}

pub fn manifest_path(out_dir: &Path) -> PathBuf {
    out_dir.join(MANIFEST_FILENAME)
}

pub async fn load_manifest(out_dir: &Path) -> Result<Manifest> {
    let path = manifest_path(out_dir);
    match tokio::fs::read(&path).await {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Manifest::default()),
        Err(source) => Err(ScrapeError::Io {
            path: path.display().to_string(),
            source,
        }),
    }
}

pub async fn save_manifest(out_dir: &Path, manifest: &Manifest) -> Result<()> {
    let path = manifest_path(out_dir);
    let bytes = serde_json::to_vec_pretty(manifest)?;
    write_atomic(&path, &bytes).await
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avoids_file_directory_collisions() {
        let a = url_to_relative_path(&Url::parse("https://example.com/docs/api").unwrap());
        let b = url_to_relative_path(&Url::parse("https://example.com/docs/api/auth").unwrap());
        let root = url_to_relative_path(&Url::parse("https://example.com/").unwrap());

        assert_eq!(root, PathBuf::from("index.md"));
        assert_eq!(a, PathBuf::from("docs/api/index.md"));
        assert_eq!(b, PathBuf::from("docs/api/auth/index.md"));
    }

    #[test]
    fn sanitizes_unsafe_and_long_segments() {
        assert_eq!(sanitize_segment("a:b?c*d"), "a_b_c_d");
        assert_eq!(sanitize_segment("CON"), "_CON");
        let long = "a".repeat(150);
        let sanitized = sanitize_segment(&long);
        assert!(sanitized.len() <= MAX_SEGMENT_LEN);
    }

    #[test]
    fn computes_relative_paths_between_markdown_files() {
        let from = Path::new("docs/api/index.md");
        let to = Path::new("docs/guide/index.md");
        assert_eq!(relative_path_between_files(from, to), "../guide/index.md");

        let from_root = Path::new("index.md");
        assert_eq!(
            relative_path_between_files(from_root, to),
            "docs/guide/index.md"
        );
    }
}
