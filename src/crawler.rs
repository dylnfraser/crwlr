use std::borrow::Cow;
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};
use indicatif::{ProgressBar, ProgressStyle};
use quick_xml::Reader;
use quick_xml::events::Event;
use robotstxt::DefaultMatcher;
use tokio::sync::{Mutex, RwLock, Semaphore};
use url::Url;

use crate::error::Result;
use crate::extract::extract_page;
use crate::fetch::AdaptiveFetcher;
use crate::fetch::http::HttpFetcher;
use crate::fs::{
    load_manifest, relative_path_between_files, save_manifest, sha256_hex,
    url_to_relative_path_normalized, write_atomic,
};
use crate::markdown::{detect_fence_marker, html_to_markdown_body, render_frontmatter};
use crate::normalize::{ScopeMatcher, normalize_url, same_origin};
use crate::types::{
    ConditionalHeaders, CrawlConfig, CrawlReport, ExtractOptions, FetchMode, Manifest,
    ManifestEntry, MarkdownOptions,
};

const ROBOTS_AGENT: &str = "crwlr";
const MAX_SITEMAP_DEPTH: usize = 3;

#[derive(Debug, Clone, Default)]
pub struct RobotsInfo {
    raw: Option<String>,
    has_disallow: bool,
    sitemaps: Vec<Url>,
}

impl RobotsInfo {
    pub fn is_allowed(&self, url: &Url) -> bool {
        if !self.has_disallow {
            return true;
        }
        let Some(body) = &self.raw else {
            return true;
        };
        let mut matcher = DefaultMatcher::default();
        matcher.one_agent_allowed_by_robots(body, ROBOTS_AGENT, url.as_str())
    }

    pub fn sitemaps(&self) -> &[Url] {
        &self.sitemaps
    }
}

pub async fn fetch_robots(http: &HttpFetcher, origin_url: &Url) -> RobotsInfo {
    let Ok(robots_url) = origin_url.join("/robots.txt") else {
        return RobotsInfo::default();
    };

    match http.fetch_text(&robots_url).await {
        Ok(Some((_, body))) => {
            let sitemaps = parse_sitemaps_from_robots(&body, &robots_url);
            let has_disallow = body.lines().any(|line| {
                let trimmed = line.trim();
                trimmed.len() > 9
                    && trimmed[..9].eq_ignore_ascii_case("disallow:")
                    && !trimmed[9..].trim().is_empty()
            });
            RobotsInfo {
                raw: Some(body),
                has_disallow,
                sitemaps,
            }
        }
        Ok(None) => RobotsInfo::default(),
        Err(err) => {
            tracing::debug!("failed to fetch robots.txt from {robots_url}: {err}");
            RobotsInfo::default()
        }
    }
}

fn parse_sitemaps_from_robots(body: &str, base: &Url) -> Vec<Url> {
    let mut sitemaps = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.len() > 8
            && trimmed[..8].eq_ignore_ascii_case("sitemap:")
            && let Ok(url) = base.join(trimmed[8..].trim())
        {
            sitemaps.push(url);
        }
    }
    sitemaps
}

pub async fn discover_sitemap_urls(
    http: &HttpFetcher,
    origin_url: &Url,
    extra_sitemaps: &[Url],
    max_urls: usize,
) -> Vec<Url> {
    let mut queue: VecDeque<(Url, usize)> = VecDeque::new();
    let mut visited_sitemaps: HashSet<String> = HashSet::new();

    if extra_sitemaps.is_empty() {
        if let Ok(default_sm) = origin_url.join("/sitemap.xml") {
            queue.push_back((default_sm, 0));
        }
    } else {
        for sm in extra_sitemaps {
            queue.push_back((sm.clone(), 0));
        }
    }

    let mut discovered = Vec::new();
    let mut seen_urls = HashSet::new();

    while !queue.is_empty() && discovered.len() < max_urls {
        let mut batch = Vec::new();
        while batch.len() < 4
            && let Some((sm_url, depth)) = queue.pop_front()
        {
            if depth > MAX_SITEMAP_DEPTH {
                continue;
            }
            if visited_sitemaps.insert(sm_url.as_str().to_string()) {
                batch.push((sm_url, depth));
            }
        }
        if batch.is_empty() {
            break;
        }

        let mut tasks = tokio::task::JoinSet::new();
        for (sm_url, depth) in batch {
            let http = http.clone();
            tasks.spawn(async move { (http.fetch_text(&sm_url).await, depth) });
        }

        while let Some(res) = tasks.join_next().await {
            let Ok((Ok(Some((final_sm_url, xml))), depth)) = res else {
                continue;
            };
            let (urls, nested) = parse_sitemap_xml(&xml);
            for raw in urls {
                if discovered.len() >= max_urls {
                    break;
                }
                if let Ok(u) = Url::parse(&raw) {
                    let norm = normalize_url(&u);
                    if (same_origin(origin_url, &norm) || same_origin(&final_sm_url, &norm))
                        && !seen_urls.contains(norm.as_str())
                    {
                        seen_urls.insert(norm.as_str().to_string());
                        discovered.push(norm);
                    }
                }
            }
            for raw_sm in nested {
                if let Ok(u) = Url::parse(&raw_sm) {
                    queue.push_back((u, depth + 1));
                }
            }
        }
    }

    discovered
}

