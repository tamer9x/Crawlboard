//! Talking to Google Gemini: model list, automatic fallback, readable errors.
//!
//! The API key is only ever sent to Google, in the `x-goog-api-key` header. It is never put
//! in a URL, never logged and never returned to the browser.
use crate::{App, current_model, setting};
use regex::Regex;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

const GOOGLE: &str = "https://generativelanguage.googleapis.com";
const GEN_TIMEOUT: Duration = Duration::from_secs(40);
const LIST_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_MODELS_TRIED: usize = 5;
const DEFAULT_QUEUE: &[&str] = &[
    "gemini-3.8-flash",
    "gemini-3.7-flash",
    "gemini-3.6-flash",
    "gemini-3.5-flash",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

/// Base URL. Tests may point it at a local mock server, and only at the local machine,
/// so a key can never be redirected to another host through this setting.
pub fn base() -> String {
    match std::env::var("CRAWLBOARD_TEST_GEMINI_BASE") {
        Ok(v) if v.starts_with("http://127.0.0.1:") || v.starts_with("http://localhost:") => {
            v.trim_end_matches('/').to_owned()
        }
        _ => GOOGLE.to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Error handling
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    BadKey,
    Quota,
    Busy,
    Gone,
    Timeout,
    Network,
    Other,
}

static KEY_LIKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"AIza[0-9A-Za-z_\-]{20,}").unwrap());

/// Remove anything that looks like an API key.
pub fn redact(s: &str, key: &str) -> String {
    let s = if key.len() >= 8 {
        s.replace(key, "***")
    } else {
        s.to_owned()
    };
    KEY_LIKE.replace_all(&s, "***").into_owned()
}

/// Google's message, shortened to its first useful sentences without cutting mid-word.
pub fn friendly(body: &Value, key: &str) -> String {
    let raw = body["error"]["message"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    let mut msg = redact(&raw, key);
    for marker in [
        " For more information",
        " To monitor",
        "\n",
        " Please retry in",
        " * Quota",
    ] {
        if let Some(i) = msg.find(marker) {
            msg.truncate(i);
        }
    }
    let msg = msg.trim().to_owned();
    if msg.chars().count() <= 300 {
        return msg;
    }
    let cut: String = msg.chars().take(300).collect();
    let cut = cut.rsplit_once(' ').map(|(a, _)| a).unwrap_or(&cut);
    format!("{}…", cut.trim_end_matches([',', ';', ':', ' ']))
}

pub fn classify(status: u16, body: &Value) -> Kind {
    let st = body["error"]["status"].as_str().unwrap_or("");
    let msg = body["error"]["message"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    match status {
        429 => Kind::Quota,
        _ if st == "RESOURCE_EXHAUSTED" => Kind::Quota,
        500 | 502 | 503 | 504 => Kind::Busy,
        401 | 403 => Kind::BadKey,
        400 if msg.contains("api key") || st == "UNAUTHENTICATED" => Kind::BadKey,
        404 => Kind::Gone,
        400 if msg.contains("no longer available")
            || msg.contains("not found")
            || msg.contains("is not supported") =>
        {
            Kind::Gone
        }
        _ => Kind::Other,
    }
}

/// How long Google asks us to wait (from the RetryInfo detail), in seconds.
pub fn retry_delay_secs(body: &Value) -> Option<u64> {
    body["error"]["details"]
        .as_array()?
        .iter()
        .find_map(|d| d["retryDelay"].as_str())
        .and_then(|s| s.trim_end_matches('s').parse::<f64>().ok())
        .map(|f| f.ceil() as u64)
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
        .unwrap_or_default()
}

fn short_reason(kind: Kind) -> &'static str {
    match kind {
        Kind::BadKey => "the key was refused",
        Kind::Quota => "free limit used up",
        Kind::Busy => "busy",
        Kind::Gone => "not available for this key",
        Kind::Timeout => "no answer in time",
        Kind::Network => "could not connect",
        Kind::Other => "refused the request",
    }
}

// ---------------------------------------------------------------------------
// Models: ranking and memory of which are used up
// ---------------------------------------------------------------------------

fn version_of(name: &str) -> (u32, u32) {
    let rest = name.trim_start_matches("gemini-");
    let mut it = rest
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let a = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let b = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    (a, b)
}

/// Keep text models that can answer prompts; best first: stable, then preview, lite last,
/// newest version first within each group.
pub fn rank_models(mut names: Vec<String>) -> Vec<String> {
    const SKIP: &[&str] = &[
        "image",
        "tts",
        "live",
        "audio",
        "thinking",
        "exp",
        "8b",
        "vision",
        "robotics",
        "computer",
        "native",
        "embedding",
        "imagen",
        "veo",
        "aqa",
        "latest",
    ];
    names.retain(|n| {
        n.starts_with("gemini") && n.contains("flash") && !SKIP.iter().any(|s| n.contains(s))
    });
    names.sort_by(|a, b| {
        let key = |n: &String| {
            (
                n.contains("lite"),
                n.contains("preview"),
                std::cmp::Reverse(version_of(n)),
            )
        };
        key(a).cmp(&key(b)).then_with(|| a.cmp(b))
    });
    names.dedup();
    names
}

static EXHAUSTED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);
static DISCOVERED: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Default::default);
static LAST_USED: LazyLock<Mutex<String>> = LazyLock::new(Default::default);

