use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Default)]
pub struct ConditionalHeaders {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FetchResult {
    pub final_url: Url,
    pub status: u16,
    pub html: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub not_modified: bool,
    pub used_browser: bool,
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub main_only: bool,
    pub selector: Option<String>,
    pub collect_links: bool,
    pub collect_images: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            main_only: true,
            selector: None,
            collect_links: true,
            collect_images: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MarkdownOptions {
    pub frontmatter: bool,
}

#[derive(Debug, Clone)]
pub struct ExtractedPage {
    pub url: Url,
    pub title: Option<String>,
    pub description: Option<String>,
    pub html: String,
    pub links: Vec<Url>,
    pub images: Vec<Url>,
}

#[derive(Debug, Clone)]
pub struct Page {
    pub url: Url,
    pub title: Option<String>,
    pub description: Option<String>,
    pub markdown: String,
    pub scraped_at: DateTime<Utc>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_sha256: String,
}

#[derive(Debug, Clone)]
pub struct CrawlConfig {
    pub start_url: Url,
    pub out_dir: PathBuf,
    pub js: FetchMode,
    pub main_only: bool,
    pub selector: Option<String>,
    pub frontmatter: bool,
    pub depth: usize,
    pub limit: usize,
    pub concurrency: usize,
    pub delay_ms: u64,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub ignore_robots: bool,
    pub rewrite_links: bool,
    pub incremental: bool,
    pub download_images: bool,
    pub quiet: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CrawlReport {
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestEntry {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_sha256: String,
    pub output_path: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: BTreeMap<String, ManifestEntry>,
}
