//! Native 2D/3D perspective quad & triangle scanline rasterizer (`0x470EB0`, `0x471930`,
//! `0x471AA0`, `0x471C50`), plus precomputed spherical `Lens` displacement map (`0x428330`).

use crate::image::{SurfaceId, SurfaceKey};
use crate::render::FRAME_HEIGHT;

const DEG_TO_RAD: f64 = std::f64::consts::PI / 180.0;

/// One horizontal scanline span emitted by the native polygon edge rasterizer (`0x471AA0` + `0x471C50`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanSpan {
    /// Inclusive left screen X (`i16::MAX` when row is empty).
    pub x_left: i16,
    /// Exclusive right screen X (`i16::MIN` when row is empty).
    pub x_right: i16,
    /// Leftmost source U in 16.16 fixed point.
    pub u0: i32,
    /// Leftmost source V in 16.16 fixed point.
    pub v0: i32,
    /// Per-pixel horizontal U step in 16.16 fixed point.
    pub du_dx: i32,
    /// Per-pixel horizontal V step in 16.16 fixed point.
    pub dv_dx: i32,
}

impl ScanSpan {
    pub const EMPTY: Self = Self {
        x_left: i16::MAX,
        x_right: i16::MIN,
        u0: 0,
        v0: 0,
        du_dx: 0,
        dv_dx: 0,
    };

    pub fn is_empty(&self) -> bool {
        self.x_left >= self.x_right
    }
}

/// Compact vertical slice of scanlines (`min_y .. min_y + rows.len()`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpanTable {
    pub min_y: u16,
    pub rows: Vec<ScanSpan>,
}

/// Optional camera parameters inherited from an ancestor `CreateCamera` (`0x4364C0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraParams {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub rot_deg: [f64; 3],
}

/// Local quad corner convention matching native sprite mesh builders (`0x470A40`, `0x470B20`, `0x440A66`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuadCornersMode {
    /// Default sprite initialization (`0x470A40`) and `SetImage` (`0x442908`):
    /// `x in [-(w >> 1), +(w >> 1)]`, `y in [+(h >> 1), ((h & 1) ^ 1) - (h >> 1)]`.
    #[default]
    Default,
    /// Explicit `SetVertex(px, py)` (`0x470B20`):
    /// `x in [-px, w - px]`, `y in [py, py - h]`.
    Vertex,
    /// Explicit `SetChip(x, y, w, h)` (`0x440A66`):
    /// symmetric `x in [-(w >> 1), +(w >> 1)]`, `y in [+(h >> 1), -(h >> 1)]`.
    Chip,
}

/// Full native sprite quad transform input to `0x470EB0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuadTransform {
    /// Logical sprite size (or chip size) before scaling.
    pub width: i32,
    pub height: i32,
    /// Pivot in local sprite coordinates (`SetVertex`, default `(width >> 1, height >> 1)`).
    pub pivot: (i32, i32),
    /// Local corner geometry convention (`Default`, `Vertex`, or `Chip`).
    pub corners_mode: QuadCornersMode,
    /// Top-left position on the 800 × 600 screen (including any shake offset).
    pub pos: (i32, i32),
    /// Optional Z depth offset (`[mesh+0xa0]`, initialized to `priority` for `CreateCamera` children).
    pub z_offset: i32,
    /// Scale in permille (`1000` = 1.0×).
    pub scale: [i32; 2],
    /// Rotation angles in degrees `(rx, ry, rz)`.
    pub rot_deg: [f64; 3],
    /// Source UV rectangle `(u0, v0, u_max, v_max)` in texel coordinates.
    pub uv_rect: (i32, i32, i32, i32),
    /// Inherited `CreateCamera` ancestor state if any.
    pub camera: Option<CameraParams>,
}

