use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
mod clock;
mod gemini;
mod secret;
mod security;
use regex::Regex;
use reqwest::Client;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};
use rust_embed::RustEmbed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, OpenOptions},
    io::Write,
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::Duration as StdDuration,
};
use tokio::time::timeout;
use url::Url;
use uuid::Uuid;

const VERSION_NAME: &str = "Privacy & Reliability";

#[derive(RustEmbed)]
#[folder = "public/"]
struct Assets;

#[derive(Clone)]
struct App {
    db: Arc<Mutex<Connection>>,
    http: Client,
    user: String,
    password: String,
    cred_hash: [u8; 32],
    guard: Arc<security::Guard>,
    data_dir: PathBuf,
    db_path: PathBuf,
    run: Arc<Mutex<RunState>>,
    version: &'static str,
    max_age_days: i64,
    ai_top_n: usize,
    gemini_model: String,
    /// Lets the person stop a running search (the sender cancels the pipeline).
    cancel: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunState {
    running: bool,
    stage: String,
    message: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    error: Option<String>,
    counts: HashMap<String, usize>,
    needs_you: Option<String>,
    /// How the AI step ended: ok | partial | stopped | skipped (drives the progress colours).
    ai_state: Option<String>,
    ai_note: Option<String>,
    /// True when the person pressed Stop.
    stopped: bool,
}

impl Default for RunState {
    fn default() -> Self {
        Self {
            running: false,
            stage: "idle".into(),
            message: "Idle".into(),
            started_at: None,
            finished_at: None,
            error: None,
            counts: HashMap::new(),
            needs_you: None,
            ai_state: None,
            stopped: false,
            ai_note: None,
        }
    }
}

type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

fn db<T>(app: &App, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> ApiResult<T> {
    let guard = app.db.lock().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database lock poisoned".into(),
        )
    })?;
    f(&guard).map_err(|e| {
        eprintln!("database error: {e}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database operation failed".into(),
        )
    })
}

fn outbound_start(
    app: &App,
    service: &str,
    task: &str,
    cv_included: bool,
    estimated_tokens: usize,
) -> Result<i64, String> {
    let conn = app
        .db
        .lock()
        .map_err(|_| "Could not record outbound activity: database lock poisoned.".to_owned())?;
    conn.execute(
        "INSERT INTO outbound_calls(ts,service,task,cv_included,estimated_tokens,result) VALUES(?1,?2,?3,?4,?5,'pending')",
        params![now_iso(), service, task, cv_included as i64, estimated_tokens as i64],
    )
    .map_err(|error| {
        eprintln!("outbound audit write failed: {error}");
        "Could not record outbound activity.".to_owned()
    })?;
    Ok(conn.last_insert_rowid())
}

fn outbound_finish(app: &App, id: i64, result: &str) -> Result<(), String> {
    let conn = app
        .db
        .lock()
        .map_err(|_| "Could not update outbound activity: database lock poisoned.".to_owned())?;
    conn.execute(
        "UPDATE outbound_calls SET result=?1 WHERE id=?2",
        params![result, id],
    )
    .map_err(|error| {
        eprintln!("outbound audit update failed: {error}");
        "Could not update outbound activity.".to_owned()
    })?;
    Ok(())
}

fn gemini_outbound_start(
    app: &App,
    task: &str,
    cv_included: bool,
    estimated_tokens: usize,
) -> Result<i64, String> {
    let conn = app
        .db
        .lock()
        .map_err(|_| "Could not check the Gemini usage cap: database lock poisoned.".to_owned())?;
    let (used, cap) = gemini_usage_values(&conn)
        .map_err(|error| format!("Could not check the Gemini usage cap: {error}"))?;
    if cap > 0 && used.saturating_add(estimated_tokens as i64) > cap {
        return Err(format!(
            "The local Gemini estimate would exceed your monthly safety cap ({used} used, {cap} cap). Raise the cap in Settings or wait for the next month."
        ));
    }
    conn.execute(
        "INSERT INTO outbound_calls(ts,service,task,cv_included,estimated_tokens,result) VALUES(?1,'Gemini',?2,?3,?4,'pending')",
        params![now_iso(), task, cv_included as i64, estimated_tokens as i64],
    )
    .map_err(|error| {
        eprintln!("outbound audit write failed: {error}");
        "Could not record outbound activity.".to_owned()
    })?;
    Ok(conn.last_insert_rowid())
}

fn estimated_tokens(prompt: &str) -> usize {
    prompt.chars().count().saturating_add(3) / 4
}

fn setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    let raw: Option<String> = conn
        .query_row("SELECT v FROM settings WHERE k=?1", [key], |r| r.get(0))
        .optional()?;
    if secret::SECRET_KEYS.contains(&key)
        && let Some(v) = raw
    {
        return Ok(match secret::decrypt(&v) {
            Some(plain) => Some(plain),
            None => {
                secret::mark_unreadable(key);
                None
            }
        });
    }
    Ok(raw)
}

fn setting_enabled(value: Option<String>) -> bool {
    value.is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    let stored = if secret::SECRET_KEYS.contains(&key) && !value.is_empty() {
        secret::encrypt(value).map_err(|e| {
            rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(e)))
        })?
    } else {
        value.to_owned()
    };
    conn.execute(
        "INSERT INTO settings(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![key, stored],
    )?;
    secret::clear_unreadable(key);
    Ok(())
}

/// Re-save any secret that an older version stored as plain text, then wipe the old copy.
fn migrate_secrets(conn: &Connection) -> rusqlite::Result<usize> {
    let mut changed = 0;
    for key in secret::SECRET_KEYS {
        let raw: Option<String> = conn
            .query_row("SELECT v FROM settings WHERE k=?1", [key], |r| r.get(0))
            .optional()?;
        if let Some(v) = raw.filter(|v| !v.is_empty() && !secret::is_encrypted(v)) {
            set_setting(conn, key, &v)?;
            changed += 1;
        }
    }
    if changed > 0 {
        // Make sure no readable copy stays behind in the write-ahead log or free pages.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
    }
    Ok(changed)
}

fn setting_json<T: for<'de> Deserialize<'de>>(conn: &Connection, key: &str, fallback: T) -> T {
    setting(conn, key)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(fallback)
}

fn has_ai_provider_key(conn: &Connection) -> rusqlite::Result<bool> {
    for (setting_key, env_key) in [
        ("gemini_key", "GEMINI_API_KEY"),
        ("openrouter_key", "OPENROUTER_API_KEY"),
        ("nvidia_key", "NVIDIA_API_KEY"),
    ] {
        if setting(conn, setting_key)?.is_some_and(|key| !key.trim().is_empty())
            || env::var(env_key).is_ok_and(|key| !key.trim().is_empty())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn now_iso() -> String {
    clock::now_iso()
}

#[derive(Deserialize)]
struct TargetEmployerData {
    lists: Vec<TargetEmployerList>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TargetEmployerList {
    label: String,
    location_hints: Vec<String>,
    entries: Vec<TargetEmployerEntry>,
}

#[derive(Deserialize)]
struct TargetEmployerEntry {
    name: String,
    #[serde(default)]
    aliases: Vec<String>,
}

fn target_employer_data() -> &'static TargetEmployerData {
    static DATA: OnceLock<TargetEmployerData> = OnceLock::new();
    DATA.get_or_init(|| {
        serde_json::from_str(include_str!("data/target-employers.json"))
            .expect("embedded target-employer data must be valid JSON")
    })
}

fn employer_tokens(value: &str) -> Vec<String> {
    const NOISE: &[&str] = &[
        "inc",
        "ltd",
        "limited",
        "corp",
        "corporation",
        "ulc",
        "lp",
        "co",
        "company",
        "the",
        "of",
        "and",
        "oa",
        "ao",
        "a",
        "o",
    ];
    value
        .to_lowercase()
        .replace('&', " and ")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '+' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .filter(|word| !NOISE.contains(word))
        .map(str::to_owned)
        .collect()
}

fn contains_tokens(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|candidate| candidate == needle)
}

fn match_target_employer(employer: &str, location: &str) -> Option<String> {
    let job_tokens = employer_tokens(employer);
    if job_tokens.is_empty() {
        return None;
    }
    let location = location.to_lowercase();
    target_employer_data().lists.iter().find_map(|list| {
        if location.trim().is_empty()
            || !list
                .location_hints
                .iter()
                .any(|hint| location.contains(hint))
        {
            return None;
        }
        list.entries
            .iter()
            .any(|entry| {
                std::iter::once(&entry.name)
                    .chain(entry.aliases.iter())
                    .any(|name| contains_tokens(&job_tokens, &employer_tokens(name)))
            })
            .then(|| list.label.clone())
    })
}

#[cfg(unix)]
fn restrict_permissions(path: &FsPath) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!(
                "WARNING: could not restrict permissions on {}. Protect this data directory with host filesystem permissions.",
                path.display()
            );
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn init_db(path: &FsPath) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; PRAGMA busy_timeout=5000;")?;
    conn.execute_batch(r#"
      CREATE TABLE IF NOT EXISTS settings (k TEXT PRIMARY KEY, v TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS companies (
        id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL,
        ats TEXT NOT NULL CHECK(ats IN ('greenhouse','lever','ashby')), token TEXT NOT NULL,
        country TEXT NOT NULL DEFAULT '', active INTEGER NOT NULL DEFAULT 1,
        last_status TEXT NOT NULL DEFAULT 'untested', last_checked TEXT,
        failure_count INTEGER NOT NULL DEFAULT 0, UNIQUE(ats,token)
      );
      CREATE TABLE IF NOT EXISTS jobs (
        id TEXT PRIMARY KEY, source TEXT NOT NULL, title TEXT NOT NULL, employer TEXT NOT NULL,
        location TEXT NOT NULL DEFAULT '', country TEXT NOT NULL DEFAULT '', remote INTEGER NOT NULL DEFAULT 0,
        url TEXT NOT NULL, apply_url TEXT NOT NULL DEFAULT '', description TEXT NOT NULL DEFAULT '',
        salary_min REAL, salary_max REAL, currency TEXT NOT NULL DEFAULT '', posted_at TEXT,
        found_at TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'new', validation_status TEXT,
        validation_reasons TEXT, ghost_risk TEXT, ghost_reasons TEXT, scam_flag INTEGER NOT NULL DEFAULT 0,
        sponsorship TEXT, target_list TEXT, prescore REAL, breakdown TEXT, ai_reason TEXT,
        final_score REAL, applied_at TEXT, followups_done INTEGER NOT NULL DEFAULT 0,
        region TEXT, verdict TEXT, verdict_reasons TEXT, shared_by TEXT, shared_note TEXT,
        last_run_id INTEGER, history_override INTEGER NOT NULL DEFAULT 0,
        report_type TEXT, report_note TEXT, reported_at TEXT,
        last_link_checked_at TEXT, link_check_type TEXT, link_check_status TEXT,
        link_check_message TEXT
      );
      CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
      CREATE INDEX IF NOT EXISTS idx_jobs_score ON jobs(final_score);
      CREATE TABLE IF NOT EXISTS documents (
        job_id TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, created_at TEXT NOT NULL,
        PRIMARY KEY(job_id,kind)
      );
      CREATE TABLE IF NOT EXISTS events (
        id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, type TEXT NOT NULL,
        job_id TEXT, detail TEXT NOT NULL DEFAULT '{}'
      );
      CREATE TABLE IF NOT EXISTS reminders (
        job_id TEXT NOT NULL, n INTEGER NOT NULL, due TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(job_id,n)
      );
      CREATE TABLE IF NOT EXISTS friends (
        id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, email TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL
      );
      CREATE TABLE IF NOT EXISTS runs (
        id INTEGER PRIMARY KEY AUTOINCREMENT, started TEXT NOT NULL, finished TEXT,
        status TEXT NOT NULL, stats TEXT NOT NULL DEFAULT '{}'
      );
      CREATE TABLE IF NOT EXISTS outbound_calls (
        id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, service TEXT NOT NULL,
        task TEXT NOT NULL, cv_included INTEGER NOT NULL DEFAULT 0,
        estimated_tokens INTEGER NOT NULL DEFAULT 0, result TEXT NOT NULL DEFAULT 'pending'
      );
      CREATE INDEX IF NOT EXISTS idx_outbound_calls_ts ON outbound_calls(ts);
    "#)?;
    for (column, declaration) in [
        ("region", "TEXT"),
        ("verdict", "TEXT"),
        ("verdict_reasons", "TEXT"),
        ("shared_by", "TEXT"),
        ("shared_note", "TEXT"),
        ("last_run_id", "INTEGER"),
        ("history_override", "INTEGER NOT NULL DEFAULT 0"),
        ("report_type", "TEXT"),
        ("report_note", "TEXT"),
        ("reported_at", "TEXT"),
        ("last_link_checked_at", "TEXT"),
        ("link_check_type", "TEXT"),
        ("link_check_status", "TEXT"),
        ("link_check_message", "TEXT"),
    ] {
        ensure_column(&conn, "jobs", column, declaration)?;
    }
    ensure_column(
        &conn,
        "companies",
        "failure_count",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    conn.execute(
        "UPDATE jobs SET apply_url='' WHERE (source IN ('wwr','remotive') OR source LIKE 'adzuna:%') AND apply_url<>''",
        [],
    )?;
    conn.execute(
        "UPDATE jobs SET validation_status='unverified',validation_reasons='[\"Third-party listing; employer application link not verified\"]' WHERE (source IN ('wwr','remotive') OR source LIKE 'adzuna:%') AND validation_status='verified'",
        [],
    )?;
    Ok(conn)
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> rusqlite::Result<()> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|existing| existing == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {declaration}"),
            [],
        )?;
    }
    Ok(())
}

async fn security_headers(req: axum::extract::Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    h.insert(
        "permissions-policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    h.insert("content-security-policy", HeaderValue::from_static("default-src 'self'; connect-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"));
    res
}

async fn auth(State(app): State<App>, req: axum::extract::Request, next: Next) -> Response {
    if app.user.is_empty() || app.password.is_empty() {
        return next.run(req).await;
    }
    if let Some(wait) = app.guard.locked_for() {
        let mut res = (
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many wrong passwords. Locked for {wait} seconds."),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
            res.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return res;
    }
    let supplied = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Basic "))
        .and_then(base64_decode)
        .and_then(|s| String::from_utf8(s).ok());
    let valid = supplied
        .as_deref()
        .is_some_and(|s| security::credentials_match(&app.cred_hash, s));
    if valid {
        app.guard.record_ok();
        return next.run(req).await;
    }
    // A request with no credentials at all is just the browser asking for the login box.
    if supplied.is_some() {
        app.guard.record_fail();
    }
    let mut res = (StatusCode::UNAUTHORIZED, "Authentication required").into_response();
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Crawlboard\", charset=\"UTF-8\""),
    );
    res
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' {
            break;
        }
        let v = T.iter().position(|&b| b == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

async fn static_asset(uri: Uri) -> Response {
    let name = uri.path().trim_start_matches('/');
    let name = if name.is_empty() { "index.html" } else { name };
    match Assets::get(name) {
        Some(file) => {
            let mime = mime_guess::from_path(name)
                .first_or_octet_stream()
                .to_string();
            let mut res = Response::new(Body::from(file.data.into_owned()));
            *res.status_mut() = StatusCode::OK;
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(&mime)
                    .unwrap_or(HeaderValue::from_static("application/octet-stream")),
            );
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=300"),
            );
            res
        }
        None => (StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if FsPath::new(".env").exists() {
        dotenvy::dotenv()?;
    }
    let data_dir = PathBuf::from(env::var("DATA_DIR").unwrap_or_else(|_| "data".into()));
    std::fs::create_dir_all(&data_dir)?;
    let logs_dir = data_dir.join("logs");
    std::fs::create_dir_all(&logs_dir)?;
    #[cfg(unix)]
    {
        restrict_permissions(&data_dir)?;
        restrict_permissions(&logs_dir)?;
    }
    let current_db = data_dir.join("crawlboard.db");
    let legacy_db = data_dir.join("flexiops.db");
    let db_path = if current_db.exists() || !legacy_db.exists() {
        current_db
    } else {
        legacy_db
    };
    match secret::init(&data_dir) {
        Ok(secret::Source::Env) => println!("Secret storage: master key from CRAWLBOARD_SECRET"),
        Ok(secret::Source::File(p)) => println!("Secret storage: master key file {}", p.display()),
        Err(e) => return Err(format!("Cannot start secret storage: {e}").into()),
    }
    let conn = init_db(&db_path)?;
    match migrate_secrets(&conn) {
        Ok(0) => {}
        Ok(n) => println!("Encrypted {n} saved key(s) that older versions stored as plain text."),
        Err(e) => return Err(format!("Could not encrypt saved keys: {e}").into()),
    }
    let user = env::var("CRAWLBOARD_USER")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let password = env::var("CRAWLBOARD_PASSWORD").unwrap_or_default();
    let app = App {
        cred_hash: security::credential_hash(&user, &password),
        guard: Arc::new(security::Guard::default()),
        db: Arc::new(Mutex::new(conn)),
        http: Client::builder()
            .user_agent(concat!("Crawlboard/", env!("CARGO_PKG_VERSION")))
            .timeout(StdDuration::from_secs(25))
            .build()?,
        user,
        password,
        data_dir,
        db_path: db_path.clone(),
        run: Arc::new(Mutex::new(RunState::default())),
        cancel: Arc::new(Mutex::new(None)),
        version: env!("CARGO_PKG_VERSION"),
        max_age_days: env::var("CRAWLBOARD_MAX_AGE_DAYS")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(30),
        ai_top_n: env::var("CRAWLBOARD_AI_TOP_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(100),
        gemini_model: env::var("GEMINI_MODEL")
            .unwrap_or_default()
            .trim()
            .to_owned(),
    };
    if app.user.is_empty() || app.password.is_empty() {
        eprintln!(
            "WARNING: CRAWLBOARD_USER / CRAWLBOARD_PASSWORD are empty. Login is disabled; set both before exposing Crawlboard beyond localhost."
        );
    }
    let scheduler = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(StdDuration::from_secs(60));
        loop {
            tick.tick().await;
            let enabled = db(&scheduler, |c| {
                Ok(setting(c, "daily_enabled")?.as_deref() == Some("1"))
            })
            .unwrap_or(false);
            if !enabled {
                continue;
            }
            let day = clock::today();
            let target = db(&scheduler, |c| {
                Ok(setting(c, "daily_time")?.unwrap_or_else(|| "07:00".into()))
            })
            .unwrap_or_else(|_| "07:00".into());
            let time = clock::hhmm();
            let last = db(&scheduler, |c| {
                Ok(setting(c, "daily_last")?.unwrap_or_default())
            })
            .unwrap_or_default();
            if last == day || time < target {
                continue;
            }
            if begin_run(&scheduler).await.is_ok() {
                let _ = db(&scheduler, |c| set_setting(c, "daily_last", &day));
            }
        }
    });
    let router = routes()
        .layer(DefaultBodyLimit::max(1_048_576))
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn_with_state(
            app.clone(),
            security::route_limits,
        ))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .layer(middleware::from_fn(security::host_guard))
        .with_state(app);
    let bind = env::var("CRAWLBOARD_INTERNAL_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let port = env::var("PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3010);
    let addr: SocketAddr = format!("{bind}:{port}").parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("Crawlboard is running on {addr}");
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn routes() -> Router<App> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/run", post(start_run))
        .route("/api/run/stop", post(stop_run))
        .route("/api/schedule", get(get_schedule).put(put_schedule))
        .route("/api/profile", get(get_profile).put(put_profile))
        .route("/api/verdicts/recompute", post(recompute_verdicts))
        .route("/api/regions", get(get_regions).put(put_regions))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route(
            "/api/backup",
            get(export_backup)
                .put(import_backup)
                .layer(DefaultBodyLimit::max(20 * 1024 * 1024)),
        )
        .route("/api/data/health", get(data_health))
        .route("/api/data", delete(wipe_data))
        .route("/api/privacy/outbound", get(outbound_history))
        .route("/api/usage", get(ai_usage))
        .route(
            "/api/ai/test",
            post(gemini_test).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/ai/test/{provider}",
            post(ai_provider_test).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/api/gemini/models", get(gemini_models))
        .route(
            "/api/gemini/test",
            post(gemini_test).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/gemini/check-all",
            post(gemini_check_all).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/api/places", get(get_places).put(put_places))
        .route("/api/companies", get(companies).post(add_companies))
        .route("/api/companies/seed", post(seed_companies))
        .route(
            "/api/companies/test",
            post(test_companies).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/api/companies/{id}", delete(delete_company))
        .route("/api/companies/{id}/toggle", post(toggle_company))
        .route("/api/jobs", get(jobs))
        .route("/api/history", get(history_jobs))
        .route(
            "/api/jobs/manual",
            post(add_manual).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route(
            "/api/jobs/from-link",
            post(add_from_link).layer(DefaultBodyLimit::max(128 * 1024)),
        )
        .route("/api/jobs/{id}", get(job_detail))
        .route(
            "/api/jobs/{id}/check-source",
            post(check_source_listing).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route(
            "/api/jobs/{id}/check-application",
            post(check_application_target).layer(DefaultBodyLimit::max(32 * 1024)),
        )
        .route("/api/jobs/{id}/report", post(report_job_issue))
        .route("/api/jobs/{id}/status", post(job_status))
        .route("/api/jobs/{id}/bring-back", post(bring_back_job))
        .route("/api/jobs/{id}/share-draft", post(share_draft))
        .route("/api/jobs/{id}/kit/{kind}", post(job_kit))
        .route("/api/jobs/{id}/followup/{n}", post(followup))
        .route("/api/jobs/{id}/reminder/{n}/done", post(reminder_done))
        .route("/api/friends", get(friends).post(add_friend))
        .route("/api/friends/{id}", delete(delete_friend))
        .route("/api/events", get(events))
        .route("/api/cleanup/preview", get(cleanup_preview))
        .route("/api/cleanup", post(cleanup))
        .route("/api/export/jobs.csv", get(export_jobs))
        .route("/api/export/events.csv", get(export_events))
        .route("/print/cv/{id}", get(print_cv))
        .fallback(static_asset)
}

fn event(conn: &Connection, typ: &str, job: Option<&str>, detail: Value) {
    let _ = conn.execute(
        "INSERT INTO events(ts,type,job_id,detail) VALUES(?1,?2,?3,?4)",
        params![now_iso(), typ, job, detail.to_string()],
    );
}

async fn status(State(app): State<App>) -> ApiResult<Json<Value>> {
    let counts = db(&app, |c| {
        let mut st = c.prepare("SELECT status,COUNT(*) FROM jobs GROUP BY status")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut m = serde_json::Map::new();
        for r in rows {
            let (k, v) = r?;
            m.insert(k, json!(v));
        }
        Ok(Value::Object(m))
    })?;
    let verdicts = db(&app, |c| {
        let mut st=c.prepare("SELECT verdict,COUNT(*) FROM jobs WHERE status IN ('new','shortlisted') AND verdict IS NOT NULL GROUP BY verdict")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut m = serde_json::Map::new();
        for r in rows {
            let (k, v) = r?;
            m.insert(k, json!(v));
        }
        Ok(Value::Object(m))
    })?;
    let (regions, has_key, has_profile, companies, reminders) = db(&app, |c| {
        let regions: Vec<String> = setting_json(c, "regions", vec![]);
        let has_key = has_ai_provider_key(c)?;
        let profile: Value = setting_json(c, "profile", json!({}));
        let has_profile = !profile
            .get("cvText")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .is_empty();
        let companies: i64 =
            c.query_row("SELECT COUNT(*) FROM companies WHERE active=1", [], |r| {
                r.get(0)
            })?;
        let mut st=c.prepare("SELECT r.job_id,r.n,r.due,j.employer,j.title FROM reminders r JOIN jobs j ON j.id=r.job_id WHERE r.done=0 AND r.due<=?1 ORDER BY r.due")?;
        let reminders=st.query_map([now_iso()],|r|Ok(json!({"job_id":r.get::<_,String>(0)?,"n":r.get::<_,i64>(1)?,"due":r.get::<_,String>(2)?,"employer":r.get::<_,String>(3)?,"title":r.get::<_,String>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((regions, has_key, has_profile, companies, reminders))
    })?;
    let run = app
        .run
        .lock()
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Run state lock poisoned".into(),
            )
        })?
        .clone();
    Ok(Json(
        json!({"run":run,"counts":counts,"verdicts":verdicts,"regions":regions,"reminders":reminders,"version":app.version,"versionName":VERSION_NAME,"hasKey":has_key,"hasProfile":has_profile,"companies":companies}),
    ))
}

async fn start_run(State(app): State<App>) -> ApiResult<impl IntoResponse> {
    begin_run(&app).await?;
    Ok(Json(json!({"ok":true})))
}
async fn begin_run(app: &App) -> ApiResult<()> {
    let mut state = app.run.lock().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Run state lock poisoned".into(),
        )
    })?;
    if state.running {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "A search is already running.".into(),
        ));
    }
    *state = RunState {
        running: true,
        stage: "scan".into(),
        message: "Starting".into(),
        started_at: Some(now_iso()),
        ..Default::default()
    };
    drop(state);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    if let Ok(mut c) = app.cancel.lock() {
        *c = Some(tx);
    }
    let ctx = app.clone();
    tokio::spawn(async move {
        // The search only gives up at a wait point, never in the middle of a database write.
        let stopped = tokio::select! {
            () = run_pipeline(ctx.clone()) => false,
            _ = rx => true,
        };
        if let Ok(mut c) = ctx.cancel.lock() {
            *c = None;
        }
        if stopped {
            if let Ok(c) = ctx.db.lock() {
                let _ = c.execute(
                    "UPDATE runs SET status='stopped',finished=?1 WHERE status='running'",
                    [now_iso()],
                );
            }
            log_jsonl(&ctx, "run_stopped", None, &json!({}));
        }
        if let Ok(mut r) = ctx.run.lock() {
            if stopped {
                r.stopped = true;
                r.stage = "done".into();
                r.message = "Stopped by you".into();
                r.error = None;
                r.needs_you = None;
            }
            r.running = false;
            r.finished_at.get_or_insert_with(now_iso);
        }
    });
    Ok(())
}

async fn stop_run(State(app): State<App>) -> ApiResult<Json<Value>> {
    let tx = app.cancel.lock().ok().and_then(|mut c| c.take());
    if tx.is_some_and(|tx| tx.send(()).is_ok()) {
        Ok(Json(json!({"ok":true})))
    } else {
        Err(ApiError(
            StatusCode::CONFLICT,
            "No search is running.".into(),
        ))
    }
}

async fn get_schedule(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| {
        Ok(
            json!({"enabled":setting(c,"daily_enabled")?.as_deref()==Some("1"),"time":setting(c,"daily_time")?.unwrap_or_else(||"07:00".into()),"lastRunDay":setting(c,"daily_last")?.unwrap_or_default()}),
        )
    })?))
}
#[derive(Deserialize)]
struct ScheduleIn {
    enabled: Option<bool>,
    time: Option<String>,
}
async fn put_schedule(State(app): State<App>, Json(b): Json<ScheduleIn>) -> ApiResult<Json<Value>> {
    let time = b
        .time
        .filter(|s| Regex::new(r"^\d{2}:\d{2}$").unwrap().is_match(s))
        .unwrap_or_else(|| "07:00".into());
    db(&app, |c| {
        set_setting(
            c,
            "daily_enabled",
            if b.enabled.unwrap_or(false) { "1" } else { "0" },
        )?;
        set_setting(c, "daily_time", &time)
    })?;
    Ok(Json(json!({"ok":true})))
}