fn parse_sitemap_xml(xml: &str) -> (Vec<String>, Vec<String>) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut urls = Vec::new();
    let mut nested_sitemaps = Vec::new();
    let mut buf = Vec::new();

    let mut in_url = false;
    let mut in_sitemap = false;
    let mut in_loc = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"url" => in_url = true,
                    b"sitemap" => in_sitemap = true,
                    b"loc" => in_loc = true,
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"url" => in_url = false,
                    b"sitemap" => in_sitemap = false,
                    b"loc" => in_loc = false,
                    _ => {}
                }
            }
            Ok(Event::Text(t)) if in_loc => {
                if let Ok(text) = t.unescape() {
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty() {
                        if in_sitemap {
                            nested_sitemaps.push(trimmed);
                        } else if in_url {
                            urls.push(trimmed);
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                tracing::debug!("sitemap XML parse warning: {err}");
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    (urls, nested_sitemaps)
}

pub async fn map_site(
    start_url: &Url,
    limit: usize,
    include: &[String],
    exclude: &[String],
    ignore_robots: bool,
    fetcher: &AdaptiveFetcher,
) -> Result<Vec<Url>> {
    let scope = ScopeMatcher::new(include, exclude)?;
    let robots = if ignore_robots {
        RobotsInfo::default()
    } else {
        fetch_robots(fetcher.http(), start_url).await
    };

    let mut results = Vec::new();
    let mut seen = HashSet::new();

    // Run sitemap discovery and seed page fetch concurrently to halve latency.
    let (sitemap_urls, seed_fetch) = tokio::join!(
        discover_sitemap_urls(fetcher.http(), start_url, robots.sitemaps(), limit),
        fetcher.fetch(start_url, FetchMode::Never, None),
    );

    for u in &sitemap_urls {
        push_mapped_url(
            u,
            start_url,
            limit,
            ignore_robots,
            &robots,
            &scope,
            &mut seen,
            &mut results,
        );
    }

    if results.len() < limit {
        match seed_fetch {
            Ok(fetched) => {
                let final_origin = fetched.final_url.clone();
                push_mapped_url(
                    &fetched.final_url,
                    &final_origin,
                    limit,
                    ignore_robots,
                    &robots,
                    &scope,
                    &mut seen,
                    &mut results,
                );
                if let Ok(extracted) = extract_page(
                    &fetched.html,
                    &fetched.final_url,
                    &ExtractOptions {
                        main_only: false,
                        selector: None,
                        collect_links: true,
                        collect_images: false,
                    },
                ) {
                    for link in &extracted.links {
                        push_mapped_url(
                            link,
                            &final_origin,
                            limit,
                            ignore_robots,
                            &robots,
                            &scope,
                            &mut seen,
                            &mut results,
                        );
                    }
                }
            }
            Err(err) => {
                tracing::warn!("failed to fetch seed URL {start_url} during map: {err}");
            }
        }
    }

    Ok(results)
}

#[allow(clippy::too_many_arguments)]
fn push_mapped_url(
    u: &Url,
    origin: &Url,
    limit: usize,
    ignore_robots: bool,
    robots: &RobotsInfo,
    scope: &ScopeMatcher,
    seen: &mut HashSet<String>,
    results: &mut Vec<Url>,
) {
    if results.len() >= limit {
        return;
    }
    let norm = normalize_url(u);
    if !same_origin(origin, &norm) {
        return;
    }
    if !ignore_robots && !robots.is_allowed(&norm) {
        return;
    }
    if !scope.is_allowed(&norm) {
        return;
    }
    if seen.insert(norm.as_str().to_string()) {
        results.push(norm);
    }
}

struct HostRateLimiter {
    delay: Duration,
    next_allowed: RwLock<HashMap<String, Arc<Mutex<Option<Instant>>>>>,
}

impl HostRateLimiter {
    fn new(delay_ms: u64) -> Self {
        Self {
            delay: Duration::from_millis(delay_ms),
            next_allowed: RwLock::new(HashMap::new()),
        }
    }

    async fn wait(&self, url: &Url) {
        if self.delay.is_zero() {
            return;
        }
        let raw_host = url.host_str().unwrap_or("");
        // Fast path: shared read lock with zero allocation (URL hosts are already lowercase).
        let host_lock = {
            let map = self.next_allowed.read().await;
            map.get(raw_host).cloned()
        };
        let host_lock = match host_lock {
            Some(lock) => lock,
            None => {
                let mut map = self.next_allowed.write().await;
                map.entry(raw_host.to_string())
                    .or_insert_with(|| Arc::new(Mutex::new(None)))
                    .clone()
            }
        };

        // Reserve the next time slot without holding the mutex across sleep.
        let sleep_until = {
            let mut next = host_lock.lock().await;
            let now = Instant::now();
            let target = match *next {
                Some(t) if t > now => t,
                _ => now,
            };
            *next = Some(target + self.delay);
            target
        };

        let now = Instant::now();
        if sleep_until > now {
            tokio::time::sleep(sleep_until - now).await;
        }
    }
}

struct PageOutcome {
    requested_url: Url,
    final_url: Option<Url>,
    rel_path: Option<PathBuf>,
    discovered_links: Vec<Url>,
    depth: usize,
    succeeded: bool,
    skipped: bool,
    manifest_entry: Option<(String, ManifestEntry)>,
}

pub async fn crawl_site(
    config: &CrawlConfig,
    fetcher: Arc<AdaptiveFetcher>,
) -> Result<CrawlReport> {
    let scope = Arc::new(ScopeMatcher::new(&config.include, &config.exclude)?);
    let seed = normalize_url(&config.start_url);

    let robots = if config.ignore_robots {
        Arc::new(RobotsInfo::default())
    } else {
        Arc::new(fetch_robots(fetcher.http(), &seed).await)
    };

    let mut manifest = if config.incremental {
        load_manifest(&config.out_dir).await?
    } else {
        Manifest::default()
    };

    let manifest_snapshot = Arc::new(manifest.clone());
    let rate_limiter = Arc::new(HostRateLimiter::new(config.delay_ms));
    let downloaded_assets: Arc<Mutex<HashMap<String, PathBuf>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let initial_cap = config.limit.min(1024);
    let mut visited: HashSet<String> = HashSet::with_capacity(initial_cap);
    let mut frontier: VecDeque<(Url, usize)> = VecDeque::with_capacity(initial_cap);

    visited.insert(seed.as_str().to_string());
    frontier.push_back((seed.clone(), 0));

    // Overlap sitemap discovery with the seed URL crawl so slow/nested sitemaps never delay
    // starting the first page fetch.
    let sitemap_http = fetcher.http().clone();
    let sitemap_seed = seed.clone();
    let sitemap_extra = robots.sitemaps().to_vec();
    let sitemap_limit = config.limit;
    let mut sitemap_task: Option<tokio::task::JoinHandle<Vec<Url>>> =
        Some(tokio::spawn(async move {
            discover_sitemap_urls(&sitemap_http, &sitemap_seed, &sitemap_extra, sitemap_limit).await
        }));

    // On incremental re-crawls, also seed previously crawled URLs from `.manifest.json` so child
    // pages are still checked for updates even if the root page returns `304 Not Modified`.
    if config.incremental && config.depth > 0 {
        for prev_url in manifest.entries.keys() {
            if visited.len() >= config.limit {
                break;
            }
            if let Ok(parsed) = Url::parse(prev_url) {
                let norm = normalize_url(&parsed);
                if same_origin(&seed, &norm)
                    && (config.ignore_robots || robots.is_allowed(&norm))
                    && scope.is_allowed(&norm)
                    && visited.insert(norm.as_str().to_string())
                {
                    frontier.push_back((norm, 1.min(config.depth)));
                }
            }
        }
    }

    let progress = create_progress_bar(config.limit, config.quiet);
    let mut report = CrawlReport::default();
    let mut url_to_file: HashMap<String, PathBuf> = HashMap::new();
    let mut origin = seed.clone();
    let mut scheduled_count = 0usize;

    // Level-aware bounded concurrent BFS loop.
    let mut in_flight = tokio::task::JoinSet::new();

    loop {
        // Drain background sitemap discovery as soon as it completes (non-blocking while busy,
        // or awaiting when the frontier and in-flight set would otherwise go idle).
        let should_await_sitemap = sitemap_task
            .as_ref()
            .is_some_and(|t| t.is_finished() || (frontier.is_empty() && in_flight.is_empty()));
        if should_await_sitemap
            && let Some(handle) = sitemap_task.take()
            && let Ok(sitemap_urls) = handle.await
        {
            for u in sitemap_urls {
                if visited.len() >= config.limit {
                    break;
                }
                let norm = normalize_url(&u);
                if same_origin(&origin, &norm)
                    && (config.ignore_robots || robots.is_allowed(&norm))
                    && scope.is_allowed(&norm)
                    && visited.insert(norm.as_str().to_string())
                {
                    frontier.push_back((norm, 1.min(config.depth)));
                }
            }
        }

        while !frontier.is_empty()
            && scheduled_count < config.limit
            && in_flight.len() < config.concurrency.max(1)
        {
            let Some((url, depth)) = frontier.pop_front() else {
                break;
            };
            if !config.ignore_robots && !robots.is_allowed(&url) {
                tracing::debug!("skipping disallowed URL: {url}");
                continue;
            }
            scheduled_count += 1;

            let fetcher = fetcher.clone();
            let rate_limiter = rate_limiter.clone();
            let manifest_snapshot = manifest_snapshot.clone();
            let downloaded_assets = downloaded_assets.clone();
            let out_dir = config.out_dir.clone();
            let js_mode = config.js;
            let extract_opts = ExtractOptions {
                main_only: config.main_only,
                selector: config.selector.clone(),
                collect_links: depth < config.depth,
                collect_images: config.download_images,
            };
            let md_opts = MarkdownOptions {
                frontmatter: config.frontmatter,
            };
            let incremental = config.incremental;
            let download_images = config.download_images;

            in_flight.spawn(async move {
                process_single_page(
                    url,
                    depth,
                    &fetcher,
                    &rate_limiter,
                    &out_dir,
                    js_mode,
                    &extract_opts,
                    &md_opts,
                    incremental,
                    &manifest_snapshot,
                    download_images,
                    &downloaded_assets,
                )
                .await
            });
        }

        let Some(join_res) = in_flight.join_next().await else {
            if sitemap_task.is_some() {
                continue;
            }
            break;
        };

        match join_res {
            Ok(outcome) => {
                progress.inc(1);
                if outcome.succeeded {
                    report.succeeded += 1;
                } else if outcome.skipped {
                    report.skipped += 1;
                } else {
                    report.failed += 1;
                }

                // If seed redirected to a new origin (e.g., apex -> www), align origin.
                if outcome.depth == 0
                    && outcome.requested_url == seed
                    && let Some(ref f_url) = outcome.final_url
                {
                    origin = f_url.clone();
                }

                if let Some(ref f_url) = outcome.final_url {
                    visited.insert(f_url.as_str().to_string());
                }

                if config.rewrite_links
                    && let Some(ref rel_path) = outcome.rel_path
                {
                    url_to_file
                        .insert(outcome.requested_url.as_str().to_string(), rel_path.clone());
                    if let Some(ref f_url) = outcome.final_url {
                        url_to_file.insert(f_url.as_str().to_string(), rel_path.clone());
                    }
                }

                if let Some((key, entry)) = outcome.manifest_entry {
                    manifest.entries.insert(key, entry);
                }

                if outcome.depth < config.depth {
                    for link in outcome.discovered_links {
                        if visited.len() >= config.limit {
                            break;
                        }
                        let norm = normalize_url(&link);
                        if !same_origin(&origin, &norm) {
                            continue;
                        }
                        if !config.ignore_robots && !robots.is_allowed(&norm) {
                            continue;
                        }
                        if !scope.is_allowed(&norm) {
                            continue;
                        }
                        if visited.insert(norm.as_str().to_string()) {
                            frontier.push_back((norm, outcome.depth + 1));
                        }
                    }
                }
            }
            Err(join_err) => {
                tracing::error!("crawl worker task failed: {join_err}");
                report.failed += 1;
            }
        }
    }

    progress.finish_and_clear();

    if config.rewrite_links && !url_to_file.is_empty() {
        rewrite_links_pass(&config.out_dir, url_to_file, config.concurrency.max(4)).await?;
    }

    if config.incremental {
        save_manifest(&config.out_dir, &manifest).await?;
    }

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn process_single_page(
    url: Url,
    depth: usize,
    fetcher: &AdaptiveFetcher,
    rate_limiter: &HostRateLimiter,
    out_dir: &Path,
    js_mode: FetchMode,
    extract_opts: &ExtractOptions,
    md_opts: &MarkdownOptions,
    incremental: bool,
    manifest: &Manifest,
    download_images: bool,
    downloaded_assets: &Arc<Mutex<HashMap<String, PathBuf>>>,
) -> PageOutcome {
    let prev_entry = if incremental {
        manifest.entries.get(url.as_str())
    } else {
        None
    };

    let conditional = prev_entry.map(|e| ConditionalHeaders {
        etag: e.etag.clone(),
        last_modified: e.last_modified.clone(),
    });

    rate_limiter.wait(&url).await;

    let fetched = match fetcher.fetch(&url, js_mode, conditional.as_ref()).await {
        Ok(res) => res,
        Err(err) => {
            tracing::warn!("failed to fetch {url}: {err}");
            return PageOutcome {
                requested_url: url,
                final_url: None,
                rel_path: None,
                discovered_links: Vec::new(),
                depth,
                succeeded: false,
                skipped: false,
                manifest_entry: None,
            };
        }
    };

    let final_norm = normalize_url(&fetched.final_url);
    let rel_path = url_to_relative_path_normalized(&final_norm);

    if fetched.not_modified {
        tracing::info!("unchanged (304): {final_norm}");
        let kept_entry = prev_entry.cloned().map(|mut e| {
            e.updated_at = Utc::now();
            (final_norm.as_str().to_string(), e)
        });
        return PageOutcome {
            requested_url: url,
            final_url: Some(final_norm),
            rel_path: Some(rel_path),
            discovered_links: Vec::new(),
            depth,
            succeeded: false,
            skipped: true,
            manifest_entry: kept_entry,
        };
    }

    let html = fetched.html;
    let final_url_for_cpu = fetched.final_url.clone();
    let extract_opts_owned = extract_opts.clone();

    let cpu_result = tokio::task::spawn_blocking(move || {
        let extracted = extract_page(&html, &final_url_for_cpu, &extract_opts_owned)?;
        let body_md = html_to_markdown_body(&extracted)?;
        Ok::<_, crate::error::ScrapeError>((
            extracted.title,
            extracted.description,
            extracted.links,
            extracted.images,
            body_md,
        ))
    })
    .await;

    let (title, description, discovered_links, extracted_images, mut body_md) = match cpu_result {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            tracing::warn!("failed to process {}: {err}", fetched.final_url);
            return PageOutcome {
                requested_url: url,
                final_url: Some(final_norm),
                rel_path: None,
                discovered_links: Vec::new(),
                depth,
                succeeded: false,
                skipped: false,
                manifest_entry: None,
            };
        }
        Err(join_err) => {
            tracing::warn!(
                "processing task panicked for {}: {join_err}",
                fetched.final_url
            );
            return PageOutcome {
                requested_url: url,
                final_url: Some(final_norm),
                rel_path: None,
                discovered_links: Vec::new(),
                depth,
                succeeded: false,
                skipped: false,
                manifest_entry: None,
            };
        }
    };

    if download_images && !extracted_images.is_empty() {
        body_md = download_and_rewrite_images(
            &body_md,
            &extracted_images,
            &rel_path,
            out_dir,
            fetcher.http(),
            downloaded_assets,
        )
        .await;
    }

    // Hash the deterministic Markdown body (excluding volatile `scraped_at` frontmatter)
    // so `--incremental --frontmatter` skips unchanged pages on HTTP 200.
    let content_sha256 = sha256_hex(body_md.as_bytes());
    let output_path_str = rel_path.to_string_lossy().replace('\\', "/");

    let abs_path = out_dir.join(&rel_path);
    if incremental
        && let Some(prev) = manifest.entries.get(final_norm.as_str()).or(prev_entry)
        && prev.content_sha256 == content_sha256
        && tokio::fs::try_exists(&abs_path).await.unwrap_or(false)
    {
        tracing::info!("unchanged (hash match): {final_norm}");
        let entry = ManifestEntry {
            etag: fetched.etag.or_else(|| prev.etag.clone()),
            last_modified: fetched.last_modified.or_else(|| prev.last_modified.clone()),
            content_sha256,
            output_path: output_path_str,
            updated_at: Utc::now(),
        };
        return PageOutcome {
            requested_url: url,
            final_url: Some(final_norm.clone()),
            rel_path: Some(rel_path),
            discovered_links,
            depth,
            succeeded: false,
            skipped: true,
            manifest_entry: Some((final_norm.as_str().to_string(), entry)),
        };
    }

    let now = Utc::now();
    let final_markdown = if md_opts.frontmatter {
        let fm = render_frontmatter(
            title.as_deref(),
            &fetched.final_url,
            description.as_deref(),
            now,
        );
        format!("{fm}\n{body_md}")
    } else {
        body_md
    };

    if let Err(err) = write_atomic(&abs_path, final_markdown.as_bytes()).await {
        tracing::warn!("failed to write {}: {err}", abs_path.display());
        return PageOutcome {
            requested_url: url,
            final_url: Some(final_norm),
            rel_path: None,
            discovered_links,
            depth,
            succeeded: false,
            skipped: false,
            manifest_entry: None,
        };
    }

    let entry = ManifestEntry {
        etag: fetched.etag,
        last_modified: fetched.last_modified,
        content_sha256,
        output_path: output_path_str,
        updated_at: now,
    };

    PageOutcome {
        requested_url: url,
        final_url: Some(final_norm.clone()),
        rel_path: Some(rel_path),
        discovered_links,
        depth,
        succeeded: true,
        skipped: false,
        manifest_entry: Some((final_norm.as_str().to_string(), entry)),
    }
}

async fn download_and_rewrite_images(
    markdown: &str,
    images: &[Url],
    page_rel_path: &Path,
    out_dir: &Path,
    http: &HttpFetcher,
    downloaded_assets: &Arc<Mutex<HashMap<String, PathBuf>>>,
) -> String {
    let mut replacements: Vec<(String, String)> = Vec::with_capacity(images.len());
    let mut to_fetch: Vec<Url> = Vec::new();

    {
        let map = downloaded_assets.lock().await;
        for img_url in images {
            let key = img_url.as_str();
            if let Some(asset_rel) = map.get(key) {
                let rel_link = relative_path_between_files(page_rel_path, asset_rel);
                replacements.push((key.to_string(), rel_link));
            } else {
                to_fetch.push(img_url.clone());
            }
        }
    }

    if !to_fetch.is_empty() {
        let sem = Arc::new(Semaphore::new(6));
        let mut tasks = tokio::task::JoinSet::new();

        for img_url in to_fetch {
            let http = http.clone();
            let out_dir = out_dir.to_path_buf();
            let sem = sem.clone();
            let downloaded_assets = downloaded_assets.clone();

            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return None;
                };
                let key = img_url.as_str().to_string();
                match http.fetch_bytes(&img_url).await {
                    Ok((content_type, bytes)) => {
                        let hash = sha256_hex(&bytes);
                        let ext = infer_image_extension(&img_url, content_type.as_deref());
                        let rel = PathBuf::from("_assets").join(format!("{}.{ext}", &hash[..16]));
                        let abs = out_dir.join(&rel);
                        if let Err(err) = write_atomic(&abs, &bytes).await {
                            tracing::warn!("failed to write image {}: {err}", abs.display());
                            return None;
                        }
                        let mut map = downloaded_assets.lock().await;
                        map.insert(key.clone(), rel.clone());
                        Some((key, rel))
                    }
                    Err(err) => {
                        tracing::warn!("failed to download image {img_url}: {err}");
                        None
                    }
                }
            });
        }

        while let Some(res) = tasks.join_next().await {
            if let Ok(Some((key, asset_rel))) = res {
                let rel_link = relative_path_between_files(page_rel_path, &asset_rel);
                replacements.push((key, rel_link));
            }
        }
    }

    if replacements.is_empty() {
        return markdown.to_string();
    }

    let replace_map: HashMap<&str, &str> = replacements
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    rewrite_markdown_targets(markdown, |raw_target| {
        let trimmed = raw_target.trim();
        let (url_part, rest) = match trimmed.find(char::is_whitespace) {
            Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
            None => (trimmed, ""),
        };
        replace_map
            .get(url_part)
            .map(|local_rel| format!("{local_rel}{rest}"))
    })
    .into_owned()
}

