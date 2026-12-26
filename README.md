# crwlr

A single-binary, local-first Rust CLI that scrapes individual URLs or recursively crawls websites into clean, deterministic Markdown (`.md`) files.

- **Local-first**: No HTTP server, no Node.js, no database, no cloud fallback, no telemetry.
- **Clean extraction**: Relative URL resolution before DOM pruning, Mozilla Readability (`dom_smoothie`) or CSS selector extraction, language-tagged fenced code blocks, tables, and optional YAML frontmatter.
- **Deterministic crawls**: Bounded concurrent BFS crawler with `robots.txt` compliance, `sitemap.xml` / `<sitemapindex>` discovery, per-host rate limiting, collision-free `<path>/index.md` layout, atomic file writes, relative link rewriting, image downloading, and incremental re-crawls via `.manifest.json`.
- **Optional headless Chrome fallback**: Automatically escalates client-rendered SPA shells to a local Chrome/Chromium instance via CDP (`--js auto|always|never`).

## Installation

### Default build (with headless Chrome fallback)

```bash
cargo install --path .
```

### Pure-HTTP build (no headless browser dependencies)

```bash
cargo install --path . --no-default-features
```

## Usage

### Scrape a single URL

```bash
# Output Markdown to stdout
crwlr scrape https://example.com

# Write to a file with YAML frontmatter
crwlr scrape https://example.com/docs/intro --frontmatter -o intro.md

# Extract only a specific CSS selector
crwlr scrape https://example.com/docs/api --selector "#content"

# Disable Readability and convert the full pruned body
crwlr scrape https://example.com --full-body

# Control JavaScript rendering (auto | always | never)
crwlr scrape https://spa.example.com --js always

# Pass custom headers or User-Agent (works on scrape, crawl, and map)
crwlr scrape https://internal.example.com/docs -H "Authorization: Bearer $TOKEN" --user-agent "my-bot/1.0"
```

### Recursively crawl a website

```bash
# Crawl a docs site into ./out with relative link rewriting
crwlr crawl https://example.com/docs --out ./out \
  --depth 3 \
  --limit 100 \
  --concurrency 4 \
  --delay-ms 200 \
  --include "/docs/**" \
  --exclude "/docs/archive/**" \
  --frontmatter \
  --rewrite-links

# Incremental re-crawl (uses ./out/.manifest.json with ETag, Last-Modified, and SHA-256)
crwlr crawl https://example.com/docs --out ./out --incremental

# Download referenced images into ./out/_assets/ and rewrite image links
crwlr crawl https://example.com/docs --out ./out --download-images
```

### Map same-origin URLs

```bash
# Discover URLs from sitemap.xml and root page links
crwlr map https://example.com --include "/docs/**" --limit 200
```

## Feature Flags & Environment Variables

| Feature / Env Var | Description |
| --- | --- |
| `browser` (default) | Enables optional headless Chrome/Chromium CDP fallback via `chromiumoxide`. Disable with `--no-default-features` for a pure-HTTP binary. |
| `CRWLR_CHROME_PATH` | Explicit path to a local Chrome/Chromium executable (otherwise auto-detected from standard macOS paths and `$PATH`). |
| `RUST_LOG` | Override tracing log filter (default: `crwlr=warn`, or `-v` / `-vv` / `-q`). |

## Exit Codes

- `0`: Success
- `1`: Fatal configuration, I/O, or total failure
- `2`: Partial crawl failure (some URLs failed while others succeeded or were skipped)
