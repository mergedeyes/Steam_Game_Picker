//! Scoring and picking. Pure logic, no Steam or UI knowledge.

use crate::steam::{Game, GameOs, Platform};
use std::collections::BTreeSet;

pub const SECONDS_PER_DAY: f64 = 86400.0;
/// A game's recency score halves for every this many days it stays unplayed.
const RECENCY_HALF_LIFE_DAYS: f64 = 90.0;
/// Squaring the scores makes higher-ranked games noticeably more likely to be picked.
const PICK_SHARPNESS: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ranked {
    pub score: f32,
    /// Index into the library's games.
    pub game: usize,
}

/// Which systems to pick games for. With nothing set, every game is on offer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OsFilter {
    /// Linux compatibility kinds to keep. Never contains Platform::Unsupported.
    pub platforms: Vec<Platform>,
    pub windows: bool,
    pub macos: bool,
}

impl OsFilter {
    /// Asking for anything Linux related drops games Steam says don't run there, even ones
    /// that a ticked Windows or macOS would let in. Windows and macOS alone don't care.
    fn allows(&self, os: &GameOs) -> bool {
        if self.platforms.is_empty() && !self.windows && !self.macos {
            return true;
        }
        if !self.platforms.is_empty() && os.platform == Platform::Unsupported {
            return false;
        }
        self.platforms.contains(&os.platform) || (self.windows && os.windows) || (self.macos && os.macos)
    }
}

/// Indexes of the games that pass the filters. Days are whole days ago, as the UI shows
/// them, so skipping 3 days leaves out a game played 3.4 days ago. 0 skips nothing.
pub fn candidates(games: &[Game], skip_days: f64, installed_only: bool, os: &OsFilter, excluded: &BTreeSet<u32>, now: u64) -> Vec<usize> {
    let skipped = |game: &Game| {
        let whole_days_ago = (now.saturating_sub(game.last_played) as f64 / SECONDS_PER_DAY).floor();
        skip_days > 0.0 && whole_days_ago <= skip_days
    };
    (0..games.len())
        .filter(|&i| !skipped(&games[i]) && (!installed_only || games[i].installed) && !excluded.contains(&games[i].appid))
        .filter(|&i| os.allows(&games[i].os))
        .collect()
}

/// Indexes of every excluded game. The other filters don't apply, so none can get lost.
pub fn excluded_candidates(games: &[Game], excluded: &BTreeSet<u32>) -> Vec<usize> {
    (0..games.len()).filter(|&i| excluded.contains(&games[i].appid)).collect()
}

/// Weight a 0..1 value; a negative weight means "prefer the opposite end".
fn directed(value: f64, weight: f64) -> f64 {
    weight.abs() * if weight < 0.0 { 1.0 - value } else { value }
}

/// Rank games best first with scores in 0..1. With both weights at zero every game
/// scores the same and the order is shuffled, so the top of the list is a fair sample.
pub fn rank(games: &[Game], candidates: &[usize], playtime_weight: f64, recency_weight: f64, now: u64, rng: &mut fastrand::Rng) -> Vec<Ranked> {
    let total_weight = playtime_weight.abs() + recency_weight.abs();
    // Log scale, so one 3000 hour game doesn't flatten everything else to zero.
    let max_minutes = candidates.iter().map(|&i| games[i].minutes).max().unwrap_or(0);
    let max_log = ((max_minutes as f64).ln_1p()).max(f64::MIN_POSITIVE);

    let mut ranked: Vec<Ranked> = candidates
        .iter()
        .map(|&i| {
            let game = &games[i];
            let playtime = (game.minutes as f64).ln_1p() / max_log;
            let recency = if game.last_played == 0 {
                0.0
            } else {
                let days_ago = now.saturating_sub(game.last_played) as f64 / SECONDS_PER_DAY;
                0.5f64.powf(days_ago / RECENCY_HALF_LIFE_DAYS)
            };
            let combined = directed(playtime, playtime_weight) + directed(recency, recency_weight);
            let score = if total_weight > 0.0 { combined / total_weight } else { 0.0 };
            Ranked { score: score as f32, game: i }
        })
        .collect();

    if total_weight == 0.0 {
        rng.shuffle(&mut ranked);
    } else {
        ranked.sort_by(|a, b| {
            b.score.total_cmp(&a.score).then_with(|| games[a.game].name.to_lowercase().cmp(&games[b.game].name.to_lowercase()))
        });
    }
    ranked
}

