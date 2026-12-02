use super::node::Node;
use super::texture::LoadedImage;
use crate::render::{CubeFace, CubeSpec};

/// 3D textured room cube created by `CreateCube` (`0x4095A0` → `0x4350F0`).
///
/// Face order matches native script operands: `[front, back, right, left, top, bottom]`.
pub struct Cube {
    pub(crate) node: Node,
    pub(crate) faces: [LoadedImage; 6],
    /// Camera vertical field of view in degrees (default `60`, modified by `SetFov`).
    pub fov_deg: u32,
    /// Native 3D scale in per-mille units (default `[1000, 1000, 1000]`).
    /// Note `Zoom` scales the cube's 800×600 2D output sprite and does not alter `scale`.
    pub scale: [i32; 3],
}

impl Cube {
    pub(crate) fn new(node: Node, faces: [LoadedImage; 6]) -> Self {
        Self {
            node,
            faces,
            fov_deg: 60,
            scale: [1000, 1000, 1000],
        }
    }

    pub fn face_size(&self) -> u32 {
        self.faces[0].surface.width.max(0) as u32
    }

    /// Build the renderer-facing [`CubeSpec`] using the node's current 3D position and rotation.
    pub(crate) fn spec(&self) -> CubeSpec<'_> {
        let faces = std::array::from_fn(|i| {
            let img = &self.faces[i].surface;
            CubeFace {
                pixels: &img.pixels,
                size: img.width as u32,
                stride: img.stride,
                key: Some(img.surface_key()),
            }
        });
        CubeSpec {
            faces,
            pos: [self.node.x, self.node.y, self.node.z],
            rot_deg: self.node.rotation,
            scale: self.scale,
            fov_deg: self.fov_deg,
        }
    }
}

impl std::ops::Deref for Cube {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

/// 3D scene camera created by `CreateCamera(name, x, y, z)` (`0x409E60` → `0x4364C0`).
///
/// Descendant sprites inherit this camera for 3D perspective projection (`0x470EB0`).
#[derive(Debug)]
pub struct Camera {
    pub(crate) node: Node,
    /// Original creation Z depth (`[cam + 0x10]` in `0x436636`), added to descendant sprite priorities.
    pub orig_z: i32,
}

impl Camera {
    pub(crate) fn new(node: Node) -> Self {
        let orig_z = node.z;
        Self { node, orig_z }
    }

    pub(crate) fn with_orig_z(node: Node, orig_z: i32) -> Self {
        Self { node, orig_z }
    }
}

impl std::ops::Deref for Camera {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}
