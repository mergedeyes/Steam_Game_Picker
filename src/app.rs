//! The window: one game front and centre, its colours taking over the UI.

use crate::art::{ArtCache, Kind};
use crate::rank::{self, OsFilter, Ranked};
use crate::ratings::{RatingCache, Review, Summary};
use crate::steam::{self, Game, Library, Platform};
use eframe::egui::{
    self, Align, Button, Color32, CornerRadius, Frame, FontData, FontDefinitions, FontFamily, FontId, Key, Layout, Margin,
    Panel, Rect, RichText, Sense, Stroke, TextFormat, UiBuilder, Vec2, epaint::Mesh, epaint::Shadow, pos2, text::LayoutJob, vec2,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

const INK: Color32 = Color32::from_rgb(0x13, 0x14, 0x1C);
const PAPER: Color32 = Color32::from_rgb(0xEC, 0xEA, 0xF4);
const MUTED: Color32 = Color32::from_rgb(0xA3, 0xA5, 0xB8);
const WARNING: Color32 = Color32::from_rgb(0xF2, 0xB8, 0x4B);
const REVIEWS_POSITIVE: Color32 = Color32::from_rgb(0x66, 0xC0, 0xF4);
const REVIEWS_MIXED: Color32 = Color32::from_rgb(0xD1, 0xB4, 0x7C);
const REVIEWS_NEGATIVE: Color32 = Color32::from_rgb(0xE8, 0x79, 0x5A);
/// Accent for games whose cover has no usable colour.
const FALLBACK_ACCENT: Color32 = Color32::from_rgb(0xB9, 0xBC, 0xD6);

const SPIN_SECONDS: f64 = 1.0;
const SPIN_COVERS: usize = 9;
const FADE_SECONDS: f64 = 0.3;
const MAX_PRELOADED_COVERS: usize = 50;
const SETTINGS_KEY: &str = "settings";
const API_KEY_URL: &str = "https://steamcommunity.com/dev/apikey";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    playtime_weight: f32,
    recency_weight: f32,
    skip_days: f32,
    /// Lowest overall percentage of positive reviews to pick from. 0 is no minimum.
    min_rating: u8,
    /// Which games to pick from. With none ticked, every game is on offer.
    os_linux: bool,
    os_proton: bool,
    os_unrated: bool,
    os_no_os_listed: bool,
    os_windows: bool,
    os_macos: bool,
    top: usize,
    installed_only: bool,
    animate: bool,
    /// Games the user never wants picked.
    excluded: BTreeSet<u32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { playtime_weight: 0.6, recency_weight: 0.4, skip_days: 3.0, min_rating: 0, os_linux: false, os_proton: false, os_unrated: false, os_no_os_listed: false, os_windows: false, os_macos: false, top: 20, installed_only: false, animate: true, excluded: BTreeSet::new() }
    }
}

impl Settings {
    fn os_filter(&self) -> OsFilter {
        let platforms = [
            (self.os_linux, Platform::Linux),
            (self.os_proton, Platform::Proton),
            (self.os_unrated, Platform::Unrated),
            (self.os_no_os_listed, Platform::NoOsListed),
        ]
        .into_iter()
        .filter_map(|(ticked, platform)| ticked.then_some(platform))
        .collect();
        OsFilter { platforms, windows: self.os_windows, macos: self.os_macos }
    }
}

struct Preset {
    name: &'static str,
    caption: &'static str,
    playtime_weight: f32,
    recency_weight: f32,
    installed_only: bool,
}

const PRESETS: [Preset; 3] = [
    Preset {
        name: "Current",
        caption: "Games you've put hours into and played lately.",
        playtime_weight: 0.6,
        recency_weight: 0.4,
        installed_only: false,
    },
    Preset {
        name: "Forgotten",
        caption: "Games you loved but haven't touched in a long time.",
        playtime_weight: 0.6,
        recency_weight: -0.4,
        installed_only: false,
    },
    Preset {
        name: "Backlog",
        caption: "Installed games you've barely started.",
        playtime_weight: -0.7,
        recency_weight: -0.3,
        installed_only: true,
    },
];

impl Preset {
    fn matches(&self, s: &Settings) -> bool {
        self.playtime_weight == s.playtime_weight && self.recency_weight == s.recency_weight && self.installed_only == s.installed_only
    }
}

enum Load {
    Loading,
    Failed(String),
    Ready,
}

struct Spin {
    started: f64,
    /// Covers passing through the slot, ending on the pick.
    strip: Vec<u32>,
}

enum Action {
    Reroll,
    Play,
    OpenInLibrary,
    Select(u32),
    Exclude(u32),
    UndoExclude(u32),
    Include(u32),
    ToggleExcludedView,
    SaveApiKey,
    Retry,
}

pub struct App {
    settings: Settings,
    steam_dir_override: Option<PathBuf>,
    load: Load,
    library_rx: Option<mpsc::Receiver<Result<Library, String>>>,
    games: Vec<Game>,
    warning: Option<String>,
    art: Option<ArtCache>,
    ratings: RatingCache,
    ranked: Vec<Ranked>,
    in_running: usize,
    ranked_for: Option<Settings>,
    /// Whether the list and picks cover only the excluded games.
    show_excluded: bool,
    /// The game just excluded, while its Undo is on offer.
    undo_exclude: Option<u32>,
    save_now: bool,
    /// Games rerolled away from this session.
    rejected: HashSet<u32>,
    /// The chosen game. During a spin it isn't shown yet; `shown` is.
    pick: Option<u32>,
    shown: Option<u32>,
    landed_at: f64,
    spin: Option<Spin>,
    pick_after_load: bool,
    accent: Color32,
    status: Option<(String, bool)>,
    launch_rx: mpsc::Receiver<String>,
    launch_tx: mpsc::Sender<String>,
    api_key_input: String,
    rng: fastrand::Rng,
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn api_key_path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("steam-game-picker/api_key"))
}

fn read_api_key() -> Option<String> {
    std::env::var("STEAM_API_KEY")
        .ok()
        .or_else(|| std::fs::read_to_string(api_key_path()?).ok())
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

/// Save the key readable only by this user. An empty key removes the file.
fn write_api_key(key: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    let path = api_key_path().ok_or_else(|| std::io::Error::other("no config directory"))?;
    if key.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&path)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(key.as_bytes())
}

