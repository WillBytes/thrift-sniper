use anyhow::Result;
use image::{imageops::FilterType, RgbImage};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::RwLock;

fn default_reply() -> String {
    "Quero".into()
}

fn default_token() -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        % 900_000
        + 100_000;
    format!("drop-{n}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferenceSignature {
    pub dhash: u64,
    pub colour_hist: Vec<f32>,
    pub dino: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WishlistItem {
    pub id: String,
    pub label: String,
    pub max_hamming: u32,
    pub colour_threshold: f32,
    pub dino_threshold: f32,
    pub references: Vec<ReferenceSignature>,
    #[serde(default)]
    pub claimed: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct WishlistData {
    pub items: Vec<WishlistItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchConfig {
    pub watched_chats: HashSet<String>,
    pub paused: bool,
    pub dry_run: bool,
    #[serde(default = "default_reply")]
    pub reply_text: String,
    #[serde(default)]
    pub ig_auto_comment: bool,
    #[serde(default = "default_reply")]
    pub ig_reply_text: String,
    #[serde(default = "default_token")]
    pub ig_shortcut_token: String,
    #[serde(default)]
    pub self_chat_jid: Option<String>,
    pub min_delay_ms: u64,
    pub max_delay_ms: u64,
    #[serde(default)]
    pub known_chats: BTreeMap<String, String>,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            watched_chats: HashSet::new(),
            paused: false,
            dry_run: true,
            reply_text: default_reply(),
            ig_auto_comment: false,
            ig_reply_text: default_reply(),
            ig_shortcut_token: default_token(),
            self_chat_jid: None,
            min_delay_ms: 400,
            max_delay_ms: 900,
            known_chats: BTreeMap::new(),
        }
    }
}

impl WatchConfig {
    pub fn indexed_chats(&self) -> Vec<(usize, String, String)> {
        self.known_chats
            .iter()
            .enumerate()
            .map(|(i, (jid, label))| (i + 1, jid.clone(), label.clone()))
            .collect()
    }

    pub fn jitter_delay(&self) -> Duration {
        let span = self.max_delay_ms.saturating_sub(self.min_delay_ms);
        if span == 0 {
            return Duration::from_millis(self.min_delay_ms);
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64;
        Duration::from_millis(self.min_delay_ms + (nanos % (span + 1)))
    }
}

#[derive(Clone)]
pub struct AppStore {
    wishlist_path: PathBuf,
    config_path: PathBuf,
    thumbs_dir: PathBuf,
    pub wishlist: Arc<RwLock<WishlistData>>,
    pub config: Arc<RwLock<WatchConfig>>,
}

impl AppStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let thumbs_dir = data_dir.join("thumbs");
        std::fs::create_dir_all(&thumbs_dir)?;
        let wishlist_path = data_dir.join("wishlist.json");
        let config_path = data_dir.join("watch.json");

        let config: WatchConfig = load_or_default(&config_path)?;
        // Persist newly generated token immediately so it stays stable across restarts
        let _ = save_json(&config_path, &config);

        Ok(Self {
            wishlist: Arc::new(RwLock::new(load_or_default(&wishlist_path)?)),
            config: Arc::new(RwLock::new(config)),
            wishlist_path,
            config_path,
            thumbs_dir,
        })
    }

    pub fn thumb_path(&self, id: &str) -> PathBuf {
        self.thumbs_dir.join(format!("{id}.jpg"))
    }

    pub fn save_thumbnail(&self, id: &str, img: &RgbImage) {
        let (w, h) = img.dimensions();
        let side = w.min(h).max(1);
        let ox = (w - side) / 2;
        let oy = (h - side) / 2;
        let square = image::imageops::crop_imm(img, ox, oy, side, side).to_image();
        let thumb = image::imageops::resize(&square, 96, 96, FilterType::Triangle);
        let _ = thumb.save(self.thumb_path(id));
    }

    pub fn delete_thumbnail(&self, id: &str) {
        let _ = std::fs::remove_file(self.thumb_path(id));
    }

    pub fn clear_thumbnails(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.thumbs_dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    pub async fn save_wishlist(&self) -> Result<()> {
        save_json(&self.wishlist_path, &*self.wishlist.read().await)
    }

    pub async fn save_config(&self) -> Result<()> {
        save_json(&self.config_path, &*self.config.read().await)
    }

    pub async fn record_chat(&self, jid: &str, label: &str) {
        let mut cfg = self.config.write().await;
        if !cfg.known_chats.contains_key(jid) {
            cfg.known_chats.insert(jid.to_string(), label.to_string());
            let _ = save_json(&self.config_path, &*cfg);
        }
    }

    pub async fn mark_claimed(&self, item_id: &str) -> Result<()> {
        self.set_claimed(item_id, true).await
    }

    pub async fn set_claimed(&self, item_id: &str, claimed: bool) -> Result<()> {
        {
            let mut wl = self.wishlist.write().await;
            if let Some(item) = wl.items.iter_mut().find(|i| i.id == item_id) {
                item.claimed = claimed;
            }
        }
        self.save_wishlist().await
    }
}

fn load_or_default<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}