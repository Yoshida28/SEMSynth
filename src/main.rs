mod cli;
mod layout;
mod output;
mod render;
mod session;

use gds21::GdsLibrary;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{BufWriter, Write},
    path::Path,
    process::ExitCode,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    top_cell: String,
    layer: i16,
    datatype: i16,
    origin_dbu: [i32; 2],
    grid: [usize; 2],
    patch_px: usize,
    dbu_per_pixel: u32,
    #[serde(default)]
    defects: Vec<Defect>,
    #[serde(default)]
    output: output::Mode,
    #[serde(default)]
    fit: bool,
    #[serde(default)]
    seed: u64,
    #[serde(default)]
    imaging: Imaging,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct Imaging {
    beam_kernel: [f32; 3],
    background: f32,
    material_contrast: f32,
    edge_gain: f32,
    directional_gain: f32,
    shot_noise: f32,
    read_noise: f32,
    scanline_noise: f32,
}

impl Default for Imaging {
    fn default() -> Self {
        Self {
            beam_kernel: [6., 4., 1.],
            background: 42.,
            material_contrast: 96.,
            edge_gain: 102.,
            directional_gain: 12.,
            shot_noise: 0.48,
            read_noise: 1.6,
            scanline_noise: 1.3,
        }
    }
}

impl Imaging {
    fn validate(&self) -> Result<()> {
        if self.beam_kernel.iter().any(|&v| !(0. ..=255.).contains(&v))
            || self.beam_kernel == [0.; 3]
        {
            return Err("imaging.beam_kernel requires weights between 0 and 255 with at least one positive weight".into());
        }
        for (name, value, min) in [
            ("background", self.background, 0.),
            ("material_contrast", self.material_contrast, -255.),
            ("edge_gain", self.edge_gain, 0.),
            ("directional_gain", self.directional_gain, -255.),
            ("shot_noise", self.shot_noise, 0.),
            ("read_noise", self.read_noise, 0.),
            ("scanline_noise", self.scanline_noise, 0.),
        ] {
            if !(min..=255.).contains(&value) {
                return Err(format!("imaging.{name} must be between {min} and 255").into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Defect {
    operation: Operation,
    rect_dbu: [i32; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchors_dbu: Option<[[i32; 2]; 2]>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Remove,
    Add,
}

impl Config {
    fn validate(&self) -> Result<()> {
        if self.top_cell.is_empty()
            || !(1..=1024).contains(&self.patch_px)
            || self.dbu_per_pixel == 0
            || self.grid.contains(&0)
        {
            return Err(
                "set a top cell, patch_px between 1 and 1024, and a positive scale and grid".into(),
            );
        }
        let mut field_end = None;
        if !self.fit {
            let mut end = [0; 2];
            for (axis, boundary) in end.iter_mut().enumerate() {
                let span = self.patch_px as i128
                    * i128::from(self.dbu_per_pixel)
                    * self.grid[axis] as i128;
                *boundary = i32::try_from(i128::from(self.origin_dbu[axis]) + span)
                    .map_err(|_| "patch grid extends outside the GDSII coordinate range")?;
            }
            field_end = Some(end);
        }
        for (index, defect) in self.defects.iter().enumerate() {
            let [x0, y0, x1, y1] = defect.rect_dbu;
            let [left, bottom] = self.origin_dbu;
            if x0 >= x1
                || y0 >= y1
                || field_end
                    .is_some_and(|[right, top]| x0 < left || y0 < bottom || x1 > right || y1 > top)
            {
                return Err(format!(
                    "defect {} must have positive area and fit inside any configured field of view",
                    index + 1
                )
                .into());
            }
            for previous in &self.defects[..index] {
                let [a, b, c, d] = previous.rect_dbu;
                if x0 < c && a < x1 && y0 < d && b < y1 {
                    return Err(format!(
                        "defect {} overlaps a previous defect rectangle",
                        index + 1
                    )
                    .into());
                }
            }
        }
        self.imaging.validate()
    }
}

fn generate(input: &Path, mut config: Config, output: &Path) -> Result<()> {
    config.validate()?;
    let mut library = GdsLibrary::load(input)?;
    let nm_per_dbu = library.units.db_unit() * 1e9;
    if !nm_per_dbu.is_finite() || nm_per_dbu <= 0. {
        return Err("invalid GDSII database unit".into());
    }
    let (clean, defective) = layout::edit(&mut library, &config)?;
    let dimensions = if config.fit {
        let (origin, dimensions) = output::fitted_view(config.dbu_per_pixel, [&clean, &defective])?;
        config.origin_dbu = origin;
        dimensions
    } else {
        config.grid.map(|axis| axis * config.patch_px)
    };
    let images = output::plan(&config, dimensions)?;
    fs::create_dir(output)?;
    for folder in ["sem", "clean", "mask"] {
        fs::create_dir(output.join(folder))?;
    }
    library.save(output.join("defective.gds"))?;
    fs::write(
        output.join("config.json"),
        serde_json::to_string_pretty(&config)?,
    )?;

    let temporary_manifest = output.join("manifest.tmp");
    let mut manifest = BufWriter::new(fs::File::create(&temporary_manifest)?);
    writeln!(
        manifest,
        "col,row,x_min_dbu,y_min_dbu,x_max_dbu,y_max_dbu,nm_per_pixel,changed_pixels,sem,clean,mask"
    )?;
    let nm_per_pixel = nm_per_dbu * f64::from(config.dbu_per_pixel);
    let mut has_sampled_defect = false;
    let mut written = 0;
    for (col, row, region) in images {
        let name = format!("{col}_{row}.png");
        let paths = ["sem", "clean", "mask"].map(|folder| output.join(folder).join(&name));
        let changed = render::write_region(
            &config,
            &clean,
            &defective,
            region,
            paths.each_ref().map(|p| p.as_path()),
        )?;
        let [x0, y0, x1, y1] = region.bounds(&config);
        has_sampled_defect |= changed > 0;
        writeln!(
            manifest,
            "{col},{row},{x0},{y0},{x1},{y1},{nm_per_pixel},{changed},sem/{name},clean/{name},mask/{name}"
        )?;
        written += 1;
    }
    if !config.defects.is_empty() && !has_sampled_defect {
        return Err(
            "no defect reached a mask sample; use a smaller dbu_per_pixel or larger defects".into(),
        );
    }
    manifest.flush()?;
    drop(manifest);
    fs::rename(temporary_manifest, output.join("manifest.csv"))?;
    println!("Wrote {written} image set(s) to {}", output.display());
    Ok(())
}

fn main() -> ExitCode {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    match cli::execute(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sem_synth: {error}");
            ExitCode::FAILURE
        }
    }
}
