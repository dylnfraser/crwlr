use dom_query::Document;
use dom_smoothie::{Config as ReadabilityConfig, Readability};
use foldhash::{HashSet, HashSetExt};
use url::Url;

use crate::error::{Result, ScrapeError};
use crate::types::{ExtractOptions, ExtractedPage};

const PRUNE_SELECTORS: &str = "script, style, noscript, iframe, svg";

pub fn extract_page(
    html: &str,
    final_url: &Url,
    options: &ExtractOptions,
) -> Result<ExtractedPage> {
    let doc = Document::from(html);

    let title = extract_title(&doc);
    let description = extract_description(&doc);

    // Resolve all relative href attributes AND collect links in a single DOM pass.
    let links = resolve_and_collect_links(&doc, final_url, options.collect_links);

    // Only scan for img/source src attributes when the HTML actually contains them.
    let has_img_tag = html.contains("<img") || html.contains("<IMG");
    if has_img_tag || html.contains("<source") || html.contains("<SOURCE") {
        resolve_media_urls(&doc, final_url);
    }

    // Only scan `<pre>` / `<pre><code>` for language classes when `<pre` appears in the HTML.
    let has_pre_tag = html.contains("<pre") || html.contains("<PRE");
    if has_pre_tag {
        normalize_code_block_classes(&doc);
    }

    // Prune non-content elements.
    doc.select(PRUNE_SELECTORS).remove();

    let mut final_title = title;
    let mut final_description = description;
    let mut precollected_images: Option<Vec<Url>> = None;

    let selected_html = if let Some(selector) = &options.selector {
        let matches = doc.select(selector);
        let mut combined = String::new();
        for node in matches.iter() {
            combined.push_str(&node.html());
            combined.push('\n');
        }
        if combined.trim().is_empty() {
            return Err(ScrapeError::Extraction(format!(
                "CSS selector '{selector}' matched no elements"
            )));
        }
        combined
    } else if options.main_only {
        let cfg = ReadabilityConfig {
            keep_classes: true,
            ..Default::default()
        };
        // Move the already-parsed `Document` directly into Readability (zero re-parse).
        match Readability::with_document(doc, Some(final_url.as_str()), Some(cfg))
            .and_then(|mut r| r.parse())
        {
            Ok(article) if article.length > 0 => {
                if final_title.is_none() && !article.title.trim().is_empty() {
                    final_title = Some(article.title.trim().to_string());
                }
                if final_description.is_none()
                    && let Some(excerpt) = article.excerpt
                    && !excerpt.trim().is_empty()
                {
                    final_description = Some(excerpt.trim().to_string());
                }
                article.content.to_string()
            }
            _ => {
                // Rare fallback path: re-parse pruned body when Readability yields empty/error.
                let fallback_doc = Document::from(html);
                let _ = resolve_and_collect_links(&fallback_doc, final_url, false);
                if has_img_tag || html.contains("<source") || html.contains("<SOURCE") {
                    resolve_media_urls(&fallback_doc, final_url);
                }
                if has_pre_tag {
                    normalize_code_block_classes(&fallback_doc);
                }
                fallback_doc.select(PRUNE_SELECTORS).remove();
                if options.collect_images && has_img_tag {
                    precollected_images = Some(collect_images(&fallback_doc, final_url));
                }
                extract_body_html(&fallback_doc)
            }
        }
    } else {
        // Full-body mode: collect images directly from `doc` before serializing (zero re-parse).
        if options.collect_images && has_img_tag {
            precollected_images = Some(collect_images(&doc, final_url));
        }
        extract_body_html(&doc)
    };

    let images = if let Some(imgs) = precollected_images {
        imgs
    } else if options.collect_images
        && (selected_html.contains("<img") || selected_html.contains("<IMG"))
    {
        let selected_doc = Document::from(selected_html.as_str());
        collect_images(&selected_doc, final_url)
    } else {
        Vec::new()
    };

    Ok(ExtractedPage {
        url: final_url.clone(),
        title: final_title,
        description: final_description,
        html: selected_html,
        links,
        images,
    })
}

fn extract_title(doc: &Document) -> Option<String> {
    let title = doc.select("title").text().trim().to_string();
    if !title.is_empty() {
        return Some(title);
    }
    if let Some(og) = doc
        .select(r#"meta[property="og:title"]"#)
        .attr("content")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(og);
    }
    let h1 = doc.select("h1").first().text().trim().to_string();
    if !h1.is_empty() {
        return Some(h1);
    }
    None
}

