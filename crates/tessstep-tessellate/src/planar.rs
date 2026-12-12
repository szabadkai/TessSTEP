use crate::{BoundaryError, BoundarySample, SharedEdges};
use std::collections::{BTreeMap, BinaryHeap};
use tessstep_surfaces::SurfaceKind;
use tessstep_topology::{FaceId, SurfaceGeometry};

#[derive(Clone, Copy, Debug)]
pub struct PlanarOptions {
    /// Independent reconstruction/validation budget for supplied pcurves.
    pub trim: tessstep_trim::Options,
    /// At most [`Self::MAX_VERTICES`].
    pub max_vertices: usize,
    /// At most [`Self::MAX_TRIANGLES`].
    pub max_triangles: usize,
    /// Work budget for polygon validation and, separately, triangulation.
    pub max_work: usize,
}
impl PlanarOptions {
    /// The largest accepted `max_vertices`; larger values are `InvalidOptions`.
    pub const MAX_VERTICES: usize = 1_000_000;
    /// The largest accepted `max_triangles`; larger values are `InvalidOptions`.
    pub const MAX_TRIANGLES: usize = 2_000_000;
}
impl Default for PlanarOptions {
    fn default() -> Self {
        Self {
            trim: tessstep_trim::Options::default(),
            max_vertices: 100_000,
            max_triangles: 200_000,
            max_work: 10_000_000,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub enum PlanarError {
    InvalidOptions,
    InvalidFace,
    UnsupportedSurface,
    Boundary(BoundaryError),
    InvalidPolygon(tessstep_trim::Error),
    ResourceLimit,
    /// Finite predicates cannot resolve a valid nondegenerate triangulation.
    UnresolvedGeometry,
}
impl std::fmt::Display for PlanarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "planar triangulation: {self:?}")
    }
}
impl std::error::Error for PlanarError {}

/// Immutable face-local triangles borrowing the canonical edge cache. Every vertex
/// is a retained boundary sample; no Steiner vertices, welding or boundary edits.
/// This is a Rust face result, not a public C layout or an assembled solid mesh.
///
/// A mesh cannot outlive its shared-edge cache:
/// ```compile_fail
/// use tessstep_tessellate::{PlanarMesh, PlanarOptions, SharedEdges};
/// use tessstep_topology::FaceId;
/// fn escape<'a>(cache: &SharedEdges<'a>) -> PlanarMesh<'a> {
///     cache.triangulate_planar(FaceId(0), PlanarOptions::default()).unwrap()
/// }
/// ```
#[derive(Debug)]
pub struct PlanarMesh<'a> {
    face: FaceId,
    vertices: Vec<BoundarySample<'a>>,
    triangles: Vec<[u32; 3]>,
    boundaries: Vec<Vec<u32>>,
    normal: [f64; 3],
}
impl<'a> PlanarMesh<'a> {
    pub fn face(&self) -> FaceId {
        self.face
    }
    pub fn vertices(&self) -> &[BoundarySample<'a>] {
        &self.vertices
    }
    pub fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }
    /// Outer loop followed by holes, in supplied UV winding (even for reversed faces).
    pub fn boundaries(&self) -> &[Vec<u32>] {
        &self.boundaries
    }
    /// Unit normal with the face orientation applied.
    pub fn normal(&self) -> [f64; 3] {
        self.normal
    }
}

impl SharedEdges<'_> {
    /// Triangulate an analytic plane using the already sampled shared edges. Concave
    /// boundaries and disjoint holes are supported. Other surface kinds fail explicitly.
    pub fn triangulate_planar(
        &self,
        face: FaceId,
        options: PlanarOptions,
    ) -> Result<PlanarMesh<'_>, PlanarError> {
        if options.max_vertices > PlanarOptions::MAX_VERTICES
            || options.max_triangles > PlanarOptions::MAX_TRIANGLES
        {
            return Err(PlanarError::InvalidOptions);
        }
        let f = self
            .brep
            .data()
            .faces
            .get(face.0)
            .ok_or(PlanarError::InvalidFace)?;
        if !matches!(&f.surface, SurfaceGeometry::Analytic(s) if s.kind() == SurfaceKind::Plane) {
            return Err(PlanarError::UnsupportedSurface);
        }
        // Each use includes a repeated endpoint; the map's budget includes those too.
        let boundary = self
            .face_boundary(face, options.trim, options.max_vertices.saturating_mul(2))
            .map_err(|e| match e {
                BoundaryError::Resolution(e) => PlanarError::InvalidPolygon(e),
                e => PlanarError::Boundary(e),
            })?;
        let mut vertices = Vec::new();
        let mut boundaries = Vec::new();
        for uses in std::iter::once(&boundary.outer).chain(&boundary.holes) {
            let mut indices = Vec::new();
            for use_ in uses {
                for sample in &use_.samples[..use_.samples.len() - 1] {
                    if vertices.len() >= options.max_vertices {
                        return Err(PlanarError::ResourceLimit);
                    }
                    indices.push(vertices.len() as u32);
                    vertices.push(*sample);
                }
            }
            boundaries.push(indices);
        }
        let uv: Vec<_> = vertices.iter().map(|s| s.uv).collect();
        let mut triangles = triangulate_uv(&uv, &boundaries, options, [1.; 2])?;
        let jet = f
            .surface
            .evaluate(vertices[0].uv)
            .map_err(|_| PlanarError::UnresolvedGeometry)?;
        let mut normal = jet
            .normal(tessstep_math::NumericalTolerance::default())
            .map_err(|_| PlanarError::UnresolvedGeometry)?
            .vector()
            .components();
        // Canonical vertex snapping must not collapse or invert a triangle in 3D.
        for tri in &triangles {
            let [a, b, c] = tri.map(|i| vertices[i as usize].edge_sample.position);
            let cross = b
                .difference(a)
                .and_then(|ab| c.difference(a).and_then(|ac| ab.cross(ac)))
                .map_err(|_| PlanarError::UnresolvedGeometry)?;
            let dot = cross
                .components()
                .iter()
                .zip(normal)
                .map(|(a, b)| a * b)
                .sum();
            if finite(dot)? <= 0. {
                return Err(PlanarError::UnresolvedGeometry);
            }
        }
        if f.orientation.is_reversed() {
            normal = normal.map(|x| -x);
            for tri in &mut triangles {
                tri.swap(1, 2);
            }
        }
        Ok(PlanarMesh {
            face,
            vertices,
            triangles,
            boundaries,
            normal,
        })
    }
}

