use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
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

    /// Only recalculate maps that have missing or incomplete star ratings
    #[arg(long)]
    missing_only: bool,
}

trait BeatmapRatingsExt {
    fn ratings(&self, mode: Mode) -> &[(ModSet, f64)];
    fn ratings_mut(&mut self, mode: Mode) -> &mut Vec<(ModSet, f64)>;
}

impl BeatmapRatingsExt for Beatmap {
    fn ratings(&self, mode: Mode) -> &[(ModSet, f64)] {
        match mode {
            Mode::Standard => &self.std_ratings,
            Mode::Taiko => &self.taiko_ratings,
            Mode::CatchTheBeat => &self.ctb_ratings,
            Mode::Mania => &self.mania_ratings,
        }
    }

    fn ratings_mut(&mut self, mode: Mode) -> &mut Vec<(ModSet, f64)> {
        match mode {
            Mode::Standard => &mut self.std_ratings,
            Mode::Taiko => &mut self.taiko_ratings,
            Mode::CatchTheBeat => &mut self.ctb_ratings,
            Mode::Mania => &mut self.mania_ratings,
        }
    }
}

// osu! mod bitflags: EZ=2, HR=16, DT=64, HT=256, FL=1024
const BASE_MOD_COMBOS: &[u32] = &[0, 2, 16, 64, 256, 2 | 64, 16 | 64, 2 | 256, 16 | 256];
const STD_MOD_COMBOS: &[u32] = &[
    0,
    2,
    16,
    64,
    256,
    2 | 64,
    16 | 64,
    2 | 256,
    16 | 256,
    1024,
    64 | 1024,
];

fn mod_combos_for_mode(mode: Mode) -> &'static [u32] {
    match mode {
        Mode::Standard => STD_MOD_COMBOS,
        _ => BASE_MOD_COMBOS,
    }
}

fn has_complete_ratings(beatmap: &Beatmap, mode: Mode) -> bool {
    let existing = beatmap.ratings(mode);
    let required = mod_combos_for_mode(mode);
    required
        .iter()
        .all(|m| existing.iter().any(|(ms, _)| ms.bits() == *m))
}

type StarRatings = Vec<(ModSet, f64)>;

fn calc_beatmap_ratings(osu_path: &Path, mode: Mode) -> Result<StarRatings> {
    let map = rosu_pp::Beatmap::from_path(osu_path)
        .with_context(|| format!("failed to parse {:?}", osu_path))?;

    map.check_suspicion()
        .with_context(|| format!("suspicious beatmap {:?}", osu_path))?;

    let combos = mod_combos_for_mode(mode);
    let ratings = combos
        .iter()
        .map(|&mods| {
            let attrs = Difficulty::new().mods(mods).calculate(&map);
            (ModSet::from_bits(mods), attrs.stars())
        })
        .collect();

    Ok(ratings)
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

            if cli.missing_only && has_complete_ratings(bm, bm.mode) {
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

    let outcomes: Vec<(usize, Mode, Result<StarRatings>)> = work
        .par_iter()
        .map(|(idx, path, mode)| {
            let result = calc_beatmap_ratings(path, *mode);
            pb.inc(1);
            (*idx, *mode, result)
        })
        .collect();

    pb.finish_with_message("done");

    let mut success_count: u64 = 0;
    let mut errors: Vec<String> = Vec::new();

    for (idx, mode, outcome) in outcomes {
        match outcome {
            Ok(ratings) => {
                *listing.beatmaps[idx].ratings_mut(mode) = ratings;
                success_count += 1;
            }
            Err(e) => {
                if errors.len() < 10 {
                    errors.push(format!("  {:#}", e));
                }
            }
        }
    }

    let fail_count = total as u64 - success_count;
    println!(
        "Calculated: {} success, {} failed/skipped",
        success_count, fail_count
    );

    if !errors.is_empty() {
        let shown = errors.len();
        eprintln!("First {} error(s):", shown);
        for msg in &errors {
            eprintln!("{}", msg);
        }
        if fail_count > shown as u64 {
            eprintln!("  ... and {} more", fail_count - shown as u64);
        }
    }

    if success_count == 0 {
        bail!("All {} beatmaps failed — not writing osu!.db", total);
    }

    println!("Writing osu!.db...");
    let backup_path = cli.db.with_extension("db.bak");
    std::fs::copy(&cli.db, &backup_path).context("Failed to create backup of osu!.db")?;
    println!("Backup saved to {:?}", backup_path);

    listing.save(&cli.db).context("Failed to write osu!.db")?;

    println!(
        "Done! Updated {} beatmaps in {:.2}s",
        success_count,
        start.elapsed().as_secs_f64()
    );

    Ok(())
}
