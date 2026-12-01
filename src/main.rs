use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use chrono::{DateTime, Duration, Utc};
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
    net::SocketAddr,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration as StdDuration,
};
use tokio::time::{sleep, timeout};
use url::Url;
use uuid::Uuid;

#[derive(RustEmbed)]
#[folder = "public/"]
struct Assets;

#[derive(Clone)]
struct App {
    db: Arc<Mutex<Connection>>,
    http: Client,
    user: String,
    password: String,
    data_dir: PathBuf,
    run: Arc<Mutex<RunState>>,
    version: &'static str,
    max_age_days: i64,
    ai_top_n: usize,
    gemini_model: String,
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
        }
    }
}

type ApiResult<T> = Result<T, ApiError>;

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

fn setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT v FROM settings WHERE k=?1", [key], |r| r.get(0))
        .optional()
}

fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![key, value],
    )?;
    Ok(())
}

fn setting_json<T: for<'de> Deserialize<'de>>(conn: &Connection, key: &str, fallback: T) -> T {
    setting(conn, key)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(fallback)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339()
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
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
    conn.execute_batch(r#"
      CREATE TABLE IF NOT EXISTS settings (k TEXT PRIMARY KEY, v TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS companies (
        id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL,
        ats TEXT NOT NULL CHECK(ats IN ('greenhouse','lever','ashby')), token TEXT NOT NULL,
        country TEXT NOT NULL DEFAULT '', active INTEGER NOT NULL DEFAULT 1,
        last_status TEXT NOT NULL DEFAULT 'untested', last_checked TEXT, UNIQUE(ats,token)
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
        region TEXT, verdict TEXT, verdict_reasons TEXT, shared_by TEXT, shared_note TEXT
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
    "#)?;
    for (column, declaration) in [
        ("region", "TEXT"),
        ("verdict", "TEXT"),
        ("verdict_reasons", "TEXT"),
        ("shared_by", "TEXT"),
        ("shared_note", "TEXT"),
    ] {
        ensure_column(&conn, "jobs", column, declaration)?;
    }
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
    let valid = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Basic "))
        .and_then(|s| base64_decode(s))
        .and_then(|s| String::from_utf8(s).ok())
        .map(|s| s == format!("{}:{}", app.user, app.password))
        .unwrap_or(false);
    if valid {
        return next.run(req).await;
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
    let conn = init_db(&db_path)?;
    let app = App {
        db: Arc::new(Mutex::new(conn)),
        http: Client::builder()
            .user_agent("Crawlboard/0.4.0")
            .timeout(StdDuration::from_secs(25))
            .build()?,
        user: env::var("CRAWLBOARD_USER")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        password: env::var("CRAWLBOARD_PASSWORD").unwrap_or_default(),
        data_dir,
        run: Arc::new(Mutex::new(RunState::default())),
        version: "0.4.0",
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
            let now = Utc::now();
            let day = now.format("%Y-%m-%d").to_string();
            let target = db(&scheduler, |c| {
                Ok(setting(c, "daily_time")?.unwrap_or_else(|| "07:00".into()))
            })
            .unwrap_or_else(|_| "07:00".into());
            let time = now.format("%H:%M").to_string();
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
        .layer(middleware::from_fn_with_state(app.clone(), auth))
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
        .route("/api/schedule", get(get_schedule).put(put_schedule))
        .route("/api/profile", get(get_profile).put(put_profile))
        .route("/api/verdicts/recompute", post(recompute_verdicts))
        .route("/api/regions", get(get_regions).put(put_regions))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/gemini/models", get(gemini_models))
        .route("/api/gemini/test", post(gemini_test))
        .route("/api/places", get(get_places).put(put_places))
        .route("/api/companies", get(companies).post(add_companies))
        .route("/api/companies/seed", post(seed_companies))
        .route("/api/companies/test", post(test_companies))
        .route("/api/companies/{id}", delete(delete_company))
        .route("/api/companies/{id}/toggle", post(toggle_company))
        .route("/api/jobs", get(jobs))
        .route("/api/jobs/manual", post(add_manual))
        .route("/api/jobs/from-link", post(add_from_link))
        .route("/api/jobs/{id}", get(job_detail))
        .route("/api/jobs/{id}/status", post(job_status))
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
        let has_key = setting(c, "gemini_key")?.unwrap_or_default().trim().len() > 0
            || env::var("GEMINI_API_KEY").unwrap_or_default().trim().len() > 0;
        let profile: Value = setting_json(c, "profile", json!({}));
        let has_profile = profile
            .get("cvText")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .len()
            > 0;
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
        json!({"run":run,"counts":counts,"verdicts":verdicts,"regions":regions,"reminders":reminders,"version":app.version,"hasKey":has_key,"hasProfile":has_profile,"companies":companies}),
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
    let ctx = app.clone();
    tokio::spawn(async move {
        run_pipeline(ctx.clone()).await;
        if let Ok(mut r) = ctx.run.lock() {
            r.running = false;
            r.finished_at.get_or_insert_with(now_iso);
        }
    });
    Ok(())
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
        .filter_map(|(id, pat)| {
            Regex::new(&format!(r"(?i)\b(?:{pat})\b"))
                .unwrap()
                .is_match(&l)
                .then(|| (*id).to_string())
        })
        .collect()
}
fn clean_regions(v: &Value) -> Vec<String> {
    let a = v.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for x in a {
        if let Some(s) = x.as_str() {
            if REGIONS.iter().any(|(id, _)| id == &s) && !out.iter().any(|v| v == s) {
                out.push(s.to_string());
                if out.len() == 2 {
                    break;
                }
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
        Ok(
            json!({"geminiKeySet":!key.trim().is_empty()||!env::var("GEMINI_API_KEY").unwrap_or_default().trim().is_empty(),"adzunaSet":!adzuna.is_empty(),"model":if saved.trim().is_empty(){if app.gemini_model.is_empty(){"gemini-3.8-flash"}else{&app.gemini_model}}else{saved.trim()},"savedModel":saved.trim(),"maxAgeDays":app.max_age_days,"aiTopN":app.ai_top_n,"feedsEnabled":setting_json(c,"feeds_enabled",true)}),
        )
    })?))
}
async fn put_settings(State(app): State<App>, Json(b): Json<Value>) -> ApiResult<Json<Value>> {
    if let Some(m) = b.get("model").and_then(Value::as_str) {
        let m = m.trim();
        if !m.is_empty()
            && (m.starts_with("AIza")
                || m.len() > 60
                || m.chars().any(char::is_whitespace)
                || !Regex::new(r"^[A-Za-z0-9._-]+$").unwrap().is_match(m))
        {
            return Err(ApiError(StatusCode::BAD_REQUEST,"The model box must hold a model name such as gemini-2.5-flash, or stay empty. If you pasted your API key there, paste it in the top box instead.".into()));
        }
    }
    db(&app, |c| {
        for (input, key, max) in [
            ("geminiKey", "gemini_key", 200),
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
        if let Some(v) = b.get("feedsEnabled").and_then(Value::as_bool) {
            set_setting(c, "feeds_enabled", &json!(v).to_string())?;
        }
        if let Some(v) = b.get("model").and_then(Value::as_str) {
            set_setting(c, "gemini_model", v.trim())?;
        }
        Ok(())
    })?;
    Ok(Json(json!({"ok":true})))
}

async fn gemini_models(State(app): State<App>) -> ApiResult<Json<Value>> {
    let key = db(&app, |c| {
        Ok(setting(c, "gemini_key")?
            .unwrap_or_else(|| env::var("GEMINI_API_KEY").unwrap_or_default()))
    })?;
    if key.is_empty() {
        return Ok(Json(
            json!({"ok":false,"models":[],"message":"No key saved yet.","inUse":app.gemini_model}),
        ));
    }
    let result = check_gemini(&app, &key).await;
    Ok(Json(
        json!({"ok":result.0,"models":result.1,"message":result.2,"inUse":current_model(&app)}),
    ))
}
async fn gemini_test(State(app): State<App>) -> ApiResult<Json<Value>> {
    match generate(&app, "Reply with the single word OK.", false).await {
        Ok(_) => Ok(Json(
            json!({"ok":true,"message":"Gemini works. Automatic retry and model fallback are enabled."}),
        )),
        Err(e) => Ok(Json(json!({"ok":false,"message":e}))),
    }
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
async fn check_gemini(app: &App, key: &str) -> (bool, Vec<String>, String) {
    let res = timeout(
        StdDuration::from_secs(25),
        app.http
            .get("https://generativelanguage.googleapis.com/v1beta/models?pageSize=200")
            .header("x-goog-api-key", key)
            .send(),
    )
    .await;
    let Ok(Ok(response)) = res else {
        return(false,vec![],"Could not reach Google within 25 seconds. Check the internet connection, VPN or company firewall.".into());
    };
    if !response.status().is_success() {
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or_default();
        let why = body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .replace(key, "***");
        return (false, vec![], format!("Google answered {status}. {why}"));
    }
    let data = response.json::<Value>().await.unwrap_or_default();
    let mut models = data["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| {
            m["supportedGenerationMethods"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "generateContent"))
        })
        .filter_map(|m| {
            m["name"]
                .as_str()
                .map(|n| n.trim_start_matches("models/").to_string())
        })
        .collect::<Vec<_>>();
    models.retain(|n| {
        n.contains("flash")
            && ![
                "lite", "image", "tts", "live", "audio", "thinking", "exp", "8b", "vision",
                "robotics", "computer", "native",
            ]
            .iter()
            .any(|x| n.contains(x))
    });
    models.sort_by(|a, b| b.cmp(a));
    models.dedup();
    if models.is_empty() {
        (
            false,
            models,
            "The key works but Google lists no text models for it.".into(),
        )
    } else {
        (true, models, "Key accepted by Google.".into())
    }
}
const GEMINI_RETRY_DELAYS_MS: [u64; 2] = [500, 1000];

fn retryable_gemini_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn fallback_gemini_status(status: StatusCode) -> bool {
    retryable_gemini_status(status) || status == StatusCode::NOT_FOUND
}

fn fallback_gemini_model<'a>(models: &'a [String], current: &str) -> Option<&'a str> {
    models
        .iter()
        .find(|candidate| candidate.as_str() != current)
        .map(String::as_str)
}

fn gemini_error(status: StatusCode, data: &Value, key: &str) -> String {
    let why = data["error"]["message"]
        .as_str()
        .filter(|message| !message.is_empty())
        .unwrap_or("Check the API key and model in Settings.")
        .replace(key, "***");
    format!("Gemini refused the request ({status}). {why}")
}

async fn request_gemini(
    app: &App,
    key: &str,
    model: &str,
    body: &Value,
) -> Result<(StatusCode, Value), String> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        urlencoding::encode(model)
    );
    for attempt in 0..=GEMINI_RETRY_DELAYS_MS.len() {
        let response = timeout(
            StdDuration::from_secs(40),
            app.http
                .post(&url)
                .header("x-goog-api-key", key)
                .json(body)
                .send(),
        )
        .await;
        let response = match response {
            Ok(Ok(response)) => response,
            Ok(Err(_)) if attempt < GEMINI_RETRY_DELAYS_MS.len() => {
                sleep(StdDuration::from_millis(GEMINI_RETRY_DELAYS_MS[attempt])).await;
                continue;
            }
            Ok(Err(error)) => {
                return Err(format!(
                    "Could not connect to Google ({error}). Check the internet connection, VPN or company firewall."
                ));
            }
            Err(_) if attempt < GEMINI_RETRY_DELAYS_MS.len() => {
                sleep(StdDuration::from_millis(GEMINI_RETRY_DELAYS_MS[attempt])).await;
                continue;
            }
            Err(_) => return Err("Gemini timed out after 40 seconds. Try again.".into()),
        };
        let status = response.status();
        let data = response.json::<Value>().await.unwrap_or_default();
        if retryable_gemini_status(status) && attempt < GEMINI_RETRY_DELAYS_MS.len() {
            sleep(StdDuration::from_millis(GEMINI_RETRY_DELAYS_MS[attempt])).await;
            continue;
        }
        return Ok((status, data));
    }
    unreachable!("Gemini retry loop always returns or continues to its final attempt")
}

