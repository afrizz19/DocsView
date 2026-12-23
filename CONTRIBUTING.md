# Contributing to Docs View

Thanks for helping out. Bug reports, sample files and small fixes are all useful, and you don't need to know both Rust and Android to take part.

## Ways to help

- **Report a file that opens badly.** Use the [file problem form](https://github.com/afrizz19/DocsView/issues/new?template=file_problem.yml). A small sample file is the most useful thing you can attach. Issues are public, so remove anything private first.
- **Suggest a feature.** Use the [feature form](https://github.com/afrizz19/DocsView/issues/new?template=feature_request.yml).
- **Send a fix.** See the starter tasks below.

## Work on the parsers (Rust only)

You don't need Android Studio, the NDK or a phone to change how a format is parsed.

```sh
git clone https://github.com/afrizz19/DocsView.git
cd DocsView/rust
cargo test -p docs_core
```

Tests sit at the bottom of each file in `rust/docs_core/src/formats/`. Most build their sample documents in memory, so there are no fixture files to manage.

## Work on the app (Kotlin)

Install the [build prerequisites](README.md#build-from-source), connect a device or start an emulator, then run:

```sh
./gradlew :app:installDebug
```

The debug build has its own application ID, so it installs next to the release version. Gradle builds the Rust library and generates the Kotlin bindings for you.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how the two halves fit together.

## Starter tasks

Each of these is small and mostly lives in one file.

| Task | Where |
| --- | --- |
| Highlight Lua, Batch, Diff, GraphQL or Perl. They are detected but shown without colours. | `lang_style` and `is_keyword` in `formats/code.rs` |
| Stop Rust lifetimes such as `&'a str` from being coloured as strings | `highlight_line` in `formats/code.rs` |
| Stop `$#` in shell scripts from starting a comment | `highlight_line` in `formats/code.rs` |
| Give Go, C#, Swift and others their own keyword lists. They share a generic one today. | `is_keyword` in `formats/code.rs` |
| Treat files named `Makefile` and `Dockerfile` as code. They open as plain text today. | `detect_format` in `detect.rs` |
| Replace the raw `cfb` error on corrupt `.xls` files with a clearer message | `map_xls_error` in `formats/spreadsheets.rs` |
| Move hard-coded messages into `strings.xml` so the app can be translated | `app/src/main/kotlin/` |

Paths starting with `formats/` and `detect.rs` are under `rust/docs_core/src/`.

### Example: add highlighting for a language

1. In `formats/code.rs`, add the language to the matching group in `lang_style`, or add a new style if its comments work differently.
2. Add its keywords to `is_keyword`.
3. Add a test next to `highlights_rust_keywords_strings_and_comments`.
4. Run `cargo test -p docs_core`.

If the file extension isn't recognised yet, also add it to `format_from_extension` and `detect_code_language` in `detect.rs`.

## Project principles

These keep the app small and private. A change that breaks one needs a discussion in an issue first.

- **Offline.** No `INTERNET` permission and no broad storage permissions.
- **View-only.** The app never modifies the files it opens.
- **Small.** Adding a dependency needs a good reason.
- **Hard to crash.** A damaged file should show a clear error, so parsers return `DocError` and don't panic.

## Pull requests

- Keep each pull request to one change.
- Add a test when you change a parser.
- Add before and after screenshots when you change the interface.
- CI runs the Rust tests and builds the app on every pull request.
