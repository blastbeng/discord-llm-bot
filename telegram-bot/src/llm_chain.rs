//! The one way this project talks to a language model.
//!
//! Everything that needs a phrase talks to an OpenAI-compatible **gateway**
//! (LiteLLM) through this module. The deployment names it once — `LLM_ENDPOINTS`
//! is the gateway URL, `LLM_API_KEYS` its key — and `LLM_MODELS` is the chain:
//! a comma-separated, order-meaning list of entries, tried from the first to
//! the last.
//!
//!     LLM_MODELS=openrouter/free,gemini/*,groq/*,ollama-cloud/*,cloudflare/*
//!
//! An entry is either a model id (`openrouter/free`) or a **provider surface**
//! written `provider/*`: a surface is not a model, it is *every model the
//! gateway serves under that prefix*, read at request time from the gateway's
//! own catalogue (`/v1/models` + `/model/info`, where `model_info.mode` tells a
//! chat model from an embedding or a speech one). A model a provider retires
//! therefore cannot linger here as a dead id, and a model it adds is usable
//! without a redeploy.
//!
//! ## What happens when a model is sick
//!
//! The chain is not "a list of endpoints that rotate": it is a list of models
//! with a memory, and the memory is what keeps one broken provider from eating
//! every request.
//!
//! * A **429**, a refused connection or a DNS failure is the network's weather:
//!   it costs a turn, it is never blamed on the model.
//! * A **timeout**, a 5xx, an empty answer, or a 4xx that names the model
//!   (400/404/413/422) *is* the model's fault.
//! * Two attributable failures in a row bench the model for
//!   `LLM_BLACKLIST_BASE_MS` (30 s). Every further offence doubles the sentence,
//!   up to `LLM_BLACKLIST_MAX_MS` (12 h) with up to 20 % jitter. A model earns
//!   its record back only after `LLM_BLACKLIST_FORGIVE_MS` (1 h) without a
//!   single failure, and even then one strike at a time — a model that answers
//!   once between two 500s is flapping, not healthy.
//! * `401`/`402`/`403` are not about a model but about the account (wrong key,
//!   no credit): the whole **surface** is rested for five minutes instead of
//!   learning the same sentence once per id.
//! * `400`/`404`/`413`/`422` additionally mark the id **unfit** for the role —
//!   a whisper model cannot answer a chat completion — rested for 10 minutes
//!   and doubling up to a day. The record is wiped by one good answer.
//!
//! The bench is in memory: it is a property of the network, not of the bot, and
//! it is meant to be forgotten by the next restart.
//!
//! ## How one question walks the chain
//!
//! Groups are walked in the written order, every model of a surface before the
//! next provider is opened, and inside a surface the models are ranked by
//! evidence: the ones that answered before first, the ones nobody has heard
//! from next, the ones that failed last. A question spends at most
//! `LLM_ATTEMPTS_PER_GROUP` (2) attempts per group and `LLM_ATTEMPTS_PER_ASK`
//! (8) overall, always keeping one for the last group, and the whole walk is
//! bounded by `LLM_DEADLINE_MS` (45 s): one hanging model cannot spend the
//! question alone.
//!
//! ## Room to think
//!
//! A reasoning model writes its thinking first and its answer second; with a
//! token budget that only pays for the answer it stops in the middle of the
//! thinking and returns an **empty** `content`. That is not a failure of the
//! model but of the request: an answer cut off with `finish_reason: "length"`
//! is re-asked with twice the room (up to `LLM_GROW_STEPS` times, ceiling
//! 4096 tokens) and is never charged to the model's record.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

// ── Tunables ────────────────────────────────────────────────────────────────

/// How long a surface is rested when one of its ids says the account is
/// refused (401/402/403).
const SURFACE_REFUSAL_TTL: Duration = Duration::from_secs(300);
/// How long a 429 rests one id. A quota is a fact about the hour, not about
/// the model: no strike is charged, but paying the same refusal on every
/// question would starve the models behind it.
const THROTTLE_TTL: Duration = Duration::from_secs(300);
/// How long the gateway catalogue may be trusted before being read again.
const CATALOGUE_TTL: Duration = Duration::from_secs(300);
/// How long a failed catalogue read is remembered before asking again.
const CATALOGUE_RETRY: Duration = Duration::from_secs(30);
/// The first rest of an id that cannot serve a chat completion at all.
const UNFIT_BASE: Duration = Duration::from_secs(600);
/// The ceiling of that rest.
const UNFIT_MAX: Duration = Duration::from_secs(86_400);
/// The shortest request worth sending.
const ATTEMPT_FLOOR: Duration = Duration::from_millis(1_500);
/// The least time left on the question that still makes a "grow" worth sending.
const GROW_MIN: Duration = Duration::from_millis(8_000);
/// The most room a truncated answer may be re-asked with.
const GROW_CEILING_TOKENS: u64 = 4_096;
/// The room a reasoning model needs before it can finish a sentence.
const REASONING_FLOOR_TOKENS: u64 = 600;
/// Attributable failures in a row that bench a model the first time.
const BLACKLIST_THRESHOLD: u32 = 2;
/// The exponent ceiling, so the arithmetic stays far from infinity.
const BLACKLIST_MAX_STRIKES: u32 = 12;

