//! 3D room cube math (`0x471410`, `0x4350F0`, `0x445030`) and CPU scalar rasterizer.
//!
//! Matches D3D9 row-vector conventions (`p_clip = p_world * View * Proj`), right-handed
//! `D3DXMatrixPerspectiveFovRH` (`0x4955A9`), D3DX quaternion multiplication order (`0x49597C`),
//! and the six 1000 × 1000 cube faces with half-texel UV insets (`[0.5/N, 1 - 0.5/N]`).

use crate::image::{ImageSurface, SurfaceKey};
use crate::render::{FRAME_BYTES, FRAME_CLEAR, FRAME_HEIGHT, FRAME_WIDTH};

/// One square BGRA face texture of a `CreateCube` room.
#[derive(Clone, Copy, Debug)]
pub struct CubeFace<'a> {
    pub pixels: &'a [u8],
    pub size: u32,
    pub stride: usize,
    pub key: Option<SurfaceKey>,
}

impl<'a> CubeFace<'a> {
    pub fn from_image(image: &'a ImageSurface) -> Self {
        debug_assert_eq!(image.width, image.height);
        Self {
            pixels: &image.pixels,
            size: image.width as u32,
            stride: image.stride,
            key: Some(image.surface_key()),
        }
    }
}

/// Complete immutable draw description for a 3D `CreateCube` room.
#[derive(Clone, Copy, Debug)]
pub struct CubeSpec<'a> {
    /// `[front, back, right, left, top, bottom]` matching `CreateCube` argument order.
    pub faces: [CubeFace<'a>; 6],
    pub pos: [i32; 3],
    pub rot_deg: [f64; 3],
    pub scale: [i32; 3],
    pub fov_deg: u32,
}

/// One vertex of a cube face triangle strip (`pos` in world space, `uv` in `[0, 1]`).
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct CubeVertex {
    pub pos: [f32; 3],
    pub uv: [f32; 2],
}

/// Half-extent of the native cube box (`0x43FA0000` = `500.0f32` in `0x4350F0`).
const CUBE_HALF: f32 = 500.0;

/// Exact native degree-to-radian constant from `0x47155B` / `0x471686`.
const DEG_TO_RAD: f64 = 0.01745329238474369;

/// Exact native 4:3 aspect ratio constant from `0x471692` (`800.0 / 600.0`).
const CUBE_ASPECT: f32 = 1.3333334;
const CUBE_ZNEAR: f32 = 0.1;
const CUBE_ZFAR: f32 = 2000.0;

/// Four triangle-strip vertices for each of the 6 cube faces (`0x4350F0:0x435673..0x435A8E`).
/// Order matches `CreateCube(name, prio, front, back, right, left, top, bottom)`.
pub fn cube_face_strips(face_size: u32) -> [[CubeVertex; 4]; 6] {
    let s = CUBE_HALF;
    let eps = (0.5f64 / f64::from(face_size.max(1))) as f32;
    let u0 = eps;
    let u1 = 1.0f32 - eps;
    let make = |p0: [f32; 3], p1: [f32; 3], p2: [f32; 3], p3: [f32; 3]| -> [CubeVertex; 4] {
        [
            CubeVertex {
                pos: p0,
                uv: [u0, u0],
            },
            CubeVertex {
                pos: p1,
                uv: [u0, u1],
            },
            CubeVertex {
                pos: p2,
                uv: [u1, u0],
            },
            CubeVertex {
                pos: p3,
                uv: [u1, u1],
            },
        ]
    };
    [
        // 0: Front (z = -500)
        make([-s, s, -s], [-s, -s, -s], [s, s, -s], [s, -s, -s]),
        // 1: Back (z = +500)
        make([s, s, s], [s, -s, s], [-s, s, s], [-s, -s, s]),
        // 2: Right (x = +500)
        make([s, s, -s], [s, -s, -s], [s, s, s], [s, -s, s]),
        // 3: Left (x = -500)
        make([-s, s, s], [-s, -s, s], [-s, s, -s], [-s, -s, -s]),
        // 4: Top (y = +500)
        make([-s, s, s], [-s, s, -s], [s, s, s], [s, s, -s]),
        // 5: Bottom (y = -500)
        make([-s, -s, -s], [-s, -s, s], [s, -s, -s], [s, -s, s]),
    ]
}