/// Native 3-axis Euler rotation matrix (`sub_471930`, row-vector convention `p' = p * R`).
pub fn native_rotation_matrix(rx_deg: f64, ry_deg: f64, rz_deg: f64) -> [[f64; 4]; 4] {
    let rx = rx_deg * DEG_TO_RAD;
    let ry = ry_deg * DEG_TO_RAD;
    let rz = rz_deg * DEG_TO_RAD;

    let (srx, crx) = rx.sin_cos();
    let (sry, cry) = ry.sin_cos();
    let (srz, crz) = rz.sin_cos();

    // Matches `0x471930` verbatim (where trig sum/difference identities simplify to):
    // v11 = (sin(rx+rz) - sin(rx-rz)) / 2 = crx * srz
    // v13 = (sin(rx+rz) + sin(rx-rz)) / 2 = srx * crz
    // v18 = (cos(rx+rz) + cos(rx-rz)) / 2 = crx * crz
    // v10 = -(cos(rx+rz) - cos(rx-rz)) / 2 = srx * srz
    let r00 = crz * cry;
    let r01 = -srz * cry;
    let r02 = sry;

    let r10 = srx * crz * sry + crx * srz;
    let r11 = crx * crz - srx * srz * sry;
    let r12 = -srx * cry;

    let r20 = srx * srz - crx * crz * sry;
    let r21 = crx * srz * sry + srx * crz;
    let r22 = crx * cry;

    [
        [r00, r01, r02, 0.0],
        [r10, r11, r12, 0.0],
        [r20, r21, r22, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn mat4_mul_f64(a: &[[f64; 4]; 4], b: &[[f64; 4]; 4]) -> [[f64; 4]; 4] {
    let mut out = [[0.0f64; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] =
                a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c] + a[r][3] * b[3][c];
        }
    }
    out
}

/// Project 3 or 4 local 3D vertices (`z = 0`) through the native `0x470EB0` pipeline
/// and rasterize polygon edges into per-scanline spans (`0x471AA0` + `0x471C50`).
#[allow(clippy::too_many_arguments)]
pub fn rasterize_projected_polygon(
    local_xy: &[[f64; 2]],
    uv_xy: &[[i32; 2]],
    pivot: (i32, i32),
    pos: (i32, i32),
    z_offset: i32,
    scale: [i32; 2],
    rot_deg: [f64; 3],
    camera: Option<CameraParams>,
    tex_width: i32,
) -> SpanTable {
    let count = local_xy.len();
    debug_assert!(count == 3 || count == 4);
    debug_assert_eq!(count, uv_xy.len());

    let s_mat = [
        [f64::from(scale[0]) / 1000.0, 0.0, 0.0, 0.0],
        [0.0, f64::from(scale[1]) / 1000.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let (r_mat, t_mat) = if let Some(cam) = camera {
        let r = native_rotation_matrix(
            rot_deg[0] - cam.rot_deg[0],
            rot_deg[1] - cam.rot_deg[1],
            rot_deg[2] - cam.rot_deg[2],
        );
        let t = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [
                f64::from(pos.0 - cam.x + pivot.0),
                f64::from(cam.y - pos.1 - pivot.1),
                1000.0 - f64::from(z_offset),
                1.0,
            ],
        ];
        (r, t)
    } else {
        let r = native_rotation_matrix(rot_deg[0], rot_deg[1], rot_deg[2]);
        let t = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 1000.0, 1.0],
        ];
        (r, t)
    };
    let sr = mat4_mul_f64(&s_mat, &r_mat);
    let m = mat4_mul_f64(&sr, &t_mat);

    let mut screen = [[0i32; 2]; 4];
    for i in 0..count {
        let vx = local_xy[i][0];
        let vy = local_xy[i][1];
        let tx = vx * m[0][0] + vy * m[1][0] + m[3][0];
        let ty = vx * m[0][1] + vy * m[1][1] + m[3][1];
        let tz = vx * m[0][2] + vy * m[1][2] + m[3][2];
        if tz.abs() < 1e-6 {
            return SpanTable::default();
        }
        let (sx, sy) = if let Some(cam) = camera {
            let cz = f64::from(cam.z);
            let k = cz / tz;
            (
                (tx * k - (k - 1.0) * 400.0) as i32,
                (-(ty * k) - (k - 1.0) * 300.0) as i32,
            )
        } else {
            (
                (tx * 1000.0 / tz) as i32 + pos.0 + pivot.0,
                (-(ty * 1000.0 / tz)) as i32 + pos.1 + pivot.1,
            )
        };
        screen[i] = [
            sx.clamp(i32::from(i16::MIN) + 1, i32::from(i16::MAX) - 1),
            sy,
        ];
    }

    rasterize_screen_polygon(&screen[..count], uv_xy, tex_width)
}

