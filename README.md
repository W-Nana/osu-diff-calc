# osu-diff-calc

Multi-threaded osu! star rating recalculator. Reads `osu!.db`, recalculates difficulty ratings using [rosu-pp](https://github.com/MaxOhn/rosu-pp), and writes back.

## Usage

```bash
osu-diff-calc --db /path/to/osu!.db --songs /path/to/Songs
```

### Options

| Flag | Description |
|------|-------------|
| `--db` | Path to `osu!.db` |
| `--songs` | Path to the osu! `Songs` folder |
| `--missing-only` | Only recalculate maps with missing or incomplete ratings |
| `-j, --threads` | Number of threads (defaults to all cores) |
| `--read-ahead` | Number of `.osu` files to buffer after sequential reads (default: 256) |

A backup (`osu!.db.bak`) is created before writing.

For HDD-backed `Songs` folders, use a moderate thread count and keep sequential
read-ahead enabled to reduce random seek pressure:

```bash
osu-diff-calc --db /path/to/osu!.db --songs /path/to/Songs -j 4 --read-ahead 256
```

## Build

```bash
cargo build --release
```

Binary outputs to `target/release/osu-diff-calc`.
