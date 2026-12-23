<div align="center">

<img src="docs/images/icon.png" width="88" alt="">

# Docs View

**Open almost any document on Android. Offline, in a 2.3 MB app.**

PDF, Word, Excel, PowerPoint, EPUB, Markdown and code, with no internet permission.

[![CI](https://github.com/afrizz19/DocsView/actions/workflows/ci.yml/badge.svg)](https://github.com/afrizz19/DocsView/actions/workflows/ci.yml)
[![Android 8.0+](https://img.shields.io/badge/Android-8.0%2B-1F5F5B)](#install)
[![License: MIT](https://img.shields.io/github/license/afrizz19/DocsView)](LICENSE)

[**Download the APK**](https://github.com/afrizz19/DocsView/releases/latest/download/DocsView-arm64-v8a.apk) · [Other downloads](#install) · [Contribute](CONTRIBUTING.md) · [Report a problem](https://github.com/afrizz19/DocsView/issues/new/choose)

<br>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/screens-dark.png">
  <img src="docs/images/screens-light.png" width="100%" alt="Four Docs View screens: a Word document with headings and a table, a spreadsheet with sheet tabs, a slide with speaker notes, and highlighted Python code">
</picture>

</div>

## Why Docs View

- **Private by design.** The app has no `INTERNET` permission, so it can't upload your files. It only sees the files you open.
- **One small app.** It covers 16 formats in a 2.3 MB download.
- **Fast.** It cold starts in under 300 ms on a Xiaomi 2201116SG, and loads long files in small pieces as you scroll.
- **Remembers your place.** Reopen a recent file at the same page, line, sheet, slide or chapter.
- **Easy on the eyes.** Light and dark themes, adjustable text size, and a night mode for PDFs.

## Install

Docs View needs Android 8.0 or later.

| Your device | Download |
| --- | --- |
| Most phones and tablets | [DocsView-arm64-v8a.apk](https://github.com/afrizz19/DocsView/releases/latest/download/DocsView-arm64-v8a.apk) (2.3 MB) |
| x86_64 devices and emulators | [DocsView-x86_64.apk](https://github.com/afrizz19/DocsView/releases/latest/download/DocsView-x86_64.apk) (2.4 MB) |
| Not sure | [DocsView-universal.apk](https://github.com/afrizz19/DocsView/releases/latest/download/DocsView-universal.apk) (5.0 MB) |

Open the APK on your device and allow installs from your browser or file manager when Android asks. Then tap **Open file**, or choose Docs View from **Open with** in another app.

> [!NOTE]
> These APKs are signed with a debug key and meant for sideloading. A later release signed with a different key would need a fresh install.

## What it opens

| Type | Files | What you get |
| --- | --- | --- |
| PDF | `.pdf` | Pinch and double-tap zoom, night mode |
| Word | `.docx` `.odt` | Headings, text styles, links, lists, tables and images |
| Rich text | `.rtf` | Text with bold, italic and underline |
| Spreadsheets | `.xlsx` `.xlsm` `.xls` `.ods` `.csv` `.tsv` | Sheet tabs and a scrolling grid |
| Presentations | `.pptx` `.odp` | Slide by slide, with tables, images and speaker notes |
| Books | `.epub` | Chapters and images, in a locked-down reader |
| Text and code | `.txt` `.log` `.md` `.kt` `.rs` `.py` `.js` `.json` `.sql` and more | Formatted Markdown, syntax colours, line numbers |
| Older Office files | `.doc` `.ppt` | Readable text only |

### What it doesn't do

- **Edit files.** Docs View is a reader and never changes your documents.
- **Match page layouts exactly.** Word and PowerPoint files are shown as clean, readable content, not pixel-perfect pages.
- **Recalculate formulas.** Spreadsheets show the last saved values.
- **Open password-protected Office files.**

## How it works

A Rust core detects and parses each file, and a thin Kotlin app draws the result with plain Android Views. There is no Compose or Material Components, which helps keep it small.

```mermaid
flowchart LR
    F[Your file] --> D[Rust: detect format] --> P[Rust: parse a small window] --> V[Kotlin: draw it]
    V -- you scroll --> P
```

Files from strangers can be hostile, so archives have size limits, parser crashes are caught before they reach the app, and EPUB books run without JavaScript or network access. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) has the full design.

<details>
<summary><b>Measurements</b></summary>

<br>

Release build on a Xiaomi 2201116SG (`arm64-v8a`, Android 17):

| Metric | Result |
| --- | --- |
| Cold start (`am start -W`, 3 runs) | 272–290 ms |
| APK size (`DocsView-arm64-v8a.apk`) | 2,369,873 bytes |
| Permissions (`aapt2 dump permissions`) | Only `com.docsview.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION` |
| 16 KB page alignment (`zipalign -c -P 16 -v 4`) | Verification successful |

</details>

## Contribute

Found a file that opens badly? [Report it](https://github.com/afrizz19/DocsView/issues/new?template=file_problem.yml) and attach a sample if you can share one.

Want to write code? You can work on the parsers with only Rust installed, without Android Studio or a phone:

```sh
git clone https://github.com/afrizz19/DocsView.git
cd DocsView/rust
cargo test -p docs_core
```

[CONTRIBUTING.md](CONTRIBUTING.md#starter-tasks) lists small starter tasks, such as adding syntax colours for Lua.

## Build from source

You need:

- JDK 21
- Android SDK 36 and NDK `28.2.13676358`
- Rust with the `aarch64-linux-android` and `x86_64-linux-android` targets
- `cargo-ndk` (`cargo install cargo-ndk`)

```sh
./gradlew :app:assembleRelease
```

On Windows, use `.\gradlew.bat`. Gradle builds the Rust library and its Kotlin bindings for you, and the APKs land in `app/build/outputs/apk/release/`.

Release builds use your local debug key. Set up your own keystore in Gradle before distributing them.

## License

[MIT](LICENSE)
