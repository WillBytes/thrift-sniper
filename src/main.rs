#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod colour;
mod gui;
mod ingest;
mod instagram;
mod matcher;
mod phash;
mod responder;
mod store;
mod vision;

use anyhow::Result;
use gui::UiBridge;
use instagram::IgDispatcher;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use store::AppStore;
use tokio::sync::Mutex;
use tracing::{error, info};
use vision::VisionModel;
use whatsapp_rust::prelude::*;

fn data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("ThriftDropCatcher");
    }
    PathBuf::from("data")
}

fn is_bot_command(text: &str) -> bool {
    let t = text.trim();
    matches!(
        t,
        "/help"
            | "/me"
            | "/on"
            | "/live"
            | "/test"
            | "/dryrun"
            | "/off"
            | "/pause"
            | "/resume"
            | "/list"
            | "/clear"
            | "/chats"
    ) || t.starts_with("/watch ")
        || t.starts_with("/unwatch ")
        || t.starts_with("/remove ")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info,ort=warn,wgpu_hal=warn,zbus=error")
        .init();

    let data_dir = data_dir();
    let args: Vec<String> = std::env::args().collect();

    if args.len() == 4 && args[1] == "--test" {
        let rt = tokio::runtime::Runtime::new()?;
        let vision = VisionModel::spawn()?;
        rt.block_on(run_offline_test(
            &vision,
            Path::new(&args[2]),
            Path::new(&args[3]),
        ))?;
        return Ok(());
    }

    let vision = VisionModel::spawn()?;
    let store = AppStore::open(&data_dir)?;
    let bridge = UiBridge::new(data_dir.clone());
    let ig_dispatcher = IgDispatcher::new();

    let rt = tokio::runtime::Runtime::new()?;
    let rt_handle = rt.handle().clone();

    let bg_vision = vision.clone();
    let bg_store = store.clone();
    let bg_bridge = bridge.clone();
    let bg_disp = ig_dispatcher.clone();
    let db_path = data_dir.join("whatsapp.db");

    std::thread::Builder::new()
        .name("backend-runtime".into())
        .spawn(move || {
            rt.block_on(async move {
                let ig_v = bg_vision.clone();
                let ig_s = bg_store.clone();
                let ig_b = bg_bridge.clone();
                let ig_d = bg_disp.clone();
                tokio::spawn(async move {
                    if let Err(e) = instagram::serve(ig_v, ig_s, ig_b.clone(), ig_d).await {
                        error!("Instagram bridge stopped: {e}");
                        ig_b.log(format!("Instagram bridge error: {e}"));
                    }
                });

                let wa_v = bg_vision.clone();
                let wa_s = bg_store.clone();
                let wa_b = bg_bridge.clone();
                tokio::spawn(async move {
                    match run_whatsapp(wa_v, wa_s, wa_b.clone(), &db_path).await {
                        Ok(()) => {
                            error!("WhatsApp session ended.");
                            wa_b.log("WhatsApp stopped — reopen the app to link again.");
                        }
                        Err(e) => {
                            error!("WhatsApp bot stopped: {e}");
                            wa_b.log(format!("WhatsApp error: {e}"));
                        }
                    }
                });

                std::future::pending::<()>().await;
            });
        })?;

    gui::run_window(bridge, store, vision, ig_dispatcher, rt_handle);
    Ok(())
}

