//! Tests for the v2 crawler (`src/main_v2.rs`).
//!
//! The single-file binary is included as a module via `#[path]` so its helpers
//! and `run_crawler` can be exercised directly. The end-to-end test serves a
//! small interlinked site from a local TCP listener — no external network.
//!
//! Run: `cargo test`

#[path = "../src/main_v2.rs"]
#[allow(dead_code)]
mod crawler;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crawler::{Config, extract_links, normalize, run_crawler, should_crawl};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

#[test]
fn extract_links_resolves_relative_and_absolute_hrefs() {
    let base = Url::parse("https://example.com/blog/").unwrap();
    let html = r#"<html><body>
        <a href="/about">About</a>
        <a href="post-1">Post</a>
        <a href="https://other.example/x">Other</a>
        <a href="mailto:hi@example.com">Mail</a>
        <a href="javascript:void(0)">JS</a>
        <a href="styles.css">CSS</a>
        <a name="no-href">Anchor</a>
    </body></html>"#;

    let links: Vec<String> = extract_links(html, &base)
        .iter()
        .map(Url::to_string)
        .collect();

    assert_eq!(
        links,
        vec![
            "https://example.com/about",
            "https://example.com/blog/post-1",
            "https://other.example/x",
        ]
    );
}

#[test]
fn should_crawl_filters_schemes_and_asset_extensions() {
    let ok = |s: &str| should_crawl(&Url::parse(s).unwrap());
    assert!(ok("https://example.com/page"));
    assert!(ok("http://example.com/"));
    assert!(!ok("ftp://example.com/file"));
    assert!(!ok("https://example.com/image.PNG"));
    assert!(!ok("https://example.com/app.js"));
    assert!(!ok("https://example.com/movie.mp4"));
}

#[test]
fn normalize_treats_fragment_and_trailing_slash_variants_as_one_page() {
    let a = normalize(&Url::parse("https://example.com/a/").unwrap());
    let b = normalize(&Url::parse("https://example.com/a#section").unwrap());
    let c = normalize(&Url::parse("https://example.com/a").unwrap());
    assert_eq!(a, b);
    assert_eq!(b, c);
}

/// Serve a small fixture site from a local socket. Returns the base URL and
/// the server task handle.
async fn serve_fixture() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());

    let pages: HashMap<&'static str, &'static str> = HashMap::from([
        (
            "/",
            r#"<a href="/a">a</a> <a href="/b">b</a> <a href="/a">dup</a> <a href="/assets/app.css">css</a>"#,
        ),
        ("/a", r#"<a href="/b">b</a> <a href="/c">c</a> <a href="mailto:x@y.z">m</a>"#),
        ("/b", r#"<a href="/">home</a> <a href="/missing">missing</a>"#),
        ("/c", "done"),
    ]);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buffer = vec![0u8; 4096];
            let bytes_read = stream.read(&mut buffer).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..bytes_read]).to_string();
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
            let (status, body) = match pages.get(path.as_str()) {
                Some(body) => ("200 OK", *body),
                None => ("404 Not Found", ""),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (base, handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crawls_a_local_site_end_to_end() {
    let (base, server) = serve_fixture().await;
    let output = std::env::temp_dir().join(format!("crawler_v2_e2e_{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&output);

    let config = Config {
        seed_link: base,
        output_file_path: output.to_string_lossy().into_owned(),
        max_pages: 10,
        concurrency: 4,
        request_timeout: Duration::from_secs(5),
        quiet: true,
    };

    let report = run_crawler(&config).await.unwrap();
    // "/", "/a", "/b", "/c" succeed; "/missing" 404s; the .css link is filtered.
    assert_eq!(report.pages_crawled, 4);
    assert_eq!(report.pages_failed, 1);

    let written = std::fs::read_to_string(&output).unwrap();
    let lines: Vec<&str> = written.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 4);
    let unique: HashSet<&str> = lines.iter().copied().collect();
    assert_eq!(unique.len(), lines.len(), "output contains duplicate URLs");
    assert!(!written.contains(".css"), "stylesheets must not be crawled");

    server.abort();
    let _ = std::fs::remove_file(&output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn honors_the_max_pages_budget() {
    let (base, server) = serve_fixture().await;
    let output = std::env::temp_dir().join(format!("crawler_v2_budget_{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&output);

    let config = Config {
        seed_link: base,
        output_file_path: output.to_string_lossy().into_owned(),
        max_pages: 2,
        concurrency: 4,
        request_timeout: Duration::from_secs(5),
        quiet: true,
    };

    let report = run_crawler(&config).await.unwrap();
    assert!(report.pages_crawled + report.pages_failed <= 2);

    server.abort();
    let _ = std::fs::remove_file(&output);
}