/// The `model_info.mode` values that say an id cannot answer a chat request.
const NON_CHAT_MODES: &[&str] = &[
    "embedding",
    "image_generation",
    "image_edit",
    "audio_speech",
    "audio_transcription",
    "realtime",
    "rerank",
    "moderation",
    "video_generation",
];

/// Name fragments that say what an id is, for the gateways that leave
/// `model_info.mode` empty (the catalogue is usually the raw provider list, so
/// TTS, ASR and image endpoints sit in it unlabelled). These are the ids a chat
/// completion can only reject — a `-tts` voice or a `-image` painter — and
/// skipping them by name is cheaper than learning it one 400 at a time.
const NON_CHAT_MARKERS: &[&str] = &[
    "tts",
    "whisper",
    "embed",
    "rerank",
    "moderation",
    "sd-turbo",
    "stable-diffusion",
    "flux",
    "dall-e",
    "-image",
    "image-",
    "native-audio",
    "audio-preview",
    "transcribe",
    "guard",
];

/// Whether an id is, by its name alone, not something that answers a chat
/// completion. Conservative on purpose: an exclusion costs the provider a model
/// in the chain, so only unambiguous markers are listed.
fn obviously_not_chat(id: &str) -> bool {
    let lower = id.to_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(&lower);
    NON_CHAT_MARKERS.iter().any(|marker| tail.contains(marker))
}

// ── Configuration ───────────────────────────────────────────────────────────

/// One entry of `LLM_MODELS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChainItem {
    /// A concrete model id, sent to the gateway exactly as written.
    Model(String),
    /// A provider surface written `provider/*`, expanded from the catalogue.
    Surface(String),
}

impl ChainItem {
    fn label(&self) -> String {
        match self {
            ChainItem::Model(id) => id.clone(),
            ChainItem::Surface(prefix) => format!("{prefix}/*"),
        }
    }
}

/// The deployment's answer to "where is the model, and which ones".
#[derive(Clone)]
struct Config {
    base_url: String,
    api_key: String,
    chain: Vec<ChainItem>,
    timeout: Duration,
    deadline: Duration,
    attempts_per_ask: usize,
    attempts_per_group: usize,
    blacklist_base: Duration,
    blacklist_max: Duration,
    forgive: Duration,
    grow_steps: u32,
}

fn list(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}

/// `groq/*` → `Some("groq")`; `openrouter/free` → `None`, because a model id may
/// contain a slash and only the trailing `/*` means "every model of a provider".
fn surface_of(spec: &str) -> Option<&str> {
    let prefix = spec.strip_suffix("/*")?;
    if prefix.is_empty() || prefix.contains('*') || prefix.chars().any(char::is_whitespace) {
        return None;
    }
    Some(prefix)
}

fn chain_item(spec: &str) -> Option<ChainItem> {
    if spec.chars().any(char::is_whitespace) {
        return None;
    }
    match surface_of(spec) {
        Some(prefix) => Some(ChainItem::Surface(prefix.to_string())),
        None => Some(ChainItem::Model(spec.to_string())),
    }
}

fn config() -> Config {
    // One gateway, one key: this project talks to LiteLLM and to nothing else.
    // Extra entries are ignored rather than silently rotated, so a leftover
    // `.env` from the multi-endpoint era cannot send a key to a foreign host.
    let endpoints = list("LLM_ENDPOINTS");
    let keys = list("LLM_API_KEYS");
    let chain: Vec<ChainItem> = list("LLM_MODELS").iter().filter_map(|s| chain_item(s)).collect();
    Config {
        base_url: endpoints
            .first()
            .map(|url| url.trim_end_matches('/').to_string())
            .unwrap_or_default(),
        api_key: keys.first().cloned().unwrap_or_default(),
        chain,
        timeout: Duration::from_millis(env_u64("LLM_TIMEOUT_MS", 30_000, 1_000, 180_000)),
        deadline: Duration::from_millis(env_u64("LLM_DEADLINE_MS", 45_000, 2_000, 180_000)),
        attempts_per_ask: env_u64("LLM_ATTEMPTS_PER_ASK", 8, 1, 40) as usize,
        attempts_per_group: env_u64("LLM_ATTEMPTS_PER_GROUP", 2, 1, 40) as usize,
        blacklist_base: Duration::from_millis(env_u64(
            "LLM_BLACKLIST_BASE_MS",
            30_000,
            5_000,
            600_000,
        )),
        blacklist_max: Duration::from_millis(env_u64(
            "LLM_BLACKLIST_MAX_MS",
            12 * 3_600_000,
            60_000,
            7 * 24 * 3_600_000,
        )),
        forgive: Duration::from_millis(env_u64(
            "LLM_BLACKLIST_FORGIVE_MS",
            3_600_000,
            60_000,
            7 * 24 * 3_600_000,
        )),
        grow_steps: env_u64("LLM_GROW_STEPS", 2, 0, 6) as u32,
    }
}

