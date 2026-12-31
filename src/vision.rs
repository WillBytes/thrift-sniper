use anyhow::{Context, Result};
use image::{imageops::FilterType, Rgb, RgbImage};
use ndarray::Array4;
use ort::{
    environment::Environment,
    session::{builder::GraphOptimizationLevel, Session},
    value::TensorRef,
};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::{mpsc, oneshot};
use tracing::info;

const MODEL_BYTES: &[u8] = include_bytes!("../models/dinov2_small_int8.onnx");

const INPUT_SIZE: u32 = 224;
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const INV_STD: [f32; 3] = [1.0 / 0.229, 1.0 / 0.224, 1.0 / 0.225];

/// Decode JPEG/PNG/WebP once and strip solid letterbox bars without cloning when unnecessary.
pub fn decode_and_trim(bytes: &[u8]) -> Result<RgbImage> {
    let img = image::load_from_memory(bytes)?.into_rgb8();
    Ok(trim_bars(img))
}

fn trim_bars(img: RgbImage) -> RgbImage {
    let (w, h) = img.dimensions();
    if w < 16 || h < 16 {
        return img;
    }

    let is_uniform_row = |y: u32| -> bool {
        let first = img.get_pixel(w / 2, y);
        (0..w).step_by(4).all(|x| px_close(img.get_pixel(x, y), first, 18))
    };

    let mut top = 0;
    while top < h / 3 && is_uniform_row(top) {
        top += 1;
    }
    let mut bottom = h;
    while bottom > (h * 2) / 3 && is_uniform_row(bottom - 1) {
        bottom -= 1;
    }

    if top == 0 && bottom == h {
        return img;
    }

    let new_h = bottom.saturating_sub(top).max(1);
    image::imageops::crop_imm(&img, 0, top, w, new_h).to_image()
}

fn px_close(a: &Rgb<u8>, b: &Rgb<u8>, tol: u8) -> bool {
    a[0].abs_diff(b[0]) <= tol
        && a[1].abs_diff(b[1]) <= tol
        && a[2].abs_diff(b[2]) <= tol
}

struct EmbedJob {
    img: RgbImage,
    reply: oneshot::Sender<Result<Vec<f32>>>,
}

/// Multi-core ONNX worker pool (round-robin dispatch across dedicated OS threads).
#[derive(Clone)]
pub struct VisionModel {
    workers: Arc<Vec<mpsc::Sender<EmbedJob>>>,
    next: Arc<AtomicUsize>,
}

impl VisionModel {
    /// Auto-scales worker count & intra-op threads to the host CPU and pre-warms ONNX arenas.
    pub fn spawn() -> Result<Self> {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let num_workers = (cores / 4).clamp(2, 4);
        let intra_threads = (cores / num_workers).clamp(2, 6);

        info!(
            cores,
            workers = num_workers,
            intra_threads,
            "Spawning multi-core DINOv2 worker pool"
        );

        let mut workers = Vec::with_capacity(num_workers);

        for idx in 0..num_workers {
            let (tx, mut rx) = mpsc::channel::<EmbedJob>(32);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

            std::thread::Builder::new()
                .name(format!("dinov2-worker-{idx}"))
                .spawn(move || {
                    let (_env, mut session) = match load_session(intra_threads) {
                        Ok(pair) => {
                            let _ = ready_tx.send(Ok(()));
                            pair
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                            return;
                        }
                    };

                    // Pre-warm BFCArena & CPU caches at startup so the first real drop is instant
                    let warmup = RgbImage::from_pixel(32, 32, Rgb([128, 128, 128]));
                    let _ = embed_rgb(&mut session, &warmup);

                    while let Some(job) = rx.blocking_recv() {
                        let res = embed_rgb(&mut session, &job.img);
                        let _ = job.reply.send(res);
                    }
                })?;

            ready_rx
                .recv()
                .context("vision worker exited during init")??;
            workers.push(tx);
        }

        Ok(Self {
            workers: Arc::new(workers),
            next: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub async fn embed(&self, img: RgbImage) -> Result<Vec<f32>> {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.workers.len();
        let (reply, rx) = oneshot::channel();
        self.workers[idx]
            .send(EmbedJob { img, reply })
            .await
            .context("vision worker closed")?;
        rx.await.context("vision worker dropped job")?
    }
}

fn load_session(threads: usize) -> Result<(Environment, Session)> {
    let env = ort::init()
        .build()
        .map_err(|e| anyhow::anyhow!("ORT env init failed: {e}"))?;

    let mut builder = Session::builder(&env)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let session = builder
        .commit_from_memory(MODEL_BYTES)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    Ok((env, session))
}

fn embed_rgb(session: &mut Session, img: &RgbImage) -> Result<Vec<f32>> {
    // Crop centre square FIRST, then resize only that square directly to 224x224
    let (w, h) = img.dimensions();
    let side = w.min(h).max(1);
    let ox = (w - side) / 2;
    let oy = (h - side) / 2;
    let view = image::imageops::crop_imm(img, ox, oy, side, side);
    let resized = image::imageops::resize(&*view, INPUT_SIZE, INPUT_SIZE, FilterType::Triangle);

    // Contiguous planar NCHW fill (auto-vectorizes cleanly with opt-level=3)
    let n = (INPUT_SIZE * INPUT_SIZE) as usize;
    let mut buf = vec![0.0f32; 3 * n];
    let (r_plane, gb) = buf.split_at_mut(n);
    let (g_plane, b_plane) = gb.split_at_mut(n);

    const INV_255: f32 = 1.0 / 255.0;
    let raw = resized.as_raw();
    for i in 0..n {
        let base = i * 3;
        r_plane[i] = (raw[base] as f32 * INV_255 - MEAN[0]) * INV_STD[0];
        g_plane[i] = (raw[base + 1] as f32 * INV_255 - MEAN[1]) * INV_STD[1];
        b_plane[i] = (raw[base + 2] as f32 * INV_255 - MEAN[2]) * INV_STD[2];
    }

    let tensor = Array4::from_shape_vec((1, 3, INPUT_SIZE as usize, INPUT_SIZE as usize), buf)?;

    let outputs = session
        .run(ort::inputs![TensorRef::from_array_view(&tensor)?])
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let (shape, slice) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let emb = if shape.len() == 3 {
        let dim = shape[2] as usize;
        slice[..dim].to_vec()
    } else {
        slice.to_vec()
    };
    Ok(l2_normalize(emb))
}

fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-8 {
        let inv = 1.0 / norm;
        for x in &mut v {
            *x *= inv;
        }
    }
    v
}