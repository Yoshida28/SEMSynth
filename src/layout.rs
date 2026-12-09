use crate::{Config, Operation, Result};
use gds21::{GdsBoundary, GdsElement, GdsLibrary, GdsPath, GdsPoint, GdsStrans, GdsStruct};
use geo::algorithm::buffer::{BufferStyle, LineCap, LineJoin};
use geo::{
    Area, BooleanOps, BoundingRect, Buffer, Coord, LineString, MultiPolygon, Polygon, Rect,
    TriangulateEarcut,
};
use geo::{
    Contains, Intersects, Point, Relate, coordinate_position::CoordPos, dimensions::Dimensions,
};
use rstar::{AABB, RTree, RTreeObject};
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
pub struct Shape {
    id: usize,
    pub polygon: Polygon,
    pub bounds: AABB<[f64; 2]>,
}

impl RTreeObject for Shape {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.bounds
    }
}

pub fn index(polygons: Vec<Polygon>) -> RTree<Shape> {
    RTree::bulk_load(
        polygons
            .into_iter()
            .enumerate()
            .map(|(id, polygon)| {
                let rect = polygon.bounding_rect().expect("nonempty polygon");
                let bounds =
                    AABB::from_corners([rect.min().x, rect.min().y], [rect.max().x, rect.max().y]);
                Shape {
                    id,
                    polygon,
                    bounds,
                }
            })
            .collect(),
    )
}

#[derive(Clone, Copy)]
struct Transform {
    origin: Coord,
    scale: f64,
    angle: f64,
    reflected: bool,
}

impl Transform {
    const IDENTITY: Self = Self {
        origin: Coord { x: 0., y: 0. },
        scale: 1.,
        angle: 0.,
        reflected: false,
    };

    fn point(self, p: Coord) -> Coord {
        let (sin, cos) = self.angle.to_radians().sin_cos();
        let y = if self.reflected { -p.y } else { p.y };
        Coord {
            x: self.origin.x + self.scale * (p.x * cos - y * sin),
            y: self.origin.y + self.scale * (p.x * sin + y * cos),
        }
    }

    fn nested(self, offset: Coord, settings: Option<&GdsStrans>) -> Result<Self> {
        let settings = settings.cloned().unwrap_or_default();
        if settings.abs_mag || settings.abs_angle {
            return Err("absolute GDSII reference magnification or angle is unsupported".into());
        }
        let scale = self.scale * settings.mag.unwrap_or(1.);
        let angle =
            self.angle + if self.reflected { -1. } else { 1. } * settings.angle.unwrap_or(0.);
        if !scale.is_finite() || scale <= 0. || !angle.is_finite() {
            return Err("invalid GDSII reference transform".into());
        }
        Ok(Self {
            origin: self.point(offset),
            scale,
            angle,
            reflected: self.reflected ^ settings.reflected,
        })
    }
}

fn coord(p: &GdsPoint) -> Coord {
    Coord {
        x: f64::from(p.x),
        y: f64::from(p.y),
    }
}

fn points(xy: &[GdsPoint], transform: Transform) -> Vec<Coord> {
    xy.iter().map(|p| transform.point(coord(p))).collect()
}

fn path_polygons(path: &GdsPath, transform: Transform) -> Result<Vec<Polygon>> {
    let width = f64::from(path.width.unwrap_or(0));
    if width == 0. {
        return Ok(Vec::new());
    }
    let mut xy = points(&path.xy, transform);
    xy.dedup();
    if xy.len() < 2 {
        return Err("selected layer contains a PATH with fewer than two distinct points".into());
    }
    let cap = match path.path_type.unwrap_or(0) {
        0 => LineCap::Butt,
        1 => LineCap::Round(0.1),
        2 => LineCap::Square,
        4 => {
            let last = xy.len() - 1;
            for (end, adjacent, extension) in
                [(0, 1, path.begin_extn), (last, last - 1, path.end_extn)]
            {
                let delta = xy[end] - xy[adjacent];
                let extension = f64::from(extension.unwrap_or(0)) * transform.scale;
                xy[end] = xy[end] + delta * (extension / delta.x.hypot(delta.y));
            }
            LineCap::Butt
        }
        other => {
            return Err(format!("unsupported GDSII PATHTYPE {other} on selected layer").into());
        }
    };
    let width = if width < 0. {
        -width
    } else {
        width * transform.scale
    };
    let style = BufferStyle::new(width * 0.5)
        .line_cap(cap)
        .line_join(LineJoin::Miter(0.01));
    Ok(LineString(xy).buffer_with_style(style).0)
}