/// Whether a gateway and a chain are configured at all.
pub fn is_configured() -> bool {
    let cfg = config();
    !cfg.base_url.is_empty() && !cfg.chain.is_empty()
}

/// How many entries the chain has (a surface counts once).
pub fn chain_len() -> usize {
    config().chain.len()
}

/// The configured chain, safe to log: no key, no request.
pub fn describe() -> String {
    let cfg = config();
    if cfg.base_url.is_empty() || cfg.chain.is_empty() {
        return "not configured".to_string();
    }
    let chain = cfg
        .chain
        .iter()
        .map(|item| item.label())
        .collect::<Vec<_>>()
        .join(",");
    format!("{} -> {chain}", cfg.base_url)
}

// ── State ───────────────────────────────────────────────────────────────────

/// What has been measured of one model id. In memory on purpose: it is a
/// property of the network, not of the bot.
#[derive(Clone, Default)]
struct Health {
    /// Consecutive attributable failures.
    failures: u32,
    /// Answers served since the record was opened.
    successes: u64,
    /// Until when the model is benched, if it is.
    blacklisted_until: Option<Instant>,
    /// How many times it has ever been benched: the exponent of the sentence.
    strikes: u32,
    /// When it failed last, so the record can be earned back after a quiet hour.
    last_failure: Option<Instant>,
    /// The last thing that went wrong, for the log line.
    reason: String,
}

/// An id that said it cannot serve a chat completion at all.
#[derive(Clone)]
struct Unfit {
    until: Instant,
    reason: String,
    strikes: u32,
}

/// The gateway's own opinion of what it serves.
#[derive(Clone)]
struct Catalogue {
    /// The ids that may be sent a chat request.
    chat: Vec<String>,
    fetched_at: Instant,
    len: usize,
    /// A list that shrank may still be loading: trust it for less time.
    warming: bool,
}

#[derive(Default)]
struct State {
    catalogue: Option<Catalogue>,
    catalogue_failed_at: Option<Instant>,
    health: HashMap<String, Health>,
    unfit: HashMap<String, Unfit>,
    /// Provider-wide refusals (bad key, no credit), keyed by surface prefix.
    surface_refusals: HashMap<String, (Instant, String)>,
    /// The room the chain turned out to need, so the next question of the same
    /// shape does not pay for the same discovery.
    grown_floor: u64,
}

/// The shared memory of every request in this process.
fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(State::default()))
        .lock()
        // A poisoned lock is still better than a bot that stops speaking: the
        // data behind it is a bench, not the state of the world.
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── HTTP ────────────────────────────────────────────────────────────────────

/// A reqwest DNS resolver that resolves hostnames to IPv4 addresses only.
/// See `tts.rs` `Ipv4OnlyResolver` for the rationale: Docker bridge containers
/// have no IPv6 connectivity, but DNS still returns IPv6 addresses, which makes
/// connections unreliable.
#[derive(Clone)]
struct Ipv4OnlyResolver;

impl reqwest::dns::Resolve for Ipv4OnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .collect();
            let ipv4: Vec<std::net::SocketAddr> =
                addrs.iter().filter(|a| a.is_ipv4()).copied().collect();
            let chosen: Vec<std::net::SocketAddr> = if ipv4.is_empty() { addrs } else { ipv4 };
            let iter: Box<dyn Iterator<Item = std::net::SocketAddr> + Send> =
                Box::new(chosen.into_iter());
            Ok(iter)
        })
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .dns_resolver(Arc::new(Ipv4OnlyResolver))
            .build()
            .expect("Failed to build the LLM gateway client")
    })
}

// ── Requests ────────────────────────────────────────────────────────────────

/// One question to the chain.
pub struct ChatRequest<'a> {
    /// The OpenAI-compatible `messages` array.
    pub messages: &'a [Value],
    /// The room the caller asks for; a truncation may grow it.
    pub max_tokens: u64,
    pub temperature: f64,
    /// Ask for a JSON object. Dropped for a model that rejects the field.
    pub json: bool,
    /// Where the call comes from, for the log line (`ask`, `welcome`, …).
    pub label: &'a str,
}

