use crate::{
    colour, phash,
    store::{AppStore, ReferenceSignature, WishlistItem},
    vision::{self, VisionModel},
};
use eframe::egui;
use qrcode::{Color as QrColor, QrCode};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_LOGS: usize = 60;

struct SharedUiState {
    status: String,
    connected: bool,
    qr_data: Option<String>,
    logs: VecDeque<String>,
    ctx: Option<egui::Context>,
}

#[derive(Clone)]
pub struct UiBridge {
    inner: Arc<Mutex<SharedUiState>>,
}

impl UiBridge {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SharedUiState {
                status: "Starting up...".into(),
                connected: false,
                qr_data: None,
                logs: VecDeque::new(),
                ctx: None,
            })),
        }
    }

    pub fn attach_ctx(&self, ctx: egui::Context) {
        self.inner.lock().unwrap().ctx = Some(ctx);
    }

    pub fn set_qr(&self, code: String) {
        let mut s = self.inner.lock().unwrap();
        s.connected = false;
        s.status = "Waiting for WhatsApp".into();
        s.qr_data = Some(code);
        Self::push_log_locked(&mut s, "Ready to link — scan the QR code with WhatsApp.");
        if let Some(ref ctx) = s.ctx {
            ctx.request_repaint();
        }
    }

    pub fn set_connected(&self) {
        let mut s = self.inner.lock().unwrap();
        s.connected = true;
        s.status = "Connected".into();
        s.qr_data = None;
        Self::push_log_locked(&mut s, "WhatsApp connected and ready.");
        if let Some(ref ctx) = s.ctx {
            ctx.request_repaint();
        }
    }

    pub fn log(&self, msg: impl Into<String>) {
        let mut s = self.inner.lock().unwrap();
        Self::push_log_locked(&mut s, msg.into());
        if let Some(ref ctx) = s.ctx {
            ctx.request_repaint();
        }
    }

    fn push_log_locked(s: &mut SharedUiState, msg: impl Into<String>) {
        if s.logs.len() >= MAX_LOGS {
            s.logs.pop_front();
        }
        s.logs.push_back(msg.into());
    }
}

pub fn run_window(
    bridge: UiBridge,
    store: AppStore,
    vision: VisionModel,
    rt: tokio::runtime::Handle,
) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([680.0, 880.0])
            .with_min_inner_size([520.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Thrift Drop Catcher",
        options,
        Box::new(move |cc| {
            bridge.attach_ctx(cc.egui_ctx.clone());
            let initial_reply = store.config.blocking_read().reply_text.clone();
            Ok(Box::new(SniperApp {
                bridge,
                store,
                vision,
                rt,
                qr_texture: None,
                last_qr_rendered: None,
                thumbs: HashMap::new(),
                missing_thumbs: HashSet::new(),
                reply_draft: initial_reply,
                show_guide: true,
            }))
        }),
    )
}

struct SniperApp {
    bridge: UiBridge,
    store: AppStore,
    vision: VisionModel,
    rt: tokio::runtime::Handle,
    qr_texture: Option<egui::TextureHandle>,
    last_qr_rendered: Option<String>,
    thumbs: HashMap<String, egui::TextureHandle>,
    missing_thumbs: HashSet<String>,
    reply_draft: String,
    show_guide: bool,
}

impl SniperApp {
    fn sync_qr_texture(&mut self, ui: &mut egui::Ui, qr_opt: Option<&str>) {
        match qr_opt {
            None => {
                self.qr_texture = None;
                self.last_qr_rendered = None;
            }
            Some(data) => {
                if self.last_qr_rendered.as_deref() == Some(data) {
                    return;
                }
                if let Some(img) = render_qr_color_image(data) {
                    let tex = ui.load_texture("wa_qr", img, egui::TextureOptions::NEAREST);
                    self.qr_texture = Some(tex);
                    self.last_qr_rendered = Some(data.to_string());
                }
            }
        }
    }