/// Row-major 4×4 matrix multiply `a * b` matching `D3DXMatrixMultiply` (`0x4946B6`).
fn mat4_mul(a: &[[f32; 4]; 4], b: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    let mut out = [[0.0f32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] =
                a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c] + a[r][3] * b[3][c];
        }
    }
    out
}

/// `D3DXQuaternionRotationAxis` (`0x495800`).
fn quat_axis_angle(axis: [f32; 3], rad: f32) -> [f32; 4] {
    let half = f64::from(rad) * 0.5;
    let s = half.sin() as f32;
    let c = half.cos() as f32;
    [axis[0] * s, axis[1] * s, axis[2] * s, c]
}

/// `D3DXQuaternionMultiply(q1, q2)` (`0x49597C`): computes Hamilton product `q2 ⊗ q1`.
fn d3dx_quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x = b[3] * a[0] + b[0] * a[3] + b[1] * a[2] - b[2] * a[1];
    let y = b[3] * a[1] - b[0] * a[2] + b[1] * a[3] + b[2] * a[0];
    let z = b[3] * a[2] + b[0] * a[1] - b[1] * a[0] + b[2] * a[3];
    let w = b[3] * a[3] - b[0] * a[0] - b[1] * a[1] - b[2] * a[2];
    [x, y, z, w]
}