fn infer_image_extension(url: &Url, content_type: Option<&str>) -> &'static str {
    if let Some(ct) = content_type {
        let mime = ct.split(';').next().unwrap_or("").trim();
        if mime.eq_ignore_ascii_case("image/png") {
            return "png";
        } else if mime.eq_ignore_ascii_case("image/jpeg") || mime.eq_ignore_ascii_case("image/jpg")
        {
            return "jpg";
        } else if mime.eq_ignore_ascii_case("image/gif") {
            return "gif";
        } else if mime.eq_ignore_ascii_case("image/webp") {
            return "webp";
        } else if mime.eq_ignore_ascii_case("image/svg+xml") {
            return "svg";
        } else if mime.eq_ignore_ascii_case("image/avif") {
            return "avif";
        } else if mime.eq_ignore_ascii_case("image/x-icon")
            || mime.eq_ignore_ascii_case("image/vnd.microsoft.icon")
        {
            return "ico";
        }
    }

    if let Some(seg) = url.path_segments().and_then(|mut s| s.next_back())
        && let Some((_, ext)) = seg.rsplit_once('.')
    {
        if ext.eq_ignore_ascii_case("png") {
            return "png";
        } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
            return "jpg";
        } else if ext.eq_ignore_ascii_case("gif") {
            return "gif";
        } else if ext.eq_ignore_ascii_case("webp") {
            return "webp";
        } else if ext.eq_ignore_ascii_case("svg") {
            return "svg";
        } else if ext.eq_ignore_ascii_case("avif") {
            return "avif";
        } else if ext.eq_ignore_ascii_case("ico") {
            return "ico";
        }
    }

    "bin"
}