fn mark_exhausted(model: &str, secs: u64) {
    if let Ok(mut m) = EXHAUSTED.lock() {
        m.insert(model.to_owned(), Instant::now() + Duration::from_secs(secs));
    }
}

fn exhausted_for(model: &str) -> Option<u64> {
    let m = EXHAUSTED.lock().ok()?;
    let until = *m.get(model)?;
    let now = Instant::now();
    (until > now).then(|| (until - now).as_secs() + 1)
}

pub fn forget_state() {
    if let Ok(mut m) = EXHAUSTED.lock() {
        m.clear();
    }
}

pub fn last_used() -> String {
    LAST_USED.lock().map(|s| s.clone()).unwrap_or_default()
}

fn candidate_queue(first: &str) -> Vec<String> {
    let mut queue = vec![first.to_owned()];
    let found = DISCOVERED.lock().map(|d| d.clone()).unwrap_or_default();
    let extra: Vec<String> = if found.is_empty() {
        DEFAULT_QUEUE.iter().map(|s| s.to_string()).collect()
    } else {
        found
    };
    for m in extra {
        if !queue.contains(&m) {
            queue.push(m);
        }
    }
    queue
}

// ---------------------------------------------------------------------------
// Network calls
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct CallError {
    pub kind: Kind,
    pub message: String,
    pub wait: Option<u64>,
}

pub enum KeyProblem {
    Missing,
    Unreadable,
}

pub fn api_key(app: &App) -> Result<String, KeyProblem> {
    let saved = app
        .db
        .lock()
        .ok()
        .and_then(|c| setting(&c, "gemini_key").ok().flatten())
        .filter(|s| !s.trim().is_empty());
    if let Some(k) = saved {
        return Ok(k.trim().to_owned());
    }
    if crate::secret::unreadable_seen("gemini_key") {
        return Err(KeyProblem::Unreadable);
    }
    std::env::var("GEMINI_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or(KeyProblem::Missing)
}

pub fn has_any_provider(app: &App) -> bool {
    api_key(app).is_ok()
        || provider_key(app, "openrouter_key", "OPENROUTER_API_KEY").is_some()
        || provider_key(app, "nvidia_key", "NVIDIA_API_KEY").is_some()
}

fn key_message(p: KeyProblem) -> String {
    match p {
        KeyProblem::Missing => "No Gemini API key set. Add it in Settings.".into(),
        KeyProblem::Unreadable => "The saved Gemini key cannot be read (the secret.key file was replaced or removed). Paste your key again in Settings and save.".into(),
    }
}

async fn call(app: &App, key: &str, model: &str, body: &Value) -> Result<String, CallError> {
    let url = format!(
        "{}/v1beta/models/{}:generateContent",
        base(),
        urlencoding::encode(model)
    );
    let key_header = HeaderValue::from_str(key).map_err(|_| CallError {
        kind: Kind::BadKey,
        message: "The saved key contains characters that are not allowed. Paste it again.".into(),
        wait: None,
    })?;
    let sent = timeout(
        GEN_TIMEOUT,
        app.http
            .post(url)
            .header("x-goog-api-key", key_header)
            .timeout(GEN_TIMEOUT)
            .json(body)
            .send(),
    )
    .await;
    let response = match sent {
        Err(_) => {
            return Err(CallError {
                kind: Kind::Timeout,
                message: "no answer within 40 seconds".into(),
                wait: None,
            });
        }
        Ok(Err(e)) if e.is_timeout() => {
            return Err(CallError {
                kind: Kind::Timeout,
                message: "no answer within 40 seconds".into(),
                wait: None,
            });
        }
        Ok(Err(e)) => {
            return Err(CallError {
                kind: Kind::Network,
                message: format!(
                    "Could not connect to Google ({}). Check the internet connection, VPN or company firewall.",
                    redact(&e.without_url().to_string(), key)
                ),
                wait: None,
            });
        }
        Ok(Ok(r)) => r,
    };
    let status = response.status();
    let data = response.json::<Value>().await.unwrap_or_default();
    if !status.is_success() {
        let kind = classify(status.as_u16(), &data);
        let said = friendly(&data, key);
        return Err(CallError {
            kind,
            message: if said.is_empty() {
                format!("HTTP {}", status.as_u16())
            } else {
                said
            },
            wait: retry_delay_secs(&data),
        });
    }
    let text: String = data["candidates"][0]["content"]["parts"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| p["text"].as_str()).collect())
        .unwrap_or_default();
    if text.is_empty() {
        return Err(CallError {
            kind: Kind::Other,
            message: "returned an empty answer".into(),
            wait: None,
        });
    }
    Ok(text)
}