/// Ask the chain one question and return the text of the answer.
///
/// Every model of the chain is tried in order until one answers; the ones that
/// are benched, unfit or already asked in this question are skipped. The error
/// is the last failure seen, so the log says *why* the bot stayed silent.
pub async fn chat(req: ChatRequest<'_>) -> Result<String, String> {
    let cfg = config();
    if cfg.base_url.is_empty() || cfg.chain.is_empty() {
        return Err("No LLM gateway configured (set LLM_ENDPOINTS and LLM_MODELS)".to_string());
    }

    let groups = resolve_chain(&cfg).await;
    if groups.is_empty() {
        return Err("No model of the chain is available right now".to_string());
    }

    let deadline = Instant::now() + cfg.deadline;
    let last = groups.len() - 1;
    let mut attempts = 0usize;
    let mut last_error = String::new();
    let mut asked: HashSet<String> = HashSet::new();

    for (index, group) in groups.iter().enumerate() {
        let queue = ordered(group);
        for id in queue {
            if asked.contains(&id) {
                continue;
            }
            if Instant::now() >= deadline {
                last_error = format!("deadline of {} ms reached", cfg.deadline.as_millis());
                break;
            }
            // The ceiling is spent from the front, but every provider behind the
            // one being walked keeps one attempt: a question must never walk a
            // whole surface of dead ids while the models after it go unasked.
            if index < last && attempts + 1 >= cfg.attempts_per_ask {
                break;
            }
            if attempts >= cfg.attempts_per_ask {
                break;
            }
            if queue_position_spent(&asked, group) >= cfg.attempts_per_group {
                break;
            }

            asked.insert(id.clone());
            attempts += 1;
            let started = Instant::now();
            match ask_model(&cfg, &id, &req, deadline).await {
                Ok(content) => {
                    record_success(&cfg, &id);
                    log::info!(
                        "llm_chain: {} answered by {} in {} ms (attempt {}/{})",
                        req.label,
                        id,
                        started.elapsed().as_millis(),
                        attempts,
                        cfg.attempts_per_ask
                    );
                    return Ok(content);
                }
                Err(failure) => {
                    if let Some(status) = failure.status {
                        note_provider_refusal(&cfg, &id, status);
                        if status == 429 {
                            note_throttled(&id);
                        }
                        if is_unfit_status(status) {
                            note_unfit(&id, status);
                        }
                    }
                    record_failure(&cfg, &id, &failure);
                    log::warn!(
                        "llm_chain: {} — {} failed in {} ms: {}{}",
                        req.label,
                        id,
                        started.elapsed().as_millis(),
                        failure.message,
                        if failure.fault { "" } else { " (not charged to the model)" }
                    );
                    last_error = format!("{id}: {}", failure.message);
                }
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }

    Err(format!("All models of the chain failed. Last error: {last_error}"))
}

/// How many ids of this surface this question has already asked.
fn queue_position_spent(asked: &HashSet<String>, group: &[String]) -> usize {
    group.iter().filter(|id| asked.contains(*id)).count()
}

/// One failure of one model, with the three facts the chain needs about it.
#[derive(Clone)]
struct Failure {
    message: String,
    /// Blame the model (timeout, 5xx, empty answer, a 4xx that names it).
    fault: bool,
    /// Asking the same question again would get the same answer.
    no_retry: bool,
    /// The answer did not fit: ask again with more room, never blame the model.
    truncation: bool,
    status: Option<u16>,
}

impl Failure {
    fn local(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            fault: true,
            no_retry: true,
            truncation: false,
            status: None,
        }
    }

    fn http(status: u16, message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            fault: model_fault(status),
            no_retry: status < 500,
            truncation: false,
            status: Some(status),
        }
    }

    fn truncated(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            fault: false,
            no_retry: true,
            truncation: true,
            status: None,
        }
    }
}

/// HTTP statuses that say something about the *model*, not about the network.
fn model_fault(status: u16) -> bool {
    matches!(status, 400 | 404 | 413 | 422) || status >= 500
}

/// Statuses that say *this id cannot hold this role at all*.
fn is_unfit_status(status: u16) -> bool {
    matches!(status, 400 | 404 | 413 | 422)
}

/// Statuses that are about the account behind a surface, not about a model.
fn is_provider_refusal(status: u16) -> bool {
    matches!(status, 401 | 402 | 403)
}

fn preview(body: &str) -> String {
    let cleaned = body.split_whitespace().collect::<Vec<_>>().join(" ");
    cleaned.chars().take(240).collect()
}

