use crate::{
    colour,
    gui::UiBridge,
    matcher, phash,
    store::AppStore,
    vision::{self, VisionModel},
};
use anyhow::Result;
use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, options, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Notify};
use tracing::{info, warn};

const SKIP_NOTIF_WORDS: &[&str] = &[
    "liked",
    "curtiu",
    "following",
    "seguir",
    "commented",
    "comentou",
    "replied",
    "respondeu",
    "sent you",
    "enviou uma mensagem",
    "mentioned",
    "mencionou",
    "live video",
    "ao vivo",
];

#[derive(Debug, Clone, Serialize)]
pub struct FetchJob {
    pub job_id: u64,
    pub username: String,
}

#[derive(Clone)]
pub struct IgDispatcher {
    jobs: Arc<Mutex<VecDeque<FetchJob>>>,
    notify: Arc<Notify>,
    next_id: Arc<AtomicU64>,
}

impl IgDispatcher {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(Mutex::new(VecDeque::new())),
            notify: Arc::new(Notify::new()),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub async fn enqueue(&self, username: String) -> u64 {
        let job_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.jobs
            .lock()
            .await
            .push_back(FetchJob { job_id, username });
        self.notify.notify_waiters();
        job_id
    }

    pub(crate) async fn wait_next(&self, timeout: Duration) -> Option<FetchJob> {
        if let Some(job) = self.jobs.lock().await.pop_front() {
            return Some(job);
        }
        let _ = tokio::time::timeout(timeout, self.notify.notified()).await;
        self.jobs.lock().await.pop_front()
    }
}

#[derive(Clone)]
struct IgState {
    vision: VisionModel,
    store: AppStore,
    ui: UiBridge,
    dispatcher: IgDispatcher,
    seen_ids: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Deserialize)]
pub struct IosNotifyRequest {
    pub token: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub username: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FirefoxDropRequest {
    pub event_id: String,
    pub account: String,
    pub caption: Option<String>,
    pub post_url: Option<String>,
    pub image_base64: String,
}

#[derive(Debug, Deserialize)]
pub struct ConfirmRequest {
    pub label: String,
    pub reply_text: String,
    pub posted: bool,
}

#[derive(Debug, Serialize)]
pub struct FirefoxDropResponse {
    pub matched: bool,
    pub label: Option<String>,
    pub reply_text: Option<String>,
    pub auto_comment: bool,
    pub delay_ms: u64,
}

impl FirefoxDropResponse {
    fn no_match() -> Self {
        Self {
            matched: false,
            label: None,
            reply_text: None,
            auto_comment: false,
            delay_ms: 0,
        }
    }
}

pub(crate) fn build_app(
    vision: VisionModel,
    store: AppStore,
    ui: UiBridge,
    dispatcher: IgDispatcher,
) -> Router {
    let state = IgState {
        vision,
        store,
        ui,
        dispatcher,
        seen_ids: Arc::new(Mutex::new(HashSet::new())),
    };

    Router::new()
        .route("/instagram/status", get(status_handler))
        .route("/instagram/notify", post(ios_notify_handler))
        .route("/instagram/notify", options(cors_preflight))
        .route("/instagram/next-job", get(next_job_handler))
        .route("/instagram/next-job", options(cors_preflight))
        .route("/instagram/drop", post(drop_handler))
        .route("/instagram/drop", options(cors_preflight))
        .route("/instagram/confirmed", post(confirmed_handler))
        .route("/instagram/confirmed", options(cors_preflight))
        .with_state(state)
}

pub async fn serve(
    vision: VisionModel,
    store: AppStore,
    ui: UiBridge,
    dispatcher: IgDispatcher,
) -> Result<()> {
    let app = build_app(vision, store, ui, dispatcher);
    let listener = tokio::net::TcpListener::bind("0.0.0.0:8090").await?;
    info!("Instagram bridge listening on 0.0.0.0:8090");
    axum::serve(listener, app).await?;
    Ok(())
}

fn cors_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type, x-drop-token"),
    );
    h
}

async fn cors_preflight() -> impl IntoResponse {
    (StatusCode::NO_CONTENT, cors_headers())
}

