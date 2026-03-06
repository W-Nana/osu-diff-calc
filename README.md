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

A backup (`osu!.db.bak`) is created before writing.

## Build

```bash
cargo build --release
```

Binary outputs to `target/release/osu-diff-calc`.