const REGIONS: &[(&str, &str)] = &[
    ("canada", "Canada"),
    ("usa", "USA & Mexico"),
    ("uk_ireland", "UK & Ireland"),
    ("west_europe", "Western Europe"),
    ("south_europe", "Southern Europe"),
    ("north_east_europe", "Northern & Eastern Europe"),
    ("gcc", "GCC (UAE, Saudi, Qatar...)"),
    ("mena", "Middle East & N. Africa"),
    ("anz", "Australia & NZ"),
    ("worldwide", "Worldwide"),
];
fn empty_profile() -> Value {
    json!({"name":"","email":"","phone":"","linkedin":"","city":"","cvText":"",
      "targetTitles":["senior project manager","program manager","it project manager","technical project manager","delivery manager"],
      "excludeTitles":["intern","junior","associate","assistant","coordinator","director","product manager"],
      "locations":["canada","united arab emirates","dubai","australia"],"remoteOk":true,"minSalary":null,
      "noticePeriod":"","expectedSalary":"","workAuthorization":"","languages":"",
      "rules":{"languages":[],"office":"any","maxOfficeDays":3,"needsSponsorship":true,"rightToWorkIn":[],"skipClearance":true}})
}
fn profile(conn: &Connection) -> Value {
    let mut p = empty_profile();
    let v: Value = setting_json(conn, "profile", json!({}));
    if let (Some(a), Some(b)) = (p.as_object_mut(), v.as_object()) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    }
    p
}
fn current_profile(app: &App) -> ApiResult<Value> {
    let conn = db_conn(app)?;
    Ok(profile(&conn))
}
async fn get_profile(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| Ok(profile(c)))?))
}
fn strval(v: &Value, key: &str, max: usize) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .chars()
        .take(max)
        .collect()
}
fn string_list(v: &Value, key: &str, max_items: usize, max_len: usize) -> Vec<String> {
    let raw = if let Some(a) = v.get(key).and_then(Value::as_array) {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    } else {
        v.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .split([',', '\n'])
            .map(str::to_owned)
            .collect()
    };
    raw.into_iter()
        .map(|x| x.trim().chars().take(max_len).collect::<String>())
        .filter(|x| !x.is_empty())
        .take(max_items)
        .collect()
}
async fn put_profile(State(app): State<App>, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    let mut p = current_profile(&app)?;
    for (key, max) in [
        ("name", 200),
        ("email", 200),
        ("phone", 200),
        ("linkedin", 300),
        ("city", 200),
        ("cvText", 60000),
        ("noticePeriod", 200),
        ("expectedSalary", 200),
        ("workAuthorization", 500),
        ("languages", 500),
    ] {
        if b.get(key).is_some() {
            p[key] = json!(strval(&b, key, max));
        }
    }
    for key in ["targetTitles", "excludeTitles", "locations"] {
        if b.get(key).is_some() {
            p[key] = json!(string_list(&b, key, 100, 200));
        }
    }
    if b.get("remoteOk").is_some() {
        p["remoteOk"] = json!(b["remoteOk"] != false);
    }
    if b.get("minSalary").is_some() {
        p["minSalary"] = b
            .get("minSalary")
            .and_then(Value::as_f64)
            .filter(|x| *x > 0.0)
            .map(|x| json!(x))
            .unwrap_or(Value::Null);
    }
    if let Some(r) = b.get("rules").and_then(Value::as_object) {
        let current = p.get("rules").cloned().unwrap_or(json!({}));
        let mut rules = current.as_object().cloned().unwrap_or_default();
        if let Some(a) = r.get("languages").and_then(Value::as_array) {
            rules.insert(
                "languages".into(),
                json!(
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|x| x.to_lowercase())
                        .filter(|x| Regex::new(r"^[a-z]{3,20}$").unwrap().is_match(x))
                        .take(12)
                        .collect::<Vec<_>>()
                ),
            );
        }
        if let Some(o) = r
            .get("office")
            .and_then(Value::as_str)
            .filter(|x| ["any", "hybrid", "remote"].contains(x))
        {
            rules.insert("office".into(), json!(o));
        }
        if let Some(n) = r.get("maxOfficeDays").and_then(Value::as_i64) {
            rules.insert("maxOfficeDays".into(), json!(n.clamp(0, 5)));
        }
        for key in ["needsSponsorship", "skipClearance"] {
            if r.get(key).is_some() {
                rules.insert(key.into(), json!(r[key] != false));
            }
        }
        if let Some(a) = r.get("rightToWorkIn").and_then(Value::as_array) {
            rules.insert(
                "rightToWorkIn".into(),
                json!(
                    a.iter()
                        .filter_map(Value::as_str)
                        .filter(|s| REGIONS.iter().any(|(id, _)| id == s))
                        .take(10)
                        .collect::<Vec<_>>()
                ),
            );
        }
        p["rules"] = Value::Object(rules);
    }
    let rechecked = db(&app, |c| {
        set_setting(c, "profile", &p.to_string())?;
        let mut st=c.prepare("SELECT id,location,country,remote,description,validation_status,ghost_risk,scam_flag,sponsorship,target_list,salary_max FROM jobs WHERE status IN ('new','shortlisted','applied','interview','offer')")?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<f64>>(10)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, loc, country, remote, desc, validation, ghost, scam, sp, target, smax) in &rows {
            let level = verdict_level(
                &p,
                &format!("{loc} {country}"),
                *remote != 0,
                desc,
                validation.as_deref(),
                ghost.as_deref(),
                *scam != 0,
                sp.as_deref(),
                target.as_deref(),
                *smax,
            );
            c.execute(
                "UPDATE jobs SET verdict=?1,verdict_reasons=?2 WHERE id=?3",
                params![level.0, level.1, id],
            )?;
        }
        Ok(rows.len())
    })?;
    Ok(Json(json!({"ok":true,"rechecked":rechecked})))
}
fn db_conn(app: &App) -> ApiResult<std::sync::MutexGuard<'_, Connection>> {
    app.db.lock().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database lock poisoned".into(),
        )
    })
}
async fn recompute_verdicts(State(app): State<App>) -> ApiResult<Json<Value>> {
    let p = current_profile(&app)?;
    let n = db(&app, |c| {
        let mut s=c.prepare("SELECT id,location,country,remote,description,validation_status,ghost_risk,scam_flag,sponsorship,target_list,salary_max FROM jobs WHERE status IN ('new','shortlisted','applied','interview','offer')")?;
        let rows = s
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<f64>>(10)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, loc, country, remote, desc, val, ghost, scam, sp, target, smax) in &rows {
            let v = verdict_level(
                &p,
                &format!("{loc} {country}"),
                *remote != 0,
                desc,
                val.as_deref(),
                ghost.as_deref(),
                *scam != 0,
                sp.as_deref(),
                target.as_deref(),
                *smax,
            );
            c.execute(
                "UPDATE jobs SET verdict=?1,verdict_reasons=?2 WHERE id=?3",
                params![v.0, v.1, id],
            )?;
        }
        Ok(rows.len())
    })?;
    Ok(Json(json!({"rechecked":n})))
}
fn region_hits(text: &str) -> Vec<String> {
    let l = text.to_lowercase();
    let words: [(&str, &str); 10] = [
        (
            "canada",
            "canada|canadian|ontario|quebec|british columbia|alberta|manitoba|saskatchewan|nova scotia|new brunswick|newfoundland|prince edward island|toronto|vancouver|montreal|ottawa|calgary|edmonton|halifax|winnipeg|north america|americas",
        ),
        (
            "usa",
            "united states|usa|u\\.s\\.a?\\.?|us|america|american|new york|california|texas|florida|washington|illinois|colorado|massachusetts|seattle|austin|boston|chicago|san francisco|atlanta|denver|mexico|north america|americas",
        ),
        (
            "uk_ireland",
            "united kingdom|uk|england|scotland|wales|northern ireland|ireland|london|dublin|manchester|edinburgh|europe|european|emea",
        ),
        (
            "west_europe",
            "germany|france|netherlands|belgium|luxembourg|switzerland|austria|berlin|paris|amsterdam|munich|brussels|zurich|europe|european|emea|eu",
        ),
        (
            "south_europe",
            "spain|portugal|italy|greece|malta|cyprus|madrid|barcelona|lisbon|rome|milan|athens|europe|european|emea|eu",
        ),
        (
            "north_east_europe",
            "sweden|norway|denmark|finland|iceland|estonia|latvia|lithuania|poland|czechia|czech republic|slovakia|hungary|romania|bulgaria|croatia|serbia|ukraine|warsaw|prague|stockholm|copenhagen|oslo|helsinki|bucharest|europe|european|emea|eu",
        ),
        (
            "gcc",
            "uae|united arab emirates|dubai|abu dhabi|sharjah|saudi(?: arabia)?|riyadh|jeddah|qatar|doha|kuwait|bahrain|oman|muscat|gcc|mena|middle east|emea",
        ),
        (
            "mena",
            "egypt|cairo|jordan|amman|lebanon|beirut|morocco|casablanca|tunisia|algeria|iraq|turkey|türkiye|istanbul|israel|mena|middle east|north africa|emea",
        ),
        (
            "anz",
            "australia|australian|new zealand|sydney|melbourne|brisbane|perth|canberra|adelaide|auckland|wellington|apac|anz",
        ),
        (
            "worldwide",
            "worldwide|anywhere|global|globally|any location|work from anywhere|fully remote anywhere",
        ),
    ];
    words
        .iter()
        .filter(|&(_id, pat)| {
            Regex::new(&format!(r"(?i)\b(?:{pat})\b"))
                .unwrap()
                .is_match(&l)
        })
        .map(|(id, _pat)| (*id).to_string())
        .collect()
}
fn clean_regions(v: &Value) -> Vec<String> {
    let a = v.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for x in a {
        if let Some(s) = x.as_str()
            && REGIONS.iter().any(|(id, _)| id == &s)
            && !out.iter().any(|v| v == s)
        {
            out.push(s.to_string());
            if out.len() == 2 {
                break;
            }
        }
    }
    out
}
async fn get_regions(State(app): State<App>) -> ApiResult<Json<Value>> {
    let selected = db(&app, |c| {
        Ok(setting_json(c, "regions", Vec::<String>::new()))
    })?;
    Ok(Json(
        json!({"regions":REGIONS.iter().map(|(id,label)|json!({"id":id,"label":label})).collect::<Vec<_>>(),"selected":selected}),
    ))
}
async fn put_regions(State(app): State<App>, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    let selected = clean_regions(&b["selected"]);
    let promoted = db(&app, |c| {
        set_setting(c, "regions", &json!(selected).to_string())?;
        let mut s =
            c.prepare("SELECT id,location,country,remote FROM jobs WHERE status='other_region'")?;
        let rows = s
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let p = profile(c);
        let locations = p["locations"].as_array().cloned().unwrap_or_default();
        let mut n = 0;
        for (id, loc, country, remote) in rows {
            let text = format!("{loc} {country}");
            let matches = locations
                .iter()
                .filter_map(Value::as_str)
                .any(|x| text.to_lowercase().contains(&x.to_lowercase()))
                || region_hits(&text).iter().any(|x| selected.contains(x))
                || (remote != 0 && p["remoteOk"] != false && region_hits(&text).is_empty());
            if matches {
                n += c.execute(
                    "UPDATE jobs SET status='new',validation_status=NULL WHERE id=?1",
                    [id],
                )?;
            }
        }
        event(
            c,
            "regions_changed",
            None,
            json!({"selected":selected,"promoted":n}),
        );
        Ok(n)
    })?;
    Ok(Json(
        json!({"ok":true,"selected":selected,"promoted":promoted}),
    ))
}

async fn get_settings(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| {
        let key = setting(c, "gemini_key")?.unwrap_or_default();
        let adzuna = setting(c, "adzuna_app_id")?
            .unwrap_or_else(|| env::var("ADZUNA_APP_ID").unwrap_or_default());
        let saved = setting(c, "gemini_model")?.unwrap_or_default();
        let openrouter = setting(c, "openrouter_key")?.unwrap_or_default();
        let nvidia = setting(c, "nvidia_key")?.unwrap_or_default();
        let openrouter_model = setting(c, "openrouter_model")?.unwrap_or_default();
        let nvidia_model = setting(c, "nvidia_model")?.unwrap_or_default();
        let ai_fallback_enabled = setting_enabled(setting(c, "ai_fallback_enabled")?);
        let gemini_monthly_cap = setting(c, "gemini_monthly_cap")?
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(json!({
            "geminiKeySet":!key.trim().is_empty()||!env::var("GEMINI_API_KEY").unwrap_or_default().trim().is_empty(),
            "openrouterKeySet":!openrouter.trim().is_empty()||!env::var("OPENROUTER_API_KEY").unwrap_or_default().trim().is_empty(),
            "openrouterKeyStored":!openrouter.trim().is_empty(),
            "nvidiaKeySet":!nvidia.trim().is_empty()||!env::var("NVIDIA_API_KEY").unwrap_or_default().trim().is_empty(),
            "nvidiaKeyStored":!nvidia.trim().is_empty(),
            "adzunaSet":!adzuna.is_empty(),
            "model":if saved.trim().is_empty(){if app.gemini_model.is_empty(){"gemini-3.8-flash"}else{&app.gemini_model}}else{saved.trim()},
            "savedModel":saved.trim(),
            "openrouterModel":if openrouter_model.trim().is_empty(){"openai/gpt-4o-mini"}else{openrouter_model.trim()},
            "nvidiaModel":if nvidia_model.trim().is_empty(){"meta/llama-3.1-70b-instruct"}else{nvidia_model.trim()},
            "maxAgeDays":app.max_age_days,"aiTopN":app.ai_top_n,"feedsEnabled":setting_json(c,"feeds_enabled",true),
            "aiFallbackEnabled":ai_fallback_enabled,
            "geminiMonthlyCap":gemini_monthly_cap
        }))
    })?))
}
async fn put_settings(State(app): State<App>, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    if let Some(model) = b.get("model").and_then(Value::as_str) {
        let model = model.trim();
        if !model.is_empty()
            && (model.starts_with("AIza")
                || model.len() > 60
                || model.chars().any(char::is_whitespace)
                || !Regex::new(r"^[A-Za-z0-9._-]+$").unwrap().is_match(model))
        {
            return Err(ApiError(StatusCode::BAD_REQUEST,"The model box must hold a model name such as gemini-2.5-flash, or stay empty. If you pasted your API key there, paste it in the top box instead.".into()));
        }
    }
    for (input, provider) in [("openrouterModel", "OpenRouter"), ("nvidiaModel", "NVIDIA")] {
        if let Some(model) = b.get(input).and_then(Value::as_str).map(str::trim) {
            if !model.is_empty()
                && (model.len() > 120
                    || model.chars().any(char::is_whitespace)
                    || !Regex::new(r"^[A-Za-z0-9._/-]+$").unwrap().is_match(model))
            {
                return Err(ApiError(
                    StatusCode::BAD_REQUEST,
                    format!("The {provider} model name contains unsupported characters."),
                ));
            }
        }
    }
    if b.get("geminiMonthlyCap").is_some()
        && !b["geminiMonthlyCap"]
            .as_u64()
            .is_some_and(|cap| cap <= 1_000_000_000)
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Gemini monthly cap must be a whole number between 0 and 1,000,000,000.".into(),
        ));
    }
    db(&app, |c| {
        for (input, key, max) in [
            ("geminiKey", "gemini_key", 200),
            ("openrouterKey", "openrouter_key", 300),
            ("nvidiaKey", "nvidia_key", 300),
            ("adzunaAppId", "adzuna_app_id", 100),
            ("adzunaAppKey", "adzuna_app_key", 100),
        ] {
            if let Some(s) = b
                .get(input)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                set_setting(c, key, &s.chars().take(max).collect::<String>())?;
            }
        }
        for (input, key) in [
            ("clearOpenrouterKey", "openrouter_key"),
            ("clearNvidiaKey", "nvidia_key"),
        ] {
            if b.get(input).and_then(Value::as_bool) == Some(true) {
                set_setting(c, key, "")?;
            }
        }
        if let Some(v) = b.get("feedsEnabled").and_then(Value::as_bool) {
            set_setting(c, "feeds_enabled", &json!(v).to_string())?;
        }
        if let Some(v) = b.get("aiFallbackEnabled").and_then(Value::as_bool) {
            set_setting(c, "ai_fallback_enabled", &json!(v).to_string())?;
        }
        if let Some(v) = b.get("geminiMonthlyCap").and_then(Value::as_u64) {
            set_setting(c, "gemini_monthly_cap", &v.to_string())?;
        }
        if let Some(v) = b.get("model").and_then(Value::as_str) {
            set_setting(c, "gemini_model", v.trim())?;
        }
        for (input, key) in [
            ("openrouterModel", "openrouter_model"),
            ("nvidiaModel", "nvidia_model"),
        ] {
            if let Some(v) = b.get(input).and_then(Value::as_str) {
                set_setting(c, key, v.trim())?;
            }
        }
        Ok(())
    })?;
    gemini::forget_state();
    Ok(Json(json!({"ok":true})))
}

fn json_rows(conn: &Connection, table: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = conn.prepare(&format!("SELECT * FROM {table}"))?;
    let columns = statement
        .column_names()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    statement
        .query_map([], |row| {
            let mut object = serde_json::Map::new();
            for (index, column) in columns.iter().enumerate() {
                let value: rusqlite::types::Value = row.get(index)?;
                let value = match value {
                    rusqlite::types::Value::Null | rusqlite::types::Value::Blob(_) => Value::Null,
                    rusqlite::types::Value::Integer(value) => json!(value),
                    rusqlite::types::Value::Real(value) => json!(value),
                    rusqlite::types::Value::Text(value) => json!(value),
                };
                object.insert(column.clone(), value);
            }
            Ok(Value::Object(object))
        })?
        .collect()
}

fn backup_settings(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut settings = json_rows(conn, "settings")?;
    settings.retain(|row| {
        row["k"].as_str().is_some_and(|key| {
            !secret::SECRET_KEYS.iter().any(|secret| key == *secret) && key != "ai_fallback_enabled"
        })
    });
    Ok(settings)
}

async fn export_backup(State(app): State<App>) -> ApiResult<Json<Value>> {
    let backup = db(&app, |conn| {
        Ok(json!({
            "settings": backup_settings(conn)?,
            "companies": json_rows(conn, "companies")?,
            "jobs": json_rows(conn, "jobs")?,
            "documents": json_rows(conn, "documents")?,
            "events": json_rows(conn, "events")?,
            "reminders": json_rows(conn, "reminders")?,
            "friends": json_rows(conn, "friends")?,
            "runs": json_rows(conn, "runs")?,
            "outbound_calls": json_rows(conn, "outbound_calls")?
        }))
    })?;
    Ok(Json(json!({
        "format": "crawlboard-backup",
        "version": 1,
        "createdAt": now_iso(),
        "apiKeysExcluded": true,
        "tables": backup
    })))
}

fn backup_sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(if *value { 1 } else { 0 }),
        Value::Number(value) => value
            .as_i64()
            .map(SqlValue::Integer)
            .or_else(|| value.as_f64().map(SqlValue::Real))
            .unwrap_or(SqlValue::Null),
        Value::String(value) => SqlValue::Text(value.clone()),
        other => SqlValue::Text(other.to_string()),
    }
}

fn insert_backup_row(
    conn: &Connection,
    table: &str,
    row: &Value,
    columns: &[&str],
    omit_id: bool,
) -> rusqlite::Result<usize> {
    let fields = columns
        .iter()
        .copied()
        .filter(|column| !omit_id || *column != "id")
        .filter(|column| row.get(*column).is_some())
        .collect::<Vec<_>>();
    if fields.is_empty() {
        return Ok(0);
    }
    let placeholders = (1..=fields.len())
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "INSERT OR IGNORE INTO {table}({}) VALUES({placeholders})",
        fields.join(",")
    );
    let values = fields
        .iter()
        .map(|field| backup_sql_value(&row[*field]))
        .collect::<Vec<_>>();
    conn.execute(&sql, rusqlite::params_from_iter(values))
}

fn backup_id_exists(conn: &Connection, table: &str, id: i64) -> rusqlite::Result<bool> {
    let sql = format!("SELECT 1 FROM {table} WHERE id=?1");
    conn.query_row(&sql, [id], |_| Ok(()))
        .optional()
        .map(|found| found.is_some())
}

fn backup_rows<'a>(tables: &'a Value, table: &str) -> &'a [Value] {
    tables[table].as_array().map(Vec::as_slice).unwrap_or(&[])
}

