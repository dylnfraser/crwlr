use std::time::Duration;

use reqwest::header::{
    ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderName, HeaderValue,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, RETRY_AFTER,
};
use reqwest::{Client, StatusCode};
use url::Url;

use crate::error::{Result, ScrapeError};
use crate::types::{ConditionalHeaders, FetchResult};

pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 crwlr/0.1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTML_BYTES: usize = 16 * 1024 * 1024; // 16 MiB safety cap
const MAX_ASSET_BYTES: usize = 32 * 1024 * 1024; // 32 MiB safety cap for images
const MAX_RETRIES: u32 = 3;
const INITIAL_BACKOFF_MS: u64 = 500;
const MAX_RETRY_AFTER_SECS: u64 = 30;

#[derive(Debug, Clone, Default)]
pub struct HttpConfig {
    pub user_agent: Option<String>,
    pub headers: Vec<(String, String)>,
    pub disable_proxy: bool,
}

#[derive(Debug, Clone)]
pub struct HttpFetcher {
    client: Client,
}

impl HttpFetcher {
    pub fn new() -> Result<Self> {
        Self::with_config(&HttpConfig::default())
    }

    pub fn new_no_proxy() -> Result<Self> {
        Self::with_config(&HttpConfig {
            disable_proxy: true,
            ..Default::default()
        })
    }

    pub fn with_config(config: &HttpConfig) -> Result<Self> {
        let mut default_headers = HeaderMap::new();
        let mut custom_ua = config
            .user_agent
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string);

        for (name, value) in &config.headers {
            let trimmed_name = name.trim();
            let trimmed_val = value.trim();
            if trimmed_name.eq_ignore_ascii_case("user-agent") {
                if custom_ua.is_none() && !trimmed_val.is_empty() {
                    custom_ua = Some(trimmed_val.to_string());
                }
                continue;
            }
            let header_name = HeaderName::from_bytes(trimmed_name.as_bytes()).map_err(|e| {
                ScrapeError::Extraction(format!("invalid HTTP header name '{name}': {e}"))
            })?;
            let header_val = HeaderValue::from_str(trimmed_val).map_err(|e| {
                ScrapeError::Extraction(format!("invalid HTTP header value for '{name}': {e}"))
            })?;
            default_headers.append(header_name, header_val);
        }

        let ua = custom_ua.as_deref().unwrap_or(DEFAULT_USER_AGENT);

        let mut builder = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent(ua)
            .tcp_nodelay(true)
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(60));

        if !default_headers.is_empty() {
            builder = builder.default_headers(default_headers);
        }
        if config.disable_proxy {
            builder = builder.no_proxy();
        }

        let client = builder.build().map_err(|source| ScrapeError::Http {
            url: "<client-init>".to_string(),
            source,
        })?;
        Ok(Self { client })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub async fn fetch_html(
        &self,
        url: &Url,
        conditional: Option<&ConditionalHeaders>,
    ) -> Result<FetchResult> {
        let response = self
            .send_with_retry(url, || {
                let mut req = self
                    .client
                    .get(url.clone())
                    .header(
                        ACCEPT,
                        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
                    )
                    .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9");

                if let Some(cond) = conditional {
                    if let Some(etag) = &cond.etag {
                        req = req.header(IF_NONE_MATCH, etag);
                    }
                    if let Some(last_modified) = &cond.last_modified {
                        req = req.header(IF_MODIFIED_SINCE, last_modified);
                    }
                }
                req
            })
            .await?;

        let final_url = response.url().clone();
        let status = response.status();

        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let last_modified = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);

        if status == StatusCode::NOT_MODIFIED {
            return Ok(FetchResult {
                final_url,
                status: status.as_u16(),
                html: String::new(),
                etag,
                last_modified,
                not_modified: true,
                used_browser: false,
            });
        }

        if !status.is_success() {
            return Err(ScrapeError::HttpStatus {
                url: final_url.to_string(),
                status: status.as_u16(),
            });
        }

        if let Some(ct_header) = response.headers().get(CONTENT_TYPE)
            && let Ok(ct_str) = ct_header.to_str()
            && !is_allowed_document_content_type(ct_str)
        {
            return Err(ScrapeError::UnsupportedContentType {
                url: final_url.to_string(),
                content_type: ct_str.to_string(),
            });
        }

        let html = read_text_capped(response, &final_url, MAX_HTML_BYTES).await?;

        Ok(FetchResult {
            final_url,
            status: status.as_u16(),
            html,
            etag,
            last_modified,
            not_modified: false,
            used_browser: false,
        })
    }

    pub async fn fetch_text(&self, url: &Url) -> Result<Option<(Url, String)>> {
        let response = self
            .send_with_retry(url, || self.client.get(url.clone()))
            .await?;

        let status = response.status();
        if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(ScrapeError::HttpStatus {
                url: response.url().to_string(),
                status: status.as_u16(),
            });
        }

        let final_url = response.url().clone();
        let text = read_text_capped(response, &final_url, MAX_HTML_BYTES).await?;

        Ok(Some((final_url, text)))
    }

    pub async fn fetch_bytes(&self, url: &Url) -> Result<(Option<String>, Vec<u8>)> {
        let response = self
            .send_with_retry(url, || self.client.get(url.clone()))
            .await?;

        let status = response.status();
        if !status.is_success() {
            return Err(ScrapeError::HttpStatus {
                url: response.url().to_string(),
                status: status.as_u16(),
            });
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);

        let final_url = response.url().clone();
        let bytes = read_bytes_capped(response, &final_url, MAX_ASSET_BYTES).await?;

        Ok((content_type, bytes))
    }

    async fn send_with_retry<F>(&self, url: &Url, build_req: F) -> Result<reqwest::Response>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        let mut attempt = 0u32;

        loop {
            let resp = build_req()
                .send()
                .await
                .map_err(|source| ScrapeError::Http {
                    url: url.to_string(),
                    source,
                })?;

            let status = resp.status();
            if matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) && attempt < MAX_RETRIES
            {
                let delay = compute_retry_delay(&resp, attempt);
                tracing::warn!(
                    "HTTP {} for {}; honoring backoff and retrying in {}ms ({}/{})",
                    status.as_u16(),
                    resp.url(),
                    delay.as_millis(),
                    attempt + 1,
                    MAX_RETRIES
                );
                attempt += 1;
                tokio::time::sleep(delay).await;
                continue;
            }

            return Ok(resp);
        }
    }
}