/// Build the native scanline span table for a quad sprite (`0x470EB0`).
pub fn build_quad_spans(t: &QuadTransform) -> SpanTable {
    let (left, right, top, bottom) = match t.corners_mode {
        QuadCornersMode::Default => {
            // Exact native `0x470A40` default quad corners:
            // x in [-(w >> 1), +(w >> 1)], y in [+(h >> 1), ((h & 1) ^ 1) - (h >> 1)].
            let hw = t.width >> 1;
            let hh = t.height >> 1;
            let y_bot = (1 - (t.height & 1)) - hh;
            (
                f64::from(-hw),
                f64::from(hw),
                f64::from(hh),
                f64::from(y_bot),
            )
        }
        QuadCornersMode::Vertex => {
            // Exact native `0x470B20` (`SetVertex`) quad corners:
            // x in [-px, width - px], y in [py, py - height].
            (
                f64::from(-t.pivot.0),
                f64::from(t.width - t.pivot.0),
                f64::from(t.pivot.1),
                f64::from(t.pivot.1 - t.height),
            )
        }
        QuadCornersMode::Chip => {
            // Exact native `0x440A66..0x440B65` (`SetChip`) quad corners:
            // symmetric x in [-(w >> 1), +(w >> 1)], y in [+(h >> 1), -(h >> 1)].
            let hw = t.width >> 1;
            let hh = t.height >> 1;
            (f64::from(-hw), f64::from(hw), f64::from(hh), f64::from(-hh))
        }
    };
    let (u0, v0, u1, v1) = t.uv_rect;
    let local = [[left, top], [right, top], [right, bottom], [left, bottom]];
    let uvs = [[u0, v0], [u1, v0], [u1, v1], [u0, v1]];
    rasterize_projected_polygon(
        &local,
        &uvs,
        t.pivot,
        t.pos,
        t.z_offset,
        t.scale,
        t.rot_deg,
        t.camera,
        (u1 - u0 + 1).max(1),
    )
}

/// Build the native scanline span table for a 3-vertex `Split` triangle shard (`0x46FB40` + `0x470EB0`).
#[allow(clippy::too_many_arguments)]
pub fn build_triangle_spans(
    local_xy: [[f64; 2]; 3],
    uv_xy: [[i32; 2]; 3],
    pivot: (i32, i32),
    pos: (i32, i32),
    scale: [i32; 2],
    rot_deg: [f64; 3],
    camera: Option<CameraParams>,
    tex_width: i32,
) -> SpanTable {
    rasterize_projected_polygon(
        &local_xy, &uv_xy, pivot, pos, 0, scale, rot_deg, camera, tex_width,
    )
}