pub(crate) fn reference(element: &GdsElement) -> Option<&str> {
    match element {
        GdsElement::GdsStructRef(r) => Some(&r.name),
        GdsElement::GdsArrayRef(r) => Some(&r.name),
        _ => None,
    }
}

pub(crate) fn layer_datatype(element: &GdsElement) -> Option<(i16, i16)> {
    match element {
        GdsElement::GdsBoundary(b) => Some((b.layer, b.datatype)),
        GdsElement::GdsPath(p) => Some((p.layer, p.datatype)),
        GdsElement::GdsBox(b) => Some((b.layer, b.boxtype)),
        _ => None,
    }
}

fn selected(element: &GdsElement, config: &Config) -> bool {
    layer_datatype(element) == Some((config.layer, config.datatype))
}

// Cells without selected-layer geometry can skip instance expansion entirely.
fn inspect<'a>(
    name: &'a str,
    cells: &HashMap<&str, &'a GdsStruct>,
    config: &Config,
    active: &mut HashSet<&'a str>,
    contains: &mut HashMap<&'a str, bool>,
) -> Result<bool> {
    if let Some(&found) = contains.get(name) {
        return Ok(found);
    }
    if !active.insert(name) {
        return Err(format!("cyclic GDSII cell reference to {name}").into());
    }
    let cell = cells
        .get(name)
        .ok_or_else(|| format!("missing GDSII cell {name}"))?;
    let mut found = false;
    for element in &cell.elems {
        if let Some(child) = reference(element) {
            found |= inspect(child, cells, config, active, contains)?;
        } else {
            found |= selected(element, config);
        }
    }
    active.remove(name);
    contains.insert(name, found);
    Ok(found)
}

fn flatten(
    name: &str,
    transform: Transform,
    cells: &HashMap<&str, &GdsStruct>,
    contains: &HashMap<&str, bool>,
    config: &Config,
    polygons: &mut Vec<Polygon>,
) -> Result<()> {
    for element in &cells[name].elems {
        match element {
            GdsElement::GdsStructRef(r) if contains[r.name.as_str()] => {
                flatten(
                    &r.name,
                    transform.nested(coord(&r.xy), r.strans.as_ref())?,
                    cells,
                    contains,
                    config,
                    polygons,
                )?;
            }
            GdsElement::GdsArrayRef(r) if contains[r.name.as_str()] => {
                if r.cols <= 0 || r.rows <= 0 {
                    return Err("GDSII AREF has nonpositive row or column count".into());
                }
                let origin = coord(&r.xy[0]);
                // AREF endpoints span count pitches, in the parent coordinate system.
                let col = (coord(&r.xy[1]) - origin) / f64::from(r.cols);
                let row = (coord(&r.xy[2]) - origin) / f64::from(r.rows);
                for j in 0..r.rows {
                    for i in 0..r.cols {
                        let offset = origin + col * f64::from(i) + row * f64::from(j);
                        flatten(
                            &r.name,
                            transform.nested(offset, r.strans.as_ref())?,
                            cells,
                            contains,
                            config,
                            polygons,
                        )?;
                    }
                }
            }
            GdsElement::GdsBoundary(b) if selected(element, config) => {
                polygons.push(Polygon::new(LineString(points(&b.xy, transform)), vec![]));
            }
            GdsElement::GdsBox(b) if selected(element, config) => {
                polygons.push(Polygon::new(LineString(points(&b.xy, transform)), vec![]));
            }
            GdsElement::GdsPath(p) if selected(element, config) => {
                polygons.extend(path_polygons(p, transform)?);
            }
            _ => {}
        }
    }
    Ok(())
}

