use crate::{
    colour,
    instagram::IgDispatcher,
    phash,
    store::{AppStore, ReferenceSignature, WishlistItem},
    vision::{self, VisionModel},
};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use qrcode::{Color as QrColor, QrCode};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_LOGS: usize = 80;

const BG_APP: u32 = 0x101116;
const BG_SIDEBAR: u32 = 0x14161d;
const BG_CARD: u32 = 0x1a1d26;
const BG_ELEVATED: u32 = 0x222633;
const BORDER_SUBTLE: u32 = 0x2b3040;
const TEXT_PRIMARY: u32 = 0xf4f5f8;
const TEXT_MUTED: u32 = 0x9aa2b6;
const ACCENT_GREEN: u32 = 0x22c55e;
const ACCENT_GREEN_BG: u32 = 0x163826;
const ACCENT_AMBER: u32 = 0xf59e0b;
const ACCENT_AMBER_BG: u32 = 0x3b2c12;

fn now_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        % 86_400;
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

struct SharedUiState {
    connected: bool,
    firefox_connected: bool,
    debug_mode: bool,
    qr_path: Option<PathBuf>,
    qr_seq: u64,
    logs: VecDeque<String>,
    data_dir: PathBuf,
}

#[derive(Clone)]
pub struct UiBridge {
    inner: Arc<Mutex<SharedUiState>>,
}

impl UiBridge {
    pub fn new(data_dir: PathBuf) -> Self {
        let mut logs = VecDeque::new();
        logs.push_back(format!("[{}] Ready. Waiting for WhatsApp & Firefox.", now_hms()));
        Self {
            inner: Arc::new(Mutex::new(SharedUiState {
                connected: false,
                firefox_connected: false,
                debug_mode: false,
                qr_path: None,
                qr_seq: 0,
                logs,
                data_dir,
            })),
        }
    }

    pub fn set_qr(&self, code: String) {
        let mut s = self.inner.lock().unwrap();
        s.connected = false;
        s.qr_seq += 1;

        if let Some(old) = s.qr_path.take() {
            let _ = std::fs::remove_file(old);
        }
        let path = s.data_dir.join(format!("qr_{}.png", s.qr_seq));
        if save_qr_png(&code, &path).is_ok() {
            s.qr_path = Some(path);
        }
        if s.debug_mode {
            Self::push_log(&mut s, "[DEBUG] Generated new WhatsApp QR code.");
        }
    }

    pub fn set_connected(&self) {
        let mut s = self.inner.lock().unwrap();
        s.connected = true;
        if let Some(old) = s.qr_path.take() {
            let _ = std::fs::remove_file(old);
        }
        Self::push_log(&mut s, "WhatsApp connected.");
    }

    pub fn mark_firefox_seen(&self) {
        let mut s = self.inner.lock().unwrap();
        if !s.firefox_connected {
            s.firefox_connected = true;
            Self::push_log(&mut s, "Firefox connected.");
        }
    }

    pub fn is_debug(&self) -> bool {
        self.inner.lock().unwrap().debug_mode
    }

    pub fn set_debug(&self, enabled: bool) {
        let mut s = self.inner.lock().unwrap();
        s.debug_mode = enabled;
        Self::push_log(
            &mut s,
            if enabled {
                "[DEBUG] Debug logging enabled."
            } else {
                "Debug logging off."
            },
        );
    }

    pub fn log(&self, msg: impl Into<String>) {
        let mut s = self.inner.lock().unwrap();
        Self::push_log(&mut s, msg.into());
    }

    pub fn debug(&self, msg: impl Into<String>) {
        let mut s = self.inner.lock().unwrap();
        if s.debug_mode {
            Self::push_log(&mut s, format!("[DEBUG] {}", msg.into()));
        }
    }

    pub fn clear_logs(&self) {
        self.inner.lock().unwrap().logs.clear();
    }

    #[cfg(test)]
    pub(crate) fn logs(&self) -> Vec<String> {
        self.inner.lock().unwrap().logs.iter().cloned().collect()
    }