/// Rasterize a 3- or 4-vertex screen polygon into 600 scanline spans (`0x471AA0` + `0x471C50`).
fn rasterize_screen_polygon(screen: &[[i32; 2]], uv_xy: &[[i32; 2]], tex_width: i32) -> SpanTable {
    let count = screen.len();
    // Exact native `0x471AB4..0x471AE3`: a 4-vertex quad with non-zero vertical UV extent
    // whose projected screen vertices all collapse onto one horizontal scanline draws nothing.
    if count == 4
        && uv_xy[3][1] != uv_xy[0][1]
        && screen[0][1] == screen[1][1]
        && screen[1][1] == screen[2][1]
        && screen[2][1] == screen[3][1]
    {
        return SpanTable::default();
    }

    let height = FRAME_HEIGHT as usize;
    let mut x_left = [i32::MAX; 600];
    let mut x_right = [i32::MIN; 600];
    let mut u_left = [0i32; 600];
    let mut v_left = [0i32; 600];
    let mut u_right = [0i32; 600];
    let mut v_right = [0i32; 600];

    for i in 0..count {
        let j = (i + 1) % count;
        let (x0, y0, u0, v0) = (screen[i][0], screen[i][1], uv_xy[i][0], uv_xy[i][1]);
        let (x1, y1, u1, v1) = (screen[j][0], screen[j][1], uv_xy[j][0], uv_xy[j][1]);
        let (sx, sy, su, sv, ex, ey, eu, ev) = if y0 <= y1 {
            (x0, y0, u0, v0, x1, y1, u1, v1)
        } else {
            (x1, y1, u1, v1, x0, y0, u0, v0)
        };
        let dy = ey - sy;
        if dy == 0 {
            // Exact native `0x471C84..0x471D1D`: horizontal edges register both endpoints on row `sy`.
            if (0..height as i32).contains(&sy) {
                let yi = sy as usize;
                for (px, pu, pv) in [(sx, su, sv), (ex, eu, ev)] {
                    let ui = pu << 16;
                    let vi = pv << 16;
                    if px < x_left[yi] {
                        x_left[yi] = px;
                        u_left[yi] = ui;
                        v_left[yi] = vi;
                    }
                    if px > x_right[yi] {
                        x_right[yi] = px;
                        u_right[yi] = ui;
                        v_right[yi] = vi;
                    }
                }
            }
            continue;
        }
        // Native `0x471C50` steps edges in 16.16 fixed point for `y in sy..ey`.
        let dx_step = ((i64::from(ex - sx)) << 16) / i64::from(dy);
        let du_step = ((i64::from(eu - su)) << 16) / i64::from(dy);
        // Native `0x471D9E..0x471DC5`: snap vertical edge `dv_step` to 1.0 when `du_step == 0`
        // and `|dy - (ev - sv)| <= 1`.
        let dv_step = if du_step == 0 && (dy - (ev - sv)).abs() <= 1 {
            0x1_0000i64
        } else {
            ((i64::from(ev - sv)) << 16) / i64::from(dy)
        };

        let y_start = sy.max(0);
        let y_end = ey.min(height as i32);
        if y_start >= y_end {
            continue;
        }
        let skip = i64::from(y_start - sy);
        let mut cur_x = (i64::from(sx) << 16) + dx_step * skip;
        let mut cur_u = (i64::from(su) << 16) + du_step * skip;
        let mut cur_v = (i64::from(sv) << 16) + dv_step * skip;

        for y in y_start..y_end {
            let yi = y as usize;
            let xi = (cur_x >> 16) as i32;
            let ui = cur_u as i32;
            let vi = cur_v as i32;
            if xi < x_left[yi] {
                x_left[yi] = xi;
                u_left[yi] = ui;
                v_left[yi] = vi;
            }
            if xi > x_right[yi] {
                x_right[yi] = xi;
                u_right[yi] = ui;
                v_right[yi] = vi;
            }
            cur_x += dx_step;
            cur_u += du_step;
            cur_v += dv_step;
        }
    }

    let mut min_y = height;
    let mut max_y = 0usize;
    for y in 0..height {
        if x_left[y] < x_right[y] {
            min_y = min_y.min(y);
            max_y = max_y.max(y + 1);
        }
    }
    if min_y >= max_y {
        return SpanTable::default();
    }

    let mut rows = Vec::with_capacity(max_y - min_y);
    for y in min_y..max_y {
        let xl = x_left[y];
        let xr = x_right[y];
        if xl >= xr {
            rows.push(ScanSpan::EMPTY);
            continue;
        }
        let span_w = xr - xl;
        let ul = u_left[y];
        let ur = u_right[y];
        let vl = v_left[y];
        let vr = v_right[y];
        let du_diff = i64::from(ur) - i64::from(ul);
        let dv_diff = i64::from(vr) - i64::from(vl);
        // Native `0x471BC3` snaps unit horizontal step for 1:1 unrotated spans.
        let du_int = (du_diff >> 16) as i32;
        let du_dx = if (span_w == tex_width || span_w == tex_width - 1)
            && (du_int == tex_width || du_int == tex_width - 1)
        {
            0x1_0000
        } else {
            (du_diff / i64::from(span_w)) as i32
        };
        let dv_dx = (dv_diff / i64::from(span_w)) as i32;
        rows.push(ScanSpan {
            x_left: xl.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            x_right: xr.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16,
            u0: ul,
            v0: vl,
            du_dx,
            dv_dx,
        });
    }
    SpanTable {
        min_y: min_y as u16,
        rows,
    }
}