async fn import_backup(
    State(app): State<App>,
    Json(backup): Json<Value>,
) -> ApiResult<Json<Value>> {
    if backup["format"] != "crawlboard-backup" || backup["version"].as_u64() != Some(1) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "This is not a supported Crawlboard backup.".into(),
        ));
    }
    let tables = backup
        .get("tables")
        .filter(|tables| tables.is_object())
        .ok_or(ApiError(
            StatusCode::BAD_REQUEST,
            "The backup does not contain a tables object.".into(),
        ))?;
    for table in [
        "settings",
        "companies",
        "jobs",
        "documents",
        "events",
        "reminders",
        "friends",
        "runs",
        "outbound_calls",
    ] {
        if tables.get(table).is_some_and(|rows| !rows.is_array())
            || tables
                .get(table)
                .and_then(Value::as_array)
                .is_some_and(|rows| rows.iter().any(|row| !row.is_object()))
        {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!("The backup's {table} table is malformed."),
            ));
        }
    }
    if tables.as_object().is_some_and(|tables| {
        tables
            .values()
            .any(|rows| rows.as_array().is_some_and(|rows| rows.len() > 100_000))
    }) {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "The backup contains too many rows.".into(),
        ));
    }
    let mut conn = app.db.lock().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database lock poisoned".into(),
        )
    })?;
    let tx = conn.transaction().map_err(|error| {
        eprintln!("backup restore could not start: {error}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not start restore.".into(),
        )
    })?;
    let mut counts = serde_json::Map::new();

    let mut added = 0usize;
    for row in backup_rows(tables, "settings") {
        let key = row["k"].as_str().unwrap_or_default();
        if secret::SECRET_KEYS.contains(&key) || key == "ai_fallback_enabled" {
            continue;
        }
        added += insert_backup_row(&tx, "settings", row, &["k", "v"], false).map_err(|error| {
            eprintln!("backup settings restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore saved settings.".into(),
            )
        })?;
    }
    counts.insert("settings".into(), json!(added));

    let mut run_ids = HashMap::<i64, i64>::new();
    added = 0;
    for row in backup_rows(tables, "runs") {
        let Some(old_id) = row["id"].as_i64() else {
            continue;
        };
        let exists = backup_id_exists(&tx, "runs", old_id).map_err(|error| {
            eprintln!("backup run lookup failed: {error}");
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not inspect runs.".into(),
            )
        })?;
        let changed = insert_backup_row(
            &tx,
            "runs",
            row,
            &["id", "started", "finished", "status", "stats"],
            exists,
        )
        .map_err(|error| {
            eprintln!("backup run restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore search history.".into(),
            )
        })?;
        let actual_id = if exists {
            tx.last_insert_rowid()
        } else {
            old_id
        };
        if changed > 0 {
            added += changed;
            run_ids.insert(old_id, actual_id);
        } else if !exists {
            run_ids.insert(old_id, old_id);
        }
    }
    counts.insert("runs".into(), json!(added));

    added = 0;
    for row in backup_rows(tables, "companies") {
        let id_exists = row["id"]
            .as_i64()
            .map_or(Ok(false), |id| backup_id_exists(&tx, "companies", id))
            .map_err(|error| {
                eprintln!("backup company lookup failed: {error}");
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not inspect job sources.".into(),
                )
            })?;
        added += insert_backup_row(
            &tx,
            "companies",
            row,
            &[
                "id",
                "name",
                "ats",
                "token",
                "country",
                "active",
                "last_status",
                "last_checked",
                "failure_count",
            ],
            id_exists,
        )
        .map_err(|error| {
            eprintln!("backup company restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore job sources.".into(),
            )
        })?;
    }
    counts.insert("companies".into(), json!(added));

    added = 0;
    for row in backup_rows(tables, "jobs") {
        let mut row = row.clone();
        if let Some(run_id) = row["last_run_id"].as_i64() {
            row["last_run_id"] = run_ids.get(&run_id).map_or(Value::Null, |id| json!(id));
        }
        added += insert_backup_row(
            &tx,
            "jobs",
            &row,
            &[
                "id",
                "source",
                "title",
                "employer",
                "location",
                "country",
                "remote",
                "url",
                "apply_url",
                "description",
                "salary_min",
                "salary_max",
                "currency",
                "posted_at",
                "found_at",
                "status",
                "validation_status",
                "validation_reasons",
                "ghost_risk",
                "ghost_reasons",
                "scam_flag",
                "sponsorship",
                "target_list",
                "prescore",
                "breakdown",
                "ai_reason",
                "final_score",
                "applied_at",
                "followups_done",
                "region",
                "verdict",
                "verdict_reasons",
                "shared_by",
                "shared_note",
                "last_run_id",
                "history_override",
                "report_type",
                "report_note",
                "reported_at",
                "last_link_checked_at",
                "link_check_type",
                "link_check_status",
                "link_check_message",
            ],
            false,
        )
        .map_err(|error| {
            eprintln!("backup job restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore saved jobs.".into(),
            )
        })?;
    }
    counts.insert("jobs".into(), json!(added));

    for (table, columns) in [
        (
            "documents",
            &["job_id", "kind", "content", "created_at"][..],
        ),
        ("reminders", &["job_id", "n", "due", "done"][..]),
    ] {
        added = 0;
        for row in backup_rows(tables, table) {
            let job_id = row["job_id"].as_str().unwrap_or_default();
            let exists = tx
                .query_row("SELECT 1 FROM jobs WHERE id=?1", [job_id], |_| Ok(()))
                .optional()
                .map_err(|error| {
                    eprintln!("backup linked-row lookup failed: {error}");
                    ApiError(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not inspect restored jobs.".into(),
                    )
                })?
                .is_some();
            if exists {
                added += insert_backup_row(&tx, table, row, columns, false).map_err(|error| {
                    eprintln!("backup {table} restore failed: {error}");
                    ApiError(
                        StatusCode::BAD_REQUEST,
                        format!("Could not restore {table}."),
                    )
                })?;
            }
        }
        counts.insert(table.into(), json!(added));
    }

    added = 0;
    for row in backup_rows(tables, "friends") {
        let id_exists = row["id"]
            .as_i64()
            .map_or(Ok(false), |id| backup_id_exists(&tx, "friends", id))
            .map_err(|error| {
                eprintln!("backup contact lookup failed: {error}");
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not inspect contacts.".into(),
                )
            })?;
        added += insert_backup_row(
            &tx,
            "friends",
            row,
            &["id", "name", "email", "created_at"],
            id_exists,
        )
        .map_err(|error| {
            eprintln!("backup friends restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore contacts.".into(),
            )
        })?;
    }
    counts.insert("friends".into(), json!(added));

    added = 0;
    for row in backup_rows(tables, "events") {
        let mut row = row.clone();
        if let Some(job_id) = row["job_id"].as_str() {
            let exists = tx
                .query_row("SELECT 1 FROM jobs WHERE id=?1", [job_id], |_| Ok(()))
                .optional()
                .map_err(|error| {
                    eprintln!("backup event lookup failed: {error}");
                    ApiError(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not inspect restored jobs.".into(),
                    )
                })?
                .is_some();
            if !exists {
                row["job_id"] = Value::Null;
            }
        }
        added += insert_backup_row(
            &tx,
            "events",
            &row,
            &["id", "ts", "type", "job_id", "detail"],
            true,
        )
        .map_err(|error| {
            eprintln!("backup events restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore the event history.".into(),
            )
        })?;
    }
    counts.insert("events".into(), json!(added));

    added = 0;
    for row in backup_rows(tables, "outbound_calls") {
        added += insert_backup_row(
            &tx,
            "outbound_calls",
            row,
            &[
                "id",
                "ts",
                "service",
                "task",
                "cv_included",
                "estimated_tokens",
                "result",
            ],
            true,
        )
        .map_err(|error| {
            eprintln!("backup outbound log restore failed: {error}");
            ApiError(
                StatusCode::BAD_REQUEST,
                "Could not restore the outbound activity log.".into(),
            )
        })?;
    }
    counts.insert("outbound_calls".into(), json!(added));

    tx.commit().map_err(|error| {
        eprintln!("backup restore commit failed: {error}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not finish restore; no data was imported.".into(),
        )
    })?;
    event(&conn, "backup_restored", None, json!({"added":counts}));
    Ok(Json(
        json!({"ok":true,"merge":"existing records were kept","added":counts}),
    ))
}

async fn data_health(State(app): State<App>) -> ApiResult<Json<Value>> {
    let directory = app.data_dir.clone();
    let id = Uuid::new_v4().simple().to_string();
    let probe_path = directory.join(format!(".crawlboard-write-check-{id}"));
    let saveable = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe_path)
    {
        Ok(mut file) => {
            let write_ok = file.write_all(b"ok").is_ok();
            drop(file);
            let remove_ok = fs::remove_file(&probe_path).is_ok();
            write_ok && remove_ok
        }
        Err(_) => false,
    };
    let storage_path = directory
        .canonicalize()
        .unwrap_or_else(|_| directory.clone())
        .to_string_lossy()
        .to_string();
    let one_drive = storage_path.to_ascii_lowercase().contains("onedrive")
        || env::vars_os().any(|(key, value)| {
            let key = key.to_string_lossy();
            let value = value.to_string_lossy();
            key.to_ascii_lowercase().starts_with("onedrive")
                && !value.trim().is_empty()
                && storage_path
                    .to_ascii_lowercase()
                    .contains(&value.to_ascii_lowercase())
        });
    Ok(Json(json!({
        "dataDirectory":storage_path,
        "databasePath":app.db_path.to_string_lossy(),
        "saveable":saveable,
        "oneDrive":one_drive
    })))
}

async fn wipe_data(State(app): State<App>) -> ApiResult<Json<Value>> {
    let mut run = app.run.lock().map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not check the current search state.".into(),
        )
    })?;
    if run.running {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "Stop the active search before erasing local data.".into(),
        ));
    }
    db(&app, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        if let Err(error) = conn.execute_batch(
            "DELETE FROM settings;
             DELETE FROM companies;
             DELETE FROM jobs;
             DELETE FROM documents;
             DELETE FROM events;
             DELETE FROM reminders;
             DELETE FROM friends;
             DELETE FROM runs;
             DELETE FROM outbound_calls;
             DELETE FROM sqlite_sequence WHERE name IN ('companies','events','friends','runs','outbound_calls');",
        ) {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
        if let Err(error) = conn.execute_batch("COMMIT") {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(error);
        }
        Ok(())
    })?;
    let log_path = app.data_dir.join("logs").join("events.jsonl");
    if let Err(error) = fs::remove_file(log_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("database was erased but the JSONL activity log could not be removed: {error}");
        return Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Database data was erased, but the JSONL activity log could not be removed.".into(),
        ));
    }
    *run = RunState::default();
    gemini::forget_state();
    Ok(Json(json!({"ok":true})))
}

async fn outbound_history(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |conn| {
        let mut statement = conn.prepare(
            "SELECT id,ts,service,task,cv_included,estimated_tokens,result FROM outbound_calls ORDER BY id DESC LIMIT 200",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(json!({
                    "id":row.get::<_,i64>(0)?,
                    "time":row.get::<_,String>(1)?,
                    "service":row.get::<_,String>(2)?,
                    "task":row.get::<_,String>(3)?,
                    "cvIncluded":row.get::<_,i64>(4)? != 0,
                    "estimatedTokens":row.get::<_,i64>(5)?,
                    "result":row.get::<_,String>(6)?
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({"calls":rows}))
    })?))
}

fn gemini_usage_values(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    let month = clock::today().chars().take(7).collect::<String>();
    let used = conn.query_row(
        "SELECT COALESCE(SUM(estimated_tokens),0) FROM outbound_calls WHERE service='Gemini' AND substr(ts,1,7)=?1",
        [&month],
        |row| row.get(0),
    )?;
    let cap = setting(conn, "gemini_monthly_cap")?
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    Ok((used, cap))
}

async fn ai_usage(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |conn| {
        let (used, cap) = gemini_usage_values(conn)?;
        Ok(
            json!({"provider":"Gemini","usedEstimatedTokens":used,"monthlyCap":cap,"month":clock::today().chars().take(7).collect::<String>(),"authoritative":false}),
        )
    })?))
}

async fn gemini_models(State(app): State<App>) -> ApiResult<Json<Value>> {
    let in_use = current_model(&app);
    let key = match gemini::api_key(&app) {
        Ok(k) => k,
        Err(gemini::KeyProblem::Unreadable) => {
            return Ok(Json(
                json!({"ok":false,"models":[],"message":"The saved Gemini key cannot be read. Paste your key again and save.","inUse":in_use}),
            ));
        }
        Err(gemini::KeyProblem::Missing) => {
            return Ok(Json(
                json!({"ok":false,"models":[],"message":"No key saved yet.","inUse":in_use}),
            ));
        }
    };
    Ok(Json(match gemini::list_models(&app, &key).await {
        Ok(models) if models.is_empty() => {
            json!({"ok":false,"models":models,"message":"The key works but Google lists no text models for it.","inUse":in_use})
        }
        Ok(models) => {
            json!({"ok":true,"models":models,"message":"Key accepted by Google.","inUse":in_use})
        }
        Err(message) => json!({"ok":false,"models":[],"message":message,"inUse":in_use}),
    }))
}
async fn gemini_test(State(app): State<App>) -> ApiResult<Json<Value>> {
    match generate(
        &app,
        "Reply with the single word OK.",
        false,
        "AI connectivity test",
        false,
    )
    .await
    {
        Ok(_) => {
            let used = gemini::last_used();
            let message = if used.starts_with("OpenRouter:") || used.starts_with("NVIDIA:") {
                format!("AI provider fallback works ({used}).")
            } else {
                let chosen = current_model(&app);
                if used == chosen || used.is_empty() {
                    format!("Gemini works (model: {chosen}).")
                } else {
                    format!("Gemini works. {chosen} could not answer, so {used} was used instead.")
                }
            };
            Ok(Json(json!({"ok":true,"message":message,"used":used})))
        }
        Err(e) => Ok(Json(json!({"ok":false,"message":e}))),
    }
}
async fn ai_provider_test(
    State(app): State<App>,
    Path(provider): Path<String>,
) -> ApiResult<Json<Value>> {
    match gemini::test_provider(&app, &provider).await {
        Ok(message) => Ok(Json(json!({"ok":true,"message":message}))),
        Err(message) => Ok(Json(json!({"ok":false,"message":message}))),
    }
}
async fn gemini_check_all(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(match gemini::check_all(&app).await {
        Ok(models) => json!({"ok":true,"models":models}),
        Err(message) => json!({"ok":false,"models":[],"message":message}),
    }))
}
fn current_model(app: &App) -> String {
    let saved = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "gemini_model").ok().flatten())
        .unwrap_or_default();
    if !saved.trim().is_empty() {
        saved.trim().to_owned()
    } else if !app.gemini_model.is_empty() {
        app.gemini_model.clone()
    } else {
        "gemini-3.8-flash".into()
    }
}
async fn generate(
    app: &App,
    prompt: &str,
    json_mode: bool,
    task: &str,
    cv_included: bool,
) -> Result<String, String> {
    gemini::generate(app, prompt, json_mode, task, cv_included).await
}

const PLACE_COUNTRIES: &[&str] = &[
    "Canada",
    "Australia",
    "UAE",
    "United Kingdom",
    "United States",
    "New Zealand",
    "Singapore",
];
async fn get_places(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| {
        Ok(
            json!({"countries":PLACE_COUNTRIES,"places":setting_json::<Value>(c,"search_places",json!([]))}),
        )
    })?))
}
async fn put_places(State(app): State<App>, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    let places = b["places"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .take(20)
        .filter_map(|p| {
            let country = p["country"]
                .as_str()?
                .to_lowercase()
                .trim()
                .chars()
                .take(40)
                .collect::<String>();
            let city = p["city"]
                .as_str()
                .unwrap_or("")
                .trim()
                .chars()
                .take(60)
                .collect::<String>();
            PLACE_COUNTRIES
                .iter()
                .any(|c| c.to_lowercase() == country)
                .then_some(json!({"country":country,"city":city}))
        })
        .collect::<Vec<_>>();
    db(&app, |c| {
        set_setting(c, "search_places", &json!(places).to_string())?;
        let mut loc = Vec::<String>::new();
        for p in &places {
            let country = p["country"].as_str().unwrap_or("");
            let country_label = PLACE_COUNTRIES
                .iter()
                .find(|c| c.to_lowercase() == country)
                .copied()
                .unwrap_or("");
            for value in if country == "uae" {
                vec!["united arab emirates".into(), "uae".into(), "dubai".into()]
            } else {
                vec![country_label.to_lowercase()]
            } {
                if !loc.contains(&value) {
                    loc.push(value);
                }
            }
            let city = p["city"].as_str().unwrap_or("").to_lowercase();
            if !city.is_empty() && !loc.contains(&city) {
                loc.push(city);
            }
        }
        let mut prof = profile(c);
        prof["locations"] = json!(loc);
        set_setting(c, "profile", &prof.to_string())
    })?;
    Ok(Json(json!({"ok":true,"places":places})))
}

fn careers_ref(input: &str) -> Option<(String, String)> {
    let url = Url::parse(input.trim()).ok()?;
    let host = url.host_str()?.to_lowercase();
    let first = url.path_segments()?.find(|s| !s.is_empty())?;
    if host.ends_with("greenhouse.io") {
        if host.starts_with("boards-api.") {
            let seg: Vec<_> = url.path_segments()?.collect();
            let i = seg.iter().position(|x| *x == "boards")?;
            return Some(("greenhouse".into(), seg.get(i + 1)?.to_string()));
        }
        return Some(("greenhouse".into(), first.into()));
    }
    if host == "jobs.lever.co" || host == "jobs.eu.lever.co" {
        return Some(("lever".into(), first.into()));
    }
    if host == "api.lever.co" {
        let seg: Vec<_> = url.path_segments()?.collect();
        let i = seg.iter().position(|x| *x == "postings")?;
        return Some(("lever".into(), seg.get(i + 1)?.to_string()));
    }
    if host == "jobs.ashbyhq.com" {
        return Some(("ashby".into(), first.into()));
    }
    None
}
async fn companies(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| {
        let mut s=c.prepare("SELECT id,name,ats,token,country,active,last_status,last_checked,failure_count FROM companies ORDER BY name")?;
        Ok(Value::Array(s.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"ats":r.get::<_,String>(2)?,"token":r.get::<_,String>(3)?,"country":r.get::<_,String>(4)?,"active":r.get::<_,i64>(5)?,"last_status":r.get::<_,String>(6)?,"last_checked":r.get::<_,Option<String>>(7)?,"failure_count":r.get::<_,i64>(8)?})))?.collect::<rusqlite::Result<Vec<_>>>()?))
    })?))
}
#[derive(Deserialize)]
struct LinksIn {
    links: Option<String>,
    country: Option<String>,
}
async fn add_companies(State(app): State<App>, Json(b): Json<LinksIn>) -> ApiResult<Json<Value>> {
    let mut results = Vec::new();
    for line in b
        .links
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(200)
    {
        let mut parts = line.splitn(2, '|');
        let url = parts.next().unwrap_or("").trim();
        let alias = parts.next().unwrap_or("").trim();
        if let Some((ats, token)) = careers_ref(url) {
            let name = if alias.is_empty() {
                token
                    .replace(['-', '_'], " ")
                    .split_whitespace()
                    .map(|w| {
                        let mut c = w.chars();
                        c.next()
                            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                alias.to_string()
            };
            db(&app, |c| {
                c.execute(
                    "INSERT OR IGNORE INTO companies(name,ats,token,country) VALUES(?1,?2,?3,?4)",
                    params![name, ats, token, b.country.as_deref().unwrap_or("")],
                )?;
                Ok(())
            })?;
            results.push(json!({"line":line,"ok":true,"message":format!("Added {name} ({ats})")}));
        } else {
            static BOARD: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?i)indeed|linkedin|glassdoor|seek\.com|bayt|naukri|jobbank").unwrap()
            });
            let board = BOARD.is_match(line);
            results.push(json!({"line":line,"ok":false,"message":if board{"This is a job-board search page. Crawlboard reads company careers links (Greenhouse, Lever or Ashby) or use Add a job."}else{"Not a Greenhouse, Lever or Ashby careers link"}}));
        }
    }
    Ok(Json(json!({"results":results})))
}
const STARTERS: &[(&str, &str, &str)] = &[
    ("Airwallex", "ashby", "airwallex"),
    ("Careem", "greenhouse", "careem"),
    ("Culture Amp", "greenhouse", "cultureamp"),
    ("Asana", "greenhouse", "asana"),
    ("Dropbox", "greenhouse", "dropbox"),
    ("GitLab", "greenhouse", "gitlab"),
    ("Lyft", "greenhouse", "lyft"),
    ("MongoDB", "greenhouse", "mongodb"),
    ("Stripe", "greenhouse", "stripe"),
];
const PREVIOUS_STARTERS: &[(&str, &str, &str)] = &[
    ("Airwallex", "ashby", "airwallex"),
    ("Careem", "greenhouse", "careem"),
    ("Culture Amp", "greenhouse", "cultureamp"),
    ("Stripe", "greenhouse", "stripe"),
    ("Cloudflare", "greenhouse", "cloudflare"),
    ("Datadog", "greenhouse", "datadog"),
    ("HubSpot", "greenhouse", "hubspot"),
    ("Okta", "greenhouse", "okta"),
    ("Twilio", "greenhouse", "twilio"),
    ("GitLab", "greenhouse", "gitlab"),
    ("MongoDB", "greenhouse", "mongodb"),
    ("Elastic", "greenhouse", "elastic"),
    ("Airbnb", "greenhouse", "airbnb"),
    ("Dropbox", "greenhouse", "dropbox"),
    ("Asana", "greenhouse", "asana"),
    ("Coinbase", "greenhouse", "coinbase"),
    ("Instacart", "greenhouse", "instacart"),
    ("Lyft", "greenhouse", "lyft"),
    ("Reddit", "greenhouse", "reddit"),
    ("Pinterest", "greenhouse", "pinterest"),
    ("Databricks", "greenhouse", "databricks"),
    ("Discord", "greenhouse", "discord"),
    ("Gusto", "greenhouse", "gusto"),
    ("Spotify", "lever", "spotify"),
    ("Palantir", "lever", "palantir"),
    ("Notion", "ashby", "notion"),
    ("Ramp", "ashby", "ramp"),
    ("Linear", "ashby", "linear"),
    ("OpenAI", "ashby", "openai"),
];
fn refresh_starter_sources(conn: &Connection) -> rusqlite::Result<(usize, usize)> {
    let active_starters = STARTERS
        .iter()
        .map(|(_, ats, token)| format!("{ats}:{token}"))
        .collect::<HashSet<_>>();
    let mut retired = 0;
    for (_, ats, token) in PREVIOUS_STARTERS {
        if !active_starters.contains(&format!("{ats}:{token}")) {
            retired += conn.execute(
                "UPDATE companies SET active=0,last_status='retired' WHERE ats=?1 AND token=?2 AND active<>0",
                params![ats, token],
            )?;
        }
    }
    let removed: Vec<String> = setting_json(conn, "removed_companies", vec![]);
    let mut added = 0;
    for (name, ats, token) in STARTERS {
        if removed.contains(&format!("{ats}:{token}")) {
            continue;
        }
        added += conn.execute(
            "INSERT OR IGNORE INTO companies(name,ats,token,country) VALUES(?1,?2,?3,'')",
            params![name, ats, token],
        )?;
    }
    Ok((added, retired))
}
async fn seed_companies(State(app): State<App>) -> ApiResult<Json<Value>> {
    let (added, removed) = db(&app, refresh_starter_sources)?;
    Ok(Json(json!({"added":added,"retired":removed})))
}
async fn delete_company(State(app): State<App>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    db(&app, |c| {
        if let Some((ats, token)) = c
            .query_row("SELECT ats,token FROM companies WHERE id=?1", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?
        {
            let mut removed: Vec<String> = setting_json(c, "removed_companies", vec![]);
            let refid = format!("{ats}:{token}");
            if !removed.contains(&refid) {
                removed.push(refid);
            }
            set_setting(c, "removed_companies", &json!(removed).to_string())?;
        }
        c.execute("DELETE FROM companies WHERE id=?1", [id])?;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn toggle_company(State(app): State<App>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    db(&app, |c| {
        c.execute("UPDATE companies SET active=1-active WHERE id=?1", [id])?;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
fn record_company_check(conn: &Connection, id: i64, status: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE companies SET last_status=?1,last_checked=?2,failure_count=CASE WHEN ?1='ok' THEN 0 ELSE failure_count+1 END WHERE id=?3",
        params![status, now_iso(), id],
    )?;
    Ok(())
}
async fn test_companies(State(app): State<App>) -> ApiResult<Json<Value>> {
    let rows = db(&app, |c| {
        let mut s = c.prepare("SELECT id,name,ats,token FROM companies WHERE active=1")?;
        s.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
    })?;
    let mut by = HashMap::<String, usize>::new();
    let mut ok = 0;
    for (id, name, ats, token) in &rows {
        let (status, _) = scan_board(&app, name, ats, token, "").await;
        db(&app, |c| record_company_check(c, *id, &status))?;
        *by.entry(status.clone()).or_default() += 1;
        if status == "ok" {
            ok += 1;
        }
    }
    Ok(Json(json!({"tested":rows.len(),"ok":ok,"by":by})))
}

#[derive(Clone, Deserialize)]
struct JobQuery {
    status: Option<String>,
    q: Option<String>,
    region: Option<String>,
    verdict: Option<String>,
}
fn job_list(
    conn: &Connection,
    q: &JobQuery,
    selected_regions: &[String],
    latest_run: i64,
    history: bool,
    age_cutoff: &str,
) -> rusqlite::Result<Value> {
    let mut sql = String::from(
        "SELECT id,status,title,employer,location,country,source,posted_at,found_at,final_score,prescore,validation_status,ghost_risk,scam_flag,target_list,sponsorship,breakdown,url,region,verdict,remote,report_type,CASE WHEN last_run_id=? THEN 1 ELSE 0 END AS new_this_search FROM jobs WHERE 1=1",
    );
    let mut args = vec![SqlValue::Integer(latest_run)];
    if history {
        sql.push_str(" AND history_override=0 AND (status='expired' OR (found_at<? AND status NOT IN ('shortlisted','applied','interview','offer')))");
        args.push(SqlValue::Text(age_cutoff.to_owned()));
    } else {
        let status = q.status.as_deref().unwrap_or("active");
        match status {
            "active" | "" => sql.push_str(
                " AND status NOT IN ('expired','skipped','rejected','no_response','other_region','close_match')",
            ),
            "all" => {}
            "expired" => sql.push_str(" AND 1=0"),
            "new" | "shortlisted" | "applied" | "interview" | "offer" | "rejected"
            | "no_response" | "skipped" | "other_region" | "close_match" => {
                sql.push_str(" AND status=?");
                args.push(SqlValue::Text(status.to_owned()));
            }
            _ => sql.push_str(
                " AND status NOT IN ('expired','skipped','rejected','no_response','other_region','close_match')",
            ),
        }
        sql.push_str(        " AND status<>'expired' AND (history_override=1 OR found_at>=? OR status IN ('shortlisted','applied','interview','offer'))");
        args.push(SqlValue::Text(age_cutoff.to_owned()));
    }
    if let Some(term) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let term = format!("%{}%", term.chars().take(80).collect::<String>());
        sql.push_str(" AND (title LIKE ? OR employer LIKE ? OR location LIKE ?)");
        args.extend(
            [term.clone(), term.clone(), term]
                .into_iter()
                .map(SqlValue::Text),
        );
    }
    let region_scope = q.region.as_deref().unwrap_or("selected");
    if region_scope != "all" {
        let regions: Vec<&str> = if region_scope == "selected" || region_scope.is_empty() {
            selected_regions.iter().map(String::as_str).collect()
        } else if REGIONS.iter().any(|(id, _)| id == &region_scope) {
            vec![region_scope]
        } else {
            selected_regions.iter().map(String::as_str).collect()
        };
        if !regions.is_empty() {
            sql.push_str(" AND (source='manual' OR ");
            for (index, region) in regions.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str("(','||COALESCE(region,'')||',') LIKE ?");
                args.push(SqlValue::Text(format!("%,{region},%")));
            }
            sql.push(')');
        }
    }
    if let Some(v) = q
        .verdict
        .as_deref()
        .filter(|v| ["green", "amber", "red"].contains(v))
    {
        sql.push_str(" AND verdict=?");
        args.push(SqlValue::Text(v.into()));
    }
    sql.push_str(
        " ORDER BY new_this_search DESC,final_score DESC NULLS LAST,found_at DESC LIMIT 500",
    );
    let mut st = conn.prepare(&sql)?;
    let vals = st
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let mut o = serde_json::Map::new();
            let cols = [
                "id",
                "status",
                "title",
                "employer",
                "location",
                "country",
                "source",
                "posted_at",
                "found_at",
                "final_score",
                "prescore",
                "validation_status",
                "ghost_risk",
                "scam_flag",
                "target_list",
                "sponsorship",
                "breakdown",
                "url",
                "region",
                "verdict",
                "remote",
                "report_type",
                "new_this_search",
            ];
            for (i, k) in cols.iter().enumerate() {
                let v: rusqlite::types::Value = r.get(i)?;
                let j = match v {
                    rusqlite::types::Value::Null => Value::Null,
                    rusqlite::types::Value::Integer(n) => json!(n),
                    rusqlite::types::Value::Real(n) => json!(n),
                    rusqlite::types::Value::Text(s) => {
                        if ["sponsorship", "breakdown"].contains(k) {
                            serde_json::from_str(&s).unwrap_or(json!(s))
                        } else {
                            json!(s)
                        }
                    }
                    rusqlite::types::Value::Blob(_) => Value::Null,
                };
                o.insert((*k).into(), j);
            }
            if let Some(v) = o.get("remote").and_then(Value::as_i64) {
                o.insert("remote".into(), json!(v != 0));
            }
            if let Some(v) = o.get("scam_flag").and_then(Value::as_i64) {
                o.insert("scam_flag".into(), json!(v != 0));
            }
            if let Some(v) = o.remove("new_this_search").and_then(|v| v.as_i64()) {
                o.insert("newThisSearch".into(), json!(v != 0));
            }
            Ok(Value::Object(o))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::Array(vals))
}

async fn jobs(State(app): State<App>, Query(q): Query<JobQuery>) -> ApiResult<Json<Value>> {
    let latest_run = db(&app, |c| {
        c.query_row("SELECT COALESCE(MAX(id),0) FROM runs", [], |r| r.get(0))
    })?;
    let age_cutoff = clock::iso_in_days(-14);
    db(&app, |c| expire_old_jobs(c, app.max_age_days))?;
    let selected_regions = db(&app, |c| {
        Ok(setting_json::<Vec<String>>(c, "regions", vec![]))
    })?;
    let rows = db(&app, |c| {
        job_list(c, &q, &selected_regions, latest_run, false, &age_cutoff)
    })?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
struct HistoryQuery {
    q: Option<String>,
}

async fn history_jobs(
    State(app): State<App>,
    Query(q): Query<HistoryQuery>,
) -> ApiResult<Json<Value>> {
    let age_cutoff = clock::iso_in_days(-14);
    db(&app, |c| expire_old_jobs(c, app.max_age_days))?;
    let latest_run = db(&app, |c| {
        c.query_row("SELECT COALESCE(MAX(id),0) FROM runs", [], |r| r.get(0))
    })?;
    let query = JobQuery {
        status: None,
        q: q.q,
        region: Some("all".into()),
        verdict: None,
    };
    let rows = db(&app, |c| {
        job_list(c, &query, &[], latest_run, true, &age_cutoff)
    })?;
    Ok(Json(rows))
}

async fn bring_back_job(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let cutoff = clock::iso_in_days(-14);
    let updated = db(&app, |c| {
        let changed = restore_history_job(c, &id, &cutoff)?;
        if changed > 0 {
            event(c, "job_brought_back", Some(&id), json!({}));
        }
        Ok(changed)
    })?;
    if updated == 0 {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "Job is not in History.".into(),
        ));
    }
    Ok(Json(json!({"ok":true})))
}

fn restore_history_job(conn: &Connection, id: &str, cutoff: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE jobs SET history_override=1,status=CASE WHEN status IN ('expired','skipped','rejected','no_response','other_region','close_match') THEN 'new' ELSE status END WHERE id=?1 AND history_override=0 AND (status='expired' OR (found_at<?2 AND status NOT IN ('shortlisted','applied','interview','offer')))",
        params![id, cutoff],
    )
}

/// Words that appear in thousands of unrelated job titles.
const GENERIC_TITLE_WORDS: &[&str] = &[
    "manager",
    "senior",
    "sr",
    "lead",
    "head",
    "of",
    "and",
    "the",
    "specialist",
    "officer",
    "executive",
    "engineer",
    "analyst",
    "consultant",
    "associate",
    "principal",
    "director",
    "global",
    "regional",
    "assistant",
    "coordinator",
    "administrator",
    "advisor",
    "adviser",
];

fn title_score(title: &str, p: &Value) -> i64 {
    let tokens = |value: &str| {
        value
            .to_lowercase()
            .replace("programme", "program")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '+' {
                    c
                } else {
                    ' '
                }
            })
            .collect::<String>()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let title_tokens = tokens(title);
    let normalized = format!(" {} ", title_tokens.join(" "));
    if p["excludeTitles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|x| {
            let excluded = tokens(x).join(" ");
            !excluded.is_empty() && normalized.contains(&format!(" {excluded} "))
        })
    {
        return 0;
    }
    let targets = p["targetTitles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return 50;
    }
    let title_words = title_tokens.iter().collect::<HashSet<_>>();
    let mut best = targets
        .iter()
        .filter_map(|target| {
            let words = tokens(target);
            if words.is_empty() {
                return None;
            }
            let shared = words
                .iter()
                .filter(|word| title_words.contains(word))
                .count();
            // A match must share at least one key word of the target (project, program,
            // delivery, transformation ...). "manager" or "senior" alone says nothing.
            let key_words = words
                .iter()
                .filter(|w| !GENERIC_TITLE_WORDS.contains(&w.as_str()))
                .collect::<Vec<_>>();
            let key_shared = key_words
                .iter()
                .filter(|w| title_words.contains(**w))
                .count();
            let score = if normalized.contains(&format!(" {} ", words.join(" "))) {
                100
            } else if !key_words.is_empty() && key_shared == 0 {
                0
            } else {
                ((shared * 100) / words.len()) as i64
            };
            Some(if shared == words.len() {
                score.max(95)
            } else {
                score
            })
        })
        .max()
        .unwrap_or(0);
    let is_pm_role = Regex::new(r"\b(project|program|programme|delivery)\b")
        .unwrap()
        .is_match(&normalized)
        && Regex::new(r"\bmanager\b").unwrap().is_match(&normalized);
    let wants_pm = targets.iter().any(|target| {
        Regex::new(r"(?i)\b(project|program|programme|delivery|pmo)\b")
            .unwrap()
            .is_match(target)
    });
    if best < 60 && is_pm_role {
        best = best.max(60);
    }
    let family = [
        "project manager",
        "program manager",
        "delivery manager",
        "delivery lead",
        "engagement manager",
        "implementation manager",
        "pmo manager",
        "pmo lead",
        "head of pmo",
        "project lead",
        "program lead",
        "technical project manager",
        "technical program manager",
        "project management lead",
    ];
    if wants_pm
        && best < 72
        && family
            .iter()
            .any(|role| normalized.contains(&format!(" {role} ")))
    {
        best = 72;
    }
    if Regex::new(r"\b(senior|sr|lead|principal|head)\b")
        .unwrap()
        .is_match(&normalized)
    {
        best = (best + 5).min(100);
    }
    best
}