async fn audited_gemini_call(
    app: &App,
    key: &str,
    model: &str,
    body: &Value,
    task: &str,
    cv_included: bool,
    estimated_tokens: usize,
) -> Result<String, CallError> {
    let audit_id = crate::gemini_outbound_start(app, task, cv_included, estimated_tokens).map_err(
        |message| CallError {
            kind: Kind::Other,
            message,
            wait: None,
        },
    )?;
    let result = call(app, key, model, body).await;
    crate::outbound_finish(
        app,
        audit_id,
        if result.is_ok() { "success" } else { "failed" },
    )
    .map_err(|message| CallError {
        kind: Kind::Other,
        message,
        wait: None,
    })?;
    result
}

/// Ask Google which models this key may use.
pub async fn list_models(app: &App, key: &str) -> Result<Vec<String>, String> {
    let audit_id = crate::outbound_start(app, "Gemini", "Model discovery", false, 0)?;
    let result = list_models_inner(app, key).await;
    crate::outbound_finish(
        app,
        audit_id,
        if result.is_ok() { "success" } else { "failed" },
    )?;
    result
}

async fn list_models_inner(app: &App, key: &str) -> Result<Vec<String>, String> {
    let key_header = HeaderValue::from_str(key)
        .map_err(|_| "The key contains characters that are not allowed.".to_string())?;
    let url = format!("{}/v1beta/models?pageSize=200", base());
    let res = timeout(
        LIST_TIMEOUT,
        app.http
            .get(url)
            .header("x-goog-api-key", key_header)
            .timeout(LIST_TIMEOUT)
            .send(),
    )
    .await;
    let response = match res {
        Err(_) => return Err("Google did not answer within 25 seconds. Check the internet connection, VPN or company firewall.".into()),
        Ok(Err(e)) if e.is_timeout() => return Err("Google did not answer within 25 seconds. Check the internet connection, VPN or company firewall.".into()),
        Ok(Err(e)) => return Err(format!("Could not connect to Google ({}). Check the internet connection, VPN or company firewall.", redact(&e.without_url().to_string(), key))),
        Ok(Ok(r)) => r,
    };
    let status = response.status();
    let data = response.json::<Value>().await.unwrap_or_default();
    if !status.is_success() {
        let said = friendly(&data, key);
        let help = match classify(status.as_u16(), &data) {
            Kind::BadKey => " Check that the key was copied completely.",
            Kind::Quota => " Your free limit is used up; try again later.",
            _ => "",
        };
        return Err(format!("Google answered {}. {said}{help}", status.as_u16()));
    }
    let names: Vec<String> = data["models"]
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
                .map(|n| n.trim_start_matches("models/").to_owned())
        })
        .collect();
    let ranked = rank_models(names);
    if let Ok(mut d) = DISCOVERED.lock() {
        *d = ranked.clone();
    }
    Ok(ranked)
}

