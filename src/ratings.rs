//! Steam's user review scores, fetched on background threads. Overall scores come in
//! batches for the whole library, so they can filter it. Recent ones cost a request per
//! game, so they're fetched only for games on screen.

use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const ITEMS_URL: &str = "https://api.steampowered.com/IStoreBrowseService/GetItems/v1/";
const HISTOGRAM_URL: &str = "https://store.steampowered.com/appreviewhistogram";
/// Steam gives no score below this many reviews, only the count.
const MIN_SCORED_REVIEWS: u64 = 10;
const WORKERS: usize = 4;
/// Steam rejects much longer URLs.
const OVERALL_BATCH: usize = 50;

#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub label: String,
    pub percent: u8,
    pub count: u64,
}

impl Summary {
    pub fn is_scored(&self) -> bool {
        self.count >= MIN_SCORED_REVIEWS
    }
}

/// What's known about one rating. A game without reviews is Known, with a count of 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Review<'a> {
    Loading,
    Unavailable,
    Known(&'a Summary),
}

impl Review<'_> {
    /// A minimum of 0 lets everything through. Above it, games known to have no score are
    /// left out, but a failed request mustn't empty the list, so unknown games stay.
    pub fn meets(self, minimum: u8) -> bool {
        match self {
            Review::Known(summary) => minimum == 0 || (summary.is_scored() && summary.percent >= minimum),
            Review::Loading | Review::Unavailable => true,
        }
    }
}

fn unscored_label(count: u64) -> String {
    match count {
        0 => "No user reviews".to_string(),
        1 => "1 user review".to_string(),
        _ => format!("{count} user reviews"),
    }
}

/// The store's wording for a score, which Steam only hands out for all-time reviews.
fn score_label(percent: u8, count: u64) -> String {
    let label = match percent {
        _ if count < MIN_SCORED_REVIEWS => return unscored_label(count),
        95.. if count >= 500 => "Overwhelmingly Positive",
        80.. if count >= 50 => "Very Positive",
        80.. => "Positive",
        70.. => "Mostly Positive",
        40.. => "Mixed",
        20.. => "Mostly Negative",
        _ if count >= 500 => "Overwhelmingly Negative",
        _ if count >= 50 => "Very Negative",
        _ => "Negative",
    };
    label.to_string()
}

/// All-time reviews in every language, the same figures as the store page's headline.
fn parse_overall(body: &str) -> Option<HashMap<u32, Summary>> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let items = value["response"]["store_items"].as_array()?;
    let parse_item = |item: &serde_json::Value| {
        let summary = &item["reviews"]["summary_filtered"];
        let count = summary["review_count"].as_u64().unwrap_or(0);
        let label = summary["review_score_label"].as_str().filter(|_| count >= MIN_SCORED_REVIEWS);
        let percent = summary["percent_positive"].as_u64().unwrap_or(0).min(100) as u8;
        Some((item["id"].as_u64()? as u32, Summary { label: label.map_or_else(|| unscored_label(count), str::to_string), percent, count }))
    };
    Some(items.iter().filter_map(parse_item).collect())
}

/// Reviews from the last 30 days, which Steam reports day by day.
fn parse_recent(body: &str) -> Option<Summary> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    if value["success"] != 1 {
        return None;
    }
    let days = value["results"]["recent"].as_array().map(Vec::as_slice).unwrap_or_default();
    let total = |key: &str| days.iter().filter_map(|day| day[key].as_u64()).sum::<u64>();
    let (up, down) = (total("recommendations_up"), total("recommendations_down"));
    let count = up + down;
    let percent = if count == 0 { 0 } else { (100.0 * up as f64 / count as f64).round() as u8 };
    Some(Summary { label: score_label(percent, count), percent, count })
}

fn read(request: ureq::RequestBuilder<ureq::typestate::WithoutBody>) -> Option<String> {
    let mut response = request.config().timeout_global(Some(Duration::from_secs(10))).build().call().ok()?;
    response.body_mut().read_to_string().ok()
}