async fn rewrite_links_pass(
    out_dir: &Path,
    url_to_file: HashMap<String, PathBuf>,
    max_concurrency: usize,
) -> Result<()> {
    let unique_files: Vec<PathBuf> = url_to_file
        .values()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let url_map = Arc::new(url_to_file);
    let sem = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let mut tasks = tokio::task::JoinSet::new();

    for rel_path in unique_files {
        let abs_path = out_dir.join(&rel_path);
        let url_map = url_map.clone();
        let sem = sem.clone();

        tasks.spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return Ok(());
            };
            let Ok(content) = tokio::fs::read_to_string(&abs_path).await else {
                return Ok(());
            };
            if let Cow::Owned(rewritten) = rewrite_markdown_links_cow(&content, &rel_path, &url_map)
            {
                write_atomic(&abs_path, rewritten.as_bytes()).await?;
            }
            Ok::<(), crate::error::ScrapeError>(())
        });
    }

    while let Some(res) = tasks.join_next().await {
        if let Ok(Err(err)) = res {
            return Err(err);
        }
    }

    Ok(())
}

pub fn rewrite_markdown_links<S: BuildHasher>(
    markdown: &str,
    current_rel_path: &Path,
    url_to_file: &std::collections::HashMap<String, PathBuf, S>,
) -> String {
    rewrite_markdown_links_cow(markdown, current_rel_path, url_to_file).into_owned()
}