/// Answer a prompt. Tries the chosen model first; if it is busy, out of free quota,
/// retired or too slow, moves on to the next model the key can use.
pub async fn generate(
    app: &App,
    prompt: &str,
    json_mode: bool,
    task: &str,
    cv_included: bool,
) -> Result<String, String> {
    let gemini_result = match api_key(app) {
        Ok(key) => generate_gemini(app, prompt, json_mode, &key, task, cv_included).await,
        Err(problem) => Err(key_message(problem)),
    };
    let fallback_setting = app
        .db
        .lock()
        .ok()
        .and_then(|conn| crate::setting(&conn, "ai_fallback_enabled").ok().flatten());
    let fallback_enabled = crate::setting_enabled(fallback_setting);
    let gemini_error = match gemini_result {
        Ok(text) => return Ok(text),
        Err(error) if !fallback_enabled => return Err(error),
        Err(error) => error,
    };

    let mut failures = vec![format!("Gemini: {gemini_error}")];
    for (provider, setting_name, env_name, model_setting, default_model, endpoint) in [
        (
            "OpenRouter",
            "openrouter_key",
            "OPENROUTER_API_KEY",
            "openrouter_model",
            "openai/gpt-4o-mini",
            "https://openrouter.ai/api/v1/chat/completions",
        ),
        (
            "NVIDIA",
            "nvidia_key",
            "NVIDIA_API_KEY",
            "nvidia_model",
            "meta/llama-3.1-70b-instruct",
            "https://integrate.api.nvidia.com/v1/chat/completions",
        ),
    ] {
        let Some(key) = provider_key(app, setting_name, env_name) else {
            continue;
        };
        let model = provider_model(app, model_setting, default_model);
        match call_openai_compatible_audited(
            app,
            provider,
            task,
            cv_included,
            provider_endpoint(endpoint),
            &key,
            &model,
            prompt,
            json_mode,
        )
        .await
        {
            Ok(text) => {
                if let Ok(mut last) = LAST_USED.lock() {
                    *last = format!("{provider}: {model}");
                }
                return Ok(text);
            }
            Err(message) => failures.push(format!("{provider}: {message}")),
        }
    }
    if failures.len() == 1 {
        return Err(failures.remove(0).trim_start_matches("Gemini: ").to_owned());
    }
    Err(format!(
        "No configured AI provider could answer. {}",
        failures.join("; ")
    ))
}

async fn generate_gemini(
    app: &App,
    prompt: &str,
    json_mode: bool,
    key: &str,
    task: &str,
    cv_included: bool,
) -> Result<String, String> {
    let mut body = json!({"contents":[{"role":"user","parts":[{"text":prompt}]}],"generationConfig":{"temperature":0.4}});
    if json_mode {
        body["generationConfig"]["responseMimeType"] = json!("application/json");
    }
    let first = current_model(app);
    let mut queue = candidate_queue(&first);
    let mut notes: Vec<String> = Vec::new();
    let mut tried = 0usize;
    let mut refreshed = false;
    let mut i = 0usize;
    let mut shortest_wait: Option<u64> = None;
    while i < queue.len() && tried < MAX_MODELS_TRIED {
        let model = queue[i].clone();
        i += 1;
        if let Some(left) = exhausted_for(&model) {
            shortest_wait = Some(shortest_wait.map_or(left, |w| w.min(left)));
            notes.push(format!("{model}: free limit used up"));
            continue;
        }
        tried += 1;
        let tokens = crate::estimated_tokens(prompt);
        let mut attempt =
            audited_gemini_call(app, &key, &model, &body, task, cv_included, tokens).await;
        if matches!(&attempt, Err(e) if e.kind == Kind::Busy) {
            sleep(Duration::from_millis(2000)).await;
            attempt =
                audited_gemini_call(app, &key, &model, &body, task, cv_included, tokens).await;
        }
        match attempt {
            Ok(text) => {
                if let Ok(mut l) = LAST_USED.lock() {
                    *l = model;
                }
                return Ok(text);
            }
            Err(e) => match e.kind {
                Kind::BadKey => return Err(format!("Google refused the key. {}", e.message)),
                Kind::Network => return Err(e.message),
                Kind::Quota => {
                    let secs = match e.wait {
                        Some(w) if w <= 90 => w + 1,
                        _ => 1800,
                    };
                    mark_exhausted(&model, secs);
                    shortest_wait = Some(shortest_wait.map_or(secs, |w| w.min(secs)));
                    notes.push(format!("{model}: free limit used up"));
                }
                Kind::Gone if !refreshed => {
                    refreshed = true;
                    notes.push(format!("{model}: {}", short_reason(e.kind)));
                    if let Ok(found) = list_models(app, &key).await {
                        let rest: Vec<String> = found
                            .into_iter()
                            .filter(|m| !queue[..i].contains(m))
                            .collect();
                        queue.truncate(i);
                        queue.extend(rest);
                    }
                }
                _ => notes.push(format!("{model}: {}", short_reason(e.kind))),
            },
        }
    }
    let mut msg = String::from("Gemini could not answer. ");
    let reasons: Vec<&str> = notes
        .iter()
        .filter_map(|n| n.split_once(": ").map(|(_, r)| r))
        .collect();
    if notes.len() > 2 && reasons.windows(2).all(|w| w[0] == w[1]) {
        // Same reason everywhere: say it once instead of listing every model.
        msg.push_str(&format!(
            "{} on all {} models it tried.",
            capitalise(reasons[0]),
            notes.len()
        ));
    } else if !notes.is_empty() {
        msg.push_str(&notes.join("; "));
        msg.push('.');
    }
    if let Some(w) = shortest_wait {
        if w >= 120 {
            msg.push_str(&format!(" Free limits reset daily; try again in about {} minutes, or pick another model in Settings.", w.div_ceil(60)));
        } else {
            msg.push_str(" Try again in a minute.");
        }
    } else {
        msg.push_str(" Try again later or pick another model in Settings.");
    }
    Err(msg)
}

