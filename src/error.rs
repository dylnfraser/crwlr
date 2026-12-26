use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScrapeError {
    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),

    #[error("HTTP request failed for {url}: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("HTTP {status} for {url}")]
    HttpStatus { url: String, status: u16 },

    #[error("unsupported content type '{content_type}' for {url}")]
    UnsupportedContentType { url: String, content_type: String },

    #[error("HTML extraction failed: {0}")]
    Extraction(String),

    #[error("Markdown conversion failed: {0}")]
    Markdown(String),

    #[error("headless browser unavailable: {0}")]
    BrowserUnavailable(String),

    #[error("headless browser error: {0}")]
    Browser(String),

    #[error("invalid glob pattern: {0}")]
    Glob(#[from] globset::Error),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("XML parsing error: {0}")]
    Xml(String),

    #[error("disallowed by robots.txt: {0}")]
    RobotsDisallowed(String),
}

pub type Result<T> = std::result::Result<T, ScrapeError>;
