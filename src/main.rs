use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;
use clap::Parser;
use tracing_subscriber::EnvFilter;
use url::Url;

use crwlr::cli::{Cli, Commands, CrawlArgs, MapArgs, ScrapeArgs};
use crwlr::crawler::{crawl_site, map_site};
use crwlr::extract::extract_page;
use crwlr::fetch::AdaptiveFetcher;
use crwlr::fetch::http::HttpConfig;
use crwlr::fs::write_atomic;
use crwlr::markdown::html_to_markdown;
use crwlr::types::{CrawlConfig, ExtractOptions, MarkdownOptions};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_tracing(cli.quiet, cli.verbose);

    match run(cli).await {
        Ok(code) => code,
        Err(err) => {
            tracing::error!("{err:#}");
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn init_tracing(quiet: bool, verbose: u8) {
    let default_level = if quiet {
        "error"
    } else {
        match verbose {
            0 => "warn",
            1 => "info",
            2 => "debug",
            _ => "trace",
        }
    };

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("crwlr={default_level}")));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let http_config = build_http_config(&cli)?;
    match cli.command {
        Commands::Scrape(args) => run_scrape(args, &http_config).await,
        Commands::Crawl(args) => run_crawl(args, cli.quiet, &http_config).await,
        Commands::Map(args) => run_map(args, &http_config).await,
    }
}

fn build_http_config(cli: &Cli) -> Result<HttpConfig> {
    let mut headers = Vec::with_capacity(cli.headers.len());
    for raw in &cli.headers {
        let Some((name, value)) = raw.split_once(':') else {
            anyhow::bail!("invalid --header '{raw}': expected 'Name: Value' format");
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    Ok(HttpConfig {
        user_agent: cli.user_agent.clone(),
        headers,
        disable_proxy: false,
    })
}

async fn run_scrape(args: ScrapeArgs, http_config: &HttpConfig) -> Result<ExitCode> {
    let url = Url::parse(&args.url).with_context(|| format!("invalid URL: {}", args.url))?;
    let fetcher = Arc::new(
        AdaptiveFetcher::with_http_config(http_config)
            .context("failed to initialize HTTP client")?,
    );

    let result = tokio::select! {
        res = execute_scrape(&args, &url, &fetcher) => res,
        _ = tokio::signal::ctrl_c() => {
            tracing::warn!("received Ctrl-C, shutting down cleanly");
            fetcher.shutdown().await;
            return Ok(ExitCode::from(130));
        }
    };

    fetcher.shutdown().await;
    result
}

async fn execute_scrape(
    args: &ScrapeArgs,
    url: &Url,
    fetcher: &AdaptiveFetcher,
) -> Result<ExitCode> {
    let fetched = fetcher
        .fetch(url, args.extract.js, None)
        .await
        .with_context(|| format!("failed to fetch {url}"))?;

    let extract_opts = ExtractOptions {
        main_only: args.extract.use_main_only(),
        selector: args.extract.selector.clone(),
        collect_links: false,
        collect_images: false,
    };
    let extracted = extract_page(&fetched.html, &fetched.final_url, &extract_opts)
        .with_context(|| format!("failed to extract content from {}", fetched.final_url))?;

    let md_opts = MarkdownOptions {
        frontmatter: args.extract.frontmatter,
    };
    let markdown = html_to_markdown(&extracted, &md_opts, Utc::now())
        .context("failed to convert HTML to Markdown")?;

    if let Some(out_path) = &args.out {
        write_atomic(out_path, markdown.as_bytes())
            .await
            .with_context(|| format!("failed to write {}", out_path.display()))?;
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(markdown.as_bytes())
            .context("failed to write Markdown to stdout")?;
    }

    Ok(ExitCode::SUCCESS)
}

async fn run_crawl(args: CrawlArgs, quiet: bool, http_config: &HttpConfig) -> Result<ExitCode> {
    let start_url = Url::parse(&args.url).with_context(|| format!("invalid URL: {}", args.url))?;
    let fetcher = Arc::new(
        AdaptiveFetcher::with_http_config(http_config)
            .context("failed to initialize HTTP client")?,
    );

    let config = CrawlConfig {
        start_url,
        out_dir: args.out,
        js: args.extract.js,
        main_only: args.extract.use_main_only(),
        selector: args.extract.selector,
        frontmatter: args.extract.frontmatter,
        depth: args.depth,
        limit: args.limit,
        concurrency: args.concurrency,
        delay_ms: args.delay_ms,
        include: args.include,
        exclude: args.exclude,
        ignore_robots: args.ignore_robots,
        rewrite_links: args.rewrite_links,
        incremental: args.incremental,
        download_images: args.download_images,
        quiet,
    };

    let report = tokio::select! {
        res = crawl_site(&config, fetcher.clone()) => res?,
        _ = tokio::signal::ctrl_c() => {
            tracing::warn!("received Ctrl-C, shutting down cleanly");
            fetcher.shutdown().await;
            return Ok(ExitCode::from(130));
        }
    };

    fetcher.shutdown().await;

    if !quiet {
        eprintln!(
            "crawl complete: {} succeeded, {} skipped, {} failed",
            report.succeeded, report.skipped, report.failed
        );
    }

    if report.failed > 0 && (report.succeeded > 0 || report.skipped > 0) {
        Ok(ExitCode::from(2))
    } else if report.failed > 0 {
        Ok(ExitCode::from(1))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}

async fn run_map(args: MapArgs, http_config: &HttpConfig) -> Result<ExitCode> {
    let start_url = Url::parse(&args.url).with_context(|| format!("invalid URL: {}", args.url))?;
    let fetcher = AdaptiveFetcher::with_http_config(http_config)
        .context("failed to initialize HTTP client")?;

    let urls = tokio::select! {
        res = map_site(
            &start_url,
            args.limit,
            &args.include,
            &args.exclude,
            args.ignore_robots,
            &fetcher,
        ) => res?,
        _ = tokio::signal::ctrl_c() => {
            tracing::warn!("received Ctrl-C, shutting down cleanly");
            fetcher.shutdown().await;
            return Ok(ExitCode::from(130));
        }
    };

    let mut stdout = std::io::stdout().lock();
    for u in urls {
        writeln!(stdout, "{u}").context("failed to write mapped URL to stdout")?;
    }

    fetcher.shutdown().await;
    Ok(ExitCode::SUCCESS)
}
