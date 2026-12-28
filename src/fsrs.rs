//! Pure functional FSRS-4.5 spaced-repetition scheduler over append-only review events.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};

/// Standard FSRS-4.5 default weights (19 parameters).
pub const DEFAULT_WEIGHTS: [f64; 19] = [
    0.40255, 1.18385, 3.173, 15.69105, // w[0..4]: initial stability (days)
    7.1949, 0.5345, 1.4604, 0.0046, // w[4..8]: difficulty initialization & update
    1.54575, 0.1192, 1.01925, // w[8..11]: recall stability gain
    1.9395, 0.11, 0.29605, 2.2698, // w[11..15]: lapse stability
    0.2315, 2.9898, // w[15..17]: hard penalty & easy bonus
    0.51655, 0.6621, // w[17..19]: short-term (same-day) stability
];

const FACTOR: f64 = 19.0 / 81.0;
const DECAY: f64 = -0.5;
const MIN_STABILITY: f64 = 0.1;
const MIN_DIFFICULTY: f64 = 1.0;
const MAX_DIFFICULTY: f64 = 10.0;
const SECONDS_PER_DAY: f64 = 86_400.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rating {
    Again,
    Hard,
    Good,
    Easy,
}

impl Rating {
    pub const ALL: [Rating; 4] = [Self::Again, Self::Hard, Self::Good, Self::Easy];

    pub fn grade(self) -> f64 {
        match self {
            Self::Again => 1.0,
            Self::Hard => 2.0,
            Self::Good => 3.0,
            Self::Easy => 4.0,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Again => 0,
            Self::Hard => 1,
            Self::Good => 2,
            Self::Easy => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Again => "Again",
            Self::Hard => "Hard",
            Self::Good => "Good",
            Self::Easy => "Easy",
        }
    }
}

impl fmt::Display for Rating {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for Rating {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "1" | "again" => Ok(Self::Again),
            "2" | "hard" => Ok(Self::Hard),
            "3" | "good" => Ok(Self::Good),
            "4" | "easy" => Ok(Self::Easy),
            other => Err(format!(
                "invalid rating '{other}' (expected again/1, hard/2, good/3, or easy/4)"
            )),
        }
    }
}

/// Append-only event stored in `data/reviews/<host>-YYYY-MM.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ReviewEvent {
    Review {
        card_id: String,
        ts: Timestamp,
        rating: Rating,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        host: String,
    },
    Undo {
        card_id: String,
        ts: Timestamp,
        target_ts: Timestamp,
        host: String,
    },
}