fn start_loading(ctx: &egui::Context, steam_dir: Option<PathBuf>) -> mpsc::Receiver<Result<Library, String>> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(steam::load_library(steam_dir.as_deref(), read_api_key().as_deref()));
        ctx.request_repaint();
    });
    rx
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, bytes: &'static [u8]| {
        fonts.font_data.insert(name.to_string(), Arc::new(FontData::from_static(bytes)));
    };
    add("fira", include_bytes!("../assets/fonts/FiraSans-Regular.ttf"));
    add("fira-condensed", include_bytes!("../assets/fonts/FiraSansCondensed-SemiBold.ttf"));
    let fallback = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    fonts.families.get_mut(&FontFamily::Proportional).unwrap().insert(0, "fira".to_string());
    let mut display = vec!["fira-condensed".to_string()];
    display.extend(fallback);
    fonts.families.insert(display_family(), display);
    ctx.set_fonts(fonts);
}

fn display_family() -> FontFamily {
    FontFamily::Name("display".into())
}

fn display(size: f32) -> FontId {
    FontId::new(size, display_family())
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let channel = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(channel(a.r(), b.r()), channel(a.g(), b.g()), channel(a.b(), b.b()))
}

fn text_on(fill: Color32) -> Color32 {
    let luma = 0.299 * fill.r() as f32 + 0.587 * fill.g() as f32 + 0.114 * fill.b() as f32;
    if luma > 130.0 { INK } else { PAPER }
}

fn alpha(color: Color32, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), (a.clamp(0.0, 1.0) * 255.0) as u8)
}

/// The part of a texture that covers `target` without distorting it.
fn cover_uv(texture: Vec2, target: Vec2) -> Rect {
    let texture_aspect = texture.x / texture.y.max(1.0);
    let target_aspect = target.x / target.y.max(1.0);
    if texture_aspect > target_aspect {
        let w = target_aspect / texture_aspect;
        Rect::from_min_max(pos2(0.5 - w / 2.0, 0.0), pos2(0.5 + w / 2.0, 1.0))
    } else {
        let h = texture_aspect / target_aspect;
        Rect::from_min_max(pos2(0.0, 0.5 - h / 2.0), pos2(1.0, 0.5 + h / 2.0))
    }
}

/// The largest rect of the texture's shape inside `area`, against its bottom-left corner.
fn contain_bottom_left(texture: Vec2, area: Rect) -> Rect {
    let scale = (area.width() / texture.x.max(1.0)).min(area.height() / texture.y.max(1.0));
    let size = texture * scale;
    Rect::from_min_size(pos2(area.left(), area.bottom() - size.y), size)
}

fn gradient(painter: &egui::Painter, rect: Rect, top_left: Color32, top_right: Color32, bottom_right: Color32, bottom_left: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top_left);
    mesh.colored_vertex(rect.right_top(), top_right);
    mesh.colored_vertex(rect.right_bottom(), bottom_right);
    mesh.colored_vertex(rect.left_bottom(), bottom_left);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(mesh);
}

fn format_last_played(game: &Game, now: u64) -> String {
    if game.last_played == 0 {
        return "Never played".to_string();
    }
    let days = now.saturating_sub(game.last_played) / 86400;
    let ago = match days {
        0 => "today".to_string(),
        1 => "yesterday".to_string(),
        2..=59 => format!("{days} days ago"),
        60..=729 => format!("{} months ago", days / 30),
        _ => format!("{} years ago", days / 365),
    };
    format!("Last played {ago}")
}

fn short_last_played(game: &Game, now: u64) -> String {
    if game.last_played == 0 {
        return "never".to_string();
    }
    match now.saturating_sub(game.last_played) / 86400 {
        days @ 0..=59 => format!("{days}d ago"),
        days @ 60..=729 => format!("{}mo ago", days / 30),
        days => format!("{}y ago", days / 365),
    }
}

fn format_hours(minutes: u64) -> String {
    match minutes {
        0 => "No playtime recorded".to_string(),
        1..=59 => format!("{minutes} minutes played"),
        _ => format!("{:.1} hours played", minutes as f64 / 60.0),
    }
}