/// Apply per-texel-row horizontal wave offsets (`0x425ADA`) to a `SpanTable` in place.
///
/// Native `0x425ADA` indexes the wave phase table (length `surface_height`) by `span.v0 >> 16`,
/// keeping wave frequency anchored to texture space even when the sprite is clipped or zoomed.
pub fn apply_wave_offsets(table: &mut SpanTable, tex_row_offsets: &[i16]) {
    if tex_row_offsets.is_empty() {
        return;
    }
    let max_idx = tex_row_offsets.len() - 1;
    for span in &mut table.rows {
        if span.is_empty() {
            continue;
        }
        let tex_y = (span.v0 >> 16).clamp(0, max_idx as i32) as usize;
        let shift = i32::from(tex_row_offsets[tex_y]);
        span.x_left =
            (i32::from(span.x_left) + shift).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        span.x_right = (i32::from(span.x_right) + shift)
            .clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    }
}

/// Precomputed spherical `Lens` displacement & bilinear weight table (`0x428330`).
///
/// Stored as 8 little-endian bytes per texel (two `u32` words) so both CPU and GPU shaders
/// read identical data via `SurfacePool`:
/// - `word0`: `(off_x as i16 as u16) | ((off_y as i16 as u16) << 16)`
/// - `word1`: `wx0 | (wx1 << 8) | (wy0 << 16) | (wy1 << 24)` (`0xFFFF_FFFF` = outside circle pass-through).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LensMap {
    pub width: u32,
    pub height: u32,
    /// Packed 8 bytes (`[word0, word1]` LE) per lens texel.
    pub bytes: Vec<u8>,
    /// Persistent cache key for GPU `SurfacePool` upload.
    pub key: SurfaceKey,
}