/// `D3DXMatrixRotationQuaternion` (`0x49537B`, row-vector convention).
fn mat4_from_quat(q: [f32; 4]) -> [[f32; 4]; 4] {
    let x2 = q[0] * 2.0;
    let y2 = q[1] * 2.0;
    let z2 = q[2] * 2.0;
    let wx = x2 * q[3];
    let wy = y2 * q[3];
    let wz = z2 * q[3];
    let xx = x2 * q[0];
    let xy = y2 * q[0];
    let xz = z2 * q[0];
    let yy = y2 * q[1];
    let yz = z2 * q[1];
    let zz = z2 * q[2];
    [
        [1.0 - yy - zz, xy + wz, xz - wy, 0.0],
        [xy - wz, 1.0 - xx - zz, yz + wx, 0.0],
        [xz + wy, yz - wx, 1.0 - xx - yy, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// General 4×4 matrix inverse matching `D3DXMatrixInverse` (`0x494BBC`).
fn mat4_inverse(m: &[[f32; 4]; 4]) -> [[f32; 4]; 4] {
    // Gauss-Jordan elimination in f64 for accuracy and zero singularity issues.
    let mut a = [[0.0f64; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = f64::from(m[r][c]);
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            let v = row[col].abs();
            if v > best {
                best = v;
                pivot = r;
            }
        }
        if best < 1e-12 {
            return [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ];
        }
        if pivot != col {
            a.swap(pivot, col);
        }
        let inv = 1.0 / a[col][col];
        for cell in &mut a[col] {
            *cell *= inv;
        }
        for r in 0..4 {
            if r != col {
                let factor = a[r][col];
                if factor != 0.0 {
                    let pivot_row = a[col];
                    for c in 0..8 {
                        a[r][c] -= factor * pivot_row[c];
                    }
                }
            }
        }
    }
    let mut out = [[0.0f32; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = a[r][4 + c] as f32;
        }
    }
    out
}

/// Build the exact native D3D9 row-major `View * Proj` matrix (`0x471410` + `0x4955A9`).
///
/// For any world point `p = [x, y, z, 1]`, clip-space coordinates are `p_clip = p * vp`
/// where D3D9 NDC is `x_ndc = x/w in [-1, 1]`, `y_ndc = y/w in [-1, 1]` (+Y up), `z_ndc = z/w in [0, 1]`.
pub fn cube_view_proj(
    pos: [i32; 3],
    rot_deg: [f64; 3],
    scale: [i32; 3],
    fov_deg: u32,
) -> [[f32; 4]; 4] {
    let sx = (f64::from(scale[0]) / 1000.0) as f32;
    let sy = (f64::from(scale[1]) / 1000.0) as f32;
    let sz = (f64::from(scale[2]) / 1000.0) as f32;
    let s_mat = [
        [sx, 0.0, 0.0, 0.0],
        [0.0, sy, 0.0, 0.0],
        [0.0, 0.0, sz, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let t_mat = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [pos[0] as f32, pos[1] as f32, pos[2] as f32, 1.0],
    ];
    // 0x4714AA: M = Scale * I; 0x4714DD: M = Trans * M
    let mut m = mat4_mul(&t_mat, &s_mat);

    // 0x471546..0x471610: q = ((I * qx) * qy) * qz
    let rx = (rot_deg[0] * DEG_TO_RAD) as f32;
    let ry = (rot_deg[1] * DEG_TO_RAD) as f32;
    let rz = (rot_deg[2] * DEG_TO_RAD) as f32;
    let mut q = [0.0f32, 0.0, 0.0, 1.0];
    q = d3dx_quat_mul(q, quat_axis_angle([1.0, 0.0, 0.0], rx));
    q = d3dx_quat_mul(q, quat_axis_angle([0.0, 1.0, 0.0], ry));
    q = d3dx_quat_mul(q, quat_axis_angle([0.0, 0.0, 1.0], rz));
    let r_mat = mat4_from_quat(q);
    // 0x471627: M = R * M; 0x471644: View = Inverse(M)
    m = mat4_mul(&r_mat, &m);
    let view = mat4_inverse(&m);

    // 0x471686..0x471692: D3DXMatrixPerspectiveFovRH(fov, 1.3333334, 0.1, 2000.0)
    let fov_clamped = fov_deg.clamp(1, 179);
    let half_fov = (f64::from(fov_clamped) * DEG_TO_RAD) as f32 * 0.5;
    let y_scale = (f64::from(half_fov).cos() / f64::from(half_fov).sin()) as f32;
    let x_scale = y_scale / CUBE_ASPECT;
    let q_z = CUBE_ZFAR / (CUBE_ZNEAR - CUBE_ZFAR);
    // D3D9 pixel centers sit at integer (x, y) while Vulkan/CPU rasterize at (x + 0.5, y + 0.5).
    // Shifting NDC by (+1/W, -1/H) (+0.5 px in screen X and +0.5 px in screen Y) aligns both
    // Vulkan and CPU sample centers exactly with native Direct3D 9.
    let half_px_x = 1.0 / FRAME_WIDTH as f32;
    let half_px_y = 1.0 / FRAME_HEIGHT as f32;
    let proj = [
        [x_scale, 0.0, 0.0, 0.0],
        [0.0, y_scale, 0.0, 0.0],
        [-half_px_x, half_px_y, q_z, -1.0],
        [0.0, 0.0, q_z * CUBE_ZNEAR, 0.0],
    ];

    mat4_mul(&view, &proj)
}

#[derive(Clone, Copy)]
struct ClipVert {
    clip: [f32; 4],
    uv: [f32; 2],
}

fn transform_vertex(v: CubeVertex, vp: &[[f32; 4]; 4]) -> ClipVert {
    let [x, y, z] = v.pos;
    let cx = x * vp[0][0] + y * vp[1][0] + z * vp[2][0] + vp[3][0];
    let cy = x * vp[0][1] + y * vp[1][1] + z * vp[2][1] + vp[3][1];
    let cz = x * vp[0][2] + y * vp[1][2] + z * vp[2][2] + vp[3][2];
    let cw = x * vp[0][3] + y * vp[1][3] + z * vp[2][3] + vp[3][3];
    ClipVert {
        clip: [cx, cy, cz, cw],
        uv: v.uv,
    }
}

/// Clip a convex polygon against one homogeneous half-space `eval(v) >= 0`.
fn clip_poly(poly: &[ClipVert], eval: impl Fn(&ClipVert) -> f32) -> Vec<ClipVert> {
    if poly.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(poly.len() + 2);
    let n = poly.len();
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        let da = eval(&a);
        let db = eval(&b);
        let a_in = da >= 0.0;
        let b_in = db >= 0.0;
        if a_in {
            out.push(a);
        }
        if a_in != b_in {
            let t = da / (da - db);
            out.push(ClipVert {
                clip: [
                    a.clip[0] + t * (b.clip[0] - a.clip[0]),
                    a.clip[1] + t * (b.clip[1] - a.clip[1]),
                    a.clip[2] + t * (b.clip[2] - a.clip[2]),
                    a.clip[3] + t * (b.clip[3] - a.clip[3]),
                ],
                uv: [
                    a.uv[0] + t * (b.uv[0] - a.uv[0]),
                    a.uv[1] + t * (b.uv[1] - a.uv[1]),
                ],
            });
        }
    }
    out
}

#[inline]
fn read_texel(face: &CubeFace<'_>, x: i32, y: i32) -> [f32; 4] {
    let max = (face.size as i32) - 1;
    let cx = x.clamp(0, max) as usize;
    let cy = y.clamp(0, max) as usize;
    let off = cy * face.stride + cx * 4;
    let p = &face.pixels[off..off + 4];
    [f32::from(p[0]), f32::from(p[1]), f32::from(p[2]), 255.0]
}

/// Hardware-matching bilinear sample (`VK_FILTER_LINEAR` / `D3DTEXF_LINEAR`, `CLAMP_TO_EDGE`).
#[inline]
fn sample_bilinear(face: &CubeFace<'_>, u: f32, v: f32) -> [u8; 4] {
    let size = face.size as f32;
    let tx = u * size - 0.5;
    let ty = v * size - 0.5;
    let x0 = tx.floor() as i32;
    let y0 = ty.floor() as i32;
    let fx = tx - x0 as f32;
    let fy = ty - y0 as f32;
    let p00 = read_texel(face, x0, y0);
    let p10 = read_texel(face, x0 + 1, y0);
    let p01 = read_texel(face, x0, y0 + 1);
    let p11 = read_texel(face, x0 + 1, y0 + 1);
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    let b = (p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11)
        .round()
        .clamp(0.0, 255.0) as u8;
    let r = (p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11)
        .round()
        .clamp(0.0, 255.0) as u8;
    [b, g, r, 255]
}

fn rasterize_quad(quad: [ClipVert; 4], face: &CubeFace<'_>, out: &mut [u8]) {
    // Clip the entire convex face quad against near/far/frustum planes once so internal
    // diagonal seams are mathematically identical across the fan triangles.
    let mut poly = quad.to_vec();
    poly = clip_poly(&poly, |v| v.clip[2]); // z >= 0 (near)
    poly = clip_poly(&poly, |v| v.clip[3] - v.clip[2]); // z <= w (far)
    poly = clip_poly(&poly, |v| v.clip[0] + v.clip[3]); // x >= -w
    poly = clip_poly(&poly, |v| v.clip[3] - v.clip[0]); // x <= w
    poly = clip_poly(&poly, |v| v.clip[1] + v.clip[3]); // y >= -w
    poly = clip_poly(&poly, |v| v.clip[3] - v.clip[1]); // y <= w
    if poly.len() < 3 {
        return;
    }

    let w_f = FRAME_WIDTH as f32;
    let h_f = FRAME_HEIGHT as f32;
    let project = |v: ClipVert| -> ([f32; 2], f32, [f32; 2]) {
        let inv_w = 1.0 / v.clip[3];
        let sx = (v.clip[0] * inv_w * 0.5 + 0.5) * w_f;
        let sy = (0.5 - v.clip[1] * inv_w * 0.5) * h_f;
        ([sx, sy], inv_w, [v.uv[0] * inv_w, v.uv[1] * inv_w])
    };

    let (p0, iw0, uv0) = project(poly[0]);
    for idx in 1..poly.len() - 1 {
        let (p1, iw1, uv1) = project(poly[idx]);
        let (p2, iw2, uv2) = project(poly[idx + 1]);
        // Signed area in screen space (Y-down). D3D9 D3DCULL_CW keeps counter-clockwise
        // triangles where (p1 - p0) x (p2 - p0) < 0.
        let area = (p1[0] - p0[0]) * (p2[1] - p0[1]) - (p1[1] - p0[1]) * (p2[0] - p0[0]);
        if area >= 0.0 {
            continue;
        }
        let inv_area = 1.0 / area;

        let min_x = p0[0].min(p1[0]).min(p2[0]).floor().max(0.0) as i32;
        let max_x = p0[0].max(p1[0]).max(p2[0]).ceil().min(w_f - 1.0) as i32;
        let min_y = p0[1].min(p1[1]).min(p2[1]).floor().max(0.0) as i32;
        let max_y = p0[1].max(p1[1]).max(p2[1]).ceil().min(h_f - 1.0) as i32;

        // Tiny sub-thousandth-pixel tolerance prevents f32 rounding gaps along shared cube edges.
        let eps0 = 1e-4 * ((p2[0] - p1[0]).abs() + (p2[1] - p1[1]).abs());
        let eps1 = 1e-4 * ((p0[0] - p2[0]).abs() + (p0[1] - p2[1]).abs());
        let eps2 = 1e-4 * ((p1[0] - p0[0]).abs() + (p1[1] - p0[1]).abs());

        for y in min_y..=max_y {
            let py = y as f32 + 0.5;
            for x in min_x..=max_x {
                let px = x as f32 + 0.5;
                // Because area < 0, interior and boundary points have e0, e1, e2 <= 0.
                let e0 = (p2[0] - p1[0]) * (py - p1[1]) - (p2[1] - p1[1]) * (px - p1[0]);
                let e1 = (p0[0] - p2[0]) * (py - p2[1]) - (p0[1] - p2[1]) * (px - p2[0]);
                let e2 = (p1[0] - p0[0]) * (py - p0[1]) - (p1[1] - p0[1]) * (px - p0[0]);
                if e0 <= eps0 && e1 <= eps1 && e2 <= eps2 {
                    let b0 = (e0 * inv_area).clamp(0.0, 1.0);
                    let b1 = (e1 * inv_area).clamp(0.0, 1.0);
                    let b2 = (e2 * inv_area).clamp(0.0, 1.0);
                    let sum = b0 + b1 + b2;
                    let (b0, b1, b2) = if sum > 0.0 {
                        (b0 / sum, b1 / sum, b2 / sum)
                    } else {
                        (b0, b1, b2)
                    };
                    let inv_w = b0 * iw0 + b1 * iw1 + b2 * iw2;
                    let w = 1.0 / inv_w;
                    let u = (b0 * uv0[0] + b1 * uv1[0] + b2 * uv2[0]) * w;
                    let v = (b0 * uv0[1] + b1 * uv1[1] + b2 * uv2[1]) * w;
                    let off = (y as usize * FRAME_WIDTH as usize + x as usize) * 4;
                    out[off..off + 4].copy_from_slice(&sample_bilinear(face, u, v));
                }
            }
        }
    }
}

/// Render a 3D `CreateCube` into an `800 × 600` top-down BGRA buffer (`FRAME_BYTES`).
pub fn render_cube_cpu(cube: &CubeSpec<'_>, out: &mut [u8]) {
    debug_assert_eq!(out.len(), FRAME_BYTES);
    let clear = FRAME_CLEAR.to_le_bytes();
    for px in out.as_chunks_mut::<4>().0 {
        *px = clear;
    }
    let face_size = cube.faces[0].size;
    if face_size == 0 {
        return;
    }
    let vp = cube_view_proj(cube.pos, cube.rot_deg, cube.scale, cube.fov_deg);
    let strips = cube_face_strips(face_size);
    for (face_idx, strip) in strips.iter().enumerate() {
        let face = &cube.faces[face_idx];
        let tv = strip.map(|v| transform_vertex(v, &vp));
        // Quad perimeter in CCW order matching strip `(v0, v1, v2)` + `(v2, v1, v3)`.
        rasterize_quad([tv[0], tv[1], tv[3], tv[2]], face, out);
    }
}