/// One honest attempt at one model, with the grow ladder for truncated answers.
async fn ask_model(
    cfg: &Config,
    id: &str,
    req: &ChatRequest<'_>,
    deadline: Instant,
) -> Result<String, Failure> {
    let mut tokens = {
        let st = state();
        req.max_tokens.max(st.grown_floor).max(1)
    };
    let mut last: Option<Failure> = None;
    let mut failures = 0u32;
    let mut grows = 0u32;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(last.unwrap_or_else(|| Failure::local("deadline reached")));
        }
        let remaining = deadline.saturating_duration_since(now);
        let timeout = cfg.timeout.min(remaining.max(ATTEMPT_FLOOR));

        match once(cfg, id, req, tokens, timeout).await {
            Ok(content) => {
                if grows > 0 {
                    let mut st = state();
                    st.grown_floor = st.grown_floor.max(tokens);
                }
                return Ok(content);
            }
            Err(failure) => {
                if failure.truncation && grows < cfg.grow_steps {
                    if deadline.saturating_duration_since(Instant::now()) < GROW_MIN {
                        return Err(failure);
                    }
                    grows += 1;
                    tokens = (tokens * 2)
                        .max(REASONING_FLOOR_TOKENS)
                        .min(GROW_CEILING_TOKENS.max(req.max_tokens));
                    log::info!(
                        "llm_chain: {id} was cut off before answering, re-asking with {tokens} tokens"
                    );
                    continue;
                }
                failures += 1;
                let terminal = failure.no_retry || failures >= 2;
                last = Some(failure);
                if terminal {
                    return Err(last.unwrap_or_else(|| Failure::local("no answer")));
                }
            }
        }
    }
}

async fn send(
    cfg: &Config,
    url: &str,
    body: &Value,
    timeout: Duration,
) -> Result<reqwest::Response, Failure> {
    let mut request = client().post(url).json(body).timeout(timeout);
    if !cfg.api_key.is_empty() {
        request = request.bearer_auth(&cfg.api_key);
    }
    request.send().await.map_err(|err| {
        if err.is_timeout() {
            Failure {
                message: format!("timeout after {} ms", timeout.as_millis()),
                // A model that hangs is a model that did not answer this question
                // in the time a person is willing to wait.
                fault: true,
                no_retry: true,
                truncation: false,
                status: None,
            }
        } else {
            // A refused connection or a DNS failure is the network's weather:
            // it costs a turn, it is never held against the model.
            Failure {
                message: format!("connection failed: {err}"),
                fault: false,
                no_retry: true,
                truncation: false,
                status: None,
            }
        }
    })
}

async fn once(
    cfg: &Config,
    id: &str,
    req: &ChatRequest<'_>,
    tokens: u64,
    timeout: Duration,
) -> Result<String, Failure> {
    let url = format!("{}/chat/completions", cfg.base_url);
    let mut body = json!({
        "model": id,
        "messages": req.messages,
        "stream": false,
        "temperature": req.temperature,
        "max_tokens": tokens,
    });
    if req.json {
        body["response_format"] = json!({"type": "json_object"});
    }

    let mut response = send(cfg, &url, &body, timeout).await?;
    if response.status() == reqwest::StatusCode::BAD_REQUEST && req.json {
        // Some OpenAI-compatible backends refuse `response_format`. The prompt
        // already asks for JSON and the answer is validated anyway, so the field
        // is dropped instead of losing the model to a 400.
        log::warn!("llm_chain: {id} rejected response_format (HTTP 400), retrying without it");
        if let Some(obj) = body.as_object_mut() {
            obj.remove("response_format");
        }
        response = send(cfg, &url, &body, timeout).await?;
    }

    let status = response.status();
    if !status.is_success() {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(|value| format!(" (retry-after {value})"))
            .unwrap_or_default();
        let text = response.text().await.unwrap_or_default();
        return Err(Failure::http(
            status.as_u16(),
            format!("HTTP {}{retry_after}: {}", status.as_u16(), preview(&text)),
        ));
    }

    let payload: Value = response.json().await.map_err(|err| Failure {
        message: format!("unparsable answer: {err}"),
        fault: true,
        no_retry: true,
        truncation: false,
        status: None,
    })?;

    let choice = payload.get("choices").and_then(|choices| choices.get(0));
    let finish = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(|f| f.as_str())
        .unwrap_or("");
    let message = choice.and_then(|c| c.get("message"));
    // Where a model puts its answer, and where it puts its thinking. A reasoning
    // model writes the second first, so reading only `content` declares a
    // healthy model "empty" one sentence at a time.
    let content = first_text(message.and_then(|m| m.get("content")));
    let reasoning = first_text(
        message
            .and_then(|m| m.get("reasoning_content"))
            .or_else(|| message.and_then(|m| m.get("reasoning"))),
    );
    // A cut-off thought is not an answer: `reasoning` is read only when the
    // model actually stopped.
    let text = if !content.is_empty() {
        content
    } else if finish == "length" {
        String::new()
    } else {
        reasoning
    };

    if text.is_empty() {
        if finish == "length" {
            return Err(Failure::truncated("truncated before answering"));
        }
        return Err(Failure {
            message: format!("empty answer (finish_reason: {finish})"),
            fault: true,
            no_retry: true,
            truncation: false,
            status: None,
        });
    }

    // A JSON answer cut off in the middle cannot be parsed: the room was too
    // small, the model was not sick.
    if req.json && finish == "length" {
        return Err(Failure::truncated("answer cut off: the JSON was incomplete"));
    }

    Ok(text)
}

