use std::sync::Arc;

use pretty_assertions::assert_eq;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crwlr::crawler::{crawl_site, map_site};
use crwlr::fetch::AdaptiveFetcher;
use crwlr::fetch::http::HttpConfig;
use crwlr::fs::load_manifest;
use crwlr::types::{CrawlConfig, FetchMode};

#[tokio::test]
async fn crawls_local_site_with_cycles_redirects_robots_sitemap_and_rewrites_links() {
    let server = MockServer::start().await;
    let base = server.uri();

    // robots.txt disallows /private/ and points to sitemap-index.xml
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_string(format!(
            "User-agent: *\nDisallow: /private/\nSitemap: {base}/sitemap-index.xml\n"
        )))
        .mount(&server)
        .await;

    // Nested sitemap index -> sitemap-docs.xml
    Mock::given(method("GET"))
        .and(path("/sitemap-index.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>{base}/sitemap-docs.xml</loc></sitemap>
</sitemapindex>"#
            ),
            "application/xml",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/sitemap-docs.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>{base}/docs/api</loc></url>
  <url><loc>{base}/private/secret</loc></url>
</urlset>"#
            ),
            "application/xml",
        ))
        .mount(&server)
        .await;

    // Root page linking to /docs/api, /old-guide (redirect), /private/secret (disallowed), and itself (cycle)
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!DOCTYPE html>
<html><head><title>Home</title></head>
<body>
  <article>
    <h1>Welcome Home</h1>
    <p>Visit the <a href="/docs/api?utm_source=nav">API docs</a>, the <a href="/old-guide">old guide</a>, or <a href="/private/secret">secret page</a>.</p>
    <p>Also link back to <a href="/">home</a>.</p>
  </article>
