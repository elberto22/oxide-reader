# Contributing to Oxide Reader

Thanks for helping! Bug reports, feature ideas and pull requests are all welcome.

## Reporting a bug

Open an issue with:
- what you did, what you expected and what happened instead
- the file format (CBZ, PDF, MangaDex, ...) and, if possible, a file that shows the problem
- your Windows version

## Pull requests

1. Fork the repo and create a branch from `main`.
2. Keep changes focused: one fix or feature per pull request.
3. Run the checks before you push:
   ```sh
   cargo fmt
   cargo clippy
   cargo test
   ```
4. Describe what changed and how you tested it.

## Code layout

| File | What it does |
| --- | --- |
| `src/main.rs` | App window, sidebar, library, settings, tabs |
| `src/reader.rs` | The reading view and page loading |
| `src/source.rs` | Opening archives, PDFs, EPUBs and folders; image filters |
| `src/mangadex.rs` | MangaDex API client and screens |
| `src/opds.rs` | OPDS catalog client and screen |
| `src/tracking.rs` | AniList and MyAnimeList |
| `src/input.rs` | Shortcuts, tap zones, gamepad |
| `src/theme.rs` | Themes |
| `src/colorize.rs` | AI colorizing |
| `src/db.rs` | Library database (SQLite) |
| `src/net.rs` | HTTP client, background tasks, saved secrets |

By contributing you agree that your work is licensed under the [GPL-3.0](LICENSE).
