//! Login protection, request-origin checks and rate limits.
use crate::App;
use axum::{
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

/// Fingerprint of "user:password" kept in memory instead of comparing plain strings.
pub fn credential_hash(user: &str, password: &str) -> [u8; 32] {
    Sha256::digest(format!("{user}:{password}").as_bytes()).into()
}

/// Constant-time check: both sides are fixed-length fingerprints, so neither the length
/// nor the matching prefix of a guess can be learned from timing.
pub fn credentials_match(expected: &[u8; 32], supplied: &str) -> bool {
    let got = Sha256::digest(supplied.as_bytes());
    got.as_slice().ct_eq(expected.as_slice()).into()
}

#[derive(Default)]
struct Inner {
    fails: Vec<Instant>,
    locked_until: Option<Instant>,
    strikes: u32,
    buckets: HashMap<&'static str, Vec<Instant>>,
}

/// Failed-login lockout and per-route rate limits (one owner, so one shared counter).
#[derive(Default)]
pub struct Guard {
    inner: Mutex<Inner>,
}

pub const MAX_FAILS: usize = 5;
const FAIL_WINDOW: Duration = Duration::from_secs(300);
const BASE_LOCK: Duration = Duration::from_secs(30);
const MAX_LOCK: Duration = Duration::from_secs(900);

impl Guard {
    /// Seconds left if logins are currently locked.
    pub fn locked_for(&self) -> Option<u64> {
        let g = self.inner.lock().ok()?;
        let until = g.locked_until?;
        let now = Instant::now();
        (until > now).then(|| (until - now).as_secs() + 1)
    }

    pub fn record_fail(&self) {
        let Ok(mut g) = self.inner.lock() else { return };
        let now = Instant::now();
        g.fails.retain(|t| now.duration_since(*t) < FAIL_WINDOW);
        g.fails.push(now);
        if g.fails.len() >= MAX_FAILS {
            let wait = BASE_LOCK
                .saturating_mul(1u32 << g.strikes.min(5))
                .min(MAX_LOCK);
            g.locked_until = Some(now + wait);
            g.strikes += 1;
            g.fails.clear();
        }
    }

    pub fn record_ok(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.fails.clear();
            g.strikes = 0;
            g.locked_until = None;
        }
    }

    /// Sliding-window limit: at most `max` calls per `window` for this bucket.
    pub fn allow(&self, bucket: &'static str, max: usize, window: Duration) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let now = Instant::now();
        let hits = g.buckets.entry(bucket).or_default();
        hits.retain(|t| now.duration_since(*t) < window);
        if hits.len() >= max {
            return false;
        }
        hits.push(now);
        true
    }
}

// ---------------------------------------------------------------------------
// Host / Origin checks (DNS-rebinding and cross-site request protection)
// ---------------------------------------------------------------------------

/// The host part of a Host header or an Origin authority ("localhost:3010" -> "localhost").
fn host_only(authority: &str) -> String {
    let a = authority.trim().to_ascii_lowercase();
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_owned(); // [::1]:3010
    }
    a.split(':').next().unwrap_or("").to_owned()
}

fn extra_hosts() -> Vec<String> {
    std::env::var("CRAWLBOARD_ALLOWED_HOSTS")
        .unwrap_or_default()
        .split(',')
        .map(host_only)
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn host_allowed(authority: &str, extra: &[String]) -> bool {
    let h = host_only(authority);
    matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1") || extra.contains(&h)
}

/// For state-changing requests: the page that sent it must be Crawlboard itself.
pub fn origin_ok(
    method: &Method,
    origin: Option<&str>,
    host: &str,
    sec_fetch_site: Option<&str>,
) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    if let Some(o) = origin {
        let authority = o.split_once("://").map(|(_, a)| a).unwrap_or("");
        return !authority.is_empty()
            && !authority.contains('/')
            && authority.eq_ignore_ascii_case(host.trim());
    }
    match sec_fetch_site {
        Some(s) => matches!(s, "same-origin" | "none"),
        None => true, // not a browser (curl, scripts): the login still applies
    }
}

fn plain(status: StatusCode, msg: &'static str) -> Response {
    (status, msg).into_response()
}

pub async fn host_guard(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !host_allowed(host, &extra_hosts()) {
        return plain(
            StatusCode::MISDIRECTED_REQUEST,
            "Unexpected host name. Open Crawlboard at http://localhost:3010",
        );
    }
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|h| h.to_str().ok());
    let sfs = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|h| h.to_str().ok());
    if !origin_ok(req.method(), origin, host, sfs) {
        return plain(
            StatusCode::FORBIDDEN,
            "Blocked: this request did not come from the Crawlboard page.",
        );
    }
    next.run(req).await
}

