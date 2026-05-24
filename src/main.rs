use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, OnceLock};
use std::thread;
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

    /// Number of .osu files to buffer after sequential reads
    #[arg(long, default_value_t = 256)]
    read_ahead: usize,

    /// Only recalculate maps that have missing or incomplete star ratings
    #[arg(long)]
    missing_only: bool,
}

struct WorkItem {
    idx: usize,
    path: PathBuf,
    mode: Mode,
}

struct LoadedWorkItem {
    idx: usize,
    path: PathBuf,
    mode: Mode,
    bytes: Result<Vec<u8>>,
}

#[derive(Clone, Copy)]
struct RatingModCombo {
    stored_mods: u32,
    calc_mods: u32,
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

// osu! legacy mod bitflags used as osu!.db star-rating keys.
const MOD_EZ: u32 = 1 << 1;
const MOD_TD: u32 = 1 << 2;
const MOD_HD: u32 = 1 << 3;
const MOD_HR: u32 = 1 << 4;
const MOD_DT: u32 = 1 << 6;
const MOD_HT: u32 = 1 << 8;
const MOD_NC: u32 = MOD_DT | (1 << 9);
const MOD_FL: u32 = 1 << 10;

const DIFFICULTY_ADJUST: &[u32] = &[0, MOD_EZ, MOD_HR];
const SPEED_ADJUST: &[u32] = &[0, MOD_DT, MOD_HT, MOD_NC];

static STD_MOD_COMBOS: OnceLock<Vec<RatingModCombo>> = OnceLock::new();
static TAIKO_MOD_COMBOS: OnceLock<Vec<RatingModCombo>> = OnceLock::new();
static CTB_MOD_COMBOS: OnceLock<Vec<RatingModCombo>> = OnceLock::new();
static MANIA_MOD_COMBOS: OnceLock<Vec<RatingModCombo>> = OnceLock::new();

fn product_mod_combos(groups: &[&[u32]]) -> Vec<u32> {
    let mut combos = vec![0];

    for group in groups {
        combos = combos
            .iter()
            .flat_map(|base| group.iter().map(move |option| base | option))
            .collect();
    }

    combos.sort_unstable();
    combos.dedup();
    combos
}

fn stored_mod_combos_for_mode(mode: Mode) -> Vec<u32> {
    match mode {
        Mode::Standard => product_mod_combos(&[
            &[0, MOD_TD],
            DIFFICULTY_ADJUST,
            SPEED_ADJUST,
            &[0, MOD_HD],
            &[0, MOD_FL],
        ]),
        Mode::Taiko | Mode::CatchTheBeat => {
            product_mod_combos(&[DIFFICULTY_ADJUST, SPEED_ADJUST, &[0, MOD_HD], &[0, MOD_FL]])
        }
        Mode::Mania => product_mod_combos(&[DIFFICULTY_ADJUST, SPEED_ADJUST]),
    }
}

fn build_rating_mod_combos(mode: Mode) -> Vec<RatingModCombo> {
    stored_mod_combos_for_mode(mode)
        .into_iter()
        .map(|stored_mods| RatingModCombo {
            stored_mods,
            calc_mods: calc_mods_for_mode(mode, stored_mods),
        })
        .collect()
}

fn rating_mod_combos_for_mode(mode: Mode) -> &'static [RatingModCombo] {
    match mode {
        Mode::Standard => STD_MOD_COMBOS.get_or_init(|| build_rating_mod_combos(Mode::Standard)),
        Mode::Taiko => TAIKO_MOD_COMBOS.get_or_init(|| build_rating_mod_combos(Mode::Taiko)),
        Mode::CatchTheBeat => {
            CTB_MOD_COMBOS.get_or_init(|| build_rating_mod_combos(Mode::CatchTheBeat))
        }
        Mode::Mania => MANIA_MOD_COMBOS.get_or_init(|| build_rating_mod_combos(Mode::Mania)),
    }
}

fn calc_mods_for_mode(mode: Mode, stored_mods: u32) -> u32 {
    let mut calc_mods = stored_mods;

    // Nightcore is persisted as NC|DT but has the same difficulty as DT.
    if calc_mods & MOD_NC == MOD_NC {
        calc_mods &= !MOD_NC;
        calc_mods |= MOD_DT;
    }

    match mode {
        Mode::Standard => {
            // HD only affects star rating through the flashlight skill.
            if calc_mods & MOD_FL == 0 {
                calc_mods &= !MOD_HD;
            }
        }
        Mode::Taiko | Mode::CatchTheBeat => {
            // Keep HD/FL as stored aliases for stable's exact DB keys, but they
            // are not difficulty-adjusting mods for these rulesets.
            calc_mods &= !(MOD_HD | MOD_FL);
        }
        Mode::Mania => {}
    }

    calc_mods
}

fn has_complete_ratings(beatmap: &Beatmap, mode: Mode) -> bool {
    let existing = beatmap.ratings(mode);
    let required = rating_mod_combos_for_mode(mode);
    required
        .iter()
        .all(|m| existing.iter().any(|(ms, _)| ms.bits() == m.stored_mods))
}

type StarRatings = Vec<(ModSet, f64)>;