fn snap_ring(ring: &LineString) -> Result<LineString> {
    let mut xy = Vec::with_capacity(ring.0.len());
    for p in &ring.0 {
        let point = Coord {
            x: p.x.round(),
            y: p.y.round(),
        };
        if [point.x, point.y]
            .iter()
            .any(|v| !v.is_finite() || *v < f64::from(i32::MIN) || *v > f64::from(i32::MAX))
        {
            return Err("flattened geometry exceeds GDSII coordinate range".into());
        }
        if xy.last() != Some(&point) {
            xy.push(point);
        }
    }
    Ok(LineString(xy))
}

fn snap_polygons(polygons: Vec<Polygon>) -> Result<Vec<Polygon>> {
    let mut output = Vec::new();
    for p in polygons {
        let outer = snap_ring(p.exterior())?;
        if outer.0.len() < 4 {
            continue;
        }
        let holes = p
            .interiors()
            .iter()
            .map(snap_ring)
            .collect::<Result<Vec<_>>>()?;
        let polygon = Polygon::new(
            outer,
            holes.into_iter().filter(|ring| ring.0.len() >= 4).collect(),
        );
        // A GDSII keyhole encodes a hole using a retraced bridge and repeated vertices.
        let mut vertices = HashSet::new();
        let exterior = &polygon.exterior().0;
        if exterior[..exterior.len() - 1]
            .iter()
            .any(|p| !vertices.insert((p.x as i32, p.y as i32)))
        {
            output.extend(polygon.union(&MultiPolygon::new(vec![])).0);
        } else if polygon.unsigned_area() > 0. {
            output.push(polygon);
        }
    }
    Ok(output)
}

fn gds_boundaries(polygons: &[Polygon], config: &Config) -> Result<Vec<GdsElement>> {
    let boundary = |ring: &LineString| {
        GdsBoundary {
            layer: config.layer,
            datatype: config.datatype,
            xy: ring
                .0
                .iter()
                .map(|p| GdsPoint::new(p.x as i32, p.y as i32))
                .collect(),
            ..Default::default()
        }
        .into()
    };
    let mut output = Vec::new();
    for polygon in polygons {
        if polygon.interiors().is_empty() && polygon.exterior().0.len() <= 200 {
            output.push(boundary(polygon.exterior()));
            continue;
        }
        // GDSII boundaries carry one ring. Fracture only for serialization.
        let triangles: Vec<_> = polygon
            .earcut_triangles_iter()
            .map(|t| t.to_polygon())
            .collect();
        let area = triangles.iter().map(Area::unsigned_area).sum::<f64>();
        if (area - polygon.unsigned_area()).abs() > 1e-8 * polygon.unsigned_area().max(1.) {
            return Err("could not fracture a selected-layer polygon into GDSII boundaries".into());
        }
        output.extend(
            triangles
                .iter()
                .filter(|t| t.unsigned_area() > 0.)
                .map(|t| boundary(t.exterior())),
        );
    }
    Ok(output)
}

fn apply_defects(nominal: &RTree<Shape>, config: &Config) -> Result<Vec<Polygon>> {
    let mut changes = HashMap::<usize, Vec<Polygon>>::new();
    let mut added = Vec::new();
    for (id, defect) in config.defects.iter().enumerate() {
        let [x0, y0, x1, y1] = defect.rect_dbu.map(f64::from);
        let rect = Rect::new((x0, y0), (x1, y1)).to_polygon();
        let bounds = AABB::from_corners([x0, y0], [x1, y1]);
        let hits = nominal.locate_in_envelope_intersecting(&bounds);
        let changed = match defect.operation {
            Operation::Remove => {
                let mut changed = false;
                for shape in hits {
                    if shape.polygon.intersection(&rect).unsigned_area() == 0. {
                        continue;
                    }
                    let pieces = changes
                        .entry(shape.id)
                        .or_insert_with(|| vec![shape.polygon.clone()]);
                    *pieces = pieces.iter().flat_map(|p| p.difference(&rect).0).collect();
                    changed = true;
                }
                changed
            }
            Operation::Add => {
                let mut uncovered = vec![rect];
                for shape in hits {
                    uncovered = uncovered
                        .iter()
                        .flat_map(|p| p.difference(&shape.polygon).0)
                        .collect();
                    if uncovered.is_empty() {
                        break;
                    }
                }
                let changed = !uncovered.is_empty();
                added.extend(uncovered);
                changed
            }
        };
        if !changed {
            return Err(format!(
                "defect {} does not change material on the selected layer",
                id + 1
            )
            .into());
        }
    }
    for shape in nominal {
        added.extend(
            changes
                .remove(&shape.id)
                .unwrap_or_else(|| vec![shape.polygon.clone()]),
        );
    }
    snap_polygons(added)
}

