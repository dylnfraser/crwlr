use std::borrow::Cow;
use std::sync::OnceLock;

use chrono::{DateTime, Utc};
use htmd::HtmlToMarkdown;
use htmd::options::Options;
use url::Url;

use crate::error::{Result, ScrapeError};
use crate::types::{ExtractedPage, MarkdownOptions};

static CONVERTER: OnceLock<HtmlToMarkdown> = OnceLock::new();

fn markdown_converter() -> &'static HtmlToMarkdown {
    CONVERTER.get_or_init(|| {
        let options = Options {
            bare_pre_as_code_block: true,
            ..Default::default()
        };
        HtmlToMarkdown::builder()
            .options(options)
            .skip_tags(vec!["script", "style", "noscript", "iframe", "svg"])
            .build()
    })
}

pub fn html_to_markdown(
    extracted: &ExtractedPage,
    options: &MarkdownOptions,
    scraped_at: DateTime<Utc>,
) -> Result<String> {
    let body = html_to_markdown_body(extracted)?;
    if options.frontmatter {
        let fm = render_frontmatter(
            extracted.title.as_deref(),
            &extracted.url,
            extracted.description.as_deref(),
            scraped_at,
        );
        Ok(format!("{fm}\n{body}"))
    } else {
        Ok(body)
    }
}

/// Convert extracted HTML into clean Markdown body without YAML frontmatter.
/// Useful for deterministic content hashing (excluding volatile `scraped_at`).
pub fn html_to_markdown_body(extracted: &ExtractedPage) -> Result<String> {
    let raw_md = markdown_converter()
        .convert(&extracted.html)
        .map_err(|e| ScrapeError::Markdown(e.to_string()))?;
    Ok(post_process_markdown(&raw_md))
}

pub fn post_process_markdown(input: &str) -> String {
    let normalized: Cow<'_, str> = if input.contains('\r') {
        Cow::Owned(input.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(input)
    };

    let stripped: Cow<'_, str> = strip_empty_links(&normalized);

    // Collapse excessive blank lines (max 2 consecutive newlines) while tracking exact code fences.
    let mut out = String::with_capacity(stripped.len());
    let mut newline_run = 0usize;
    let mut active_fence: Option<(u8, usize)> = None;

    for line in stripped.split('\n') {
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
        }

        let in_fence = active_fence.is_some();
        let processed_line = if in_fence { line } else { line.trim_end() };

        if processed_line.is_empty() && !in_fence {
            newline_run += 1;
            if newline_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            newline_run = 0;
            out.push_str(processed_line);
            out.push('\n');
        }
    }

    let trimmed = out.trim_matches('\n');
    if trimmed.trim().is_empty() {
        String::new()
    } else {
        let mut final_out = String::with_capacity(trimmed.len() + 1);
        final_out.push_str(trimmed);
        final_out.push('\n');
        final_out
    }
}

pub(crate) fn detect_fence_marker(trimmed_start: &str) -> Option<(u8, usize)> {
    let bytes = trimmed_start.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = bytes.iter().take_while(|&&b| b == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

/// Zero-allocation fast path when no empty links `[](...)` exist in `input`.
fn strip_empty_links(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if let Some(end) = match_empty_link_at(bytes, i) {
            // Found the first empty link: allocate once and copy prefix + rest.
            let mut out = String::with_capacity(input.len());
            out.push_str(&input[..i]);
            i = end;

            while i < bytes.len() {
                if let Some(next_end) = match_empty_link_at(bytes, i) {
                    i = next_end;
                    continue;
                }
                if let Some(ch) = input[i..].chars().next() {
                    out.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            return Cow::Owned(out);
        }

        if let Some(ch) = input[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    Cow::Borrowed(input)
}

#[inline]
fn match_empty_link_at(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] != b'[' || (i > 0 && bytes[i - 1] == b'!') {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
        j += 1;
    }
    if j + 1 >= bytes.len() || bytes[j] != b']' || bytes[j + 1] != b'(' {
        return None;
    }
    let mut k = j + 2;
    let mut depth = 1usize;
    while k < bytes.len() && depth > 0 {
        match bytes[k] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'\n' => return None,
            _ => {}
        }
        k += 1;
    }
    (depth == 0).then_some(k)
}

pub fn render_frontmatter(
    title: Option<&str>,
    url: &Url,
    description: Option<&str>,
    scraped_at: DateTime<Utc>,
) -> String {
    let mut lines = vec!["---".to_string()];
    if let Some(t) = title {
        lines.push(format!("title: {}", yaml_quote(t)));
    }
    lines.push(format!("url: {}", yaml_quote(url.as_str())));
    if let Some(d) = description {
        lines.push(format!("description: {}", yaml_quote(d)));
    }
    lines.push(format!(
        "scraped_at: {}",
        yaml_quote(&scraped_at.to_rfc3339())
    ));
    lines.push("---".to_string());
    lines.join("\n")
}

fn yaml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{}\"", s.replace('"', "\\\"")))
}