impl ReviewEvent {
    pub fn ts(&self) -> Timestamp {
        match self {
            Self::Review { ts, .. } | Self::Undo { ts, .. } => *ts,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryParams {
    pub stability: f64,
    pub difficulty: f64,
    pub due: Timestamp,
    pub last_review: Timestamp,
    pub reps: u32,
    pub lapses: u32,
}

/// Memory state for a single card, derived purely by folding `ReviewEvent`s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum CardStage {
    #[default]
    New,
    Learning(MemoryParams),
    Review(MemoryParams),
    Relearning(MemoryParams),
}

impl CardStage {
    pub fn params(&self) -> Option<&MemoryParams> {
        match self {
            Self::New => None,
            Self::Learning(p) | Self::Review(p) | Self::Relearning(p) => Some(p),
        }
    }

    pub fn is_due(&self, now: Timestamp) -> bool {
        match self {
            Self::New => true,
            Self::Learning(p) | Self::Review(p) | Self::Relearning(p) => p.due <= now,
        }
    }

    pub fn is_mastered(&self) -> bool {
        matches!(self, Self::Review(p) if p.stability >= 21.0)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Learning(_) => "learning",
            Self::Review(_) => "review",
            Self::Relearning(_) => "relearning",
        }
    }

    /// Due cards surface in order: relearning/learning, overdue review, then new.
    pub fn queue_rank(&self) -> u8 {
        match self {
            Self::Relearning(_) => 0,
            Self::Learning(_) => 1,
            Self::Review(_) => 2,
            Self::New => 3,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FsrsConfig {
    pub weights: [f64; 19],
    pub desired_retention: f64,
    pub max_interval_days: f64,
}

impl Default for FsrsConfig {
    fn default() -> Self {
        Self {
            weights: DEFAULT_WEIGHTS,
            desired_retention: 0.9,
            max_interval_days: 36_500.0,
        }
    }
}

fn add_secs(ts: Timestamp, secs: i64) -> Timestamp {
    ts.checked_add(SignedDuration::from_secs(secs))
        .unwrap_or(Timestamp::MAX)
}

/// Probability of recall after `elapsed_days` given `stability` (days).
pub fn retrievability(elapsed_days: f64, stability: f64) -> f64 {
    let t = elapsed_days.max(0.0);
    let s = stability.max(MIN_STABILITY);
    (1.0 + FACTOR * (t / s)).powf(DECAY)
}

fn next_interval_days(stability: f64, cfg: &FsrsConfig) -> i64 {
    let r = cfg.desired_retention.clamp(0.7, 0.99);
    let raw = (stability.max(MIN_STABILITY) / FACTOR) * (r.powf(1.0 / DECAY) - 1.0);
    raw.round().clamp(1.0, cfg.max_interval_days) as i64
}

fn initial_stability(rating: Rating, w: &[f64; 19]) -> f64 {
    w[rating.index()].max(MIN_STABILITY)
}

fn initial_difficulty(rating: Rating, w: &[f64; 19]) -> f64 {
    let g = rating.grade();
    (w[4] - (w[5] * (g - 1.0)).exp() + 1.0).clamp(MIN_DIFFICULTY, MAX_DIFFICULTY)
}

fn next_difficulty(d: f64, rating: Rating, w: &[f64; 19]) -> f64 {
    let g = rating.grade();
    let delta_d = -w[6] * (g - 3.0);
    let damped = d + delta_d * ((10.0 - d) / 9.0);
    let d0_easy = initial_difficulty(Rating::Easy, w);
    (w[7] * d0_easy + (1.0 - w[7]) * damped).clamp(MIN_DIFFICULTY, MAX_DIFFICULTY)
}

fn short_term_stability(s: f64, rating: Rating, w: &[f64; 19]) -> f64 {
    let g = rating.grade();
    (s * (w[17] * (g - 3.0 + w[18])).exp()).max(MIN_STABILITY)
}

fn next_recall_stability(d: f64, s: f64, r: f64, rating: Rating, w: &[f64; 19]) -> f64 {
    let hard_penalty = if rating == Rating::Hard { w[15] } else { 1.0 };
    let easy_bonus = if rating == Rating::Easy { w[16] } else { 1.0 };
    let gain = w[8].exp()
        * (11.0 - d)
        * s.powf(-w[9])
        * ((w[10] * (1.0 - r)).exp() - 1.0)
        * hard_penalty
        * easy_bonus;
    (s * (1.0 + gain)).max(MIN_STABILITY)
}

fn next_forget_stability(d: f64, s: f64, r: f64, w: &[f64; 19]) -> f64 {
    let next = w[11] * d.powf(-w[12]) * ((s + 1.0).powf(w[13]) - 1.0) * (w[14] * (1.0 - r)).exp();
    next.clamp(MIN_STABILITY, s.max(MIN_STABILITY))
}

/// Pure FSRS-4.5 transition from the current `CardStage` to the next stage.
pub fn step(stage: CardStage, rating: Rating, now: Timestamp, cfg: &FsrsConfig) -> CardStage {
    let w = &cfg.weights;
    match stage {
        CardStage::New => {
            let stability = initial_stability(rating, w);
            let difficulty = initial_difficulty(rating, w);
            let (due, learning) = match rating {
                Rating::Again => (add_secs(now, 10 * 60), true),
                Rating::Hard => (add_secs(now, 12 * 3600), true),
                Rating::Good => {
                    let days = next_interval_days(stability, cfg).max(1);
                    (add_secs(now, days * 86_400), false)
                }
                Rating::Easy => {
                    let good_s = initial_stability(Rating::Good, w);
                    let min_easy = next_interval_days(good_s, cfg) + 1;
                    let days = next_interval_days(stability, cfg).max(min_easy);
                    (add_secs(now, days * 86_400), false)
                }
            };
            let params = MemoryParams {
                stability,
                difficulty,
                due,
                last_review: now,
                reps: 1,
                lapses: 0,
            };
            if learning {
                CardStage::Learning(params)
            } else {
                CardStage::Review(params)
            }
        }
        CardStage::Learning(prev) | CardStage::Review(prev) | CardStage::Relearning(prev) => {
            let elapsed_secs = now.duration_since(prev.last_review).as_secs().max(0) as f64;
            let elapsed_days = elapsed_secs / SECONDS_PER_DAY;
            let difficulty = next_difficulty(prev.difficulty, rating, w);

            let stability = if elapsed_days < 1.0 {
                short_term_stability(prev.stability, rating, w)
            } else {
                let r = retrievability(elapsed_days, prev.stability);
                if rating == Rating::Again {
                    next_forget_stability(prev.difficulty, prev.stability, r, w)
                } else {
                    next_recall_stability(prev.difficulty, prev.stability, r, rating, w)
                }
            };

            if rating == Rating::Again {
                let lapses = if matches!(stage, CardStage::Review(_)) {
                    prev.lapses.saturating_add(1)
                } else {
                    prev.lapses
                };
                let params = MemoryParams {
                    stability,
                    difficulty,
                    due: add_secs(now, 10 * 60),
                    last_review: now,
                    reps: prev.reps.saturating_add(1),
                    lapses,
                };
                if matches!(stage, CardStage::Learning(_)) {
                    CardStage::Learning(params)
                } else {
                    CardStage::Relearning(params)
                }
            } else {
                let days = monotonic_review_days(prev, elapsed_days, rating, stability, cfg);
                let params = MemoryParams {
                    stability,
                    difficulty,
                    due: add_secs(now, days * 86_400),
                    last_review: now,
                    reps: prev.reps.saturating_add(1),
                    lapses: prev.lapses,
                };
                CardStage::Review(params)
            }
        }
    }
}

/// Ensures Hard <= Good <= Easy intervals stay monotonic even on small stability values.
fn monotonic_review_days(
    prev: MemoryParams,
    elapsed_days: f64,
    rating: Rating,
    stability: f64,
    cfg: &FsrsConfig,
) -> i64 {
    let w = &cfg.weights;
    let calc_s = |choice: Rating| -> f64 {
        if elapsed_days < 1.0 {
            short_term_stability(prev.stability, choice, w)
        } else {
            let r = retrievability(elapsed_days, prev.stability);
            next_recall_stability(prev.difficulty, prev.stability, r, choice, w)
        }
    };

    let hard_d = next_interval_days(calc_s(Rating::Hard), cfg).max(1);
    let good_d = next_interval_days(calc_s(Rating::Good), cfg).max(hard_d);
    let easy_d = next_interval_days(calc_s(Rating::Easy), cfg).max(good_d + 1);

    match rating {
        Rating::Hard => hard_d,
        Rating::Good => good_d,
        Rating::Easy => easy_d,
        Rating::Again => next_interval_days(stability, cfg).max(1),
    }
}

/// Preview the due duration for all four ratings without mutating anything.
pub fn preview_intervals(
    stage: CardStage,
    now: Timestamp,
    cfg: &FsrsConfig,
) -> [(Rating, SignedDuration); 4] {
    Rating::ALL.map(|rating| {
        let next = step(stage, rating, now, cfg);
        let due = next.params().map(|p| p.due).unwrap_or(now);
        let dur = due.duration_since(now);
        (
            rating,
            if dur.is_negative() {
                SignedDuration::ZERO
            } else {
                dur
            },
        )
    })
}

fn undone_set(events: &[ReviewEvent]) -> HashSet<(&str, Timestamp)> {
    events
        .iter()
        .filter_map(|ev| match ev {
            ReviewEvent::Undo {
                card_id, target_ts, ..
            } => Some((card_id.as_str(), *target_ts)),
            ReviewEvent::Review { .. } => None,
        })
        .collect()
}

/// Pure deterministic fold of all append-only review events into per-card states.
pub fn replay_events(events: &[ReviewEvent], cfg: &FsrsConfig) -> BTreeMap<String, CardStage> {
    let undone = undone_set(events);

    let mut active: Vec<(Timestamp, &str, usize, &str, Rating)> = events
        .iter()
        .enumerate()
        .filter_map(|(seq, ev)| match ev {
            ReviewEvent::Review {
                card_id,
                ts,
                rating,
                host,
                ..
            } if !undone.contains(&(card_id.as_str(), *ts)) => {
                Some((*ts, host.as_str(), seq, card_id.as_str(), *rating))
            }
            _ => None,
        })
        .collect();

    active.sort_by(|a, b| (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2)));

    let mut states: BTreeMap<String, CardStage> = BTreeMap::new();
    for (ts, _, _, card_id, rating) in active {
        let current = states.get(card_id).copied().unwrap_or(CardStage::New);
        let next = step(current, rating, ts, cfg);
        states.insert(card_id.to_owned(), next);
    }
    states
}

/// Returns the timestamp of the latest non-undone review for `card_id`, if any.
pub fn last_active_review_ts(events: &[ReviewEvent], card_id: &str) -> Option<Timestamp> {
    let undone = undone_set(events);
    events
        .iter()
        .enumerate()
        .filter_map(|(seq, ev)| match ev {
            ReviewEvent::Review {
                card_id: id,
                ts,
                host,
                ..
            } if id == card_id && !undone.contains(&(id.as_str(), *ts)) => {
                Some((*ts, host.as_str(), seq))
            }
            _ => None,
        })
        .max()
        .map(|(ts, _, _)| ts)
}

/// Count non-undone reviews of cards accepted by `in_scope` on local date `today`.
pub fn count_reviewed_on_day(
    events: &[ReviewEvent],
    today: Date,
    tz: &TimeZone,
    in_scope: impl Fn(&str) -> bool,
) -> usize {
    let undone = undone_set(events);
    events
        .iter()
        .filter(|ev| match ev {
            ReviewEvent::Review { card_id, ts, .. } => {
                ts.to_zoned_datetime(tz.clone()).date() == today
                    && in_scope(card_id)
                    && !undone.contains(&(card_id.as_str(), *ts))
            }
            ReviewEvent::Undo { .. } => false,
        })
        .count()
}

pub fn format_duration(dur: SignedDuration) -> String {
    let mins = (dur.as_secs().max(0)) / 60;
    if mins < 60 {
        format!("{mins}m")
    } else if mins < 60 * 24 {
        let hrs = (mins + 30) / 60;
        format!("{hrs}h")
    } else {
        let days = (mins + 720) / (60 * 24);
        if days < 30 {
            format!("{days}d")
        } else if days < 365 {
            format!("{:.1}mo", days as f64 / 30.0)
        } else {
            format!("{:.1}y", days as f64 / 365.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(secs: i64) -> Timestamp {
        Timestamp::from_second(1_766_200_000 + secs).expect("valid timestamp")
    }

    #[test]
    fn new_card_preview_is_strictly_monotonic() {
        let cfg = FsrsConfig::default();
        let previews = preview_intervals(CardStage::New, ts(0), &cfg);
        assert!(previews[0].1 < previews[1].1);
        assert!(previews[1].1 < previews[2].1);
        assert!(previews[2].1 < previews[3].1);
        assert_eq!(format_duration(previews[0].1), "10m");
        assert_eq!(format_duration(previews[1].1), "12h");
    }

    #[test]
    fn repeated_good_reviews_grow_stability_and_interval() {
        let cfg = FsrsConfig::default();
        let mut stage = CardStage::New;
        let mut now = ts(0);
        let mut last_stability = 0.0;

        for _ in 0..5 {
            stage = step(stage, Rating::Good, now, &cfg);
            let params = stage.params().expect("reviewed card has params");
            assert!(params.stability > last_stability);
            assert!(params.due > now);
            last_stability = params.stability;
            now = params.due;
        }
        assert!(stage.is_mastered());
    }

    #[test]
    fn again_on_new_card_is_not_a_lapse() {
        let cfg = FsrsConfig::default();
        let learning = step(CardStage::New, Rating::Again, ts(0), &cfg);
        assert_eq!(learning.params().unwrap().lapses, 0);
        let due = learning.params().unwrap().due;
        let again = step(learning, Rating::Again, due, &cfg);
        assert_eq!(again.params().unwrap().lapses, 0);
    }

    #[test]
    fn lapse_moves_review_card_to_relearning_and_increments_lapses() {
        let cfg = FsrsConfig::default();
        let t0 = ts(0);
        let after_good = step(CardStage::New, Rating::Good, t0, &cfg);
        let due = after_good.params().unwrap().due;
        let lapsed = step(after_good, Rating::Again, due, &cfg);

        match lapsed {
            CardStage::Relearning(p) => {
                assert_eq!(p.lapses, 1);
                assert_eq!(p.due.duration_since(due), SignedDuration::from_secs(600));
            }
            other => panic!("expected Relearning, got {other:?}"),
        }
    }

    #[test]
    fn replay_is_order_independent_and_respects_undo() {
        let cfg = FsrsConfig::default();
        let e1 = ReviewEvent::Review {
            card_id: "c-aaaa".into(),
            ts: ts(0),
            rating: Rating::Good,
            elapsed_ms: Some(3200),
            host: "amarna".into(),
        };
        let e2 = ReviewEvent::Review {
            card_id: "c-aaaa".into(),
            ts: ts(86_400 * 4),
            rating: Rating::Easy,
            elapsed_ms: Some(2100),
            host: "hyperion".into(),
        };
        let undo_e2 = ReviewEvent::Undo {
            card_id: "c-aaaa".into(),
            ts: ts(86_400 * 4 + 5),
            target_ts: ts(86_400 * 4),
            host: "hyperion".into(),
        };

        let forward = replay_events(&[e1.clone(), e2.clone()], &cfg);
        let shuffled = replay_events(&[e2.clone(), e1.clone()], &cfg);
        assert_eq!(forward, shuffled);

        let with_undo = replay_events(&[e1.clone(), e2, undo_e2], &cfg);
        let only_e1 = replay_events(&[e1], &cfg);
        assert_eq!(with_undo, only_e1);
        assert_eq!(
            last_active_review_ts(&[only_e1_event()], "c-aaaa"),
            Some(ts(0))
        );
    }

    fn only_e1_event() -> ReviewEvent {
        ReviewEvent::Review {
            card_id: "c-aaaa".into(),
            ts: ts(0),
            rating: Rating::Good,
            elapsed_ms: None,
            host: "amarna".into(),
        }
    }
}
