/**
 * Simple web crawler v2 — modern rewrite of crawl.js.
 *
 * Upgrades over v1:
 * - global fetch (undici-backed, stable on Node >= 20) replaces the
 *   hand-rolled http/https module juggling
 * - cheerio replaces regex HTML parsing (relative links now resolve too)
 * - WHATWG URL + normalize-url replace string munging for de-duplication
 * - p-limit async concurrency pool replaces cluster worker processes
 * - robots-parser adds per-origin robots.txt politeness
 * - AbortSignal.timeout per-request timeouts, a MAX_PAGES budget so the
 *   crawl terminates, and a final crawl report
 *
 * Run: node crawl_v2.js
 * Env: SEED_LINK, OUTPUT_FILE_PATH, MAX_PAGES, CONCURRENCY,
 *      REQUEST_TIMEOUT_MS, RESPECT_ROBOTS, DISABLE_LOGGING
 */

'use strict';

const { createWriteStream } = require('node:fs');
const { once } = require('node:events');
const os = require('node:os');

const cheerio = require('cheerio');
// p-limit and normalize-url are ESM-only; require(esm) works on Node >= 20.19.
const pLimit = require('p-limit').default;
const normalizeUrl = require('normalize-url').default;
const robotsParser = require('robots-parser');

const USER_AGENT =
  'simple-web-crawler-v2/0.2 (+https://github.com/TylerIlunga/Simple-web-crawler)';

const SKIPPED_EXTENSIONS = new Set([
  'js', 'css', 'jpg', 'jpeg', 'png', 'gif', 'webp', 'svg', 'ico', 'mp3',
  'mp4', 'webm', 'avi', 'pdf', 'zip', 'gz', 'tar', 'woff', 'woff2', 'ttf',
  'eot',
]);

const log = (quiet, ...args) => {
  if (!quiet) console.log(...args);
};

const parsePositiveInt = (value, fallback) => {
  const parsed = Number.parseInt(value, 10);
  return Number.isInteger(parsed) && parsed > 0 ? parsed : fallback;
};

function configFromEnv() {
  return {
    seedLink: process.env.SEED_LINK || 'https://medium.com/tag/web-scraping',
    outputFilePath: process.env.OUTPUT_FILE_PATH || './sites.txt',
    maxPages: parsePositiveInt(process.env.MAX_PAGES, 100),
    concurrency: parsePositiveInt(
      process.env.CONCURRENCY,
      Math.max(2, os.availableParallelism()),
    ),
    requestTimeoutMs: parsePositiveInt(process.env.REQUEST_TIMEOUT_MS, 10000),
    respectRobots: process.env.RESPECT_ROBOTS !== 'false',
    quiet: process.env.DISABLE_LOGGING === 'true',
  };
}

/** True when `url` (a URL instance) points at a page worth fetching. */
function shouldCrawl(url) {
  if (url.protocol !== 'http:' && url.protocol !== 'https:') return false;
  const pathname = url.pathname.toLowerCase();
  const dot = pathname.lastIndexOf('.');
  if (dot !== -1 && SKIPPED_EXTENSIONS.has(pathname.slice(dot + 1))) {
    return false;
  }
  return true;
}

/**
 * Normalized form used for de-duplication, so fragment/trailing-slash/query
 * -order variants of the same page are only crawled once.
 */
function normalizeForDedup(url) {
  return normalizeUrl(url.toString(), { stripHash: true, stripWWW: false });
}

/**
 * Extract crawlable absolute links from an HTML document, resolving relative
 * hrefs against `baseUrl`.
 */
function extractLinks(html, baseUrl) {
  const $ = cheerio.load(html);
  const links = [];
  $('a[href]').each((_, element) => {
    const href = $(element).attr('href');
    let resolved;
    try {
      resolved = new URL(href, baseUrl);
    } catch {
      return;
    }
    if (shouldCrawl(resolved)) links.push(resolved);
  });
  return links;
}

/** Fetch and cache the robots.txt rules for an origin (null = no rules). */
function robotsFor(origin, cache, timeoutMs) {
  if (!cache.has(origin)) {
    cache.set(
      origin,
      (async () => {
        try {
          const response = await fetch(`${origin}/robots.txt`, {
            signal: AbortSignal.timeout(timeoutMs),
            headers: { 'user-agent': USER_AGENT },
          });
          if (!response.ok) return null;
          return robotsParser(`${origin}/robots.txt`, await response.text());
        } catch {
          return null;
        }
      })(),
    );
  }
  return cache.get(origin);
}

async function crawl(options = {}) {
  const config = { ...configFromEnv(), ...options };
  const seed = new URL(config.seedLink);

  const limit = pLimit(config.concurrency);
  const visited = new Set([normalizeForDedup(seed)]);
  const robotsCache = new Map();
  const report = {
    pagesCrawled: 0,
    pagesFailed: 0,
    linksDiscovered: 0,
    skippedByRobots: 0,
  };

  const output = createWriteStream(config.outputFilePath, { flags: 'a' });
  let scheduled = 0;
  let pending = [];

  const enqueue = (url) => {
    if (scheduled >= config.maxPages) return;
    scheduled += 1;
    pending.push(limit(() => visit(url)));
  };

  const visit = async (url) => {
    if (config.respectRobots) {
      const robots = await robotsFor(
        url.origin,
        robotsCache,
        config.requestTimeoutMs,
      );
      if (robots && robots.isDisallowed(url.toString(), USER_AGENT)) {
        report.skippedByRobots += 1;
        log(config.quiet, `Skipping ${url} (disallowed by robots.txt)`);
        return;
      }
    }

    let html;
    try {
      const response = await fetch(url, {
        signal: AbortSignal.timeout(config.requestTimeoutMs),
        headers: { 'user-agent': USER_AGENT },
        redirect: 'follow',
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const contentType = response.headers.get('content-type') || '';
      html = contentType.includes('html') ? await response.text() : '';
    } catch (error) {
      report.pagesFailed += 1;
      log(config.quiet, `Failed to crawl ${url}: ${error.message}`);
      return;
    }

    report.pagesCrawled += 1;
    output.write(`${url}\n`);
    log(config.quiet, `Crawl #${report.pagesCrawled}: ${url}`);

    for (const link of extractLinks(html, url)) {
      report.linksDiscovered += 1;
      const key = normalizeForDedup(link);
      if (!visited.has(key)) {
        visited.add(key);
        enqueue(link);
      }
    }
  };

  enqueue(seed);
  while (pending.length > 0) {
    const batch = pending;
    pending = [];
    await Promise.all(batch);
  }

  output.end();
  await once(output, 'close');
  return report;
}

module.exports = {
  USER_AGENT,
  configFromEnv,
  crawl,
  extractLinks,
  normalizeForDedup,
  shouldCrawl,
};

if (require.main === module) {
  const config = configFromEnv();
  console.log(`Crawling from seed ${config.seedLink} ...`);
  crawl(config)
    .then((report) => {
      console.log(
        `Done: ${report.pagesCrawled} pages crawled, ${report.pagesFailed} failed, ` +
          `${report.linksDiscovered} links discovered, ${report.skippedByRobots} skipped ` +
          `by robots.txt (output: ${config.outputFilePath})`,
      );
    })
    .catch((error) => {
      console.error('Crawl failed:', error);
      process.exitCode = 1;
    });
}
