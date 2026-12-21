<div align="center">
  <img src="assets/icon-256.png" width="128" height="128" alt="Oxide Reader icon">
  <h1>Oxide Reader</h1>
  <h3>Comic and manga reader, written in Rust</h3>
  <a href="https://oxidereader.xyz">Website</a> |
  <a href="SCREENSHOTS.md">Screenshots</a> |
  <a href="#features">Features</a> |
  <a href="CHANGELOG.md">Changelog</a> |
  <a href="#download">Download</a> |
  <a href="#build-from-source">Build</a>
</div>

## Screenshot

![Reading Ubunchu! from MangaDex in two-page manga mode](docs/screenshots/reader.png "Oxide Reader")

🖼️ [More screenshots](SCREENSHOTS.md)

## Features

- 📚 Reads `.cbz` `.cbr` `.cb7` `.zip` `.rar` `.7z` `.pdf` `.epub` and folders of images (`jpg` `png` `webp` `gif` `bmp` `tiff`)
- 📖 Single page, double page (cover shown alone) and webtoon (vertical scroll) layouts
- 🇯🇵 Manga mode: right-to-left reading, with the arrow keys following the reading direction
- 🔍 Fit to page, width or height, or original size, plus zoom and pan
- 🌐 [MangaDex](https://mangadex.org) built in: search, browse, read online, download chapters as CBZ
- 👤 MangaDex account sync: followed manga, new-chapter feed, reading status and read markers
- 📡 OPDS catalogs: read from Komga, Kavita, Calibre-Web and other OPDS servers
- 📈 Progress tracking with AniList and MyAnimeList
- 🗂️ Library with cover thumbnails, search, sorting, favorites, labels and "continue reading"
- 🔖 Bookmarks and remembered reading position for every comic
- 🗃️ Tabs: keep several comics open at once
- ⏭️ Next and previous chapter, from neighbouring files or the MangaDex chapter list
- 🎛️ Per-series presets: each series remembers its own layout, direction and image settings
- 🎨 Color filters: brightness, contrast, saturation, grayscale and invert
- 🖌️ AI colorizing of black-and-white pages with an ONNX model of your choice
- 🧮 Image interpolation: `nearest` `linear` `cubic` `gaussian` `lanczos3`
- ⌨️ Custom keyboard shortcuts and tap zones
- 🎮 Gamepad support (Xbox, PlayStation and generic controllers)
- 🌈 9 themes (Dark, Light, Midnight, OLED, Sepia, Forest, Rose, Frost, Sunset) plus your own custom colors
- ⚡ Fast: pages decode in the background and the next pages are loaded ahead of time

See the [changelog](CHANGELOG.md) for what changed in each version.

<a id="download"></a>
## Download

Get the latest version from the [Releases page](https://github.com/Elberto22/oxide-reader/releases/latest).

###### Windows
- `setup.exe`: installer (no admin rights needed; can register `.cbz` `.cbr` `.cb7` files)
- `portable.zip`: unzip and run; keeps its library and settings in a `data` folder next to the app

###### macOS (Apple Silicon)
- `.dmg`: drag Oxide Reader to Applications. The app is not notarized by Apple, so the first time, right-click it and choose **Open**.

###### Linux
- `.tar.gz`: unpack and run `./oxide-reader`

Prefer to compile it yourself? See [Build from source](#build-from-source).

## Build from source

**Requirements:** [Rust](https://rustup.rs) 1.88 or newer, and Git. Developed and tested on Windows; Linux and macOS builds are untested.

```sh
git clone https://github.com/Elberto22/oxide-reader.git
cd oxide-reader
cargo run --release
```

The app is built to `target/release/oxide-reader.exe`.

**PDF support** needs the Pdfium library next to the executable. Download `pdfium-win-x64.tgz` (or the build for your OS) from [bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries/releases) and copy `pdfium.dll` into `target/release/`. Everything else works without it.

**Tests:**

```sh
cargo test                          # offline tests
cargo test -- --ignored --nocapture # also runs the live MangaDex tests
```

## Setting up online features

| Feature | What you need |
| --- | --- |
| MangaDex browsing and downloads | Nothing, works out of the box |
| MangaDex account sync | A personal API client from [mangadex.org/settings](https://mangadex.org/settings) (*API Clients*). Enter its ID and secret with your username and password in **Settings → MangaDex**. |
| AniList | Create an app at [anilist.co/settings/developer](https://anilist.co/settings/developer) with the redirect URL `https://anilist.co/api/v2/oauth/pin`, then paste its Client ID in **Settings → Tracking**. |
| MyAnimeList | Create an app at [myanimelist.net/apiconfig](https://myanimelist.net/apiconfig) with the redirect URL `http://localhost:53682/callback`, then paste its Client ID in **Settings → Tracking**. |
| AI colorize | An ONNX colorization model; choose the file in **Settings → AI colorizing**. |

Passwords and tokens are stored in Windows Credential Manager, never in plain files.

## Contributing

Bug reports, ideas and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md).

## Credits

- Manga data and images from [MangaDex](https://mangadex.org). Oxide Reader is not affiliated with MangaDex. Scanlation groups are credited on every chapter, and the MangaDex integration follows their [acceptable usage policy](https://api.mangadex.org/docs/).
- Screenshots show [Ubunchu!](https://mangadex.org/title/a6bfedbc-9846-4a97-9fcb-77a426d978e6) by Hiroshi Seo, chapter 11 in the English translation by [Tarek Saier](https://sirtetris.gitlab.io/ubunchu-translation/), licensed under [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/).
- Inspired by [OpenComic](https://github.com/ollm/OpenComic).
- Built with [egui](https://github.com/emilk/egui), [pdfium-render](https://github.com/ajrcarey/pdfium-render), [ort](https://github.com/pykeio/ort) and many other great crates.

## License

Oxide Reader is free software under the [GNU General Public License v3.0](LICENSE).