    fn push_log(s: &mut SharedUiState, msg: impl Into<String>) {
        if s.logs.len() >= MAX_LOGS {
            s.logs.pop_front();
        }
        s.logs.push_back(format!("[{}] {}", now_hms(), msg.into()));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    WhatsApp,
    Instagram,
    Previews,
    Help,
}

pub fn run_window(
    bridge: UiBridge,
    store: AppStore,
    vision: VisionModel,
    ig_dispatcher: IgDispatcher,
    rt: tokio::runtime::Handle,
) {
    application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(900.), px(700.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Thrift Drop Catcher".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };

            let b = bridge.clone();
            let s = store.clone();
            let v = vision.clone();
            let d = ig_dispatcher.clone();
            let r = rt.clone();

            open_window(options, cx, move |window, cx| {
                cx.new(move |cx| DropCatcherView::new(b, s, v, d, r, window, cx))
            })
                .detach_and_log_err(cx);
        });
}

struct DropCatcherView {
    bridge: UiBridge,
    store: AppStore,
    vision: VisionModel,
    ig_dispatcher: IgDispatcher,
    rt: tokio::runtime::Handle,
    tab: Tab,
    wa_reply_input: Entity<InputState>,
    ig_reply_input: Entity<InputState>,
    ig_test_input: Entity<InputState>,
    _wa_sub: Subscription,
    _ig_sub: Subscription,
}

