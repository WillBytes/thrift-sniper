use crate::{
    colour,
    gui::UiBridge,
    matcher, phash,
    store::AppStore,
    vision::{self, VisionModel},
};
use std::{collections::HashSet, time::Instant};
use tokio::sync::Mutex;
use tracing::{info, warn};
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;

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

    // Unwrap ephemeral / view-once / edited containers before reading image_message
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
    let bytes = match ctx.client.download(img_msg, DownloadLimits::default()).await {
        Ok(b) => b,
        Err(e) => {
            warn!("Failed downloading drop image: {e}");
            ui.debug(format!("WhatsApp download failed: {e}"));
            return;
        }
    };

    let Ok(img) = vision::decode_and_trim(&bytes) else {
        warn!("Failed decoding drop image");
        ui.debug("WhatsApp image decode failed.");
        return;
    };

    let q_hash = phash::dhash(&img);
    let mut hit = {
        let wl = store.wishlist.read().await;
        matcher::match_exact_hash(q_hash, &wl.items)
    };

    if hit.is_none() {
        let q_colour = colour::extract_center_histogram(&img);
        if let Ok(q_dino) = vision.embed(img).await {
            let wl = store.wishlist.read().await;
            hit = matcher::match_visual(&q_colour, &q_dino, &wl.items);
            if hit.is_none() && ui.is_debug() {
                if let Some((lbl, h, c, d)) =
                    matcher::closest_scores(q_hash, &q_colour, &q_dino, &wl.items)
                {
                    ui.debug(format!(
                        "WhatsApp miss ({} ms) — closest '{lbl}': hash {h}/64, colour {c:.2}, DINO {d:.2}",
                        t0.elapsed().as_millis()
                    ));
                } else {
                    ui.debug("WhatsApp photo checked — no active previews saved.");
                }
            }
        }
    }

    let Some(m) = hit else {
        return;
    };

    info!(item = %m.label, reason = %m.reason, dry_run, "DROP MATCHED");
    ui.debug(format!(
        "WhatsApp match '{}' ({}) in {} ms",
        m.label,
        m.reason,
        t0.elapsed().as_millis()
    ));

    if dry_run {
        ui.log(format!("WhatsApp: spotted '{}' (test mode).", m.label));
        return;
    }

    if let Err(e) = store.mark_claimed(&m.item_id).await {
        warn!("Failed marking claimed: {e}");
    }

    tokio::time::sleep(delay).await;

    match ctx.reply_quoting(&reply_text).await {
        Ok(_) => ui.log(format!("WhatsApp: replied '{reply_text}' to '{}'.", m.label)),
        Err(e) => {
            warn!("Failed replying '{reply_text}': {e}");
            ui.log(format!("WhatsApp: couldn't reply to '{}'.", m.label));
        }
    }
}