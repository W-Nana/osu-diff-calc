use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use osu_db::listing::{Beatmap, Listing};
use osu_db::{ModSet, Mode};
use rayon::prelude::*;
use rosu_pp::Difficulty;

/// osu! beatmap difficulty (star rating) recalculator.
/// Reads osu!.db, recalculates star ratings using rosu-pp, and writes back.
#[derive(Parser)]
#[command(name = "osu-diff-calc", version)]
struct Cli {
    /// Path to osu!.db
    #[arg(short, long)]
    db: PathBuf,

    /// Path to the osu! Songs folder
    #[arg(short, long)]
    songs: PathBuf,

    /// Number of threads (defaults to all available cores)
    #[arg(short = 'j', long)]
    threads: Option<usize>,

    /// Only recalculate maps that have zero star ratings
    #[arg(long)]
    missing_only: bool,
}

// osu! mod bitflags: EZ=2, HR=16, DT=64, HT=256, FL=1024
fn get_mod_combos_for_mode(mode: Mode) -> Vec<u32> {
    let base = vec![0, 2, 16, 64, 256, 2 | 64, 16 | 64, 2 | 256, 16 | 256];
    match mode {
        Mode::Standard => {
            let mut combos = base;
            combos.push(1024);
            combos.push(64 | 1024);
            combos
        }
        _ => base,
    }
}

fn calc_beatmap_ratings(osu_path: &PathBuf, mode: Mode) -> Option<Vec<(ModSet, f64)>> {
    let map = rosu_pp::Beatmap::from_path(osu_path).ok()?;
    if map.check_suspicion().is_err() {
        return None;
    }

    let combos = get_mod_combos_for_mode(mode);
    let ratings: Vec<(ModSet, f64)> = combos
        .into_iter()
        .map(|mods| {
            let attrs = Difficulty::new().mods(mods).calculate(&map);
            (ModSet::from_bits(mods), attrs.stars())
        })
        .collect();

    Some(ratings)
}

fn set_ratings_for_mode(beatmap: &mut Beatmap, mode: Mode, ratings: Vec<(ModSet, f64)>) {
    match mode {
        Mode::Standard => beatmap.std_ratings = ratings,
        Mode::Taiko => beatmap.taiko_ratings = ratings,
        Mode::CatchTheBeat => beatmap.ctb_ratings = ratings,
        Mode::Mania => beatmap.mania_ratings = ratings,
    }
}

fn has_ratings(beatmap: &Beatmap, mode: Mode) -> bool {
    let ratings = match mode {
        Mode::Standard => &beatmap.std_ratings,
        Mode::Taiko => &beatmap.taiko_ratings,
        Mode::CatchTheBeat => &beatmap.ctb_ratings,
        Mode::Mania => &beatmap.mania_ratings,
    };
    !ratings.is_empty()
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(threads) = cli.threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .context("Failed to set thread count")?;
    }

    println!("Reading osu!.db from {:?}...", cli.db);
    let start = Instant::now();
    let mut listing = Listing::from_file(&cli.db).context("Failed to parse osu!.db")?;
    println!(
        "Loaded {} beatmaps in {:.2}s (db version {})",
        listing.beatmaps.len(),
        start.elapsed().as_secs_f64(),
        listing.version,
    );

    let work: Vec<(usize, PathBuf, Mode)> = listing
        .beatmaps
        .iter()
        .enumerate()
        .filter_map(|(i, bm)| {
            let folder = bm.folder_name.as_ref()?;
            let file = bm.file_name.as_ref()?;
            let path = cli.songs.join(folder).join(file);

            if cli.missing_only && has_ratings(bm, bm.mode) {
                return None;
            }

            Some((i, path, bm.mode))
        })
        .collect();

    let total = work.len();
    if total == 0 {
        println!("Nothing to calculate.");
        return Ok(());
    }

    println!("Calculating difficulty for {} beatmaps...", total);

    let pb = ProgressBar::new(total as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("[{elapsed_precise}] {bar:50.cyan/blue} {pos}/{len} ({per_sec}) {msg}")
            .unwrap()
            .progress_chars("█▉▊▋▌▍▎▏ "),
    );

    let success_count = AtomicU64::new(0);
    let fail_count = AtomicU64::new(0);

    let results: Vec<(usize, Mode, Vec<(ModSet, f64)>)> = work
        .par_iter()
        .filter_map(|(idx, path, mode)| {
            let result = calc_beatmap_ratings(path, *mode);
            pb.inc(1);
            match result {
                Some(ratings) => {
                    success_count.fetch_add(1, Ordering::Relaxed);
                    Some((*idx, *mode, ratings))
                }
                None => {
                    fail_count.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
        })
        .collect();

    pb.finish_with_message("done");

    let ok = success_count.load(Ordering::Relaxed);
    let fail = fail_count.load(Ordering::Relaxed);
    println!("Calculated: {} success, {} failed/skipped", ok, fail);

    for (idx, mode, ratings) in results {
        set_ratings_for_mode(&mut listing.beatmaps[idx], mode, ratings);
    }

    println!("Writing osu!.db...");
    let backup_path = cli.db.with_extension("db.bak");
    std::fs::copy(&cli.db, &backup_path).context("Failed to create backup of osu!.db")?;
    println!("Backup saved to {:?}", backup_path);

    listing.save(&cli.db).context("Failed to write osu!.db")?;

    println!(
        "Done! Updated {} beatmaps in {:.2}s",
        ok,
        start.elapsed().as_secs_f64()
    );

    Ok(())
}
