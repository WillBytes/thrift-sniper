use crate::{
    colour,
    gui::UiBridge,
    phash,
    store::{AppStore, ReferenceSignature, WishlistItem},
    vision::{self, VisionModel},
};
use std::time::{SystemTime, UNIX_EPOCH};
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;

pub async fn handle_self_chat(
    ctx: &MessageContext,
    vision: &VisionModel,
    store: &AppStore,
    ui: &UiBridge,
) {
    let base = ctx.message.get_base_message();

    if base.image_message.as_option().is_some() {
        ingest_photo(ctx, vision, store, ui).await;
        return;
    }

    let Some(raw) = base.text_content() else {
        return;
    };
    let text = raw.trim();

    match text {
        "/me" => {
            let _ = ctx
                .reply("Got it — this chat is linked for your previews and commands.")
                .await;
        }
        "/help" => {
            let msg = [
                "Commands:",
                "Send a photo — add preview",
                "/on — auto-reply on",
                "/test — test mode (no replies)",
                "/off — pause",
                "/list — saved previews",
                "/remove 1 — remove item 1",
                "/clear — clear all previews",
                "/chats — list groups",
                "/watch 1 — watch group 1 (/unwatch 1 stops)",
            ]
                .join("\n");
            let _ = ctx.reply(&msg).await;
        }
        "/chats" => {
            let cfg = store.config.read().await;
            let lines: Vec<String> = cfg
                .indexed_chats()
                .into_iter()
                .map(|(i, jid, label)| {
                    let clean = label.strip_prefix("[Group] ").unwrap_or(&label);
                    let tag = if cfg.watched_chats.contains(&jid) { " (watching)" } else { "" };
                    format!("{i}. {clean}{tag}")
                })
                .collect();
            let reply = if lines.is_empty() {
                "No groups seen yet.".into()
            } else {
                lines.join("\n")
            };
            let _ = ctx.reply(&reply).await;
        }
        "/list" => {
            let wl = store.wishlist.read().await;
            let reply = if wl.items.is_empty() {
                "No previews saved.".into()
            } else {
                wl.items
                    .iter()
                    .enumerate()
                    .map(|(idx, i)| {
                        let st = if i.claimed { "claimed" } else { "waiting" };
                        format!("{}. {} ({})", idx + 1, i.label, st)
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let _ = ctx.reply(&reply).await;
        }
        "/clear" => {
            store.wishlist.write().await.items.clear();
            store.clear_thumbnails();
            let _ = store.save_wishlist().await;
            ui.log("Cleared previews (from phone).");
            let _ = ctx.reply("Cleared.").await;
        }
        "/on" | "/live" => {
            let word = {
                let mut cfg = store.config.write().await;
                cfg.paused = false;
                cfg.dry_run = false;
                cfg.reply_text.clone()
            };
            let _ = store.save_config().await;
            ui.log(format!("WhatsApp: auto-reply on ('{word}', from phone)."));
            let _ = ctx.reply(&format!("Auto-reply on ('{word}').")).await;
        }
        "/test" | "/dryrun" => {
            {
                let mut cfg = store.config.write().await;
                cfg.paused = false;
                cfg.dry_run = true;
            }
            let _ = store.save_config().await;
            ui.log("WhatsApp: test mode on (from phone).");
            let _ = ctx.reply("Test mode on.").await;
        }
        "/off" | "/pause" => {
            store.config.write().await.paused = true;
            let _ = store.save_config().await;
            ui.log("Paused all (from phone).");
            let _ = ctx.reply("Paused.").await;
        }
        "/resume" => {
            store.config.write().await.paused = false;
            let _ = store.save_config().await;
            ui.log("Resumed (from phone).");
            let _ = ctx.reply("Resumed.").await;
        }
        _ if text.starts_with("/watch ") => toggle_watch(ctx, store, ui, &text[7..], true).await,
        _ if text.starts_with("/unwatch ") => toggle_watch(ctx, store, ui, &text[9..], false).await,
        _ if text.starts_with("/remove ") => {
            remove_item(ctx, store, ui, text[8..].trim()).await
        }
        _ => {}
    }
}

async fn ingest_photo(
    ctx: &MessageContext,
    vision: &VisionModel,
    store: &AppStore,
    ui: &UiBridge,
) {
    let base = ctx.message.get_base_message();
    let Some(img_msg) = base.image_message.as_option() else {
        return;
    };

    let bytes = match ctx.client.download(img_msg, DownloadLimits::default()).await {
        Ok(b) => b,
        Err(e) => {
            ui.debug(format!("Self-chat image download failed: {e}"));
            let _ = ctx.reply("Couldn't download that photo.").await;
            return;
        }
    };

    let Ok(img) = vision::decode_and_trim(&bytes) else {
        ui.debug("Self-chat image decode failed.");
        let _ = ctx.reply("Couldn't read that photo.").await;
        return;
    };

    let dhash = phash::dhash(&img);
    let colour_hist = colour::extract_center_histogram(&img);
    let caption = img_msg.caption.as_deref().unwrap_or("").trim();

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
        ui.debug("Self-chat DINOv2 embed failed.");
        let _ = ctx.reply("Couldn't process that photo.").await;
        return;
    };

    let sig = ReferenceSignature {
        dhash,
        colour_hist,
        dino,
    };

    let label = {
        let wl = store.wishlist.read().await;
        if caption.is_empty() {
            format!("Preview {}", wl.items.len() + 1)
        } else {
            caption.to_string()
        }
    };

    {
        let mut wl = store.wishlist.write().await;
        wl.items.push(WishlistItem {
            id,
            label: label.clone(),
            max_hamming: 6,
            colour_threshold: 0.70,
            dino_threshold: 0.84,
            references: vec![sig],
            claimed: false,
        });
    }
    let _ = store.save_wishlist().await;
    ui.log(format!("Added '{label}' (from WhatsApp)."));
    let _ = ctx.reply(format!("Saved '{label}'.")).await;
}

async fn toggle_watch(
    ctx: &MessageContext,
    store: &AppStore,
    ui: &UiBridge,
    arg: &str,
    watch: bool,
) {
    let Ok(n) = arg.trim().parse::<usize>() else {
        let _ = ctx.reply("Use a number from /chats (e.g. /watch 1).").await;
        return;
    };
    let found = {
        let mut cfg = store.config.write().await;
        let target = cfg.indexed_chats().into_iter().find(|(i, _, _)| *i == n);
        target.map(|(_, jid, label)| {
            if watch {
                cfg.watched_chats.insert(jid);
            } else {
                cfg.watched_chats.remove(&jid);
            }
            label.strip_prefix("[Group] ").unwrap_or(&label).to_string()
        })
    };
    match found {
        Some(label) => {
            let _ = store.save_config().await;
            let msg = if watch {
                format!("Watching '{label}'.")
            } else {
                format!("Stopped watching '{label}'.")
            };
            ui.log(msg.clone());
            let _ = ctx.reply(&msg).await;
        }
        None => {
            let _ = ctx.reply("Number not found — send /chats to check.").await;
        }
    }
}

async fn remove_item(ctx: &MessageContext, store: &AppStore, ui: &UiBridge, arg: &str) {
    let removed_label = {
        let mut wl = store.wishlist.write().await;
        if let Ok(n) = arg.parse::<usize>() {
            if n >= 1 && n <= wl.items.len() {
                let item = wl.items.remove(n - 1);
                store.delete_thumbnail(&item.id);
                Some(item.label)
            } else {
                None
            }
        } else if let Some(pos) = wl.items.iter().position(|i| i.id == arg) {
            let item = wl.items.remove(pos);
            store.delete_thumbnail(&item.id);
            Some(item.label)
        } else {
            None
        }
    };
    match removed_label {
        Some(lbl) => {
            let _ = store.save_wishlist().await;
            ui.log(format!("Removed '{lbl}' (from phone)."));
            let _ = ctx.reply(&format!("Removed '{lbl}'.")).await;
        }
        None => {
            let _ = ctx.reply("Send /list first, then use the number (e.g. /remove 1).").await;
        }
    }
}