</body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    // Redirect /old-guide -> /docs/api/auth
    Mock::given(method("GET"))
        .and(path("/old-guide"))
        .respond_with(
            ResponseTemplate::new(301).insert_header("location", format!("{base}/docs/api/auth")),
        )
        .mount(&server)
        .await;

    // /docs/api links to /docs/api/auth and back to / (cycle)
    Mock::given(method("GET"))
        .and(path("/docs/api"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!DOCTYPE html>
<html><head><title>API</title></head>
<body>
  <article>
    <h1>API Overview</h1>
    <p>Read <a href="/docs/api/auth">Authentication</a> or return <a href="/">Home</a>.</p>
  </article>
</body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    // /docs/api/auth links back to /docs/api (cycle)
    Mock::given(method("GET"))
        .and(path("/docs/api/auth"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<!DOCTYPE html>
<html><head><title>Auth</title></head>
<body>
  <article>
    <h1>Authentication</h1>
    <p>Back to <a href="/docs/api">API Overview</a>.</p>
  </article>
</body></html>"#,
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    // /private/secret should never be crawled because robots.txt disallows /private/
    Mock::given(method("GET"))
        .and(path("/private/secret"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><body><p>Top Secret</p></body></html>",
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let fetcher = Arc::new(AdaptiveFetcher::new_no_proxy().unwrap());
    let start_url = Url::parse(&format!("{base}/")).unwrap();

    let config = CrawlConfig {
        start_url: start_url.clone(),
        out_dir: tmp.path().to_path_buf(),
        js: FetchMode::Never,
        main_only: false,
        selector: None,
        frontmatter: false,
        depth: 3,
        limit: 20,
        concurrency: 2,
        delay_ms: 0,
        include: vec![],
        exclude: vec![],
        ignore_robots: false,
        rewrite_links: true,
        incremental: false,
        download_images: false,
        quiet: true,
    };

    let report = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report.failed, 0);
    assert!(report.succeeded >= 3);

    // Verify exact directory structure with no collisions between /docs/api and /docs/api/auth.
    let root_md = tmp.path().join("index.md");
    let api_md = tmp.path().join("docs/api/index.md");
    let auth_md = tmp.path().join("docs/api/auth/index.md");
    let private_md = tmp.path().join("private/secret/index.md");

    assert!(root_md.exists(), "root index.md should exist");
    assert!(api_md.exists(), "docs/api/index.md should exist");
    assert!(auth_md.exists(), "docs/api/auth/index.md should exist");
    assert!(
        !private_md.exists(),
        "robots-disallowed /private/secret must not be crawled"
    );

    // Verify rewritten relative links.
    let root_content = std::fs::read_to_string(&root_md).unwrap();
    assert!(
        root_content.contains("(docs/api/index.md)"),
        "root should rewrite /docs/api link to docs/api/index.md, got:\n{root_content}"
    );
    assert!(
        root_content.contains("(docs/api/auth/index.md)"),
        "root should rewrite redirected /old-guide link to docs/api/auth/index.md, got:\n{root_content}"
    );

    let api_content = std::fs::read_to_string(&api_md).unwrap();
    assert!(
        api_content.contains("(auth/index.md)"),
        "docs/api should rewrite /docs/api/auth to auth/index.md, got:\n{api_content}"
    );
    assert!(
        api_content.contains("(../../index.md)"),
        "docs/api should rewrite / to ../../index.md, got:\n{api_content}"
    );

    let auth_content = std::fs::read_to_string(&auth_md).unwrap();
    assert!(
        auth_content.contains("(../index.md)"),
        "docs/api/auth should rewrite /docs/api to ../index.md, got:\n{auth_content}"
    );

    // Verify crwlr map discovers sitemap + root links and respects robots.txt and --include.
    let mapped = map_site(
        &start_url,
        50,
        &["/docs/**".to_string()],
        &[],
        false,
        &fetcher,
    )
    .await
    .unwrap();
    assert!(mapped.iter().any(|u| u.path() == "/docs/api"));
    assert!(!mapped.iter().any(|u| u.path().starts_with("/private")));
}

#[tokio::test]
async fn incremental_recrawl_skips_unchanged_and_downloads_images() {
    let server = MockServer::start().await;
    let base = server.uri();

    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];

    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/img/logo.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(png_bytes.clone(), "image/png"))
        .mount(&server)
        .await;

    // Return 304 when If-None-Match matches "v1".
    Mock::given(method("GET"))
        .and(path("/"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", "\"v1\""))
        .mount(&server)
        .await;

    // Initial 200 response with ETag "v1".
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    r#"<!DOCTYPE html>
<html><head><title>Image Page</title></head>
<body>
  <article>
    <h1>Logo Page</h1>
    <p>Here is our logo: <img src="/img/logo.png" alt="Logo" /></p>
  </article>
</body></html>"#,
                    "text/html; charset=utf-8",
                )
                .insert_header("etag", "\"v1\""),
        )
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let fetcher = Arc::new(AdaptiveFetcher::new_no_proxy().unwrap());
    let start_url = Url::parse(&format!("{base}/")).unwrap();

    let config = CrawlConfig {
        start_url,
        out_dir: tmp.path().to_path_buf(),
        js: FetchMode::Never,
        main_only: false,
        selector: None,
        frontmatter: false,
        depth: 1,
        limit: 10,
        concurrency: 2,
        delay_ms: 0,
        include: vec![],
        exclude: vec![],
        ignore_robots: false,
        rewrite_links: false,
        incremental: true,
        download_images: true,
        quiet: true,
    };

    // First crawl writes index.md, downloads image to _assets/<hash>.png, and writes .manifest.json.
    let report1 = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report1.succeeded, 1);
    assert_eq!(report1.skipped, 0);
    assert_eq!(report1.failed, 0);

    let md = std::fs::read_to_string(tmp.path().join("index.md")).unwrap();
    assert!(
        md.contains("(_assets/") && md.contains(".png)"),
        "image link should be rewritten to _assets/*.png, got:\n{md}"
    );
    let assets_dir = tmp.path().join("_assets");
    assert!(assets_dir.exists());
    let asset_files: Vec<_> = std::fs::read_dir(&assets_dir).unwrap().collect();
    assert_eq!(asset_files.len(), 1);

    let manifest = load_manifest(tmp.path()).await.unwrap();
    assert_eq!(manifest.entries.len(), 1);

    // Second crawl sends If-None-Match: "v1" and receives 304 -> skipped!
    let report2 = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report2.succeeded, 0);
    assert_eq!(report2.skipped, 1);
    assert_eq!(report2.failed, 0);
}

#[tokio::test]
async fn incremental_recrawl_skips_write_when_http_200_hash_matches() {
    let server = MockServer::start().await;
    let base = server.uri();

    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    // Always returns 200 without ETag/Last-Modified.
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><head><title>Static</title></head><body><h1>Stable Content</h1><p>Unchanged paragraph.</p></body></html>",
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let fetcher = Arc::new(AdaptiveFetcher::new_no_proxy().unwrap());
    let config = CrawlConfig {
        start_url: Url::parse(&format!("{base}/")).unwrap(),
        out_dir: tmp.path().to_path_buf(),
        js: FetchMode::Never,
        main_only: false,
        selector: None,
        frontmatter: true,
        depth: 1,
        limit: 10,
        concurrency: 2,
        delay_ms: 0,
        include: vec![],
        exclude: vec![],
        ignore_robots: false,
        rewrite_links: false,
        incremental: true,
        download_images: false,
        quiet: true,
    };

    let report1 = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report1.succeeded, 1);
    assert_eq!(report1.skipped, 0);

    let index_path = tmp.path().join("index.md");
    let mtime_before = std::fs::metadata(&index_path).unwrap().modified().unwrap();

    // Second crawl gets 200 with identical SHA-256 -> skips disk write.
    let report2 = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report2.succeeded, 0);
    assert_eq!(report2.skipped, 1);
    assert_eq!(report2.failed, 0);

    let mtime_after = std::fs::metadata(&index_path).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after);
}