/// Randomly pick an entry of `pool`, favouring higher scores. `pool` must not be empty.
pub fn pick(pool: &[Ranked], rng: &mut fastrand::Rng) -> Ranked {
    let weight = |r: &Ranked| (r.score as f64).powi(PICK_SHARPNESS) + 1e-9;
    let mut remaining = rng.f64() * pool.iter().map(weight).sum::<f64>();
    for entry in pool {
        remaining -= weight(entry);
        if remaining <= 0.0 {
            return *entry;
        }
    }
    pool[pool.len() - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn game(appid: u32, minutes: u64, days_ago: Option<f64>) -> Game {
        let last_played = days_ago.map_or(0, |d| NOW - (d * SECONDS_PER_DAY) as u64);
        Game { appid, name: format!("G{appid}"), minutes, last_played, installed: appid.is_multiple_of(2), os: GameOs { platform: Platform::Linux, ..GameOs::default() } }
    }

    fn order(games: &[Game], playtime: f64, recency: f64) -> Vec<u32> {
        let all: Vec<usize> = (0..games.len()).collect();
        rank(games, &all, playtime, recency, NOW, &mut fastrand::Rng::with_seed(1))
            .iter()
            .map(|r| games[r.game].appid)
            .collect()
    }

    #[test]
    fn recent_games_are_excluded_at_the_boundary() {
        let games = [game(1, 0, Some(2.9)), game(2, 0, Some(3.9)), game(3, 0, Some(4.1)), game(4, 0, None)];
        let none = BTreeSet::new();
        assert_eq!(candidates(&games, 3.0, false, &OsFilter::default(), &none, NOW), [2, 3]);
        assert_eq!(candidates(&games, 0.0, false, &OsFilter::default(), &none, NOW), [0, 1, 2, 3]);
    }

    #[test]
    fn installed_only_filters() {
        let games = [game(1, 0, None), game(2, 0, None)];
        assert_eq!(candidates(&games, 3.0, true, &OsFilter::default(), &BTreeSet::new(), NOW), [1]);
    }

    #[test]
    fn excluded_games_are_never_candidates() {
        let games = [game(1, 0, None), game(2, 0, None)];
        assert_eq!(candidates(&games, 3.0, false, &OsFilter::default(), &BTreeSet::from([1]), NOW), [1]);
    }

    #[test]
    fn platforms_filter_keeps_only_the_selected_ones() {
        let on = |appid, platform| Game { os: GameOs { platform, ..GameOs::default() }, ..game(appid, 0, None) };
        let games = [on(1, Platform::Linux), on(2, Platform::NoOsListed), on(3, Platform::Proton), on(4, Platform::Unsupported), on(5, Platform::Unrated)];
        let filter = |platforms: &[Platform]| {
            let os = OsFilter { platforms: platforms.to_vec(), ..OsFilter::default() };
            candidates(&games, 3.0, false, &os, &BTreeSet::new(), NOW)
        };
        assert_eq!(filter(&[]), [0, 1, 2, 3, 4], "no selection is no filter");
        assert_eq!(filter(&[Platform::Linux]), [0]);
        assert_eq!(filter(&[Platform::NoOsListed]), [1]);
        assert_eq!(filter(&[Platform::Linux, Platform::NoOsListed]), [0, 1]);
    }

    #[test]
    fn windows_and_macos_go_by_the_listed_systems() {
        let on = |appid, platform, windows, macos| Game { os: GameOs { platform, windows, macos }, ..game(appid, 0, None) };
        // Linux and macOS, Windows only and rated, anti-cheat on Windows, no OS at all.
        let games = [on(1, Platform::Linux, false, true), on(2, Platform::Proton, true, false), on(3, Platform::Unsupported, true, false), on(4, Platform::NoOsListed, false, false)];
        let filter = |platforms: &[Platform], windows, macos| candidates(&games, 3.0, false, &OsFilter { platforms: platforms.to_vec(), windows, macos }, &BTreeSet::new(), NOW);
        assert_eq!(filter(&[], true, false), [1, 2], "Windows alone keeps games unsupported on Linux");
        assert_eq!(filter(&[], false, true), [0]);
        assert_eq!(filter(&[], true, true), [0, 1, 2]);
        assert_eq!(filter(&[Platform::Linux], true, false), [0, 1], "asking for Linux too drops them");
        assert_eq!(filter(&[Platform::NoOsListed], true, false), [1, 3]);
    }

    #[test]
    fn excluded_view_ignores_the_other_filters() {
        let games = [game(1, 0, Some(1.0)), game(2, 0, None), game(3, 0, None)];
        assert_eq!(excluded_candidates(&games, &BTreeSet::from([1, 3, 99])), [0, 2]);
        assert!(excluded_candidates(&games, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn weights_decide_between_playtime_and_recency() {
        let games = [game(1, 6000, Some(1000.0)), game(2, 10, Some(5.0))];
        assert_eq!(order(&games, 1.0, 0.0), [1, 2]);
        assert_eq!(order(&games, 0.0, 1.0), [2, 1]);
    }

    #[test]
    fn negative_weights_flip_the_preference() {
        let games = [game(1, 6000, Some(5.0)), game(2, 10, Some(1000.0)), game(3, 0, None)];
        assert_eq!(order(&games, 0.0, -1.0)[0], 3);
        assert_eq!(order(&games, -1.0, 0.0)[0], 3);
        assert_eq!(order(&games[..2], 0.0, -1.0), [2, 1]);
    }

    #[test]
    fn scores_stay_between_zero_and_one() {
        let games = [game(1, 6000, Some(0.0)), game(2, 0, None)];
        for (p, r) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0), (0.0, 0.0)] {
            let all = [0, 1];
            for entry in rank(&games, &all, p, r, NOW, &mut fastrand::Rng::with_seed(1)) {
                assert!((0.0..=1.0).contains(&entry.score));
            }
        }
    }

    #[test]
    fn all_zero_playtime_does_not_divide_by_zero() {
        let games = [game(1, 0, None), game(2, 0, None)];
        let all = [0, 1];
        for entry in rank(&games, &all, 1.0, 0.0, NOW, &mut fastrand::Rng::with_seed(1)) {
            assert_eq!(entry.score, 0.0);
        }
    }

    #[test]
    fn zero_weights_shuffle_instead_of_sorting_by_name() {
        let games: Vec<Game> = (0..50).map(|i| game(i, 0, None)).collect();
        let sorted: Vec<u32> = (0..50).collect();
        assert_ne!(order(&games, 0.0, 0.0), sorted);
    }

    #[test]
    fn pick_favours_higher_scores() {
        let pool = [Ranked { score: 1.0, game: 0 }, Ranked { score: 0.5, game: 1 }];
        let mut rng = fastrand::Rng::with_seed(1);
        let best = (0..2000).filter(|_| pick(&pool, &mut rng).game == 0).count();
        assert!(best > 1400, "best was picked {best} times");
        assert!(best < 2000, "lower ranks must still be possible");
    }

    #[test]
    fn pick_handles_all_zero_scores() {
        let pool = [Ranked { score: 0.0, game: 0 }];
        assert_eq!(pick(&pool, &mut fastrand::Rng::new()).game, 0);
    }
}
