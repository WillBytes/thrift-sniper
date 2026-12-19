use crate::{
    colour::colour_similarity,
    phash::hamming_distance,
    store::WishlistItem,
};
use std::fmt;

const SOLD_WORDS: &[&str] = &["vendido", "vendida", "esgotado", "esgotada", "sold"];

#[derive(Debug, Clone)]
pub enum MatchReason {
    ExactHash { hamming: u32 },
    Visual { colour: f32, dino: f32 },
}

impl fmt::Display for MatchReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MatchReason::ExactHash { hamming } => write!(f, "exact hash {hamming}/64"),
            MatchReason::Visual { colour, dino } => {
                write!(f, "colour {colour:.2}, DINO {dino:.2}")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct DropMatch {
    pub item_id: String,
    pub label: String,
    pub reason: MatchReason,
}

pub fn is_sold_caption(caption: Option<&str>) -> bool {
    caption.is_some_and(|c| {
        let lower = c.to_lowercase();
        SOLD_WORDS.iter().any(|w| lower.contains(w))
    })
}

pub fn match_exact_hash(query_hash: u64, items: &[WishlistItem]) -> Option<DropMatch> {
    let mut best: Option<(u32, &WishlistItem)> = None;

    for item in items.iter().filter(|i| !i.claimed) {
        if let Some(min_dist) = item
            .references
            .iter()
            .map(|r| hamming_distance(query_hash, r.dhash))
            .min()
        {
            if min_dist <= item.max_hamming && best.is_none_or(|(d, _)| min_dist < d) {
                best = Some((min_dist, item));
            }
        }
    }

    best.map(|(hamming, item)| DropMatch {
        item_id: item.id.clone(),
        label: item.label.clone(),
        reason: MatchReason::ExactHash { hamming },
    })
}

pub fn match_visual(
    query_colour: &[f32],
    query_dino: &[f32],
    items: &[WishlistItem],
) -> Option<DropMatch> {
    let mut best: Option<(f32, f32, &WishlistItem)> = None;

    for item in items.iter().filter(|i| !i.claimed) {
        let best_ref = item
            .references
            .iter()
            .map(|r| (colour_similarity(query_colour, &r.colour_hist), dot(query_dino, &r.dino)))
            .max_by(|a, b| a.1.total_cmp(&b.1));

        if let Some((colour, dino)) = best_ref {
            if colour >= item.colour_threshold
                && dino >= item.dino_threshold
                && best.is_none_or(|(_, bd, _)| dino > bd)
            {
                best = Some((colour, dino, item));
            }
        }
    }

    best.map(|(colour, dino, item)| DropMatch {
        item_id: item.id.clone(),
        label: item.label.clone(),
        reason: MatchReason::Visual { colour, dino },
    })
}

/// Returns the closest unclaimed preview's scores (for Debug mode tuning).
pub fn closest_scores(
    query_hash: u64,
    query_colour: &[f32],
    query_dino: &[f32],
    items: &[WishlistItem],
) -> Option<(String, u32, f32, f32)> {
    let mut best: Option<(String, u32, f32, f32)> = None;

    for item in items.iter().filter(|i| !i.claimed) {
        for r in &item.references {
            let h = hamming_distance(query_hash, r.dhash);
            let c = colour_similarity(query_colour, &r.colour_hist);
            let d = dot(query_dino, &r.dino);
            if best.as_ref().is_none_or(|b| d > b.3) {
                best = Some((item.label.clone(), h, c, d));
            }
        }
    }

    best
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}