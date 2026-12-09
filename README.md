# SEMSynth

SEMSynth is a Rust tool for generating synthetic scanning electron microscope (SEM) images from GDSII layouts. It applies controlled opens, bridges, and rectangular edits, then exports aligned nominal and edited images, pixel-level change masks, and coordinates for semiconductor inspection research.

## Proof from the Wallace tree multiplier

![Nominal and edited Metal 1 crops show a verified bridge and open in the Wallace multiplier, with aligned defect masks](docs/images/wallace-defect-comparison.png)

The images above were rendered from Metal 1 geometry in a Nangate45 4-bit Wallace tree multiplier at 2.5 nm/pixel. The pipeline verified the bridge and open between selected same-layer anchors. A 400-tile run reconstructed the 2,560 × 2,560 field exactly across all three channels. Three tiles contained 890 changed pixels total. The [feature-bearing patch gallery](docs/images/wallace-patch-gallery.png) shows those three tiles followed by clean examples with visible metal.

## Setup

Install [Rust and Cargo](https://rustup.rs/) with a stable toolchain. The release build and tests were verified with Rust 1.100.1 on macOS arm64. A first build needs access to the locked Cargo dependencies.

```sh
git clone https://github.com/Yoshida28/SEMSynth.git
cd SEMSynth
cargo build --release --locked
cargo test --locked
```

## Try the bundled example

The [demo GDSII](examples/demo.gds) is a purpose-built fixture. [example.json](example.json) selects its top cell, layer, field of view, and two defect rectangles.

```sh
mkdir -p runs
cargo run --release --locked -- inspect examples/demo.gds
cargo run --release --locked -- run examples/demo.gds example.json runs/demo --patches 400
```

Open `runs/demo/sem/0_0.png`, `runs/demo/clean/0_0.png`, and `runs/demo/mask/0_0.png` in an image viewer. This first tile contains both demo edits.

![Reproducible demo tile showing nominal geometry, an edited image, and a change mask](docs/images/demo-comparison.png)

## Use your own GDSII

1. Run `inspect path/to/layout.gds` to list root cells, layer/datatype pairs, and the physical size of one database unit (DBU).
2. Copy `example.json` to a new config. Set `top_cell`, `layer`, and `datatype`. Set `dbu_per_pixel`, or use your target sampling to calculate it from the reported DBU size. Use `"defects": []` for an unedited control.
3. Choose a fresh output path. Use `--fit` to frame the entire selected layer, or set `origin_dbu`, `grid`, and `patch_px` for a specific field.

```sh
# One image per channel, with automatic framing
cargo run --release --locked -- render layout.gds config.json runs/whole --fit --whole

# Edit the layout and generate exactly 25 tiles
cargo run --release --locked -- run layout.gds config.json runs/tiles --fit --patches 25

# Open an interactive terminal session
cargo run --release --locked -- interactive layout.gds config.json
```

The interactive session supports `/help`, Tab completion, Up/Down history, `/status`, and `/undo`. Use `/whole` or `/patches N` to choose the output, then `/run NEW_DIR` to apply the pending plan. `/induce NEW.gds` writes the edited layout alone.

## Defect operations

| Option | Arguments | Effect |
| --- | --- | --- |
| `--add` | `X0 Y0 X1 Y1` | Add material inside the selected rectangle. |
| `--remove` | `X0 Y0 X1 Y1` | Remove material inside the selected rectangle. |
| `--connect` | `AX AY BX BY WIDTH` | Insert a horizontal or vertical bridge between two previously disconnected material anchors. |
| `--disconnect` | `AX AY BX BY X0 Y0 X1 Y1` | Cut the rectangle and verify that the two anchors are separated. |

Use integer DBU coordinates in the top cell. The `run` and `induce` commands accept repeatable defect options. When supplied, they replace the config's defect list. Anchors must be inside material. Connectivity checks treat shared edges and positive-area overlaps as conducting on the selected layer. Electrical paths through vias or other layers are outside this model.

These verified connection commands work with the bundled fixture.

```sh
cargo run --release --locked -- induce examples/demo.gds example.json runs/edited.gds \
  --connect 136 184 185 184 8 \
  --disconnect 91 110 91 155 78 122 106 146
```

## Outputs and imaging

| Path | Contents |
| --- | --- |
| `defective.gds` | Edited layout library. Control renders export a layout copy. |
| `sem/<col>_<row>.png` | Rendered 8-bit grayscale SEM-style image. |
| `clean/<col>_<row>.png` | Matched nominal image. |
| `mask/<col>_<row>.png` | Fraction of 4 × 4 subpixel samples that changed occupancy. Zero indicates no geometric change. |
| `manifest.csv` | Tile paths, DBU bounds, nm/pixel, and changed-pixel counts. |
| `config.json` | Effective settings and seed for reproducibility. |

The renderer flattens the selected layer, preserves holes, and indexes polygons with an R-tree. It rasterizes each field with subpixel sampling and a border halo, then applies a configurable beam kernel, edge contrast, and seeded shot-like, read, and scanline noise. Large fields stream into PNGs in bands. The imaging model is a 2D approximation. Calibration against measured SEM is needed to reproduce a specific instrument.

The core uses Rust and Cargo, with `gds21` for layout I/O, `geo` for polygon operations, `rstar` for spatial indexing, `png` for image output, Serde for JSON, and Rustyline and Shlex for terminal input.

## Validation

- The 15 tests cover hierarchy, hole preservation, subpixel defects, connection verification, whole-field reconstruction, configuration, and interactive CLI behavior.
- In five timed release runs on the same macOS arm64 host, the 400-patch Wallace case had a median end-to-end runtime of 0.481 s. This measures image generation and output writes.
- The [MIT license](LICENSE) applies to the repository.