fn language_demand(text: &str, language: &str) -> Option<&'static str> {
    let language = regex::escape(&language.to_lowercase());
    let required = Regex::new(&format!(
        r"(?i)(?:fluen\w*|proficien\w*|native|bilingual|business[- ]level|professional[- ]level|spoken and written|written and spoken|excellent|strong|working knowledge of)[^\.\n]{{0,45}}\b{language}\b|\b{language}\b[^\.\n]{{0,40}}(?:required|is a must|mandatory|fluen\w*|proficien\w*|speaking|speaker)|\b{language}[- ]speaking\b|bilingual[^\.\n]{{0,25}}\b{language}\b"
    ))
    .unwrap();
    let soft = Regex::new(&format!(
        r"(?i)\b{language}\b[^\.\n]{{0,30}}\b(?:asset|advantage|plus|preferred|nice to have|bonus)\b|\b(?:asset|advantage|plus|preferred|nice to have|bonus)\b[^\.\n]{{0,30}}\b{language}\b"
    ))
    .unwrap();
    if let Some(found) = required.find(text) {
        let start = found.start().saturating_sub(60);
        let end = (found.end() + 60).min(text.len());
        if Regex::new(r"(?i)\b(asset|nice to have|an advantage|advantageous|preferred|a plus|bonus|desirable|beneficial)\b")
            .unwrap()
            .is_match(&text[start..end])
        {
            Some("soft")
        } else {
            Some("required")
        }
    } else if soft.is_match(text) {
        Some("soft")
    } else {
        None
    }
}

fn office_days(text: &str) -> Option<i64> {
    let pattern = Regex::new(r"(?i)(\d)\s*(?:days?)\s*(?:a|per|each|/)\s*week\s*(?:in|at|from)?\s*(?:the\s*)?(?:office|on-?site|workplace)|(?:in|at)\s*(?:the\s*)?(?:office|on-?site)\s*(\d)\s*days?")
        .unwrap();
    if let Some(found) = pattern.captures(text) {
        return found
            .get(1)
            .or_else(|| found.get(2))
            .and_then(|value| value.as_str().parse().ok());
    }
    Regex::new(r"(?i)\b(five|5) days (?:a|per) week (?:in|at) (?:the )?office")
        .unwrap()
        .is_match(text)
        .then_some(5)
}

fn location_score(
    location: &str,
    country: &str,
    remote: bool,
    p: &Value,
    selected: &[String],
) -> (i64, Vec<String>, bool) {
    let text = format!("{location} {country}");
    let l = text.to_lowercase();
    let hits = region_hits(&text);
    if l.trim().is_empty() {
        return (50, hits, true);
    }
    if p["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|x| !x.trim().is_empty() && l.contains(&x.to_lowercase()))
    {
        return (100, hits, true);
    }
    if hits.iter().any(|r| selected.contains(r)) {
        return (85, hits, true);
    }
    if remote && p["remoteOk"] != false {
        if hits.contains(&"worldwide".into()) {
            return (80, hits, true);
        }
        let excludes=Regex::new(r"(?i)\b(india|asia|latam|latin america|brazil|argentina|colombia|philippines|pakistan|nigeria|africa|china|japan|singapore|indonesia)\b").unwrap();
        if hits.is_empty() && !excludes.is_match(&text) {
            return (70, hits, true);
        }
    }
    (15, hits, false)
}

fn verdict_level(
    p: &Value,
    location: &str,
    remote: bool,
    description: &str,
    validation: Option<&str>,
    ghost: Option<&str>,
    scam: bool,
    sponsorship: Option<&str>,
    target: Option<&str>,
    salary_max: Option<f64>,
) -> (String, String) {
    let rules = &p["rules"];
    let mut reasons = Vec::<Value>::new();
    let mut add = |level: &str, text: String| reasons.push(json!({"level":level,"text":text}));
    let text = format!("{location}\n{description}");
    if validation == Some("failed") {
        add("red", "The posting looks closed or too old.".into());
    } else if validation == Some("unverified") {
        add("amber","Could not confirm the posting is still open. Open it on the company site before spending time.".into());
    }
    if scam {
        add("red", "Scam warning on this posting.".into());
    }
    match ghost {
        Some("high") => add(
            "red",
            "High ghost-job risk: it may not be a real vacancy.".into(),
        ),
        Some("medium") => add(
            "amber",
            "Medium ghost-job risk: it has been reposted or looks stale.".into(),
        ),
        _ => (),
    }
    let regions = region_hits(location);
    let rights = rules["rightToWorkIn"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    let can_work = !regions.is_empty() && regions.iter().all(|r| rights.contains(&r.as_str()));
    let sp = sponsorship
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(json!({}));
    let signal = sp["signal"].as_str().unwrap_or("unknown");
    if rules["needsSponsorship"] != false && !can_work {
        if signal == "not_offered" {
            add(
                "red",
                "The employer says no sponsorship or requires an existing right to work.".into(),
            );
        } else if signal == "offered" || target.is_some() {
            add(
                "green",
                if let Some(t) = target {
                    format!("Designated employer: {t}.")
                } else {
                    "The text mentions visa sponsorship or relocation help.".into()
                },
            );
        } else {
            add(
                "amber",
                "Sponsorship is not mentioned. Ask the recruiter before investing time.".into(),
            );
        }
    } else if can_work {
        add(
            "green",
            "You already have the right to work in this region.".into(),
        );
    }
    if rules["skipClearance"] != false
        && Regex::new(r"(?i)security clearance|secret clearance|top secret|ts/sci|government clearance|enhanced reliability|public trust|nato (secret|clearance)")
            .unwrap()
            .is_match(&text)
    {
        add("red", "Needs a security clearance.".into());
    }
    if Regex::new(r"(?i)\b(citizens?|nationals?)\s+(?:and permanent residents?\s+)?only\b|\bmust be a (?:canadian|us|u\.s\.|australian|uk|british) citizen\b|\bcitizenship required\b|\bpermanent residents? only\b")
        .unwrap()
        .is_match(&text)
        && !can_work
    {
        add("red", "Citizens or permanent residents only.".into());
    }
    for language in rules["languages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let name = language
            .chars()
            .next()
            .map(|first| first.to_uppercase().collect::<String>() + &language[first.len_utf8()..])
            .unwrap_or_default();
        match language_demand(&text, language) {
            Some("required") => add(
                "red",
                format!("Requires {name}, which you marked as not spoken."),
            ),
            Some("soft") => add(
                "amber",
                format!("{name} is listed as an asset or preference."),
            ),
            _ => {}
        }
    }
    let office = rules["office"].as_str().unwrap_or("any");
    if office != "any" {
        let days = office_days(&text);
        let hybrid = Regex::new(r"(?i)\bhybrid\b").unwrap().is_match(&text);
        let onsite = !remote && !hybrid;
        if office == "remote" {
            if remote {
                add("green", "Remote role.".into());
            } else if hybrid || onsite {
                add(
                    "red",
                    "Office-based or hybrid, and you want remote only.".into(),
                );
            }
        } else if remote {
            add("green", "Remote role.".into());
        } else {
            let days = days.or(if onsite { Some(5) } else { None });
            if days.is_some_and(|days| days > rules["maxOfficeDays"].as_i64().unwrap_or(3)) {
                add(
                    "red",
                    format!(
                        "Needs {} office days a week; your limit is {}.",
                        days.unwrap_or_default(),
                        rules["maxOfficeDays"].as_i64().unwrap_or(3)
                    ),
                );
            } else if let Some(days) = days {
                add(
                    "green",
                    format!("Office days ({days}) are within your limit."),
                );
            } else {
                add(
                    "amber",
                    "Hybrid, but the office days are not stated. Ask.".into(),
                );
            }
        }
    }
    if let Some(min) = p["minSalary"].as_f64()
        && let Some(max) = salary_max
    {
        if max < min * 0.7 {
            add("red", "Advertised pay is well below your minimum.".into());
        } else if max < min {
            add(
                "amber",
                "Advertised pay is slightly below your minimum (currencies are not converted)."
                    .into(),
            );
        }
    }
    let level = if reasons.iter().any(|r| r["level"] == "red") {
        "red"
    } else if reasons.iter().any(|r| r["level"] == "amber") {
        "amber"
    } else {
        "green"
    };
    let headline = match level {
        "red" => "Probably not worth applying",
        "amber" => "Check these first",
        _ => "Looks good to apply",
    };
    (
        level.into(),
        json!({"headline":headline,"reasons":reasons}).to_string(),
    )
}

#[derive(Deserialize)]
struct ManualJob {
    title: Option<String>,
    employer: Option<String>,
    location: Option<String>,
    country: Option<String>,
    remote: Option<bool>,
    url: Option<String>,
    description: Option<String>,
    posted_at: Option<String>,
    #[serde(rename = "postedAt")]
    posted_at_camel: Option<String>,
    #[serde(rename = "sharedBy")]
    shared_by: Option<String>,
    #[serde(rename = "sharedNote")]
    shared_note: Option<String>,
}
fn insert_manual(app: &App, b: ManualJob) -> ApiResult<String> {
    let title = b
        .title
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect::<String>();
    let employer = b
        .employer
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect::<String>();
    if title.is_empty() || employer.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Title and company are required.".into(),
        ));
    }
    let id = format!("manual:{}", Uuid::new_v4().simple());
    let location = b
        .location
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect::<String>();
    let country = b
        .country
        .unwrap_or_default()
        .chars()
        .take(50)
        .collect::<String>();
    let remote = b.remote.unwrap_or(false)
        || Regex::new(r"(?i)\bremote\b")
            .unwrap()
            .is_match(&format!("{location} {title}"));
    // Only ordinary web links are stored (never javascript:, data:, file: ...).
    let url = b
        .url
        .unwrap_or_default()
        .trim()
        .chars()
        .take(1000)
        .collect::<String>();
    let url = Url::parse(&url)
        .ok()
        .filter(|u| ["http", "https"].contains(&u.scheme()) && u.host_str().is_some())
        .map(|_| url)
        .unwrap_or_default();
    let description = b
        .description
        .unwrap_or_default()
        .chars()
        .take(20000)
        .collect::<String>();
    let now = now_iso();
    let posted = b
        .posted_at
        .or(b.posted_at_camel)
        .unwrap_or_else(|| now.clone());
    db(app, |c| {
        c.execute("INSERT INTO jobs(id,source,title,employer,location,country,remote,url,apply_url,description,posted_at,found_at,status,validation_status,validation_reasons) VALUES(?1,'manual',?2,?3,?4,?5,?6,?7,?7,?8,?9,?10,'shortlisted','unverified',?11)",
        params![id,title,employer,location,country,remote as i64,url,description,posted,now,json!(["Added by you manually, check it is still open"]).to_string()])?;
        if let Some(by) = b.shared_by.filter(|x| !x.trim().is_empty()) {
            c.execute(
                "UPDATE jobs SET shared_by=?1,shared_note=?2 WHERE id=?3",
                params![
                    by.chars().take(80).collect::<String>(),
                    b.shared_note
                        .unwrap_or_default()
                        .chars()
                        .take(600)
                        .collect::<String>(),
                    id
                ],
            )?;
        }
        event(
            c,
            "manual_added",
            Some(&id),
            json!({"title":title,"employer":employer}),
        );
        let p = profile(c);
        let selected: Vec<String> = setting_json(c, "regions", vec![]);
        let (score, hits, _) = location_score(&location, &country, remote, &p, &selected);
        let _ = score;
        let target = match_target_employer(&employer, &location);
        let sp = sponsor_signal(&description, target.as_deref());
        let verdict = verdict_level(
            &p,
            &format!("{location} {country}"),
            remote,
            &description,
            Some("unverified"),
            Some("low"),
            false,
            Some(&sp.to_string()),
            target.as_deref(),
            None,
        );
        c.execute("UPDATE jobs SET region=?1,sponsorship=?2,target_list=?3,ghost_risk='low',ghost_reasons='[]',verdict=?4,verdict_reasons=?5 WHERE id=?6",params![hits.join(","),sp.to_string(),target,verdict.0,verdict.1,id])?;
        Ok(())
    })?;
    Ok(id)
}
async fn add_manual(State(app): State<App>, Json(b): Json<ManualJob>) -> ApiResult<Json<Value>> {
    let id = insert_manual(&app, b)?;
    let scoring = score_manual_job(&app, &id).await;
    Ok(Json(json!({
        "id":id,
        "scored":scoring.is_ok(),
        "score":scoring.as_ref().ok(),
        "message":scoring.err()
    })))
}

async fn score_manual_job(app: &App, id: &str) -> Result<i64, String> {
    if !gemini::has_any_provider(app) {
        return Err(
            "Job saved, but AI scoring is unavailable: add an AI provider in Settings.".into(),
        );
    }
    let profile = current_profile(app).map_err(|error| error.1)?;
    let cv = profile["cvText"].as_str().unwrap_or_default();
    if cv.trim().is_empty() {
        return Err("Job saved, but AI scoring needs a CV in Profile.".into());
    }
    let job = db(app, |conn| {
        conn.query_row(
            "SELECT title,employer,location,country,remote,description FROM jobs WHERE id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)? != 0,
                    row.get::<_, String>(5)?,
                ))
            },
        )
    })
    .map_err(|error| error.1)?;
    let (title, employer, location, country, remote, description) = job;
    let selected = db(app, |conn| {
        Ok(setting_json::<Vec<String>>(conn, "regions", vec![]))
    })
    .map_err(|error| error.1)?;
    let title_score = title_score(&title, &profile);
    let (location_score, _, _) = location_score(&location, &country, remote, &profile, &selected);
    let target = match_target_employer(&employer, &location);
    let employer_score = if target.is_some() { 100 } else { 50 };
    let salary_score = 50;
    let breakdown = json!({
        "skills":null,
        "title":title_score,
        "location":location_score,
        "employer":employer_score,
        "salary":salary_score
    });
    let quick_score = ((title_score as f64 * 0.20
        + location_score as f64 * 0.15
        + employer_score as f64 * 0.10
        + salary_score as f64 * 0.10)
        / 0.55)
        .round();
    db(app, |conn| {
        conn.execute(
            "UPDATE jobs SET prescore=?1,final_score=?1,breakdown=?2 WHERE id=?3",
            params![quick_score, breakdown.to_string(), id],
        )?;
        Ok(())
    })
    .map_err(|error| error.1)?;
    let prompt = format!(
        "Compare this job against the candidate CV. Return JSON with skills (0 to 100), reason, gaps (array). Do not invent experience.\nCV: {cv}\nJob: {title} at {employer}\nDescription: {description}"
    );
    let output = generate(app, &prompt, true, "Pasted-job scoring", true).await?;
    let fit = parse_json_loose(&output)
        .ok_or_else(|| "Job saved, but the AI returned invalid scoring data.".to_owned())?;
    let skills = fit["skills"].as_f64().unwrap_or(0.0).clamp(0.0, 100.0);
    let final_score = (skills * 0.45
        + title_score as f64 * 0.20
        + location_score as f64 * 0.15
        + employer_score as f64 * 0.10
        + salary_score as f64 * 0.10)
        .round();
    let gaps = fit["gaps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("; ");
    let reason = format!(
        "{}{}",
        fit["reason"].as_str().unwrap_or(""),
        if gaps.is_empty() {
            String::new()
        } else {
            format!(" Gaps: {gaps}.")
        }
    );
    let mut breakdown = breakdown;
    breakdown["skills"] = json!(skills);
    db(app, |conn| {
        conn.execute(
            "UPDATE jobs SET breakdown=?1,ai_reason=?2,final_score=?3 WHERE id=?4",
            params![breakdown.to_string(), reason, final_score, id],
        )?;
        Ok(())
    })
    .map_err(|error| error.1)?;
    Ok(final_score as i64)
}

fn private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => {
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_multicast()
                || v.octets()[0] == 0
                || v.octets()[0] >= 224
                || (v.octets()[0] == 100 && (64..=127).contains(&v.octets()[1]))
        }
        std::net::IpAddr::V6(v) => {
            v.is_loopback()
                || v.is_unique_local()
                || v.is_unicast_link_local()
                || v.is_unspecified()
                || v.is_multicast()
                || v.to_ipv4_mapped()
                    .is_some_and(|x| private_ip(std::net::IpAddr::V4(x)))
        }
    }
}
/// Read a response body but stop after `max` bytes, so a huge or endless page can never
/// fill the computer's memory. Compressed bodies are counted after decompression.
const PAGE_MAX_BYTES: usize = 1_500_000;
const API_MAX_BYTES: usize = 4_000_000;

async fn read_capped(
    mut response: reqwest::Response,
    max: usize,
    budget: StdDuration,
) -> Result<(Vec<u8>, bool), String> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut out: Vec<u8> = Vec::with_capacity(max.min(64 * 1024));
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let chunk = timeout(left, response.chunk())
            .await
            .map_err(|_| "Page request timed out.".to_string())?
            .map_err(|_| "Could not read the page.".to_string())?;
        let Some(chunk) = chunk else {
            return Ok((out, false));
        };
        let room = max - out.len();
        if chunk.len() >= room {
            out.extend_from_slice(&chunk[..room]);
            return Ok((out, true));
        }
        out.extend_from_slice(&chunk);
    }
}

async fn safe_page(app: &App, raw: &str, task: &str) -> Result<(u16, String, String), String> {
    let service = Url::parse(raw)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "invalid URL".into());
    let audit_id = outbound_start(app, &service, task, false, 0)?;
    let result = safe_page_inner(raw).await;
    outbound_finish(
        app,
        audit_id,
        if result.is_ok() { "success" } else { "failed" },
    )?;
    result
}