    fn get_or_load_thumb(&mut self, ui: &mut egui::Ui, id: &str) -> Option<egui::TextureId> {
        if let Some(tex) = self.thumbs.get(id) {
            return Some(tex.id());
        }
        if self.missing_thumbs.contains(id) {
            return None;
        }
        let path = self.store.thumb_path(id);
        match image::open(&path) {
            Ok(dyn_img) => {
                let rgba = dyn_img.into_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let col_img = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                let tex = ui.load_texture(
                    format!("thumb_{id}"),
                    col_img,
                    egui::TextureOptions::LINEAR,
                );
                let tid = tex.id();
                self.thumbs.insert(id.to_string(), tex);
                Some(tid)
            }
            Err(_) => {
                self.missing_thumbs.insert(id.to_string());
                None
            }
        }
    }

    fn handle_dropped_files(&mut self, ui: &egui::Ui) {
        let paths: Vec<PathBuf> = ui.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });

        for path in paths {
            self.missing_thumbs.clear();
            let vision = self.vision.clone();
            let store = self.store.clone();
            let bridge = self.bridge.clone();

            self.rt.spawn(async move {
                let label = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Saved Item")
                    .replace(['_', '-'], " ");

                let Ok(bytes) = std::fs::read(&path) else {
                    bridge.log("Couldn't open that file.");
                    return;
                };
                let Ok(img) = vision::decode_and_trim(&bytes) else {
                    bridge.log("That file doesn't look like a photo (try JPG or PNG).");
                    return;
                };

                let dhash = phash::dhash(&img);
                let colour_hist = colour::extract_center_histogram(&img);
                let id = format!(
                    "w{}",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                        % 10_000_000_000
                );

                store.save_thumbnail(&id, &img);

                let Ok(dino) = vision.embed(img).await else {
                    store.delete_thumbnail(&id);
                    bridge.log("Couldn't process that photo — please try again.");
                    return;
                };

                {
                    let mut wl = store.wishlist.write().await;
                    wl.items.push(WishlistItem {
                        id: id.clone(),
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
                bridge.log(format!("Saved '{label}' — ready to watch for it!"));
            });
        }
    }
}

fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

impl eframe::App for SniperApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.request_repaint_after(Duration::from_millis(400));
        self.handle_dropped_files(ui);

        let hovering_file = ui.input(|i| !i.raw.hovered_files.is_empty());

        let (status, connected, qr_data, logs) = {
            let s = self.bridge.inner.lock().unwrap();
            (
                s.status.clone(),
                s.connected,
                s.qr_data.clone(),
                s.logs.iter().cloned().collect::<Vec<_>>(),
            )
        };

        self.sync_qr_texture(ui, qr_data.as_deref());

        let (mut dry_run, mut paused, min_delay_ms, indexed_chats, watched_snapshot) = {
            let cfg = self.store.config.blocking_read();
            (
                cfg.dry_run,
                cfg.paused,
                cfg.min_delay_ms,
                cfg.indexed_chats(),
                cfg.watched_chats.clone(),
            )
        };

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("main_page_scroll")
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);

                    // --- Header ---
                    ui.horizontal(|ui| {
                        ui.heading(egui::RichText::new("Thrift Drop Catcher").strong());
                        ui.add_space(8.0);

                        let (pill_text, pill_bg, pill_fg) = if paused {
                            (
                                "Paused",
                                egui::Color32::from_rgb(75, 75, 82),
                                egui::Color32::from_rgb(220, 220, 225),
                            )
                        } else if connected {
                            (
                                status.as_str(),
                                egui::Color32::from_rgb(28, 92, 56),
                                egui::Color32::from_rgb(165, 245, 195),
                            )
                        } else {
                            (
                                status.as_str(),
                                egui::Color32::from_rgb(110, 85, 22),
                                egui::Color32::from_rgb(255, 232, 160),
                            )
                        };

                        egui::Frame::new()
                            .fill(pill_bg)
                            .corner_radius(egui::CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(10, 4))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(pill_text)
                                        .color(pill_fg)
                                        .small()
                                        .strong(),
                                );
                            });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let btn_label = if self.show_guide {
                                "Hide Help"
                            } else {
                                "? How to Use"
                            };
                            if ui.button(btn_label).clicked() {
                                self.show_guide = !self.show_guide;
                            }
                        });
                    });

                    // --- Collapsible Help & WhatsApp Guide ---
                    if self.show_guide {
                        card(ui, |ui| {
                            ui.strong("How to Use");
                            ui.add_space(2.0);
                            ui.label("1. Link WhatsApp (once): On your phone, open WhatsApp -> Settings -> Linked Devices -> Link a Device and scan the QR code below.");
                            ui.label("2. Pick your thrift group: Tick its box under 'Watched Groups' below. It will never message any group you haven't ticked.");
                            ui.label("3. Save the previews you want: In WhatsApp, long-press a preview photo -> Forward -> send it to your 'Message Yourself' chat. (For Instagram previews, screenshot, crop to the item, and send it to 'Message Yourself' — or drag photos onto this window.)");
                            ui.label("4. Turn Auto-Reply ON: Click the button below (or text /on to yourself) before the drop starts.");

                            ui.add_space(6.0);
                            ui.strong("WhatsApp Commands (send in your 'Message Yourself' chat)");
                            ui.add_space(2.0);

                            egui::Grid::new("wa_help_grid")
                                .num_columns(2)
                                .spacing([16.0, 3.0])
                                .show(ui, |ui| {
                                    let rows = [
                                        ("Send any photo", "Saves that preview to watch for (optional caption = name)"),
                                        ("/on", "Turns Auto-Reply ON (will reply automatically)"),
                                        ("/test", "Test Mode (spots drops without replying)"),
                                        ("/off", "Pauses watching"),
                                        ("/list", "Shows your saved previews"),
                                        ("/remove 1", "Removes item #1 from your list"),
                                        ("/clear", "Clears all old previews after a drop"),
                                        ("/chats", "Lists your groups with numbers"),
                                        ("/watch 1", "Starts watching group #1 (/unwatch 1 stops)"),
                                        ("/help", "Sends this command list to your phone"),
                                    ];
                                    for (cmd, desc) in rows {
                                        ui.label(egui::RichText::new(cmd).strong().small());
                                        ui.label(egui::RichText::new(desc).small().weak());
                                        ui.end_row();
                                    }
                                });

                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(
                                    "Normal notes you send yourself (shopping lists, links, etc.) are completely ignored.",
                                )
                                    .small()
                                    .weak(),
                            );
                        });
                    }

                    // --- Main Controls Card ---
                    card(ui, |ui| {
                        let mut config_changed = false;
                        let mut new_delay: Option<(u64, u64)> = None;

                        ui.horizontal(|ui| {
                            let mode_label = if dry_run {
                                "Test Mode (Won't reply yet) — Click to Turn ON"
                            } else {
                                "Auto-Reply ON — Will reply automatically!"
                            };
                            let mode_fill = if dry_run {
                                egui::Color32::from_rgb(55, 75, 105)
                            } else {
                                egui::Color32::from_rgb(32, 132, 72)
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(mode_label)
                                    .color(egui::Color32::WHITE)
                                    .strong(),
                            )
                                .fill(mode_fill)
                                .min_size(egui::vec2(320.0, 34.0));

                            if ui.add(btn).clicked() {
                                dry_run = !dry_run;
                                config_changed = true;
                            }

                            let pause_btn =
                                egui::Button::new(if paused { "Resume" } else { "Pause" })
                                    .min_size(egui::vec2(84.0, 34.0));
                            if ui.add(pause_btn).clicked() {
                                paused = !paused;
                                config_changed = true;
                            }
                        });

                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            ui.label("Reply word:");
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.reply_draft)
                                    .desired_width(110.0),
                            );
                            if (resp.lost_focus()
                                || ui.input(|i| i.key_pressed(egui::Key::Enter)))
                                && !self.reply_draft.trim().is_empty()
                            {
                                config_changed = true;
                            }

                            ui.add_space(14.0);
                            ui.label("Reply speed:");
                            let is_fast = min_delay_ms < 1000;
                            if ui.selectable_label(is_fast, "Quick (~0.6s)").clicked() && !is_fast {
                                new_delay = Some((400, 900));
                                config_changed = true;
                            }
                            if ui.selectable_label(!is_fast, "Natural (~2s)").clicked() && is_fast {
                                new_delay = Some((1500, 2500));
                                config_changed = true;
                            }
                        });

                        if config_changed {
                            let store = self.store.clone();
                            let bridge = self.bridge.clone();
                            let reply_word = self.reply_draft.trim().to_string();
                            self.rt.spawn(async move {
                                {
                                    let mut cfg = store.config.write().await;
                                    cfg.dry_run = dry_run;
                                    cfg.paused = paused;
                                    if !reply_word.is_empty() {
                                        cfg.reply_text = reply_word.clone();
                                    }
                                    if let Some((lo, hi)) = new_delay {
                                        cfg.min_delay_ms = lo;
                                        cfg.max_delay_ms = hi;
                                    }
                                }
                                let _ = store.save_config().await;
                                if paused {
                                    bridge.log("Paused — ignoring incoming drops.");
                                } else if dry_run {
                                    bridge.log(
                                        "Switched to Test Mode (will log matches without replying).",
                                    );
                                } else {
                                    let w = if reply_word.is_empty() {
                                        "Quero"
                                    } else {
                                        &reply_word
                                    };
                                    bridge.log(format!("Auto-Reply ON — ready to reply '{w}'!"));
                                }
                            });
                        }
                    });

                    // --- QR Code Card (disappears once linked) ---
                    if let Some(ref tex) = self.qr_texture {
                        card(ui, |ui| {
                            ui.vertical_centered(|ui| {
                                ui.strong("Scan with WhatsApp to Link Your Phone");
                                ui.label(
                                    egui::RichText::new(
                                        "WhatsApp -> Settings -> Linked Devices -> Link a Device",
                                    )
                                        .small()
                                        .weak(),
                                );
                                ui.add_space(8.0);
                                ui.image((tex.id(), egui::Vec2::splat(220.0)));
                            });
                        });
                    }

                    // --- Watched Groups Card ---
                    card(ui, |ui| {
                        ui.strong("Watched Groups");
                        if indexed_chats.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "Your thrift group will appear here as soon as someone sends a message in it. Nothing is watched until you tick it.",
                                )
                                    .small()
                                    .weak(),
                            );
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt("chats_scroll")
                                .max_height(110.0)
                                .show(ui, |ui| {
                                    for (_idx, jid, label) in &indexed_chats {
                                        let clean_label =
                                            label.strip_prefix("[Group] ").unwrap_or(label);
                                        let mut is_watched = watched_snapshot.contains(jid);
                                        if ui.checkbox(&mut is_watched, clean_label).changed() {
                                            let store = self.store.clone();
                                            let bridge = self.bridge.clone();
                                            let jid_c = jid.clone();
                                            let label_c = clean_label.to_string();
                                            self.rt.spawn(async move {
                                                {
                                                    let mut cfg = store.config.write().await;
                                                    if is_watched {
                                                        cfg.watched_chats.insert(jid_c);
                                                    } else {
                                                        cfg.watched_chats.remove(&jid_c);
                                                    }
                                                }
                                                let _ = store.save_config().await;
                                                if is_watched {
                                                    bridge.log(format!("Now watching '{label_c}'."));
                                                } else {
                                                    bridge.log(format!(
                                                        "Stopped watching '{label_c}'."
                                                    ));
                                                }
                                            });
                                        }
                                    }
                                });
                        }
                    });

                    // --- Saved Previews Card ---
                    let items = self.store.wishlist.blocking_read().items.clone();
                    let preview_frame = egui::Frame::group(ui.style())
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::same(12))
                        .stroke(if hovering_file {
                            egui::Stroke::new(2.0, egui::Color32::from_rgb(80, 200, 140))
                        } else {
                            ui.style().visuals.widgets.noninteractive.bg_stroke
                        });

                    preview_frame.show(ui, |ui| {
                        ui.set_width(ui.available_width());

                        ui.horizontal(|ui| {
                            ui.strong(format!("Your Saved Previews ({})", items.len()));
                            ui.add_space(8.0);
                            if !items.is_empty() && ui.small_button("Clear All").clicked() {
                                self.thumbs.clear();
                                self.missing_thumbs.clear();
                                let store = self.store.clone();
                                let bridge = self.bridge.clone();
                                self.rt.spawn(async move {
                                    store.wishlist.write().await.items.clear();
                                    store.clear_thumbnails();
                                    let _ = store.save_wishlist().await;
                                    bridge.log("Cleared all saved previews.");
                                });
                            }
                        });

                        if hovering_file {
                            ui.label(
                                egui::RichText::new("Drop photo here to add it!")
                                    .color(egui::Color32::from_rgb(100, 230, 160))
                                    .strong(),
                            );
                        } else if items.is_empty() {
                            ui.label(
                                egui::RichText::new(
                                    "No previews saved yet. Forward preview photos to 'Message Yourself' on WhatsApp, or drag photos right onto this window.",
                                )
                                    .small()
                                    .weak(),
                            );
                        }

                        ui.add_space(4.0);

                        egui::ScrollArea::vertical()
                            .id_salt("wishlist_scroll")
                            .max_height(210.0)
                            .show(ui, |ui| {
                                for item in &items {
                                    let thumb_id = self.get_or_load_thumb(ui, &item.id);
                                    ui.horizontal(|ui| {
                                        if let Some(tid) = thumb_id {
                                            ui.image((tid, egui::vec2(56.0, 56.0)));
                                        }
                                        ui.vertical(|ui| {
                                            ui.label(egui::RichText::new(&item.label).strong());
                                            ui.horizontal(|ui| {
                                                let (badge, col) = if item.claimed {
                                                    ("Claimed ✓", egui::Color32::GRAY)
                                                } else {
                                                    (
                                                        "Waiting for drop",
                                                        egui::Color32::from_rgb(100, 220, 145),
                                                    )
                                                };
                                                ui.label(
                                                    egui::RichText::new(badge)
                                                        .color(col)
                                                        .small()
                                                        .strong(),
                                                );

                                                if item.claimed
                                                    && ui.small_button("Watch again").clicked()
                                                {
                                                    let store = self.store.clone();
                                                    let bridge = self.bridge.clone();
                                                    let id = item.id.clone();
                                                    let lbl = item.label.clone();
                                                    self.rt.spawn(async move {
                                                        let _ =
                                                            store.set_claimed(&id, false).await;
                                                        bridge.log(format!(
                                                            "Watching for '{lbl}' again."
                                                        ));
                                                    });
                                                }
                                                if ui.small_button("Remove").clicked() {
                                                    self.thumbs.remove(&item.id);
                                                    let store = self.store.clone();
                                                    let bridge = self.bridge.clone();
                                                    let id = item.id.clone();
                                                    let lbl = item.label.clone();
                                                    self.rt.spawn(async move {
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
                                                }
                                            });
                                        });
                                    });
                                    ui.add_space(4.0);
                                }
                            });
                    });

                    // --- Recent Activity Card ---
                    card(ui, |ui| {
                        ui.strong("Recent Activity");
                        egui::ScrollArea::vertical()
                            .id_salt("logs_scroll")
                            .max_height(110.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &logs {
                                    ui.label(egui::RichText::new(line).small());
                                }
                            });
                    });
                });
        });
    }
}

fn render_qr_color_image(data: &str) -> Option<egui::ColorImage> {
    let code = QrCode::new(data.as_bytes()).ok()?;
    let w = code.width();
    let colors = code.to_colors();
    let quiet = 4usize;
    let total = w + quiet * 2;
    let mut rgba = vec![255u8; total * total * 4];

    for y in 0..w {
        for x in 0..w {
            if matches!(colors[y * w + x], QrColor::Dark) {
                let idx = ((y + quiet) * total + (x + quiet)) * 4;
                rgba[idx] = 0;
                rgba[idx + 1] = 0;
                rgba[idx + 2] = 0;
                rgba[idx + 3] = 255;
            }
        }
    }

    Some(egui::ColorImage::from_rgba_unmultiplied([total, total], &rgba))
}