impl DropCatcherView {
    fn new(
        bridge: UiBridge,
        store: AppStore,
        vision: VisionModel,
        ig_dispatcher: IgDispatcher,
        rt: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (init_wa, init_ig) = {
            let cfg = store.config.blocking_read();
            (cfg.reply_text.clone(), cfg.ig_reply_text.clone())
        };

        let wa_reply_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Quero")
                .default_value(init_wa)
        });
        let ig_reply_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Quero")
                .default_value(init_ig)
        });
        let ig_test_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("shop_username"));

        let _wa_sub = cx.subscribe(&wa_reply_input, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                let word = state.read(cx).value().trim().to_string();
                if !word.is_empty() {
                    this.save_wa_reply(word, cx);
                }
            }
        });

        let _ig_sub = cx.subscribe(&ig_reply_input, |this, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                let word = state.read(cx).value().trim().to_string();
                if !word.is_empty() {
                    this.save_ig_reply(word, cx);
                }
            }
        });

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        })
            .detach();

        Self {
            bridge,
            store,
            vision,
            ig_dispatcher,
            rt,
            tab: Tab::WhatsApp,
            wa_reply_input,
            ig_reply_input,
            ig_test_input,
            _wa_sub,
            _ig_sub,
        }
    }

    fn persist_config_bg(&self) {
        let store = self.store.clone();
        self.rt.spawn(async move {
            let _ = store.save_config().await;
        });
    }

    fn run_self_test(&self) {
        let vision = self.vision.clone();
        let store = self.store.clone();
        let bridge = self.bridge.clone();

        self.rt.spawn(async move {
            let t0 = Instant::now();
            let dummy = image::RgbImage::from_pixel(64, 64, image::Rgb([120, 140, 180]));
            let hash = phash::dhash(&dummy);
            let hist = colour::extract_center_histogram(&dummy);
            match vision.embed(dummy).await {
                Ok(emb) => {
                    let ms = t0.elapsed().as_millis();
                    let active = store
                        .wishlist
                        .read()
                        .await
                        .items
                        .iter()
                        .filter(|i| !i.claimed)
                        .count();
                    let watched = store.config.read().await.watched_chats.len();
                    bridge.log(format!(
                        "[DEBUG] Self-test OK ({ms} ms, {}d vec, hist {}, hash {hash:#x}) | {active} active preview(s), {watched} watched group(s).",
                        emb.len(),
                        hist.len(),
                    ));
                }
                Err(e) => {
                    bridge.log(format!("[DEBUG] Self-test FAILED: {e}"));
                }
            }
        });
    }

    fn simulate_ig_trigger(&self, username: String) {
        let clean = username.trim().trim_start_matches('@').to_string();
        if clean.is_empty() {
            return;
        }
        let disp = self.ig_dispatcher.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            let id = disp.enqueue(clean.clone()).await;
            bridge.log(format!("[DEBUG] Simulated iPhone ping -> @{clean} (job #{id})."));
        });
    }

    fn ingest_dropped_paths(&self, paths: &[PathBuf]) {
        for path in paths {
            let path = path.clone();
            let vision = self.vision.clone();
            let store = self.store.clone();
            let bridge = self.bridge.clone();

            self.rt.spawn(async move {
                let t0 = Instant::now();
                let label = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Saved Item")
                    .replace(['_', '-'], " ");

                let id = format!(
                    "w{}",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                        % 10_000_000_000
                );

                // Decode, hash, colour, and save thumbnail on Tokio's blocking pool
                let id_c = id.clone();
                let store_c = store.clone();
                let prepped = tokio::task::spawn_blocking(move || {
                    let bytes = std::fs::read(&path).map_err(|_| "Couldn't open that file.")?;
                    let img = vision::decode_and_trim(&bytes)
                        .map_err(|_| "Couldn't read that photo (use JPG or PNG).")?;
                    let dhash = phash::dhash(&img);
                    let colour_hist = colour::extract_center_histogram(&img);
                    store_c.save_thumbnail(&id_c, &img);
                    Ok::<_, &'static str>((img, dhash, colour_hist))
                })
                    .await;

                let (img, dhash, colour_hist) = match prepped {
                    Ok(Ok(triple)) => triple,
                    Ok(Err(msg)) => {
                        bridge.log(msg);
                        return;
                    }
                    Err(_) => return,
                };

                let Ok(dino) = vision.embed(img).await else {
                    store.delete_thumbnail(&id);
                    bridge.log("Couldn't add that photo.");
                    return;
                };

                {
                    let mut wl = store.wishlist.write().await;
                    wl.items.push(WishlistItem {
                        id,
                        label: label.clone(),
                        max_hamming: 6,
                        colour_threshold: 0.70,
                        dino_threshold: 0.84,
                        references: vec![ReferenceSignature {
                            dhash,
                            colour_hist,
                            dino,
                        }],
                        claimed: false,
                    });
                }
                let _ = store.save_wishlist().await;
                bridge.log(format!("Added '{label}'."));
                bridge.debug(format!(
                    "Embedded '{label}' in {} ms (dHash {dhash:#x}).",
                    t0.elapsed().as_millis()
                ));
            });
        }
    }

    fn toggle_wa_mode(&self, dry_run: bool, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            cfg.dry_run = dry_run;
            cfg.paused = false;
            let word = cfg.reply_text.clone();
            drop(cfg);
            self.persist_config_bg();
            if dry_run {
                self.bridge.log("WhatsApp: test mode on.");
            } else {
                self.bridge.log(format!("WhatsApp: auto-reply on ('{word}')."));
            }
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            let word = {
                let mut cfg = store.config.write().await;
                cfg.dry_run = dry_run;
                cfg.paused = false;
                cfg.reply_text.clone()
            };
            let _ = store.save_config().await;
            if dry_run {
                bridge.log("WhatsApp: test mode on.");
            } else {
                bridge.log(format!("WhatsApp: auto-reply on ('{word}')."));
            }
        });
    }

    fn toggle_ig_mode(&self, enabled: bool, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            cfg.ig_auto_comment = enabled;
            cfg.paused = false;
            let word = cfg.ig_reply_text.clone();
            drop(cfg);
            self.persist_config_bg();
            if enabled {
                self.bridge.log(format!("Instagram: auto-comment on ('{word}')."));
            } else {
                self.bridge.log("Instagram: test mode on.");
            }
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            let word = {
                let mut cfg = store.config.write().await;
                cfg.ig_auto_comment = enabled;
                cfg.paused = false;
                cfg.ig_reply_text.clone()
            };
            let _ = store.save_config().await;
            if enabled {
                bridge.log(format!("Instagram: auto-comment on ('{word}')."));
            } else {
                bridge.log("Instagram: test mode on.");
            }
        });
    }

    fn toggle_pause(&self, paused: bool, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            cfg.paused = paused;
            drop(cfg);
            self.persist_config_bg();
            self.bridge.log(if paused { "Paused all." } else { "Resumed." });
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            store.config.write().await.paused = paused;
            let _ = store.save_config().await;
            bridge.log(if paused { "Paused all." } else { "Resumed." });
        });
    }

    fn save_wa_reply(&self, word: String, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            if cfg.reply_text == word {
                return;
            }
            cfg.reply_text = word.clone();
            drop(cfg);
            self.persist_config_bg();
            self.bridge.log(format!("WhatsApp reply set to '{word}'."));
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            let changed = {
                let mut cfg = store.config.write().await;
                if cfg.reply_text == word {
                    false
                } else {
                    cfg.reply_text = word.clone();
                    true
                }
            };
            if changed {
                let _ = store.save_config().await;
                bridge.log(format!("WhatsApp reply set to '{word}'."));
            }
        });
    }

    fn save_ig_reply(&self, word: String, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            if cfg.ig_reply_text == word {
                return;
            }
            cfg.ig_reply_text = word.clone();
            drop(cfg);
            self.persist_config_bg();
            self.bridge.log(format!("Instagram comment set to '{word}'."));
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            let changed = {
                let mut cfg = store.config.write().await;
                if cfg.ig_reply_text == word {
                    false
                } else {
                    cfg.ig_reply_text = word.clone();
                    true
                }
            };
            if changed {
                let _ = store.save_config().await;
                bridge.log(format!("Instagram comment set to '{word}'."));
            }
        });
    }

    fn set_speed(&self, min_ms: u64, max_ms: u64, label: &'static str, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            cfg.min_delay_ms = min_ms;
            cfg.max_delay_ms = max_ms;
            drop(cfg);
            self.persist_config_bg();
            self.bridge.log(format!("Speed: {label}."));
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            {
                let mut cfg = store.config.write().await;
                cfg.min_delay_ms = min_ms;
                cfg.max_delay_ms = max_ms;
            }
            let _ = store.save_config().await;
            bridge.log(format!("Speed: {label}."));
        });
    }

    fn toggle_chat(&self, jid: String, label: String, now_watched: bool, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = self.store.config.try_write() {
            if now_watched {
                cfg.watched_chats.insert(jid);
            } else {
                cfg.watched_chats.remove(&jid);
            }
            drop(cfg);
            self.persist_config_bg();
            self.bridge.log(if now_watched {
                format!("Watching '{label}'.")
            } else {
                format!("Stopped watching '{label}'.")
            });
            cx.notify();
            return;
        }
        let store = self.store.clone();
        let bridge = self.bridge.clone();
        self.rt.spawn(async move {
            {
                let mut cfg = store.config.write().await;
                if now_watched {
                    cfg.watched_chats.insert(jid);
                } else {
                    cfg.watched_chats.remove(&jid);
                }
            }
            let _ = store.save_config().await;
            bridge.log(if now_watched {
                format!("Watching '{label}'.")
            } else {
                format!("Stopped watching '{label}'.")
            });
        });
    }

    fn render_sidebar(
        &self,
        connected: bool,
        firefox_ok: bool,
        paused: bool,
        debug_on: bool,
        preview_count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let nav_item = |id: &'static str, label: String, target: Tab, active: bool| {
            div()
                .id(id)
                .px_3()
                .py_2()
                .rounded_lg()
                .cursor_pointer()
                .bg(if active {
                    rgb(BG_ELEVATED)
                } else {
                    rgb(BG_SIDEBAR)
                })
                .text_color(if active {
                    rgb(TEXT_PRIMARY)
                } else {
                    rgb(TEXT_MUTED)
                })
                .text_sm()
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = target;
                    cx.notify();
                }))
                .child(label)
        };

        div()
            .flex()
            .flex_col()
            .w(px(210.))
            .h_full()
            .bg(rgb(BG_SIDEBAR))
            .border_r_1()
            .border_color(rgb(BORDER_SUBTLE))
            .p_4()
            .gap_2()
            .child(
                div()
                    .pb_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child("Thrift Drop"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child("WhatsApp & Instagram"),
                    ),
            )
            .child(nav_item(
                "nav-wa",
                "WhatsApp".into(),
                Tab::WhatsApp,
                self.tab == Tab::WhatsApp,
            ))
            .child(nav_item(
                "nav-ig",
                "Instagram".into(),
                Tab::Instagram,
                self.tab == Tab::Instagram,
            ))
            .child(nav_item(
                "nav-previews",
                format!("Saved Previews ({preview_count})"),
                Tab::Previews,
                self.tab == Tab::Previews,
            ))
            .child(nav_item(
                "nav-help",
                "Help".into(),
                Tab::Help,
                self.tab == Tab::Help,
            ))
            .child(div().flex_1())
            .child(
                Button::new("btn-global-pause")
                    .label(if paused { "Resume all" } else { "Pause all" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_pause(!paused, cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(BG_CARD))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .child(status_row("WhatsApp", connected))
                    .child(status_row("Instagram", firefox_ok)),
            )
            .child(
                div()
                    .id("toggle-debug")
                    .pt_1()
                    .px_2()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(if debug_on {
                        rgb(ACCENT_AMBER)
                    } else {
                        rgb(TEXT_MUTED)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.bridge.set_debug(!debug_on);
                        cx.notify();
                    }))
                    .child(if debug_on {
                        "Debug: On"
                    } else {
                        "Debug: Off"
                    }),
            )
    }

    fn render_activity_section(
        &self,
        logs: &[String],
        debug_on: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut log_list = div().flex().flex_col().gap_1().pt_1();
        if logs.is_empty() {
            log_list = log_list.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("No activity yet."),
            );
        } else {
            for line in logs.iter().rev().take(18).rev() {
                let is_dbg = line.contains("[DEBUG]");
                log_list = log_list.child(
                    div()
                        .text_xs()
                        .text_color(if is_dbg {
                            rgb(ACCENT_AMBER)
                        } else {
                            rgb(TEXT_MUTED)
                        })
                        .child(line.clone()),
                );
            }
        }

        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Activity"),
                    )
                    .when(debug_on, |el| {
                        el.child(
                            div()
                                .flex()
                                .gap_2()
                                .child(
                                    Button::new("btn-self-test")
                                        .label("Self-test")
                                        .on_click(cx.listener(|this, _, _, _| {
                                            this.run_self_test();
                                        })),
                                )
                                .child(
                                    Button::new("btn-clear-log")
                                        .label("Clear")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.bridge.clear_logs();
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            .child(log_list)
    }

    fn render_whatsapp(
        &self,
        qr_path: Option<PathBuf>,
        dry_run: bool,
        paused: bool,
        debug_on: bool,
        min_delay_ms: u64,
        indexed_chats: Vec<(usize, String, String)>,
        watched: std::collections::HashSet<String>,
        logs: Vec<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_instant = min_delay_ms == 0;
        let is_fast = min_delay_ms > 0 && min_delay_ms < 1000;
        let is_natural = min_delay_ms >= 1000;
        let mut col = div().flex().flex_col().gap_4();

        col = col.child(
            card()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("WhatsApp Replies"),
                        )
                        .child(status_pill(
                            if paused {
                                "Paused"
                            } else if dry_run {
                                "Test mode"
                            } else {
                                "Auto-reply on"
                            },
                            !paused && !dry_run,
                        )),
                )
                .child(
                    div().flex().gap_2().pt_2().child(
                        Button::new("btn-wa-mode")
                            .primary()
                            .label(if dry_run {
                                "Turn WhatsApp auto-reply on"
                            } else {
                                "Switch WhatsApp to test mode"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_wa_mode(!dry_run, cx);
                            })),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pt_3()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(TEXT_MUTED))
                                .child("WhatsApp message:"),
                        )
                        .child(div().w(px(160.)).child(Input::new(&self.wa_reply_input)))
                        .child(
                            Button::new("btn-save-wa")
                                .label("Save")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let word =
                                        this.wa_reply_input.read(cx).value().trim().to_string();
                                    if !word.is_empty() {
                                        this.save_wa_reply(word, cx);
                                    }
                                })),
                        )
                        .child(div().w_3())
                        .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child("Speed:"))
                        .child(
                            div()
                                .id("speed-instant")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_xs()
                                .bg(if is_instant {
                                    rgb(ACCENT_GREEN_BG)
                                } else {
                                    rgb(BG_ELEVATED)
                                })
                                .text_color(if is_instant {
                                    rgb(ACCENT_GREEN)
                                } else {
                                    rgb(TEXT_MUTED)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_speed(0, 0, "Instant", cx);
                                }))
                                .child("Instant"),
                        )
                        .child(
                            div()
                                .id("speed-fast")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_xs()
                                .bg(if is_fast {
                                    rgb(ACCENT_GREEN_BG)
                                } else {
                                    rgb(BG_ELEVATED)
                                })
                                .text_color(if is_fast {
                                    rgb(ACCENT_GREEN)
                                } else {
                                    rgb(TEXT_MUTED)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_speed(400, 900, "Quick", cx);
                                }))
                                .child("Quick"),
                        )
                        .child(
                            div()
                                .id("speed-nat")
                                .px_3()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .text_xs()
                                .bg(if is_natural {
                                    rgb(ACCENT_GREEN_BG)
                                } else {
                                    rgb(BG_ELEVATED)
                                })
                                .text_color(if is_natural {
                                    rgb(ACCENT_GREEN)
                                } else {
                                    rgb(TEXT_MUTED)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_speed(1500, 2500, "Natural", cx);
                                }))
                                .child("Natural"),
                        ),
                ),
        );

        if let Some(qr) = qr_path {
            col = col.child(
                card().items_center().child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Link WhatsApp"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(TEXT_MUTED))
                                .child("WhatsApp -> Settings -> Linked Devices -> Link a Device"),
                        )
                        .child(
                            div()
                                .p_2()
                                .rounded_xl()
                                .bg(rgb(0xffffff))
                                .child(img(qr).size(px(210.))),
                        ),
                ),
            );
        }

        let mut chats_card = card().child(
            div()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .child("WhatsApp Groups"),
        );

        if indexed_chats.is_empty() {
            chats_card = chats_card.child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(
                "Groups show up here once someone sends a message in them. Click a group to watch it.",
            ));
        } else {
            let mut list = div().flex().flex_col().gap_2().pt_1();
            for (_idx, jid, raw_label) in indexed_chats {
                let label = raw_label
                    .strip_prefix("[Group] ")
                    .unwrap_or(&raw_label)
                    .to_string();
                let is_on = watched.contains(&jid);
                let jid_c = jid.clone();
                let lbl_c = label.clone();

                list = list.child(
                    div()
                        .id(SharedString::from(format!("chat-{jid}")))
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .cursor_pointer()
                        .bg(if is_on {
                            rgb(ACCENT_GREEN_BG)
                        } else {
                            rgb(BG_ELEVATED)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_chat(jid_c.clone(), lbl_c.clone(), !is_on, cx);
                        }))
                        .child(div().text_sm().child(label))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if is_on {
                                    rgb(ACCENT_GREEN)
                                } else {
                                    rgb(TEXT_MUTED)
                                })
                                .child(if is_on { "Watching" } else { "Off" }),
                        ),
                );
            }
            chats_card = chats_card.child(list);
        }
        col = col.child(chats_card);

        col.child(self.render_activity_section(&logs, debug_on, cx))
    }

    fn render_instagram(
        &self,
        firefox_ok: bool,
        ig_auto: bool,
        paused: bool,
        debug_on: bool,
        shortcut_token: String,
        logs: Vec<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                card()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Instagram Comments"),
                            )
                            .child(status_pill(
                                if paused {
                                    "Paused"
                                } else if ig_auto {
                                    "Auto-comment on"
                                } else {
                                    "Test mode"
                                },
                                !paused && ig_auto,
                            )),
                    )
                    .child(div().text_sm().text_color(rgb(TEXT_MUTED)).child(
                        "Turn on post notifications (the bell icon) for the shops you follow and keep an Instagram tab open in Firefox. When your phone gets a post notification, it checks the new post and comments automatically.",
                    ))
                    .child(
                        div().flex().items_center().gap_3().pt_2().child(
                            Button::new("btn-ig-mode")
                                .primary()
                                .label(if ig_auto {
                                    "Switch Instagram to test mode"
                                } else {
                                    "Turn Instagram auto-comment on"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_ig_mode(!ig_auto, cx);
                                })),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pt_3()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child("Instagram comment:"),
                            )
                            .child(div().w(px(190.)).child(Input::new(&self.ig_reply_input)))
                            .child(
                                Button::new("btn-save-ig")
                                    .label("Save")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let word = this
                                            .ig_reply_input
                                            .read(cx)
                                            .value()
                                            .trim()
                                            .to_string();
                                        if !word.is_empty() {
                                            this.save_ig_reply(word, cx);
                                        }
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pt_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if firefox_ok {
                                        rgb(ACCENT_GREEN)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    })
                                    .child(if firefox_ok {
                                        "Firefox connected."
                                    } else {
                                        "Open Instagram in Firefox to connect."
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_MUTED))
                                    .child(format!("iPhone Shortcut code: {shortcut_token}")),
                            ),
                    )
                    .when(debug_on, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .pt_3()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(ACCENT_AMBER))
                                        .child("[DEBUG] Test fetch @:"),
                                )
                                .child(div().w(px(160.)).child(Input::new(&self.ig_test_input)))
                                .child(Button::new("btn-test-ig").label("Simulate ping").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        let u = this.ig_test_input.read(cx).value().to_string();
                                        this.simulate_ig_trigger(u);
                                    }),
                                )),
                        )
                    }),
            )
            .child(self.render_activity_section(&logs, debug_on, cx))
    }

    fn render_previews(&self, items: Vec<WishlistItem>, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div().flex().flex_col().gap_4();

        col = col.child(
            card()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("Saved Previews ({})", items.len())),
                        )
                        .when(!items.is_empty(), |el| {
                            el.child(Button::new("btn-clear-all").label("Clear all").on_click(
                                cx.listener(|this, _, _, _| {
                                    let store = this.store.clone();
                                    let bridge = this.bridge.clone();
                                    this.rt.spawn(async move {
                                        store.wishlist.write().await.items.clear();
                                        store.clear_thumbnails();
                                        let _ = store.save_wishlist().await;
                                        bridge.log("Cleared previews.");
                                    });
                                }),
                            ))
                        }),
                )
                .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(
                    "Drop preview photos onto this window, or forward them to your Message Yourself chat on WhatsApp. Both WhatsApp and Instagram watch for these items.",
                )),
        );

        let mut grid = div().flex().flex_wrap().gap_3();
        for item in items {
            let thumb_path = self.store.thumb_path(&item.id);
            let id_rearm = item.id.clone();
            let lbl_rearm = item.label.clone();
            let id_rm = item.id.clone();
            let lbl_rm = item.label.clone();

            grid = grid.child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(195.))
                    .p_3()
                    .gap_2()
                    .rounded_xl()
                    .bg(rgb(BG_CARD))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .child(if thumb_path.exists() {
                        div()
                            .w(px(170.))
                            .h(px(140.))
                            .rounded_lg()
                            .overflow_hidden()
                            .child(img(thumb_path).size_full().object_fit(ObjectFit::Cover))
                    } else {
                        div()
                            .w(px(170.))
                            .h(px(140.))
                            .rounded_lg()
                            .bg(rgb(BG_ELEVATED))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(rgb(TEXT_MUTED))
                            .child("No photo")
                    })
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(item.label.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if item.claimed {
                                rgb(TEXT_MUTED)
                            } else {
                                rgb(ACCENT_GREEN)
                            })
                            .child(if item.claimed {
                                "Claimed"
                            } else {
                                "Waiting"
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .when(item.claimed, |el| {
                                el.child(
                                    Button::new(SharedString::from(format!("rearm-{}", item.id)))
                                        .label("Watch again")
                                        .on_click(cx.listener(move |this, _, _, _| {
                                            let store = this.store.clone();
                                            let bridge = this.bridge.clone();
                                            let id = id_rearm.clone();
                                            let lbl = lbl_rearm.clone();
                                            this.rt.spawn(async move {
                                                let _ = store.set_claimed(&id, false).await;
                                                bridge.log(format!("Watching '{lbl}' again."));
                                            });
                                        })),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!("rm-{}", item.id)))
                                    .label("Remove")
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        let store = this.store.clone();
                                        let bridge = this.bridge.clone();
                                        let id = id_rm.clone();
                                        let lbl = lbl_rm.clone();
                                        this.rt.spawn(async move {
                                            store
                                                .wishlist
                                                .write()
                                                .await
                                                .items
                                                .retain(|i| i.id != id);
                                            store.delete_thumbnail(&id);
                                            let _ = store.save_wishlist().await;
                                            bridge.log(format!("Removed '{lbl}'."));
                                        });
                                    })),
                            ),
                    ),
            );
        }

        col.child(grid)
    }

    fn render_help(&self) -> impl IntoElement {
        let commands = [
            ("Send a photo", "Adds it to your saved previews"),
            ("/on", "Turns WhatsApp auto-reply on"),
            ("/test", "Spots matches without replying"),
            ("/off", "Pauses everything"),
            ("/list", "Shows your saved previews"),
            ("/remove 1", "Removes item 1"),
            ("/clear", "Clears old previews"),
            ("/chats", "Lists your groups"),
            ("/watch 1", "Watches group 1 (/unwatch 1 stops)"),
            ("/help", "Shows these commands on your phone"),
        ];

        let mut cmd_list = div().flex().flex_col().gap_2().pt_2();
        for (cmd, desc) in commands {
            cmd_list = cmd_list.child(
                div()
                    .flex()
                    .gap_4()
                    .child(
                        div()
                            .w(px(110.))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ACCENT_GREEN))
                            .child(cmd),
                    )
                    .child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(desc)),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                card()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("How it works"),
                    )
                    .child(step_line(
                        "1.",
                        "WhatsApp: scan the QR code once (Settings -> Linked Devices -> Link a Device), then click your thrift group under WhatsApp Groups to watch it.",
                    ))
                    .child(step_line(
                        "2.",
                        "Instagram: turn on post notifications (the bell icon) for your thrift shops and keep an Instagram tab open in Firefox.",
                    ))
                    .child(step_line(
                        "3.",
                        "Add previews: forward preview photos to Message Yourself on WhatsApp, or drop them onto this window. Both WhatsApp and Instagram watch the same list.",
                    ))
                    .child(step_line(
                        "4.",
                        "Before a drop, switch auto-reply / auto-comment on and leave this window open.",
                    )),
            )
            .child(
                card()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Phone commands (send in Message Yourself)"),
                    )
                    .child(cmd_list),
            )
    }
}