async fn status_handler(State(state): State<IgState>) -> impl IntoResponse {
    state.ui.mark_firefox_seen();
    let active_previews = state
        .store
        .wishlist
        .read()
        .await
        .items
        .iter()
        .filter(|i| !i.claimed)
        .count();
    let (paused, auto_comment) = {
        let cfg = state.store.config.read().await;
        (cfg.paused, cfg.ig_auto_comment)
    };
    let body = serde_json::json!({
        "ok": true,
        "active_previews": active_previews,
        "paused": paused,
        "auto_comment": auto_comment,
    });
    (StatusCode::OK, cors_headers(), Json(body))
}

async fn ios_notify_handler(
    State(state): State<IgState>,
    headers: HeaderMap,
    Json(req): Json<IosNotifyRequest>,
) -> impl IntoResponse {
    let expected = state.store.config.read().await.ig_shortcut_token.clone();
    let supplied = req.token.as_deref().or_else(|| {
        headers
            .get("x-drop-token")
            .and_then(|v| v.to_str().ok())
    });

    if supplied != Some(expected.as_str()) {
        state.ui.debug("iOS notify rejected (invalid code).");
        return (
            StatusCode::UNAUTHORIZED,
            cors_headers(),
            Json(serde_json::json!({ "ok": false })),
        );
    }

    if state.store.config.read().await.paused {
        return (
            StatusCode::OK,
            cors_headers(),
            Json(serde_json::json!({ "ok": true, "skipped": "paused" })),
        );
    }

    let title = req.title.as_deref().unwrap_or("").trim();
    let body = req.body.as_deref().unwrap_or("").trim();
    let combined_lower = format!("{title} {body}").to_lowercase();

    if SKIP_NOTIF_WORDS.iter().any(|w| combined_lower.contains(w)) {
        state.ui.debug(format!("iOS notification ignored (not a post): {body}"));
        return (
            StatusCode::OK,
            cors_headers(),
            Json(serde_json::json!({ "ok": true, "skipped": "non_post" })),
        );
    }

    let username = req
        .username
        .as_deref()
        .and_then(clean_handle)
        .or_else(|| extract_username(title, body));

    let Some(username) = username else {
        state.ui.debug(format!(
            "iOS notification had no shop handle: title='{title}' body='{body}'"
        ));
        return (
            StatusCode::OK,
            cors_headers(),
            Json(serde_json::json!({ "ok": true, "skipped": "no_handle" })),
        );
    };

    let job_id = state.dispatcher.enqueue(username.clone()).await;
    info!(username = %username, job_id, "Queued Instagram check from iOS 27 notification");
    state
        .ui
        .debug(format!("iPhone ping -> checking @{username} in Firefox (job #{job_id})."));

    (
        StatusCode::ACCEPTED,
        cors_headers(),
        Json(serde_json::json!({ "ok": true, "username": username, "job_id": job_id })),
    )
}

async fn next_job_handler(State(state): State<IgState>) -> impl IntoResponse {
    state.ui.mark_firefox_seen();
    match state.dispatcher.wait_next(Duration::from_secs(25)).await {
        Some(job) => (StatusCode::OK, cors_headers(), Json(job)).into_response(),
        None => (StatusCode::NO_CONTENT, cors_headers()).into_response(),
    }
}

async fn confirmed_handler(
    State(state): State<IgState>,
    Json(req): Json<ConfirmRequest>,
) -> impl IntoResponse {
    if req.posted {
        state.ui.log(format!(
            "Instagram: replied '{}' on '{}'.",
            req.reply_text, req.label
        ));
    } else {
        state.ui.log(format!(
            "Instagram: matched '{}' — ready to paste '{}'.",
            req.label, req.reply_text
        ));
    }
    (StatusCode::OK, cors_headers())
}

