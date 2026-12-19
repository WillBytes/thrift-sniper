use crate::{
    colour, phash,
    store::{AppStore, ReferenceSignature, WishlistItem},
    vision::{self, VisionModel},
};
use std::time::{SystemTime, UNIX_EPOCH};
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::prelude::*;

pub async fn handle_self_chat(ctx: &MessageContext, vision: &VisionModel, store: &AppStore) {
    if let Some(img_msg) = ctx.message.image_message.as_option() {
        ingest_photo(ctx, img_msg, vision, store).await;
        return;
    }

    let Some(raw) = ctx.message.text_content() else {
        return;
    };
    let text = raw.trim();

    match text {
        "/help" => {
            let msg = [
                "How to use from WhatsApp:",
                "• Forward or send any preview photo here to save it",
                "• /on — Turn Auto-Reply ON",
                "• /test — Test Mode (spots drops without replying)",
                "• /off — Pause watching",
                "• /list — See your saved previews",
                "• /remove 1 — Remove item #1",
                "• /clear — Clear old previews after a drop",
                "• /chats — See group numbers",
                "• /watch 1 or /unwatch 1 — Pick which group to watch",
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
                    let tag = if cfg.watched_chats.contains(&jid) { " ✓ WATCHING" } else { "" };
                    format!("{i}. {clean}{tag}")
                })
                .collect();
            let reply = if lines.is_empty() {
                "No groups seen yet — once someone messages in the thrift group, try /chats again."
                    .into()
            } else {
                format!(
                    "{}\n\nSend /watch <number> to start watching a group.",
                    lines.join("\n")
                )
            };
            let _ = ctx.reply(&reply).await;
        }
        "/list" => {
            let wl = store.wishlist.read().await;
            let reply = if wl.items.is_empty() {
                "No previews saved yet — forward a photo here to add one!".into()
            } else {
                wl.items
                    .iter()
                    .enumerate()
                    .map(|(idx, i)| {
                        let st = if i.claimed { "Claimed ✓" } else { "Waiting" };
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
            let _ = ctx.reply("All old previews cleared! Ready for the next drop.").await;
        }
        "/on" | "/live" => {
            let word = {
                let mut cfg = store.config.write().await;
                cfg.paused = false;
                cfg.dry_run = false;
                cfg.reply_text.clone()
            };
            let _ = store.save_config().await;
            let _ = ctx
                .reply(&format!("Auto-Reply is ON! I'll reply '{word}' as soon as your item drops."))
                .await;
        }
        "/test" | "/dryrun" => {
            {
                let mut cfg = store.config.write().await;
                cfg.paused = false;
                cfg.dry_run = true;
            }
            let _ = store.save_config().await;
            let _ = ctx
                .reply("Test Mode ON — I'll spot matches in the app without replying yet.")
                .await;
        }
        "/off" | "/pause" => {
            store.config.write().await.paused = true;
            let _ = store.save_config().await;
            let _ = ctx.reply("Paused. Send /on whenever you want to turn it back on.").await;
        }
        "/resume" => {
            store.config.write().await.paused = false;
            let _ = store.save_config().await;
            let _ = ctx.reply("Resumed!").await;
        }
        _ if text.starts_with("/watch ") => toggle_watch(ctx, store, &text[7..], true).await,
        _ if text.starts_with("/unwatch ") => toggle_watch(ctx, store, &text[9..], false).await,
        _ if text.starts_with("/remove ") => remove_item(ctx, store, text[8..].trim()).await,
        _ => {}
    }
}

async fn ingest_photo(
    ctx: &MessageContext,
    img_msg: &wa::message::ImageMessage,
    vision: &VisionModel,
    store: &AppStore,
) {
    let bytes = match ctx.client.download(img_msg, DownloadLimits::default()).await {
        Ok(b) => b,
        Err(_) => {
            let _ = ctx.reply("Couldn't download that photo — try sending it again.").await;
            return;
        }
    };

    let Ok(img) = vision::decode_and_trim(&bytes) else {
        let _ = ctx.reply("Couldn't read that photo — try sending a JPG or PNG.").await;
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
        let _ = ctx.reply("Something went wrong processing that photo — try again.").await;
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
            format!("Preview #{}", wl.items.len() + 1)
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
    let _ = ctx
        .reply(&format!("Saved '{label}'! I'll watch for it in the drop."))
        .await;
}

async fn toggle_watch(ctx: &MessageContext, store: &AppStore, arg: &str, watch: bool) {
    let Ok(n) = arg.trim().parse::<usize>() else {
        let _ = ctx.reply("Send /chats first, then use the number (like /watch 1).").await;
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
            let reply = if watch {
                format!("Now watching '{label}'!")
            } else {
                format!("Stopped watching '{label}'.")
            };
            let _ = ctx.reply(&reply).await;
        }
        None => {
            let _ = ctx.reply("Couldn't find that number — send /chats to check.").await;
        }
    }
}

async fn remove_item(ctx: &MessageContext, store: &AppStore, arg: &str) {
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
            let _ = ctx.reply(&format!("Removed '{lbl}'.")).await;
        }
        None => {
            let _ = ctx.reply("Send /list first, then use the number (like /remove 1).").await;
        }
    }
}