#[tokio::test]
async fn incremental_recrawl_still_checks_manifest_children_when_root_returns_304() {
    let server = MockServer::start().await;
    let base = server.uri();

    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/"))
        .and(header("if-none-match", "\"root-v1\""))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", "\"root-v1\""))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    "<html><body><h1>Root</h1><a href=\"/child\">Child</a></body></html>",
                    "text/html; charset=utf-8",
                )
                .insert_header("etag", "\"root-v1\""),
        )
        .mount(&server)
        .await;

    // On second crawl, child returns updated content (200 with new ETag).
    Mock::given(method("GET"))
        .and(path("/child"))
        .and(header("if-none-match", "\"child-v1\""))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    "<html><body><h1>Child Updated</h1><p>Fresh content.</p></body></html>",
                    "text/html; charset=utf-8",
                )
                .insert_header("etag", "\"child-v2\""),
        )
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/child"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    "<html><body><h1>Child Initial</h1><p>Old content.</p></body></html>",
                    "text/html; charset=utf-8",
                )
                .insert_header("etag", "\"child-v1\""),
        )
        .mount(&server)
        .await;

    let tmp = TempDir::new().unwrap();
    let fetcher = Arc::new(AdaptiveFetcher::new_no_proxy().unwrap());
    let config = CrawlConfig {
        start_url: Url::parse(&format!("{base}/")).unwrap(),
        out_dir: tmp.path().to_path_buf(),
        js: FetchMode::Never,
        main_only: false,
        selector: None,
        frontmatter: false,
        depth: 2,
        limit: 10,
        concurrency: 2,
        delay_ms: 0,
        include: vec![],
        exclude: vec![],
        ignore_robots: false,
        rewrite_links: false,
        incremental: true,
        download_images: false,
        quiet: true,
    };

    let report1 = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report1.succeeded, 2);
    assert_eq!(report1.skipped, 0);

    // Second crawl: root returns 304 (skipped), child is seeded from manifest and updated (succeeded).
    let report2 = crawl_site(&config, fetcher.clone()).await.unwrap();
    assert_eq!(report2.skipped, 1);
    assert_eq!(report2.succeeded, 1);
    assert_eq!(report2.failed, 0);

    let child_md = std::fs::read_to_string(tmp.path().join("child/index.md")).unwrap();
    assert!(child_md.contains("Child Updated"));
}

#[tokio::test]
async fn retries_transient_429_honoring_retry_after() {
    let server = MockServer::start().await;
    let base = server.uri();

    // First request returns 429 with Retry-After: 0; second request succeeds.
    Mock::given(method("GET"))
        .and(path("/rate-limited"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/rate-limited"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><head><title>Recovered</title></head><body><h1>Success After Backoff</h1></body></html>",
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    let fetcher = AdaptiveFetcher::new_no_proxy().unwrap();
    let url = Url::parse(&format!("{base}/rate-limited")).unwrap();
    let fetched = fetcher
        .fetch(&url, FetchMode::Never, None)
        .await
        .expect("should succeed after honoring 429 Retry-After");

    assert_eq!(fetched.status, 200);
    assert!(fetched.html.contains("Success After Backoff"));
}

#[tokio::test]
async fn custom_headers_and_asset_429_retry_work() {
    let server = MockServer::start().await;
    let base = server.uri();

    Mock::given(method("GET"))
        .and(path("/private-doc"))
        .and(header("authorization", "Bearer test-token"))
        .and(header("user-agent", "custom-agent/1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><body><h1>Authenticated Docs</h1></body></html>",
            "text/html; charset=utf-8",
        ))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/img/retry.png"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/img/retry.png"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![1u8, 2, 3, 4], "image/png"))
        .mount(&server)
        .await;

    let fetcher = AdaptiveFetcher::with_http_config(&HttpConfig {
        user_agent: Some("custom-agent/1.0".to_string()),
        headers: vec![("Authorization".to_string(), "Bearer test-token".to_string())],
        disable_proxy: true,
    })
    .unwrap();

    let doc_url = Url::parse(&format!("{base}/private-doc")).unwrap();
    let doc_res = fetcher
        .fetch(&doc_url, FetchMode::Never, None)
        .await
        .unwrap();
    assert!(doc_res.html.contains("Authenticated Docs"));

    let img_url = Url::parse(&format!("{base}/img/retry.png")).unwrap();
    let (ct, bytes) = fetcher.http().fetch_bytes(&img_url).await.unwrap();
    assert_eq!(ct.as_deref(), Some("image/png"));
    assert_eq!(bytes, vec![1u8, 2, 3, 4]);
}