async fn safe_page_inner(raw: &str) -> Result<(u16, String, String), String> {
    let mut url = Url::parse(raw).map_err(|_| "Invalid URL.".to_string())?;
    for _ in 0..5 {
        if !["http", "https"].contains(&url.scheme())
            || url.username() != ""
            || url.password().is_some()
        {
            return Err("Only public HTTP or HTTPS links are supported.".into());
        }
        let host = url.host_str().ok_or("URL has no host.")?.to_owned();
        if host.eq_ignore_ascii_case("localhost")
            || host.ends_with(".localhost")
            || host.ends_with(".local")
        {
            return Err("Private-network URLs are blocked.".into());
        }
        let port = url.port_or_known_default().ok_or("Invalid URL port.")?;
        let resolved = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            vec![ip]
        } else {
            tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| "Could not resolve the public host.".to_string())?
                .map(|a| a.ip())
                .collect::<Vec<_>>()
        };
        if resolved.is_empty() || resolved.iter().any(|ip| private_ip(*ip)) {
            return Err("Private-network URLs are blocked.".into());
        }
        let address = resolved[0];
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(StdDuration::from_secs(8))
            .user_agent(concat!("Crawlboard/", env!("CARGO_PKG_VERSION")))
            .resolve(&host, std::net::SocketAddr::new(address, port))
            .build()
            .map_err(|e| e.to_string())?;
        let response = timeout(
            StdDuration::from_secs(8),
            client
                .get(url.clone())
                .header("accept", "text/html,application/xhtml+xml")
                .send(),
        )
        .await
        .map_err(|_| "Page request timed out.".to_string())?
        .map_err(|_| "Could not fetch the page.".to_string())?;
        let status = response.status();
        if status.is_redirection() {
            let loc = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("Page redirect did not include a destination.")?;
            url = url
                .join(loc)
                .map_err(|_| "Invalid redirect URL.".to_string())?;
            continue;
        }
        let kind = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("text/html")
            .to_ascii_lowercase();
        if !(kind.starts_with("text/")
            || kind.contains("html")
            || kind.contains("xml")
            || kind.contains("json"))
        {
            return Err("That link is not a web page (it is a download or an image).".into());
        }
        let (bytes, _cut) =
            read_capped(response, PAGE_MAX_BYTES, StdDuration::from_secs(8)).await?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        return Ok((status.as_u16(), url.to_string(), text));
    }
    Err("Too many redirects.".into())
}
fn is_aggregator_source(source: &str) -> bool {
    matches!(source, "wwr" | "remotive") || source.starts_with("adzuna:")
}
fn normalized_page_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn source_listing_problem(
    source: &str,
    status: u16,
    final_url: &str,
    page: &str,
    title: &str,
) -> Option<(bool, String)> {
    if status == 404 || status == 410 {
        return Some((true, format!("The source listing returned HTTP {status}.")));
    }
    if !(200..300).contains(&status) {
        return Some((false, format!("The source listing returned HTTP {status}.")));
    }
    if source == "wwr" {
        if let Ok(url) = Url::parse(final_url) {
            let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
            let path = url.path().trim_end_matches('/');
            if (host == "weworkremotely.com" || host.ends_with(".weworkremotely.com"))
                && !path
                    .to_ascii_lowercase()
                    .strip_prefix("/remote-jobs/")
                    .is_some_and(|slug| !slug.is_empty())
            {
                return Some((
                    true,
                    "We Work Remotely redirected away from this job listing.".into(),
                ));
            }
        }
    }
    let title = normalized_page_text(title);
    let page = normalized_page_text(page);
    if title.len() >= 5 && !page.contains(&title) {
        return Some((
            false,
            "The destination page does not show this job title, so it was not opened.".into(),
        ));
    }
    None
}
fn strip_html(s: &str) -> String {
    // The Rust regex engine has no back-references, so <script> and <style> are
    // handled by two separate patterns (compiled once, not on every call).
    static SCRIPT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<script[^>]*>.*?</script>").unwrap());
    static STYLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<style[^>]*>.*?</style>").unwrap());
    static BREAKS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>|</(p|li|h\d|div)>").unwrap());
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    let no_script = SCRIPT.replace_all(s, " ");
    let no_style = STYLE.replace_all(&no_script, " ");
    let breaks = BREAKS.replace_all(&no_style, "\n");
    let tags = TAGS.replace_all(&breaks, " ");
    tags.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
#[derive(Deserialize)]
struct LinkIn {
    url: Option<String>,
    text: Option<String>,
    #[serde(rename = "sharedBy")]
    shared_by: Option<String>,
    #[serde(rename = "sharedNote")]
    shared_note: Option<String>,
}
/// Sites whose terms forbid automated access. Crawlboard never opens these for you:
/// open the job in your own browser, copy the text and paste it into Crawlboard.
fn paste_only_site(raw: &str) -> Option<&'static str> {
    // Brand names are matched as whole parts of the host name, so every country version
    // (indeed.co.uk, ae.indeed.com, linkedin.com.au ...) is covered.
    const BRANDS: &[(&str, &str)] = &[
        ("linkedin", "LinkedIn"),
        ("glassdoor", "Glassdoor"),
        ("naukri", "Naukri"),
        ("naukrigulf", "Naukrigulf"),
        ("indeed", "Indeed"),
        ("facebook", "Facebook"),
        ("instagram", "Instagram"),
        ("twitter", "X"),
        ("tiktok", "TikTok"),
        ("threads", "Threads"),
        ("reddit", "Reddit"),
        ("youtube", "YouTube"),
        ("whatsapp", "WhatsApp"),
    ];
    // Short link domains that cannot be matched by brand name.
    const SHORT: &[(&str, &str)] = &[
        ("lnkd.in", "LinkedIn"),
        ("fb.com", "Facebook"),
        ("fb.me", "Facebook"),
        ("x.com", "X"),
        ("t.co", "X"),
        ("wa.me", "WhatsApp"),
        ("t.me", "Telegram"),
        ("youtu.be", "YouTube"),
    ];
    let host = Url::parse(raw.trim())
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if let Some((_, n)) = SHORT
        .iter()
        .find(|(d, _)| host == *d || host.ends_with(&format!(".{d}")))
    {
        return Some(n);
    }
    host.split('.')
        .find_map(|label| BRANDS.iter().find(|(b, _)| *b == label).map(|(_, n)| *n))
}
async fn add_from_link(State(app): State<App>, Json(b): Json<LinkIn>) -> ApiResult<Json<Value>> {
    let url = b.url.unwrap_or_default().trim().to_string();
    let mut text = b.text.unwrap_or_default();
    if text.trim().is_empty() && !url.is_empty() {
        if let Some(site) = paste_only_site(&url) {
            return Err(ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "Crawlboard does not open {site} pages for you, because their rules do not allow automated access. Open the job in your own browser, copy the job text and paste it in the text box. The link is saved with the job."
                ),
            ));
        }
        let (status, _, page) = safe_page(&app, &url, "Pasted-job page fetch")
            .await
            .map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e))?;
        if status != 200 {
            return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY,"Could not open that link (sites like LinkedIn and Indeed need a login). Paste the job text instead.".into()));
        }
        text = strip_html(&page);
    }
    if text.trim().chars().count() < 200 {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "There is not enough text to read. Paste the full job description.".into(),
        ));
    }
    let prompt = format!(
        "Extract the job posting from this page text. Reply as JSON: {{\"title\": string, \"employer\": string, \"location\": string, \"remote\": boolean, \"description\": string}}. Use empty strings when unknown; never invent facts.\n\nPAGE TEXT:\n{}",
        text.chars().take(14000).collect::<String>()
    );
    let output = generate(&app, &prompt, true, "Pasted-job extraction", false)
        .await
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e))?;
    let parsed = parse_json_loose(&output).ok_or(ApiError(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Could not read job details from that text.".into(),
    ))?;
    let title = parsed["title"].as_str().unwrap_or("").trim();
    let employer = parsed["employer"].as_str().unwrap_or("").trim();
    if title.is_empty() || employer.is_empty() {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Could not tell the job title and company from that text.".into(),
        ));
    }
    let job = ManualJob {
        title: Some(title.into()),
        employer: Some(employer.into()),
        location: parsed["location"].as_str().map(str::to_string),
        country: None,
        remote: parsed["remote"].as_bool(),
        url: Some(url),
        description: parsed["description"]
            .as_str()
            .map(str::to_string)
            .or(Some(text.chars().take(5000).collect())),
        posted_at: None,
        posted_at_camel: None,
        shared_by: b.shared_by,
        shared_note: b.shared_note,
    };
    let id = insert_manual(&app, job)?;
    let scoring = score_manual_job(&app, &id).await;
    Ok(Json(json!({
        "id":id,
        "scored":scoring.is_ok(),
        "score":scoring.as_ref().ok(),
        "message":scoring.err()
    })))
}
fn parse_json_loose(s: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return Some(v);
    }
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    serde_json::from_str(&s[start..=end]).ok()
}
fn query_row_json(conn: &Connection, sql: &str, id: &str) -> rusqlite::Result<Option<Value>> {
    let mut st = conn.prepare(sql)?;
    let names = st.column_names().map(|s| s.to_string()).collect::<Vec<_>>();
    st.query_row([id], |r| {
        let mut m = serde_json::Map::new();
        for (i, k) in names.iter().enumerate() {
            let v: rusqlite::types::Value = r.get(i)?;
            let value = match v {
                rusqlite::types::Value::Null => Value::Null,
                rusqlite::types::Value::Integer(n) => json!(n),
                rusqlite::types::Value::Real(n) => json!(n),
                rusqlite::types::Value::Text(s) => {
                    if [
                        "sponsorship",
                        "breakdown",
                        "validation_reasons",
                        "ghost_reasons",
                        "verdict_reasons",
                    ]
                    .contains(&k.as_str())
                    {
                        serde_json::from_str(&s).unwrap_or(json!(s))
                    } else {
                        json!(s)
                    }
                }
                rusqlite::types::Value::Blob(_) => Value::Null,
            };
            m.insert(k.clone(), value);
        }
        if let Some(v) = m.get("remote").and_then(Value::as_i64) {
            m.insert("remote".into(), json!(v != 0));
        }
        if let Some(v) = m.get("scam_flag").and_then(Value::as_i64) {
            m.insert("scam_flag".into(), json!(v != 0));
        }
        Ok(Value::Object(m))
    })
    .optional()
}
async fn job_detail(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Json<Value>> {
    let result = db(&app, |c| {
        let job = query_row_json(c, "SELECT * FROM jobs WHERE id=?1", &id)?;
        let Some(job) = job else { return Ok(None) };
        let mut docs = serde_json::Map::new();
        let mut st = c.prepare("SELECT kind,content FROM documents WHERE job_id=?1")?;
        for r in st.query_map([&id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })? {
            let (k, v) = r?;
            docs.insert(k, json!(v));
        }
        let mut reminders = Vec::new();
        let mut st =
            c.prepare("SELECT job_id,n,due,done FROM reminders WHERE job_id=?1 ORDER BY n")?;
        for r in st.query_map([&id],|r|Ok(json!({"job_id":r.get::<_,String>(0)?,"n":r.get::<_,i64>(1)?,"due":r.get::<_,String>(2)?,"done":r.get::<_,i64>(3)?!=0})))?{reminders.push(r?);}
        Ok(Some(json!({"job":job,"docs":docs,"reminders":reminders})))
    })?;
    result
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "Not found".into()))
}
async fn check_source_listing(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let listing = db(&app, |c| {
        c.query_row(
            "SELECT source,url,title FROM jobs WHERE id=?1",
            [&id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
    })?
    .ok_or(ApiError(StatusCode::NOT_FOUND, "Not found".into()))?;
    let (source, url, title) = listing;
    if url.trim().is_empty() {
        let message = "No job-posting URL is recorded for this job.";
        record_link_check(&app, &id, "source", "unavailable", message)?;
        return Ok(Json(json!({"available":false,"message":message})));
    }
    if let Some(site) = paste_only_site(&url) {
        let message = format!(
            "Crawlboard does not fetch {site}. Open the posting yourself and verify it manually."
        );
        record_link_check(&app, &id, "source", "unavailable", &message)?;
        return Ok(Json(json!({"available":false,"message":message})));
    }
    let (status, final_url, page) = match safe_page(&app, &url, "Job listing check").await {
        Ok(page) => page,
        Err(error) => {
            let message = format!("Could not safely verify the source listing: {error}");
            record_link_check(&app, &id, "source", "failed", &message)?;
            return Ok(Json(json!({
                "available": false,
                "message": message
            })));
        }
    };
    if let Some((expired, message)) =
        source_listing_problem(&source, status, &final_url, &page, &title)
    {
        if expired {
            let reasons = json!([message]).to_string();
            db(&app, |c| {
                c.execute(
                    "UPDATE jobs SET status='expired',validation_status='failed',validation_reasons=?1 WHERE id=?2 AND status IN ('new','shortlisted')",
                    params![reasons, id],
                )
            })?;
        }
        record_link_check(&app, &id, "source", "failed", &message)?;
        return Ok(Json(
            json!({"available":false,"message":message,"expired":expired}),
        ));
    }
    record_link_check(
        &app,
        &id,
        "source",
        "verified",
        "The page responded and its text matched the job title. This does not confirm the employer's identity or that the role is still accepting applications.",
    )?;
    Ok(Json(json!({
        "available":true,
        "url":final_url,
        "message":"The page responded and its text matched the job title. This does not confirm the employer's identity or that the role is still accepting applications."
    })))
}
async fn check_application_target(
    State(app): State<App>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let target = db(&app, |c| {
        c.query_row(
            "SELECT source,apply_url,title FROM jobs WHERE id=?1",
            [&id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
    })?
    .ok_or(ApiError(StatusCode::NOT_FOUND, "Not found".into()))?;
    let (source, url, title) = target;
    if url.is_empty() || is_aggregator_source(&source) {
        let message = "Crawlboard has no employer application link for this listing.";
        record_link_check(&app, &id, "application", "unavailable", message)?;
        return Ok(Json(json!({
            "available": false,
            "message": message
        })));
    }
    if let Some(site) = paste_only_site(&url) {
        let message = format!(
            "Crawlboard does not fetch {site}. Open the application page yourself and verify it manually."
        );
        record_link_check(&app, &id, "application", "unavailable", &message)?;
        return Ok(Json(json!({"available":false,"message":message})));
    }
    let (status, final_url, page) = match safe_page(&app, &url, "Application link check").await {
        Ok(page) => page,
        Err(error) => {
            let message = format!("Could not safely verify the application page: {error}");
            record_link_check(&app, &id, "application", "failed", &message)?;
            return Ok(Json(json!({
                "available": false,
                "message": message
            })));
        }
    };
    if let Some((_, message)) = source_listing_problem(&source, status, &final_url, &page, &title) {
        record_link_check(&app, &id, "application", "failed", &message)?;
        return Ok(Json(json!({"available":false,"message":message})));
    }
    record_link_check(
        &app,
        &id,
        "application",
        "verified",
        "The page responded and its text matched the job title. Confirm the employer and details before applying.",
    )?;
    Ok(Json(json!({"available":true,"url":final_url})))
}

fn record_link_check(
    app: &App,
    id: &str,
    check_type: &str,
    check_status: &str,
    message: &str,
) -> ApiResult<()> {
    let checked_at = now_iso();
    db(app, |c| {
        c.execute(
            "UPDATE jobs SET last_link_checked_at=?1,link_check_type=?2,link_check_status=?3,link_check_message=?4 WHERE id=?5",
            params![checked_at, check_type, check_status, message, id],
        )
    })?;
    Ok(())
}

#[derive(Deserialize)]
struct JobIssueReport {
    kind: String,
    note: Option<String>,
}

async fn report_job_issue(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(report): Json<JobIssueReport>,
) -> ApiResult<Json<Value>> {
    if ![
        "expired",
        "wrong_link",
        "wrong_location",
        "suspicious",
        "other",
    ]
    .contains(&report.kind.as_str())
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Choose a valid listing issue.".into(),
        ));
    }
    let note = report.note.unwrap_or_default().trim().to_owned();
    if note.chars().count() > 500 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "The note must be 500 characters or fewer.".into(),
        ));
    }
    let reported_at = now_iso();
    let changed = db(&app, |c| {
        let changed = c.execute(
            "UPDATE jobs SET report_type=?1,report_note=?2,reported_at=?3 WHERE id=?4",
            params![report.kind, note, reported_at, id],
        )?;
        if changed > 0 {
            event(
                c,
                "job_issue_reported",
                Some(&id),
                json!({"kind":report.kind,"note":note}),
            );
        }
        Ok(changed)
    })?;
    if changed == 0 {
        return Err(ApiError(StatusCode::NOT_FOUND, "Not found".into()));
    }
    Ok(Json(json!({"ok":true,"reportedAt":reported_at})))
}

#[derive(Deserialize)]
struct StatusIn {
    status: String,
}
async fn job_status(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(b): Json<StatusIn>,
) -> ApiResult<Json<Value>> {
    if ![
        "new",
        "shortlisted",
        "applied",
        "interview",
        "offer",
        "rejected",
        "no_response",
        "skipped",
        "expired",
        "other_region",
        "close_match",
    ]
    .contains(&b.status.as_str())
    {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Bad status".into()));
    }
    db(&app, |c| {
        if b.status == "applied" {
            c.execute(
                "UPDATE jobs SET status='applied',applied_at=?1,followups_done=0 WHERE id=?2",
                params![now_iso(), id],
            )?;
            for n in 1..=2 {
                let due = clock::iso_in_days(n * 7);
                c.execute(
                    "INSERT OR IGNORE INTO reminders(job_id,n,due,done) VALUES(?1,?2,?3,0)",
                    params![id, n, due],
                )?;
            }
        } else {
            c.execute(
                "UPDATE jobs SET status=?1 WHERE id=?2",
                params![b.status, id],
            )?;
        }
        event(c, "status", Some(&id), json!({"status":b.status}));
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
async fn reminder_done(
    State(app): State<App>,
    Path((id, n)): Path<(String, i64)>,
) -> ApiResult<Json<Value>> {
    db(&app, |c| {
        c.execute(
            "UPDATE reminders SET done=1 WHERE job_id=?1 AND n=?2",
            params![id, n],
        )?;
        c.execute(
            "UPDATE jobs SET followups_done=MIN(2,followups_done+1) WHERE id=?1",
            [id],
        )?;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
fn email_ok(s: &str) -> bool {
    Regex::new(r#"^[^\s@,;<>"'()]{1,64}@[^\s@,;<>"'()]{1,120}\.[^\s@,;<>"'()]{2,24}$"#)
        .unwrap()
        .is_match(s)
}
fn clean_line(s: &str, max: usize) -> String {
    Regex::new(r"[\x00-\x1f\x7f]+")
        .unwrap()
        .replace_all(s, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}
fn encoded(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}
#[derive(Deserialize)]
struct FriendIn {
    name: Option<String>,
    email: Option<String>,
}
async fn friends(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| {
        let mut s = c.prepare("SELECT id,name,email FROM friends ORDER BY name COLLATE NOCASE")?;
        Ok(Value::Array(s.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"email":r.get::<_,String>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?))
    })?))
}
async fn add_friend(State(app): State<App>, Json(b): Json<FriendIn>) -> ApiResult<Json<Value>> {
    let name = clean_line(b.name.as_deref().unwrap_or(""), 80);
    let email = clean_line(b.email.as_deref().unwrap_or(""), 190).to_lowercase();
    if name.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Type your friend's name.".into(),
        ));
    }
    if !email_ok(&email) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "That email address does not look right.".into(),
        ));
    }
    // A duplicate email is reported as `false` so the person gets a clear message.
    let added = db(&app, |c| {
        match c.execute(
            "INSERT INTO friends(name,email,created_at) VALUES(?1,?2,?3)",
            params![name, email, now_iso()],
        ) {
            Ok(_) => Ok(true),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    })?;
    if added {
        Ok(Json(json!({"ok":true})))
    } else {
        Err(ApiError(
            StatusCode::CONFLICT,
            "That email is already in your Friends list.".into(),
        ))
    }
}
async fn delete_friend(State(app): State<App>, Path(id): Path<i64>) -> ApiResult<Json<Value>> {
    db(&app, |c| {
        c.execute("DELETE FROM friends WHERE id=?1", [id])?;
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
struct ShareIn {
    #[serde(rename = "friendId")]
    friend_id: Option<i64>,
    email: Option<String>,
    note: Option<String>,
}
async fn share_draft(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(b): Json<ShareIn>,
) -> ApiResult<Json<Value>> {
    let result = db(&app, |c| {
        let job = c
            .query_row(
                "SELECT title,employer,location,url FROM jobs WHERE id=?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((title, employer, location, url)) = job else {
            return Ok(None);
        };
        let friend = b.friend_id.and_then(|fid| {
            c.query_row("SELECT name,email FROM friends WHERE id=?1", [fid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()
            .ok()
            .flatten()
        });
        let to = friend
            .as_ref()
            .map(|f| f.1.clone())
            .unwrap_or_else(|| b.email.clone().unwrap_or_default());
        let to = if email_ok(&to) { to } else { String::new() };
        let first = clean_line(friend.as_ref().map(|f| f.0.as_str()).unwrap_or(""), 40)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        let subject = format!(
            "Job idea: {} at {}",
            clean_line(&title, 120),
            clean_line(&employer, 120)
        )
        .chars()
        .take(150)
        .collect::<String>();
        let link = Url::parse(&url)
            .ok()
            .filter(|u| ["http", "https"].contains(&u.scheme()))
            .map(|u| u.to_string())
            .unwrap_or_default();
        let note = b
            .note
            .clone()
            .unwrap_or_default()
            .chars()
            .take(600)
            .collect::<String>();
        let body = format!(
            "Hi {},\n\nI came across this job and thought of you:\n\n{} at {}\n{}{}\n\n{}\n\nPlease check the posting yourself before you apply. Jobs close and some listings are not real.\n\nSent from my own email. Nothing here is automatic.",
            if first.is_empty() { "there" } else { &first },
            clean_line(&title, 120),
            clean_line(&employer, 120),
            if location.is_empty() {
                String::new()
            } else {
                format!("Where: {}\n", clean_line(&location, 120))
            },
            if link.is_empty() {
                "(No link available. Search the title and company.)".into()
            } else {
                format!("Link: {link}")
            },
            note
        );
        let gmail = format!(
            "https://mail.google.com/mail/?view=cm&fs=1{}&su={}&body={}",
            if to.is_empty() {
                String::new()
            } else {
                format!("&to={}", encoded(&to))
            },
            encoded(&subject),
            encoded(&body)
        );
        let mailto = format!(
            "mailto:{}?subject={}&body={}",
            if to.is_empty() {
                String::new()
            } else {
                encoded(&to)
            },
            encoded(&subject),
            encoded(&body)
        );
        event(
            c,
            "share_drafted",
            Some(&id),
            json!({"to":if to.is_empty(){"none"}else{"friend"}}),
        );
        Ok(Some(
            json!({"to":to,"subject":subject,"body":body,"gmailUrl":gmail,"mailtoUrl":mailto}),
        ))
    })?;
    result
        .map(Json)
        .ok_or(ApiError(StatusCode::NOT_FOUND, "Not found".into()))
}

async fn job_kit(
    State(app): State<App>,
    Path((id, kind)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let job = db(&app, |c| {
        query_row_json(c, "SELECT * FROM jobs WHERE id=?1", &id)
    })?
    .ok_or(ApiError(StatusCode::NOT_FOUND, "Not found".into()))?;
    let p = current_profile(&app)?;
    let (label, prompt, json_mode) = match kind.as_str() {
        "cover_letter" => (
            "cover_letter",
            format!(
                "Write a concise, truthful cover letter for this role. Use only facts from the candidate CV and job description. Candidate profile: {}. CV: {}. Job: {} at {}, location {}, description: {}",
                p["name"],
                p["cvText"],
                job["title"],
                job["employer"],
                job["location"],
                job["description"]
            ),
            false,
        ),
        "tailored_cv" => (
            "tailored_cv",
            format!(
                "Tailor the candidate CV for this job without inventing experience. Return JSON with headline, summary, highlights (array), keywords (array). CV: {}. Job: {} at {}. Description: {}",
                p["cvText"], job["title"], job["employer"], job["description"]
            ),
            true,
        ),
        "interview_prep" => (
            "interview_prep",
            format!(
                "Create interview preparation for {} at {} based on the candidate CV and job description. Be concise and never invent CV facts. CV: {}. Job description: {}",
                job["title"], job["employer"], p["cvText"], job["description"]
            ),
            false,
        ),
        "contacts" => (
            "contacts",
            format!(
                "Suggest role-appropriate public contact-finding strategies and a short LinkedIn connection note for {} at {}. Return JSON array of objects with label and value. Do not invent personal contact data.",
                job["title"], job["employer"]
            ),
            true,
        ),
        "answers" => (
            "answers",
            format!(
                "Draft short answers to common application questions for this job using only the supplied CV. Return JSON array of objects with label and value. CV: {}. Job: {} at {}. Description: {}",
                p["cvText"], job["title"], job["employer"], job["description"]
            ),
            true,
        ),
        _ => return Err(ApiError(StatusCode::BAD_REQUEST, "Unknown document".into())),
    };
    let cv_included = matches!(
        kind.as_str(),
        "cover_letter" | "tailored_cv" | "interview_prep" | "answers"
    );
    let content = generate(
        &app,
        &prompt,
        json_mode,
        "Job document generation",
        cv_included,
    )
    .await
    .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e))?;
    let content = if json_mode {
        parse_json_loose(&content)
            .map(|v| v.to_string())
            .ok_or(ApiError(
                StatusCode::BAD_REQUEST,
                "The model returned invalid JSON. Please try again.".into(),
            ))?
    } else {
        content
    };
    db(&app, |c| {
        c.execute("INSERT INTO documents(job_id,kind,content,created_at) VALUES(?1,?2,?3,?4) ON CONFLICT(job_id,kind) DO UPDATE SET content=excluded.content,created_at=excluded.created_at",params![id,label,content,now_iso()])?;
        Ok(())
    })?;
    Ok(Json(json!({"content":content})))
}
#[derive(Deserialize)]
struct ToIn {
    to: Option<String>,
}
async fn followup(
    State(app): State<App>,
    Path((id, n)): Path<(String, i64)>,
    Json(b): Json<ToIn>,
) -> ApiResult<Json<Value>> {
    let job = db(&app, |c| {
        query_row_json(c, "SELECT * FROM jobs WHERE id=?1", &id)
    })?
    .ok_or(ApiError(StatusCode::NOT_FOUND, "Not found".into()))?;
    let p = current_profile(&app)?;
    if !gemini::has_any_provider(&app) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Add an AI provider key in Settings first.".into(),
        ));
    }
    let n = if n == 2 { 2 } else { 1 };
    let kind = format!("followup_{n}");
    let existing = db(&app, |c| {
        c.query_row(
            "SELECT content FROM documents WHERE job_id=?1 AND kind=?2",
            params![id, kind],
            |r| r.get::<_, String>(0),
        )
        .optional()
    })?;
    let draft = if let Some(raw) = existing {
        serde_json::from_str::<Value>(&raw).map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Saved follow-up draft is invalid.".into(),
            )
        })?
    } else {
        let prompt = format!(
            "Write a polite, concise follow-up email number {} after applying. Return JSON with subject and body. Never claim facts not provided. Candidate: {}. Role: {} at {}. Job URL: {}",
            n, p["name"], job["title"], job["employer"], job["url"]
        );
        let out = generate(&app, &prompt, true, "Follow-up draft", false)
            .await
            .map_err(|e| ApiError(StatusCode::BAD_REQUEST, e))?;
        let d = parse_json_loose(&out).ok_or(ApiError(
            StatusCode::BAD_REQUEST,
            "The model returned invalid JSON.".into(),
        ))?;
        db(&app, |c| {
            c.execute(
                "INSERT INTO documents(job_id,kind,content,created_at) VALUES(?1,?2,?3,?4)",
                params![id, kind, d.to_string(), now_iso()],
            )?;
            Ok(())
        })?;
        d
    };
    let subject = draft["subject"].as_str().unwrap_or("").to_string();
    let body = draft["body"].as_str().unwrap_or("").to_string();
    let to =
        b.to.unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>();
    let to = if email_ok(&to) { to } else { String::new() };
    Ok(Json(
        json!({"subject":subject,"body":body,"gmailUrl":format!("https://mail.google.com/mail/?view=cm&fs=1{}&su={}&body={}",if to.is_empty(){String::new()}else{format!("&to={}",encoded(&to))},encoded(&subject),encoded(&body)),"note":"Draft only. Crawlboard never sends email. Open it in Gmail, review, and press Send yourself."}),
    ))
}
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