fn calc_beatmap_ratings(osu_bytes: &[u8], osu_path: &Path, mode: Mode) -> Result<StarRatings> {
    let map = rosu_pp::Beatmap::from_bytes(osu_bytes)
        .with_context(|| format!("failed to parse {:?}", osu_path))?;

    map.check_suspicion()
        .with_context(|| format!("suspicious beatmap {:?}", osu_path))?;

    let combos = rating_mod_combos_for_mode(mode);
    let mut stars_by_calc_mods: Vec<(u32, f64)> = Vec::new();
    let mut ratings = Vec::with_capacity(combos.len());

    for combo in combos {
        let stars = match stars_by_calc_mods
            .iter()
            .find(|(calc_mods, _)| *calc_mods == combo.calc_mods)
        {
            Some((_, stars)) => *stars,
            None => {
                let attrs = Difficulty::new().mods(combo.calc_mods).calculate(&map);
                let stars = attrs.stars();
                stars_by_calc_mods.push((combo.calc_mods, stars));
                stars
            }
        };

        ratings.push((ModSet::from_bits(combo.stored_mods), stars));
    }

    Ok(ratings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has(mode: Mode, mods: u32) -> bool {
        rating_mod_combos_for_mode(mode)
            .iter()
            .any(|combo| combo.stored_mods == mods)
    }

    #[test]
    fn standard_mod_combos_include_hidden_and_nightcore_keys() {
        assert!(has(Mode::Standard, MOD_HD));
        assert!(has(Mode::Standard, MOD_HD | MOD_HR));
        assert!(has(Mode::Standard, MOD_HD | MOD_DT));
        assert!(has(Mode::Standard, MOD_HD | MOD_NC));
        assert!(has(Mode::Standard, MOD_HD | MOD_HR | MOD_DT));
        assert!(has(Mode::Standard, MOD_HD | MOD_HR | MOD_NC));
        assert!(has(Mode::Standard, MOD_HD | MOD_FL));
        assert!(has(
            Mode::Standard,
            MOD_TD | MOD_HD | MOD_FL | MOD_HR | MOD_NC
        ));
    }

    #[test]
    fn generated_mod_combos_skip_incompatible_pairs() {
        let standard = rating_mod_combos_for_mode(Mode::Standard);

        assert!(!standard
            .iter()
            .any(|combo| combo.stored_mods == MOD_EZ | MOD_HR));
        assert!(!standard
            .iter()
            .any(|combo| combo.stored_mods == MOD_DT | MOD_HT));
        assert!(!standard
            .iter()
            .any(|combo| combo.stored_mods == MOD_NC | MOD_HT));
    }

    #[test]
    fn calculation_mods_collapse_equivalent_aliases() {
        assert_eq!(calc_mods_for_mode(Mode::Standard, MOD_HD | MOD_DT), MOD_DT);
        assert_eq!(calc_mods_for_mode(Mode::Standard, MOD_HD | MOD_NC), MOD_DT);
        assert_eq!(
            calc_mods_for_mode(Mode::Standard, MOD_HD | MOD_FL | MOD_NC),
            MOD_HD | MOD_FL | MOD_DT
        );
        assert_eq!(
            calc_mods_for_mode(Mode::Taiko, MOD_HD | MOD_FL | MOD_NC),
            MOD_DT
        );
    }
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

    let mut work: Vec<WorkItem> = listing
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

            Some(WorkItem {
                idx: i,
                path,
                mode: bm.mode,
            })
        })
        .collect();

    work.sort_unstable_by(|a, b| a.path.cmp(&b.path).then(a.idx.cmp(&b.idx)));

    let total = work.len();
    if total == 0 {
        println!("Nothing to calculate.");
        return Ok(());
    }

    println!("Calculating difficulty for {} beatmaps...", total);
    println!(
        "Reading .osu files sequentially with {} file(s) of read-ahead...",
        cli.read_ahead
    );

    let pb = ProgressBar::new(total as u64);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("[{elapsed_precise}] {bar:50.cyan/blue} {pos}/{len} ({per_sec}) {msg}")
            .unwrap()
            .progress_chars("█▉▊▋▌▍▎▏ "),
    );

    let (tx, rx) = mpsc::sync_channel(cli.read_ahead);
    let reader = thread::spawn(move || {
        for item in work {
            let bytes =
                fs::read(&item.path).with_context(|| format!("failed to read {:?}", item.path));
            let loaded = LoadedWorkItem {
                idx: item.idx,
                path: item.path,
                mode: item.mode,
                bytes,
            };

            if tx.send(loaded).is_err() {
                break;
            }
        }
    });

    let (result_tx, result_rx) = mpsc::channel();
    let worker_pb = pb.clone();
    let worker = thread::spawn(move || {
        rx.into_iter()
            .par_bridge()
            .for_each_with(result_tx, |tx, loaded| {
                let result = loaded
                    .bytes
                    .and_then(|bytes| calc_beatmap_ratings(&bytes, &loaded.path, loaded.mode));
                worker_pb.inc(1);
                let _ = tx.send((loaded.idx, loaded.mode, result));
            });
    });

    let mut processed_count: u64 = 0;
    let mut success_count: u64 = 0;
    let mut errors: Vec<String> = Vec::new();

    for (idx, mode, outcome) in result_rx {
        processed_count += 1;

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

    if reader.join().is_err() {
        bail!("Reader thread panicked");
    }

    if worker.join().is_err() {
        bail!("Worker thread panicked");
    }

    pb.finish_with_message("done");

    if processed_count != total as u64 {
        bail!("Only processed {} of {} beatmaps", processed_count, total);
    }

    let fail_count = processed_count - success_count;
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