fn group_digits(number: u64) -> String {
    let digits = number.to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// The same colours for the same verdicts as the store, lightened to read on a dark window.
fn review_color(summary: &Summary) -> Color32 {
    match summary.percent {
        _ if !summary.is_scored() => MUTED,
        70.. => REVIEWS_POSITIVE,
        40.. => REVIEWS_MIXED,
        _ => REVIEWS_NEGATIVE,
    }
}

fn review_numbers(summary: &Summary) -> Option<String> {
    summary.is_scored().then(|| format!("{}% of {}", summary.percent, group_digits(summary.count)))
}

fn review_line(review: Review) -> String {
    match review {
        Review::Known(summary) => match review_numbers(summary) {
            Some(numbers) => format!("{}, {numbers}", summary.label),
            None => summary.label.clone(),
        },
        Review::Unavailable => "Unavailable".to_string(),
        Review::Loading => "Loading".to_string(),
    }
}

/// One line cut off to fit `rect`. Painted, since a truncated label adds its own tooltip.
fn paint_line(ui: &egui::Ui, rect: Rect, text: &str, font: FontId, color: Color32) {
    let mut job = LayoutJob::single_section(text.to_string(), TextFormat::simple(font, color));
    job.wrap.max_width = rect.width();
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(rect.left_top(), galley, color);
}

fn slider_caption(weight: f32, more: &'static str, less: &'static str) -> &'static str {
    if weight > 0.0 {
        more
    } else if weight < 0.0 {
        less
    } else {
        "Ignored"
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, steam_dir_override: Option<PathBuf>) -> Self {
        setup_fonts(&cc.egui_ctx);
        let settings: Settings = cc.storage.and_then(|s| eframe::get_value(s, SETTINGS_KEY)).unwrap_or_default();
        let (launch_tx, launch_rx) = mpsc::channel();
        Self {
            settings,
            library_rx: Some(start_loading(&cc.egui_ctx, steam_dir_override.clone())),
            steam_dir_override,
            load: Load::Loading,
            games: Vec::new(),
            warning: None,
            art: None,
            ratings: RatingCache::new(&cc.egui_ctx),
            ranked: Vec::new(),
            in_running: 0,
            ranked_for: None,
            show_excluded: false,
            undo_exclude: None,
            save_now: false,
            rejected: HashSet::new(),
            pick: None,
            shown: None,
            landed_at: 0.0,
            spin: None,
            pick_after_load: true,
            accent: FALLBACK_ACCENT,
            status: None,
            launch_rx,
            launch_tx,
            api_key_input: api_key_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default().trim().to_string(),
            rng: fastrand::Rng::new(),
        }
    }

    fn game(&self, appid: u32) -> Option<&Game> {
        self.games.iter().find(|g| g.appid == appid)
    }

    /// The ranked games on offer, as shown in the list: the top N, or every excluded game.
    fn pool(&self) -> &[Ranked] {
        let limit = if self.show_excluded { self.ranked.len() } else { self.settings.top };
        &self.ranked[..self.ranked.len().min(limit)]
    }

    fn rerank(&mut self, now: f64, animate_new_pick: bool) {
        let s = &self.settings;
        let unix_now = now_secs();
        let candidates = if self.show_excluded {
            rank::excluded_candidates(&self.games, &s.excluded)
        } else {
            let mut candidates = rank::candidates(&self.games, s.skip_days as f64, s.installed_only, &s.os_filter(), &s.excluded, unix_now);
            candidates.retain(|&i| self.ratings.overall(self.games[i].appid).meets(s.min_rating));
            candidates
        };
        self.in_running = candidates.len();
        self.ranked = rank::rank(&self.games, &candidates, s.playtime_weight as f64, s.recency_weight as f64, unix_now, &mut self.rng);
        self.ranked_for = Some(self.settings.clone());

        let pick_still_offered = self.pick.is_some_and(|appid| self.pool().iter().any(|r| self.games[r.game].appid == appid));
        if !pick_still_offered {
            self.spin = None;
            self.choose(now, animate_new_pick);
        }
    }

    /// Pick from the pool, skipping games already rerolled away.
    fn choose(&mut self, now: f64, animate: bool) {
        let mut open: Vec<Ranked> = self.pool().iter().filter(|r| !self.rejected.contains(&self.games[r.game].appid)).copied().collect();
        if open.is_empty() {
            // Everything was rerolled away, so start over, except for the game just rejected.
            self.rejected.retain(|appid| Some(*appid) == self.pick);
            open = self.pool().iter().filter(|r| !self.rejected.contains(&self.games[r.game].appid)).copied().collect();
        }
        if open.is_empty() {
            open = self.pool().to_vec();
        }
        if open.is_empty() {
            self.pick = None;
            self.shown = None;
            return;
        }
        let target = self.games[rank::pick(&open, &mut self.rng).game].appid;
        self.pick = Some(target);
        self.status = None;
        self.undo_exclude = None;

        let others: Vec<u32> = self.pool().iter().map(|r| self.games[r.game].appid).filter(|&id| id != target).collect();
        if animate && self.settings.animate && !others.is_empty() {
            let mut strip: Vec<u32> = (0..SPIN_COVERS).map(|_| others[self.rng.usize(..others.len())]).collect();
            strip.insert(0, self.shown.unwrap_or(strip[0]));
            strip.push(target);
            self.spin = Some(Spin { started: now, strip });
        } else {
            self.land(target, now);
        }
    }

    fn land(&mut self, appid: u32, now: f64) {
        self.spin = None;
        self.shown = Some(appid);
        self.landed_at = now;
        if let Some(art) = &mut self.art {
            art.retain_hero(appid);
        }
    }

    fn launch(&mut self, url: String, message: String) {
        self.status = Some((message, false));
        let tx = self.launch_tx.clone();
        std::thread::spawn(move || {
            let opened = ["xdg-open", "steam"]
                .iter()
                .any(|opener| std::process::Command::new(opener).arg(&url).status().is_ok_and(|s| s.success()));
            if !opened {
                let _ = tx.send(format!("Steam didn't open. Make sure it's installed, then try {url} in a browser."));
            }
        });
    }

    fn apply(&mut self, action: Action, ctx: &egui::Context, now: f64) {
        match action {
            Action::Reroll => {
                // Mid-spin, the pending pick hasn't been seen, so it wasn't rejected.
                if self.spin.is_none()
                    && let Some(appid) = self.pick
                {
                    self.rejected.insert(appid);
                }
                self.choose(now, true);
            }
            Action::Play => {
                if self.spin.is_none()
                    && let Some(game) = self.shown.and_then(|appid| self.game(appid))
                {
                    let (url, message) = if game.installed {
                        (format!("steam://rungameid/{}", game.appid), format!("Starting {} in Steam", game.name))
                    } else {
                        (format!("steam://install/{}", game.appid), format!("Opening the install dialog for {} in Steam", game.name))
                    };
                    self.launch(url, message);
                }
            }
            Action::OpenInLibrary => {
                if let Some(game) = self.shown.and_then(|appid| self.game(appid)) {
                    let (url, message) = (format!("steam://nav/games/details/{}", game.appid), format!("Opening {} in your library", game.name));
                    self.launch(url, message);
                }
            }
            Action::Select(appid) => {
                self.rejected.remove(&appid);
                self.pick = Some(appid);
                self.status = None;
                self.undo_exclude = None;
                self.land(appid, now);
            }
            Action::Exclude(appid) => {
                self.settings.excluded.insert(appid);
                self.save_now = true;
                self.rerank(now, true);
                let name = self.game(appid).map_or(String::new(), |g| g.name.clone());
                self.status = Some((format!("Excluded {name}"), false));
                self.undo_exclude = Some(appid);
            }
            Action::UndoExclude(appid) => {
                self.settings.excluded.remove(&appid);
                self.save_now = true;
                self.pick = Some(appid);
                self.rerank(now, false);
                self.status = None;
                self.undo_exclude = None;
                self.land(appid, now);
            }
            Action::Include(appid) => {
                self.settings.excluded.remove(&appid);
                self.rejected.remove(&appid);
                self.save_now = true;
                self.rerank(now, true);
                let name = self.game(appid).map_or(String::new(), |g| g.name.clone());
                self.status = Some((format!("Included {name} again"), false));
            }
            Action::ToggleExcludedView => {
                self.show_excluded = !self.show_excluded;
                self.ranked_for = None;
            }
            Action::SaveApiKey => match write_api_key(self.api_key_input.trim()) {
                Ok(()) => {
                    self.library_rx = Some(start_loading(ctx, self.steam_dir_override.clone()));
                    self.status = Some(("Reloading your library".to_string(), false));
                }
                Err(e) => self.status = Some((format!("Couldn't save the key: {e}"), true)),
            },
            Action::Retry => {
                self.library_rx = Some(start_loading(ctx, self.steam_dir_override.clone()));
                self.load = Load::Loading;
            }
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context, now: f64) {
        if let Some(result) = self.library_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.library_rx = None;
            match result {
                Ok(library) => {
                    if self.art.is_none() {
                        self.art = Some(ArtCache::new(ctx, &library.steam_dir));
                    }
                    self.games = library.games;
                    let appids: Vec<u32> = self.games.iter().map(|g| g.appid).collect();
                    self.ratings.request_overall(&appids);
                    self.warning = library.warning;
                    self.load = Load::Ready;
                    self.ranked_for = None;
                    if matches!(self.status, Some((ref message, _)) if message == "Reloading your library") {
                        self.status = None;
                    }
                }
                Err(message) => self.load = Load::Failed(message),
            }
        }
        for message in self.launch_rx.try_iter() {
            self.status = Some((message, true));
        }
        if let Some(art) = &mut self.art {
            art.poll(ctx);
        }
        if self.ratings.poll() && self.settings.min_rating > 0 {
            self.ranked_for = None;
        }
        // Filtering on half-loaded ratings would show picks that are about to be filtered out.
        let ratings_settling = self.settings.min_rating > 0 && self.ratings.overall_pending();
        if matches!(self.load, Load::Ready) && !ratings_settling && self.ranked_for.as_ref() != Some(&self.settings) {
            self.rerank(now, false);
            self.preload_covers();
            if self.pick_after_load && self.pick.is_some() {
                // Open on the reel, once the covers it needs have had a moment to load.
                self.pick_after_load = false;
                self.choose(now, true);
            }
        }
        if let Some(spin) = &self.spin
            && now - spin.started >= SPIN_SECONDS
        {
            let target = *spin.strip.last().unwrap();
            self.land(target, now);
        }
    }

    /// The reel shows any cover in the pool, so have them ready before it spins.
    fn preload_covers(&mut self) {
        let appids: Vec<u32> = self.pool().iter().take(MAX_PRELOADED_COVERS).map(|r| self.games[r.game].appid).collect();
        if let Some(art) = &mut self.art {
            for appid in appids {
                art.get(appid, Kind::Cover);
            }
        }
    }

    fn update_accent(&mut self, ctx: &egui::Context) {
        let target = self
            .shown
            .and_then(|appid| self.art.as_ref().and_then(|art| art.accent(appid)))
            .unwrap_or(FALLBACK_ACCENT);
        if target != self.accent {
            let dt = ctx.input(|i| i.stable_dt).min(0.1);
            let next = mix(self.accent, target, 1.0 - (-dt * 7.0).exp());
            self.accent = if next == self.accent { target } else { next };
            ctx.request_repaint();
        }
    }

    fn apply_style(&self, ctx: &egui::Context) {
        let accent = self.accent;
        let mut visuals = egui::Visuals::dark();
        let surface = mix(INK, accent, 0.16);
        visuals.override_text_color = Some(PAPER);
        visuals.panel_fill = mix(INK, accent, 0.07);
        visuals.selection.bg_fill = accent;
        visuals.selection.stroke = Stroke::new(2.0, accent);
        visuals.hyperlink_color = accent;
        visuals.slider_trailing_fill = true;
        visuals.extreme_bg_color = mix(INK, accent, 0.14);
        for widget in [&mut visuals.widgets.inactive, &mut visuals.widgets.noninteractive] {
            widget.bg_fill = surface;
            widget.weak_bg_fill = surface;
        }
        visuals.widgets.inactive.bg_stroke = Stroke::NONE;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, mix(INK, accent, 0.2));
        visuals.widgets.hovered.bg_fill = mix(INK, accent, 0.3);
        visuals.widgets.hovered.weak_bg_fill = mix(INK, accent, 0.3);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);
        visuals.widgets.active.bg_fill = mix(INK, accent, 0.4);
        visuals.widgets.active.weak_bg_fill = mix(INK, accent, 0.4);
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, accent);
        ctx.set_visuals(visuals);
    }

    fn side_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, unix_now: u64) {
        let frame = Frame::new().fill(ui.visuals().panel_fill).inner_margin(Margin::same(16));
        Panel::right("ranking").exact_size(360.0).resizable(false).show_separator_line(false).frame(frame).show(ui, |ui| {
            if !self.show_excluded {
                self.preset_section(ui);
            }

            if !self.show_excluded {
                Panel::bottom("tune").frame(Frame::NONE.inner_margin(Margin { top: 10, ..Margin::ZERO })).show_separator_line(false).show(ui, |ui| {
                    self.tune_section(ui, actions);
                });
            }

            let excluded_count = self.games.iter().filter(|g| self.settings.excluded.contains(&g.appid)).count();
            let (heading, toggle) = if self.show_excluded {
                (format!("Excluded games: {excluded_count}"), "Back to all games".to_string())
            } else {
                (format!("Top {} of {}", self.pool().len(), self.in_running), format!("Excluded ({excluded_count})"))
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(heading).font(display(19.0)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::new(RichText::new(toggle).size(13.0)).corner_radius(6)).clicked() {
                        actions.push(Action::ToggleExcludedView);
                    }
                });
            });
            ui.add_space(6.0);
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let rows: Vec<(usize, u32)> = self.pool().iter().enumerate().map(|(i, r)| (i, self.games[r.game].appid)).collect();
                for (position, appid) in rows {
                    if self.row(ui, position, appid, unix_now).clicked() {
                        actions.push(Action::Select(appid));
                    }
                }
            });
        });
    }

    fn preset_section(&mut self, ui: &mut egui::Ui) {
        let accent = self.accent;
        let gap = 6.0;
        let chip_width = (ui.available_width() - 2.0 * gap) / 3.0;
        ui.spacing_mut().item_spacing.x = gap;
        ui.horizontal(|ui| {
            for preset in &PRESETS {
                let active = preset.matches(&self.settings);
                let (fill, text) = if active { (accent, text_on(accent)) } else { (ui.visuals().widgets.inactive.bg_fill, PAPER) };
                let button = Button::new(RichText::new(preset.name).font(display(16.0)).color(text))
                    .fill(fill)
                    .min_size(vec2(chip_width, 34.0))
                    .corner_radius(6);
                if ui.add(button).clicked() {
                    self.settings.playtime_weight = preset.playtime_weight;
                    self.settings.recency_weight = preset.recency_weight;
                    self.settings.installed_only = preset.installed_only;
                }
            }
        });
        ui.add_space(8.0);
        let caption = PRESETS.iter().find(|p| p.matches(&self.settings)).map_or("Your own ranking.", |p| p.caption);
        ui.label(RichText::new(caption).size(13.0).color(MUTED));
        ui.add_space(14.0);
    }

    fn row(&mut self, ui: &mut egui::Ui, position: usize, appid: u32, now: u64) -> egui::Response {
        const THUMB: Vec2 = vec2(96.0, 45.0);
        let width = ui.available_width() - 10.0;
        let (rect, response) = ui.allocate_exact_size(vec2(width, 54.0), Sense::click());
        let selected = self.pick == Some(appid);
        // The excluded list can be long, so ask Steam only about rows that are on screen.
        if ui.is_rect_visible(rect) {
            self.ratings.request_recent(appid);
        }
        let (overall, recent) = (self.ratings.overall(appid), self.ratings.recent(appid));
        let rejected = self.rejected.contains(&appid);
        let accent = self.accent;
        let fill = match (selected, response.hovered()) {
            (true, _) => alpha(accent, 0.2),
            (false, true) => alpha(accent, 0.1),
            _ => Color32::TRANSPARENT,
        };
        let dim = if rejected { 0.45 } else { 1.0 };
        ui.painter().rect_filled(rect, 6, fill);
        if selected {
            let bar = Rect::from_min_size(rect.left_top(), vec2(3.0, rect.height()));
            ui.painter().rect_filled(bar, CornerRadius::same(1), accent);
        }
        if response.has_focus() {
            ui.painter().rect_stroke(rect, 6, Stroke::new(2.0, accent), egui::StrokeKind::Inside);
        }

        let number_rect = Rect::from_min_size(rect.left_top() + vec2(8.0, 0.0), vec2(20.0, rect.height()));
        ui.painter().text(number_rect.center(), egui::Align2::CENTER_CENTER, (position + 1).to_string(), FontId::proportional(12.0), alpha(MUTED, dim));

        let thumb_rect = Rect::from_min_size(pos2(number_rect.right() + 4.0, rect.center().y - THUMB.y / 2.0), THUMB);
        let thumb = self.art.as_mut().and_then(|art| art.get(appid, Kind::Thumb));
        let Some(game) = self.game(appid) else { return response };
        match thumb {
            Some(texture) => {
                egui::Image::new(&texture)
                    .uv(cover_uv(texture.size_vec2(), THUMB))
                    .tint(alpha(Color32::WHITE, dim))
                    .corner_radius(3)
                    .paint_at(ui, thumb_rect);
            }
            None => {
                ui.painter().rect_filled(thumb_rect, 3, ui.visuals().widgets.inactive.bg_fill);
            }
        }

        let text_left = thumb_rect.right() + 10.0;
        let text_width = rect.right() - text_left - 6.0;
        let name_rect = Rect::from_min_size(pos2(text_left, rect.top() + 8.0), vec2(text_width, 20.0));
        let details_rect = Rect::from_min_size(pos2(text_left, rect.top() + 29.0), vec2(text_width - 36.0, 18.0));
        if let Review::Known(overall) = overall
            && overall.is_scored()
        {
            let at = pos2(rect.right() - 6.0, details_rect.top());
            ui.painter().text(at, egui::Align2::RIGHT_TOP, format!("{}%", overall.percent), FontId::proportional(12.0), alpha(review_color(overall), dim));
        }
        let mut details = format!("{:.1} h · {}", game.minutes as f64 / 60.0, short_last_played(game, now));
        if !game.installed {
            details.push_str(" · not installed");
        }
        paint_line(ui, name_rect, &game.name, display(15.0), alpha(PAPER, dim));
        paint_line(ui, details_rect, &details, FontId::proportional(12.0), alpha(MUTED, dim));
        // The selected game is all on the stage already, so a tooltip would only be in the way.
        if response.hovered() && !selected {
            return response.on_hover_text(format!("{}\n{details}\nOverall: {}\nRecent: {}", game.name, review_line(overall), review_line(recent)));
        }
        response
    }

    fn tune_section(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        // In a small window this scrolls, so the game list always keeps some room.
        let max_height = ui.ctx().content_rect().height() * 0.6;
        egui::CollapsingHeader::new(RichText::new("Adjust ranking").font(display(16.0))).show(ui, |ui| {
            egui::ScrollArea::vertical().max_height(max_height).min_scrolled_height(max_height).show(ui, |ui| {
                let s = &mut self.settings;
                ui.spacing_mut().slider_width = ui.available_width();
                let slider_row = |ui: &mut egui::Ui, title: &str, caption: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).size(13.0));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(RichText::new(caption).size(12.0).color(MUTED));
                        });
                    });
                    add(ui);
                    ui.add_space(4.0);
                };
                let caption = slider_caption(s.playtime_weight, "Favours more hours", "Favours fewer hours");
                slider_row(ui, "Hours played", caption, &mut |ui| {
                    ui.add(egui::Slider::new(&mut s.playtime_weight, -1.0..=1.0).show_value(false));
                });
                let caption = slider_caption(s.recency_weight, "Favours recent", "Favours long untouched");
                slider_row(ui, "Last played", caption, &mut |ui| {
                    ui.add(egui::Slider::new(&mut s.recency_weight, -1.0..=1.0).show_value(false));
                });
                let caption = format!("Last {} days", s.skip_days as u32);
                slider_row(ui, "Skip games played in", &caption, &mut |ui| {
                    ui.add(egui::Slider::new(&mut s.skip_days, 0.0..=30.0).step_by(1.0).show_value(false));
                });
                let caption = match s.min_rating {
                    0 => "Any".to_string(),
                    minimum => format!("{minimum}% positive or more"),
                };
                slider_row(ui, "Minimum rating", &caption, &mut |ui| {
                    ui.add(egui::Slider::new(&mut s.min_rating, 0..=95).step_by(5.0).show_value(false));
                });
                let caption = format!("Top {}", s.top);
                slider_row(ui, "Pick from", &caption, &mut |ui| {
                    ui.add(egui::Slider::new(&mut s.top, 1..=50).show_value(false));
                });
                let os = s.os_filter();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Supported OS").size(13.0));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let caption = match (os.platforms.is_empty(), os.windows || os.macos) {
                            (false, _) => "Hides games unsupported on Linux",
                            (true, true) => "Ticked systems only",
                            (true, false) => "All games",
                        };
                        ui.label(RichText::new(caption).size(12.0).color(MUTED));
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut s.os_linux, "Linux").on_hover_text("Steam lists Linux as a supported OS.");
                    ui.checkbox(&mut s.os_proton, "Proton").on_hover_text("Windows games Valve rates Playable or Verified on SteamOS.");
                    ui.checkbox(&mut s.os_unrated, "Unrated").on_hover_text("Windows games Valve hasn't rated on SteamOS. They may not run.");
                    ui.checkbox(&mut s.os_no_os_listed, "No OS listed").on_hover_text("Steam lists no OS for these games, which are often older ones.");
                    ui.checkbox(&mut s.os_windows, "Windows").on_hover_text("Steam lists Windows as a supported OS.");
                    ui.checkbox(&mut s.os_macos, "macOS").on_hover_text("Steam lists macOS as a supported OS.");
                });
                ui.add_space(4.0);
                ui.checkbox(&mut s.installed_only, "Installed games only");
                ui.checkbox(&mut s.animate, "Spin covers on reroll");

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Steam Web API key").size(13.0));
                    ui.hyperlink_to(RichText::new("Get one").size(13.0), API_KEY_URL);
                });
                ui.label(RichText::new("Optional. Adds games you've never launched.").size(12.0).color(MUTED));
                ui.add(egui::TextEdit::singleline(&mut self.api_key_input).password(true).desired_width(f32::INFINITY));
                if ui.button("Save key and reload").clicked() {
                    actions.push(Action::SaveApiKey);
                }
            });
        });
    }

    fn central(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>, now: f64, unix_now: u64) {
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let full = ui.max_rect();
            ui.painter().rect_filled(full, 0, INK);
            match &self.load {
                Load::Loading => {
                    ui.centered_and_justified(|ui| ui.label(RichText::new("Reading your Steam library").font(display(22.0)).color(MUTED)));
                    return;
                }
                Load::Failed(message) => {
                    let message = message.clone();
                    ui.vertical_centered(|ui| {
                        ui.add_space(full.height() * 0.38);
                        ui.label(RichText::new(message).size(16.0));
                        ui.add_space(12.0);
                        if ui.button("Try again").clicked() {
                            actions.push(Action::Retry);
                        }
                    });
                    return;
                }
                Load::Ready => {}
            }
            if self.ranked_for.is_none() && self.ranked.is_empty() {
                ui.centered_and_justified(|ui| ui.label(RichText::new("Reading your Steam library").font(display(22.0)).color(MUTED)));
                return;
            }
            if self.ranked.is_empty() {
                let (title, hint) = if self.show_excluded {
                    ("No excluded games", "Use Exclude on a game to keep it out of your picks. It will wait here.")
                } else {
                    ("No games match these filters", "Skip fewer recent days, lower the minimum rating, tick more under Supported OS or turn off \"Installed games only\" in Adjust ranking.")
                };
                ui.vertical_centered(|ui| {
                    ui.add_space(full.height() * 0.38);
                    ui.label(RichText::new(title).font(display(26.0)));
                    ui.add_space(6.0);
                    ui.label(RichText::new(hint).color(MUTED));
                });
                return;
            }
            self.stage(ui, full, actions, now, unix_now);
        });
    }

    /// The pick itself: hero backdrop, cover slot, logo, facts and actions.
    fn stage(&mut self, ui: &mut egui::Ui, full: Rect, actions: &mut Vec<Action>, now: f64, unix_now: u64) {
        let Some(shown) = self.shown else { return };
        let fade = ((now - self.landed_at) / FADE_SECONDS).clamp(0.0, 1.0) as f32;
        let spinning = self.spin.is_some();
        if fade < 1.0 || spinning {
            ui.ctx().request_repaint();
        }
        let Some(art) = self.art.as_mut() else { return };

        if let Some(hero) = art.get(shown, Kind::Hero) {
            egui::Image::new(&hero)
                .uv(cover_uv(hero.size_vec2(), full.size()))
                .tint(alpha(Color32::from_gray(190), fade))
                .paint_at(ui, full);
        }
        let painter = ui.painter();
        let tint = mix(INK, self.accent, 0.12);
        gradient(painter, full, alpha(tint, 0.94), alpha(tint, 0.3), alpha(tint, 0.3), alpha(tint, 0.94));
        let lower = Rect::from_min_max(pos2(full.left(), full.center().y), full.right_bottom());
        gradient(painter, lower, alpha(tint, 0.0), alpha(tint, 0.0), alpha(tint, 0.9), alpha(tint, 0.9));

        let margin = 40.0;
        let cover_width = ((full.height() - 2.0 * margin) * 2.0 / 3.0).min(full.width() * 0.42);
        let cover_size = vec2(cover_width, cover_width * 1.5);
        let slot = Rect::from_min_size(pos2(full.left() + margin, full.center().y - cover_size.y / 2.0), cover_size);
        ui.painter().add(Shadow { offset: [0, 14], blur: 40, spread: 2, color: alpha(Color32::BLACK, 0.55) }.as_shape(slot, 10));

        let mut slot_ui = ui.new_child(UiBuilder::new().max_rect(slot));
        slot_ui.set_clip_rect(slot);
        ui.painter().rect_filled(slot, 10, mix(INK, self.accent, 0.2));
        if let Some(spin) = &self.spin {
            // Decelerating travel along the strip, so the reel visibly settles on the pick.
            let t = ((now - spin.started) / SPIN_SECONDS).clamp(0.0, 1.0) as f32;
            let eased = 1.0 - (1.0 - t).powi(3);
            let travel = eased * (spin.strip.len() - 1) as f32;
            for (i, &appid) in spin.strip.iter().enumerate() {
                let y = slot.top() + (travel - i as f32) * slot.height();
                let rect = Rect::from_min_size(pos2(slot.left(), y), slot.size());
                if rect.intersects(slot) {
                    match art.get(appid, Kind::Cover) {
                        Some(cover) => {
                            egui::Image::new(&cover).uv(cover_uv(cover.size_vec2(), cover_size)).paint_at(&slot_ui, rect);
                        }
                        None => {
                            slot_ui.painter().rect_filled(rect, 0, mix(INK, self.accent, (i % 3) as f32 * 0.1 + 0.15));
                        }
                    }
                }
            }
        } else if let Some(cover) = art.get(shown, Kind::Cover) {
            egui::Image::new(&cover).uv(cover_uv(cover.size_vec2(), cover_size)).corner_radius(10).paint_at(ui, slot);
        } else if art.settled(shown, Kind::Cover) {
            let name = self.games.iter().find(|g| g.appid == shown).map_or("", |g| g.name.as_str());
            let galley = ui.painter().layout(name.to_string(), display(30.0), PAPER, slot.width() - 40.0);
            let at = slot.center() - galley.size() / 2.0;
            ui.painter().galley(at, galley, PAPER);
        }

        let Some(game) = self.games.iter().find(|g| g.appid == shown).cloned() else { return };
        let info_left = slot.right() + margin;
        let info_width = (full.right() - margin - info_left).max(120.0);
        let button_height = 50.0;
        let row_gap = 10.0;
        let stacked = info_width < 390.0;
        let buttons_height = if stacked { 2.0 * button_height + row_gap } else { button_height };
        // In a small window the logo gives way, so the facts never run into the buttons.
        let line_height = 27.0;
        let below_logo = 24.0 + 5.0 * line_height + 6.0 + 38.0 + buttons_height;
        let logo_height = (slot.height() * 0.42).min(slot.height() - below_logo).max(60.0);
        let logo_area = Rect::from_min_size(pos2(info_left, slot.top()), vec2(info_width.min(520.0), logo_height));
        let text_alpha = if spinning { 0.0 } else { fade };

        let logo = self.art.as_mut().and_then(|art| art.get(game.appid, Kind::Logo));
        if !spinning {
            if let Some(logo) = logo {
                let rect = contain_bottom_left(logo.size_vec2(), logo_area);
                egui::Image::new(&logo).tint(alpha(Color32::WHITE, fade)).paint_at(ui, rect);
            } else if self.art.as_ref().is_some_and(|art| art.settled(game.appid, Kind::Logo)) {
                let galley = ui.painter().layout(game.name.clone(), display(46.0), alpha(PAPER, fade), logo_area.width());
                let at = pos2(logo_area.left(), logo_area.bottom() - galley.size().y);
                ui.painter().galley(at, galley, alpha(PAPER, fade));
            }
        }

        let facts = [
            format_hours(game.minutes),
            format_last_played(&game, unix_now),
            if game.installed { "Installed".to_string() } else { "Not installed".to_string() },
        ];
        let mut y = logo_area.bottom() + 24.0;
        for (i, fact) in facts.iter().enumerate() {
            let color = if i == 0 { PAPER } else { mix(MUTED, PAPER, 0.35) };
            ui.painter().text(pos2(info_left, y), egui::Align2::LEFT_TOP, fact, FontId::proportional(18.0), alpha(color, text_alpha));
            y += line_height;
        }
        let exclude_top = y - line_height - 4.0;

        self.ratings.request_recent(game.appid);
        let reviews = [("Overall", self.ratings.overall(game.appid)), ("Recent", self.ratings.recent(game.appid))];
        y += 6.0;
        let label_width = 66.0;
        let review_font = FontId::proportional(18.0);
        for (title, review) in reviews {
            ui.painter().text(pos2(info_left, y), egui::Align2::LEFT_TOP, title, review_font.clone(), alpha(mix(MUTED, PAPER, 0.35), text_alpha));
            let muted_color = alpha(mix(MUTED, PAPER, 0.35), text_alpha);
            let mut job = LayoutJob::default();
            job.wrap.max_width = (info_width - label_width).max(1.0);
            job.wrap.max_rows = 1;
            match review {
                Review::Known(summary) => {
                    job.append(&summary.label, 0.0, TextFormat::simple(review_font.clone(), alpha(review_color(summary), text_alpha)));
                    if let Some(numbers) = review_numbers(summary) {
                        // Smaller, so the longest verdicts still leave room for the numbers.
                        let format = TextFormat { valign: Align::Center, ..TextFormat::simple(FontId::proportional(15.0), muted_color) };
                        job.append(&format!(" · {numbers}"), 0.0, format);
                    }
                }
                Review::Unavailable | Review::Loading => {
                    let text = if review == Review::Loading { "Loading" } else { "Unavailable" };
                    job.append(text, 0.0, TextFormat::simple(review_font.clone(), muted_color));
                }
            }
            let galley = ui.painter().layout_job(job);
            ui.painter().galley(pos2(info_left + label_width, y), galley, PAPER);
            y += line_height;
        }

        // On the shortest fact's line and away from Play, so it isn't hit by accident.
        let (label, width, hint, action) = if self.show_excluded {
            ("Include again", 110.0, "Put this game back in your picks.", Action::Include(game.appid))
        } else {
            ("Exclude", 84.0, "Never pick this game. You can bring it back from Excluded.", Action::Exclude(game.appid))
        };
        let exclude_rect = Rect::from_min_size(pos2(info_left + info_width - width, exclude_top), vec2(width, 30.0));
        let exclude = Button::new(RichText::new(label).size(14.0).color(PAPER))
            .fill(alpha(INK, 0.55))
            .stroke(Stroke::new(1.0, alpha(PAPER, 0.3)))
            .min_size(exclude_rect.size())
            .corner_radius(6);
        let mut exclude_ui = ui.new_child(UiBuilder::new().max_rect(exclude_rect));
        let clicked = exclude_ui.horizontal(|ui| ui.add_enabled(!spinning, exclude).on_hover_text(hint).clicked()).inner;
        if clicked {
            actions.push(action);
        }

        // Actions sit on the cover's bottom edge, whatever the facts above them do.
        let buttons = Rect::from_min_size(pos2(info_left, slot.bottom() - buttons_height), vec2(info_width, buttons_height));
        let status_rect = Rect::from_min_max(pos2(info_left, y + 8.0), pos2(info_left + info_width, buttons.top() - 8.0));
        if let Some((message, is_error)) = &self.status {
            let color = if *is_error { WARNING } else { PAPER };
            let undo = self.undo_exclude;
            ui.scope_builder(UiBuilder::new().max_rect(status_rect), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(message).size(14.0).color(color));
                    if let Some(appid) = undo
                        && ui.small_button("Undo").clicked()
                    {
                        actions.push(Action::UndoExclude(appid));
                    }
                });
            });
        } else if let Some(warning) = &self.warning {
            ui.scope_builder(UiBuilder::new().max_rect(status_rect), |ui| ui.label(RichText::new(warning).size(14.0).color(WARNING)));
        }

        let accent = self.accent;
        ui.scope_builder(UiBuilder::new().max_rect(buttons), |ui| {
            ui.spacing_mut().item_spacing = vec2(row_gap, row_gap);
            let label = if game.installed { "Play" } else { "Install" };
            let primary = Button::new(RichText::new(label).font(display(22.0)).color(text_on(accent)))
                .fill(accent)
                .min_size(vec2(if stacked { info_width } else { 140.0 }, button_height))
                .corner_radius(8);
            let secondary = |text: &str, width: f32| {
                Button::new(RichText::new(text).font(display(18.0)).color(PAPER))
                    .fill(alpha(INK, 0.55))
                    .stroke(Stroke::new(1.0, alpha(PAPER, 0.3)))
                    .min_size(vec2(width, button_height))
                    .corner_radius(8)
            };
            let mut secondaries = |ui: &mut egui::Ui, width: f32| {
                if ui.add(secondary("Reroll", width)).on_hover_text("Shortcut: R").clicked() {
                    actions.push(Action::Reroll);
                }
                if ui.add_enabled(!spinning, secondary("Open in library", width)).clicked() {
                    actions.push(Action::OpenInLibrary);
                }
            };
            if stacked {
                let play = ui.horizontal(|ui| ui.add_enabled(!spinning, primary).on_hover_text("Shortcut: P")).inner;
                ui.horizontal(|ui| secondaries(ui, (info_width - row_gap) / 2.0));
                if play.clicked() {
                    actions.push(Action::Play);
                }
            } else {
                ui.horizontal(|ui| {
                    let play = ui.add_enabled(!spinning, primary).on_hover_text("Shortcut: P");
                    secondaries(ui, 100.0);
                    play.clicked()
                })
                .inner
                .then(|| actions.push(Action::Play));
            }
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        let unix_now = now_secs();
        self.poll_background(&ctx, now);
        self.update_accent(&ctx);
        self.apply_style(&ctx);

        let mut actions = Vec::new();
        if !ctx.egui_wants_keyboard_input() && matches!(self.load, Load::Ready) {
            if ctx.input(|i| i.key_pressed(Key::R)) {
                actions.push(Action::Reroll);
            }
            if ctx.input(|i| i.key_pressed(Key::P)) {
                actions.push(Action::Play);
            }
        }
        if matches!(self.load, Load::Ready) {
            self.side_panel(ui, &mut actions, unix_now);
        }
        self.central(ui, &mut actions, now, unix_now);
        for action in actions {
            self.apply(action, &ctx, now);
        }
        // Exclusions are meant to last, so they don't wait for the next autosave.
        if std::mem::take(&mut self.save_now)
            && let Some(storage) = frame.storage_mut()
        {
            eframe::set_value(storage, SETTINGS_KEY, &self.settings);
            storage.flush();
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, SETTINGS_KEY, &self.settings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_uv_crops_the_long_side_only() {
        let wide = cover_uv(vec2(200.0, 100.0), vec2(100.0, 100.0));
        assert!((wide.width() - 0.5).abs() < 1e-5 && (wide.height() - 1.0).abs() < 1e-5);
        assert!((wide.center().x - 0.5).abs() < 1e-5);
        let tall = cover_uv(vec2(100.0, 200.0), vec2(100.0, 100.0));
        assert!((tall.height() - 0.5).abs() < 1e-5 && (tall.width() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn contain_keeps_shape_and_sits_bottom_left() {
        let area = Rect::from_min_size(pos2(10.0, 10.0), vec2(100.0, 100.0));
        let rect = contain_bottom_left(vec2(200.0, 100.0), area);
        assert_eq!(rect.size(), vec2(100.0, 50.0));
        assert_eq!(rect.left_bottom(), area.left_bottom());
    }

    #[test]
    fn text_on_picks_a_readable_colour() {
        assert_eq!(text_on(Color32::from_rgb(250, 220, 90)), INK);
        assert_eq!(text_on(Color32::from_rgb(40, 40, 120)), PAPER);
    }

    #[test]
    fn hours_and_dates_read_naturally() {
        assert_eq!(format_hours(0), "No playtime recorded");
        assert_eq!(format_hours(45), "45 minutes played");
        assert_eq!(format_hours(90), "1.5 hours played");
        let now = 1_800_000_000;
        let game = |days: u64| Game { appid: 1, name: String::new(), minutes: 0, last_played: now - days * 86400, installed: false, os: steam::GameOs::default() };
        assert_eq!(format_last_played(&game(1), now), "Last played yesterday");
        assert_eq!(format_last_played(&game(12), now), "Last played 12 days ago");
        assert_eq!(format_last_played(&game(90), now), "Last played 3 months ago");
        assert_eq!(format_last_played(&game(1100), now), "Last played 3 years ago");
        let never = Game { last_played: 0, ..game(0) };
        assert_eq!(format_last_played(&never, now), "Never played");
        assert_eq!(short_last_played(&never, now), "never");
    }

    #[test]
    fn review_text_reads_like_the_store() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1000), "1,000");
        assert_eq!(group_digits(9959244), "9,959,244");
        let summary = |label: &str, percent, count| Summary { label: label.to_string(), percent, count };
        assert_eq!(review_line(Review::Known(&summary("Very Positive", 85, 2642660))), "Very Positive, 85% of 2,642,660");
        assert_eq!(review_line(Review::Known(&summary("3 user reviews", 100, 3))), "3 user reviews");
        assert_eq!(review_line(Review::Unavailable), "Unavailable");
        assert_eq!(review_line(Review::Loading), "Loading");
    }

    #[test]
    fn review_colours_follow_the_verdict() {
        let summary = |percent, count| Summary { label: String::new(), percent, count };
        assert_eq!(review_color(&summary(70, 10)), REVIEWS_POSITIVE);
        assert_eq!(review_color(&summary(69, 10)), REVIEWS_MIXED);
        assert_eq!(review_color(&summary(39, 10)), REVIEWS_NEGATIVE);
        assert_eq!(review_color(&summary(100, 9)), MUTED, "too few reviews have no verdict");
    }

    #[test]
    fn os_checkboxes_build_the_filter() {
        let all = Settings { os_linux: true, os_proton: true, os_unrated: true, os_no_os_listed: true, os_windows: true, os_macos: true, ..Settings::default() }.os_filter();
        assert_eq!(all.platforms.len(), 4);
        assert!(!all.platforms.contains(&Platform::Unsupported));
        assert!(all.windows && all.macos);
        assert_eq!(Settings::default().os_filter(), OsFilter::default());
        let both = Settings { os_linux: true, os_no_os_listed: true, ..Settings::default() }.os_filter();
        assert_eq!(both.platforms, [Platform::Linux, Platform::NoOsListed]);
    }

    #[test]
    fn presets_are_told_apart() {
        let current = Settings::default();
        assert!(PRESETS[0].matches(&current));
        assert!(!PRESETS[1].matches(&current));
        let custom = Settings { recency_weight: 0.1, ..current };
        assert!(!PRESETS.iter().any(|p| p.matches(&custom)));
    }
}
