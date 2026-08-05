//! Simple web crawler v2 — async rewrite of `main.rs`.
//!
//! Upgrades over v1:
//! - reqwest 0.13 async `Client` (connection pooling, per-request timeouts,
//!   redirect limits) instead of one blocking call per OS thread
//! - `scraper` (a real HTML parser) instead of regex href matching
//! - `url` for resolving relative links and normalizing URLs for de-duplication
//! - `futures::stream::FuturesUnordered` for bounded concurrency instead of
//!   hand-managed threads sharing `Arc<Mutex<...>>` state
//! - `std::sync::LazyLock` replaces the `lazy_static` dependency
//! - `std::thread::available_parallelism` replaces the `num_cpus` dependency
//! - a page budget (`MAX_PAGES`) so the crawl terminates, plus a final report
//!
//! Run: `cargo run --bin web_crawler_v2`
//! Env: `SEED_LINK`, `OUTPUT_FILE_PATH`, `MAX_PAGES`, `CONCURRENCY`,
//!      `REQUEST_TIMEOUT_SECS`, `DISABLE_LOGGING`

use std::collections::{HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::stream::{FuturesUnordered, StreamExt};
use reqwest::Client;
use scraper::{Html, Selector};
use url::Url;

static ANCHOR_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid CSS selector"));

/// Asset extensions that are not worth fetching when hunting for links.
const SKIPPED_EXTENSIONS: &[&str] = &[
    "js", "css", "jpg", "jpeg", "png", "gif", "webp", "svg", "ico", "mp3", "mp4", "webm", "avi",
    "pdf", "zip", "gz", "tar", "woff", "woff2", "ttf", "eot",
];

const DEFAULT_SEED_LINK: &str = "https://devurls.com";
const DEFAULT_OUTPUT_FILE_PATH: &str = "./sites.txt";
const USER_AGENT: &str = concat!("simple-web-crawler-v2/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone)]
pub struct Config {
    pub seed_link: String,
    pub output_file_path: String,
    pub max_pages: usize,
    pub concurrency: usize,
    pub request_timeout: Duration,
    pub quiet: bool,
}

impl Config {
    pub fn from_env() -> Self {
        let default_concurrency = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            * 2;
        Self {
            seed_link: std::env::var("SEED_LINK").unwrap_or_else(|_| DEFAULT_SEED_LINK.into()),
            output_file_path: std::env::var("OUTPUT_FILE_PATH")
                .unwrap_or_else(|_| DEFAULT_OUTPUT_FILE_PATH.into()),
            max_pages: env_parse("MAX_PAGES", 100),
            concurrency: env_parse("CONCURRENCY", default_concurrency).max(1),
            request_timeout: Duration::from_secs(env_parse("REQUEST_TIMEOUT_SECS", 10)),
            quiet: std::env::var("DISABLE_LOGGING").is_ok_and(|value| value == "true"),
        }
    }
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[derive(Debug, Default)]
pub struct CrawlReport {
    pub pages_crawled: usize,
    pub pages_failed: usize,
    pub links_discovered: usize,
}

/// True when `url` points at a page this crawler should fetch.
pub fn should_crawl(url: &Url) -> bool {
    if url.scheme() != "http" && url.scheme() != "https" {
        return false;
    }
    let path = url.path().to_ascii_lowercase();
    !SKIPPED_EXTENSIONS
        .iter()
        .any(|extension| path.ends_with(&format!(".{extension}")))
}

/// Normalized form used for de-duplication: fragment dropped, trailing slash
/// trimmed, so `https://x.com/a/`, `https://x.com/a#top` and `https://x.com/a`
/// all count as one page.
pub fn normalize(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    let mut normalized = url.to_string();
    if normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

/// Extract crawlable absolute links from an HTML document, resolving relative
/// hrefs against `base`. Synchronous on purpose: `scraper::Html` is not `Send`,
/// so it must never live across an `.await`.
pub fn extract_links(html: &str, base: &Url) -> Vec<Url> {
    let document = Html::parse_document(html);
    document
        .select(&ANCHOR_SELECTOR)
        .filter_map(|element| element.value().attr("href"))
        .filter_map(|href| base.join(href).ok())
        .filter(should_crawl)
        .collect()
}

async fn fetch_page(client: &Client, url: &Url) -> Result<String> {
    let response = client
        .get(url.clone())
        .send()
        .await?
        .error_for_status()?;
    let is_html = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("html"))
        .unwrap_or(true);
    if !is_html {
        // Still counts as crawled (the URL gets recorded), but there is
        // nothing to parse for links.
        return Ok(String::new());
    }
    Ok(response.text().await?)
}

pub async fn run_crawler(config: &Config) -> Result<CrawlReport> {
    let seed = Url::parse(&config.seed_link)
        .with_context(|| format!("invalid SEED_LINK: {}", config.seed_link))?;

    let client = Client::builder()
        .timeout(config.request_timeout)
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?;

    let output_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config.output_file_path)
        .with_context(|| format!("could not open output file {}", config.output_file_path))?;
    let mut writer = BufWriter::new(output_file);

    let mut report = CrawlReport::default();
    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier: VecDeque<Url> = VecDeque::new();
    let mut in_flight = FuturesUnordered::new();
    let mut scheduled = 0usize;

    visited.insert(normalize(&seed));
    frontier.push_back(seed);

    loop {
        while in_flight.len() < config.concurrency && scheduled < config.max_pages {
            let Some(url) = frontier.pop_front() else { break };
            scheduled += 1;
            let client = client.clone();
            in_flight.push(async move {
                let result = fetch_page(&client, &url).await;
                (url, result)
            });
        }

        let Some((url, result)) = in_flight.next().await else {
            break;
        };

        match result {
            Ok(body) => {
                report.pages_crawled += 1;
                writeln!(writer, "{url}")
                    .with_context(|| format!("failed to write {url} to output file"))?;
                if !config.quiet {
                    println!("Crawl #{}: {}", report.pages_crawled, url);
                }
                for link in extract_links(&body, &url) {
                    report.links_discovered += 1;
                    if visited.insert(normalize(&link)) {
                        frontier.push_back(link);
                    }
                }
            }
            Err(error) => {
                report.pages_failed += 1;
                if !config.quiet {
                    eprintln!("Failed to crawl {url}: {error:#}");
                }
            }
        }
    }

    writer.flush().context("failed to flush output file")?;
    Ok(report)
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_env();
    println!("Crawling from seed {} ...", config.seed_link);
    let report = run_crawler(&config).await?;
    println!(
        "Done: {} pages crawled, {} failed, {} links discovered (output: {})",
        report.pages_crawled, report.pages_failed, report.links_discovered, config.output_file_path
    );
    Ok(())
}