/// Route-specific limits for calls that cost quota or open outside connections.
pub async fn route_limits(State(app): State<App>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let rule: Option<(&'static str, usize)> = if path.starts_with("/api/gemini") {
        Some(("gemini", 12))
    } else if path == "/api/jobs/from-link" {
        Some(("from-link", 20))
    } else if path == "/api/jobs/manual" {
        Some(("manual-job", 10))
    } else if path == "/api/run" {
        Some(("run", 6))
    } else if path.contains("/kit/") || path.contains("/followup/") {
        Some(("kit", 30))
    } else if path == "/api/companies/test" {
        Some(("company-test", 6))
    } else if path.starts_with("/api/ai/test")
        || path.ends_with("/check-source")
        || path.ends_with("/check-application")
    {
        Some(("manual-check", 6))
    } else {
        None
    };
    if let Some((bucket, max)) = rule
        && req.method() != Method::GET
        && !app.guard.allow(bucket, max, Duration::from_secs(60))
    {
        let mut res = plain(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Wait a minute and try again.",
        );
        res.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return res;
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_compare() {
        let h = credential_hash("ahmed", "s3cret pass");
        assert!(credentials_match(&h, "ahmed:s3cret pass"));
        assert!(!credentials_match(&h, "ahmed:s3cret pas"));
        assert!(!credentials_match(&h, "ahmed:s3cret pass "));
        assert!(!credentials_match(&h, ""));
        assert!(!credentials_match(&h, "AHMED:s3cret pass"));
    }

    #[test]
    fn lockout_after_five_failures_then_clears() {
        let g = Guard::default();
        for _ in 0..MAX_FAILS - 1 {
            g.record_fail();
            assert!(g.locked_for().is_none());
        }
        g.record_fail();
        let wait = g.locked_for().expect("locked");
        assert!((29..=31).contains(&wait), "{wait}");
        g.record_ok();
        assert!(g.locked_for().is_none());
    }

    #[test]
    fn lock_grows_and_is_capped() {
        let g = Guard::default();
        let mut last = 0;
        for round in 0..8 {
            for _ in 0..MAX_FAILS {
                g.record_fail();
            }
            let w = g.locked_for().unwrap();
            assert!(w >= last || w == 900 || round == 0, "{w} < {last}");
            assert!(w <= 901);
            last = w;
        }
        assert!(last >= 899);
    }

    #[test]
    fn sliding_window_limit() {
        let g = Guard::default();
        for _ in 0..3 {
            assert!(g.allow("t", 3, Duration::from_secs(60)));
        }
        assert!(!g.allow("t", 3, Duration::from_secs(60)));
        assert!(g.allow("other", 3, Duration::from_secs(60)));
    }

    #[test]
    fn host_rules() {
        let none: Vec<String> = vec![];
        assert!(host_allowed("localhost:3010", &none));
        assert!(host_allowed("127.0.0.1:3010", &none));
        assert!(host_allowed("[::1]:3010", &none));
        assert!(host_allowed("LOCALHOST", &none));
        assert!(!host_allowed("evil.example:3010", &none));
        assert!(!host_allowed("localhost.evil.example", &none));
        assert!(!host_allowed("127.0.0.1.evil.example", &none));
        assert!(!host_allowed("", &none));
        assert!(host_allowed("my-pc:3010", &["my-pc".to_string()]));
    }

    #[test]
    fn origin_rules() {
        let post = Method::POST;
        assert!(origin_ok(
            &Method::GET,
            Some("http://evil.example"),
            "localhost:3010",
            None
        ));
        assert!(origin_ok(
            &post,
            Some("http://localhost:3010"),
            "localhost:3010",
            None
        ));
        assert!(!origin_ok(
            &post,
            Some("http://evil.example"),
            "localhost:3010",
            None
        ));
        assert!(!origin_ok(
            &post,
            Some("http://localhost:3011"),
            "localhost:3010",
            None
        ));
        assert!(!origin_ok(&post, Some("null"), "localhost:3010", None));
        assert!(!origin_ok(
            &post,
            Some("http://localhost:3010/x"),
            "localhost:3010",
            None
        ));
        assert!(!origin_ok(
            &post,
            None,
            "localhost:3010",
            Some("cross-site")
        ));
        assert!(!origin_ok(&post, None, "localhost:3010", Some("same-site")));
        assert!(origin_ok(
            &post,
            None,
            "localhost:3010",
            Some("same-origin")
        ));
        assert!(origin_ok(&Method::DELETE, None, "localhost:3010", None));
    }
}