fn anchor_shapes(tree: &RTree<Shape>, anchor: [i32; 2]) -> Result<Vec<&Shape>> {
    let [x, y] = anchor.map(f64::from);
    let point = Point::new(x, y);
    let shapes: Vec<_> = tree
        .locate_in_envelope_intersecting(&AABB::from_point([x, y]))
        .filter(|shape| shape.polygon.intersects(&point))
        .collect();
    if shapes.iter().any(|shape| shape.polygon.contains(&point)) {
        return Ok(shapes);
    }
    // An anchor may land on an internal boundary introduced by GDSII fracture.
    let local_union = shapes
        .iter()
        .fold(MultiPolygon::new(vec![]), |union, shape| {
            union.union(&shape.polygon)
        });
    if local_union.contains(&point) {
        return Ok(shapes);
    }
    Err(format!("anchor ({x}, {y}) must be inside material on the selected layer").into())
}

fn connected(tree: &RTree<Shape>, [a, b]: [[i32; 2]; 2]) -> Result<bool> {
    let mut pending = anchor_shapes(tree, a)?;
    let targets: HashSet<_> = anchor_shapes(tree, b)?
        .iter()
        .map(|shape| shape.id)
        .collect();
    let mut visited: HashSet<_> = pending.iter().map(|shape| shape.id).collect();
    while let Some(shape) = pending.pop() {
        if targets.contains(&shape.id) {
            return Ok(true);
        }
        for candidate in tree.locate_in_envelope_intersecting(&shape.bounds) {
            if visited.contains(&candidate.id) {
                continue;
            }
            let relation = shape.polygon.relate(&candidate.polygon);
            // A corner touch alone has zero conducting width.
            if relation.get(CoordPos::Inside, CoordPos::Inside) == Dimensions::TwoDimensional
                || relation.get(CoordPos::OnBoundary, CoordPos::OnBoundary)
                    == Dimensions::OneDimensional
            {
                visited.insert(candidate.id);
                pending.push(candidate);
            }
        }
    }
    Ok(false)
}

