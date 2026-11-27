//! Finds game artwork in Steam's local cache, or on Steam's CDN when it isn't cached,
//! and decodes it on background threads.

use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions, ecolor::HsvaGamma};
use image::{RgbaImage, imageops};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const CDN_BASE: &str = "https://shared.steamstatic.com/store_item_assets/steam/apps";
const MAX_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;
const WORKERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Cover,
    Thumb,
    Hero,
    Logo,
}

impl Kind {
    /// File names Steam may use, best first.
    fn file_names(self) -> &'static [&'static str] {
        match self {
            Kind::Cover => &["library_600x900.jpg", "library_capsule.jpg"],
            Kind::Thumb => &["header.jpg", "library_header.jpg"],
            Kind::Hero => &["library_hero.jpg"],
            Kind::Logo => &["logo.png"],
        }
    }

    /// Longest edge to keep in memory.
    fn max_edge(self) -> u32 {
        match self {
            Kind::Cover => 600,
            Kind::Thumb => 276,
            Kind::Hero => 1600,
            Kind::Logo => 640,
        }
    }
}

/// Steam stores art directly in the app's folder or in a hash-named subfolder.
pub fn find_local(cache_dir: &Path, appid: u32, kind: Kind) -> Option<PathBuf> {
    let app_dir = cache_dir.join(appid.to_string());
    let subdirs: Vec<PathBuf> = fs::read_dir(&app_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    kind.file_names().iter().find_map(|name| {
        std::iter::once(&app_dir)
            .chain(&subdirs)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    })
}

fn download(appid: u32, kind: Kind) -> Option<Vec<u8>> {
    let url = format!("{CDN_BASE}/{appid}/{}", kind.file_names()[0]);
    let mut response = ureq::get(&url)
        .config()
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .call()
        .ok()?;
    response.body_mut().with_config().limit(MAX_DOWNLOAD_BYTES).read_to_vec().ok()
}

/// The most prominent saturated colour, made bright enough to read on a dark window.
/// Returns None for art that's essentially greyscale.
pub fn accent_from_pixels(rgba: &[u8]) -> Option<Color32> {
    const BINS: usize = 24;
    let mut weights = [0f32; BINS];
    let mut colors = [[0f32; 3]; BINS];
    for pixel in rgba.as_chunks::<4>().0.iter().step_by(7) {
        let color = Color32::from_rgb(pixel[0], pixel[1], pixel[2]);
        let hsv = HsvaGamma::from(color);
        let weight = hsv.s * hsv.s * hsv.v;
        if pixel[3] < 128 || weight < 0.05 {
            continue;
        }
        let bin = ((hsv.h * BINS as f32) as usize).min(BINS - 1);
        weights[bin] += weight;
        for channel in 0..3 {
            colors[bin][channel] += pixel[channel] as f32 * weight;
        }
    }
    let (best, &weight) = weights.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    let total_pixels = (rgba.len() / 4 / 7).max(1) as f32;
    if weight / total_pixels < 0.02 {
        return None;
    }
    let mean = colors[best].map(|c| (c / weight) as u8);
    let mut hsv = HsvaGamma::from(Color32::from_rgb(mean[0], mean[1], mean[2]));
    hsv.s = hsv.s.clamp(0.45, 0.85);
    hsv.v = hsv.v.clamp(0.8, 1.0);
    Some(Color32::from(hsv))
}

/// Logos often have transparent padding, which would stop them lining up with the text.
fn trim_transparent(image: RgbaImage) -> RgbaImage {
    let opaque = image.enumerate_pixels().filter(|(_, _, pixel)| pixel[3] > 16);
    let bounds = opaque.fold(None, |bounds: Option<(u32, u32, u32, u32)>, (x, y, _)| {
        let (left, top, right, bottom) = bounds.unwrap_or((x, y, x, y));
        Some((left.min(x), top.min(y), right.max(x), bottom.max(y)))
    });
    match bounds {
        Some((left, top, right, bottom)) => imageops::crop_imm(&image, left, top, right - left + 1, bottom - top + 1).to_image(),
        None => image,
    }
}

struct Request {
    appid: u32,
    kind: Kind,
}

struct Loaded {
    appid: u32,
    kind: Kind,
    image: Option<ColorImage>,
    accent: Option<Color32>,
}

fn load(cache_dir: &Path, request: &Request) -> Loaded {
    let Request { appid, kind } = *request;
    let bytes = find_local(cache_dir, appid, kind)
        .and_then(|path| fs::read(path).ok())
        .or_else(|| download(appid, kind));
    let decoded = bytes
        .and_then(|bytes| image::load_from_memory(&bytes).ok())
        .map(|image| {
            let edge = kind.max_edge();
            let image = if image.width() > edge || image.height() > edge {
                image.thumbnail(edge, edge)
            } else {
                image
            };
            let image = image.to_rgba8();
            if kind == Kind::Logo { trim_transparent(image) } else { image }
        });
    let accent = decoded.as_ref().filter(|_| kind == Kind::Cover).and_then(|image| accent_from_pixels(image));
    let image = decoded.map(|image| {
        let size = [image.width() as usize, image.height() as usize];
        ColorImage::from_rgba_unmultiplied(size, &image)
    });
    Loaded { appid, kind, image, accent }
}

enum Slot {
    Loading,
    Ready(TextureHandle),
    Missing,
}

pub struct ArtCache {
    slots: HashMap<(u32, Kind), Slot>,
    accents: HashMap<u32, Color32>,
    requests: mpsc::Sender<Request>,
    loaded: mpsc::Receiver<Loaded>,
}

impl ArtCache {
    pub fn new(ctx: &egui::Context, steam_dir: &Path) -> Self {
        let cache_dir = steam_dir.join("appcache/librarycache");
        let (requests, request_rx) = mpsc::channel::<Request>();
        let (loaded_tx, loaded) = mpsc::channel();
        let request_rx = Arc::new(Mutex::new(request_rx));
        for _ in 0..WORKERS {
            let (cache_dir, request_rx, loaded_tx, ctx) = (cache_dir.clone(), request_rx.clone(), loaded_tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                loop {
                    let Ok(request) = request_rx.lock().unwrap().recv() else { return };
                    if loaded_tx.send(load(&cache_dir, &request)).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
            });
        }
        Self { slots: HashMap::new(), accents: HashMap::new(), requests, loaded }
    }

    /// Upload everything the workers have finished. Call once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        for done in self.loaded.try_iter() {
            if let Some(accent) = done.accent {
                self.accents.insert(done.appid, accent);
            }
            let slot = match done.image {
                Some(image) => {
                    let name = format!("{}-{:?}", done.appid, done.kind);
                    Slot::Ready(ctx.load_texture(name, image, TextureOptions::LINEAR))
                }
                None => Slot::Missing,
            };
            self.slots.insert((done.appid, done.kind), slot);
        }
    }

    /// The texture if it's ready; otherwise starts loading it once.
    pub fn get(&mut self, appid: u32, kind: Kind) -> Option<TextureHandle> {
        let slot = self.slots.entry((appid, kind)).or_insert_with(|| {
            let _ = self.requests.send(Request { appid, kind });
            Slot::Loading
        });
        match slot {
            Slot::Ready(texture) => Some(texture.clone()),
            Slot::Loading | Slot::Missing => None,
        }
    }

    /// True once loading has finished, whether or not art was found.
    pub fn settled(&self, appid: u32, kind: Kind) -> bool {
        matches!(self.slots.get(&(appid, kind)), Some(Slot::Ready(_) | Slot::Missing))
    }

    pub fn accent(&self, appid: u32) -> Option<Color32> {
        self.accents.get(&appid).copied()
    }

    /// Heroes are big, so keep only the one on screen.
    pub fn retain_hero(&mut self, appid: u32) {
        self.slots.retain(|(id, kind), _| *kind != Kind::Hero || *id == appid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steam::tests::temp_dir;

    #[test]
    fn finds_art_directly_and_in_hash_subfolders() {
        let dir = temp_dir();
        fs::create_dir_all(dir.join("5/abc123")).unwrap();
        fs::write(dir.join("5/library_600x900.jpg"), "x").unwrap();
        fs::write(dir.join("5/abc123/logo.png"), "x").unwrap();
        assert_eq!(find_local(&dir, 5, Kind::Cover), Some(dir.join("5/library_600x900.jpg")));
        assert_eq!(find_local(&dir, 5, Kind::Logo), Some(dir.join("5/abc123/logo.png")));
        assert_eq!(find_local(&dir, 5, Kind::Hero), None);
        assert_eq!(find_local(&dir, 6, Kind::Cover), None);
    }

    #[test]
    fn prefers_the_better_file_name() {
        let dir = temp_dir();
        fs::create_dir_all(dir.join("5/hash")).unwrap();
        fs::write(dir.join("5/library_capsule.jpg"), "x").unwrap();
        fs::write(dir.join("5/hash/library_600x900.jpg"), "x").unwrap();
        assert_eq!(find_local(&dir, 5, Kind::Cover), Some(dir.join("5/hash/library_600x900.jpg")));
    }

    #[test]
    fn logos_lose_their_transparent_padding() {
        let mut image = RgbaImage::new(10, 10);
        image.put_pixel(3, 2, image::Rgba([255, 255, 255, 255]));
        image.put_pixel(6, 7, image::Rgba([255, 255, 255, 255]));
        let trimmed = trim_transparent(image);
        assert_eq!(trimmed.dimensions(), (4, 6));
        assert_eq!(trim_transparent(RgbaImage::new(5, 5)).dimensions(), (5, 5));
    }

    fn solid(r: u8, g: u8, b: u8) -> Vec<u8> {
        [r, g, b, 255].repeat(700)
    }

    #[test]
    fn accent_is_the_saturated_colour_and_is_readable() {
        let accent = accent_from_pixels(&solid(120, 10, 10)).unwrap();
        assert!(accent.r() > accent.g() + 80 && accent.r() > accent.b() + 80, "{accent:?}");
        assert!(accent.r() >= 180, "dark colours are brightened: {accent:?}");
    }

    #[test]
    fn accent_wins_over_a_grey_majority() {
        let mut pixels = solid(90, 90, 90);
        pixels.extend(solid(10, 40, 220));
        let accent = accent_from_pixels(&pixels).unwrap();
        assert!(accent.b() > accent.r() && accent.b() > accent.g(), "{accent:?}");
    }

    #[test]
    fn greyscale_and_empty_art_have_no_accent() {
        assert_eq!(accent_from_pixels(&solid(128, 128, 128)), None);
        assert_eq!(accent_from_pixels(&[]), None);
    }
}
