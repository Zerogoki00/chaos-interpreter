pub mod cube;
mod frame;
pub(crate) mod instance;
pub mod quad;
mod vulkan;
pub use crate::image::{SurfaceId, SurfaceKey};
pub use cube::{cube_face_strips, cube_view_proj, render_cube_cpu, CubeFace, CubeSpec, CubeVertex};
pub use frame::{
    compose_cpu, Layer, Mask, Rect, SpanSource, Surface, Transition, FRAME_BYTES, FRAME_CLEAR,
    FRAME_HEIGHT, FRAME_WIDTH,
};
pub use quad::{
    apply_wave_offsets, build_quad_spans, build_triangle_spans, native_rotation_matrix,
    CameraParams, LensMap, QuadCornersMode, QuadTransform, ScanSpan, SpanTable,
};
pub use vulkan::{UploadStats, Vulkan};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum BlendMode {
    Normal = 0x101,
    Add = 2,
    Subtract = 3,
}

/// One pixel of an unmasked, unsmoothed scanline. The original blitter
/// processes pairs together and uses a separate path for the odd tail.
#[derive(Clone, Copy, Debug)]
pub struct SpritePixel {
    pub mode: BlendMode,
    pub opacity: u8,
    pub has_alpha: bool,
    pub source: u32,
    pub neighbor: Option<u32>,
    pub destination: u32,
}

impl SpritePixel {
    pub fn blend(self) -> u32 {
        if self.opacity == 0 {
            return self.destination;
        }
        let alpha = self.source >> 24;
        let weight = if self.opacity == 255 {
            let opaque_pair = alpha == 255 && self.neighbor.is_some_and(|n| n >> 24 == 255);
            if !self.has_alpha || opaque_pair {
                256
            } else {
                alpha
            }
        } else if self.has_alpha {
            (alpha * u32::from(self.opacity)) >> 8
        } else {
            self.opacity.into()
        } as i32;
        let mut dest = self.destination.to_le_bytes();
        if self.mode != BlendMode::Normal
            && !self.has_alpha
            && self.neighbor.is_none()
            && self.opacity < 255
        {
            dest = [dest[0], 0, dest[1], 0];
        }
        let src = self.source.to_le_bytes();
        for (d, s) in dest.iter_mut().zip(src) {
            let old = i32::from(*d);
            let s = i32::from(s);
            let value = match self.mode {
                BlendMode::Normal => old + (((s - old) * weight) >> 8),
                BlendMode::Add => old + ((s * weight) >> 8),
                BlendMode::Subtract => old - ((s * weight) >> 8),
            };
            *d = value.clamp(0, 255) as u8;
        }
        u32::from_le_bytes(dest)
    }

    fn shader_record(self, result: u32) -> [u32; 8] {
        [
            self.mode as u32,
            self.opacity.into(),
            self.has_alpha.into(),
            self.source,
            self.neighbor.unwrap_or(0),
            self.neighbor.is_some().into(),
            self.destination,
            result,
        ]
    }
}
