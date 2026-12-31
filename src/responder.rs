use crate::{
    colour,
    gui::UiBridge,
    matcher::{self, DropMatch},
    phash,
    store::AppStore,
    vision::{self, VisionModel},
};
use image::RgbImage;
use std::{collections::HashSet, time::Instant};
use tokio::sync::Mutex;
use tracing::{info, warn};
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;

struct DecodedImage {
    img: RgbImage,
    dhash: u64,
    colour: Vec<f32>,
}

async fn decode_on_blocking_pool(bytes: Vec<u8>) -> Option<DecodedImage> {
    tokio::task::spawn_blocking(move || {
        let img = vision::decode_and_trim(&bytes).ok()?;
        let dhash = phash::dhash(&img);
        let colour = colour::extract_center_histogram(&img);
        Some(DecodedImage { img, dhash, colour })
    })
        .await
        .ok()
        .flatten()
}

pub async fn handle_drop_candidate(
    ctx: &MessageContext,
    vision: &VisionModel,
    store: &AppStore,
    seen_ids: &Mutex<HashSet<String>>,
    ui: &UiBridge,
) {
    let chat_jid = ctx.info.source.chat.to_string();

    let (dry_run, reply_text, delay) = {
        let cfg = store.config.read().await;
        if cfg.paused || !cfg.watched_chats.contains(&chat_jid) {
            return;
        }
        (cfg.dry_run, cfg.reply_text.clone(), cfg.jitter_delay())
    };

    let base = ctx.message.get_base_message();
    let Some(img_msg) = base.image_message.as_option() else {
        return;
    };

    if matcher::is_sold_caption(img_msg.caption.as_deref()) {
        ui.debug("WhatsApp photo skipped (caption marked sold).");
        return;
    }

    if !seen_ids.lock().await.insert(ctx.info.id.to_string()) {
        return;
    }

    let t0 = Instant::now();
    let mut hit: Option<DropMatch> = None;

    // Stage 1 (< 1 ms): Decode embedded thumbnail on blocking pool & try instant dHash
    let mut thumb_decoded: Option<DecodedImage> = None;
    if let Some(thumb_bytes) = img_msg.jpeg_thumbnail.as_deref() {
        if thumb_bytes.len() > 64 {
            if let Some(dec) = decode_on_blocking_pool(thumb_bytes.to_vec()).await {
                let wl = store.wishlist.read().await;
                if let Some(m) = matcher::match_exact_hash(dec.dhash, &wl.items) {
                    ui.debug(format!("WA thumb dHash hit in {}ms", t0.elapsed().as_millis()));
                    hit = Some(m);
                } else {
                    thumb_decoded = Some(dec);
                }
            }
        }
    }

    // Stage 2: Race embedded thumbnail DINOv2 against full-res CDN download + decode
    if hit.is_none() {
        let dl_fut = async {
            let bytes = ctx.client.download(img_msg, DownloadLimits::default()).await?;
            Ok::<Option<DecodedImage>, anyhow::Error>(decode_on_blocking_pool(bytes).await)
        };

        let thumb_fut = async {
            let dec = thumb_decoded?;
            let q_dino = vision.embed(dec.img).await.ok()?;
            let wl = store.wishlist.read().await;
            let m = matcher::match_visual(&dec.colour, &q_dino, &wl.items);
            if m.is_none() && ui.is_debug() {
                if let Some((lbl, h, c, d)) =
                    matcher::closest_scores(dec.dhash, &dec.colour, &q_dino, &wl.items)
                {
                    ui.debug(format!(
                        "WA thumb miss ({}ms) — '{lbl}': hash {h}/64, colour {c:.2}, DINO {d:.2}",
                        t0.elapsed().as_millis()
                    ));
                }
            }
            m
        };

        tokio::pin!(dl_fut);
        tokio::pin!(thumb_fut);

        let mut thumb_done = false;
        let mut full_decoded: Option<DecodedImage> = None;
        let mut dl_done = false;

        while hit.is_none() && (!thumb_done || !dl_done) {
            tokio::select! {
                m = &mut thumb_fut, if !thumb_done => {
                    thumb_done = true;
                    if let Some(found) = m {
                        ui.debug(format!("WA thumb DINO hit in {}ms", t0.elapsed().as_millis()));
                        hit = Some(found);
                        break;
                    }
                }
                res = &mut dl_fut, if !dl_done => {
                    dl_done = true;
                    match res {
                        Ok(Some(dec)) => {
                            let wl = store.wishlist.read().await;
                            if let Some(found) = matcher::match_exact_hash(dec.dhash, &wl.items) {
                                ui.debug(format!("WA full dHash hit in {}ms", t0.elapsed().as_millis()));
                                hit = Some(found);
                                break;
                            }
                            full_decoded = Some(dec);
                        }
                        Ok(None) => {
                            ui.debug("WA full image decode failed.");
                        }
                        Err(e) => {
                            warn!("Failed downloading drop image: {e}");
                            ui.debug(format!("WA download failed ({}ms): {e}", t0.elapsed().as_millis()));
                        }
                    }
                }
            }
        }

        // Stage 3: Full-res visual check (zero re-decode — reuses already-decoded image!)
        if hit.is_none() {
            if let Some(dec) = full_decoded {
                if let Ok(fd) = vision.embed(dec.img).await {
                    let wl = store.wishlist.read().await;
                    hit = matcher::match_visual(&dec.colour, &fd, &wl.items);
                    if hit.is_none() && ui.is_debug() {
                        if let Some((lbl, h, c, d)) =
                            matcher::closest_scores(dec.dhash, &dec.colour, &fd, &wl.items)
                        {
                            ui.debug(format!(
                                "WA full miss ({}ms) — '{lbl}': hash {h}/64, colour {c:.2}, DINO {d:.2}",
                                t0.elapsed().as_millis()
                            ));
                        }
                    }
                }
            }
        }
    }

    let Some(m) = hit else {
        return;
    };

    let match_ms = t0.elapsed().as_millis();
    let delay_ms = delay.as_millis();
    let msg_ts = ctx.info.timestamp;

    info!(item = %m.label, reason = %m.reason, dry_run, match_ms, "DROP MATCHED");

    if dry_run {
        ui.log(format!(
            "WhatsApp: spotted '{}' (match {match_ms}ms, msg_ts {msg_ts}, test mode).",
            m.label
        ));
        return;
    }

    // 1. Mark claimed in RAM immediately (microseconds — stops album double-replies)
    {
        let mut wl = store.wishlist.write().await;
        if let Some(item) = wl.items.iter_mut().find(|i| i.id == m.item_id) {
            item.claimed = true;
        }
    }

    // 2. Reply FIRST (zero disk I/O before sending)
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }

    let t_send = Instant::now();
    match ctx.reply_quoting(&reply_text).await {
        Ok(_) => {
            let send_ms = t_send.elapsed().as_millis();
            ui.log(format!(
                "WhatsApp: replied '{reply_text}' to '{}' (match {match_ms}ms, delay {delay_ms}ms, send {send_ms}ms, msg_ts {msg_ts}).",
                m.label
            ));
        }
        Err(e) => {
            warn!("Failed replying '{reply_text}': {e}");
            ui.log(format!("WhatsApp: couldn't reply to '{}'.", m.label));
        }
    }

    // 3. Persist wishlist.json in background AFTER replying
    let store_bg = store.clone();
    tokio::spawn(async move {
        if let Err(e) = store_bg.save_wishlist().await {
            warn!("Failed saving claimed state: {e}");
        }
    });
}