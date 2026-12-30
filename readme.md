<p align="center">
  <img src="https://raw.githubusercontent.com/janosh/pdf-compressor/840821cea3da4d2a4fa989732ebea071bfe1f988/assets/pdf-compressor.svg" alt="PDF Compressor" height=150>
</p>

<h3 align="center">

[![CI](https://github.com/janosh/pdf-compressor/actions/workflows/ci.yml/badge.svg)](https://github.com/janosh/pdf-compressor/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/pdf-compressor?logo=rust)](https://crates.io/crates/pdf-compressor)
[![PyPI](https://img.shields.io/pypi/v/pdf-compressor?logo=pypi&logoColor=white)](https://pypi.org/project/pdf-compressor)
[![PyPI Downloads](https://img.shields.io/pypi/dm/pdf-compressor?logo=icloud&logoColor=white)](https://pypistats.org/packages/pdf-compressor)

</h3>

Batch-compress PDFs from the command line. Everything runs on your machine: no uploads, no account, no API key.

By default, compression is lossless. Every page looks exactly the same afterwards, only the way it's stored changes. For image-heavy PDFs, `--images` trades some image resolution for much smaller files.

## Installation

A single self-contained binary, installable either way:

```sh
pip install pdf-compressor  # prebuilt wheels, no Rust toolchain needed
cargo install pdf-compressor
```

## Usage

```sh
pdf-compressor **/*.pdf            # writes foo-compressed.pdf next to each foo.pdf
pdf-compressor docs/ -o out/ -s "" # all PDFs under docs/ into out/ with original names
pdf-compressor -i report.pdf       # replace original (moved to the system trash)
pdf-compressor --images 150dpi scan.pdf # much smaller if the PDF contains large images
pdf-compressor --max-size 5MB form.pdf  # best quality that fits an upload limit
pdf-compressor -n report.pdf       # only show what takes up space and what could be saved
```

All inputs are validated (output paths, stats file type, file existence) before anything is compressed. A file that can't be compressed is reported and left untouched while the others go on. That includes damaged PDFs and digitally signed ones, whose signature would become invalid. If `-i` can't move the result into place, the original is in the trash.

## Options

| Flags                            | Default              | Description                                                                                                                                                                        |
| -------------------------------- | -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--images`                       | `keep`               | What may happen to embedded images, from best to smallest: `keep` (lossless), `200dpi` (close to the original even when zoomed in), `150dpi`, `100dpi` (slightly blurry) or `75dpi`.|
| `--max-size`                     |                      | Use the best `--images` setting that gets each PDF to this size, e.g. `5MB` (5 million bytes) or `800KB`. PDFs that can't get there count as failed. Conflicts with `--images`.    |
| `-n/--dry-run`                   | off                  | Save nothing. Shows how much smaller PDFs would get, what takes up space in them and why images were left alone.                                                                   |
| `--strip-tags`                   | off                  | Remove the tags screen readers use to navigate PDFs. Can save a lot of space in text-only PDFs but makes them less accessible.                                                     |
| `-i/--inplace`                   | off                  | Replace originals with compressed PDFs. Originals go to the system trash (macOS Trash, Windows Recycle Bin, freedesktop trash on Linux). Conflicts with `--suffix` and `--outdir`. |
| `-s/--suffix`                    | `-compressed`        | Appended to compressed file names. May be empty together with `--outdir`.                                                                                                          |
| `-o/--outdir`                    | next to input        | Directory to write compressed PDFs into (created if missing).                                                                                                                      |
| `--min-red/--min-size-reduction` | 10 with `-i`, else 0 | Only keep compressed files that are more than this many percent smaller.                                                                                                           |
| `--password`                     |                      | Password to open protected PDFs, shared by all inputs. Pass `""` for PDFs that open without one but restrict e.g. printing. Compressed PDFs are saved without protection.          |
| `--write-stats-path`             |                      | Write per-file original vs compressed sizes and actions taken to a `.csv` file.                                                                                                    |
| `-v/--version`                   |                      | Print the version.                                                                                                                                                                 |

## prek hook

Keeps PDFs in a git repo small by compressing them when they're committed. Add this to your `prek.toml` and pick the latest release as `rev`:

```toml
[[repos]]
repo = "https://github.com/janosh/pdf-compressor"
rev = "v0.6.0"
hooks = [{ id = "pdf-compressor" }]
```

It's lossless and replaces files only if they get more than 10% smaller. To also shrink images, use `hooks = [{ id = "pdf-compressor", args = ["--images", "150dpi", "--"] }]`. Images are only recompressed once, so committing a PDF again doesn't lower its quality further. Signed or encrypted PDFs make the hook fail, list them under `exclude`.

## How it works

Lossless compression repacks text, fonts, graphics and uncompressed data at the highest level, stores repeated content such as logos and fonts only once and drops data no page refers to. Baseline JPEGs are repacked as progressive ones and other 8-bit images as differences between neighboring pixels, as in PNG files, where that's smaller. Both keep every pixel. Black-and-white images such as faxes and scans are stored as JBIG2 where that's smaller, keeping every pixel. JBIG2's "similar letters" mode, which has made scanners swap digits, is never used.

Type 1 fonts, the kind most LaTeX PDFs embed, are converted to CFF if that makes them smaller. Fonts with unusual features stay as they are. Both formats store the same outlines, widths and hints, but Type 1 encrypts them, which keeps them from being compressed. This often halves the size of LaTeX documents without photos.

With `--images`, images shown at a higher resolution than the target are scaled down, then saved as JPEG at the lowest quality that still looks like the scaled image. That's decided per image by comparing small patches in a perceptual color space at two zoom levels, checking for lost detail, shifted colors and noise in smooth areas. The worst patch counts, so one blurred label or washed-out line is enough to reject a quality level. A similar, more tolerant check keeps the resolution higher where scaling down to the target would blur fine text or lines. Black-and-white images are never scaled down.

Compressed PDFs use features of PDF 1.5, so they no longer conform to PDF/A-1. They also aren't linearized ("optimized for fast web view").

## Migrating from v0.5

v0.5 and earlier sent PDFs to the iLovePDF API. Compression is now local, so:

- `--set-api-key`, `--report-quota`, `ILOVEPDF_PUBLIC_KEY` and `ILOVEPDF_API_URL` are gone. You can delete `~/.config/pdf-compressor/api-key`.
- `--compression-level` was replaced by `--images`. The default no longer touches images. Use `--images 150dpi` for sizes closest to the old default.
- Signed PDFs, and protected ones without `--password`, are refused.

## Migrating from v0.4 (Python)

v0.5 is a Rust rewrite. The CLI keeps its flags with these exceptions:

- The Python API (`from pdf_compressor import compress, Compress`) is gone. Call the CLI via `subprocess`.
- `--verbose`, `--on-no-files` and `--on-bad-files` were removed: finding no PDFs exits 0 silently, passing a non-PDF file is an error, and results always show paths as given.
- `--debug` was removed.
- `--outdir` now actually places the compressed PDFs there (it previously only changed where the download was staged).
- `--write-stats-path` writes CSV only (no more JSON/Excel/HTML or pandas dependency), and other extensions are an error instead of silently writing nothing.
- `.pdfa`/`.pdfx` extensions are no longer picked up; only `.pdf` (any case).
- Errors exit with code 1 and a one-line message instead of a Python traceback.
