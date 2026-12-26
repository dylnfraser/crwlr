#[cfg(feature = "browser")]
pub mod browser;
pub mod http;

use dom_query::Document;
use url::Url;

use crate::error::Result;
#[cfg(not(feature = "browser"))]
use crate::error::ScrapeError;
#[cfg(feature = "browser")]
use crate::fetch::browser::BrowserFetcher;
use crate::fetch::http::{HttpConfig, HttpFetcher};
use crate::types::{ConditionalHeaders, FetchMode, FetchResult};

const SPA_VISIBLE_TEXT_THRESHOLD: usize = 200;

pub struct AdaptiveFetcher {
    http: HttpFetcher,
    #[cfg(feature = "browser")]
    browser: BrowserFetcher,
}

impl AdaptiveFetcher {
    pub fn new() -> Result<Self> {
        Ok(Self {
            http: HttpFetcher::new()?,
            #[cfg(feature = "browser")]
            browser: BrowserFetcher::new(None, Vec::new()),
        })
    }

    pub fn new_no_proxy() -> Result<Self> {
        Ok(Self {
            http: HttpFetcher::new_no_proxy()?,
            #[cfg(feature = "browser")]
            browser: BrowserFetcher::new(None, Vec::new()),
        })
    }

    pub fn with_http_config(config: &HttpConfig) -> Result<Self> {
        Ok(Self {
            http: HttpFetcher::with_config(config)?,
            #[cfg(feature = "browser")]
            browser: BrowserFetcher::new(config.user_agent.clone(), config.headers.clone()),
        })
    }

    pub fn http(&self) -> &HttpFetcher {
        &self.http
    }

    pub async fn fetch(
        &self,
        url: &Url,
        mode: FetchMode,
        conditional: Option<&ConditionalHeaders>,
    ) -> Result<FetchResult> {
        match mode {
            FetchMode::Never => self.http.fetch_html(url, conditional).await,
            FetchMode::Always => self.fetch_with_browser(url).await,
            FetchMode::Auto => {
                let static_res = self.http.fetch_html(url, conditional).await?;
                if static_res.not_modified || static_res.status != 200 {
                    return Ok(static_res);
                }

                if is_spa_shell(&static_res.html) {
                    tracing::info!(
                        "SPA shell detected for {}; escalating to headless browser",
                        static_res.final_url
                    );
                    match self.fetch_with_browser(&static_res.final_url).await {
                        Ok(browser_res) => Ok(browser_res),
                        Err(err) => {
                            tracing::warn!(
                                "headless browser escalation unavailable for {} ({err}); keeping static HTML",
                                static_res.final_url
                            );
                            Ok(static_res)
                        }
                    }
                } else {
                    Ok(static_res)
                }
            }
        }
    }

    async fn fetch_with_browser(&self, url: &Url) -> Result<FetchResult> {
        #[cfg(feature = "browser")]
        {
            self.browser.fetch_html(url).await
        }
        #[cfg(not(feature = "browser"))]
        {
            let _ = url;
            Err(ScrapeError::BrowserUnavailable(
                "crwlr was compiled without the 'browser' feature".to_string(),
            ))
        }
    }

    pub async fn shutdown(&self) {
        #[cfg(feature = "browser")]
        {
            self.browser.shutdown().await;
        }
    }
}

/// Detect whether an HTTP 200 HTML response is a client-rendered SPA shell that requires
/// headless JavaScript execution.
///
/// Triggers ONLY when:
/// 1. Visible text length (excluding `<script>`, `<style>`, `<noscript>`) is < 200 chars, AND
/// 2. At least one SPA shell indicator is present:
///    - Empty `<div id="root">` or `<div id="app">`
///    - `__NEXT_DATA__` script present with empty/minimal visible body
///    - `<noscript>` containing a JS-required notice
pub fn is_spa_shell(html: &str) -> bool {
    // Fast-path substring pre-check: avoids parsing the DOM on static pages (~95%+ of pages).
    let maybe_spa = html.contains("id=\"root\"")
        || html.contains("id='root'")
        || html.contains("id=\"app\"")
        || html.contains("id='app'")
        || html.contains("id=\"__next\"")
        || html.contains("id='__next'")
        || html.contains("__NEXT_DATA__")
        || html.contains("<noscript")
        || html.contains("<NOSCRIPT");
    if !maybe_spa {
        return false;
    }

    let doc = Document::from(html);

    let has_empty_root_or_app = has_empty_mount_node(&doc, "#root")
        || has_empty_mount_node(&doc, "#app")
        || has_empty_mount_node(&doc, "#__next");

    let has_next_data =
        doc.select("script#__NEXT_DATA__").length() > 0 || html.contains("__NEXT_DATA__");

    let has_noscript_js_notice = doc.select("noscript").iter().any(|n| {
        let lower = n.text().to_ascii_lowercase();
        lower.contains("javascript") || lower.contains("enable js") || lower.contains("need js")
    });

    if !(has_empty_root_or_app || has_next_data || has_noscript_js_notice) {
        return false;
    }

    // Remove non-visible tags before measuring visible text length.
    doc.select("script, style, noscript, template, head")
        .remove();
    let visible_text = doc.text();
    let collapsed_len: usize = visible_text
        .split_whitespace()
        .map(|w| w.len() + 1)
        .sum::<usize>()
        .saturating_sub(1);

    collapsed_len < SPA_VISIBLE_TEXT_THRESHOLD
}

fn has_empty_mount_node(doc: &Document, selector: &str) -> bool {
    let sel = doc.select(selector);
    if sel.length() == 0 {
        return false;
    }
    sel.iter().any(|node| node.text().trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_react_spa_shell() {
        let html = r#"<!DOCTYPE html>
<html>
<head><title>My App</title></head>
<body>
  <noscript>You need to enable JavaScript to run this app.</noscript>
  <div id="root"></div>
  <script src="/static/js/bundle.js"></script>
</body>
</html>"#;
        assert!(is_spa_shell(html));
    }

    #[test]
    fn detects_nextjs_empty_body_shell() {
        let html = r#"<!DOCTYPE html>
<html>
<head><title>Next App</title></head>
<body>
  <div id="__next"></div>
  <script id="__NEXT_DATA__" type="application/json">{"props":{}}</script>
</body>
</html>"#;
        assert!(is_spa_shell(html));
    }

    #[test]
    fn does_not_false_positive_on_short_static_page() {
        let html = r#"<!DOCTYPE html>
<html>
<head><title>Example Domain</title></head>
<body>
  <div>
    <h1>Example Domain</h1>
    <p>This domain is for use in illustrative examples in documents.</p>
  </div>
</body>
</html>"#;
        assert!(!is_spa_shell(html));
    }

    #[test]
    fn does_not_trigger_when_spa_has_ssr_content() {
        let long_body = "Real server-rendered documentation content. ".repeat(15);
        let html = format!(
            r#"<!DOCTYPE html>
<html>
<head><title>SSR App</title></head>
<body>
  <div id="root"><main><h1>Docs</h1><p>{long_body}</p></main></div>
  <script id="__NEXT_DATA__" type="application/json">{{}}</script>
</body>
</html>"#
        );
        assert!(!is_spa_shell(&html));
    }
}
