use globset::{Glob, GlobSet, GlobSetBuilder};
use url::Url;

use crate::error::Result;

const TRACKING_EXACT_PARAMS: &[&str] = &["fbclid", "gclid"];

pub fn normalize_url(url: &Url) -> Url {
    let mut normalized = url.clone();

    // Strip fragment.
    normalized.set_fragment(None);

    // Strip default ports (:80 for http, :443 for https).
    match (normalized.scheme(), normalized.port()) {
        ("http", Some(80)) | ("https", Some(443)) => {
            let _ = normalized.set_port(None);
        }
        _ => {}
    }

    // Strip tracking query parameters and keep remaining parameters deterministic.
    if normalized.query().is_some() {
        let mut kept: Vec<(String, String)> = normalized
            .query_pairs()
            .filter(|(k, _)| !is_tracking_param(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        if kept.is_empty() {
            normalized.set_query(None);
        } else {
            kept.sort();
            let mut serializer = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in kept {
                serializer.append_pair(&k, &v);
            }
            let encoded = serializer.finish();
            normalized.set_query(Some(&encoded));
        }
    }

    // Normalize trailing slash without allocating when the path is already clean.
    let path = normalized.path();
    if path.is_empty() {
        normalized.set_path("/");
    } else if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            normalized.set_path("/");
        } else {
            let owned = trimmed.to_string();
            normalized.set_path(&owned);
        }
    }

    normalized
}

fn is_tracking_param(key: &str) -> bool {
    (key.len() >= 4 && key[..4].eq_ignore_ascii_case("utm_"))
        || TRACKING_EXACT_PARAMS
            .iter()
            .any(|p| key.eq_ignore_ascii_case(p))
}

pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str()
            .zip(b.host_str())
            .is_some_and(|(ha, hb)| ha.eq_ignore_ascii_case(hb))
        && a.port_or_known_default() == b.port_or_known_default()
}

#[derive(Debug, Clone)]
pub struct ScopeMatcher {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl ScopeMatcher {
    pub fn new(include_patterns: &[String], exclude_patterns: &[String]) -> Result<Self> {
        let include = build_globset(include_patterns)?;
        let exclude = build_globset(exclude_patterns)?;
        Ok(Self { include, exclude })
    }

    pub fn is_allowed(&self, url: &Url) -> bool {
        let path = url.path();
        let trimmed = path.trim_start_matches('/');

        if let Some(exc) = &self.exclude
            && (exc.is_match(path) || exc.is_match(trimmed))
        {
            return false;
        }

        if let Some(inc) = &self.include {
            return inc.is_match(path) || inc.is_match(trimmed);
        }

        true
    }
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern)?);
    }
    Ok(Some(builder.build()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fragments_ports_tracking_and_slashes() {
        let u = Url::parse(
            "HTTPS://Example.COM:443/docs/api/?utm_source=twitter&b=2&fbclid=123&a=1&gclid=xyz#section",
        )
        .unwrap();
        let norm = normalize_url(&u);
        assert_eq!(norm.as_str(), "https://example.com/docs/api?a=1&b=2");
    }

    #[test]
    fn preserves_root_slash_and_strips_empty_query() {
        let u = Url::parse("http://example.com:80/?utm_medium=email#top").unwrap();
        let norm = normalize_url(&u);
        assert_eq!(norm.as_str(), "http://example.com/");
    }

    #[test]
    fn scope_matcher_applies_include_and_exclude() {
        let matcher = ScopeMatcher::new(
            &["/docs/**".to_string()],
            &["/docs/internal/**".to_string()],
        )
        .unwrap();

        assert!(matcher.is_allowed(&Url::parse("https://example.com/docs/api").unwrap()));
        assert!(
            !matcher.is_allowed(&Url::parse("https://example.com/docs/internal/secret").unwrap())
        );
        assert!(!matcher.is_allowed(&Url::parse("https://example.com/blog/post").unwrap()));
    }
}