async fn read_text_capped(
    response: reqwest::Response,
    final_url: &Url,
    max_bytes: usize,
) -> Result<String> {
    if let Some(len) = response.content_length() {
        if len > max_bytes as u64 {
            return Err(ScrapeError::UnsupportedContentType {
                url: final_url.to_string(),
                content_type: format!("response too large ({len} bytes > {max_bytes} limit)"),
            });
        }
        // Known safe size: let reqwest decode Content-Type charset directly.
        return response.text().await.map_err(|source| ScrapeError::Http {
            url: final_url.to_string(),
            source,
        });
    }

    // Unknown Content-Length (chunked): stream with a hard byte cap, then decode honoring charset.
    let charset = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(extract_charset)
        .map(ToString::to_string);

    let bytes = read_bytes_capped(response, final_url, max_bytes).await?;
    Ok(decode_text_bytes(bytes, charset.as_deref()))
}

fn decode_text_bytes(bytes: Vec<u8>, charset: Option<&str>) -> String {
    if let Some(label) = charset
        && let Some(encoding) = encoding_rs::Encoding::for_label(label.as_bytes())
        && encoding != encoding_rs::UTF_8
    {
        let (decoded, _, _) = encoding.decode(&bytes);
        return decoded.into_owned();
    }

    // Zero-copy fast path for UTF-8.
    match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

fn extract_charset(content_type: &str) -> Option<&str> {
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case("charset=") {
            let val = trimmed[8..].trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

async fn read_bytes_capped(
    mut response: reqwest::Response,
    final_url: &Url,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(ScrapeError::UnsupportedContentType {
            url: final_url.to_string(),
            content_type: format!("response too large ({len} bytes > {max_bytes} limit)"),
        });
    }

    let initial_cap = response
        .content_length()
        .map(|l| (l as usize).min(max_bytes))
        .unwrap_or(8192);
    let mut buf = Vec::with_capacity(initial_cap);

    while let Some(chunk) = response.chunk().await.map_err(|source| ScrapeError::Http {
        url: final_url.to_string(),
        source,
    })? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ScrapeError::UnsupportedContentType {
                url: final_url.to_string(),
                content_type: format!("response exceeded {max_bytes} byte limit"),
            });
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

fn compute_retry_delay(response: &reqwest::Response, attempt: u32) -> Duration {
    if let Some(val) = response.headers().get(RETRY_AFTER)
        && let Ok(raw) = val.to_str()
        && let Some(parsed) = parse_retry_after(raw)
    {
        return parsed.min(Duration::from_secs(MAX_RETRY_AFTER_SECS));
    }

    let backoff_ms = INITIAL_BACKOFF_MS.saturating_mul(1u64 << attempt.min(6));
    Duration::from_millis(backoff_ms).min(Duration::from_secs(MAX_RETRY_AFTER_SECS))
}

fn parse_retry_after(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        let now = chrono::Utc::now();
        let delta = dt.with_timezone(&chrono::Utc) - now;
        let secs = delta.num_seconds().max(0) as u64;
        return Some(Duration::from_secs(secs));
    }
    None
}

pub fn is_allowed_document_content_type(content_type: &str) -> bool {
    let mime = content_type.split(';').next().unwrap_or("").trim();

    mime.is_empty()
        || mime.eq_ignore_ascii_case("text/html")
        || mime.eq_ignore_ascii_case("application/xhtml+xml")
        || mime.eq_ignore_ascii_case("application/xml")
        || mime.eq_ignore_ascii_case("text/xml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_guard_accepts_html_and_xml() {
        assert!(is_allowed_document_content_type("text/html; charset=utf-8"));
        assert!(is_allowed_document_content_type("application/xhtml+xml"));
        assert!(is_allowed_document_content_type("application/xml"));
        assert!(is_allowed_document_content_type("text/xml; charset=UTF-8"));
    }

    #[test]
    fn content_type_guard_rejects_binaries() {
        assert!(!is_allowed_document_content_type("application/pdf"));
        assert!(!is_allowed_document_content_type("image/png"));
        assert!(!is_allowed_document_content_type(
            "application/octet-stream"
        ));
        assert!(!is_allowed_document_content_type("application/json"));
    }

    #[test]
    fn decodes_non_utf8_charset_bytes_accurately() {
        assert_eq!(
            extract_charset("text/html; charset=ISO-8859-1"),
            Some("ISO-8859-1")
        );
        assert_eq!(
            extract_charset("text/html; charset=\"windows-1252\""),
            Some("windows-1252")
        );
        // "café" in ISO-8859-1: 0x63 0x61 0x66 0xE9
        let latin1 = vec![0x63, 0x61, 0x66, 0xE9];
        assert_eq!(decode_text_bytes(latin1, Some("ISO-8859-1")), "café");
    }
}