fn rewrite_markdown_links_cow<'a, S: BuildHasher>(
    markdown: &'a str,
    current_rel_path: &Path,
    url_to_file: &std::collections::HashMap<String, PathBuf, S>,
) -> Cow<'a, str> {
    rewrite_markdown_targets(markdown, |raw_target| {
        rewrite_single_target(raw_target, current_rel_path, url_to_file)
    })
}

/// Single-pass Markdown link/image destination rewriter that skips fenced code blocks
/// and avoids allocating when no targets are modified.
fn rewrite_markdown_targets<F>(markdown: &str, mut rewrite: F) -> Cow<'_, str>
where
    F: FnMut(&str) -> Option<String>,
{
    if !markdown.contains("](") {
        return Cow::Borrowed(markdown);
    }

    let mut out: Option<String> = None;
    let mut active_fence: Option<(u8, usize)> = None;
    let mut line_start_offset = 0usize;

    for (line_idx, line) in markdown.split('\n').enumerate() {
        let line_end_offset = line_start_offset + line.len();
        if let Some(buf) = out.as_mut()
            && line_idx > 0
        {
            buf.push('\n');
        }

        let trimmed_start = line.trim_start();
        if let Some((fence_byte, fence_len)) = detect_fence_marker(trimmed_start) {
            match active_fence {
                None => active_fence = Some((fence_byte, fence_len)),
                Some((open_byte, open_len))
                    if open_byte == fence_byte
                        && fence_len >= open_len
                        && trimmed_start[fence_len..].trim().is_empty() =>
                {
                    active_fence = None;
                }
                _ => {}
            }
            if let Some(buf) = out.as_mut() {
                buf.push_str(line);
            }
            line_start_offset = line_end_offset + 1;
            continue;
        }

        if active_fence.is_some() || !line.contains("](") {
            if let Some(buf) = out.as_mut() {
                buf.push_str(line);
            }
            line_start_offset = line_end_offset + 1;
            continue;
        }

        let bytes = line.as_bytes();
        let mut i = 0;
        let mut copied_up_to = 0;

        while i < bytes.len() {
            if i + 1 < bytes.len() && bytes[i] == b']' && bytes[i + 1] == b'(' {
                let target_start = i + 2;
                let mut j = target_start;
                let mut depth = 1usize;
                while j < bytes.len() && depth > 0 {
                    match bytes[j] {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth == 0 {
                    let raw_target = &line[target_start..j - 1];
                    if let Some(replacement) = rewrite(raw_target) {
                        let buf = out.get_or_insert_with(|| {
                            let mut s = String::with_capacity(markdown.len());
                            s.push_str(&markdown[..line_start_offset]);
                            s
                        });
                        buf.push_str(&line[copied_up_to..target_start]);
                        buf.push_str(&replacement);
                        buf.push(')');
                        copied_up_to = j;
                    }
                    i = j;
                    continue;
                }
                i = j;
                continue;
            }
            i += 1;
        }

        if let Some(buf) = out.as_mut() {
            buf.push_str(&line[copied_up_to..]);
        }
        line_start_offset = line_end_offset + 1;
    }

    match out {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(markdown),
    }
}

fn rewrite_single_target<S: BuildHasher>(
    raw_target: &str,
    current_rel_path: &Path,
    url_to_file: &std::collections::HashMap<String, PathBuf, S>,
) -> Option<String> {
    // Handle optional Markdown title: `(https://example.com/a "Title")`
    let trimmed = raw_target.trim();
    let (url_part, rest) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };

    let parsed = Url::parse(url_part).ok()?;
    let fragment = parsed.fragment().map(ToString::to_string);
    let norm = normalize_url(&parsed);

    let target_file = url_to_file.get(norm.as_str())?;

    let rel = relative_path_between_files(current_rel_path, target_file);
    Some(match fragment {
        Some(frag) => format!("{rel}#{frag}{rest}"),
        None => format!("{rel}{rest}"),
    })
}

fn create_progress_bar(limit: usize, quiet: bool) -> ProgressBar {
    if quiet || !std::io::stderr().is_terminal() {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::new(limit as u64);
    if let Ok(style) = ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{bar:30.cyan/blue}] {pos}/{len} pages",
    ) {
        pb.set_style(style.progress_chars("#>-"));
    }
    pb
}
