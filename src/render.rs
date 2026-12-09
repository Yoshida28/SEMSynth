use crate::layout::Shape;
use crate::{Config, Result, output::Region};
use rstar::{AABB, RTree};
use std::{
    fs::File,
    io::{BufWriter, Write},
    ops::Range,
    path::Path,
};

const SAMPLES: usize = 4;
const HALO: usize = 3;

pub struct Patch {
    pub clean: Vec<u8>,
    pub sem: Vec<u8>,
    pub mask: Vec<u8>,
}

fn raster(
    tree: &RTree<Shape>,
    left: f64,
    top: f64,
    step: f64,
    width: usize,
    height: usize,
) -> Vec<u8> {
    let mut samples = vec![0; width * height];
    let query = AABB::from_corners(
        [left, top - step * height as f64],
        [left + step * width as f64, top],
    );
    let mut crossings = Vec::<f64>::new();
    let column_bound = |distance: f64| ((distance / step - 0.5).ceil() as usize).min(width);
    // Image rows run downward, reversing the half-open edge convention.
    let row_bound = |distance: f64| (((distance / step - 0.5).floor() + 1.) as usize).min(height);
    for shape in tree.locate_in_envelope_intersecting(&query) {
        let first = row_bound(top - shape.bounds.upper()[1]);
        let last = row_bound(top - shape.bounds.lower()[1]);
        for row in first..last {
            let y = top - (row as f64 + 0.5) * step;
            crossings.clear();
            let rings = std::iter::once(shape.polygon.exterior()).chain(shape.polygon.interiors());
            // Pair crossings per shape so another polygon can still fill part of a hole.
            for edge in rings.flat_map(geo::LineString::lines) {
                let (a, b) = (edge.start, edge.end);
                if (a.y > y) != (b.y > y) {
                    crossings.push(a.x + (b.x - a.x) * ((y - a.y) / (b.y - a.y)));
                }
            }
            crossings.sort_unstable_by(f64::total_cmp);
            for &[x0, x1] in crossings.as_chunks::<2>().0 {
                let start = column_bound(x0 - left);
                let end = column_bound(x1 - left);
                samples[row * width + start..row * width + end].fill(1);
            }
        }
    }
    samples
}

fn subpixel_rows(sample_width: usize, px: usize, py: usize) -> impl Iterator<Item = Range<usize>> {
    let x = px * SAMPLES;
    let y = py * SAMPLES;
    (y..y + SAMPLES).map(move |row| {
        let start = row * sample_width + x;
        start..start + SAMPLES
    })
}

fn coverage(samples: &[u8], sample_width: usize, px: usize, py: usize) -> f32 {
    let count: u8 = subpixel_rows(sample_width, px, py)
        .map(|range| samples[range].iter().sum::<u8>())
        .sum();
    f32::from(count) / (SAMPLES * SAMPLES) as f32
}

fn blur(image: &[f32], width: usize, height: usize, weights: [f32; 3]) -> Vec<f32> {
    let [center, near, far] = weights;
    let sum = center + 2. * (near + far);
    let kernel = [far, near, center, near, far].map(|weight| weight / sum);
    let mut horizontal = vec![0.; width * height];
    let mut blurred = vec![0.; width * height];
    for y in 0..height {
        for x in 2..width - 2 {
            let index = y * width + x;
            horizontal[index] = kernel
                .iter()
                .enumerate()
                .map(|(k, weight)| image[index + k - 2] * weight)
                .sum::<f32>();
        }
    }
    for y in 2..height - 2 {
        for x in 2..width - 2 {
            let index = y * width + x;
            blurred[index] = kernel
                .iter()
                .enumerate()
                .map(|(k, weight)| horizontal[index + k * width - 2 * width] * weight)
                .sum::<f32>();
        }
    }
    blurred
}