/// Constrained triangulation of UV loops that passed the trim polygon checks at this
/// resolution ([`SharedEdges::face_boundary`]). `metric` scales UV axes when ranking
/// ears by shape; validity predicates always use the unscaled chart.
pub(crate) fn triangulate_uv(
    uv: &[[f64; 2]],
    boundaries: &[Vec<u32>],
    options: PlanarOptions,
    metric: [f64; 2],
) -> Result<Vec<[u32; 3]>, PlanarError> {
    // Polygon validity at the model tolerance is established by trim reconstruction,
    // and the face boundary checks these loops at this resolution. Ear and bridge
    // predicates only need to resolve floating-point sign ambiguity, so their
    // threshold is relative to the polygon extent and coordinate magnitude; the join
    // tolerance would reject every ear of a finely sampled smooth boundary, and the
    // UV tolerance is not a distance in charts whose units are not metres.
    let eps = crate::resolution_tolerance(
        boundaries.iter().flatten().map(|&i| uv[i as usize]),
        options.trim.uv_tolerance,
    )
    .ok_or(PlanarError::UnresolvedGeometry)?;
    // The triangulator still needs simple, correctly nested loops at that resolution.
    let polygons: Vec<Vec<_>> = boundaries
        .iter()
        .map(|poly| poly.iter().map(|&i| uv[i as usize]).collect())
        .collect();
    tessstep_trim::validate_polygons(&polygons[0], &polygons[1..], eps, options.max_work)
        .map_err(PlanarError::InvalidPolygon)?;
    // Every boundary vertex is used once; other entries of `uv` (polar caps) are not.
    let expected = boundaries
        .iter()
        .map(Vec::len)
        .sum::<usize>()
        .checked_add(2 * (boundaries.len() - 1))
        .and_then(|n| n.checked_sub(2))
        .ok_or(PlanarError::ResourceLimit)?;
    if expected > options.max_triangles {
        return Err(PlanarError::ResourceLimit);
    }
    let mut engine = Engine {
        uv: uv.to_vec(),
        loops: boundaries,
        eps,
        work: options.max_work,
    };
    let ring = bridged(&mut engine)?;
    // Best-first ear clipping: the ear with the largest minimum angle in the metric
    // chart is clipped next, so dense parallel boundaries become strips instead of
    // fans. Ear status only changes at the clipped vertex's neighbours; a full rescan
    // runs if the queue empties early, so no valid ear is ever missed. Ear tests visit
    // only the ring positions a uniform grid places near the ear, not the whole ring.
    // Fitted pcurves of straight or circular edges can be straight in the chart only
    // to about 1e-10 of their length. Clipping across such a run leaves a remainder
    // whose vertices all lie within that wobble of one line: an ear test resolving
    // floating-point sign ambiguity finds no ear in it. Once, the clipping is redone
    // with points within 1e-9 of the boundary extent of a diagonal blocking it, so no
    // diagonal runs that close beside the boundary; no other triangulation changes.
    match clip(&mut engine, &ring, metric, expected) {
        Err(PlanarError::UnresolvedGeometry) => {
            let slack = SLACK * extent(boundaries.iter().flatten().map(|&i| uv[i as usize]));
            if slack.is_nan() || slack <= engine.eps {
                return Err(PlanarError::UnresolvedGeometry);
            }
            engine.eps = slack;
            clip(&mut engine, &ring, metric, expected)
        }
        result => result,
    }
}
/// The outer loop with every hole spliced in along a bridge (each bridge endpoint
/// appears twice in the walk, not in vertex storage). Holes are bridged into the ring
/// in face order, each to a ring vertex it can see ([`Bridging`]). A bridge may not
/// cross a hole not yet bridged, so a hole that later holes enclose (a pad between
/// two notched pockets, say) sees no ring vertex at all in that order. The remaining
/// holes are then bridged leftmost first: a leftward ray from the leftmost vertex of
/// the leftmost remaining hole reaches the ring, and the ring vertex it finds (the hit
/// edge's endpoint, or the vertex inside that sight triangle at the smallest angle to
/// the ray) is visible from it, since the whole triangle lies at or left of that
/// vertex, where no unbridged hole reaches. Faces whose holes bridge in face order
/// keep that order, and their triangles.
fn bridged(engine: &mut Engine<'_>) -> Result<Vec<u32>, PlanarError> {
    let boundaries = engine.loops;
    if boundaries.len() == 1 {
        return Ok(boundaries[0].clone());
    }
    let mut bridging = Bridging::new(engine)?;
    let mut pending: Vec<&Vec<u32>> = boundaries[1..].iter().collect();
    let mut leftmost_first = false;
    while let Some(&hole) = pending.first() {
        let (hi, at) = match bridging.bridge(engine, hole) {
            Ok(bridge) => bridge,
            Err(PlanarError::UnresolvedGeometry) if !leftmost_first => {
                leftmost_first = true;
                engine.charge(pending.iter().map(|h| h.len()).sum())?;
                let leftmost = |hole: &[u32]| {
                    hole.iter()
                        .map(|&i| engine.p(i))
                        .fold([f64::INFINITY; 2], |m, p| if p < m { p } else { m })
                };
                // Ties (a shared leftmost coordinate) keep face order.
                pending.sort_by(|a, b| {
                    leftmost(a)
                        .partial_cmp(&leftmost(b))
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                continue;
            }
            Err(e) => return Err(e),
        };
        pending.remove(0);
        bridging.splice(engine, hole, hi, at)?;
    }
    bridging.ring.walk(engine)
}
/// Retry tolerance of ear clipping, relative to the boundary extent.
const SLACK: f64 = 1e-9;
/// The larger side of the bounding box of `points`.
fn extent(points: impl Iterator<Item = [f64; 2]>) -> f64 {
    let (lo, hi) = bounds(points);
    (hi[0] - lo[0]).max(hi[1] - lo[1])
}
/// Best-first ear clipping of a bridged ring into `expected` triangles, verified.
fn clip(
    engine: &mut Engine<'_>,
    ring: &[u32],
    metric: [f64; 2],
    expected: usize,
) -> Result<Vec<[u32; 3]>, PlanarError> {
    let m = ring.len();
    let mut prev: Vec<usize> = (0..m).map(|i| (i + m - 1) % m).collect();
    let mut next: Vec<usize> = (0..m).map(|i| (i + 1) % m).collect();
    let mut alive = vec![true; m];
    engine.charge(m)?;
    let grid = Grid::new(&ring.iter().map(|&i| engine.p(i)).collect::<Vec<_>>());
    let ears = Ears {
        ring,
        grid: &grid,
        metric,
    };
    let mut version = vec![0u32; m];
    let mut remaining = m;
    let mut heap = BinaryHeap::new();
    let rank = |q: f64| q.to_bits();
    for p in 0..m {
        if let Some(q) = engine.ear_quality(&ears, &prev, &next, &alive, p)? {
            heap.push((rank(q), std::cmp::Reverse(p), 0u32));
        }
    }
    let mut triangles = Vec::with_capacity(expected);
    while remaining > 3 {
        let Some((_, std::cmp::Reverse(p), ver)) = heap.pop() else {
            // Removals can expose ears away from the clipped vertex; rescan once.
            let mut found = false;
            for p in 0..m {
                if !alive[p] {
                    continue;
                }
                version[p] += 1;
                if let Some(q) = engine.ear_quality(&ears, &prev, &next, &alive, p)? {
                    heap.push((rank(q), std::cmp::Reverse(p), version[p]));
                    found = true;
                }
            }
            if !found {
                return Err(PlanarError::UnresolvedGeometry);
            }
            continue;
        };
        if !alive[p] || ver != version[p] {
            continue;
        }
        let (a, b) = (prev[p], next[p]);
        triangles.push([ring[a], ring[p], ring[b]]);
        engine.charge(1)?;
        alive[p] = false;
        remaining -= 1;
        next[a] = b;
        prev[b] = a;
        for x in [a, b] {
            version[x] += 1;
            if remaining > 3 {
                if let Some(q) = engine.ear_quality(&ears, &prev, &next, &alive, x)? {
                    heap.push((rank(q), std::cmp::Reverse(x), version[x]));
                }
            }
        }
    }
    let Some(first) = (0..m).find(|&p| alive[p]) else {
        return Err(PlanarError::UnresolvedGeometry);
    };
    let last = [ring[prev[first]], ring[first], ring[next[first]]];
    let [a, b, c] = last.map(|i| engine.p(i));
    let lengths = [distance(a, b)?, distance(b, c)?, distance(c, a)?];
    if orient(a, b, c)? <= engine.eps * lengths.into_iter().fold(0., f64::max) {
        return Err(PlanarError::UnresolvedGeometry);
    }
    triangles.push(last);
    engine.verify(&triangles, expected)?;
    Ok(triangles)
}

/// The ring being clipped, its position grid and the ear-ranking metric.
struct Ears<'a> {
    ring: &'a [u32],
    grid: &'a Grid,
    metric: [f64; 2],
}
/// The bounding box of the points within `eps` of all three edge lines of a
/// counterclockwise triangle, with a safety factor; `None` when a corner is too sharp
/// to bound reliably (the caller then scans the whole ring).
fn widened(a: [f64; 2], b: [f64; 2], c: [f64; 2], eps: f64) -> Option<([f64; 2], [f64; 2])> {
    let mut reach = 0_f64;
    for (p, q, r) in [(a, b, c), (b, c, a), (c, a, b)] {
        let u = [q[0] - p[0], q[1] - p[1]];
        let v = [r[0] - p[0], r[1] - p[1]];
        let cos = (u[0] * v[0] + u[1] * v[1]) / (u[0].hypot(u[1]) * v[0].hypot(v[1]));
        let half = (0.5 * (1. - cos)).max(0.).sqrt();
        if half.is_nan() || half <= 1e-6 {
            return None;
        }
        reach = reach.max(eps / half);
    }
    let reach = 2. * reach + eps;
    let lo = [0, 1].map(|k| a[k].min(b[k]).min(c[k]) - reach);
    let hi = [0, 1].map(|k| a[k].max(b[k]).max(c[k]) + reach);
    (lo.iter().chain(&hi).all(|x| x.is_finite())).then_some((lo, hi))
}
/// The bounding box of `points`.
fn bounds(points: impl Iterator<Item = [f64; 2]>) -> ([f64; 2], [f64; 2]) {
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for p in points {
        for k in 0..2 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    }
    (lo, hi)
}
/// A uniform grid over a bounding box with about `count` cells, at most 4096 a side.
/// Cell indices never decrease along either axis, so the cell range of a box holds
/// the cell of every point inside it.
#[derive(Clone, Copy)]
struct Cells {
    origin: [f64; 2],
    size: [f64; 2],
    dims: [usize; 2],
}
impl Cells {
    fn new((lo, hi): ([f64; 2], [f64; 2]), count: usize) -> Self {
        let extent = [0, 1].map(|k| (hi[k] - lo[k]).max(0.));
        let side = (count as f64).sqrt().ceil().max(1.);
        let longest = extent[0].max(extent[1]);
        let dims = [0, 1].map(|k| {
            if longest > 0. && extent[k] > 0. {
                ((side * extent[k] / longest).ceil() as usize).clamp(1, 4096)
            } else {
                1
            }
        });
        let size = [0, 1].map(|k| {
            if extent[k] > 0. {
                extent[k] / dims[k] as f64
            } else {
                1.
            }
        });
        Self {
            origin: lo,
            size,
            dims,
        }
    }
    fn count(&self) -> usize {
        self.dims[0] * self.dims[1]
    }
    fn index(&self, p: [f64; 2]) -> [usize; 2] {
        [0, 1].map(|k| {
            let t = ((p[k] - self.origin[k]) / self.size[k]).floor();
            if t.is_finite() && t > 0. {
                (t as usize).min(self.dims[k] - 1)
            } else {
                0
            }
        })
    }
    fn flat(&self, [i, j]: [usize; 2]) -> usize {
        j * self.dims[0] + i
    }
}
/// A uniform grid of ring positions over their bounding box, about one per cell.
struct Grid {
    cells: Cells,
    lists: Vec<Vec<usize>>,
}
impl Grid {
    fn new(points: &[[f64; 2]]) -> Self {
        let cells = Cells::new(bounds(points.iter().copied()), points.len());
        let mut lists = vec![Vec::new(); cells.count()];
        for (q, p) in points.iter().enumerate() {
            lists[cells.flat(cells.index(*p))].push(q);
        }
        Self { cells, lists }
    }
    fn cells(&self, lo: [f64; 2], hi: [f64; 2]) -> impl Iterator<Item = &Vec<usize>> {
        let [i0, j0] = self.cells.index(lo);
        let [i1, j1] = self.cells.index(hi);
        (j0..=j1).flat_map(move |j| (i0..=i1).map(move |i| &self.lists[self.cells.flat([i, j])]))
    }
}

/// Hole bridging (see [`triangulate_uv`]): the ring bridged so far, with the grids its
/// searches use. Every bridge is the one an exhaustive search would choose: the
/// shortest from a hole vertex to a ring position whose segment no loop segment or
/// earlier bridge blocks and whose midpoint lies inside the face, ties broken by the
/// lowest hole position and then ring position. The grids only decide which
/// candidates and segments are tested, never a predicate, so work stays near the
/// hole instead of growing with the products of loop and ring sizes.
struct Bridging {
    ring: Ring,
    positions: Positions,
    segments: Segments,
    /// The boundary's bounding box; every ring position lies inside it.
    bounds: ([f64; 2], [f64; 2]),
}
impl Bridging {
    fn new(engine: &mut Engine<'_>) -> Result<Self, PlanarError> {
        let loops = engine.loops;
        let count: usize = loops.iter().map(Vec::len).sum();
        engine.charge(count)?;
        let bounds = bounds(loops.iter().flatten().map(|&i| engine.p(i)));
        let ring = Ring::new(&loops[0], engine.uv.len(), count + 2 * (loops.len() - 1));
        let positions = Positions::new(&ring, bounds, engine)?;
        let segments = Segments::new(engine, bounds)?;
        Ok(Self {
            ring,
            positions,
            segments,
            bounds,
        })
    }
    /// The shortest visible bridge from `hole`, as its hole position and ring position.
    /// Hole vertices are grouped by their cell of the position grid, and each group
    /// searches rings of cells around its own in order of a lower bound on their
    /// distance; a candidate is tested only once no unsearched cell can hold a shorter
    /// one, so candidates are tested in exactly the order of an exhaustive sort. Each
    /// ring position a group has found queues only its next candidate from the group.
    fn bridge(
        &mut self,
        engine: &mut Engine<'_>,
        hole: &[u32],
    ) -> Result<(usize, usize), PlanarError> {
        let cells = self.positions.cells;
        engine.charge(hole.len())?;
        let mut members: Vec<(usize, usize)> = hole
            .iter()
            .enumerate()
            .map(|(hi, &h)| (cells.flat(cells.index(engine.p(h))), hi))
            .collect();
        members.sort_unstable();
        let mut groups: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
        for (n, &(cell, _)) in members.iter().enumerate() {
            match groups.last_mut() {
                Some((last, range)) if *last == cell => range.end = n + 1,
                _ => groups.push((cell, n..n + 1)),
            }
        }
        let boxes: Vec<_> = groups
            .iter()
            .map(|(_, range)| bounds(members[range.clone()].iter().map(|&(_, hi)| engine.p(hole[hi]))))
            .collect();
        // A position k rings away lies k - 1 whole cells away along some axis, and a
        // position at least as far from the group's box as that box distance; the
        // factor absorbs rounding of the cell assignment and of the distances.
        let gap = cells.size[0].min(cells.size[1]) * (1. - 1e-9);
        let bound = |k: usize| if k < 2 { 0. } else { (k - 1) as f64 * gap };
        let mut heap: BinaryHeap<std::cmp::Reverse<Entry>> = (0..groups.len())
            .map(|g| std::cmp::Reverse(Entry::ring(0., g, 0)))
            .collect();
        while let Some(std::cmp::Reverse(entry)) = heap.pop() {
            let g = entry.group as usize;
            let (cell, range) = groups[g].clone();
            match entry.kind {
                Kind::Ring => {
                    let k = entry.label as usize;
                    let [ci, cj] = [cell % cells.dims[0], cell / cells.dims[0]];
                    let [width, height] = cells.dims;
                    let (lo, hi) = boxes[g];
                    for j in cj.saturating_sub(k)..=(cj + k).min(height - 1) {
                        let edge = j + k == cj || j == cj + k;
                        let columns = ci.saturating_sub(k)..=(ci + k).min(width - 1);
                        for i in columns.filter(|&i| edge || i + k == ci || i == ci + k) {
                            engine.charge(1)?;
                            for &slot in &self.positions.lists[cells.flat([i, j])] {
                                engine.charge(1)?;
                                let r = engine.p(self.ring.vertex[slot as usize]);
                                let [dx, dy] = [0, 1].map(|m| (lo[m] - r[m]).max(r[m] - hi[m]).max(0.));
                                let near = finite(dx.hypot(dy))? * (1. - 1e-9);
                                heap.push(std::cmp::Reverse(Entry::position(near, slot, g)));
                            }
                        }
                    }
                    if k < ci.max(width - 1 - ci).max(cj).max(height - 1 - cj) {
                        heap.push(std::cmp::Reverse(Entry::ring(bound(k + 1), g, k + 1)));
                    }
                }
                Kind::Position => {
                    let r = engine.p(self.ring.vertex[entry.slot as usize]);
                    if let Some((d, hi)) = following(engine, hole, &members[range], r, None)? {
                        let label = self.ring.label[entry.slot as usize];
                        let candidate = Entry::candidate(d, hi, label, entry.slot, g);
                        heap.push(std::cmp::Reverse(candidate));
                    }
                }
                Kind::Candidate => {
                    let (hi, at) = (entry.first as usize, entry.slot as usize);
                    let (h, r) = (hole[hi], self.ring.vertex[at]);
                    // At a repeated vertex the bridge must leave the copy whose interior
                    // angle contains it; another copy would splice the hole into the
                    // ring across a neighbouring bridge or loop, and the ring would
                    // fold there.
                    let enters =
                        self.ring.uses[r as usize] < 2 || self.enters(engine, at, engine.p(h))?;
                    if enters && self.visible(engine, h, r)? {
                        return Ok((hi, at));
                    }
                    let after = Some((entry.key, hi));
                    let r = engine.p(r);
                    if let Some((d, hi)) = following(engine, hole, &members[range], r, after)? {
                        let candidate = Entry::candidate(d, hi, entry.label, entry.slot, g);
                        heap.push(std::cmp::Reverse(candidate));
                    }
                }
            }
        }
        Err(PlanarError::UnresolvedGeometry)
    }
    /// Whether the direction from ring position `at` towards `x` lies strictly inside
    /// the ring's interior angle there: swept counterclockwise from the edge to the
    /// next position to the edge to the previous one.
    fn enters(&self, engine: &mut Engine<'_>, at: usize, x: [f64; 2]) -> Result<bool, PlanarError> {
        engine.charge(1)?;
        let ring = &self.ring;
        let v = engine.p(ring.vertex[at]);
        let next = engine.p(ring.vertex[ring.next[at] as usize]);
        let prev = engine.p(ring.vertex[ring.prev[at] as usize]);
        let [to_next, to_prev] = [orient(v, next, x)?, orient(v, prev, x)?];
        Ok(if orient(v, next, prev)? > 0. {
            // A convex angle: left of the next edge and right of the previous one.
            to_next > 0. && to_prev < 0.
        } else {
            // A reflex (or straight) angle: outside its convex complement.
            to_next > 0. || to_prev < 0.
        })
    }
    /// The ring's segments are the outer loop's, the bridged holes' and the bridges,
    /// so a bridge is visible when no loop segment or earlier bridge blocks it and its
    /// midpoint lies inside the face.
    fn visible(&mut self, engine: &mut Engine<'_>, a: u32, b: u32) -> Result<bool, PlanarError> {
        if self.segments.blocks(engine, a, b)? {
            return Ok(false);
        }
        let p = engine.p(a);
        let q = engine.p(b);
        self.segments
            .inside(engine, [p[0] * 0.5 + q[0] * 0.5, p[1] * 0.5 + q[1] * 0.5])
    }
    /// Splice `hole` into the ring at position `at`, starting and ending at hole
    /// position `hi`, and record the bridge.
    fn splice(
        &mut self,
        engine: &mut Engine<'_>,
        hole: &[u32],
        hi: usize,
        at: usize,
    ) -> Result<(), PlanarError> {
        engine.charge(hole.len() + 2)?;
        let first = self.ring.splice(at, hole, hi, engine)?;
        self.segments.add(engine, self.ring.vertex[at], hole[hi])?;
        if self.ring.len() > 2 * self.positions.built {
            self.positions = Positions::new(&self.ring, self.bounds, engine)?;
        } else {
            for slot in first..self.ring.len() {
                self.positions.insert(&self.ring, slot, engine);
            }
        }
        Ok(())
    }
}
/// A bridge search entry of hole vertex group `group`, in the order of its key. A
/// ring of cells `label` cells around the group's is keyed by a lower bound on the
/// distances of the positions in it; a ring position at `slot` found there by the
/// distance from the group's box; a candidate bridge from hole position `first` to
/// the ring position at `slot` (whose label is `label`) by its length. Rings order
/// before positions and positions before candidates of the same key, so a candidate
/// is taken only after everything that could hold one as short; candidates then order
/// by hole position and ring position.
#[derive(Clone, Copy, Debug)]
struct Entry {
    key: f64,
    kind: Kind,
    first: u32,
    label: u128,
    slot: u32,
    group: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Ring,
    Position,
    Candidate,
}
impl Entry {
    fn ring(key: f64, group: usize, k: usize) -> Self {
        Self {
            key,
            kind: Kind::Ring,
            first: 0,
            label: k as u128,
            slot: 0,
            group: group as u32,
        }
    }
    fn position(key: f64, slot: u32, group: usize) -> Self {
        Self {
            key,
            kind: Kind::Position,
            first: 0,
            label: 0,
            slot,
            group: group as u32,
        }
    }
    fn candidate(length: f64, hi: usize, label: u128, slot: u32, group: usize) -> Self {
        Self {
            key: length,
            kind: Kind::Candidate,
            first: hi as u32,
            label,
            slot,
            group: group as u32,
        }
    }
}
/// The candidate after `after` (by length, then hole position) from the hole vertices
/// `members` of a group to ring point `r`, or their first one.
fn following(
    engine: &mut Engine<'_>,
    hole: &[u32],
    members: &[(usize, usize)],
    r: [f64; 2],
    after: Option<(f64, usize)>,
) -> Result<Option<(f64, usize)>, PlanarError> {
    let order = |a: (f64, usize), b: (f64, usize)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1));
    let mut best = None;
    for &(_, hi) in members {
        engine.charge(1)?;
        let candidate = (distance(engine.p(hole[hi]), r)?, hi);
        if after.is_none_or(|a| order(candidate, a).is_gt())
            && best.is_none_or(|b| order(candidate, b).is_lt())
        {
            best = Some(candidate);
        }
    }
    Ok(best)
}
impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key
            .total_cmp(&other.key)
            .then(self.kind.cmp(&other.kind))
            .then(self.first.cmp(&other.first))
            .then(self.label.cmp(&other.label))
            .then(self.slot.cmp(&other.slot))
            .then(self.group.cmp(&other.group))
    }
}
/// The ring being bridged: a circular list of positions from the outer loop's first
/// vertex, each a use of a boundary vertex. Labels increase along the list, so they
/// order positions as their indices in an array of the ring would.
struct Ring {
    vertex: Vec<u32>,
    next: Vec<u32>,
    prev: Vec<u32>,
    label: Vec<u128>,
    /// Positions per boundary vertex.
    uses: Vec<u32>,
}
impl Ring {
    fn new(outer: &[u32], vertices: usize, capacity: usize) -> Self {
        let n = outer.len();
        let spacing = u128::MAX / (capacity as u128 + 2);
        let mut uses = vec![0; vertices];
        for &v in outer {
            uses[v as usize] += 1;
        }
        Self {
            vertex: outer.to_vec(),
            next: (0..n).map(|i| ((i + 1) % n) as u32).collect(),
            prev: (0..n).map(|i| ((i + n - 1) % n) as u32).collect(),
            label: (0..n).map(|i| (i as u128 + 1) * spacing).collect(),
            uses,
        }
    }
    fn len(&self) -> usize {
        self.vertex.len()
    }
    /// Insert `hole` from position `hi` round to it again, then a second use of the
    /// vertex at `at`, after `at` (the walk `ring[..=at] + hole + ring[at..]`).
    /// Returns the first new position. Labels are spread again when the gap after
    /// `at` cannot hold the new ones.
    fn splice(
        &mut self,
        at: usize,
        hole: &[u32],
        hi: usize,
        engine: &mut Engine<'_>,
    ) -> Result<usize, PlanarError> {
        let count = hole.len() as u128 + 2;
        let after = self.next[at] as usize;
        let upper = |ring: &Self| {
            if after == 0 {
                u128::MAX
            } else {
                ring.label[after]
            }
        };
        if (upper(self) - self.label[at]) / (count + 1) == 0 {
            engine.charge(self.len())?;
            let spacing = u128::MAX / (self.len() as u128 + count + 2);
            let mut slot = 0;
            for i in 0..self.len() {
                self.label[slot] = (i as u128 + 1) * spacing;
                slot = self.next[slot] as usize;
            }
        }
        let (start, step) = (self.label[at], (upper(self) - self.label[at]) / (count + 1));
        let first = self.len();
        let mut last = at;
        for k in 0..count as usize {
            let v = if k <= hole.len() {
                hole[(hi + k) % hole.len()]
            } else {
                self.vertex[at]
            };
            let slot = self.len();
            self.vertex.push(v);
            self.label.push(start + step * (k as u128 + 1));
            self.prev.push(last as u32);
            self.next.push(after as u32);
            self.next[last] = slot as u32;
            self.uses[v as usize] += 1;
            last = slot;
        }
        self.prev[after] = last as u32;
        Ok(first)
    }
    /// The ring as boundary vertex indices, from the outer loop's first vertex.
    fn walk(&self, engine: &mut Engine<'_>) -> Result<Vec<u32>, PlanarError> {
        engine.charge(self.len())?;
        let mut out = Vec::with_capacity(self.len());
        let mut slot = 0;
        for _ in 0..self.len() {
            out.push(self.vertex[slot]);
            slot = self.next[slot] as usize;
        }
        Ok(out)
    }
}
/// Ring positions by cell of a grid over the boundary's bounding box, rebuilt each
/// time the ring doubles so that cells hold about one position each.
struct Positions {
    cells: Cells,
    lists: Vec<Vec<u32>>,
    /// The ring length the grid was sized for.
    built: usize,
}
impl Positions {
    fn new(
        ring: &Ring,
        bounds: ([f64; 2], [f64; 2]),
        engine: &mut Engine<'_>,
    ) -> Result<Self, PlanarError> {
        let cells = Cells::new(bounds, ring.len());
        engine.charge(cells.count() + ring.len())?;
        let mut positions = Self {
            cells,
            lists: vec![Vec::new(); cells.count()],
            built: ring.len(),
        };
        for slot in 0..ring.len() {
            positions.insert(ring, slot, engine);
        }
        Ok(positions)
    }
    fn insert(&mut self, ring: &Ring, slot: usize, engine: &Engine<'_>) {
        let cell = self
            .cells
            .flat(self.cells.index(engine.p(ring.vertex[slot])));
        self.lists[cell].push(slot as u32);
    }
}
/// Loop segments (in loop order and orientation), then the bridges made so far, by
/// cell of a grid over the boundary's bounding box. A segment is listed in every cell
/// within `reach` of it, which exceeds the predicates' tolerance and the rounding of
/// the cover, so a test only needs the segments listed where it looks.
struct Segments {
    cells: Cells,
    lists: Vec<Vec<u32>>,
    ends: Vec<[u32; 2]>,
    /// The loop segments, before the bridges.
    loops: usize,
    /// The last query that tested each segment.
    seen: Vec<u32>,
    query: u32,
    reach: f64,
    cover: Vec<usize>,
}
impl Segments {
    fn new(engine: &mut Engine<'_>, bounds: ([f64; 2], [f64; 2])) -> Result<Self, PlanarError> {
        let loops = engine.loops;
        let count: usize = loops.iter().map(Vec::len).sum();
        let cells = Cells::new(bounds, count);
        engine.charge(cells.count())?;
        let (lo, hi) = bounds;
        let extent = (hi[0] - lo[0]).max(hi[1] - lo[1]);
        let mut segments = Self {
            cells,
            lists: vec![Vec::new(); cells.count()],
            ends: Vec::with_capacity(count + loops.len()),
            loops: count,
            seen: Vec::with_capacity(count + loops.len()),
            query: 0,
            reach: finite(4. * engine.eps + 1e-9 * extent)?,
            cover: Vec::new(),
        };
        for poly in loops {
            for i in 0..poly.len() {
                segments.add(engine, poly[i], poly[(i + 1) % poly.len()])?;
            }
        }
        Ok(segments)
    }
    /// List segment `c`-`d` in the cells it covers.
    fn add(&mut self, engine: &mut Engine<'_>, c: u32, d: u32) -> Result<(), PlanarError> {
        let id = self.ends.len() as u32;
        self.ends.push([c, d]);
        self.seen.push(0);
        let mut cover = std::mem::take(&mut self.cover);
        self.covered(engine.p(c), engine.p(d), &mut cover);
        engine.charge(cover.len())?;
        for &cell in &cover {
            // A cell met again by the next piece already lists the segment last.
            if self.lists[cell].last() != Some(&id) {
                self.lists[cell].push(id);
            }
        }
        self.cover = cover;
        Ok(())
    }
    /// The cells within `reach` of segment `a`-`b`: those of the boxes of pieces at
    /// most one cell long, widened by `reach` (a cell may appear twice).
    fn covered(&self, a: [f64; 2], b: [f64; 2], out: &mut Vec<usize>) {
        out.clear();
        let cells = self.cells;
        let span = ((b[0] - a[0]).abs() / cells.size[0])
            .max((b[1] - a[1]).abs() / cells.size[1])
            .ceil();
        let pieces = if span >= 1. {
            (span as usize).min(1 << 16)
        } else {
            1
        };
        let mut from = a;
        for k in 1..=pieces {
            let to = if k == pieces {
                b
            } else {
                let t = k as f64 / pieces as f64;
                [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
            };
            let lo = [0, 1].map(|m| from[m].min(to[m]) - self.reach);
            let hi = [0, 1].map(|m| from[m].max(to[m]) + self.reach);
            let [i0, j0] = cells.index(lo);
            let [i1, j1] = cells.index(hi);
            for j in j0..=j1 {
                for i in i0..=i1 {
                    out.push(cells.flat([i, j]));
                }
            }
            from = to;
        }
    }
    fn next_query(&mut self) {
        self.query = self.query.wrapping_add(1);
        if self.query == 0 {
            self.seen.fill(0);
            self.query = 1;
        }
    }
    /// Whether a loop segment or bridge blocks segment `a`-`b` (`Engine::blocked`).
    fn blocks(&mut self, engine: &mut Engine<'_>, a: u32, b: u32) -> Result<bool, PlanarError> {
        self.next_query();
        let mut cover = std::mem::take(&mut self.cover);
        self.covered(engine.p(a), engine.p(b), &mut cover);
        let mut blocked = false;
        'cells: for &cell in &cover {
            engine.charge(1)?;
            for &id in &self.lists[cell] {
                if self.seen[id as usize] == self.query {
                    continue;
                }
                self.seen[id as usize] = self.query;
                let [c, d] = self.ends[id as usize];
                if engine.blocked(a, b, c, d)? {
                    blocked = true;
                    break 'cells;
                }
            }
        }
        self.cover = cover;
        Ok(blocked)
    }
    /// Even/odd crossing of the loops by the horizontal line through `p`; every loop
    /// segment it crosses, or that lies within `reach` of `p`, is listed in `p`'s row.
    fn inside(&mut self, engine: &mut Engine<'_>, p: [f64; 2]) -> Result<bool, PlanarError> {
        self.next_query();
        let j = self.cells.index(p)[1];
        let mut inside = false;
        for i in 0..self.cells.dims[0] {
            engine.charge(1)?;
            for &id in &self.lists[self.cells.flat([i, j])] {
                if id as usize >= self.loops || self.seen[id as usize] == self.query {
                    continue;
                }
                self.seen[id as usize] = self.query;
                engine.charge(1)?;
                let [a, b] = self.ends[id as usize].map(|v| engine.p(v));
                if segment_distance(p, a, b)? <= engine.eps {
                    return Ok(false);
                }
                if (a[1] > p[1]) != (b[1] > p[1]) && (orient(a, b, p)? > 0.) == (b[1] > a[1]) {
                    inside = !inside;
                }
            }
        }
        Ok(inside)
    }
}
struct Engine<'a> {
    uv: Vec<[f64; 2]>,
    loops: &'a [Vec<u32>],
    eps: f64,
    work: usize,
}
fn finite(x: f64) -> Result<f64, PlanarError> {
    if x.is_finite() {
        Ok(x)
    } else {
        Err(PlanarError::UnresolvedGeometry)
    }
}
fn distance(a: [f64; 2], b: [f64; 2]) -> Result<f64, PlanarError> {
    finite((b[0] - a[0]).hypot(b[1] - a[1]))
}
fn orient(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> Result<f64, PlanarError> {
    finite((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]))
}
fn segment_distance(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> Result<f64, PlanarError> {
    let length = distance(a, b)?;
    if length == 0. {
        return distance(p, a);
    }
    let d = [(b[0] - a[0]) / length, (b[1] - a[1]) / length];
    let t = finite((p[0] - a[0]) * d[0] + (p[1] - a[1]) * d[1])?.clamp(0., length);
    distance(p, [a[0] + t * d[0], a[1] + t * d[1]])
}
impl Engine<'_> {
    fn p(&self, i: u32) -> [f64; 2] {
        self.uv[i as usize]
    }
    fn charge(&mut self, n: usize) -> Result<(), PlanarError> {
        self.work = self.work.checked_sub(n).ok_or(PlanarError::ResourceLimit)?;
        Ok(())
    }
    fn blocked(&mut self, a: u32, b: u32, c: u32, d: u32) -> Result<bool, PlanarError> {
        self.charge(1)?;
        if (a == c && b == d) || (a == d && b == c) {
            return Ok(true);
        }
        // Incident edges may share only the endpoint, not overlap/backtrack.
        for (p, x, y) in [(a, c, d), (b, c, d), (c, a, b), (d, a, b)] {
            if p != x && p != y && segment_distance(self.p(p), self.p(x), self.p(y))? <= self.eps {
                return Ok(true);
            }
        }
        if a == c || a == d || b == c || b == d {
            return Ok(false);
        }
        let [a, b, c, d] = [a, b, c, d].map(|i| self.p(i));
        Ok(orient(a, b, c)?.signum() != orient(a, b, d)?.signum()
            && orient(c, d, a)?.signum() != orient(c, d, b)?.signum())
    }
    /// Ear test at ring position `p` of the linked ring; returns the ear's minimum
    /// angle in the metric chart (radians) when it is a valid ear.
    fn ear_quality(
        &mut self,
        ears: &Ears<'_>,
        prev: &[usize],
        next: &[usize],
        alive: &[bool],
        p: usize,
    ) -> Result<Option<f64>, PlanarError> {
        self.charge(1)?;
        let ring = ears.ring;
        let ids = [ring[prev[p]], ring[p], ring[next[p]]];
        let [a, b, c] = ids.map(|j| self.p(j));
        let lengths = [distance(a, b)?, distance(b, c)?, distance(c, a)?];
        if orient(a, b, c)? <= self.eps * lengths.into_iter().fold(0., f64::max) {
            return Ok(None);
        }
        // Boundary points on a proposed diagonal block the ear: retaining them
        // prevents a T-junction instead of silently dropping collinear samples.
        // Blocking points lie within `eps` of every edge line, hence in the ear's
        // bounding box widened by each corner's offset `eps / sin(angle / 2)`.
        let mut blocked = false;
        let test = |engine: &mut Self, q: usize| -> Result<bool, PlanarError> {
            engine.charge(1)?;
            let j = ring[q];
            if ids.contains(&j) {
                return Ok(false);
            }
            let x = engine.p(j);
            Ok(orient(a, b, x)? >= -engine.eps * lengths[0]
                && orient(b, c, x)? >= -engine.eps * lengths[1]
                && orient(c, a, x)? >= -engine.eps * lengths[2])
        };
        match widened(a, b, c, self.eps) {
            Some((lo, hi)) => {
                for cell in ears.grid.cells(lo, hi) {
                    self.charge(1)?;
                    for &q in cell {
                        if alive[q] && q != prev[p] && q != p && q != next[p] && test(self, q)? {
                            blocked = true;
                            break;
                        }
                    }
                    if blocked {
                        break;
                    }
                }
            }
            None => {
                let mut q = next[next[p]];
                while q != prev[p] {
                    if test(self, q)? {
                        blocked = true;
                        break;
                    }
                    q = next[q];
                }
            }
        }
        if blocked {
            return Ok(None);
        }
        let metric = ears.metric;
        let [a, b, c] = [a, b, c].map(|v| [v[0] * metric[0], v[1] * metric[1]]);
        let angle = |p: [f64; 2], q: [f64; 2], r: [f64; 2]| -> Result<f64, PlanarError> {
            let u = [q[0] - p[0], q[1] - p[1]];
            let v = [r[0] - p[0], r[1] - p[1]];
            let cross = finite(u[0] * v[1] - u[1] * v[0])?;
            let dot = finite(u[0] * v[0] + u[1] * v[1])?;
            Ok(cross.abs().atan2(dot))
        };
        let quality = angle(a, b, c)?.min(angle(b, c, a)?).min(angle(c, a, b)?);
        Ok(Some(finite(quality)?))
    }
    fn verify(&mut self, triangles: &[[u32; 3]], expected: usize) -> Result<(), PlanarError> {
        if triangles.len() != expected {
            return Err(PlanarError::UnresolvedGeometry);
        }
        let mut edges = BTreeMap::<(u32, u32), (usize, i32)>::new();
        let mut area = 0.;
        for &[a, b, c] in triangles {
            self.charge(3)?;
            area = finite(area + orient(self.p(a), self.p(b), self.p(c))?)?;
            for (u, v) in [(a, b), (b, c), (c, a)] {
                let e = edges.entry((u.min(v), u.max(v))).or_default();
                e.0 += 1;
                e.1 += if u < v { 1 } else { -1 };
            }
        }
        let mut polygon_area = 0.;
        for poly in self.loops {
            for i in 0..poly.len() {
                self.charge(1)?;
                let a = poly[i];
                let b = poly[(i + 1) % poly.len()];
                if edges.remove(&(a.min(b), a.max(b))) != Some((1, if a < b { 1 } else { -1 })) {
                    return Err(PlanarError::UnresolvedGeometry);
                }
                polygon_area =
                    finite(polygon_area + orient(self.p(poly[0]), self.p(a), self.p(b))?)?;
            }
        }
        if edges.values().any(|&e| e != (2, 0))
            || (area - polygon_area).abs()
                > finite(1e-10 * polygon_area.abs() + self.eps * self.eps * expected as f64)?
        {
            return Err(PlanarError::UnresolvedGeometry);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Engine, PlanarError, PlanarOptions, bridged, distance, orient, segment_distance,
        triangulate_uv,
    };

    /// The ring of the documented bridge rule found by an exhaustive search: for each
    /// hole, every pair of a hole position and a ring position in order of length, then
    /// hole position, then ring position, tested against every loop and ring segment.
    fn exhaustive(engine: &mut Engine<'_>) -> Result<Vec<u32>, PlanarError> {
        let loops = engine.loops;
        let inside = |engine: &mut Engine<'_>, q: [f64; 2]| -> Result<bool, PlanarError> {
            let mut inside = false;
            for poly in loops {
                for i in 0..poly.len() {
                    let (a, b) = (engine.p(poly[i]), engine.p(poly[(i + 1) % poly.len()]));
                    if segment_distance(q, a, b)? <= engine.eps {
                        return Ok(false);
                    }
                    if (a[1] > q[1]) != (b[1] > q[1]) && (orient(a, b, q)? > 0.) == (b[1] > a[1]) {
                        inside = !inside;
                    }
                }
            }
            Ok(inside)
        };
        let mut ring = loops[0].clone();
        let mut pending: Vec<&Vec<u32>> = loops[1..].iter().collect();
        let mut leftmost_first = false;
        while let Some(&hole) = pending.first() {
            let mut candidates = Vec::new();
            for (hi, &h) in hole.iter().enumerate() {
                for (ri, &r) in ring.iter().enumerate() {
                    candidates.push((distance(engine.p(h), engine.p(r))?, hi, ri));
                }
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let mut found = None;
            for (_, hi, ri) in candidates {
                let (h, r, n) = (hole[hi], ring[ri], ring.len());
                if ring.iter().filter(|&&v| v == r).count() > 1 {
                    let (v, x) = (engine.p(r), engine.p(h));
                    let (next, prev) = (
                        engine.p(ring[(ri + 1) % n]),
                        engine.p(ring[(ri + n - 1) % n]),
                    );
                    let [to_next, to_prev] = [orient(v, next, x)?, orient(v, prev, x)?];
                    let enters = if orient(v, next, prev)? > 0. {
                        to_next > 0. && to_prev < 0.
                    } else {
                        to_next > 0. || to_prev < 0.
                    };
                    if !enters {
                        continue;
                    }
                }
                let mut blocked = false;
                for poly in loops.iter().chain(std::iter::once(&ring)) {
                    for i in 0..poly.len() {
                        blocked =
                            blocked || engine.blocked(h, r, poly[i], poly[(i + 1) % poly.len()])?;
                    }
                }
                let (p, q) = (engine.p(h), engine.p(r));
                if !blocked && inside(engine, [p[0] * 0.5 + q[0] * 0.5, p[1] * 0.5 + q[1] * 0.5])? {
                    found = Some((hi, ri));
                    break;
                }
            }
            let Some((hi, ri)) = found else {
                if leftmost_first {
                    return Err(PlanarError::UnresolvedGeometry);
                }
                leftmost_first = true;
                let leftmost = |hole: &[u32]| {
                    hole.iter()
                        .map(|&i| engine.p(i))
                        .fold([f64::INFINITY; 2], |m, p| if p < m { p } else { m })
                };
                pending.sort_by(|a, b| leftmost(a).partial_cmp(&leftmost(b)).unwrap());
                continue;
            };
            pending.remove(0);
            let mut joined = ring[..=ri].to_vec();
            joined.extend((0..=hole.len()).map(|j| hole[(hi + j) % hole.len()]));
            joined.extend_from_slice(&ring[ri..]);
            ring = joined;
        }
        Ok(ring)
    }
    /// A triangulation engine for loops of `uv` with `work` units and the
    /// triangulator's resolution.
    fn engine<'a>(uv: &[[f64; 2]], loops: &'a [Vec<u32>], work: usize) -> Engine<'a> {
        let eps =
            crate::resolution_tolerance(loops.iter().flatten().map(|&i| uv[i as usize]), 1e-5)
                .unwrap();
        Engine {
            uv: uv.to_vec(),
            loops,
            eps,
            work,
        }
    }
    /// A regular polygon of `n` corners around `c`, counterclockwise from `phase`, or
    /// clockwise as a hole.
    fn polygon(c: [f64; 2], radius: f64, n: usize, phase: f64, hole: bool) -> Vec<[f64; 2]> {
        let mut points: Vec<[f64; 2]> = (0..n)
            .map(|k| {
                let a = phase + std::f64::consts::TAU * k as f64 / n as f64;
                [c[0] + radius * a.cos(), c[1] + radius * a.sin()]
            })
            .collect();
        if hole {
            points.reverse();
        }
        points
    }

    #[test]
    fn indexed_bridges_are_those_of_an_exhaustive_search() {
        // Faces with holes of 3 to 9 corners in jittered cells, in a square or an L
        // (whose reflex corner hides holes from part of the outer loop), and with
        // axis-aligned square holes on a regular grid, whose bridges tie exactly.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        for case in 0..60 {
            let (cells, ell) = (2 + case % 7, case % 3 == 1);
            let side = cells as f64;
            let mut loops = vec![if ell {
                let h = (cells / 2) as f64;
                vec![
                    [0., 0.],
                    [side, 0.],
                    [side, h],
                    [h, h],
                    [h, side],
                    [0., side],
                ]
            } else {
                vec![[0., 0.], [side, 0.], [side, side], [0., side]]
            }];
            for i in 0..cells {
                for j in 0..cells {
                    let c = [i as f64 + 0.5, j as f64 + 0.5];
                    if ell && c[0] > (cells / 2) as f64 && c[1] > (cells / 2) as f64 {
                        continue;
                    }
                    if case % 3 == 2 {
                        loops.push(polygon(c, 0.3, 4, std::f64::consts::FRAC_PI_4, true));
                    } else if random() < 0.8 {
                        let jitter = [random() - 0.5, random() - 0.5].map(|d| 0.2 * d);
                        let corners = 3 + (random() * 7.) as usize;
                        let radius = 0.1 + 0.15 * random();
                        let centre = [c[0] + jitter[0], c[1] + jitter[1]];
                        loops.push(polygon(centre, radius, corners, random() * 6.3, true));
                    }
                }
            }
            if loops.len() < 2 {
                continue;
            }
            let mut uv = Vec::new();
            let mut boundaries = Vec::new();
            for l in &loops {
                let first = uv.len() as u32;
                uv.extend_from_slice(l);
                boundaries.push((first..uv.len() as u32).collect::<Vec<u32>>());
            }
            let expected = exhaustive(&mut engine(&uv, &boundaries, usize::MAX));
            let found = bridged(&mut engine(&uv, &boundaries, usize::MAX));
            assert_eq!(found, expected, "case {case}");
        }
    }

    #[test]
    fn thousands_of_holes_bridge_in_work_linear_in_the_boundary() {
        // 1,600 octagonal holes, 12,804 vertices: the exhaustive search compares every
        // hole vertex with every ring position, about 10^9 pairs for this face.
        let mut loops = vec![vec![[0., 0.], [40., 0.], [40., 40.], [0., 40.]]];
        for i in 0..40 {
            for j in 0..40 {
                loops.push(polygon([i as f64 + 0.5, j as f64 + 0.5], 0.3, 8, 0.1, true));
            }
        }
        let mut uv = Vec::new();
        let mut boundaries = Vec::new();
        for l in &loops {
            let first = uv.len() as u32;
            uv.extend_from_slice(l);
            boundaries.push((first..uv.len() as u32).collect::<Vec<u32>>());
        }
        let options = PlanarOptions {
            max_work: 3_000_000,
            ..PlanarOptions::default()
        };
        let triangles = triangulate_uv(&uv, &boundaries, options, [1.; 2]).unwrap();
        assert_eq!(triangles.len(), uv.len() + 2 * 1600 - 2);
        let octagon = 0.5 * 8. * 0.09 * (std::f64::consts::TAU / 8.).sin();
        assert!((area(&uv, &triangles) - (1600. - 1600. * octagon)).abs() < 1e-9);
        // The budget still binds, and is reported as such.
        let options = PlanarOptions {
            max_work: 300_000,
            ..PlanarOptions::default()
        };
        assert_eq!(
            triangulate_uv(&uv, &boundaries, options, [1.; 2]),
            Err(PlanarError::ResourceLimit)
        );
    }

    #[test]
    fn a_large_hole_bridges_without_comparing_every_pair() {
        // An annulus of 4,096 positions on each circle: ranking its 16.8M pairs of a hole
        // and a ring position once exceeded the default 10M units of a face.
        let outer = polygon([0., 0.], 2., 4096, 0., false);
        let inner = polygon([0., 0.], 1., 4096, 0.0003, true);
        let (uv, boundaries) = indexed(&[outer, inner]);
        let ring = bridged(&mut engine(&uv, &boundaries, 4_000_000)).unwrap();
        assert_eq!(ring.len(), 8192 + 2);
        let triangles =
            triangulate_uv(&uv, &boundaries, PlanarOptions::default(), [1.; 2]).unwrap();
        assert_eq!(triangles.len(), 8192);
        let area_expected = 0.5 * 4096. * (std::f64::consts::TAU / 4096.).sin() * (4. - 1.);
        assert!((area(&uv, &triangles) - area_expected).abs() < 1e-9);
    }

    /// Loops of points as one vertex array and index loops.
    fn indexed(loops: &[Vec<[f64; 2]>]) -> (Vec<[f64; 2]>, Vec<Vec<u32>>) {
        let mut uv = Vec::new();
        let mut boundaries = Vec::new();
        for l in loops {
            let first = uv.len() as u32;
            uv.extend_from_slice(l);
            boundaries.push((first..uv.len() as u32).collect());
        }
        (uv, boundaries)
    }
    fn area(uv: &[[f64; 2]], triangles: &[[u32; 3]]) -> f64 {
        triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|i| uv[i as usize]);
                0.5 * ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]))
            })
            .sum()
    }

    #[test]
    fn a_hole_bridged_to_a_repeated_vertex_leaves_the_copy_that_faces_it() {
        // Hole 1 is bridged from its corner V = (14, 1) to the outer corner (20, 0),
        // so V is in the ring twice. Hole 2's nearest vertex is (14.5, 1), east of V:
        // only the copy of V whose interior angle faces east can take its bridge.
        let outer = vec![[0., 0.], [20., 0.], [20., 6.], [0., 6.]];
        let first = vec![[12., 1.], [12., 4.5], [14., 4.5], [14., 1.]];
        let second = vec![[14.5, 1.], [14.5, 4.5], [17., 4.5], [17., 1.]];
        let (uv, boundaries) = indexed(&[outer, first, second]);
        let triangles =
            triangulate_uv(&uv, &boundaries, PlanarOptions::default(), [1.; 2]).unwrap();
        // Twelve vertices and two holes: 12 + 2 * 2 - 2 triangles covering the area.
        assert_eq!(triangles.len(), 14);
        let expected = 120. - 7. - 8.75;
        assert!((area(&uv, &triangles) - expected).abs() < 1e-9);
    }

    #[test]
    fn a_boundary_straight_to_its_fitting_noise_still_triangulates() {
        // A strip 1.4 wide and 0.0026 high (a cylinder band in radians and metres):
        // its bottom edge, a fitted pcurve of a circle, bends by 3e-11 over its
        // length (9 samples); its top edge is exactly straight (7 samples). Clipping
        // across the bottom leaves a remainder within that bend of one line, in which
        // the first pass finds no ear.
        let mut strip = Vec::new();
        for i in 0..=8 {
            let x = 1.4 * i as f64 / 8.;
            strip.push([x, -2e-10 - 3e-11 * x * (2.8 - x) / 1.96]);
        }
        for i in (0..=6).rev() {
            strip.push([1.4 * i as f64 / 6., 0.0026]);
        }
        let (uv, boundaries) = indexed(&[strip]);
        let triangles =
            triangulate_uv(&uv, &boundaries, PlanarOptions::default(), [1e-3, 1.]).unwrap();
        assert_eq!(triangles.len(), 14);
        assert!((area(&uv, &triangles) - 1.4 * 0.0026).abs() < 1e-9);
    }

    #[test]
    fn a_hole_its_later_holes_enclose_is_bridged_after_them() {
        // A 2 x 2 hole in the middle of a 10 x 10 face, listed first, between an L
        // along the left and bottom sides and an L along the right and top sides:
        // from the middle hole no outer corner is visible past the Ls, so in face
        // order it has no bridge. Bridged leftmost first (the Ls, then it) it has one.
        let outer = vec![[0., 0.], [10., 0.], [10., 10.], [0., 10.]];
        let middle = vec![[4., 4.], [4., 6.], [6., 6.], [6., 4.]];
        let lower = vec![[1., 1.], [1., 7.], [2., 7.], [2., 2.], [9., 2.], [9., 1.]];
        let upper = vec![[9., 9.], [9., 3.], [8., 3.], [8., 8.], [1., 8.], [1., 9.]];
        let (uv, boundaries) = indexed(&[outer, middle, lower, upper]);
        let triangles =
            triangulate_uv(&uv, &boundaries, PlanarOptions::default(), [1.; 2]).unwrap();
        // Twenty vertices and three holes: 20 + 2 * 3 - 2 triangles covering the area.
        assert_eq!(triangles.len(), 24);
        assert!((area(&uv, &triangles) - (100. - 4. - 13. - 13.)).abs() < 1e-9);
    }
}
