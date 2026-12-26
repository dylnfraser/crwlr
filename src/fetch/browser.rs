use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams as FetchEnableParams, EventRequestPaused,
    FailRequestParams, RequestPattern,
};
use chromiumoxide::cdp::browser_protocol::network::{
    ErrorReason, Headers, ResourceType, SetExtraHttpHeadersParams,
};
use futures::StreamExt;
use tokio::sync::{RwLock, Semaphore};
use tokio::task::JoinHandle;
use url::Url;

use crate::error::{Result, ScrapeError};
use crate::fetch::http::DEFAULT_USER_AGENT;
use crate::types::FetchResult;

const RECYCLE_EVERY: usize = 50;
const MAX_CONCURRENT_TABS: usize = 4;
const NAV_TIMEOUT: Duration = Duration::from_secs(30);
const SPA_HYDRATION_MAX_WAIT: Duration = Duration::from_millis(1500);
const SPA_HYDRATION_POLL_INTERVAL: Duration = Duration::from_millis(25);

const MACOS_CHROME_PATHS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
];

const PATH_CHROME_BINS: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "chrome",
];

pub fn find_chrome_executable() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("CRWLR_CHROME_PATH") {
        let p = PathBuf::from(env_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    for candidate in MACOS_CHROME_PATHS {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }

    for bin in PATH_CHROME_BINS {
        if let Ok(found) = which::which(bin) {
            return Some(found);
        }
    }

    None
}

struct BrowserInstance {
    browser: Browser,
    handler_task: JoinHandle<()>,
    fetch_count: AtomicUsize,
}

impl BrowserInstance {
    async fn launch(executable: &PathBuf) -> Result<Self> {
        let config = BrowserConfig::builder()
            .chrome_executable(executable)
            .new_headless_mode()
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .build()
            .map_err(ScrapeError::Browser)?;

        let (browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|e| ScrapeError::Browser(format!("failed to launch Chrome: {e}")))?;

        let handler_task = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(err) = event {
                    tracing::debug!("chromiumoxide handler event error: {err}");
                }
            }
        });

        Ok(Self {
            browser,
            handler_task,
            fetch_count: AtomicUsize::new(0),
        })
    }

    async fn close(mut self) {
        if let Err(err) = self.browser.close().await {
            tracing::debug!("browser close warning: {err}");
        }
        let _ = self.browser.wait().await;
        self.handler_task.abort();
    }
}

pub struct BrowserFetcher {
    state: RwLock<Option<BrowserInstance>>,
    tab_semaphore: Arc<Semaphore>,
    user_agent: String,
    extra_headers: Vec<(String, String)>,
}

impl BrowserFetcher {
    pub fn new(user_agent: Option<String>, extra_headers: Vec<(String, String)>) -> Self {
        let mut resolved_ua = user_agent.filter(|s| !s.trim().is_empty());
        let mut filtered_headers = Vec::with_capacity(extra_headers.len());

        for (k, v) in extra_headers {
            if k.trim().eq_ignore_ascii_case("user-agent") {
                if resolved_ua.is_none() && !v.trim().is_empty() {
                    resolved_ua = Some(v.trim().to_string());
                }
            } else {
                filtered_headers.push((k, v));
            }
        }

        Self {
            state: RwLock::new(None),
            tab_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_TABS)),
            user_agent: resolved_ua.unwrap_or_else(|| DEFAULT_USER_AGENT.to_string()),
            extra_headers: filtered_headers,
        }
    }

    pub async fn fetch_html(&self, url: &Url) -> Result<FetchResult> {
        let executable = find_chrome_executable().ok_or_else(|| {
            ScrapeError::BrowserUnavailable(
                "Chrome/Chromium executable not found; set CRWLR_CHROME_PATH or install Chrome"
                    .to_string(),
            )
        })?;

        let _tab_permit = self
            .tab_semaphore
            .acquire()
            .await
            .map_err(|e| ScrapeError::Browser(e.to_string()))?;

        // Check if we need to initialize or recycle (write lock waits for active tabs to finish).
        let needs_init_or_recycle = {
            let guard = self.state.read().await;
            match guard.as_ref() {
                None => true,
                Some(inst) => inst.fetch_count.load(Ordering::Relaxed) >= RECYCLE_EVERY,
            }
        };

        if needs_init_or_recycle {
            let mut guard = self.state.write().await;
            if let Some(inst) = guard.as_ref()
                && inst.fetch_count.load(Ordering::Relaxed) >= RECYCLE_EVERY
                && let Some(old) = guard.take()
            {
                tracing::debug!("recycling headless Chrome instance after {RECYCLE_EVERY} fetches");
                old.close().await;
            }
            if guard.is_none() {
                tracing::debug!(
                    "lazily launching headless Chrome at {}",
                    executable.display()
                );
                let launched = BrowserInstance::launch(&executable).await?;
                *guard = Some(launched);
            }
        }

        // Hold only a shared read lock while opening a tab and navigating so multiple
        // SPA pages render concurrently in parallel tabs.
        let guard = self.state.read().await;
        let Some(instance) = guard.as_ref() else {
            return Err(ScrapeError::Browser(
                "browser instance failed to initialize".to_string(),
            ));
        };
        instance.fetch_count.fetch_add(1, Ordering::Relaxed);

        let page = instance
            .browser
            .new_page("about:blank")
            .await
            .map_err(|e| ScrapeError::Browser(format!("failed to open page: {e}")))?;

        let result = fetch_with_page(&page, url, &self.user_agent, &self.extra_headers).await;

        // Always close the tab to free renderer memory.
        if let Err(err) = page.close().await {
            tracing::debug!("failed to close headless page: {err}");
        }

        result
    }

    pub async fn shutdown(&self) {
        let mut guard = self.state.write().await;
        if let Some(inst) = guard.take() {
            inst.close().await;
        }
    }
}