fn extract_description(doc: &Document) -> Option<String> {
    if let Some(desc) = doc
        .select(r#"meta[name="description"]"#)
        .attr("content")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Some(desc);
    }
    doc.select(r#"meta[property="og:description"]"#)
        .attr("content")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve relative `href` attributes on `<a>` and `<area>` elements in-place, and optionally
/// collect deduplicated HTTP(S) links in the same DOM pass.
fn resolve_and_collect_links(doc: &Document, base_url: &Url, collect: bool) -> Vec<Url> {
    let mut seen = HashSet::new();
    let mut links = Vec::new();

    for node in doc.select("a[href], area[href]").iter() {
        if let Some(href) = node.attr("href") {
            let trimmed = href.trim();
            if should_skip_url_resolution(trimmed) {
                continue;
            }
            if let Ok(resolved) = base_url.join(trimmed) {
                if resolved.as_str() != trimmed {
                    node.set_attr("href", resolved.as_str());
                }
                if collect
                    && matches!(resolved.scheme(), "http" | "https")
                    && !seen.contains(resolved.as_str())
                {
                    seen.insert(resolved.as_str().to_string());
                    links.push(resolved);
                }
            }
        }
    }

    links
}

fn resolve_media_urls(doc: &Document, base_url: &Url) {
    for node in doc.select("img[src], source[src]").iter() {
        if let Some(src) = node.attr("src") {
            let trimmed = src.trim();
            if should_skip_url_resolution(trimmed) {
                continue;
            }
            if let Ok(resolved) = base_url.join(trimmed)
                && resolved.as_str() != trimmed
            {
                node.set_attr("src", resolved.as_str());
            }
        }
    }
}

fn normalize_code_block_classes(doc: &Document) {
    for node in doc.select("pre, pre code").iter() {
        let mut lang = node
            .attr("class")
            .and_then(|c| extract_language_from_class(&c));

        if lang.is_none() {
            lang = node
                .attr("data-language")
                .or_else(|| node.attr("data-lang"))
                .map(|v| sanitize_lang(&v.to_ascii_lowercase()))
                .filter(|v| !v.is_empty());
        }

        if let Some(lang) = lang {
            let existing = node
                .attr("class")
                .map(|c| c.to_string())
                .unwrap_or_default();
            let target = format!("language-{lang}");
            if !existing.split_whitespace().any(|t| t == target) {
                let updated = if existing.is_empty() {
                    target
                } else {
                    format!("{existing} {target}")
                };
                node.set_attr("class", &updated);
            }
        }
    }
}

fn extract_language_from_class(class_attr: &str) -> Option<String> {
    for token in class_attr.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("language-")
            && !rest.is_empty()
        {
            return Some(sanitize_lang(rest));
        }
        if let Some(rest) = lower.strip_prefix("lang-")
            && !rest.is_empty()
        {
            return Some(sanitize_lang(rest));
        }
    }
    None
}

fn sanitize_lang(raw: &str) -> String {
    raw.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '-' | '_' | '.'))
        .collect()
}

fn should_skip_url_resolution(raw: &str) -> bool {
    raw.is_empty()
        || raw.starts_with('#')
        || raw.starts_with("mailto:")
        || raw.starts_with("tel:")
        || raw.starts_with("javascript:")
        || raw.starts_with("data:")
}

fn collect_images(doc: &Document, base_url: &Url) -> Vec<Url> {
    let mut seen = HashSet::new();
    let mut images = Vec::new();

    for node in doc.select("img[src]").iter() {
        if let Some(src) = node.attr("src") {
            let trimmed = src.trim();
            if should_skip_url_resolution(trimmed) {
                continue;
            }
            if let Ok(url) = base_url.join(trimmed)
                && matches!(url.scheme(), "http" | "https")
                && !seen.contains(url.as_str())
            {
                seen.insert(url.as_str().to_string());
                images.push(url);
            }
        }
    }

    images
}

fn extract_body_html(doc: &Document) -> String {
    let body = doc.select("body");
    if body.length() > 0 {
        body.inner_html().to_string()
    } else {
        doc.html().to_string()
    }
}