fn provider_key(app: &App, setting_name: &str, env_name: &str) -> Option<String> {
    let saved = app
        .db
        .lock()
        .ok()
        .and_then(|conn| setting(&conn, setting_name).ok().flatten())
        .filter(|key| !key.trim().is_empty());
    saved.or_else(|| {
        std::env::var(env_name)
            .ok()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
    })
}

fn provider_model(app: &App, setting_name: &str, default_model: &str) -> String {
    app.db
        .lock()
        .ok()
        .and_then(|conn| setting(&conn, setting_name).ok().flatten())
        .filter(|model| !model.trim().is_empty())
        .unwrap_or_else(|| default_model.to_owned())
}

fn provider_endpoint(default_endpoint: &str) -> String {
    match std::env::var("CRAWLBOARD_TEST_AI_BASE") {
        Ok(base)
            if base.starts_with("http://127.0.0.1:") || base.starts_with("http://localhost:") =>
        {
            format!("{}/v1/chat/completions", base.trim_end_matches('/'))
        }
        _ => default_endpoint.to_owned(),
    }
}

pub async fn test_provider(app: &App, provider: &str) -> Result<String, String> {
    let (name, setting_name, env_name, model_setting, default_model, endpoint) = match provider {
        "openrouter" => (
            "OpenRouter",
            "openrouter_key",
            "OPENROUTER_API_KEY",
            "openrouter_model",
            "openai/gpt-4o-mini",
            "https://openrouter.ai/api/v1/chat/completions",
        ),
        "nvidia" => (
            "NVIDIA",
            "nvidia_key",
            "NVIDIA_API_KEY",
            "nvidia_model",
            "meta/llama-3.1-70b-instruct",
            "https://integrate.api.nvidia.com/v1/chat/completions",
        ),
        _ => return Err("Unknown AI provider.".into()),
    };
    let key = provider_key(app, setting_name, env_name)
        .ok_or_else(|| format!("No {name} API key is configured."))?;
    let model = provider_model(app, model_setting, default_model);
    call_openai_compatible_audited(
        app,
        name,
        "Provider connectivity test",
        false,
        provider_endpoint(endpoint),
        &key,
        &model,
        "Reply with the single word OK. This is a connectivity test; no CV or job details are sent.",
        false,
    )
    .await
    .map(|_| format!("{name} works (model: {model})."))
}

async fn call_openai_compatible_audited(
    app: &App,
    service: &str,
    task: &str,
    cv_included: bool,
    endpoint: String,
    key: &str,
    model: &str,
    prompt: &str,
    json_mode: bool,
) -> Result<String, String> {
    let audit_id = crate::outbound_start(
        app,
        service,
        task,
        cv_included,
        crate::estimated_tokens(prompt),
    )?;
    let result = call_openai_compatible(&app.http, endpoint, key, model, prompt, json_mode).await;
    crate::outbound_finish(
        app,
        audit_id,
        if result.is_ok() { "success" } else { "failed" },
    )?;
    result
}