async fn drop_handler(
    State(state): State<IgState>,
    Json(req): Json<FirefoxDropRequest>,
) -> impl IntoResponse {
    state.ui.mark_firefox_seen();
    let t0 = Instant::now();

    let (paused, ig_auto, ig_reply, delay_ms) = {
        let cfg = state.store.config.read().await;
        (
            cfg.paused,
            cfg.ig_auto_comment,
            cfg.ig_reply_text.clone(),
            cfg.jitter_delay().as_millis() as u64,
        )
    };

    if paused || !state.seen_ids.lock().await.insert(req.event_id.clone()) {
        return (
            StatusCode::OK,
            cors_headers(),
            Json(FirefoxDropResponse::no_match()),
        );
    }

    if matcher::is_sold_caption(req.caption.as_deref()) {
        state.ui.debug(format!("IG {} skipped (sold).", req.account));
        return (
            StatusCode::OK,
            cors_headers(),
            Json(FirefoxDropResponse::no_match()),
        );
    }

    // Offload base64 + JPEG decode + dHash + colour to Tokio's multi-core blocking pool
    let raw_b64 = req.image_base64;
    let decoded = tokio::task::spawn_blocking(move || {
        let b64 = raw_b64.split(',').last().unwrap_or(&raw_b64).trim();
        let bytes = B64.decode(b64).map_err(|_| StatusCode::BAD_REQUEST)?;
        let img = vision::decode_and_trim(&bytes).map_err(|_| StatusCode::OK)?;
        let dhash = phash::dhash(&img);
        let colour = colour::extract_center_histogram(&img);
        Ok::<_, StatusCode>((img, dhash, colour))
    })
        .await;

    let (img, q_hash, q_colour) = match decoded {
        Ok(Ok(triple)) => triple,
        Ok(Err(code)) => {
            if code == StatusCode::BAD_REQUEST {
                warn!("Invalid base64 from Firefox extension");
            }
            return (code, cors_headers(), Json(FirefoxDropResponse::no_match()));
        }
        Err(_) => {
            return (
                StatusCode::OK,
                cors_headers(),
                Json(FirefoxDropResponse::no_match()),
            );
        }
    };

    let mut hit = {
        let wl = state.store.wishlist.read().await;
        matcher::match_exact_hash(q_hash, &wl.items)
    };

    if hit.is_none() {
        if let Ok(q_dino) = state.vision.embed(img).await {
            let wl = state.store.wishlist.read().await;
            hit = matcher::match_visual(&q_colour, &q_dino, &wl.items);
            if hit.is_none() && state.ui.is_debug() {
                if let Some((lbl, h, c, d)) =
                    matcher::closest_scores(q_hash, &q_colour, &q_dino, &wl.items)
                {
                    state.ui.debug(format!(
                        "IG {} miss ({}ms) — closest '{lbl}': hash {h}/64, colour {c:.2}, DINO {d:.2}",
                        req.account,
                        t0.elapsed().as_millis()
                    ));
                }
            }
        }
    }

    let Some(m) = hit else {
        return (
            StatusCode::OK,
            cors_headers(),
            Json(FirefoxDropResponse::no_match()),
        );
    };

    info!(
        source = "instagram-firefox",
        account = %req.account,
        item = %m.label,
        reason = %m.reason,
        ig_auto,
        url = ?req.post_url,
        "INSTAGRAM DROP MATCHED"
    );
    state.ui.debug(format!(
        "IG match '{}' ({}) in {}ms",
        m.label,
        m.reason,
        t0.elapsed().as_millis()
    ));

    if ig_auto {
        // Claim in RAM immediately, persist to disk in background AFTER replying
        {
            let mut wl = state.store.wishlist.write().await;
            if let Some(item) = wl.items.iter_mut().find(|i| i.id == m.item_id) {
                item.claimed = true;
            }
        }
        let store_bg = state.store.clone();
        tokio::spawn(async move {
            if let Err(e) = store_bg.save_wishlist().await {
                warn!("Failed saving claimed state: {e}");
            }
        });
    } else {
        state.ui.log(format!(
            "Instagram: spotted '{}' on {} (test mode).",
            m.label, req.account
        ));
    }

    (
        StatusCode::OK,
        cors_headers(),
        Json(FirefoxDropResponse {
            matched: true,
            label: Some(m.label),
            reply_text: Some(ig_reply),
            auto_comment: ig_auto,
            delay_ms,
        }),
    )
}

pub(crate) fn clean_handle(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches('@')
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '_');
    if trimmed.is_empty() || trimmed.len() > 30 {
        return None;
    }
    let lower = trimmed.to_lowercase();
    if matches!(
        lower.as_str(),
        "instagram" | "new" | "nova" | "post" | "from" | "de" | "notification"
    ) {
        return None;
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub(crate) fn extract_username(title: &str, body: &str) -> Option<String> {
    if !title.eq_ignore_ascii_case("instagram") {
        if let Some(tok) = title.split_whitespace().next().and_then(clean_handle) {
            return Some(tok);
        }
    }
    let lower = body.to_lowercase();
    for marker in ["from ", "de "] {
        if let Some(idx) = lower.find(marker) {
            let after = &body[idx + marker.len()..];
            if let Some(tok) = after.split_whitespace().next().and_then(clean_handle) {
                return Some(tok);
            }
        }
    }
    body.split_whitespace().next().and_then(clean_handle)
}