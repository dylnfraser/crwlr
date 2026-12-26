use chrono::{TimeZone, Utc};
use pretty_assertions::assert_eq;
use url::Url;

use crwlr::extract::extract_page;
use crwlr::fetch::is_spa_shell;
use crwlr::markdown::{html_to_markdown, post_process_markdown};
use crwlr::types::{ExtractOptions, MarkdownOptions};

const ARTICLE_HTML: &str = include_str!("fixtures/article.html");
const DOCS_HTML: &str = include_str!("fixtures/docs.html");
const SPA_SHELL_HTML: &str = include_str!("fixtures/spa_shell.html");

#[test]
fn extracts_article_with_readability_and_frontmatter() {
    let url = Url::parse("https://example.com/blog/local-first-rust/").unwrap();
    let extracted = extract_page(
        ARTICLE_HTML,
        &url,
        &ExtractOptions {
            main_only: true,
            selector: None,
            ..Default::default()
        },
    )
    .expect("article extraction should succeed");

    assert_eq!(
        extracted.title.as_deref(),
        Some("Understanding Local-First Rust CLIs")
    );
    assert_eq!(
        extracted.description.as_deref(),
        Some("A deep dive into building fast, deterministic web scrapers in Rust.")
    );
    // Relative links in full document should be discovered and resolved.
    assert!(
        extracted
            .links
            .iter()
            .any(|u| u.as_str() == "https://example.com/blog/guide/intro.html")
    );
    assert!(
        extracted
            .links
            .iter()
            .any(|u| u.as_str() == "https://example.com/docs/getting-started")
    );

    let scraped_at = Utc.with_ymd_and_hms(2026, 12, 24, 12, 0, 0).unwrap();
    let md = html_to_markdown(
        &extracted,
        &MarkdownOptions { frontmatter: true },
        scraped_at,
    )
    .expect("markdown conversion should succeed");

    assert!(md.starts_with("---\n"));
    assert!(md.contains("title: \"Understanding Local-First Rust CLIs\""));
    assert!(md.contains("url: \"https://example.com/blog/local-first-rust/\""));
    assert!(md.contains(
        "description: \"A deep dive into building fast, deterministic web scrapers in Rust.\""
    ));
    assert!(md.contains("scraped_at: \"2026-12-24T12:00:00+00:00\""));
    // Resolved relative link and image URL.
    assert!(md.contains("https://example.com/blog/guide/intro.html"));
    assert!(md.contains("https://example.com/images/diagram.png"));
    // Language-tagged fenced code block.
    assert!(md.contains("```rust\nfn main() {\n    println!(\"hello crwlr\");\n}\n```"));
    // Pruned elements should not appear.
    assert!(!md.contains("analytics loaded"));
    assert!(!md.contains("ads.example.com"));
    assert!(!md.contains("Please enable JavaScript"));
    assert!(!md.contains("<svg"));
    // No excessive blank lines.
    assert!(!md.contains("\n\n\n"));
}

#[test]
fn extracts_docs_with_css_selector_and_tables() {
    let url = Url::parse("https://example.com/docs/api/").unwrap();
    let extracted = extract_page(
        DOCS_HTML,
        &url,
        &ExtractOptions {
            main_only: true,
            selector: Some("#content".to_string()),
            ..Default::default()
        },
    )
    .expect("selector extraction should succeed");

    let scraped_at = Utc.with_ymd_and_hms(2026, 12, 24, 12, 0, 0).unwrap();
    let md = html_to_markdown(
        &extracted,
        &MarkdownOptions { frontmatter: false },
        scraped_at,
    )
    .expect("markdown conversion should succeed");

    // Sidebar should not be included when selecting #content.
    assert!(!md.contains("/docs/install"));
    // Code block with lang-bash should be converted to ```bash fence.
    assert!(md.contains("```bash\ncrwlr scrape https://example.com --frontmatter\n```"));
    // Table content should be preserved.
    assert!(md.contains("--depth"));
    assert!(md.contains("Maximum crawl depth"));
    // Relative link resolved against final URL.
    assert!(md.contains("https://example.com/docs/api/advanced.html"));
}

#[test]
fn strips_empty_links_and_collapses_blank_lines() {
    let raw = "Hello [](https://example.com/empty) world!\n\n\n\nNext [   ](https://example.com/ws) paragraph.\n\n\n";
    let cleaned = post_process_markdown(raw);
    assert_eq!(cleaned, "Hello  world!\n\nNext  paragraph.\n");
}

#[test]
fn spa_shell_heuristic_distinguishes_spa_from_static_fixtures() {
    assert!(is_spa_shell(SPA_SHELL_HTML));
    assert!(!is_spa_shell(ARTICLE_HTML));
    assert!(!is_spa_shell(DOCS_HTML));
}

#[test]
fn preserves_nested_four_backtick_fences_and_skips_code_links_on_rewrite() {
    let md = "See [API](https://example.com/docs/api).\n\n````markdown\nExample:\n```md\n[API](https://example.com/docs/api)\n\n\n```\n````\n";
    let cleaned = post_process_markdown(md);
    // Blank lines inside the 4-backtick fence must remain intact.
    assert!(cleaned.contains("[API](https://example.com/docs/api)\n\n\n```"));

    let mut map = std::collections::HashMap::new();
    map.insert(
        "https://example.com/docs/api".to_string(),
        std::path::PathBuf::from("docs/api/index.md"),
    );
    let rewritten =
        crwlr::crawler::rewrite_markdown_links(&cleaned, std::path::Path::new("index.md"), &map);
    assert!(rewritten.starts_with("See [API](docs/api/index.md)."));
    // Link inside the fenced code block must NOT be rewritten.
    assert!(rewritten.contains("```md\n[API](https://example.com/docs/api)"));
}