fn fetch_overall(appids: &[u32]) -> Option<HashMap<u32, Summary>> {
    let ids: Vec<_> = appids.iter().map(|appid| serde_json::json!({ "appid": appid })).collect();
    // Scores are worldwide, but Steam needs a country and hides games locked out of it.
    let items = serde_json::json!({
        "ids": ids,
        "context": { "language": "english", "country_code": "US" },
        "data_request": { "include_reviews": true },
    });
    parse_overall(&read(ureq::get(ITEMS_URL).query("input_json", items.to_string()))?)
}

fn fetch_recent(appid: u32) -> Option<Summary> {
    parse_recent(&read(ureq::get(format!("{HISTOGRAM_URL}/{appid}")).query("l", "english").query("review_score_preference", "0"))?)
}

enum Request {
    Overall(Vec<u32>),
    Recent(u32),
}

enum Loaded {
    Overall(Vec<u32>, Option<HashMap<u32, Summary>>),
    Recent(u32, Option<Summary>),
}

fn load(request: Request) -> Loaded {
    match request {
        Request::Overall(appids) => {
            let summaries = fetch_overall(&appids);
            Loaded::Overall(appids, summaries)
        }
        Request::Recent(appid) => Loaded::Recent(appid, fetch_recent(appid)),
    }
}

fn review(ratings: &HashMap<u32, Option<Summary>>, appid: u32) -> Review<'_> {
    match ratings.get(&appid) {
        None => Review::Loading,
        Some(None) => Review::Unavailable,
        Some(Some(summary)) => Review::Known(summary),
    }
}

pub struct RatingCache {
    overall: HashMap<u32, Option<Summary>>,
    recent: HashMap<u32, Option<Summary>>,
    recent_requested: HashSet<u32>,
    /// Overall batches still on their way.
    pending: usize,
    requests: mpsc::Sender<Request>,
    loaded: mpsc::Receiver<Loaded>,
}

