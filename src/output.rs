use crate::{Config, Result, layout::Shape};
use rstar::{Envelope, RTree};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Grid,
    Whole,
    Patches(usize),
}

#[derive(Clone, Copy)]
pub struct Region {
    pub origin: [usize; 2],
    pub size: [usize; 2],
}

impl Region {
    pub fn bounds(self, config: &Config) -> [i64; 4] {
        let step = i64::from(config.dbu_per_pixel);
        let x = i64::from(config.origin_dbu[0]) + self.origin[0] as i64 * step;
        let y = i64::from(config.origin_dbu[1]) + self.origin[1] as i64 * step;
        [
            x,
            y,
            x + self.size[0] as i64 * step,
            y + self.size[1] as i64 * step,
        ]
    }
}

pub fn fitted_view(scale: u32, trees: [&RTree<Shape>; 2]) -> Result<([i32; 2], [usize; 2])> {
    let bounds = trees
        .into_iter()
        .filter(|tree| tree.size() > 0)
        .map(|tree| tree.root().envelope())
        .reduce(|a, b| a.merged(&b))
        .ok_or("cannot fit an empty selected layer")?;
    let origin = bounds.lower().map(|v| v.floor() as i32);
    let ceiling = bounds.upper().map(|v| v.ceil() as i64);
    let pixels = [0, 1].map(|axis| {
        let span = (ceiling[axis] - i64::from(origin[axis])) as u64;
        span.div_ceil(u64::from(scale)) as usize
    });
    Ok((origin, pixels))
}

pub fn plan(
    config: &Config,
    [width, height]: [usize; 2],
) -> Result<impl Iterator<Item = (usize, usize, Region)> + use<>> {
    let patch_px = config.patch_px;
    let grid = matches!(config.output, Mode::Grid);
    let (rows, images) = match config.output {
        Mode::Grid => {
            let rows = height.div_ceil(patch_px);
            let images = rows
                .checked_mul(width.div_ceil(patch_px))
                .ok_or("too many patches")?;
            (rows, images)
        }
        Mode::Whole => (1, 1),
        Mode::Patches(count) => {
            if count == 0 || count as u128 > width as u128 * height as u128 {
                return Err(
                    "--patches count must be between 1 and the number of pixels in the field"
                        .into(),
                );
            }
            let preferred = (count as f64 * height as f64 / width as f64).sqrt().round() as usize;
            (
                preferred.clamp(count.div_ceil(width), count.min(height)),
                count,
            )
        }
    };
    let columns = images / rows;
    let extra = images % rows;
    if width.div_ceil(columns) > i32::MAX as usize || height.div_ceil(rows) > i32::MAX as usize {
        return Err("image exceeds the PNG dimension limit; choose more patches".into());
    }
    let edge = move |i: usize, span: usize, parts: usize| {
        if grid {
            i.saturating_mul(patch_px).min(span)
        } else {
            (i as u64 * span as u64 / parts as u64) as usize
        }
    };
    Ok((0..rows).flat_map(move |row| {
        let count = columns + usize::from(row < extra);
        let bottom = edge(row, height, rows);
        let top = edge(row + 1, height, rows);
        (0..count).map(move |col| {
            let left = edge(col, width, count);
            let right = edge(col + 1, width, count);
            (
                col,
                row,
                Region {
                    origin: [left, bottom],
                    size: [right - left, top - bottom],
                },
            )
        })
    }))
}