fn first_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(|text| text.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

// ── The catalogue (surfaces → ids) ──────────────────────────────────────────

async fn get_json(cfg: &Config, url: &str, timeout: Duration) -> Option<Value> {
    let mut request = client().get(url).timeout(timeout);
    if !cfg.api_key.is_empty() {
        request = request.bearer_auth(&cfg.api_key);
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => response.json().await.ok(),
        Ok(response) => {
            log::warn!("llm_chain: {url} answered {}", response.status());
            None
        }
        Err(err) => {
            log::warn!("llm_chain: {url} unreachable: {err}");
            None
        }
    }
}

/// The ids the gateway says it serves, and which of them can answer a chat
/// request. Cached: expanding `gemini/*` must not cost a round trip per request.
async fn catalogue(cfg: &Config) -> Catalogue {
    let now = Instant::now();
    {
        let st = state();
        if let Some(cat) = &st.catalogue {
            let ttl = if cat.warming {
                CATALOGUE_RETRY
            } else {
                CATALOGUE_TTL
            };
            if now.duration_since(cat.fetched_at) < ttl {
                return cat.clone();
            }
        }
        if let Some(failed) = st.catalogue_failed_at {
            if now.duration_since(failed) < CATALOGUE_RETRY {
                if let Some(cat) = &st.catalogue {
                    return cat.clone();
                }
            }
        }
    }

    let timeout = Duration::from_secs(10);
    let models_url = format!("{}/models", cfg.base_url);
    let info_url = format!("{}/model/info", cfg.base_url);
    let (models, info) = tokio::join!(
        get_json(cfg, &models_url, timeout),
        get_json(cfg, &info_url, timeout)
    );

    let Some(models) = models else {
        let mut st = state();
        st.catalogue_failed_at = Some(now);
        log::warn!("llm_chain: the gateway catalogue is unavailable, surfaces cannot be expanded");
        return Catalogue {
            chat: Vec::new(),
            fetched_at: now,
            len: 0,
            warming: false,
        };
    };

    let mut ids: HashSet<String> = HashSet::new();
    if let Some(data) = models.get("data").and_then(|d| d.as_array()) {
        for entry in data {
            if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                if !id.is_empty() {
                    ids.insert(id.to_string());
                }
            }
        }
    }

    // Capability, as the gateway declares it. A missing `mode` means "not
    // said", and the id is treated as chat-capable — the `unfit` record is what
    // learns otherwise, one 400 at a time.
    let mut not_chat: HashSet<String> = HashSet::new();
    if let Some(data) = info.and_then(|body| body.get("data").cloned()) {
        if let Some(data) = data.as_array() {
            for entry in data {
                let name = entry
                    .get("model_name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                ids.insert(name.to_string());
                let mode = entry
                    .get("model_info")
                    .and_then(|i| i.get("mode"))
                    .and_then(|m| m.as_str())
                    .unwrap_or_default();
                if NON_CHAT_MODES.contains(&mode) {
                    not_chat.insert(name.to_string());
                }
            }
        }
    }

    let mut chat: Vec<String> = ids
        .iter()
        .filter(|id| !not_chat.contains(*id) && !obviously_not_chat(id))
        .cloned()
        .collect();
    chat.sort();

    let previous = {
        let st = state();
        st.catalogue.as_ref().map(|cat| cat.len)
    };
    let result = Catalogue {
        len: ids.len(),
        // A list that shrank may still be loading.
        warming: previous.is_some_and(|len| ids.len() < len),
        chat,
        fetched_at: now,
    };

    {
        let mut st = state();
        log::info!(
            "llm_chain: catalogue refreshed, {} ids of which {} can answer a chat request",
            result.len,
            result.chat.len()
        );
        st.catalogue = Some(result.clone());
        st.catalogue_failed_at = None;
    }
    result
}

/// Turn the configured chain into the ids a request may ask, surfaces expanded.
async fn resolve_chain(cfg: &Config) -> Vec<Vec<String>> {
    let needs_catalogue = cfg
        .chain
        .iter()
        .any(|item| matches!(item, ChainItem::Surface(_)));
    let catalogue = if needs_catalogue {
        Some(self::catalogue(cfg).await)
    } else {
        None
    };
    let now = Instant::now();

    let mut groups: Vec<Vec<String>> = Vec::new();
    for item in &cfg.chain {
        match item {
            ChainItem::Model(id) => groups.push(vec![id.clone()]),
            ChainItem::Surface(prefix) => {
                let resting = {
                    let st = state();
                    st.surface_refusals
                        .get(prefix)
                        .is_some_and(|(until, _)| *until > now)
                };
                if resting {
                    log::warn!(
                        "llm_chain: {prefix}/* is resting after a provider-wide refusal"
                    );
                    continue;
                }
                let prefix_dot = format!("{prefix}/");
                let ids: Vec<String> = catalogue
                    .as_ref()
                    .map(|cat| {
                        cat.chat
                            .iter()
                            .filter(|id| id.starts_with(&prefix_dot))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    log::warn!("llm_chain: {prefix}/* expanded to no model");
                    continue;
                }
                log::debug!("llm_chain: {prefix}/* expanded to {} models", ids.len());
                groups.push(ids);
            }
        }
    }
    groups
}

// ── Ordering and health ─────────────────────────────────────────────────────

/// The order in which a surface is asked: models that answered first, models
/// nobody has heard from next, models that failed last. Benched and unfit ids
/// are not in the list at all — they are spent, not skipped.
fn ordered(group: &[String]) -> Vec<String> {
    use rand::seq::SliceRandom;

    let now = Instant::now();
    let st = state();
    let mut tiers: [Vec<String>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut service: HashMap<String, u64> = HashMap::new();
    let mut penalty: HashMap<String, u32> = HashMap::new();
    for id in group {
        match st.health.get(id) {
            Some(health) => {
                if !usable(health, now) {
                    continue;
                }
                if st.unfit.get(id).is_some_and(|entry| entry.until > now) {
                    continue;
                }
                service.insert(id.clone(), health.successes);
                penalty.insert(id.clone(), health.failures);
                let tier = if health.failures > 0 || health.strikes > 0 {
                    2
                } else if health.successes > 0 {
                    0
                } else {
                    1
                };
                tiers[tier].push(id.clone());
            }
            None => tiers[1].push(id.clone()),
        }
    }
    drop(st);

    let mut rng = rand::thread_rng();
    for tier in tiers.iter_mut() {
        tier.shuffle(&mut rng);
    }
    tiers[0].sort_by_key(|id| std::cmp::Reverse(service.get(id).copied().unwrap_or(0)));
    tiers[2].sort_by_key(|id| penalty.get(id).copied().unwrap_or(0));

    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for tier in tiers.iter() {
        for id in tier {
            if seen.insert(id.clone()) {
                out.push(id.clone());
            }
        }
    }
    out
}

/// Is this model worth a request right now? A model whose sentence is over is a
/// coin toss, so it earns its way back instead of being trusted at once.
fn usable(health: &Health, now: Instant) -> bool {
    match health.blacklisted_until {
        None => true,
        Some(until) => now >= until && rand::random::<f64>() < 0.5,
    }
}

fn record_success(cfg: &Config, id: &str) {
    let now = Instant::now();
    let mut st = state();
    // An id that answered is an id that can answer: the "cannot serve a chat
    // completion" record is a measurement, and it is wiped by the opposite one.
    st.unfit.remove(id);
    let health = st.health.entry(id.to_string()).or_default();
    health.failures = 0;
    health.successes += 1;
    if health.successes >= 2 {
        health.blacklisted_until = None;
        // A couple of answers end the *sentence*, not the *record*: the strikes
        // are earned back one at a time, and only after a quiet stretch.
        if let Some(last) = health.last_failure {
            if now.duration_since(last) >= cfg.forgive {
                health.strikes = health.strikes.saturating_sub(1);
                if health.strikes == 0 {
                    health.reason.clear();
                }
            }
        }
    }
}

fn record_failure(cfg: &Config, id: &str, failure: &Failure) {
    // Only a failure the model can be blamed for costs it its place.
    if !failure.fault {
        return;
    }
    let now = Instant::now();
    let mut st = state();
    let health = st.health.entry(id.to_string()).or_default();
    health.reason = failure.message.clone();
    health.failures += 1;
    health.successes = 0;
    health.last_failure = Some(now);
    // A model already benched before does not get the benefit of the doubt any
    // more: one attributable failure is enough to bench it again.
    let threshold = if health.strikes >= 2 {
        1
    } else {
        BLACKLIST_THRESHOLD
    };
    let serving = health.blacklisted_until.is_some_and(|until| now < until);
    if health.failures >= threshold && !serving {
        let strikes = (health.strikes + 1).min(BLACKLIST_MAX_STRIKES);
        let span = cfg
            .blacklist_base
            .mul_f64(2f64.powi(strikes as i32 - 1))
            .min(cfg.blacklist_max);
        let jitter = span.mul_f64(rand::random::<f64>() * 0.2);
        health.strikes = strikes;
        health.blacklisted_until = Some(now + span + jitter);
        log::warn!(
            "llm_chain: benching {id} for {} s (strike {strikes}): {}",
            (span + jitter).as_secs(),
            failure.message
        );
    }
}

/// A 429 pauses one id without putting a mark on its record: the quota is
/// somebody else's arithmetic, and the model may be perfectly fine tomorrow.
fn note_throttled(id: &str) {
    let now = Instant::now();
    let mut st = state();
    let health = st.health.entry(id.to_string()).or_default();
    let already = health.blacklisted_until.is_some_and(|until| until > now);
    if !already {
        health.blacklisted_until = Some(now + THROTTLE_TTL);
        log::warn!(
            "llm_chain: throttling {id} for {} s after HTTP 429",
            THROTTLE_TTL.as_secs()
        );
    }
}

fn note_unfit(id: &str, status: u16) {
    let now = Instant::now();
    let mut st = state();
    let entry = st.unfit.entry(id.to_string()).or_insert(Unfit {
        until: now,
        reason: String::new(),
        strikes: 0,
    });
    entry.strikes = (entry.strikes + 1).min(BLACKLIST_MAX_STRIKES);
    let span = UNFIT_BASE
        .mul_f64(2f64.powi(entry.strikes as i32 - 1))
        .min(UNFIT_MAX);
    entry.reason = format!("HTTP {status}: this id does not serve chat completions");
    entry.until = now + span;
    log::warn!(
        "llm_chain: resting {id} for {} s: {}",
        span.as_secs(),
        entry.reason
    );
}

/// A provider-wide refusal rests the surface and nothing else: 401/402/403 are
/// about the account, never about one model.
fn note_provider_refusal(cfg: &Config, id: &str, status: u16) {
    if !is_provider_refusal(status) {
        return;
    }
    let Some(prefix) = cfg.chain.iter().find_map(|item| match item {
        ChainItem::Surface(prefix) if id.starts_with(&format!("{prefix}/")) => Some(prefix.clone()),
        _ => None,
    }) else {
        return;
    };
    let mut st = state();
    st.surface_refusals.insert(
        prefix.clone(),
        (
            Instant::now() + SURFACE_REFUSAL_TTL,
            format!("HTTP {status}: the provider refused every model"),
        ),
    );
    log::warn!(
        "llm_chain: {prefix}/* rested for {} s after HTTP {status}",
        SURFACE_REFUSAL_TTL.as_secs()
    );
}

/// A one-line report of what is benched, for the operator reading the log.
pub fn resting_report() -> String {
    let now = Instant::now();
    let st = state();
    let mut parts: Vec<String> = Vec::new();
    for (id, health) in st.health.iter() {
        if let Some(until) = health.blacklisted_until {
            if until > now {
                parts.push(format!(
                    "{id} ({} s, {} strike{})",
                    until.duration_since(now).as_secs(),
                    health.strikes,
                    if health.strikes == 1 { "" } else { "s" }
                ));
            }
        }
    }
    for (id, entry) in st.unfit.iter() {
        if entry.until > now {
            parts.push(format!(
                "{id} (unfit, {} s)",
                entry.until.duration_since(now).as_secs()
            ));
        }
    }
    for (surface, (until, reason)) in st.surface_refusals.iter() {
        if *until > now {
            parts.push(format!(
                "{surface}/* ({}, {} s)",
                reason,
                until.duration_since(now).as_secs()
            ));
        }
    }
    if parts.is_empty() {
        "nothing resting".to_string()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_surface_is_only_the_trailing_star() {
        assert_eq!(surface_of("groq/*"), Some("groq"));
        assert_eq!(surface_of("openrouter/free"), None);
        assert_eq!(surface_of("gemini/models/*"), Some("gemini/models"));
        assert_eq!(surface_of("/*"), None);
        assert_eq!(surface_of("a/*/b"), None);
    }

    #[test]
    fn a_chain_entry_keeps_model_ids_with_slashes() {
        assert_eq!(
            chain_item("openrouter/free"),
            Some(ChainItem::Model("openrouter/free".to_string()))
        );
        assert_eq!(
            chain_item("ollama-cloud/*"),
            Some(ChainItem::Surface("ollama-cloud".to_string()))
        );
        assert_eq!(chain_item("has space"), None);
    }

    #[test]
    fn the_first_text_finds_an_answer_in_content_parts() {
        let value = json!([{"type": "text", "text": "ciao"}, {"type": "text", "text": "mondo"}]);
        assert_eq!(first_text(Some(&value)), "ciao mondo");
        assert_eq!(first_text(None), "");
    }

    #[test]
    fn only_a_model_fault_benches_a_model() {
        assert!(model_fault(500));
        assert!(model_fault(400));
        assert!(model_fault(404));
        // The network's weather and the account's problems are not model faults.
        assert!(!model_fault(429));
        assert!(!model_fault(401));
        assert!(!model_fault(402));
        assert!(!model_fault(403));
    }
}