pub fn edit(lib: &mut GdsLibrary, config: &Config) -> Result<(RTree<Shape>, RTree<Shape>)> {
    let cells: HashMap<_, _> = lib.structs.iter().map(|c| (c.name.as_str(), c)).collect();
    if cells.len() != lib.structs.len() {
        return Err("duplicate GDSII cell name".into());
    }
    let top = config.top_cell.as_str();
    if lib
        .structs
        .iter()
        .flat_map(|c| &c.elems)
        .filter_map(reference)
        .any(|name| name == top)
    {
        return Err("top_cell must be an unreferenced GDSII root cell".into());
    }
    let mut contains = HashMap::new();
    inspect(top, &cells, config, &mut HashSet::new(), &mut contains)?;
    let mut nominal = Vec::new();
    flatten(
        top,
        Transform::IDENTITY,
        &cells,
        &contains,
        config,
        &mut nominal,
    )?;
    let nominal = index(snap_polygons(nominal)?);
    if config.defects.is_empty() {
        return Ok((nominal.clone(), nominal));
    }
    for (index, defect) in config.defects.iter().enumerate() {
        if let Some(anchors) = defect.anchors_dbu {
            let initially_connected = connected(&nominal, anchors)?;
            match (defect.operation, initially_connected) {
                (Operation::Add, true) => {
                    return Err(
                        format!("defect {} anchors are already connected", index + 1).into(),
                    );
                }
                (Operation::Remove, false) => {
                    return Err(
                        format!("defect {} anchors are already disconnected", index + 1).into(),
                    );
                }
                _ => {}
            }
        }
    }
    let defective = apply_defects(&nominal, config)?;
    let mut boundaries = gds_boundaries(&defective, config)?;
    let defective = index(defective);
    for (index, defect) in config.defects.iter().enumerate() {
        if let Some(anchors) = defect.anchors_dbu {
            let finally_connected = connected(&defective, anchors)?;
            match (defect.operation, finally_connected) {
                (Operation::Add, false) => {
                    return Err(
                        format!("defect {} anchors are still disconnected", index + 1).into(),
                    );
                }
                (Operation::Remove, true) => {
                    return Err(format!("defect {} anchors are still connected", index + 1).into());
                }
                _ => {}
            }
        }
    }

    // Copy only cells shared with other roots so their geometry is preserved.
    let mut shared: Vec<_> = lib
        .structs
        .iter()
        .filter(|c| !contains.contains_key(c.name.as_str()))
        .flat_map(|c| &c.elems)
        .filter_map(reference)
        .collect();
    let mut names = HashMap::new();
    let mut next_name = 0;
    while let Some(name) = shared.pop() {
        if !contains.contains_key(name) || names.contains_key(name) {
            continue;
        }
        let new_name = loop {
            let candidate = format!("SEM_{next_name}");
            next_name += 1;
            if !cells.contains_key(candidate.as_str()) {
                break candidate;
            }
        };
        names.insert(name, new_name);
        shared.extend(cells[name].elems.iter().filter_map(reference));
    }

    let mut structs = Vec::with_capacity(lib.structs.len() + names.len());
    for cell in &lib.structs {
        if !contains.contains_key(cell.name.as_str()) {
            structs.push(cell.clone());
            continue;
        }
        let mut edited = cell.clone();
        if let Some(new_name) = names.get(cell.name.as_str()) {
            structs.push(cell.clone());
            edited.name.clone_from(new_name);
        }
        edited.elems.retain(|e| !selected(e, config));
        for e in &mut edited.elems {
            let name = match e {
                GdsElement::GdsStructRef(r) => &mut r.name,
                GdsElement::GdsArrayRef(r) => &mut r.name,
                _ => continue,
            };
            if let Some(new_name) = names.get(name.as_str()) {
                name.clone_from(new_name);
            }
        }
        if cell.name == top {
            edited.elems.append(&mut boundaries);
        }
        structs.push(edited);
    }
    lib.structs = structs;
    Ok((nominal, defective))
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{Contains, Point};

    #[test]
    fn gds_keyhole_boundary_keeps_its_void_when_fractured() {
        let mut outline: Vec<_> = (0..=256)
            .map(|x| Coord {
                x: f64::from(x),
                y: 0.,
            })
            .collect();
        outline.extend(
            [
                (256., 16.),
                (0., 16.),
                (0., 0.),
                (4., 4.),
                (8., 4.),
                (8., 8.),
                (4., 8.),
                (4., 4.),
                (0., 0.),
            ]
            .map(Coord::from),
        );
        let config = serde_json::from_str(
            r#"{
            "top_cell":"TOP", "layer":10, "datatype":0, "origin_dbu":[0,0],
            "grid":[1,1], "patch_px":16, "dbu_per_pixel":1, "defects":[]
        }"#,
        )
        .unwrap();
        let snapped = snap_polygons(vec![Polygon::new(LineString(outline), vec![])]).unwrap();
        let boundaries = gds_boundaries(&snapped, &config).unwrap();
        let material: Vec<_> = boundaries
            .into_iter()
            .map(|e| {
                let GdsElement::GdsBoundary(b) = e else {
                    panic!("expected boundary");
                };
                Polygon::new(LineString(points(&b.xy, Transform::IDENTITY)), vec![])
            })
            .collect();
        assert!(!material.iter().any(|p| p.contains(&Point::new(6.25, 6.5))));
        assert!(material.iter().any(|p| p.contains(&Point::new(3.25, 10.5))));
        assert_eq!(material.iter().map(Area::unsigned_area).sum::<f64>(), 4080.);
    }
}