impl LensMap {
    /// Precompute a square `size × size` spherical lens map matching `0x428330` verbatim.
    ///
    /// `curvature` is `$SYSTEM_effect_lens_curvature / 1000.0` (default `1.0`).
    /// `distance` is `$SYSTEM_effect_lens_distance` (default `1.0`).
    pub fn build(size: u32, curvature: f64, distance: f64) -> Self {
        let n = size as usize;
        let r = f64::from(size >> 1);
        let r2 = r * r;
        let d_dist = distance * r;
        // Clamp `c * r >= r` so `R^2 - r^2 >= 0` never produces NaN even if a script passes < 1000.
        let curv_r = (curvature * r).max(r);
        let r_curv2 = curv_r * curv_r;
        let sqrt_edge = (r_curv2 - r2).max(0.0).sqrt();

        // Pass 1: find maximum unnormalized displacement on X and Y inside the circle (`0x4286C5`).
        let mut max_x = 0.0f64;
        let mut max_y = 0.0f64;
        for j in 0..n {
            let dy = (j as f64) - r;
            let dy2 = dy * dy;
            for i in 0..n {
                let dx = (i as f64) - r;
                let dist2 = dx * dx + dy2;
                if dist2 < r2 {
                    let z = (r_curv2 - dist2).max(0.0).sqrt() - sqrt_edge;
                    let denom = d_dist + z;
                    if denom.abs() > 1e-12 {
                        let k = z / denom;
                        max_y = max_y.max((dy * k).abs());
                        max_x = max_x.max((dx * k).abs());
                    }
                }
            }
        }

        let scale_x = 128.0 / (max_x + 1.0);
        let scale_y = 128.0 / (max_y + 1.0);

        // Pass 2: fill displacement offsets and 8-bit bilinear weights (`0x4287D7..0x428A31`).
        let mut bytes = vec![0u8; n * n * 8];
        for j in 0..n {
            let dy = (j as f64) - r;
            let dy2 = dy * dy;
            for i in 0..n {
                let off = (j * n + i) * 8;
                let dx = (i as f64) - r;
                let dist2 = dx * dx + dy2;
                if dist2 >= r2 {
                    bytes[off..off + 4].copy_from_slice(&0u32.to_le_bytes());
                    bytes[off + 4..off + 8].copy_from_slice(&u32::MAX.to_le_bytes());
                } else {
                    let z = (r_curv2 - dist2).max(0.0).sqrt() - sqrt_edge;
                    let denom = d_dist + z;
                    let k = if denom.abs() > 1e-12 { z / denom } else { 0.0 };

                    let fx = dx * k * scale_x;
                    let mut off_x = -(fx.floor() as i32);
                    let sx_check = (i as i32) + off_x;
                    if sx_check < 0 || sx_check >= size as i32 {
                        off_x = 0;
                    }
                    let ax = fx.abs();
                    let bx = f64::from(off_x).abs();
                    // Exact native `0x4288D6..0x4288DE`: truncates to `i32` then takes low byte
                    // (`mov dl, byte ptr [esp + 0x18]`), NOT clamped to 255 when `off_x` zeroed.
                    let wx0 = (((ax - bx).abs() * 255.0) as i32) as u8;
                    let wx1 = 255 - wx0;

                    let fy = dy * k * scale_y;
                    let mut off_y = -(fy.floor() as i32);
                    let sy_check = (j as i32) + off_y;
                    if sy_check < 0 || sy_check >= size as i32 {
                        off_y = 0;
                    }
                    let ay = fy.abs();
                    let by = f64::from(off_y).abs();
                    let wy0 = (((ay - by).abs() * 255.0) as i32) as u8;
                    let wy1 = 255 - wy0;

                    let ox = off_x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16 as u16;
                    let oy = off_y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16 as u16;
                    let w0 = u32::from(ox) | (u32::from(oy) << 16);
                    let w1 = u32::from(wx0)
                        | (u32::from(wx1) << 8)
                        | (u32::from(wy0) << 16)
                        | (u32::from(wy1) << 24);
                    bytes[off..off + 4].copy_from_slice(&w0.to_le_bytes());
                    bytes[off + 4..off + 8].copy_from_slice(&w1.to_le_bytes());
                }
            }
        }

        Self {
            width: size,
            height: size,
            bytes,
            key: SurfaceKey {
                id: SurfaceId::next(),
                revision: 1,
            },
        }
    }

    /// Decode entry `(lx, ly)`: returns `None` outside the lens circle, or `Some((off_x, off_y, [wx0, wx1, wy0, wy1]))`.
    #[inline]
    pub fn sample_entry(&self, lx: u32, ly: u32) -> Option<(i32, i32, [u32; 4])> {
        if lx >= self.width || ly >= self.height {
            return None;
        }
        let off = (ly as usize * self.width as usize + lx as usize) * 8;
        let w0 = u32::from_le_bytes(self.bytes[off..off + 4].try_into().unwrap());
        let w1 = u32::from_le_bytes(self.bytes[off + 4..off + 8].try_into().unwrap());
        if w1 == u32::MAX {
            return None;
        }
        let ox = i32::from(w0 as u16 as i16);
        let oy = i32::from((w0 >> 16) as u16 as i16);
        Some((
            ox,
            oy,
            [w1 & 0xFF, (w1 >> 8) & 0xFF, (w1 >> 16) & 0xFF, w1 >> 24],
        ))
    }
}