async fn print_cv(State(app): State<App>, Path(id): Path<String>) -> ApiResult<Response> {
    let result = db(&app, |c| {
        let job = query_row_json(c, "SELECT * FROM jobs WHERE id=?1", &id)?;
        let cv = c
            .query_row(
                "SELECT content FROM documents WHERE job_id=?1 AND kind='tailored_cv'",
                [&id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(job.zip(cv))
    })?;
    let Some((job, raw)) = result else {
        return Ok((StatusCode::NOT_FOUND, "Create the tailored CV first.").into_response());
    };
    let p = current_profile(&app)?;
    let t = parse_json_loose(&raw).unwrap_or_default();
    let esc = |v: &Value| html_escape(v.as_str().unwrap_or(""));
    let highlights = t["highlights"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| format!("<li>{}</li>", esc(x)))
        .collect::<String>();
    let keywords = t["keywords"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|k| esc(&Value::String(k.to_string())))
        .collect::<Vec<_>>()
        .join(" | ");
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><title>{} - CV for {}</title><style>body{{font:14px/1.5 Calibri,Arial,sans-serif;max-width:780px;margin:30px auto;color:#111}}h1{{margin:0}}h2{{border-bottom:1px solid #999;margin-top:22px;font-size:15px;text-transform:uppercase}}pre{{white-space:pre-wrap;font:inherit}}@media print{{button{{display:none}}}}</style><button id="print-btn">Print / Save as PDF</button><h1>{}</h1><div>{} | {} | {} | {}</div><h2>{}</h2><p>{}</p><h2>Key highlights for this role</h2><ul>{}</ul><h2>Keywords</h2><p>{}</p><h2>Full CV</h2><pre>{}</pre><script src="/print.js"></script>"#,
        esc(&json!(p["name"])),
        esc(&job["employer"]),
        esc(&p["name"]),
        esc(&p["email"]),
        esc(&p["phone"]),
        esc(&p["city"]),
        esc(&p["linkedin"]),
        esc(&t["headline"]),
        esc(&t["summary"]),
        highlights,
        keywords,
        esc(&p["cvText"])
    );
    let mut res = html.into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    Ok(res)
}

async fn events(State(app): State<App>) -> ApiResult<Json<Value>> {
    Ok(Json(db(&app, |c| {
        let mut s =
            c.prepare("SELECT ts,type,job_id,detail FROM events ORDER BY id DESC LIMIT 200")?;
        Ok(Value::Array(s.query_map([],|r|Ok(json!({"ts":r.get::<_,String>(0)?,"type":r.get::<_,String>(1)?,"job_id":r.get::<_,Option<String>>(2)?,"detail":serde_json::from_str::<Value>(&r.get::<_,String>(3)?).unwrap_or(json!({}))})))?.collect::<rusqlite::Result<Vec<_>>>()?))
    })?))
}
fn csv_cell(v: &str) -> String {
    let safe = if v.starts_with(['=', '+', '-', '@']) {
        format!("'{v}")
    } else {
        v.to_string()
    };
    if safe.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}
fn export_csv(app: &App, query: &str) -> ApiResult<String> {
    db(app, |c| {
        let mut s = c.prepare(query)?;
        let cols = s.column_names().map(|x| x.to_string()).collect::<Vec<_>>();
        let mut output = String::new();
        let mut first = true;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            if first {
                output.push_str(&cols.join(","));
                output.push_str("\r\n");
                first = false;
            }
            let mut row = Vec::new();
            for i in 0..cols.len() {
                let v: rusqlite::types::Value = r.get(i)?;
                let text = match v {
                    rusqlite::types::Value::Null => String::new(),
                    rusqlite::types::Value::Integer(n) => n.to_string(),
                    rusqlite::types::Value::Real(n) => n.to_string(),
                    rusqlite::types::Value::Text(s) => s,
                    rusqlite::types::Value::Blob(_) => String::new(),
                };
                row.push(csv_cell(&text));
            }
            output.push_str(&row.join(","));
            output.push_str("\r\n");
        }
        Ok(output)
    })
}
async fn export_jobs(State(app): State<App>) -> ApiResult<Response> {
    let body = export_csv(
        &app,
        "SELECT id,status,employer,title,location,country,source,posted_at,found_at,final_score,prescore,validation_status,ghost_risk,scam_flag,target_list,applied_at,followups_done,url FROM jobs ORDER BY found_at DESC",
    )?;
    let mut res = body.into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"crawlboard-jobs.csv\""),
    );
    Ok(res)
}
async fn export_events(State(app): State<App>) -> ApiResult<Response> {
    let body = export_csv(&app, "SELECT ts,type,job_id,detail FROM events ORDER BY id")?;
    let mut res = body.into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    res.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"crawlboard-events.csv\""),
    );
    Ok(res)
}
async fn cleanup_preview(State(app): State<App>) -> ApiResult<Json<Value>> {
    let cut = clock::iso_in_days(-app.max_age_days);
    Ok(Json(db(&app, |c| {
        let expire:i64=c.query_row("SELECT COUNT(*) FROM jobs WHERE history_override=0 AND status IN ('new','other_region','close_match') AND ((posted_at IS NOT NULL AND posted_at<?1) OR found_at<?1)",[&cut],|r|r.get(0))?;
        Ok(json!({"toExpire":expire,"toDelete":0}))
    })?))
}
async fn cleanup(State(app): State<App>) -> ApiResult<Json<Value>> {
    let expired = db(&app, |c| {
        let n = expire_old_jobs(c, app.max_age_days)?;
        event(c, "cleanup", None, json!({"expired":n,"deleted":0}));
        Ok(n)
    })?;
    Ok(Json(json!({"expired":expired,"deleted":0})))
}

fn expire_old_jobs(conn: &Connection, max_age_days: i64) -> rusqlite::Result<usize> {
    let cutoff = clock::iso_in_days(-max_age_days);
    conn.execute(
        "UPDATE jobs SET status='expired' WHERE history_override=0 AND status IN ('new','other_region','close_match') AND ((posted_at IS NOT NULL AND posted_at<?1) OR found_at<?1)",
        [&cutoff],
    )
}

#[derive(Clone, Debug)]
struct RawJob {
    source: String,
    id: String,
    title: String,
    employer: String,
    location: String,
    country: String,
    remote: bool,
    url: String,
    apply_url: String,
    description: String,
    salary_min: Option<f64>,
    salary_max: Option<f64>,
    currency: String,
    posted_at: Option<String>,
    live: bool,
}
fn vstr(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}
fn iso_date(s: &str) -> Option<String> {
    clock::normalize_date(s)
}
fn guess_country(l: &str) -> String {
    let l = l.to_lowercase();
    if Regex::new(r"(?i)canada|, on\b|ontario|toronto|vancouver|montreal|montréal|calgary|ottawa|british columbia|alberta|quebec|nova scotia|halifax|new brunswick|newfoundland|st\. john|winnipeg|manitoba|saskatchewan").unwrap().is_match(&l){"Canada".into()}
    else if Regex::new(r"(?i)australia|sydney|melbourne|brisbane|perth|adelaide|canberra|\bnsw\b|\bvic\b|\bqld\b").unwrap().is_match(&l){"Australia".into()}
    else if Regex::new(r"(?i)united arab emirates|\buae\b|dubai|abu dhabi|sharjah").unwrap().is_match(&l){"UAE".into()}else{String::new()}
}
fn remote_text(s: &str) -> bool {
    Regex::new(r"(?i)\bremote\b|work from home|anywhere")
        .unwrap()
        .is_match(s)
}
async fn api_json(app: &App, url: &str) -> Result<(u16, Value), String> {
    let service = Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "job source".into());
    let audit_id = outbound_start(app, &service, "Job-source fetch", false, 0)?;
    let result = async {
        let res = timeout(
            StdDuration::from_secs(12),
            app.http
                .get(url)
                .header("accept", "application/json")
                .send(),
        )
        .await
        .map_err(|_| "Request timed out".to_string())?
        .map_err(|e| e.without_url().to_string())?;
        let status = res.status().as_u16();
        let (body, cut) = read_capped(res, API_MAX_BYTES, StdDuration::from_secs(12)).await?;
        if cut {
            return Ok((status, Value::Null));
        }
        Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }
    .await;
    outbound_finish(
        app,
        audit_id,
        if result
            .as_ref()
            .is_ok_and(|(status, _)| (200..400).contains(status))
        {
            "success"
        } else {
            "failed"
        },
    )?;
    result
}
async fn scan_board(
    app: &App,
    name: &str,
    ats: &str,
    token: &str,
    country: &str,
) -> (String, Vec<RawJob>) {
    let token = urlencoding::encode(token);
    let (url, kind) = match ats {
        "greenhouse" => (
            format!("https://boards-api.greenhouse.io/v1/boards/{token}/jobs?content=true"),
            "greenhouse",
        ),
        "lever" => (
            format!("https://api.lever.co/v0/postings/{token}?mode=json"),
            "lever",
        ),
        "ashby" => (
            format!(
                "https://api.ashbyhq.com/posting-api/job-board/{token}?includeCompensation=true"
            ),
            "ashby",
        ),
        _ => return ("error".into(), vec![]),
    };
    let mut res = api_json(app, &url).await;
    let first_status = res.as_ref().map(|x| x.0).unwrap_or(0);
    if kind == "greenhouse"
        && first_status == 200
        && res
            .as_ref()
            .is_ok_and(|(_, v)| v["jobs"].as_array().is_none())
    {
        res = api_json(
            app,
            &format!("https://boards-api.greenhouse.io/v1/boards/{token}/jobs"),
        )
        .await;
    }
    let Ok((status, data)) = res else {
        return ("busy".into(), vec![]);
    };
    let status_text = if status == 404 {
        "not_found"
    } else if status == 429 || status >= 500 || status == 0 {
        "busy"
    } else if status != 200 {
        "error"
    } else if (kind == "lever" && data.as_array().is_none())
        || (kind != "lever" && data["jobs"].as_array().is_none())
    {
        "too_large"
    } else {
        "ok"
    };
    if status_text != "ok" {
        return (status_text.into(), vec![]);
    }
    let arr = if kind == "lever" {
        data.as_array()
    } else {
        data["jobs"].as_array()
    }
    .unwrap();
    let mut out = Vec::new();
    for j in arr {
        let (id, title, location, url, apply, description, date, remote) = match kind {
            "greenhouse" => {
                let loc = vstr(&j["location"], "name");
                let u = vstr(j, "absolute_url");
                (
                    j["id"].as_i64().map(|x| x.to_string()).unwrap_or_default(),
                    vstr(j, "title"),
                    loc,
                    u.clone(),
                    u,
                    strip_html(&vstr(j, "content")),
                    iso_date(&vstr(j, "first_published"))
                        .or_else(|| iso_date(&vstr(j, "updated_at"))),
                    false,
                )
            }
            "lever" => {
                let loc = j["categories"]["allLocations"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| vstr(&j["categories"], "location"));
                let u = vstr(j, "hostedUrl");
                let apply = vstr(j, "applyUrl");
                let d = if !vstr(j, "descriptionPlain").is_empty() {
                    vstr(j, "descriptionPlain")
                } else {
                    strip_html(&vstr(j, "description"))
                };
                (
                    vstr(j, "id"),
                    vstr(j, "text"),
                    loc,
                    u.clone(),
                    if apply.is_empty() { u.clone() } else { apply },
                    d,
                    iso_date(&j["createdAt"].as_i64().unwrap_or_default().to_string()),
                    vstr(j, "workplaceType") == "remote",
                )
            }
            _ => {
                if j["isListed"] == false {
                    continue;
                }
                let loc = vstr(j, "location");
                let u = vstr(j, "jobUrl");
                let apply = vstr(j, "applyUrl");
                let d = if !vstr(j, "descriptionPlain").is_empty() {
                    vstr(j, "descriptionPlain")
                } else {
                    strip_html(&vstr(j, "descriptionHtml"))
                };
                (
                    vstr(j, "id"),
                    vstr(j, "title"),
                    loc,
                    u.clone(),
                    if apply.is_empty() { u.clone() } else { apply },
                    d,
                    iso_date(&vstr(j, "publishedAt")),
                    j["isRemote"] == true,
                )
            }
        };
        let co = if country.is_empty() {
            guess_country(&location)
        } else {
            country.to_string()
        };
        out.push(RawJob {
            source: format!("{ats}:{token}"),
            id,
            title,
            employer: name.into(),
            location: location.clone(),
            country: co,
            remote: remote || remote_text(&location),
            url,
            apply_url: apply,
            description,
            salary_min: None,
            salary_max: None,
            currency: String::new(),
            posted_at: date,
            live: true,
        });
    }
    (status_text.into(), out)
}
fn strip_tags_simple(s: &str) -> String {
    strip_html(s)
}
fn country_adzuna(c: &str) -> Option<(&'static str, &'static str, &'static str)> {
    match c.to_lowercase().as_str() {
        "canada" => Some(("ca", "Canada", "CAD")),
        "australia" => Some(("au", "Australia", "AUD")),
        "united kingdom" => Some(("gb", "United Kingdom", "GBP")),
        "united states" => Some(("us", "United States", "USD")),
        "new zealand" => Some(("nz", "New Zealand", "NZD")),
        "singapore" => Some(("sg", "Singapore", "SGD")),
        _ => None,
    }
}
async fn search_adzuna(app: &App, country: &str, what: &str, where_: &str) -> Vec<RawJob> {
    let Some((code, label, currency)) = country_adzuna(country) else {
        return vec![];
    };
    let id = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "adzuna_app_id").ok().flatten())
        .or_else(|| env::var("ADZUNA_APP_ID").ok())
        .unwrap_or_default();
    let key = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "adzuna_app_key").ok().flatten())
        .or_else(|| env::var("ADZUNA_APP_KEY").ok())
        .unwrap_or_default();
    if id.is_empty() || key.is_empty() {
        return vec![];
    }
    let mut url = format!(
        "https://api.adzuna.com/v1/api/jobs/{code}/search/1?app_id={}&app_key={}&results_per_page=50&what={}&max_days_old={}&sort_by=date&content-type=application/json",
        encoded(&id),
        encoded(&key),
        encoded(what),
        app.max_age_days
    );
    if !where_.is_empty() {
        url.push_str("&where=");
        url.push_str(&encoded(where_));
    }
    let Ok((status, data)) = api_json(app, &url).await else {
        return vec![];
    };
    if status != 200 {
        return vec![];
    }
    data["results"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|j| {
            let location = vstr(&j["location"], "display_name");
            let employer = vstr(&j["company"], "display_name");
            RawJob {
                source: format!("adzuna:{code}"),
                id: j["id"]
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| j["id"].as_i64().map(|x| x.to_string()))
                    .unwrap_or_default(),
                title: strip_tags_simple(&vstr(j, "title")),
                employer: if employer.is_empty() {
                    "Unknown employer".into()
                } else {
                    employer
                },
                location: location.clone(),
                country: label.into(),
                remote: remote_text(&format!(
                    "{} {} {}",
                    vstr(j, "title"),
                    location,
                    vstr(j, "description")
                )),
                url: vstr(j, "redirect_url"),
                apply_url: String::new(),
                description: strip_tags_simple(&vstr(j, "description")),
                salary_min: j["salary_min"].as_f64(),
                salary_max: j["salary_max"].as_f64(),
                currency: currency.into(),
                posted_at: iso_date(&vstr(j, "created")),
                live: false,
            }
        })
        .collect()
}
async fn fetch_feeds(app: &App, titles: &[String]) -> Vec<RawJob> {
    let mut out = Vec::new();
    for q in titles.iter().take(2) {
        let url = format!("https://remotive.com/api/remote-jobs?search={}", encoded(q));
        if let Ok((200, data)) = api_json(app, &url).await
            && let Some(rows) = data["jobs"].as_array()
        {
            for j in rows {
                let id = j["id"].as_i64().map(|x| x.to_string()).unwrap_or_default();
                let url = vstr(j, "url");
                out.push(RawJob {
                    source: "remotive".into(),
                    id,
                    title: vstr(j, "title"),
                    employer: if vstr(j, "company_name").is_empty() {
                        "Unknown employer".into()
                    } else {
                        vstr(j, "company_name")
                    },
                    location: if vstr(j, "candidate_required_location").is_empty() {
                        "Remote".into()
                    } else {
                        vstr(j, "candidate_required_location")
                    },
                    country: String::new(),
                    remote: true,
                    url,
                    apply_url: String::new(),
                    description: strip_html(&vstr(j, "description")),
                    salary_min: None,
                    salary_max: None,
                    currency: String::new(),
                    posted_at: iso_date(&vstr(j, "publication_date")),
                    live: false,
                });
            }
        }
    }
    let audit_id = match outbound_start(app, "weworkremotely.com", "Remote job feed", false, 0) {
        Ok(id) => id,
        Err(error) => {
            eprintln!("{error}");
            update_run(
                app,
                "scan",
                "Skipped We Work Remotely because outbound activity could not be recorded".into(),
                "",
                0,
            );
            return out;
        }
    };
    let feed_response = timeout(
        StdDuration::from_secs(10),
        app.http
            .get("https://weworkremotely.com/remote-jobs.rss")
            .header("accept", "application/rss+xml,application/xml,text/xml")
            .send(),
    )
    .await;
    if let Err(error) = outbound_finish(
        app,
        audit_id,
        if feed_response
            .as_ref()
            .is_ok_and(|response| response.is_ok())
        {
            "success"
        } else {
            "failed"
        },
    ) {
        eprintln!("{error}");
    }
    if let Ok(Ok(r)) = feed_response
        && let Ok((raw, _)) = read_capped(r, API_MAX_BYTES, StdDuration::from_secs(10)).await
    {
        let xml = String::from_utf8_lossy(&raw).into_owned();
        let item_re = Regex::new(r"(?is)<item>(.*?)</item>").unwrap();
        let tag = |block: &str, name: &str| -> String {
            let re = Regex::new(&format!(r"(?is)<{name}[^>]*>(.*?)</{name}>")).unwrap();
            re.captures(block)
                .map(|c| strip_html(c.get(1).map(|m| m.as_str()).unwrap_or("")))
                .unwrap_or_default()
        };
        for cap in item_re.captures_iter(&xml) {
            let block = cap.get(1).map(|m| m.as_str()).unwrap_or("");
            let full = tag(block, "title");
            let mut p = full.splitn(2, ':');
            let first = p.next().unwrap_or("");
            let (employer, title) = if let Some(rest) = p.next() {
                (first.trim().to_string(), rest.trim().to_string())
            } else {
                ("Unknown employer".into(), full.clone())
            };
            let url = tag(block, "link");
            let id = if tag(block, "guid").is_empty() {
                url.clone()
            } else {
                tag(block, "guid")
            };
            if !title.is_empty() && !url.is_empty() {
                out.push(RawJob {
                    source: "wwr".into(),
                    id,
                    title,
                    employer,
                    location: "Remote".into(),
                    country: String::new(),
                    remote: true,
                    url,
                    apply_url: String::new(),
                    description: tag(block, "description"),
                    salary_min: None,
                    salary_max: None,
                    currency: String::new(),
                    posted_at: iso_date(&tag(block, "pubDate")),
                    live: false,
                });
            }
        }
    }
    out
}