fn unit_noise(key: u64) -> f32 {
    let mut v = key.wrapping_add(0x9e3779b97f4a7c15);
    v = (v ^ (v >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    v = (v ^ (v >> 27)).wrapping_mul(0x94d049bb133111eb);
    v ^= v >> 31;
    let sum = (v & 65535) + ((v >> 16) & 65535) + ((v >> 32) & 65535) + (v >> 48);
    // Four centered uniforms, normalized to approximately unit variance.
    (sum as f32 / 65535. - 2.) * 3_f32.sqrt()
}

fn digital(value: f32) -> u8 {
    value.round().clamp(0., 255.) as u8
}

fn render_region(
    config: &Config,
    clean: &RTree<Shape>,
    defective: &RTree<Shape>,
    region: Region,
) -> Patch {
    let imaging = &config.imaging;
    let [x0, y0] = region.origin;
    let [width, height] = region.size;
    let step = f64::from(config.dbu_per_pixel);
    let [left, _, _, top] = region.bounds(config);
    let padded_width = width + 2 * HALO;
    let padded_height = height + 2 * HALO;
    let sample_width = padded_width * SAMPLES;
    let rasterize = |tree| {
        raster(
            tree,
            left as f64 - HALO as f64 * step,
            top as f64 + HALO as f64 * step,
            step / SAMPLES as f64,
            sample_width,
            padded_height * SAMPLES,
        )
    };
    let before = rasterize(clean);
    let after = rasterize(defective);
    let optics = |samples: &[u8]| {
        let mut image = Vec::with_capacity(padded_width * padded_height);
        for y in 0..padded_height {
            for x in 0..padded_width {
                image.push(coverage(samples, sample_width, x, y));
            }
        }
        blur(&image, padded_width, padded_height, imaging.beam_kernel)
    };
    let before_blur = optics(&before);
    let after_blur = optics(&after);
    let mut patch = Patch {
        clean: Vec::with_capacity(width * height),
        sem: Vec::with_capacity(width * height),
        mask: Vec::with_capacity(width * height),
    };
    for y in 0..height {
        let scan_y = (y0 + height - 1 - y) as u64;
        let row_key = scan_y.wrapping_mul(0xa24baed4963ee407) ^ config.seed;
        let line_noise = imaging.scanline_noise * unit_noise(row_key ^ 0xdaa66d2c7ddef743);
        for x in 0..width {
            let scan_x = (x0 + x) as u64;
            let key = row_key ^ scan_x.wrapping_mul(0x9fb21c651e98df25);
            let shot = unit_noise(key ^ 0x6687a95112cb54cd);
            let read = imaging.read_noise * unit_noise(key ^ 0x72f75454bf3b90b9);
            let i = (y + HALO) * padded_width + x + HALO;
            let sem = |image: &[f32]| {
                let dx = image[i + 1] - image[i - 1];
                let dy = image[i + padded_width] - image[i - padded_width];
                let edge = dx.hypot(dy);
                let signal = imaging.background
                    + imaging.material_contrast * image[i]
                    + imaging.edge_gain * edge
                    + imaging.directional_gain * dx;
                let shot = imaging.shot_noise * signal.max(0.).sqrt() * shot;
                digital(signal + shot + read + line_noise)
            };
            patch.clean.push(sem(&before_blur));
            patch.sem.push(sem(&after_blur));

            let changed: usize = subpixel_rows(sample_width, x + HALO, y + HALO)
                .map(|range| {
                    before[range.clone()]
                        .iter()
                        .zip(&after[range])
                        .filter(|(a, b)| a != b)
                        .count()
                })
                .sum();
            patch
                .mask
                .push(digital(255. * changed as f32 / (SAMPLES * SAMPLES) as f32));
        }
    }
    patch
}

fn png_writer(path: &Path, [width, height]: [usize; 2]) -> Result<png::Writer<BufWriter<File>>> {
    let file = BufWriter::new(File::create(path)?);
    let mut png = png::Encoder::new(file, width as u32, height as u32);
    png.set_color(png::ColorType::Grayscale);
    png.set_depth(png::BitDepth::Eight);
    Ok(png.write_header()?)
}

pub fn write_region(
    config: &Config,
    clean: &RTree<Shape>,
    defective: &RTree<Shape>,
    region: Region,
    paths: [&Path; 3],
) -> Result<usize> {
    let [width, height] = region.size;
    let [mut sem, mut nominal, mut mask] = [
        png_writer(paths[0], region.size)?,
        png_writer(paths[1], region.size)?,
        png_writer(paths[2], region.size)?,
    ];
    let mut changed = 0;
    if width <= 1024 && height <= 1024 {
        let patch = render_region(config, clean, defective, region);
        changed = patch.mask.iter().filter(|&&v| v != 0).count();
        sem.write_image_data(&patch.sem)?;
        nominal.write_image_data(&patch.clean)?;
        mask.write_image_data(&patch.mask)?;
    } else {
        // Render bounded blocks, then feed scanlines to the PNG encoder in top-down order.
        let mut streams = [
            sem.stream_writer()?,
            nominal.stream_writer()?,
            mask.stream_writer()?,
        ];
        let band_height = (1_048_576 / width).clamp(1, 256);
        for top in (0..height).step_by(band_height) {
            let rows = band_height.min(height - top);
            let mut band = [(); 3].map(|_| vec![0; width * rows]);
            for x in (0..width).step_by(1024) {
                let columns = 1024.min(width - x);
                let block = Region {
                    origin: [region.origin[0] + x, region.origin[1] + height - top - rows],
                    size: [columns, rows],
                };
                let patch = render_region(config, clean, defective, block);
                changed += patch.mask.iter().filter(|&&v| v != 0).count();
                for (buffer, pixels) in band.iter_mut().zip([patch.sem, patch.clean, patch.mask]) {
                    for (row, slice) in pixels.chunks_exact(columns).enumerate() {
                        let start = row * width + x;
                        buffer[start..start + columns].copy_from_slice(slice);
                    }
                }
            }
            for (stream, buffer) in streams.iter_mut().zip(band) {
                stream.write_all(&buffer)?;
            }
        }
        for stream in streams {
            stream.finish()?;
        }
    }
    sem.finish()?;
    nominal.finish()?;
    mask.finish()?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::Rect;

    #[test]
    fn samples_on_rectangle_boundaries_follow_half_open_coordinates() {
        let rect = Rect::new((1., 1.), (5., 5.)).to_polygon();
        let tree = crate::layout::index(vec![rect]);
        let samples = raster(&tree, 0., 8., 2., 4, 4);
        assert_eq!(
            samples,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 1, 1, 0, 0]
        );
    }

    fn render(
        config: &Config,
        clean: &RTree<Shape>,
        defective: &RTree<Shape>,
        col: usize,
        row: usize,
    ) -> Patch {
        let size = config.patch_px;
        render_region(
            config,
            clean,
            defective,
            Region {
                origin: [col * size, row * size],
                size: [size; 2],
            },
        )
    }

    fn patch_config() -> Config {
        serde_json::from_str(
            r#"{
            "top_cell":"TOP", "layer":10, "datatype":0,
            "origin_dbu":[0,0], "grid":[1,1], "patch_px":3, "dbu_per_pixel":4,
            "defects":[]
        }"#,
        )
        .unwrap()
    }

    #[test]
    fn coverage_counts_the_four_subpixel_rows_at_each_pixel() {
        let mut samples = [0; 12 * 12];
        let paint = [(4, 8), (5, 9), (6, 10), (7, 11), (4, 11), (8, 8)];
        for (x, y) in paint {
            samples[y * 12 + x] = 1;
        }
        assert_eq!(coverage(&samples, 12, 1, 2), 5. / 16.);
        assert_eq!(coverage(&samples, 12, 2, 2), 1. / 16.);
        assert_eq!(coverage(&samples, 12, 1, 1), 0.);
    }

    #[test]
    fn a_small_defect_changes_one_subpixel_in_the_correct_image_pixel() {
        let clean = crate::layout::index(vec![]);
        let defective = crate::layout::index(vec![Rect::new((6., 1.), (7., 2.)).to_polygon()]);
        let patch = render(&patch_config(), &clean, &defective, 0, 0);
        assert_eq!(patch.mask, [0, 0, 0, 0, 0, 0, 0, 16, 0]);
    }

    #[test]
    fn the_mask_detects_changes_even_when_pixel_coverage_is_equal() {
        let clean = crate::layout::index(vec![Rect::new((5., 1.), (6., 2.)).to_polygon()]);
        let defective = crate::layout::index(vec![Rect::new((6., 1.), (7., 2.)).to_polygon()]);
        let patch = render(&patch_config(), &clean, &defective, 0, 0);
        assert_eq!(patch.mask, [0, 0, 0, 0, 0, 0, 0, 32, 0]);
    }

    #[test]
    fn polygon_holes_stay_empty_except_where_another_shape_covers_them() {
        let outer = Rect::new((0., 0.), (6., 6.)).to_polygon().into_inner().0;
        let hole = Rect::new((1., 1.), (5., 5.)).to_polygon().into_inner().0;
        let island = Rect::new((2., 2.), (4., 4.)).to_polygon();
        let tree = crate::layout::index(vec![geo::Polygon::new(outer, vec![hole]), island]);
        assert_eq!(
            raster(&tree, 0., 6., 1., 6, 6),
            [
                1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 0, 0,
                0, 1, 1, 1, 1, 1, 1, 1,
            ]
        );
    }

    #[test]
    fn imaging_settings_change_intensity_without_changing_the_mask() {
        let mut settings = serde_json::to_value(patch_config()).unwrap();
        settings["imaging"] = serde_json::json!({
            "beam_kernel": [1, 0, 0],
            "background": 20,
            "material_contrast": 160,
            "edge_gain": 0,
            "directional_gain": 0,
            "shot_noise": 0,
            "read_noise": 0,
            "scanline_noise": 0
        });
        let config: Config = serde_json::from_value(settings).unwrap();
        config.validate().unwrap();
        let clean = crate::layout::index(vec![]);
        let defective = crate::layout::index(vec![Rect::new((6., 1.), (7., 2.)).to_polygon()]);
        let patch = render(&config, &clean, &defective, 0, 0);
        assert_eq!(patch.clean, [20; 9]);
        assert_eq!(patch.sem, [20, 20, 20, 20, 20, 20, 20, 30, 20]);
        assert_eq!(
            patch.mask,
            render(&patch_config(), &clean, &defective, 0, 0).mask
        );
    }

    #[test]
    fn imaging_rejects_invalid_kernel_and_noise() {
        for (name, value) in [
            ("beam_kernel", serde_json::json!([0, 0, 0])),
            ("beam_kernel", serde_json::json!([1, -1, 0])),
            ("read_noise", serde_json::json!(-1)),
        ] {
            let mut settings = serde_json::to_value(patch_config()).unwrap();
            settings["imaging"] = serde_json::json!({(name): value});
            let config: Config = serde_json::from_value(settings).unwrap();
            assert!(config.validate().unwrap_err().to_string().contains(name));
        }
    }
}