impl Default for BrowserFetcher {
    fn default() -> Self {
        Self::new(None, Vec::new())
    }
}

async fn fetch_with_page(
    page: &chromiumoxide::Page,
    url: &Url,
    user_agent: &str,
    extra_headers: &[(String, String)],
) -> Result<FetchResult> {
    let _ = page.set_user_agent(user_agent).await;

    if !extra_headers.is_empty() {
        let mut header_obj = serde_json::Map::with_capacity(extra_headers.len());
        for (k, v) in extra_headers {
            header_obj.insert(k.clone(), serde_json::Value::String(v.clone()));
        }
        let _ = page
            .execute(SetExtraHttpHeadersParams::new(Headers::new(
                serde_json::Value::Object(header_obj),
            )))
            .await;
    }

    // Intercept and abort heavy non-content resource types (images, fonts, media, stylesheets).
    let blocked_types = [
        ResourceType::Image,
        ResourceType::Font,
        ResourceType::Media,
        ResourceType::Stylesheet,
    ];
    let patterns: Vec<RequestPattern> = blocked_types
        .iter()
        .map(|rt| RequestPattern::builder().resource_type(rt.clone()).build())
        .collect();

    let interceptor_task = match page
        .execute(FetchEnableParams::builder().patterns(patterns).build())
        .await
    {
        Ok(_) => match page.event_listener::<EventRequestPaused>().await {
            Ok(mut events) => {
                let page_clone = page.clone();
                Some(tokio::spawn(async move {
                    while let Some(event) = events.next().await {
                        let req_id = event.request_id.clone();
                        let should_abort = matches!(
                            event.resource_type,
                            ResourceType::Image
                                | ResourceType::Font
                                | ResourceType::Media
                                | ResourceType::Stylesheet
                        );
                        if should_abort {
                            let _ = page_clone
                                .execute(FailRequestParams::new(
                                    req_id,
                                    ErrorReason::BlockedByClient,
                                ))
                                .await;
                        } else {
                            let _ = page_clone.execute(ContinueRequestParams::new(req_id)).await;
                        }
                    }
                }))
            }
            Err(_) => None,
        },
        Err(err) => {
            tracing::debug!("failed to enable CDP Fetch interception: {err}");
            None
        }
    };

    let nav_res = tokio::time::timeout(NAV_TIMEOUT, async {
        page.goto(url.as_str()).await?;
        let _ = page.wait_for_navigation().await;
        wait_for_spa_hydration(page).await;
        let final_url_str = page.url().await?.unwrap_or_else(|| url.to_string());
        let html = page.content().await?;
        Ok::<(String, String), chromiumoxide::error::CdpError>((final_url_str, html))
    })
    .await;

    if let Some(task) = interceptor_task {
        task.abort();
    }

    let (final_url_str, html) = match nav_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            return Err(ScrapeError::Browser(format!(
                "headless navigation failed for {url}: {err}"
            )));
        }
        Err(_) => {
            return Err(ScrapeError::Browser(format!(
                "headless navigation timed out for {url}"
            )));
        }
    };

    let final_url = Url::parse(&final_url_str).unwrap_or_else(|_| url.clone());

    Ok(FetchResult {
        final_url,
        status: 200,
        html,
        etag: None,
        last_modified: None,
        not_modified: false,
        used_browser: true,
    })
}

/// Poll until the page finishes loading and renders visible text (finishes in ~25-50ms on fast
/// SPAs while giving slower SPAs up to `SPA_HYDRATION_MAX_WAIT` to hydrate).
async fn wait_for_spa_hydration(page: &chromiumoxide::Page) {
    const READY_JS: &str = r#"(() => {
        if (document.readyState !== 'complete') return false;
        const text = (document.body && document.body.innerText) ? document.body.innerText.trim() : '';
        return text.length >= 100;
    })()"#;

    let deadline = tokio::time::Instant::now() + SPA_HYDRATION_MAX_WAIT;
    loop {
        if let Ok(eval) = page.evaluate(READY_JS).await
            && eval.into_value::<bool>().unwrap_or(false)
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(SPA_HYDRATION_POLL_INTERVAL).await;
    }
}
