use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::types::FetchMode;

#[derive(Debug, Parser)]
#[command(
    name = "crwlr",
    version,
    about = "Local-first web-to-Markdown CLI",
    long_about = "Scrape individual URLs or recursively crawl websites into clean, deterministic Markdown files."
)]
pub struct Cli {
    /// Suppress progress bars and non-error log output
    #[arg(short, long, global = true, default_value_t = false)]
    pub quiet: bool,

    /// Increase logging verbosity (-v for debug, -vv for trace)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Custom HTTP header(s) in "Name: Value" format (repeatable)
    #[arg(short = 'H', long = "header", global = true)]
    pub headers: Vec<String>,

    /// Custom User-Agent header string
    #[arg(long, global = true)]
    pub user_agent: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Scrape a single URL and output Markdown
    Scrape(ScrapeArgs),
    /// Recursively crawl a website and write Markdown files to a directory
    Crawl(CrawlArgs),
    /// Discover same-origin URLs via sitemap.xml and root page links
    Map(MapArgs),
}

#[derive(Debug, Args)]
pub struct CommonExtractArgs {
    /// JavaScript rendering mode
    #[arg(long, value_enum, default_value_t = FetchMode::Auto)]
    pub js: FetchMode,

    /// Extract main content using Readability (default: true)
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set, conflicts_with = "full_body")]
    pub main_only: bool,

    /// Disable Readability and convert the full pruned document body
    #[arg(long, default_value_t = false)]
    pub full_body: bool,

    /// Extract only elements matching this CSS selector before Markdown conversion
    #[arg(long)]
    pub selector: Option<String>,

    /// Prepend YAML frontmatter (title, url, description, scraped_at)
    #[arg(long, default_value_t = false)]
    pub frontmatter: bool,
}

impl CommonExtractArgs {
    pub fn use_main_only(&self) -> bool {
        !self.full_body && self.main_only
    }
}

#[derive(Debug, Args)]
pub struct ScrapeArgs {
    /// URL to scrape
    pub url: String,

    /// Write Markdown to a file instead of stdout
    #[arg(short, long)]
    pub out: Option<PathBuf>,

    #[command(flatten)]
    pub extract: CommonExtractArgs,
}

#[derive(Debug, Args)]
pub struct CrawlArgs {
    /// Seed URL to start crawling from
    pub url: String,

    /// Output directory for Markdown files
    #[arg(short, long)]
    pub out: PathBuf,

    #[command(flatten)]
    pub extract: CommonExtractArgs,

    /// Maximum crawl depth from the seed URL
    #[arg(long, default_value_t = 3)]
    pub depth: usize,

    /// Maximum number of pages to crawl
    #[arg(long, default_value_t = 100)]
    pub limit: usize,

    /// Maximum number of concurrent page fetches
    #[arg(long, default_value_t = 4)]
    pub concurrency: usize,

    /// Minimum delay in milliseconds between requests to the same host
    #[arg(long, default_value_t = 200)]
    pub delay_ms: u64,

    /// Glob pattern(s) of URL paths to include (repeatable)
    #[arg(long)]
    pub include: Vec<String>,

    /// Glob pattern(s) of URL paths to exclude (repeatable)
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Bypass robots.txt rules
    #[arg(long, default_value_t = false)]
    pub ignore_robots: bool,

    /// Rewrite internal same-origin links to relative .md paths
    #[arg(long, default_value_t = false)]
    pub rewrite_links: bool,

    /// Skip unchanged pages using <out>/.manifest.json
    #[arg(long, default_value_t = false)]
    pub incremental: bool,

    /// Download referenced images into <out>/_assets/ and rewrite image links
    #[arg(long, default_value_t = false)]
    pub download_images: bool,
}

#[derive(Debug, Args)]
pub struct MapArgs {
    /// Target website URL to map
    pub url: String,

    /// Maximum number of URLs to output
    #[arg(long, default_value_t = 100)]
    pub limit: usize,

    /// Glob pattern(s) of URL paths to include (repeatable)
    #[arg(long)]
    pub include: Vec<String>,

    /// Glob pattern(s) of URL paths to exclude (repeatable)
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Bypass robots.txt rules
    #[arg(long, default_value_t = false)]
    pub ignore_robots: bool,
}
