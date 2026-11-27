mod app;
mod art;
mod rank;
mod ratings;
mod steam;
mod vdf;

use eframe::egui;
use std::path::PathBuf;

fn main() -> eframe::Result {
    let mut args = std::env::args().skip(1);
    let mut steam_dir = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--steam-dir" => steam_dir = args.next().map(PathBuf::from),
            _ => {
                eprintln!("Usage: steam-game-picker [--steam-dir PATH]");
                std::process::exit(2);
            }
        }
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Steam Game Picker")
        .with_app_id("steam-game-picker")
        .with_inner_size([1240.0, 780.0])
        .with_min_inner_size([1040.0, 620.0]);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("steam-game-picker", options, Box::new(move |cc| Ok(Box::new(app::App::new(cc, steam_dir)))))
}

/// The window icon for X11. Wayland compositors ignore it and take the icon from
/// the installed .desktop file whose name matches the app id instead.
fn window_icon() -> Option<egui::IconData> {
    let png = include_bytes!("../assets/icons/hicolor/256x256/apps/steam-game-picker.png");
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData { rgba: image.into_raw(), width, height })
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_icon_decodes() {
        let icon = super::window_icon().expect("bundled icon should decode");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }
}