impl RatingCache {
    pub fn new(ctx: &egui::Context) -> Self {
        let (requests, request_rx) = mpsc::channel::<Request>();
        let (loaded_tx, loaded) = mpsc::channel();
        let request_rx = Arc::new(Mutex::new(request_rx));
        for _ in 0..WORKERS {
            let (request_rx, loaded_tx, ctx) = (request_rx.clone(), loaded_tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                loop {
                    let Ok(request) = request_rx.lock().unwrap().recv() else { return };
                    if loaded_tx.send(load(request)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }
        Self { overall: HashMap::new(), recent: HashMap::new(), recent_requested: HashSet::new(), pending: 0, requests, loaded }
    }

    /// Store everything the workers have finished. Call once per frame.
    /// Returns whether any overall rating arrived, which can change what a filter lets through.
    pub fn poll(&mut self) -> bool {
        let mut overall_changed = false;
        for done in self.loaded.try_iter() {
            match done {
                Loaded::Overall(appids, mut summaries) => {
                    self.pending -= 1;
                    overall_changed = true;
                    for appid in appids {
                        self.overall.insert(appid, summaries.as_mut().and_then(|s| s.remove(&appid)));
                    }
                }
                Loaded::Recent(appid, summary) => {
                    self.recent.insert(appid, summary);
                }
            }
        }
        overall_changed
    }

    /// Starts fetching overall ratings for the games that don't have one yet.
    pub fn request_overall(&mut self, appids: &[u32]) {
        let missing: Vec<u32> = appids.iter().copied().filter(|appid| !matches!(self.overall(*appid), Review::Known(_))).collect();
        for batch in missing.chunks(OVERALL_BATCH) {
            if self.requests.send(Request::Overall(batch.to_vec())).is_ok() {
                self.pending += 1;
            }
        }
    }

    /// Starts fetching the game's recent rating, once.
    pub fn request_recent(&mut self, appid: u32) {
        if self.recent_requested.insert(appid) {
            let _ = self.requests.send(Request::Recent(appid));
        }
    }

    pub fn overall_pending(&self) -> bool {
        self.pending > 0
    }

    pub fn overall(&self, appid: u32) -> Review<'_> {
        review(&self.overall, appid)
    }

    pub fn recent(&self, appid: u32) -> Review<'_> {
        review(&self.recent, appid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overall_reads_the_worldwide_summary() {
        let body = r#"{"response":{"store_items":[{"id":620,"reviews":{
            "summary_filtered":{"review_count":392557,"percent_positive":98,"review_score":9,"review_score_label":"Overwhelmingly Positive"},
            "summary_language_specific":{"review_count":174723,"percent_positive":97,"review_score":9,"review_score_label":"Very Positive"}}}]}}"#;
        let summaries = parse_overall(body).unwrap();
        assert_eq!(summaries[&620], Summary { label: "Overwhelmingly Positive".to_string(), percent: 98, count: 392557 });
        assert!(summaries[&620].is_scored());
    }

    #[test]
    fn overall_without_reviews_or_score_only_has_a_count() {
        let none = &parse_overall(r#"{"response":{"store_items":[{"id":1,"success":15,"visible":false}]}}"#).unwrap()[&1];
        assert_eq!((none.label.as_str(), none.count), ("No user reviews", 0));
        assert!(!none.is_scored());
        let few = r#"{"response":{"store_items":[{"id":2,"reviews":{"summary_filtered":{"review_count":4,"percent_positive":75,"review_score":0,"review_score_label":"4 user reviews"}}}]}}"#;
        assert_eq!(parse_overall(few).unwrap()[&2].label, "4 user reviews");
    }

    #[test]
    fn overall_garbage_is_not_mistaken_for_no_reviews() {
        assert_eq!(parse_overall("<html>"), None);
        assert_eq!(parse_overall(r#"{"response":{}}"#), None);
    }

    #[test]
    fn overall_reads_every_game_in_a_batch() {
        let body = r#"{"response":{"store_items":[
            {"id":1,"reviews":{"summary_filtered":{"review_count":20,"percent_positive":90,"review_score_label":"Positive"}}},
            {"id":2,"reviews":{"summary_filtered":{"review_count":30,"percent_positive":50,"review_score_label":"Mixed"}}}]}}"#;
        let summaries = parse_overall(body).unwrap();
        assert_eq!((summaries[&1].percent, summaries[&2].percent), (90, 50));
    }

    #[test]
    fn filter_drops_low_and_unscored_games_but_keeps_unknown_ones() {
        let summary = |percent, count| Summary { label: String::new(), percent, count };
        assert!(Review::Known(&summary(80, 10)).meets(80));
        assert!(!Review::Known(&summary(79, 10)).meets(80));
        assert!(!Review::Known(&summary(100, 9)).meets(80), "too few reviews have no score");
        assert!(Review::Known(&summary(0, 0)).meets(0), "no minimum lets unscored games through");
        assert!(Review::Unavailable.meets(95));
        assert!(Review::Loading.meets(95));
    }

    #[test]
    fn recent_adds_up_the_days() {
        let body = r#"{"success":1,"results":{"recent":[
            {"date":1,"recommendations_up":63,"recommendations_down":0},
            {"date":2,"recommendations_up":116,"recommendations_down":21}]}}"#;
        assert_eq!(parse_recent(body).unwrap(), Summary { label: "Very Positive".to_string(), percent: 90, count: 200 });
    }

    #[test]
    fn recent_without_reviews_is_empty_not_failed() {
        let summary = parse_recent(r#"{"success":1,"results":{"start_date":0,"end_date":0,"weeks":[],"recent":[]}}"#).unwrap();
        assert_eq!((summary.label.as_str(), summary.count), ("No user reviews", 0));
        assert_eq!(parse_recent(r#"{"success":1,"results":[]}"#).unwrap().count, 0);
        assert_eq!(parse_recent(r#"{"success":2}"#), None);
        assert_eq!(parse_recent("<html>"), None);
    }

    #[test]
    fn labels_follow_the_stores_thresholds() {
        for (percent, count, label) in [
            (100, 9, "9 user reviews"),
            (100, 1, "1 user review"),
            (95, 500, "Overwhelmingly Positive"),
            (95, 499, "Very Positive"),
            (94, 5000, "Very Positive"),
            (80, 50, "Very Positive"),
            (80, 49, "Positive"),
            (79, 72809, "Mostly Positive"),
            (70, 10, "Mostly Positive"),
            (69, 10, "Mixed"),
            (40, 10, "Mixed"),
            (39, 10, "Mostly Negative"),
            (20, 10, "Mostly Negative"),
            (19, 10, "Negative"),
            (19, 50, "Very Negative"),
            (19, 500, "Overwhelmingly Negative"),
        ] {
            assert_eq!(score_label(percent, count), label, "{percent}% of {count}");
        }
    }
}