async fn call_openai_compatible(
    client: &reqwest::Client,
    endpoint: String,
    key: &str,
    model: &str,
    prompt: &str,
    json_mode: bool,
) -> Result<String, String> {
    let auth = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| "the saved key contains invalid characters".to_owned())?;
    let mut body = json!({
        "model": model,
        "messages": [{"role":"user","content":prompt}],
        "temperature": 0.4
    });
    if json_mode {
        body["response_format"] = json!({"type":"json_object"});
    }
    let response = timeout(
        GEN_TIMEOUT,
        client
            .post(endpoint)
            .header(AUTHORIZATION, auth)
            .timeout(GEN_TIMEOUT)
            .json(&body)
            .send(),
    )
    .await
    .map_err(|_| "no answer within 40 seconds".to_owned())?
    .map_err(|error| {
        format!(
            "could not connect ({})",
            redact(&error.without_url().to_string(), key)
        )
    })?;
    let status = response.status();
    let data = response.json::<Value>().await.unwrap_or_default();
    if !status.is_success() {
        let message = data["error"]["message"]
            .as_str()
            .or_else(|| data["message"].as_str())
            .unwrap_or("the provider returned an error");
        return Err(format!(
            "HTTP {}: {}",
            status.as_u16(),
            redact(&message.chars().take(500).collect::<String>(), key)
        ));
    }
    let content = &data["choices"][0]["message"]["content"];
    let text = if let Some(text) = content.as_str() {
        text.to_owned()
    } else {
        content
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<String>()
            })
            .unwrap_or_default()
    };
    if text.trim().is_empty() {
        return Err("the provider returned an empty answer".into());
    }
    Ok(text)
}

#[derive(serde::Serialize)]
pub struct ModelCheck {
    pub model: String,
    pub status: &'static str, // ok | limit | busy | gone | error
    pub note: String,
}