fn update_run(app: &App, stage: &str, message: String, key: &str, delta: usize) {
    if let Ok(mut r) = app.run.lock() {
        r.stage = stage.into();
        r.message = message;
        if delta > 0 {
            *r.counts.entry(key.into()).or_default() += delta;
        }
    }
}
fn log_jsonl(app: &App, kind: &str, id: Option<&str>, detail: &Value) {
    if let Ok(c) = app.db.lock() {
        event(&c, kind, id, detail.clone());
    }
    let path = app.data_dir.join("logs").join("events.jsonl");
    let mut value = serde_json::Map::new();
    value.insert("ts".into(), json!(now_iso()));
    value.insert("type".into(), json!(kind));
    value.insert("jobId".into(), json!(id));
    if let Some(m) = detail.as_object() {
        for (k, v) in m {
            value.insert(k.clone(), v.clone());
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write;
        let _ = writeln!(f, "{}", Value::Object(value));
    }
}
async fn run_pipeline(app: App) {
    let started = now_iso();
    let run_id = db(&app, |c| {
        c.execute(
            "INSERT INTO runs(started,status) VALUES(?1,'running')",
            [&started],
        )?;
        Ok(c.last_insert_rowid())
    })
    .unwrap_or(0);
    log_jsonl(&app, "run_started", None, &json!({"runId":run_id}));
    let p = app
        .db
        .lock()
        .ok()
        .map(|c| profile(&c))
        .unwrap_or_else(empty_profile);
    let titles = p["targetTitles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    update_run(
        &app,
        "scan",
        "Reading company job boards and job APIs".into(),
        "",
        0,
    );
    let companies = db(&app, |c| {
        let mut s = c.prepare("SELECT id,name,ats,token,country FROM companies WHERE active=1")?;
        s.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
    })
    .unwrap_or_default();
    let mut raw = Vec::new();
    for (id, name, ats, token, country) in companies {
        let (status, jobs) = scan_board(&app, &name, &ats, &token, &country).await;
        if let Ok(c) = app.db.lock() {
            if let Err(error) = record_company_check(&c, id, &status) {
                eprintln!("could not record job-board health: {error}");
            }
        }
        update_run(
            &app,
            "scan",
            format!(
                "Read {} company boards ({} jobs so far)",
                companies_count(&app),
                raw.len() + jobs.len()
            ),
            if status == "ok" {
                "companies_ok"
            } else {
                "companies_failed"
            },
            usize::from(status == "ok"),
        );
        raw.extend(jobs);
    }
    let places = db(&app, |c| {
        Ok(setting_json::<Vec<Value>>(c, "search_places", vec![]))
    })
    .unwrap_or_default();
    let mut adzuna_targets = if places.is_empty() {
        vec![
            ("canada".to_string(), String::new()),
            ("australia".to_string(), String::new()),
        ]
    } else {
        places
            .iter()
            .filter_map(|p| {
                let c = p["country"].as_str()?.to_lowercase();
                country_adzuna(&c)?;
                Some((c, p["city"].as_str().unwrap_or("").to_string()))
            })
            .collect()
    };
    adzuna_targets.dedup();
    for (country, city) in adzuna_targets {
        for title in titles.iter().take(6) {
            let found = search_adzuna(&app, &country, title, &city).await;
            let n = found.len();
            raw.extend(found);
            update_run(
                &app,
                "scan",
                format!(
                    "Searching {city} {country}: {title} ({} jobs so far)",
                    raw.len()
                ),
                "adzuna_jobs",
                n,
            );
        }
    }
    let feeds_enabled =
        db(&app, |c| Ok(setting_json::<bool>(c, "feeds_enabled", true))).unwrap_or(true);
    let last = db(&app, |c| {
        Ok(setting(c, "feeds_last")?
            .and_then(|x| x.parse::<i64>().ok())
            .unwrap_or(0))
    })
    .unwrap_or(0);
    if feeds_enabled && clock::now_ms() - last > 3 * 60 * 60 * 1000 {
        update_run(&app, "scan", "Reading remote job feeds".into(), "", 0);
        let feedjobs = fetch_feeds(&app, &titles).await;
        let n = feedjobs.len();
        raw.extend(feedjobs);
        let _ = db(&app, |c| {
            set_setting(c, "feeds_last", &clock::now_ms().to_string())
        });
        update_run(
            &app,
            "scan",
            format!("Read remote feeds ({n} jobs)"),
            "feed_jobs",
            n,
        );
    }
    let selected = db(&app, |c| {
        Ok(setting_json::<Vec<String>>(c, "regions", vec![]))
    })
    .unwrap_or_default();
    let mut known = HashSet::new();
    if let Ok(c) = app.db.lock()
        && let Ok(mut s) = c.prepare("SELECT employer,title,country FROM jobs")
        && let Ok(rows) = s.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
    {
        for row in rows.flatten() {
            known.insert(dedupe(&row.0, &row.1, &row.2));
        }
    }
    update_run(
        &app,
        "import",
        format!("Filtering {} jobs for your titles and places", raw.len()),
        "",
        0,
    );
    let mut to_insert = Vec::new();
    let mut hidden = 0;
    for j in raw {
        let id = format!("{}:{}", j.source, j.id);
        let exists = db(&app, |c| {
            c.query_row("SELECT 1 FROM jobs WHERE id=?1", [&id], |_| Ok(()))
                .optional()
        });
        let exists = exists.unwrap_or_else(|error| {
            eprintln!("could not check existing job {id}: {}", error.1);
            Some(())
        });
        if exists.is_some() {
            if let Err(error) = db(&app, |c| {
                c.execute(
                    "UPDATE jobs SET last_run_id=?1 WHERE id=?2",
                    params![run_id, id],
                )
            }) {
                eprintln!("could not update latest search for job {id}: {}", error.1);
            }
            continue;
        }
        let ts = title_score(&j.title, &p);
        if ts == 0 || ts < 35 {
            continue;
        }
        let key = dedupe(&j.employer, &j.title, &j.country);
        if !known.insert(key) {
            continue;
        }
        let (loc_score, hits, in_scope) =
            location_score(&j.location, &j.country, j.remote, &p, &selected);
        let region = hits.join(",");
        let state = if !in_scope {
            "other_region"
        } else if ts < 50 {
            "close_match"
        } else {
            "new"
        };
        if state != "new" {
            hidden += 1;
        }
        to_insert.push((j, id, state, region, loc_score, ts));
    }
    let found = now_iso();
    let inserted=db(&app,|c|{
      let mut inserted=0usize;
      for(j,id,status,region,_,_)in &to_insert{
        inserted+=c.execute("INSERT OR IGNORE INTO jobs(id,source,title,employer,location,country,remote,url,apply_url,description,salary_min,salary_max,currency,posted_at,found_at,status,region,last_run_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
          params![id,j.source,j.title,j.employer,j.location,j.country,j.remote as i64,j.url,j.apply_url,j.description.chars().take(20000).collect::<String>(),j.salary_min,j.salary_max,j.currency,j.posted_at,found,status,region,run_id])?;
      }Ok(inserted)
    })    .unwrap_or(0);
    update_run(
        &app,
        "import",
        format!("Imported {inserted} jobs; saved {hidden} close or out-of-region matches"),
        "hidden_jobs",
        hidden,
    );
    let new_ids = to_insert
        .iter()
        .filter(|x| x.2 == "new")
        .map(|x| x.1.clone())
        .collect::<Vec<_>>();
    update_run(
        &app,
        "validate",
        format!(
            "Checking {} new jobs are recent and still open",
            new_ids.len()
        ),
        "new_jobs",
        inserted,
    );
    for (j, id, _, _, loc_score, ts) in to_insert.iter().filter(|x| x.2 == "new") {
        let age = j.posted_at.as_ref().and_then(|s| clock::age_days(s));
        let vstatus = if age.is_some_and(|days| days > app.max_age_days) {
            "failed"
        } else if j.live && age.is_some() {
            "verified"
        } else {
            "unverified"
        };
        let validation_reasons = if vstatus == "failed" {
            vec![format!(
                "Posted {} days ago (limit {} days)",
                age.unwrap_or_default(),
                app.max_age_days
            )]
        } else if age.is_none() {
            vec!["Posting date unknown; could not confirm it is under the age limit".into()]
        } else if j.live {
            vec!["Read live from the employer's own job system".into()]
        } else {
            vec!["Could not confirm the posting is still open; check it yourself".into()]
        };
        if let Ok(c) = app.db.lock() {
            let _=c.execute("UPDATE jobs SET validation_status=?1,validation_reasons=?2,status=CASE WHEN ?1='failed' THEN 'expired' ELSE status END WHERE id=?3",params![vstatus,json!(validation_reasons).to_string(),id]);
        }
        let (seen_count, first_seen) = db(&app, |c| {
            c.query_row(
                "SELECT COUNT(*),MIN(found_at) FROM jobs WHERE employer=?1 AND title=?2 AND id!=?3",
                params![j.employer, j.title, id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
            )
        })
        .unwrap_or((0, None));
        let oldest_seen_days = first_seen.as_deref().and_then(clock::age_days);
        let mut ghost_points = 0;
        let mut ghost_reasons = Vec::new();
        let description = j.description.to_lowercase();
        let title = j.title.to_lowercase();
        let ghost_phrases = [
            "talent pool",
            "talent community",
            "future opportunities",
            "future openings",
            "evergreen",
            "pipeline of candidates",
            "we are always looking",
            "general application",
            "expression of interest",
            "multiple locations",
        ];
        if let Some(phrase) = ghost_phrases
            .iter()
            .find(|phrase| description.contains(**phrase) || title.contains(**phrase))
        {
            ghost_points += 2;
            ghost_reasons.push(format!(
                "Wording typical of a talent-pool listing: \"{phrase}\""
            ));
        }
        if j.description.trim().chars().count() < 300 {
            ghost_points += 1;
            ghost_reasons.push("Very short description".to_string());
        }
        if seen_count >= 3 {
            ghost_points += 2;
            ghost_reasons.push(format!(
                "Same role by this employer already seen {seen_count} times"
            ));
        }
        if oldest_seen_days.is_some_and(|days| days > 45) {
            ghost_points += 2;
            ghost_reasons.push(format!(
                "Same role first seen {} days ago (reposted?)",
                oldest_seen_days.unwrap_or_default()
            ));
        }
        if j.location.matches(';').count() >= 4 {
            ghost_points += 1;
            ghost_reasons.push("Listed in many locations at once".to_string());
        }
        let posting_age = j.posted_at.as_deref().and_then(clock::age_days);
        if posting_age.is_some_and(|days| days > 60) {
            ghost_points += 1;
            ghost_reasons.push(format!(
                "Posting date is {} days old",
                posting_age.unwrap_or_default()
            ));
        }
        let scam_phrases = [
            "wire transfer",
            "western union",
            "pay a fee to apply",
            "registration fee",
            "send your bank details",
            "whatsapp only",
            "telegram only",
            "buy gift cards",
            "cashier's cheque",
            "no interview needed",
            "no experience needed",
        ];
        let mut scam_reasons = Vec::new();
        if let Some(phrase) = scam_phrases
            .iter()
            .find(|phrase| description.contains(**phrase))
        {
            scam_reasons.push(format!("Scam wording: \"{phrase}\""));
        }
        static FREE_MAIL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)@(gmail|yahoo|hotmail|outlook|proton|aol)\.").unwrap()
        });
        static APPLY_FREE_MAIL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\b(send|email|apply)\b.{0,40}@(gmail|yahoo|hotmail)").unwrap()
        });
        static BIG_PAY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)(\$|usd|aed|cad|aud)\s?\d{3},?\d{3}.{0,20}(per|a)\s?(month|week)")
                .unwrap()
        });
        if FREE_MAIL.is_match(&j.description) && APPLY_FREE_MAIL.is_match(&j.description) {
            scam_reasons.push("Asks you to apply through a free personal email address".into());
        }
        if BIG_PAY.is_match(&j.description) {
            scam_reasons.push("Unrealistic pay claim".into());
        }
        let bad = !scam_reasons.is_empty();
        let ghost = if ghost_points >= 4 {
            "high"
        } else if ghost_points >= 2 {
            "medium"
        } else {
            "low"
        };
        let all_check_reasons = ghost_reasons
            .iter()
            .chain(scam_reasons.iter())
            .cloned()
            .collect::<Vec<_>>();
        let target = match_target_employer(&j.employer, &j.location);
        let sp = sponsor_signal(&j.description, target.as_deref());
        let verdict = verdict_level(
            &p,
            &format!("{} {}", j.location, j.country),
            j.remote,
            &j.description,
            Some(vstatus),
            Some(ghost),
            bad,
            Some(&sp.to_string()),
            target.as_deref(),
            j.salary_max,
        );
        let employer_score = if bad {
            0
        } else {
            (if target.is_some() { 100 } else { 50 })
                - match ghost {
                    "high" => 30,
                    "medium" => 10,
                    _ => 0,
                }
        };
        let salary_top = j.salary_max.or(j.salary_min);
        let salary_score = if let (Some(min), Some(top)) = (p["minSalary"].as_f64(), salary_top) {
            if top >= min {
                100
            } else if top >= min * 0.8 {
                60
            } else {
                20
            }
        } else {
            50
        };
        let breakdown = json!({"skills":null,"title":ts,"location":loc_score,"employer":employer_score,"salary":salary_score});
        let quick = ((*ts as f64 * 0.20
            + *loc_score as f64 * 0.15
            + employer_score as f64 * 0.10
            + salary_score as f64 * 0.10)
            / 0.55)
            .round();
        if let Ok(c) = app.db.lock() {
            let _=c.execute("UPDATE jobs SET ghost_risk=?1,ghost_reasons=?2,scam_flag=?3,sponsorship=?4,target_list=?5,verdict=?6,verdict_reasons=?7,prescore=?8,breakdown=?9,final_score=?8,status=CASE WHEN ?3=1 THEN 'skipped' ELSE status END WHERE id=?10",params![ghost,json!(all_check_reasons).to_string(),bad as i64,sp.to_string(),target,verdict.0,verdict.1,quick,breakdown.to_string(),id]);
        }
    }
    update_run(&app, "ai", "Ranking the best matches".into(), "", 0);
    if !gemini::has_any_provider(&app) {
        if let Ok(mut r) = app.run.lock() {
            r.needs_you=Some("No AI provider key set. Jobs are ranked by the quick checks only. Add a provider key in Settings.".into());
            r.ai_state = Some("skipped".into());
            r.ai_note = Some("No AI provider key set".into());
        }
    } else if p["cvText"].as_str().unwrap_or("").trim().is_empty() {
        if let Ok(mut r) = app.run.lock() {
            r.needs_you = Some("Paste your CV in Profile so the AI can match skills.".into());
            r.ai_state = Some("skipped".into());
            r.ai_note = Some("No CV in Profile".into());
        }
    } else {
        let rows=db(&app,|c|{let mut s=c.prepare("SELECT id,title,employer,description,breakdown,prescore FROM jobs WHERE status='new' AND breakdown IS NOT NULL AND COALESCE(verdict,'amber')!='red' ORDER BY prescore DESC LIMIT ?1")?;s.query_map([app.ai_top_n as i64],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,f64>(5)?)))?.collect::<rusqlite::Result<Vec<_>>>() }).unwrap_or_default();
        let total = rows.len();
        let mut scored = 0usize;
        let mut failed = 0usize;
        let mut in_a_row = 0usize;
        let mut last_error = String::new();
        let gap = StdDuration::from_millis(
            env::var("CRAWLBOARD_AI_GAP_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(4500),
        );
        for (position, (id, title, employer, description, breakdown, score)) in
            rows.into_iter().enumerate()
        {
            if in_a_row >= 3 {
                break; // the AI keeps failing: stop instead of hammering it
            }
            if position > 0 {
                tokio::time::sleep(gap).await; // stay inside the free per-minute limit
            }
            update_run(
                &app,
                "ai",
                format!("Scoring job {} of {total}", position + 1),
                "",
                0,
            );
            let prompt = format!(
                "Compare this job against the candidate CV. Return JSON with skills (0 to 100), reason, gaps (array). Do not invent experience.\nCV: {}\nJob: {title} at {employer}\nDescription: {}",
                p["cvText"], description
            );
            let answer = generate(&app, &prompt, true, "Job match scoring", true).await;
            if let Err(e) = &answer {
                failed += 1;
                in_a_row += 1;
                last_error = e.clone();
            } else {
                in_a_row = 0;
            }
            if let Ok(out) = answer
                && let Some(fit) = parse_json_loose(&out)
            {
                scored += 1;
                update_run(
                    &app,
                    "ai",
                    format!("Scoring job {} of {total}", position + 1),
                    "ai_scored",
                    1,
                );
                let skills = fit["skills"].as_f64().unwrap_or(0.0).clamp(0.0, 100.0);
                let b = parse_json_loose(&breakdown).unwrap_or(json!({}));
                let final_score = (skills * 0.45
                    + b["title"].as_f64().unwrap_or(50.0) * 0.20
                    + b["location"].as_f64().unwrap_or(50.0) * 0.15
                    + b["employer"].as_f64().unwrap_or(50.0) * 0.10
                    + b["salary"].as_f64().unwrap_or(50.0) * 0.10)
                    .round();
                let gaps = fit["gaps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("; ");
                let reason = format!(
                    "{}{}",
                    fit["reason"].as_str().unwrap_or(""),
                    if gaps.is_empty() {
                        String::new()
                    } else {
                        format!(" Gaps: {gaps}.")
                    }
                );
                let mut breakdown = b;
                breakdown["skills"] = json!(skills);
                if let Ok(c) = app.db.lock() {
                    let _=c.execute("UPDATE jobs SET breakdown=?1,ai_reason=?2,final_score=?3,status=CASE WHEN ?3>=70 AND validation_status!='failed' AND COALESCE(verdict,'amber')!='red' THEN 'shortlisted' ELSE status END WHERE id=?4",params![breakdown.to_string(),reason,final_score,id]);
                }
            }
            let _ = score;
        }
        let unscored = total.saturating_sub(scored);
        if let Ok(mut r) = app.run.lock() {
            if total == 0 || unscored == 0 {
                r.ai_state = Some("ok".into());
            } else if scored == 0 {
                r.ai_state = Some("stopped".into());
                r.ai_note = Some(last_error.clone());
                r.needs_you = Some(format!(
                    "AI stopped: {last_error} The jobs keep their quick-check score. Run the search again later and only the unscored jobs are scored."
                ));
            } else {
                r.ai_state = Some("partial".into());
                r.ai_note = Some(format!("{scored} of {total} scored"));
                r.needs_you = Some(format!(
                    "AI scored {scored} of {total} jobs{} The rest keep their quick-check score; run the search again to score them.",
                    if last_error.is_empty() {
                        ".".to_string()
                    } else {
                        format!(". Last problem: {last_error}")
                    }
                ));
            }
        }
        let _ = failed;
    }
    let finish = now_iso();
    if let Ok(c) = app.db.lock() {
        let _ = expire_old_jobs(&c, app.max_age_days);
        let _ = c.execute(
            "UPDATE runs SET finished=?1,status='done' WHERE id=?2",
            params![finish, run_id],
        );
        event(&c, "run_finished", None, json!({"runId":run_id}));
    }
    if let Ok(mut r) = app.run.lock() {
        r.stage = "done".into();
        r.message = "Finished".into();
        r.running = false;
        r.finished_at = Some(finish);
    }
}
fn companies_count(app: &App) -> usize {
    app.db
        .lock()
        .ok()
        .and_then(|c| {
            c.query_row("SELECT COUNT(*) FROM companies WHERE active=1", [], |r| {
                r.get::<_, i64>(0)
            })
            .ok()
        })
        .unwrap_or(0) as usize
}
fn dedupe(employer: &str, title: &str, country: &str) -> String {
    format!("{employer}|{title}|{country}")
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '|')
        .collect()
}
fn sponsor_signal(text: &str, target: Option<&str>) -> Value {
    let positive = [
        r"(?i)visa sponsorship (is )?(available|provided|offered)",
        r"(?i)(we|company) ((will|can|do|does) )?(provide|offer|sponsor)s? ?(visa |work )?(sponsor|permit|visa)?",
        r"(?i)sponsorship (is )?(available|provided|offered)",
        r"(?i)\bLMIA\b",
        r"(?i)relocation (assistance|package|support|allowance)",
        r"(?i)(will|can) (support|assist with) (your )?(work )?(visa|permit|relocation|immigration)",
        r"(?i)atlantic immigration",
        r"(?i)open to (international|overseas) (candidates|applicants)",
    ];
    let negative = [
        r"(?i)(no|not|unable to|cannot|can't|won't|will not|do not|does not) (provide |offer |able to )?(visa )?sponsor",
        r"(?i)without (the need for )?(visa )?sponsorship",
        r"(?i)must (already )?(be|have) (legally )?(authori[sz]ed|eligible|entitled|permitted) to work",
        r"(?i)(valid|existing|current) work (permit|authori[sz]ation|visa|rights)",
        r"(?i)citizens? (or|and) permanent residents? only",
        r"(?i)\bcitizenship required\b",
        r"(?i)security clearance",
    ];
    let mut positive_text = text.to_string();
    let mut evidence = Vec::new();
    let mut negative_count = 0;
    for pattern in negative {
        let regex = Regex::new(pattern).unwrap();
        if let Some(found) = regex.find(text) {
            negative_count += 1;
            evidence.push(format!("Warning: \"{}\"", found.as_str()));
        }
        positive_text = regex.replace_all(&positive_text, " ").into_owned();
    }
    let mut positive_count = 0;
    for pattern in positive {
        if let Some(found) = Regex::new(pattern).unwrap().find(&positive_text) {
            positive_count += 1;
            evidence.push(format!("Mentions: \"{}\"", found.as_str()));
        }
    }
    if let Some(target) = target {
        evidence.push(format!("Employer is on the official list: {target}"));
    }
    let signal = if negative_count > 0 && positive_count == 0 && target.is_none() {
        "not_offered"
    } else if positive_count > 0 || target.is_some() {
        if negative_count > 0 && positive_count == 0 {
            "unknown"
        } else {
            "offered"
        }
    } else {
        "unknown"
    };
    json!({"signal":signal,"evidence":evidence,"designatedEmployer":target})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, net::IpAddr};

    fn temp_db_path() -> PathBuf {
        env::temp_dir().join(format!(
            "crawlboard-test-{}-{}.db",
            std::process::id(),
            Uuid::new_v4()
        ))
    }

    fn test_app(conn: Connection) -> App {
        App {
            db: Arc::new(Mutex::new(conn)),
            http: Client::new(),
            user: String::new(),
            password: String::new(),
            cred_hash: [0; 32],
            guard: Arc::new(security::Guard::default()),
            data_dir: PathBuf::new(),
            db_path: PathBuf::new(),
            run: Arc::new(Mutex::new(RunState::default())),
            version: env!("CARGO_PKG_VERSION"),
            max_age_days: 30,
            ai_top_n: 10,
            gemini_model: String::new(),
            cancel: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn ai_fallback_requires_an_explicit_true_setting() {
        assert!(!setting_enabled(None));
        assert!(!setting_enabled(Some("false".into())));
        assert!(!setting_enabled(Some("1".into())));
        assert!(setting_enabled(Some("true".into())));
    }

    #[tokio::test]
    async fn backup_omits_api_keys_and_restores_missing_rows_only() {
        let source_path = temp_db_path();
        let source_conn = init_db(&source_path).unwrap();
        source_conn
            .execute(
                "INSERT INTO settings(k,v) VALUES('profile','source-profile'),('gemini_key','source-secret'),('feeds_enabled','true'),('ai_fallback_enabled','true')",
                [],
            )
            .unwrap();
        source_conn
            .execute(
                "INSERT INTO jobs(id,source,title,employer,url,found_at) VALUES('shared','manual','Backup title','Source company','','2026-12-01'),('new','manual','New title','New company','','2026-12-02')",
                [],
            )
            .unwrap();
        let source_app = test_app(source_conn);
        let Json(backup) = export_backup(State(source_app.clone())).await.unwrap();
        assert!(backup["apiKeysExcluded"].as_bool().unwrap());
        assert!(
            backup["tables"]["settings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["k"] != "gemini_key" && row["k"] != "ai_fallback_enabled")
        );
        assert!(!backup.to_string().contains("source-secret"));

        let destination_path = temp_db_path();
        let destination_conn = init_db(&destination_path).unwrap();
        destination_conn
            .execute(
                "INSERT INTO settings(k,v) VALUES('profile','local-profile'),('gemini_key','local-secret')",
                [],
            )
            .unwrap();
        destination_conn
            .execute(
                "INSERT INTO jobs(id,source,title,employer,url,found_at) VALUES('shared','manual','Local title','Local company','','2026-12-03')",
                [],
            )
            .unwrap();
        let destination_app = test_app(destination_conn);
        let Json(result) = import_backup(State(destination_app.clone()), Json(backup.clone()))
            .await
            .unwrap();
        assert_eq!(result["added"]["jobs"], 1);
        let conn = destination_app.db.lock().unwrap();
        let profile: String = conn
            .query_row("SELECT v FROM settings WHERE k='profile'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let api_key: String = conn
            .query_row("SELECT v FROM settings WHERE k='gemini_key'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let new_title: String = conn
            .query_row("SELECT title FROM jobs WHERE id='new'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let shared_title: String = conn
            .query_row("SELECT title FROM jobs WHERE id='shared'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(profile, "local-profile");
        assert_eq!(api_key, "local-secret");
        assert_eq!(new_title, "New title");
        assert_eq!(shared_title, "Local title");
        assert_eq!(
            conn.query_row(
                "SELECT v FROM settings WHERE k='feeds_enabled'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "true"
        );
        drop(conn);
        drop(source_app);
        drop(destination_app);
        for path in [&source_path, &destination_path] {
            for suffix in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(format!("{}{suffix}", path.display()));
            }
        }
    }

    #[test]
    fn gemini_monthly_cap_uses_local_estimated_tokens() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        set_setting(&conn, "gemini_monthly_cap", "100").unwrap();
        conn.execute(
            "INSERT INTO outbound_calls(ts,service,task,estimated_tokens,result) VALUES(?1,'Gemini','prior task',50,'success')",
            [format!("{}T12:00:00Z", clock::today())],
        )
        .unwrap();
        let app = test_app(conn);
        assert_eq!(
            gemini_usage_values(&app.db.lock().unwrap()).unwrap(),
            (50, 100)
        );
        assert!(gemini_outbound_start(&app, "test", true, 51).is_err());
        let id = gemini_outbound_start(&app, "test", true, 50).unwrap();
        outbound_finish(&app, id, "success").unwrap();
        assert_eq!(
            gemini_usage_values(&app.db.lock().unwrap()).unwrap(),
            (100, 100)
        );
        drop(app);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn successful_company_check_resets_consecutive_failures() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        conn.execute(
            "INSERT INTO companies(name,ats,token) VALUES('Test board','greenhouse','test')",
            [],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        for _ in 0..3 {
            record_company_check(&conn, id, "busy").unwrap();
        }
        let failures: i64 = conn
            .query_row(
                "SELECT failure_count FROM companies WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failures, 3);
        record_company_check(&conn, id, "ok").unwrap();
        let failures: i64 = conn
            .query_row(
                "SELECT failure_count FROM companies WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failures, 0);
        drop(conn);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn migrates_existing_jobs_without_losing_records() {
        let path = temp_db_path();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE jobs (
                    id TEXT PRIMARY KEY, source TEXT NOT NULL, title TEXT NOT NULL DEFAULT '',
                    employer TEXT NOT NULL DEFAULT '', location TEXT NOT NULL DEFAULT '',
                    country TEXT NOT NULL DEFAULT '', remote INTEGER NOT NULL DEFAULT 0,
                    url TEXT NOT NULL DEFAULT '', apply_url TEXT NOT NULL DEFAULT '',
                    description TEXT NOT NULL DEFAULT '', salary_min REAL, salary_max REAL,
                    currency TEXT NOT NULL DEFAULT '', posted_at TEXT, found_at TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL DEFAULT 'new', validation_status TEXT, validation_reasons TEXT,
                    ghost_risk TEXT, ghost_reasons TEXT, scam_flag INTEGER NOT NULL DEFAULT 0,
                    sponsorship TEXT, target_list TEXT, prescore REAL, breakdown TEXT, ai_reason TEXT,
                    final_score REAL, applied_at TEXT, followups_done INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO jobs (id, source, status, final_score) VALUES ('legacy:1', 'legacy', 'new', 73);",
            )
            .unwrap();
        }

        let conn = init_db(&path).unwrap();
        let row: (String, i64) = conn
            .query_row(
                "SELECT id, COUNT(*) FROM jobs WHERE id='legacy:1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("legacy:1".into(), 1));
        let columns = conn
            .prepare("PRAGMA table_info(jobs)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for column in [
            "region",
            "verdict",
            "verdict_reasons",
            "shared_by",
            "shared_note",
            "last_run_id",
            "history_override",
            "report_type",
            "report_note",
            "reported_at",
            "last_link_checked_at",
            "link_check_type",
            "link_check_status",
            "link_check_message",
        ] {
            assert!(columns.iter().any(|name| name == column));
        }
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn job_passport_records_link_checks_and_local_issue_reports() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        conn.execute(
            "INSERT INTO jobs(id,source,title,employer,url,found_at) VALUES('manual:1','manual','Test role','Test employer','https://example.test/jobs/1','2026-12-05')",
            [],
        )
        .unwrap();
        let app = test_app(conn);

        assert!(
            record_link_check(
                &app,
                "manual:1",
                "application",
                "verified",
                "The page responded and the job title matched.",
            )
            .is_ok()
        );
        assert!(
            report_job_issue(
                State(app.clone()),
                Path("manual:1".into()),
                Json(JobIssueReport {
                    kind: "wrong_link".into(),
                    note: Some("The destination is a general careers page.".into()),
                }),
            )
            .await
            .is_ok()
        );

        let stored: (String, String, String, String, String, String) = app
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT link_check_type,link_check_status,link_check_message,report_type,report_note,reported_at FROM jobs WHERE id='manual:1'",
                [],
                |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?)),
            )
            .unwrap();
        assert_eq!(stored.0, "application");
        assert_eq!(stored.1, "verified");
        assert!(stored.2.contains("job title matched"));
        assert_eq!(stored.3, "wrong_link");
        assert_eq!(stored.4, "The destination is a general careers page.");
        assert!(!stored.5.is_empty());

        let query = JobQuery {
            status: Some("all".into()),
            q: None,
            region: Some("all".into()),
            verdict: None,
        };
        let listed = {
            let conn = app.db.lock().unwrap();
            job_list(&conn, &query, &[], 0, false, "2026-11-20T00:00:00Z").unwrap()
        };
        assert_eq!(listed[0]["report_type"], "wrong_link");
        let event_detail: String = app
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT detail FROM events WHERE type='job_issue_reported' ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event_detail: Value = serde_json::from_str(&event_detail).unwrap();
        assert_eq!(event_detail["kind"], "wrong_link");
        assert_eq!(
            event_detail["note"],
            "The destination is a general careers page."
        );

        assert!(
            report_job_issue(
                State(app.clone()),
                Path("manual:1".into()),
                Json(JobIssueReport {
                    kind: "invalid".into(),
                    note: None,
                }),
            )
            .await
            .is_err()
        );
        assert!(
            report_job_issue(
                State(app.clone()),
                Path("manual:1".into()),
                Json(JobIssueReport {
                    kind: "other".into(),
                    note: Some("x".repeat(501)),
                }),
            )
            .await
            .is_err()
        );
        drop(app);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn migration_removes_aggregator_links_from_application_targets() {
        let path = temp_db_path();
        {
            let conn = init_db(&path).unwrap();
            for (id, source, status, apply_url) in [
                (
                    "wwr:1",
                    "wwr",
                    "verified",
                    "https://weworkremotely.com/remote-jobs/1",
                ),
                (
                    "remotive:1",
                    "remotive",
                    "unverified",
                    "https://remotive.com/1",
                ),
                (
                    "adzuna:gb:1",
                    "adzuna:gb",
                    "verified",
                    "https://adzuna.com/1",
                ),
            ] {
                conn.execute(
                    "INSERT INTO jobs(id,source,title,employer,url,apply_url,found_at,validation_status) VALUES(?1,?2,'Test role','Test employer',?3,?3,'2026-01-01',?4)",
                    params![id, source, apply_url, status],
                )
                .unwrap();
            }
        }
        let conn = init_db(&path).unwrap();
        for id in ["wwr:1", "remotive:1", "adzuna:gb:1"] {
            let (url, apply_url, validation): (String, String, String) = conn
                .query_row(
                    "SELECT url,apply_url,validation_status FROM jobs WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert!(!url.is_empty());
            assert!(apply_url.is_empty());
            assert_eq!(validation, "unverified");
        }
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn refreshing_starter_sources_pauses_retired_boards_and_preserves_jobs_and_custom_sources() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        conn.execute(
            "INSERT INTO companies(name,ats,token,last_status) VALUES('Old starter','greenhouse','hubspot','not_found')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO companies(name,ats,token,last_status) VALUES('Custom source','greenhouse','my-custom-board','ok')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs(id,source,title,employer,url,found_at) VALUES('saved:1','manual','Saved role','Employer','https://example.test/jobs/1','2026-01-01')",
            [],
        )
        .unwrap();

        let (added, retired) = refresh_starter_sources(&conn).unwrap();
        assert_eq!(added, STARTERS.len());
        assert_eq!(retired, 1);
        let regional_sources: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM companies WHERE active=1 AND ((ats='ashby' AND token='airwallex') OR (ats='greenhouse' AND token IN ('careem','cultureamp')))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(regional_sources, 3);
        let old: (i64, String) = conn
            .query_row(
                "SELECT active,last_status FROM companies WHERE token='hubspot'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(old, (0, "retired".into()));
        let custom: (i64, String) = conn
            .query_row(
                "SELECT active,last_status FROM companies WHERE token='my-custom-board'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(custom, (1, "ok".into()));
        let saved_jobs: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs WHERE id='saved:1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(saved_jobs, 1);
        let second_refresh = refresh_starter_sources(&conn).unwrap();
        assert_eq!(second_refresh, (0, 0));
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn deal_breakers_save_persists_rules_and_rechecks_sample_jobs() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        conn.execute(
            "INSERT INTO jobs(id,source,title,employer,location,country,remote,url,found_at,status,validation_status,sponsorship) VALUES('sample:1','test','Project Manager','Sample Employer','Toronto','Canada',0,'https://example.test/jobs/1','2026-01-01','shortlisted','verified','{\"signal\":\"not_offered\"}')",
            [],
        )
        .unwrap();
        let app = test_app(conn);
        let saved = put_profile(
            State(app.clone()),
            Json(json!({"rules":{"languages":[],"office":"any","maxOfficeDays":3,"needsSponsorship":true,"rightToWorkIn":[],"skipClearance":true}})),
        )
        .await
        .ok()
        .expect("profile save should succeed")
        .0;
        assert_eq!(saved["rechecked"], 1);
        let saved_profile = get_profile(State(app.clone()))
            .await
            .ok()
            .expect("profile read should succeed")
            .0;
        assert_eq!(saved_profile["rules"]["needsSponsorship"], true);
        assert_eq!(saved_profile["rules"]["rightToWorkIn"], json!([]));
        let verdict: (String, String) = db(&app, |c| {
            c.query_row(
                "SELECT verdict,verdict_reasons FROM jobs WHERE id='sample:1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .ok()
        .expect("verdict should be persisted");
        assert_eq!(verdict.0, "red");
        assert!(verdict.1.contains("no sponsorship"));
        drop(app);
        let conn = init_db(&path).unwrap();
        let persisted = profile(&conn);
        assert_eq!(persisted["rules"]["needsSponsorship"], true);
        drop(conn);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn source_listing_check_rejects_wwr_homepage_and_non_job_pages() {
        let home = source_listing_problem(
            "wwr",
            200,
            "https://weworkremotely.com/",
            "<html><body>Remote jobs and career advice</body></html>",
            "Clinical Project Manager",
        )
        .unwrap();
        assert!(home.0);
        assert!(home.1.contains("redirected away"));

        assert!(
            source_listing_problem(
                "wwr",
                200,
                "https://weworkremotely.com/remote-jobs/clinical-project-manager",
                "<html><body>Clinical Project Manager at Ergomed</body></html>",
                "Clinical Project Manager",
            )
            .is_none()
        );
        assert!(
            source_listing_problem(
                "wwr",
                200,
                "https://weworkremotely.com/remote-jobs/clinical-project-manager",
                "<html><body>This listing is unavailable</body></html>",
                "Clinical Project Manager",
            )
            .is_some()
        );
        assert!(
            source_listing_problem(
                "wwr",
                410,
                "https://weworkremotely.com/remote-jobs/clinical-project-manager",
                "",
                "Clinical Project Manager",
            )
            .unwrap()
            .0
        );
    }

    fn add_test_job(
        conn: &Connection,
        id: &str,
        status: &str,
        found_at: &str,
        score: i64,
        region: &str,
        run_id: Option<i64>,
        history_override: bool,
    ) {
        conn.execute(
            "INSERT INTO jobs(id,source,title,employer,url,found_at,status,final_score,region,last_run_id,history_override) VALUES(?1,'test',?1,'Test','',?2,?3,?4,?5,?6,?7)",
            params![id,found_at,status,score,region,run_id,history_override as i64],
        )
        .unwrap();
    }

    #[test]
    fn active_jobs_hide_archived_statuses_old_rows_and_unselected_regions() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        conn.execute(
            "INSERT INTO runs(id,started,status) VALUES(3,'2026-12-01','done')",
            [],
        )
        .unwrap();
        add_test_job(
            &conn,
            "new-low",
            "new",
            "2026-12-03T00:00:00Z",
            50,
            "gcc",
            Some(3),
            false,
        );
        add_test_job(
            &conn,
            "new-high",
            "new",
            "2026-12-03T00:00:00Z",
            90,
            "mena",
            Some(3),
            false,
        );
        add_test_job(
            &conn,
            "old-high",
            "new",
            "2026-12-02T00:00:00Z",
            99,
            "gcc",
            Some(2),
            false,
        );
        add_test_job(
            &conn,
            "outside",
            "new",
            "2026-12-03T00:00:00Z",
            100,
            "canada",
            Some(3),
            false,
        );
        add_test_job(
            &conn,
            "expired",
            "expired",
            "2026-12-03T00:00:00Z",
            100,
            "gcc",
            Some(3),
            false,
        );
        add_test_job(
            &conn,
            "skipped",
            "skipped",
            "2026-12-03T00:00:00Z",
            100,
            "gcc",
            Some(3),
            false,
        );
        add_test_job(
            &conn,
            "other-region",
            "other_region",
            "2026-12-03T00:00:00Z",
            100,
            "canada",
            Some(3),
            false,
        );
        add_test_job(
            &conn,
            "too-old",
            "new",
            "2026-11-01T00:00:00Z",
            100,
            "gcc",
            Some(2),
            false,
        );
        add_test_job(
            &conn,
            "applied-old",
            "applied",
            "2026-11-01T00:00:00Z",
            40,
            "gcc",
            Some(2),
            false,
        );
        add_test_job(
            &conn,
            "brought-back",
            "new",
            "2026-11-01T00:00:00Z",
            30,
            "gcc",
            Some(1),
            true,
        );
        conn.execute(
            "INSERT INTO jobs(id,source,title,employer,url,found_at,status,region) VALUES('manual-paste','manual','Saved role','Employer','','2026-12-03T00:00:00Z','shortlisted','')",
            [],
        )
        .unwrap();
        expire_old_jobs(&conn, 30).unwrap();
        let brought_back_status: String = conn
            .query_row(
                "SELECT status FROM jobs WHERE id='brought-back'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(brought_back_status, "new");

        let query = JobQuery {
            status: Some(String::new()),
            q: None,
            region: Some("selected".into()),
            verdict: None,
        };
        let rows = job_list(
            &conn,
            &query,
            &["gcc".into(), "mena".into()],
            3,
            false,
            "2026-11-20T00:00:00Z",
        )
        .unwrap();
        let rows = rows.as_array().unwrap();
        let ids = rows
            .iter()
            .map(|job| job["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "new-high",
                "new-low",
                "old-high",
                "applied-old",
                "brought-back",
                "manual-paste"
            ]
        );
        assert!(rows[0]["newThisSearch"].as_bool().unwrap());
        assert!(!rows[2]["newThisSearch"].as_bool().unwrap());

        let any_region = JobQuery {
            region: Some("all".into()),
            ..query.clone()
        };
        let any_rows = job_list(
            &conn,
            &any_region,
            &["gcc".into(), "mena".into()],
            3,
            false,
            "2026-11-20T00:00:00Z",
        )
        .unwrap();
        assert!(
            any_rows
                .as_array()
                .unwrap()
                .iter()
                .any(|job| job["id"] == "outside")
        );
        let one_region = JobQuery {
            region: Some("gcc".into()),
            ..query.clone()
        };
        let gcc_rows = job_list(
            &conn,
            &one_region,
            &["gcc".into(), "mena".into()],
            3,
            false,
            "2026-11-20T00:00:00Z",
        )
        .unwrap();
        let gcc_ids = gcc_rows
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(gcc_ids.contains(&"new-low"));
        assert!(!gcc_ids.contains(&"new-high"));
        assert!(!gcc_ids.contains(&"outside"));

        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn history_keeps_expired_and_aged_jobs_without_deleting_applied_jobs() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        add_test_job(
            &conn,
            "expired-recent",
            "expired",
            "2026-12-03T00:00:00Z",
            10,
            "gcc",
            None,
            false,
        );
        add_test_job(
            &conn,
            "aged-shortlisted",
            "shortlisted",
            "2026-11-01T00:00:00Z",
            80,
            "canada",
            None,
            false,
        );
        add_test_job(
            &conn,
            "aged-applied",
            "applied",
            "2026-11-01T00:00:00Z",
            90,
            "gcc",
            None,
            false,
        );
        add_test_job(
            &conn,
            "aged-interview",
            "interview",
            "2026-11-01T00:00:00Z",
            95,
            "gcc",
            None,
            false,
        );
        add_test_job(
            &conn,
            "aged-offer",
            "offer",
            "2026-11-01T00:00:00Z",
            100,
            "gcc",
            None,
            false,
        );
        add_test_job(
            &conn,
            "restored",
            "new",
            "2026-11-01T00:00:00Z",
            70,
            "gcc",
            None,
            true,
        );
        conn.execute(
            "INSERT INTO documents(job_id,kind,content,created_at) VALUES('aged-shortlisted','cover_letter','retained','2026-11-01')",
            [],
        )
        .unwrap();

        let query = JobQuery {
            status: None,
            q: None,
            region: Some("all".into()),
            verdict: None,
        };
        let rows = job_list(&conn, &query, &[], 0, true, "2026-11-20T00:00:00Z").unwrap();
        let ids = rows
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["expired-recent"]);
        let active_rows = job_list(
            &conn,
            &JobQuery {
                status: Some("active".into()),
                ..query.clone()
            },
            &[],
            0,
            false,
            "2026-11-20T00:00:00Z",
        )
        .unwrap();
        assert!(
            active_rows
                .as_array()
                .unwrap()
                .iter()
                .any(|job| job["id"] == "aged-shortlisted")
        );
        assert_eq!(
            restore_history_job(&conn, "aged-shortlisted", "2026-11-20T00:00:00Z").unwrap(),
            0
        );
        let restored: (String, i64) = conn
            .query_row(
                "SELECT status,history_override FROM jobs WHERE id='aged-shortlisted'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(restored, ("shortlisted".into(), 0));
        let document: String = conn
            .query_row(
                "SELECT content FROM documents WHERE job_id='aged-shortlisted' AND kind='cover_letter'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(document, "retained");
        assert_eq!(
            restore_history_job(&conn, "expired-recent", "2026-11-20T00:00:00Z").unwrap(),
            1
        );
        let expired_restored: String = conn
            .query_row(
                "SELECT status FROM jobs WHERE id='expired-recent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(expired_restored, "new");
        assert_eq!(
            restore_history_job(&conn, "aged-applied", "2026-11-20T00:00:00Z").unwrap(),
            0
        );

        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn expiration_changes_status_but_never_deletes_jobs_or_documents() {
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        add_test_job(
            &conn,
            "old-shortlisted",
            "shortlisted",
            "2026-01-01T00:00:00Z",
            80,
            "gcc",
            None,
            false,
        );
        conn.execute(
            "INSERT INTO documents(job_id,kind,content,created_at) VALUES('old-shortlisted','cover_letter','saved','2026-01-01')",
            [],
        )
        .unwrap();
        add_test_job(
            &conn,
            "old-new",
            "new",
            "2026-01-01T00:00:00Z",
            70,
            "gcc",
            None,
            false,
        );
        assert_eq!(expire_old_jobs(&conn, 30).unwrap(), 1);
        let row: (String, i64) = conn
            .query_row(
                "SELECT status,(SELECT COUNT(*) FROM documents WHERE job_id='old-shortlisted') FROM jobs WHERE id='old-shortlisted'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("shortlisted".into(), 1));
        let expired: String = conn
            .query_row("SELECT status FROM jobs WHERE id='old-new'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(expired, "expired");

        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn blocks_private_network_addresses() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "192.168.1.1",
            "169.254.2.3",
            "100.64.1.2",
            "::1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(private_ip(address.parse::<IpAddr>().unwrap()), "{address}");
        }
        assert!(!private_ip("8.8.8.8".parse().unwrap()));
        assert!(!private_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn csv_escapes_spreadsheet_formulas_and_quotes() {
        assert_eq!(csv_cell("=SUM(1,2)"), "\"'=SUM(1,2)\"");
        assert_eq!(csv_cell("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_cell("ordinary"), "ordinary");
    }

    #[test]
    fn title_scoring_respects_excluded_titles() {
        let profile = empty_profile();
        assert_eq!(title_score("Senior Project Manager", &profile), 100);
        assert_eq!(title_score("Project Coordinator", &profile), 0);
    }

    #[test]
    fn title_needs_a_key_word_not_just_manager() {
        let p = empty_profile();
        // The case that slipped through in v0.4.0: "manager" alone gave 50%.
        for t in [
            "Manager, Corporate Accounting (7 month contract)",
            "Marketing Manager",
            "Account Manager",
            "Senior Accounting Manager",
            "Operations Manager",
            "Software Engineer",
        ] {
            assert!(title_score(t, &p) < 50, "{t} -> {}", title_score(t, &p));
        }
        for t in [
            "Senior Project Manager",
            "Project Manager",
            "Technical Program Manager",
            "Delivery Manager - Banking",
            "IT Project Manager (Contract)",
            "Programme Manager",
        ] {
            assert!(title_score(t, &p) >= 70, "{t} -> {}", title_score(t, &p));
        }
        // A user who targets only "manager" keeps the old behaviour.
        let mut only_manager = empty_profile();
        only_manager["targetTitles"] = json!(["manager"]);
        assert_eq!(title_score("Marketing Manager", &only_manager), 100);
    }

    #[test]
    fn matches_designated_employers_only_in_listed_regions() {
        assert_eq!(
            match_target_employer("Avalon Holographics Inc.", "St. John's, Newfoundland")
                .as_deref(),
            Some("AIP-designated employer (Newfoundland and Labrador)")
        );
        assert_eq!(
            match_target_employer("Avalon Holographics Inc.", "Toronto, Ontario"),
            None
        );
        assert_eq!(match_target_employer("Avalon Holographics Inc.", ""), None);
        assert_eq!(
            match_target_employer("Avalon Support Holographics Inc.", "Newfoundland"),
            None
        );
    }

    #[test]
    fn sponsorship_checks_keep_negative_wording_from_becoming_positive() {
        assert_eq!(
            sponsor_signal("We do not provide visa sponsorship.", None)["signal"],
            "not_offered"
        );
        assert_eq!(
            sponsor_signal("Visa sponsorship is available.", None)["signal"],
            "offered"
        );
    }

    fn test_secret_init() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            unsafe { env::set_var("CRAWLBOARD_SECRET", "unit-test-passphrase-123456") };
            secret::init(&env::temp_dir()).unwrap();
        });
    }

    #[test]
    fn api_keys_are_encrypted_in_the_database() {
        test_secret_init();
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        let key = "AIzaSyTESTKEY1234567890abcdefghijklmnop";
        set_setting(&conn, "openrouter_key", "or-test-key-123456789").unwrap();
        set_setting(&conn, "nvidia_key", "nv-test-key-123456789").unwrap();
        assert!(has_ai_provider_key(&conn).unwrap());
        set_setting(&conn, "gemini_key", key).unwrap();
        let raw: String = conn
            .query_row("SELECT v FROM settings WHERE k='gemini_key'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            raw.starts_with("enc1:") && !raw.contains("AIza"),
            "stored: {raw}"
        );
        assert_eq!(setting(&conn, "gemini_key").unwrap().as_deref(), Some(key));
        for (setting_key, secret_value) in [
            ("openrouter_key", "or-test-key-123456789"),
            ("nvidia_key", "nv-test-key-123456789"),
        ] {
            let raw: String = conn
                .query_row("SELECT v FROM settings WHERE k=?1", [setting_key], |row| {
                    row.get(0)
                })
                .unwrap();
            assert!(raw.starts_with("enc1:") && !raw.contains(secret_value));
            assert_eq!(
                setting(&conn, setting_key).unwrap().as_deref(),
                Some(secret_value)
            );
        }
        // Settings that are not secret stay readable.
        set_setting(&conn, "gemini_model", "gemini-3.8-flash").unwrap();
        let m: String = conn
            .query_row("SELECT v FROM settings WHERE k='gemini_model'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(m, "gemini-3.8-flash");
        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            if let Ok(bytes) = fs::read(format!("{}{ext}", path.display())) {
                assert!(
                    !String::from_utf8_lossy(&bytes).contains("AIzaSyTESTKEY"),
                    "key found in file{ext}"
                );
                assert!(!String::from_utf8_lossy(&bytes).contains("or-test-key-123456789"));
                assert!(!String::from_utf8_lossy(&bytes).contains("nv-test-key-123456789"));
            }
            let _ = fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[test]
    fn old_plain_text_keys_are_encrypted_at_start_and_wiped() {
        test_secret_init();
        let path = temp_db_path();
        let conn = init_db(&path).unwrap();
        let key = "AIzaSyOLDPLAINKEY234567890abcdefghijklm";
        conn.execute("INSERT INTO settings(k,v) VALUES('gemini_key',?1)", [key])
            .unwrap();
        assert_eq!(migrate_secrets(&conn).unwrap(), 1);
        assert_eq!(
            migrate_secrets(&conn).unwrap(),
            0,
            "second run changes nothing"
        );
        assert_eq!(setting(&conn, "gemini_key").unwrap().as_deref(), Some(key));
        drop(conn);
        for ext in ["", "-wal", "-shm"] {
            if let Ok(bytes) = fs::read(format!("{}{ext}", path.display())) {
                assert!(
                    !String::from_utf8_lossy(&bytes).contains("AIzaSyOLDPLAIN"),
                    "old plain text left in file{ext}"
                );
            }
            let _ = fs::remove_file(format!("{}{ext}", path.display()));
        }
    }

    #[tokio::test]
    async fn page_reads_stop_at_the_size_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n").await;
                    let chunk = vec![b'a'; 64 * 1024];
                    for _ in 0..2000 {
                        // about 128 MB if we kept reading
                        if sock
                            .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                            .await
                            .is_err()
                            || sock.write_all(&chunk).await.is_err()
                            || sock.write_all(b"\r\n").await.is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let res = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let started = std::time::Instant::now();
        let (bytes, cut) = read_capped(res, 1_000_000, StdDuration::from_secs(8))
            .await
            .unwrap();
        assert_eq!(bytes.len(), 1_000_000);
        assert!(cut);
        assert!(started.elapsed() < StdDuration::from_secs(5));
    }

    #[tokio::test]
    async fn slow_endless_pages_hit_the_time_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n").await;
            for _ in 0..100 {
                if sock.write_all(b"1\r\na\r\n").await.is_err() {
                    return;
                }
                tokio::time::sleep(StdDuration::from_millis(200)).await;
            }
        });
        let res = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let started = std::time::Instant::now();
        let out = read_capped(res, 1_000_000, StdDuration::from_secs(1)).await;
        assert!(out.is_err(), "should time out");
        assert!(started.elapsed() < StdDuration::from_secs(3));
    }

    #[test]
    fn html_escape_blocks_markup() {
        let out = html_escape(r#"<img src=x onerror=alert(1)> "quoted" 'single' & more"#);
        assert!(
            !out.contains('<') && !out.contains('>') && !out.contains('"') && !out.contains('\'')
        );
        assert!(out.contains("&amp; more"));
    }

    #[test]
    fn paste_only_sites_are_never_fetched() {
        for u in [
            "https://www.linkedin.com/jobs/view/123",
            "https://LINKEDIN.COM/jobs/view/123",
            "https://uk.linkedin.com/jobs/view/1",
            "https://www.glassdoor.com/job-listing/x",
            "https://www.naukrigulf.com/job-x",
            "https://gulf.naukri.com/x",
            "https://ae.indeed.com/viewjob?jk=1",
            "https://www.indeed.co.uk/viewjob?jk=1",
            "https://www.facebook.com/groups/1/posts/2",
            "https://x.com/someone/status/1",
            "https://linkedin.com./jobs",
            "https://linkedin.com.evil.example/x",
            "https://lnkd.in/abc",
            "https://www.youtu.be/abc",
        ] {
            assert!(paste_only_site(u).is_some(), "{u} should be paste-only");
        }
        for u in [
            "https://boards.greenhouse.io/acme/jobs/1",
            "https://careers.example.com/job/1",
            "https://notlinkedin.com/x",
            "https://example.com/?u=https://linkedin.com",
            "https://index.example.com/indeedx",
            "not a url",
        ] {
            assert!(paste_only_site(u).is_none(), "{u} should be allowed");
        }
    }

    #[test]
    fn strip_html_removes_scripts_styles_and_tags() {
        let out = strip_html(
            "<html><style>p{color:red}</style><script>alert(1)</script><p>Hello &amp; welcome</p><br>Apply now</html>",
        );
        assert_eq!(out, "Hello & welcome Apply now");
        assert_eq!(strip_html(""), "");
        // Unclosed or odd markup must not panic.
        let _ = strip_html("<script>never closed <b>bold</b>");
        let _ = strip_html("<<<>>> &&&;;; <scr<script>ipt>");
    }

    #[test]
    fn embeds_dashboard_entrypoint() {
        assert!(Assets::get("index.html").is_some());
        assert!(Assets::get("app.js").is_some());
    }
}