fn gemini_response_text(data: &Value) -> Result<String, String> {
    data["candidates"][0]["content"]["parts"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<String>()
        })
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "Gemini returned an empty answer.".into())
}

async fn generate(app: &App, prompt: &str, json_mode: bool) -> Result<String, String> {
    let key = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "gemini_key").ok().flatten())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("GEMINI_API_KEY").ok())
        .ok_or("No Gemini API key set. Add it in Settings.")?;
    let model = current_model(app);
    let mut body = json!({"contents":[{"role":"user","parts":[{"text":prompt}]}],"generationConfig":{"temperature":0.4}});
    if json_mode {
        body["generationConfig"]["responseMimeType"] = json!("application/json");
    }
    let (status, data) = request_gemini(app, &key, &model, &body).await?;
    if status.is_success() {
        return gemini_response_text(&data);
    }
    let primary_error = gemini_error(status, &data, &key);
    if !fallback_gemini_status(status) {
        return Err(primary_error);
    }
    let (models_ok, models, model_message) = check_gemini(app, &key).await;
    if !models_ok {
        return Err(format!(
            "{primary_error} Could not load fallback models: {model_message}"
        ));
    }
    let Some(fallback_model) = fallback_gemini_model(&models, &model) else {
        return Err(format!(
            "{primary_error} Google did not provide an alternate supported Flash model."
        ));
    };
    match request_gemini(app, &key, fallback_model, &body).await {
        Ok((status, data)) if status.is_success() => gemini_response_text(&data),
        Ok((status, data)) => Err(format!(
            "{primary_error} Fallback model {fallback_model} also failed. {}",
            gemini_error(status, &data, &key)
        )),
        Err(error) => Err(format!(
            "{primary_error} Fallback model {fallback_model} failed: {error}"
        )),
    }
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
        let mut s=c.prepare("SELECT id,name,ats,token,country,active,last_status,last_checked FROM companies ORDER BY name")?;
        Ok(Value::Array(s.query_map([],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"name":r.get::<_,String>(1)?,"ats":r.get::<_,String>(2)?,"token":r.get::<_,String>(3)?,"country":r.get::<_,String>(4)?,"active":r.get::<_,i64>(5)?,"last_status":r.get::<_,String>(6)?,"last_checked":r.get::<_,Option<String>>(7)?})))?.collect::<rusqlite::Result<Vec<_>>>()?))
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
            let board = Regex::new(r"(?i)indeed|linkedin|glassdoor|seek\.com|bayt|naukri|jobbank")
                .unwrap()
                .is_match(line);
            results.push(json!({"line":line,"ok":false,"message":if board{"This is a job-board search page. Crawlboard reads company careers links (Greenhouse, Lever or Ashby) or use Add a job."}else{"Not a Greenhouse, Lever or Ashby careers link"}}));
        }
    }
    Ok(Json(json!({"results":results})))
}
const STARTERS: &[(&str, &str, &str)] = &[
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
async fn seed_companies(State(app): State<App>) -> ApiResult<Json<Value>> {
    let added = db(&app, |c| {
        let removed: Vec<String> = setting_json(c, "removed_companies", vec![]);
        let mut count = 0;
        for (name, ats, token) in STARTERS {
            if removed.contains(&format!("{ats}:{token}")) {
                continue;
            }
            count += c.execute(
                "INSERT OR IGNORE INTO companies(name,ats,token,country) VALUES(?1,?2,?3,'')",
                params![name, ats, token],
            )?;
        }
        Ok(count)
    })?;
    Ok(Json(json!({"added":added})))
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
async fn test_companies(State(app): State<App>) -> ApiResult<Json<Value>> {
    let rows = db(&app, |c| {
        let mut s = c.prepare("SELECT id,name,ats,token FROM companies")?;
        Ok(s.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let mut by = HashMap::<String, usize>::new();
    let mut ok = 0;
    for (id, name, ats, token) in &rows {
        let (status, _) = scan_board(&app, name, ats, token, "").await;
        db(&app, |c| {
            c.execute(
                "UPDATE companies SET last_status=?1,last_checked=?2 WHERE id=?3",
                params![status, now_iso(), id],
            )?;
            Ok(())
        })?;
        *by.entry(status.clone()).or_default() += 1;
        if status == "ok" {
            ok += 1;
        }
    }
    Ok(Json(json!({"tested":rows.len(),"ok":ok,"by":by})))
}

#[derive(Deserialize)]
struct JobQuery {
    status: Option<String>,
    q: Option<String>,
    region: Option<String>,
    verdict: Option<String>,
}
async fn jobs(State(app): State<App>, Query(q): Query<JobQuery>) -> ApiResult<Json<Value>> {
    let mut sql = String::from(
        "SELECT id,status,title,employer,location,country,source,posted_at,found_at,final_score,prescore,validation_status,ghost_risk,scam_flag,target_list,sponsorship,breakdown,url,region,verdict,remote FROM jobs WHERE 1=1",
    );
    let mut args = Vec::<SqlValue>::new();
    if let Some(s) = q.status.as_deref().filter(|s| *s != "all") {
        if [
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
        .contains(&s)
        {
            sql.push_str(" AND status=?");
            args.push(SqlValue::Text(s.into()));
        }
    } else if q.status.is_none() {
        sql.push_str(" AND status NOT IN ('expired','skipped','other_region','close_match')");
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
    if let Some(region) = q
        .region
        .as_deref()
        .filter(|r| REGIONS.iter().any(|(id, _)| id == r))
    {
        sql.push_str(" AND (','||COALESCE(region,'')||',') LIKE ?");
        args.push(SqlValue::Text(format!("%,{region},%")));
    }
    if let Some(v) = q
        .verdict
        .as_deref()
        .filter(|v| ["green", "amber", "red"].contains(v))
    {
        sql.push_str(" AND verdict=?");
        args.push(SqlValue::Text(v.into()));
    }
    sql.push_str(" ORDER BY final_score DESC NULLS LAST,found_at DESC LIMIT 500");
    let rows = db(&app, |c| {
        let mut st = c.prepare(&sql)?;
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
                Ok(Value::Object(o))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Value::Array(vals))
    })?;
    Ok(Json(rows))
}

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
            let score = if normalized.contains(&format!(" {} ", words.join(" "))) {
                100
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
    if let Some(min) = p["minSalary"].as_f64() {
        if let Some(max) = salary_max {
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
    let url = b
        .url
        .unwrap_or_default()
        .chars()
        .take(1000)
        .collect::<String>();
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
    Ok(Json(json!({"id":insert_manual(&app,b)?})))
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
async fn safe_page(raw: &str) -> Result<(u16, String, String), String> {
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
            .user_agent("Crawlboard/0.4.0")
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
        let bytes = timeout(StdDuration::from_secs(8), response.bytes())
            .await
            .map_err(|_| "Page request timed out.".to_string())?
            .map_err(|_| "Could not read the page.".to_string())?;
        let text = String::from_utf8_lossy(&bytes[..bytes.len().min(1_500_000)]).into_owned();
        return Ok((status.as_u16(), url.to_string(), text));
    }
    Err("Too many redirects.".into())
}
fn strip_html(s: &str) -> String {
    let no_script = Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>")
        .unwrap()
        .replace_all(s, " ");
    let breaks = Regex::new(r"(?i)<br\s*/?>|</(p|li|h\d|div)>")
        .unwrap()
        .replace_all(&no_script, "\n");
    let tags = Regex::new(r"(?s)<[^>]+>")
        .unwrap()
        .replace_all(&breaks, " ");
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
async fn add_from_link(State(app): State<App>, Json(b): Json<LinkIn>) -> ApiResult<Json<Value>> {
    let url = b.url.unwrap_or_default().trim().to_string();
    let mut text = b.text.unwrap_or_default();
    if text.trim().is_empty() && !url.is_empty() {
        let (status, _, page) = safe_page(&url)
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
    let output = generate(&app, &prompt, true)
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
    Ok(Json(json!({"id":insert_manual(&app,job)?})))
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
    let names = st
        .column_names()
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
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
                let due = (Utc::now() + Duration::days(n * 7)).to_rfc3339();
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
    let result = db(&app, |c| {
        c.execute(
            "INSERT INTO friends(name,email,created_at) VALUES(?1,?2,?3)",
            params![name, email, now_iso()],
        )
    });
    match result {
        Ok(_) => Ok(Json(json!({"ok":true}))),
        Err(ApiError(_, e)) if e.contains("UNIQUE") => Err(ApiError(
            StatusCode::CONFLICT,
            "That email is already in your Friends list.".into(),
        )),
        Err(e) => Err(e),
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
    let content = generate(&app, &prompt, json_mode)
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
    let key = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "gemini_key").ok().flatten())
        .unwrap_or_default();
    if key.is_empty() && env::var("GEMINI_API_KEY").unwrap_or_default().is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Add your Gemini key in Settings first.".into(),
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
        let out = generate(&app, &prompt, true)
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
fn escape_html(s: &str) -> String {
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
    let esc = |v: &Value| escape_html(v.as_str().unwrap_or(""));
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
        .map(escape_html)
        .collect::<Vec<_>>()
        .join(" | ");
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><title>{} - CV for {}</title><style>body{{font:14px/1.5 Calibri,Arial,sans-serif;max-width:780px;margin:30px auto;color:#111}}h1{{margin:0}}h2{{border-bottom:1px solid #999;margin-top:22px;font-size:15px;text-transform:uppercase}}pre{{white-space:pre-wrap;font:inherit}}@media print{{button{{display:none}}}}</style><script src="/print.js" defer></script><button id="print-cv" type="button">Print / Save as PDF</button><h1>{}</h1><div>{} | {} | {} | {}</div><h2>{}</h2><p>{}</p><h2>Key highlights for this role</h2><ul>{}</ul><h2>Keywords</h2><p>{}</p><h2>Full CV</h2><pre>{}</pre>"#,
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
        let cols = s
            .column_names()
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>();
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
    let cut = (Utc::now() - Duration::days(app.max_age_days)).to_rfc3339();
    Ok(Json(db(&app, |c| {
        let expire:i64=c.query_row("SELECT COUNT(*) FROM jobs WHERE status IN ('new','shortlisted','other_region','close_match') AND ((posted_at IS NOT NULL AND posted_at<?1) OR found_at<?1)",[&cut],|r|r.get(0))?;
        let delete: i64 = c.query_row(
            "SELECT COUNT(*) FROM jobs WHERE status IN ('expired','skipped') AND found_at<?1",
            [&cut],
            |r| r.get(0),
        )?;
        Ok(json!({"toExpire":expire,"toDelete":delete}))
    })?))
}
async fn cleanup(State(app): State<App>) -> ApiResult<Json<Value>> {
    let cut = (Utc::now() - Duration::days(app.max_age_days)).to_rfc3339();
    let (expired, deleted) = db(&app, |c| {
        let e=c.execute("UPDATE jobs SET status='expired' WHERE status IN ('new','shortlisted','other_region','close_match') AND ((posted_at IS NOT NULL AND posted_at<?1) OR found_at<?1)",[&cut])?;
        let mut s =
            c.prepare("SELECT id FROM jobs WHERE status IN ('expired','skipped') AND found_at<?1")?;
        let ids = s
            .query_map([&cut], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in &ids {
            c.execute("DELETE FROM documents WHERE job_id=?1", [id])?;
            c.execute("DELETE FROM reminders WHERE job_id=?1", [id])?;
            c.execute("DELETE FROM jobs WHERE id=?1", [id])?;
        }
        event(c, "cleanup", None, json!({"expired":e,"deleted":ids.len()}));
        Ok((e, ids.len()))
    })?;
    Ok(Json(json!({"expired":expired,"deleted":deleted})))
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
    if s.is_empty() {
        return None;
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.with_timezone(&Utc).to_rfc3339());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().to_rfc3339());
    }
    if let Ok(n) = s.parse::<i64>() {
        let millis = if n > 10_000_000_000 { n } else { n * 1000 };
        return DateTime::from_timestamp_millis(millis).map(|d| d.to_rfc3339());
    }
    None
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
    let res = timeout(
        StdDuration::from_secs(12),
        app.http
            .get(url)
            .header("accept", "application/json")
            .send(),
    )
    .await
    .map_err(|_| "Request timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let body = res.bytes().await.map_err(|e| e.to_string())?;
    if body.len() > 4_000_000 {
        return Ok((status, Value::Null));
    }
    Ok((status, serde_json::from_slice(&body).unwrap_or(Value::Null)))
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
                apply_url: vstr(j, "redirect_url"),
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
        if let Ok((200, data)) = api_json(app, &url).await {
            if let Some(rows) = data["jobs"].as_array() {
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
                        url: url.clone(),
                        apply_url: url,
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
    }
    if let Ok(resp) = timeout(
        StdDuration::from_secs(10),
        app.http
            .get("https://weworkremotely.com/remote-jobs.rss")
            .header("accept", "application/rss+xml,application/xml,text/xml")
            .send(),
    )
    .await
    {
        if let Ok(r) = resp {
            if let Ok(xml) = r.text().await {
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
                            url: url.clone(),
                            apply_url: url,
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
        let mut s = c.prepare("SELECT name,ats,token,country FROM companies WHERE active=1")?;
        Ok(s.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .unwrap_or_default();
    let mut raw = Vec::new();
    for (name, ats, token, country) in companies {
        let (status, jobs) = scan_board(&app, &name, &ats, &token, &country).await;
        if let Ok(c) = app.db.lock() {
            let _=c.execute("UPDATE companies SET last_status=?1,last_checked=?2 WHERE name=?3 AND ats=?4 AND token=?5",params![status,now_iso(),name,ats,token]);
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
    if feeds_enabled && Utc::now().timestamp_millis() - last > 3 * 60 * 60 * 1000 {
        update_run(&app, "scan", "Reading remote job feeds".into(), "", 0);
        let feedjobs = fetch_feeds(&app, &titles).await;
        let n = feedjobs.len();
        raw.extend(feedjobs);
        let _ = db(&app, |c| {
            set_setting(c, "feeds_last", &Utc::now().timestamp_millis().to_string())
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
    if let Ok(c) = app.db.lock() {
        if let Ok(mut s) = c.prepare("SELECT employer,title,country FROM jobs") {
            if let Ok(rows) = s.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for row in rows.flatten() {
                    known.insert(dedupe(&row.0, &row.1, &row.2));
                }
            }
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
        })
        .unwrap_or(Some(()));
        if exists.is_some() {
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
        inserted+=c.execute("INSERT OR IGNORE INTO jobs(id,source,title,employer,location,country,remote,url,apply_url,description,salary_min,salary_max,currency,posted_at,found_at,status,region) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
          params![id,j.source,j.title,j.employer,j.location,j.country,j.remote as i64,j.url,j.apply_url,j.description.chars().take(20000).collect::<String>(),j.salary_min,j.salary_max,j.currency,j.posted_at,found,status,region])?;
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
        let age = j
            .posted_at
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| (Utc::now() - d.with_timezone(&Utc)).num_days());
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
        let oldest_seen_days = first_seen
            .as_deref()
            .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
            .map(|d| (Utc::now() - d.with_timezone(&Utc)).num_days());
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
        let posting_age = j
            .posted_at
            .as_deref()
            .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
            .map(|d| (Utc::now() - d.with_timezone(&Utc)).num_days());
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
        if Regex::new(r"(?i)@(gmail|yahoo|hotmail|outlook|proton|aol)\.")
            .unwrap()
            .is_match(&j.description)
            && Regex::new(r"(?i)\b(send|email|apply)\b.{0,40}@(gmail|yahoo|hotmail)")
                .unwrap()
                .is_match(&j.description)
        {
            scam_reasons.push("Asks you to apply through a free personal email address".into());
        }
        if Regex::new(r"(?i)(\$|usd|aed|cad|aud)\s?\d{3},?\d{3}.{0,20}(per|a)\s?(month|week)")
            .unwrap()
            .is_match(&j.description)
        {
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
    let gemini_key = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "gemini_key").ok().flatten())
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("GEMINI_API_KEY").ok())
        .unwrap_or_default();
    if gemini_key.is_empty() {
        if let Ok(mut r) = app.run.lock() {
            r.needs_you=Some("No Gemini key set. Jobs are ranked by the quick checks only. Add a key in Settings.".into());
        }
    } else if p["cvText"].as_str().unwrap_or("").trim().is_empty() {
        if let Ok(mut r) = app.run.lock() {
            r.needs_you = Some("Paste your CV in Profile so the AI can match skills.".into());
        }
    } else {
        let rows=db(&app,|c|{let mut s=c.prepare("SELECT id,title,employer,description,breakdown,prescore FROM jobs WHERE status='new' AND breakdown IS NOT NULL AND COALESCE(verdict,'amber')!='red' ORDER BY prescore DESC LIMIT ?1")?;Ok(s.query_map([app.ai_top_n as i64],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,f64>(5)?)))?.collect::<rusqlite::Result<Vec<_>>>()?) }).unwrap_or_default();
        for (id, title, employer, description, breakdown, score) in rows {
            let prompt = format!(
                "Compare this job against the candidate CV. Return JSON with skills (0 to 100), reason, gaps (array). Do not invent experience.\nCV: {}\nJob: {title} at {employer}\nDescription: {}",
                p["cvText"], description
            );
            if let Ok(out) = generate(&app, &prompt, true).await {
                if let Some(fit) = parse_json_loose(&out) {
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
            } else {
                if let Ok(mut r) = app.run.lock() {
                    r.needs_you=Some("AI could not score every job; remaining jobs keep their quick-check score.".into());
                }
            }
            let _ = score;
        }
    }
    let finish = now_iso();
    if let Ok(c) = app.db.lock() {
        let _=c.execute("UPDATE jobs SET status='expired' WHERE status IN ('new','shortlisted','other_region','close_match') AND ((posted_at IS NOT NULL AND posted_at<?1) OR found_at<?1)",[(Utc::now()-Duration::days(app.max_age_days)).to_rfc3339()]);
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
        ] {
            assert!(columns.iter().any(|name| name == column));
        }
        drop(conn);
        let _ = fs::remove_file(path);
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
    fn strips_script_and_style_blocks_without_unsupported_regex_features() {
        assert_eq!(
            strip_html("Before<SCRIPT>bad()</SCRIPT><style>body{display:none}</style><p>After</p>"),
            "Before After"
        );
    }

    #[test]
    fn escapes_html_text() {
        assert_eq!(
            escape_html("<script>alert('x')</script>"),
            "&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"
        );
    }

    #[test]
    fn gemini_retries_transient_statuses_and_falls_back_for_missing_models() {
        assert!(retryable_gemini_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable_gemini_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!retryable_gemini_status(StatusCode::BAD_REQUEST));
        assert!(fallback_gemini_status(StatusCode::NOT_FOUND));
        assert!(!fallback_gemini_status(StatusCode::FORBIDDEN));

        let models = vec!["gemini-3-flash".into(), "gemini-2.5-flash".into()];
        assert_eq!(
            fallback_gemini_model(&models, "gemini-3-flash"),
            Some("gemini-2.5-flash")
        );
    }

    #[test]
    fn gemini_error_keeps_full_message_and_redacts_key() {
        let key = "test-api-key";
        let details = "quota detail ".repeat(30);
        let data = json!({"error":{"message":format!("{key}: {details}")}});
        let error = gemini_error(StatusCode::TOO_MANY_REQUESTS, &data, key);

        assert!(error.contains(&details));
        assert!(!error.contains(key));
    }

    #[test]
    fn title_scoring_respects_excluded_titles() {
        let profile = empty_profile();
        assert_eq!(title_score("Senior Project Manager", &profile), 100);
        assert_eq!(title_score("Project Coordinator", &profile), 0);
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

    #[test]
    fn embeds_dashboard_entrypoint() {
        assert!(Assets::get("index.html").is_some());
        assert!(Assets::get("app.js").is_some());
        assert!(Assets::get("print.js").is_some());
    }
}
