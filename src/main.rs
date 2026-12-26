mod app;
mod commands;
mod decode;
mod fileops;
#[cfg(target_os = "linux")]
mod gestures;
mod grid;
mod help;
mod marks;
mod natsort;
mod openwith;
mod pool;
mod scan;
mod sizes;
mod store;
#[cfg(target_os = "linux")]
mod system_theme;
mod thumbs;
mod tree;
mod viewer;

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn usage() -> ! {
    eprintln!(
        "usage: pxlv [PATH]\n       pxlv --version\n       pxlv --bench-scan DIR [-r] [-d]\n       pxlv --bench-thumbs DIR [COUNT]"
    );
    std::process::exit(2);
}

fn main() -> eframe::Result {
    // args_os: paths need not be valid UTF-8 (std::env::args panics on those).
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.first().map(|a| a.to_str().unwrap_or("")) {
        Some("--version" | "-V") => {
            println!("pxlv {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--bench-scan") => {
            let dir = PathBuf::from(args.get(1).unwrap_or_else(|| usage()));
            let rec = args.iter().any(|a| a == "-r");
            let key = if args.iter().any(|a| a == "-d") {
                scan::SortKey::Date
            } else {
                scan::SortKey::Name
            };
            let sort = scan::Sort {
                key,
                descending: false,
            };
            for _ in 0..3 {
                let t = Instant::now();
                let p = scan::Progress::default();
                let l = scan::scan(&dir, rec, false, sort, &AtomicBool::new(false), &p, 1).unwrap();
                println!(
                    "{} images in {} dirs: {:.1} ms",
                    l.len(),
                    l.dirs.len(),
                    t.elapsed().as_secs_f64() * 1e3
                );
            }
            return Ok(());
        }
        Some("--bench-thumbs") => {
            let dir = PathBuf::from(args.get(1).unwrap_or_else(|| usage()));
            let count: usize = args
                .get(2)
                .and_then(|s| s.to_str()?.parse().ok())
                .unwrap_or(200);
            let p = scan::Progress::default();
            let l = scan::scan(
                &dir,
                false,
                false,
                scan::Sort::default(),
                &AtomicBool::new(false),
                &p,
                1,
            )
            .unwrap();
            let cache = thumbs::ThumbCache::new();
            let t = Instant::now();
            use rayon::prelude::*;
            let ok = (0..l.len().min(count))
                .into_par_iter()
                .filter(|&i| {
                    matches!(
                        cache.get(&l.path(i), thumbs::Flavor::Normal),
                        thumbs::ThumbOutcome::Ok(_)
                    )
                })
                .count();
            let e = t.elapsed().as_secs_f64();
            println!(
                "{ok} thumbnails in {:.2} s ({:.0}/s)",
                e,
                l.len().min(count) as f64 / e
            );
            return Ok(());
        }
        _ if args.first().is_some_and(|a| a.as_bytes().starts_with(b"-")) => usage(),
        _ => {}
    }
    let start = args
        .first()
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    // Started from Finder: the working directory is `/`.
    #[cfg(target_os = "macos")]
    let start = match dirs::home_dir() {
        Some(h) if args.is_empty() && start == std::path::Path::new("/") => h,
        _ => start,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("pxlv")
            .with_app_id("pxlv")
            .with_inner_size([1400.0, 900.0]),
        ..Default::default()
    };
    eframe::run_native(
        "pxlv",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, start)))),
    )
}
