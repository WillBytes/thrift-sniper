use anyhow::{Context, Result};
use image::{imageops::FilterType, Rgb, RgbImage};
use ndarray::Array4;
use ort::{
    environment::Environment,
    session::{builder::GraphOptimizationLevel, Session},
    value::TensorRef,
};
use tokio::sync::{mpsc, oneshot};

/// Embedded directly inside the final executable (no external `models/` folder needed).
const MODEL_BYTES: &[u8] = include_bytes!("../models/dinov2_small_int8.onnx");

const INPUT_SIZE: u32 = 224;
const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const STD: [f32; 3] = [0.229, 0.224, 0.225];

pub fn decode_and_trim(bytes: &[u8]) -> Result<RgbImage> {
    let img = image::load_from_memory(bytes)?.into_rgb8();
    Ok(trim_bars(&img))
}

fn trim_bars(img: &RgbImage) -> RgbImage {
    let (w, h) = img.dimensions();
    if w < 16 || h < 16 {
        return img.clone();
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

    let new_h = bottom.saturating_sub(top).max(1);
    image::imageops::crop_imm(img, 0, top, w, new_h).to_image()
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

#[derive(Clone)]
pub struct VisionModel {
    tx: mpsc::Sender<EmbedJob>,
}

impl VisionModel {
    pub fn spawn(threads: usize) -> Result<Self> {
        let (tx, mut rx) = mpsc::channel::<EmbedJob>(32);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        std::thread::Builder::new()
            .name("dinov2-worker".into())
            .spawn(move || {
                let (_env, mut session) = match load_session(threads) {
                    Ok(pair) => {
                        let _ = ready_tx.send(Ok(()));
                        pair
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                while let Some(job) = rx.blocking_recv() {
                    let res = embed_rgb(&mut session, &job.img);
                    let _ = job.reply.send(res);
                }
            })?;

        ready_rx.recv().context("vision worker exited during init")??;
        Ok(Self { tx })
    }

    pub async fn embed(&self, img: RgbImage) -> Result<Vec<f32>> {
        let (reply, rx) = oneshot::channel();
        self.tx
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
    let cropped = resize_center_crop(img, INPUT_SIZE);
    let mut tensor = Array4::<f32>::zeros((1, 3, INPUT_SIZE as usize, INPUT_SIZE as usize));
    for (x, y, px) in cropped.enumerate_pixels() {
        for c in 0..3 {
            let v = px[c] as f32 / 255.0;
            tensor[[0, c, y as usize, x as usize]] = (v - MEAN[c]) / STD[c];
        }
    }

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

fn resize_center_crop(img: &RgbImage, target: u32) -> RgbImage {
    let (w, h) = img.dimensions();
    let scale = (target as f32 / w.min(h) as f32).max(1e-6);
    let nw = ((w as f32 * scale).round() as u32).max(target);
    let nh = ((h as f32 * scale).round() as u32).max(target);
    let resized = image::imageops::resize(img, nw, nh, FilterType::Triangle);
    let ox = (nw - target) / 2;
    let oy = (nh - target) / 2;
    image::imageops::crop_imm(&resized, ox, oy, target, target).to_image()
}

fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-8 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}