impl Render for DropCatcherView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (connected, firefox_ok, debug_on, qr_path, logs) = {
            let s = self.bridge.inner.lock().unwrap();
            (
                s.connected,
                s.firefox_connected,
                s.debug_mode,
                s.qr_path.clone(),
                s.logs.iter().cloned().collect::<Vec<_>>(),
            )
        };

        let (dry_run, paused, ig_auto, shortcut_token, min_delay_ms, indexed_chats, watched) = {
            let cfg = self.store.config.blocking_read();
            (
                cfg.dry_run,
                cfg.paused,
                cfg.ig_auto_comment,
                cfg.ig_shortcut_token.clone(),
                cfg.min_delay_ms,
                cfg.indexed_chats(),
                cfg.watched_chats.clone(),
            )
        };

        let items = self.store.wishlist.blocking_read().items.clone();

        let content: AnyElement = match self.tab {
            Tab::WhatsApp => self
                .render_whatsapp(
                    qr_path,
                    dry_run,
                    paused,
                    debug_on,
                    min_delay_ms,
                    indexed_chats,
                    watched,
                    logs,
                    cx,
                )
                .into_any_element(),
            Tab::Instagram => self
                .render_instagram(
                    firefox_ok,
                    ig_auto,
                    paused,
                    debug_on,
                    shortcut_token,
                    logs,
                    cx,
                )
                .into_any_element(),
            Tab::Previews => self.render_previews(items.clone(), cx).into_any_element(),
            Tab::Help => self.render_help().into_any_element(),
        };

        div()
            .id("root-drop-zone")
            .flex()
            .size_full()
            .bg(rgb(BG_APP))
            .text_color(rgb(TEXT_PRIMARY))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                this.ingest_dropped_paths(paths.paths());
            }))
            .child(self.render_sidebar(connected, firefox_ok, paused, debug_on, items.len(), cx))
            .child(
                div()
                    .id("main-scroll")
                    .flex_1()
                    .h_full()
                    .overflow_y_scroll()
                    .p_5()
                    .child(content),
            )
    }
}

fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_4()
        .rounded_xl()
        .bg(rgb(BG_CARD))
        .border_1()
        .border_color(rgb(BORDER_SUBTLE))
}

fn status_pill(label: &'static str, live: bool) -> Div {
    div()
        .px_3()
        .py_1()
        .rounded_full()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .bg(if live {
            rgb(ACCENT_GREEN_BG)
        } else {
            rgb(ACCENT_AMBER_BG)
        })
        .text_color(if live {
            rgb(ACCENT_GREEN)
        } else {
            rgb(ACCENT_AMBER)
        })
        .child(label)
}

fn status_row(name: &'static str, ok: bool) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .text_xs()
        .child(div().text_color(rgb(TEXT_MUTED)).child(name))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if ok {
                    rgb(ACCENT_GREEN)
                } else {
                    rgb(ACCENT_AMBER)
                })
                .child(if ok { "Connected" } else { "Waiting" }),
        )
}

fn step_line(num: &'static str, text: &'static str) -> Div {
    div()
        .flex()
        .gap_2()
        .text_sm()
        .child(
            div()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(ACCENT_GREEN))
                .child(num),
        )
        .child(div().text_color(rgb(TEXT_MUTED)).child(text))
}

fn save_qr_png(data: &str, path: &PathBuf) -> anyhow::Result<()> {
    let code = QrCode::new(data.as_bytes())
        .map_err(|e| anyhow::anyhow!("QR generation failed: {e:?}"))?;
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 4usize;
    let scale = 6usize;
    let total = (w + quiet * 2) * scale;
    let mut img =
        image::RgbImage::from_pixel(total as u32, total as u32, image::Rgb([255, 255, 255]));

    for y in 0..w {
        for x in 0..w {
            if matches!(colors[y * w + x], QrColor::Dark) {
                for dy in 0..scale {
                    for dx in 0..scale {
                        let px = ((x + quiet) * scale + dx) as u32;
                        let py = ((y + quiet) * scale + dy) as u32;
                        img.put_pixel(px, py, image::Rgb([0, 0, 0]));
                    }
                }
            }
        }
    }
    img.save(path)?;
    Ok(())
}