/// Test each model the key can use with a tiny request.
pub async fn check_all(app: &App) -> Result<Vec<ModelCheck>, String> {
    let key = api_key(app).map_err(key_message)?;
    let mut models = list_models(app, &key).await?;
    let chosen = current_model(app);
    if !models.contains(&chosen) {
        models.insert(0, chosen);
    }
    models.truncate(6);
    let prompt = "Reply with the single word OK.";
    let body = json!({"contents":[{"role":"user","parts":[{"text":prompt}]}],"generationConfig":{"temperature":0,"maxOutputTokens":16}});
    let mut out = Vec::new();
    for model in models {
        let r = audited_gemini_call(
            app,
            &key,
            &model,
            &body,
            "Gemini model check",
            false,
            crate::estimated_tokens(prompt),
        )
        .await;
        let item = match r {
            Ok(_) => {
                if let Ok(mut m) = EXHAUSTED.lock() {
                    m.remove(&model);
                }
                ModelCheck {
                    model,
                    status: "ok",
                    note: "answers".into(),
                }
            }
            Err(e) => {
                if e.kind == Kind::Quota {
                    mark_exhausted(
                        &model,
                        match e.wait {
                            Some(w) if w <= 90 => w + 1,
                            _ => 1800,
                        },
                    );
                }
                let status = match e.kind {
                    Kind::Quota => "limit",
                    Kind::Busy | Kind::Timeout => "busy",
                    Kind::Gone => "gone",
                    _ => "error",
                };
                ModelCheck {
                    model,
                    status,
                    note: short_reason(e.kind).into(),
                }
            }
        };
        out.push(item);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn openai_compatible_provider_uses_local_mock_and_json_mode() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let count = socket.read(&mut chunk).await.unwrap();
                assert_ne!(count, 0, "client closed before sending the request");
                request.extend_from_slice(&chunk[..count]);
                if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let body_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + body_len {
                        break;
                    }
                }
            }
            let response_body = r#"{"choices":[{"message":{"content":"{\"result\":\"ok\"}"}}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        let text = call_openai_compatible(
            &reqwest::Client::new(),
            format!("http://{address}/v1/chat/completions"),
            "mock-provider-key",
            "vendor/mock-model",
            "Return JSON",
            true,
        )
        .await
        .unwrap();
        let request = server.await.unwrap();
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.contains("authorization: Bearer mock-provider-key")
                || headers.contains("Authorization: Bearer mock-provider-key")
        );
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], "vendor/mock-model");
        assert_eq!(body["response_format"]["type"], "json_object");
        assert_eq!(text, r#"{"result":"ok"}"#);
    }

    #[test]
    fn classifies_real_world_errors() {
        let quota = json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your current quota"}});
        assert_eq!(classify(429, &quota), Kind::Quota);
        let busy = json!({"error":{"status":"UNAVAILABLE","message":"This model is currently experiencing high demand."}});
        assert_eq!(classify(503, &busy), Kind::Busy);
        let gone = json!({"error":{"status":"NOT_FOUND","message":"models/gemini-2.5-flash is no longer available to new users."}});
        assert_eq!(classify(404, &gone), Kind::Gone);
        let badkey = json!({"error":{"status":"INVALID_ARGUMENT","message":"API key not valid. Please pass a valid API key."}});
        assert_eq!(classify(400, &badkey), Kind::BadKey);
        assert_eq!(classify(403, &json!({})), Kind::BadKey);
        assert_eq!(
            classify(400, &json!({"error":{"message":"bad json schema"}})),
            Kind::Other
        );
    }

    #[test]
    fn friendly_message_is_not_garbled() {
        let long = "You exceeded your current quota, please check your plan and billing details. For more information on this error, head to: https://ai.google.dev/gemini-api/docs/rate-limits. To monitor your current usage, head to: https://ai.dev/usage?tab=rate-limit.";
        let body = json!({"error":{"message":long}});
        let said = friendly(&body, "");
        assert_eq!(
            said,
            "You exceeded your current quota, please check your plan and billing details."
        );
        assert!(!said.contains("http"));
    }

    #[test]
    fn friendly_cuts_long_text_on_a_word() {
        let long = "word ".repeat(200);
        let said = friendly(&json!({"error":{"message":long}}), "");
        assert!(said.ends_with('…') && said.chars().count() <= 302);
        assert!(!said.contains("wor…") || said.contains("word…"));
    }

    #[test]
    fn keys_never_survive_redaction() {
        let key = "AIzaSyA1234567890abcdefghijklmnopqrstuv";
        let out = redact(
            &format!("bad key {key} here and AIzaSyZZZZZZZZZZZZZZZZZZZZZZZZZ"),
            key,
        );
        assert!(!out.contains("AIza"), "{out}");
        let body = json!({"error":{"message":format!("key {key} invalid")}});
        assert!(!friendly(&body, key).contains("AIza"));
    }

    #[test]
    fn retry_delay_is_read() {
        let b = json!({"error":{"details":[{"@type":"x"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"27.4s"}]}});
        assert_eq!(retry_delay_secs(&b), Some(28));
        assert_eq!(retry_delay_secs(&json!({})), None);
    }

    #[test]
    fn model_ranking_prefers_stable_then_newest_and_drops_junk() {
        let list = [
            "gemini-3.5-flash",
            "gemini-3.8-flash-preview",
            "gemini-3.8-flash",
            "gemini-3.7-flash",
            "gemini-2.5-flash-lite",
            "gemini-2.5-flash",
            "gemini-3.8-flash-image",
            "gemini-2.5-flash-preview-tts",
            "gemini-flash-latest",
            "text-embedding-004",
            "gemini-3.8-pro",
        ]
        .map(String::from)
        .to_vec();
        let r = rank_models(list);
        assert_eq!(
            r,
            vec![
                "gemini-3.8-flash",
                "gemini-3.7-flash",
                "gemini-3.5-flash",
                "gemini-2.5-flash",
                "gemini-3.8-flash-preview",
                "gemini-2.5-flash-lite"
            ]
        );
    }

    #[test]
    fn test_base_only_accepts_loopback() {
        // The default is Google; an override pointing elsewhere is ignored.
        unsafe {
            std::env::set_var("CRAWLBOARD_TEST_GEMINI_BASE", "https://evil.example");
        }
        assert_eq!(base(), GOOGLE);
        unsafe {
            std::env::set_var("CRAWLBOARD_TEST_GEMINI_BASE", "http://127.0.0.1:9999/");
        }
        assert_eq!(base(), "http://127.0.0.1:9999");
        unsafe {
            std::env::remove_var("CRAWLBOARD_TEST_GEMINI_BASE");
        }
    }
}