async fn run_whatsapp(
    vision: VisionModel,
    store: AppStore,
    ui: UiBridge,
    db_path: &Path,
) -> Result<()> {
    let seen_ids = Arc::new(Mutex::new(HashSet::<String>::new()));

    let ui_qr = ui.clone();
    let ui_conn = ui.clone();
    let ui_msg = ui.clone();
    let v_msg = vision.clone();
    let s_msg = store.clone();
    let seen_msg = seen_ids.clone();

    let bot = Bot::builder()
        .with_backend(SqliteStore::open(&db_path.to_string_lossy()).await?)
        .on_qr_code(move |code, _timeout| {
            let ui = ui_qr.clone();
            async move {
                ui.set_qr(code);
            }
        })
        .on_connected(move |client| {
            let ui = ui_conn.clone();
            async move {
                let _ = client.presence().set_available().await;
                info!("Connected to WhatsApp!");
                ui.set_connected();
            }
        })
        .on_message(move |ctx| {
            let vision = v_msg.clone();
            let store = s_msg.clone();
            let seen = seen_msg.clone();
            let ui = ui_msg.clone();

            // Spawn every incoming message concurrently so multi-photo drop albums
            // process in parallel across all CPU cores without blocking each other!
            async move {
                tokio::spawn(async move {
                    let chat_jid = ctx.info.source.chat.to_string();
                    let sender_jid = ctx.info.source.sender.to_string();
                    let is_from_me = ctx.info.source.is_from_me;
                    let is_group = chat_jid.ends_with("@g.us");

                    let base = ctx.message.get_base_message();
                    let has_img = base.image_message.as_option().is_some();
                    let text = base.text_content();

                    let chat_user = chat_jid.split([':', '@']).next();
                    let sender_user = sender_jid.split([':', '@']).next();

                    let (saved_self, dry_run, is_watched) = {
                        let cfg = store.config.read().await;
                        (
                            cfg.self_chat_jid.clone(),
                            cfg.dry_run,
                            cfg.watched_chats.contains(&chat_jid),
                        )
                    };

                    let sent_cmd = is_from_me && !is_group && text.is_some_and(is_bot_command);
                    let is_self_chat = is_from_me
                        && !is_group
                        && (chat_user == sender_user
                        || saved_self.as_deref() == Some(chat_jid.as_str())
                        || sent_cmd);

                    if is_self_chat && saved_self.as_deref() != Some(chat_jid.as_str()) {
                        store.config.write().await.self_chat_jid = Some(chat_jid.clone());
                        let _ = store.save_config().await;
                    }

                    ui.debug(format!(
                        "WA msg: chat={chat_jid} from_me={is_from_me} self={is_self_chat} watched={is_watched} img={has_img} ephem={}",
                        ctx.message.is_ephemeral()
                    ));

                    if is_self_chat {
                        ingest::handle_self_chat(&ctx, &vision, &store, &ui).await;
                        return;
                    }

                    if !is_from_me || dry_run {
                        responder::handle_drop_candidate(&ctx, &vision, &store, &seen, &ui).await;
                    }

                    // Run group name lookup AFTER drop handling so it never delays a reply
                    record_readable_chat(&ctx, &store, &chat_jid).await;
                });
            }
        })
        .build()
        .await?;

    bot.run().await;
    Ok(())
}

async fn record_readable_chat(ctx: &MessageContext, store: &AppStore, chat_jid: &str) {
    let already_known = store.config.read().await.known_chats.contains_key(chat_jid);
    if already_known {
        return;
    }

    let label = if chat_jid.ends_with("@g.us") {
        match ctx.client.groups().fetch_metadata(&ctx.info.source.chat).await {
            Ok(meta) => match meta.subject.as_deref() {
                Some(subj) if !subj.is_empty() => format!("[Group] {subj}"),
                _ => chat_jid.to_string(),
            },
            Err(_) => chat_jid.to_string(),
        }
    } else if !ctx.info.push_name.is_empty() {
        let short = chat_jid.split('@').next().unwrap_or(chat_jid);
        format!("{} ({})", ctx.info.push_name, short)
    } else {
        chat_jid.to_string()
    };

    store.record_chat(chat_jid, &label).await;
}

async fn run_offline_test(vision: &VisionModel, preview: &Path, drop: &Path) -> Result<()> {
    let t0 = std::time::Instant::now();
    let img_a = vision::decode_and_trim(&std::fs::read(preview)?)?;
    let img_b = vision::decode_and_trim(&std::fs::read(drop)?)?;

    let hash_dist = phash::hamming_distance(phash::dhash(&img_a), phash::dhash(&img_b));
    let colour_sim = colour::colour_similarity(
        &colour::extract_center_histogram(&img_a),
        &colour::extract_center_histogram(&img_b),
    );

    let (emb_a, emb_b) = tokio::try_join!(vision.embed(img_a), vision.embed(img_b))?;
    let dino_sim: f32 = emb_a.iter().zip(emb_b.iter()).map(|(x, y)| x * y).sum();

    println!("--- Offline Match Test ({:?}) ---", t0.elapsed());
    println!("dHash hamming distance : {hash_dist}/64  (<= 6 triggers instant match)");
    println!("Colour similarity      : {colour_sim:.4}  (>= 0.70 required)");
    println!("DINOv2 similarity      : {dino_sim:.4}  (>= 0.84 required)");
    Ok(())
}