//! Interactive scrollbar (`CreateScrollbar` / `SetScrollbar` / `ScrollbarValue`) and dialogue
//! backlog view (`CreateBacklog`, backlog rendering, and backlog voice replay) widgets.
//!
//! Mirrors native x86 constructors and handlers:
//! - `0x40A630` / `0x436020` / `0x411780`: `CreateScrollbar` + 3D Bresenham path generation.
//! - `0x40E990` / `0x442390`: `SetScrollbar` (backlog-bound or self-enabled).
//! - `0x43BAA0`: `ScrollbarValue(name)`.
//! - `0x4448B0`, `0x44F6E0`–`0x44FBB0`, `0x442B80`: scrollbar `Request` verbs, mouse drag/track
//!   click, wheel, and keyboard stepping.
//! - `0x40A510` / `0x435EC0` / `0x403890` / `0x402760`–`0x4030E0` / `0x404E60`: `CreateBacklog`,
//!   visible row slicing + CP932/outline rendering, voice icon replay, and scroll-past-bottom close.

use super::{
    decimal, Kind, Node, Object, ObjectId, Scene, SceneScope, TextureSource, UserFileReader,
};
use crate::backlog::Backlog;
use crate::font::{blit_glyph, FontStyle};
use crate::image::ImageSurface;
use crate::render::{FRAME_HEIGHT, FRAME_WIDTH};
use crate::sound::{find_asset, AudioBackend, Category, Playback, SoundId, SoundSource};
use anyhow::Result;
use std::ops::Deref;
use std::rc::Rc;

/// Scrollbar orientation parsed from `CreateScrollbar` argument 8 (`0x43620C`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollbarOrientation {
    /// `HORIZON` (`4097` in native).
    Horizontal,
    /// `VERTICAL` or any non-`HORIZON` spelling (`4098` in native).
    Vertical,
}

/// Interactive thumb slider created by `CreateScrollbar`.
pub struct Scrollbar {
    pub(crate) node: Node,
    pub source: TextureSource,
    pub(crate) source_path: Option<Vec<u8>>,
    pub surface: Rc<ImageSurface>,
    pub orientation: ScrollbarOrientation,
    pub x1: i32,
    pub y1: i32,
    pub x2: i32,
    pub y2: i32,
    pub(crate) points: Vec<(i32, i32)>,
    pub position: usize,
    pub enabled: bool,
    pub bound_backlog: Option<ObjectId>,
}

impl Deref for Scrollbar {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

impl Scrollbar {
    pub fn extent(&self) -> usize {
        self.points.len().saturating_sub(1)
    }

    /// Normalized `[0.0, 1.0]` position returned by `ScrollbarValue` (`0x43BAA0`).
    pub fn value(&self) -> f64 {
        let extent = self.extent();
        if extent == 0 {
            0.0
        } else {
            (self.position.min(extent) as f64) / (extent as f64)
        }
    }

    pub(crate) fn set_position(&mut self, pos: usize) {
        let clamped = pos.min(self.extent());
        self.position = clamped;
        if let Some(&(px, py)) = self.points.get(clamped) {
            self.node.x = px;
            self.node.y = py;
            self.node.invalidate_spans();
        }
    }

    pub(crate) fn min_x(&self) -> i32 {
        self.x1.min(self.x2)
    }

    pub(crate) fn max_x(&self) -> i32 {
        self.x1.max(self.x2)
    }

    pub(crate) fn min_y(&self) -> i32 {
        self.y1.min(self.y2)
    }

    pub(crate) fn max_y(&self) -> i32 {
        self.y1.max(self.y2)
    }

    pub(crate) fn thumb_center(&self) -> (i32, i32) {
        (
            self.node.x.saturating_add(self.surface.width / 2),
            self.node.y.saturating_add(self.surface.height / 2),
        )
    }
}

/// Layout parameters snapshotted from `$SYSTEM_backlog_*` by `CreateBacklog` (`0x40A510`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BacklogLayout {
    pub row_max: i32,
    pub voice_icon_x: i32,
    pub position_x: i32,
    pub position_y: i32,
    pub row_interval: i32,
    pub character_width: i32,
}

impl Default for BacklogLayout {
    fn default() -> Self {
        Self {
            row_max: 17,
            voice_icon_x: 82,
            position_x: 120,
            position_y: 100,
            row_interval: 24,
            character_width: 19,
        }
    }
}

/// Interactive voice replay button placed on one visible backlog row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BacklogVoiceButton {
    pub row_idx: usize,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub voice_path: Vec<u8>,
}

impl BacklogVoiceButton {
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x
            && py >= self.y
            && px < self.x.saturating_add(self.width)
            && py < self.y.saturating_add(self.height)
    }
}

/// Rendered dialogue backlog view created by `CreateBacklog` (`0x40A510` -> `0x435EC0`).
pub struct BacklogView {
    pub(crate) node: Node,
    pub layout: BacklogLayout,
    pub font_style: FontStyle,
    pub surface: ImageSurface,
    pub visible_voices: Vec<BacklogVoiceButton>,
    pub visible_row_count: usize,
    pub hovered_row: Option<usize>,
    pub pressed_row: Option<usize>,
    pub(crate) replay_sound_id: Option<SoundId>,
    pub(crate) replay_suspended: bool,
}

impl Deref for BacklogView {
    type Target = Node;
    fn deref(&self) -> &Self::Target {
        &self.node
    }
}

impl BacklogView {
    pub fn replay_sound_id(&self) -> Option<SoundId> {
        self.replay_sound_id
    }
}

/// Discrete scrollbar step operation shared by `Request`, keyboard, wheel, and track clicks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollbarStep {
    Increment,
    Decrement,
    Next,
    Prev,
    Home,
    End,
}

/// Result returned by scene UI widget interactions so `Vm` can synchronize `select` and `$SYSTEM_*`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiInteraction {
    /// Scrollbar whose value changed: `(manager, scrollbar_name)` to wake `select`.
    pub woke_scrollbar: Option<(u64, Vec<u8>)>,
    /// True when scrolling past the newest backlog row triggered native `sub_404E60` close.
    pub close_backlog: bool,
    /// Optional cursor warp position (e.g. stepping an unbound scrollbar with arrow keys).
    pub warp_cursor: Option<(i32, i32)>,
    /// True when a UI widget (scrollbar or backlog voice icon) consumed the input event.
    pub consumed: bool,
}

/// Exact port of native 3D Bresenham path generator `0x411780(x1, y1, 0, x2, y2, 0)`.
///
/// Emits `max(|x2 - x1|, |y2 - y1|)` points starting at `(x1, y1)` and stopping one step before
/// `(x2, y2)`. Degenerate zero-length paths yield `vec![(x1, y1)]` so indexing is always valid.
pub(crate) fn bresenham_points(x1: i32, y1: i32, x2: i32, y2: i32) -> Vec<(i32, i32)> {
    let step_x = if x1 < x2 { 1 } else { -1 };
    let step_y = if y1 < y2 { 1 } else { -1 };
    let abs_dx = x1.abs_diff(x2) as i64;
    let abs_dy = y1.abs_diff(y2) as i64;
    let count = abs_dx.max(abs_dy).min(16_000) as usize;
    if count == 0 {
        return vec![(x1, y1)];
    }
    let mut out = Vec::with_capacity(count);
    if abs_dy <= abs_dx {
        let mut x = x1;
        let mut y = y1;
        let mut err = -abs_dx;
        while x != x2 && out.len() < 16_000 {
            out.push((x, y));
            err += 2 * abs_dy;
            x += step_x;
            if err >= 0 {
                y += step_y;
                err -= 2 * abs_dx;
            }
        }
    } else {
        let mut x = x1;
        let mut y = y1;
        let mut err = -abs_dy;
        while y != y2 && out.len() < 16_000 {
            out.push((x, y));
            err += 2 * abs_dx;
            y += step_y;
            if err >= 0 {
                x += step_x;
                err -= 2 * abs_dy;
            }
        }
    }
    if out.is_empty() {
        out.push((x1, y1));
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedBacklogRow {
    voice_path: Option<Vec<u8>>,
    chars: Vec<u16>,
}

const BACKLOG_CHECKPOINT_STRIDE: usize = 256;

/// Lightweight checkpointed row index over `Backlog::code_units` (`0x403890`) avoiding
/// full-buffer per-row heap allocations when only the visible window (`<= row_max` rows) is drawn.
struct BacklogRowIndex {
    total_rows: usize,
    /// `checkpoints[k]` is the index in `code_units` where logical row
    /// `k * BACKLOG_CHECKPOINT_STRIDE` starts.
    checkpoints: Vec<usize>,
}

fn index_backlog_rows(code_units: &[u16]) -> BacklogRowIndex {
    if code_units.is_empty() {
        return BacklogRowIndex {
            total_rows: 0,
            checkpoints: Vec::new(),
        };
    }
    let mut checkpoints = Vec::with_capacity(code_units.len() / 4096 + 1);
    checkpoints.push(0);
    let mut rows = 0usize;
    let mut cur_has_content = false;
    let mut i = 0usize;
    while i < code_units.len() {
        let unit = code_units[i];
        if unit == 0x0010 {
            // Voice frame: `0x0010, [0x0011, class..., 0x0011], path..., 0x0010` (`0x403ad8`).
            i += 1;
            let mut has_path = false;
            while i < code_units.len() && code_units[i] != 0x0010 {
                if code_units[i] == 0x0011 {
                    i += 1;
                    while i < code_units.len() && code_units[i] != 0x0011 && code_units[i] != 0x0010
                    {
                        i += 1;
                    }
                    if i < code_units.len() && code_units[i] == 0x0011 {
                        i += 1;
                    }
                } else {
                    has_path = true;
                    i += 1;
                }
            }
            if i < code_units.len() && code_units[i] == 0x0010 {
                i += 1;
            }
            if has_path {
                cur_has_content = true;
            }
        } else if matches!(unit, 0x000A | 0x000D | 0x0009) {
            rows += 1;
            cur_has_content = false;
            i += 1;
            if rows.is_multiple_of(BACKLOG_CHECKPOINT_STRIDE) {
                checkpoints.push(i);
            }
        } else {
            cur_has_content = true;
            i += 1;
        }
    }
    if cur_has_content {
        rows += 1;
    }
    BacklogRowIndex {
        total_rows: rows,
        checkpoints,
    }
}

/// Extract only logical rows `[start..end)` from `code_units` using `index`'s checkpoints.
fn parse_backlog_row_range(
    code_units: &[u16],
    index: &BacklogRowIndex,
    start: usize,
    end: usize,
) -> Vec<ParsedBacklogRow> {
    let end = end.min(index.total_rows);
    if code_units.is_empty() || start >= end {
        return Vec::new();
    }
    let cp = start / BACKLOG_CHECKPOINT_STRIDE;
    let mut row_idx = cp * BACKLOG_CHECKPOINT_STRIDE;
    let mut i = index
        .checkpoints
        .get(cp)
        .copied()
        .unwrap_or(code_units.len());
    let mut rows = Vec::with_capacity(end - start);
    let mut cur = ParsedBacklogRow {
        voice_path: None,
        chars: Vec::new(),
    };
    let mut cur_has_content = false;
    while i < code_units.len() && row_idx < end {
        let in_window = row_idx >= start;
        let unit = code_units[i];
        if unit == 0x0010 {
            i += 1;
            let mut path = Vec::new();
            let mut has_path = false;
            while i < code_units.len() && code_units[i] != 0x0010 {
                if code_units[i] == 0x0011 {
                    i += 1;
                    while i < code_units.len() && code_units[i] != 0x0011 && code_units[i] != 0x0010
                    {
                        i += 1;
                    }
                    if i < code_units.len() && code_units[i] == 0x0011 {
                        i += 1;
                    }
                } else {
                    if in_window {
                        path.push((code_units[i] & 0xFF) as u8);
                    }
                    has_path = true;
                    i += 1;
                }
            }
            if i < code_units.len() && code_units[i] == 0x0010 {
                i += 1;
            }
            if has_path {
                cur_has_content = true;
                if in_window && !path.is_empty() {
                    cur.voice_path = Some(path);
                }
            }
        } else if matches!(unit, 0x000A | 0x000D | 0x0009) {
            if in_window {
                rows.push(cur);
                cur = ParsedBacklogRow {
                    voice_path: None,
                    chars: Vec::new(),
                };
            }
            cur_has_content = false;
            row_idx += 1;
            i += 1;
        } else {
            if in_window {
                cur.chars.push(unit);
            }
            cur_has_content = true;
            i += 1;
        }
    }
    if row_idx >= start && row_idx < end && cur_has_content {
        rows.push(cur);
    }
    rows
}

/// Blit `src` (with per-pixel alpha) onto `dst` at `(dst_x, dst_y)` using Porter-Duff source-over
/// blending (or direct copy onto transparent pixels).
fn blit_icon(dst: &mut ImageSurface, dst_x: i32, dst_y: i32, src: &ImageSurface) {
    let x0 = dst_x.max(0);
    let y0 = dst_y.max(0);
    let x1 = dst_x.saturating_add(src.width).min(dst.width);
    let y1 = dst_y.saturating_add(src.height).min(dst.height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    for y in y0..y1 {
        let sy = (y - dst_y) as usize;
        let dy = y as usize;
        let srow = sy * src.stride;
        let drow = dy * dst.stride;
        for x in x0..x1 {
            let sx = (x - dst_x) as usize;
            let dx = x as usize;
            let sp = srow + sx * 4;
            let dp = drow + dx * 4;
            let sa = if src.has_alpha {
                u32::from(src.pixels[sp + 3])
            } else {
                255
            };
            if sa == 0 {
                continue;
            }
            if sa == 255 || dst.pixels[dp + 3] == 0 {
                dst.pixels[dp] = src.pixels[sp];
                dst.pixels[dp + 1] = src.pixels[sp + 1];
                dst.pixels[dp + 2] = src.pixels[sp + 2];
                dst.pixels[dp + 3] = sa as u8;
            } else {
                let inv = 255 - sa;
                let da = u32::from(dst.pixels[dp + 3]);
                let out_a = (sa + (da * inv + 127) / 255).max(1);
                for ch in 0..3 {
                    let c = (u32::from(src.pixels[sp + ch]) * sa
                        + u32::from(dst.pixels[dp + ch]) * da * inv / 255)
                        / out_a;
                    dst.pixels[dp + ch] = c.min(255) as u8;
                }
                dst.pixels[dp + 3] = out_a.min(255) as u8;
            }
        }
    }
}

impl Scene {
    pub fn scrollbar(&self, target: &[u8]) -> Option<&Scrollbar> {
        self.objects.values().find_map(|obj| match obj {
            Object::Scrollbar(bar) if self.matches(&bar.node, target, None) => Some(bar.as_ref()),
            _ => None,
        })
    }

    pub fn backlog_view(&self, target: &[u8]) -> Option<&BacklogView> {
        self.objects.values().find_map(|obj| match obj {
            Object::Backlog(bv) if self.matches(&bv.node, target, None) => Some(bv.as_ref()),
            _ => None,
        })
    }

    pub fn has_backlog_view(&self) -> bool {
        self.objects
            .values()
            .any(|obj| matches!(obj, Object::Backlog(_)))
    }

    pub(crate) fn has_enabled_vertical_scrollbar(&self, managers: &[u64]) -> bool {
        self.objects.values().any(|obj| {
            matches!(
                obj,
                Object::Scrollbar(bar)
                    if managers.contains(&bar.node.manager)
                        && bar.enabled
                        && bar.orientation == ScrollbarOrientation::Vertical
                        && bar.node.opacity != 0
                        && !bar.node.erased
                        && self.choice_visible(&bar.node)
            )
        })
    }

    /// Stop and remove any active backlog voice replay streams (`ClearBacklog`, `0x4023C0`).
    pub(crate) fn stop_backlog_replays(&mut self, audio: &mut dyn AudioBackend) {
        for obj in self.objects.values_mut() {
            if let Object::Backlog(bv) = obj {
                if let Some(sid) = bv.replay_sound_id.take() {
                    audio.remove(sid);
                }
                bv.replay_suspended = false;
                bv.hovered_row = None;
                bv.pressed_row = None;
            }
        }
    }

    /// `CreateScrollbar(name, priority, x1, y1, x2, y2, value, orientation, image)` (`0x40A630` -> `0x436020`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_scrollbar(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority_tok: &[u8],
        x1_tok: &[u8],
        y1_tok: &[u8],
        x2_tok: &[u8],
        y2_tok: &[u8],
        value_tok: &[u8],
        orient_tok: &[u8],
        source: &[u8],
        user_reader: Option<UserFileReader<'_>>,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if name.is_empty() || source.is_empty() {
            return Ok(());
        }
        let Some(image) = self.mask_image_source(scope, source, user_reader)? else {
            return Ok(());
        };
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        let x1 = decimal(x1_tok);
        let y1 = decimal(y1_tok);
        let x2 = decimal(x2_tok);
        let y2 = decimal(y2_tok);
        let val = decimal(value_tok).clamp(0, 1000);
        let orientation = if orient_tok
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"HORIZON"))
        {
            ScrollbarOrientation::Horizontal
        } else {
            ScrollbarOrientation::Vertical
        };
        let points = bresenham_points(x1, y1, x2, y2);
        let extent = points.len().saturating_sub(1);
        let position = ((f64::from(val) / 1000.0) * (extent as f64)) as usize;
        let position = position.min(extent);
        let (px, py) = points[position];
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Scrollbar,
            decimal(priority_tok),
            px,
            py,
            audio,
            |node| {
                Object::Scrollbar(Box::new(Scrollbar {
                    node,
                    source: image.source,
                    source_path: image.source_path,
                    surface: image.surface,
                    orientation,
                    x1,
                    y1,
                    x2,
                    y2,
                    points,
                    position,
                    enabled: false,
                    bound_backlog: None,
                }))
            },
        );
        Ok(())
    }

    /// `SetScrollbar(scrollbar, target)` (`0x40E990` -> `0x442390`).
    pub(crate) fn set_scrollbar(
        &mut self,
        scope: SceneScope<'_>,
        bar_target: &[u8],
        obj_target: &[u8],
        backlog: &mut Backlog,
    ) {
        if bar_target.is_empty() || obj_target.is_empty() {
            return;
        }
        let Some(bar_id) = self
            .selected(scope.manager, bar_target)
            .into_iter()
            .find(|id| matches!(self.objects.get(id), Some(Object::Scrollbar(_))))
        else {
            return;
        };
        let Some(target_id) = self.selected(scope.manager, obj_target).into_iter().next() else {
            return;
        };
        match self.objects.get(&target_id) {
            Some(Object::Backlog(_)) => {
                if let Some(Object::Scrollbar(bar)) = self.objects.get_mut(&bar_id) {
                    bar.bound_backlog = Some(target_id);
                    bar.enabled = true;
                }
                self.sync_backlog_thumb(bar_id, target_id, backlog);
                self.sync_backlog_views(backlog);
            }
            Some(Object::Scrollbar(_)) if target_id == bar_id => {
                if let Some(Object::Scrollbar(bar)) = self.objects.get_mut(&bar_id) {
                    bar.bound_backlog = None;
                    bar.enabled = true;
                }
            }
            _ => {}
        }
    }

    /// `ScrollbarValue(target)` (`0x43BAA0`).
    pub fn scrollbar_value(&self, scope: SceneScope<'_>, target: &[u8]) -> f64 {
        let target = super::qualify(scope, target);
        if !target.starts_with(b"@") && !target.contains(&b'*') {
            return match self
                .id_at(scope.manager, &target)
                .and_then(|id| self.objects.get(&id))
            {
                Some(Object::Scrollbar(bar)) => bar.value(),
                _ => 0.0,
            };
        }
        self.objects
            .values()
            .find_map(|obj| match obj {
                Object::Scrollbar(bar) if self.matches(&bar.node, &target, Some(scope.manager)) => {
                    Some(bar.value())
                }
                _ => None,
            })
            .unwrap_or(0.0)
    }

    /// `CreateBacklog(name, priority)` (`0x40A510` -> `0x435EC0` -> `0x403F80`).
    pub(crate) fn create_backlog(
        &mut self,
        scope: SceneScope<'_>,
        name: &[u8],
        priority_tok: &[u8],
        mut layout: BacklogLayout,
        backlog: &mut Backlog,
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        if name.is_empty() {
            return Ok(());
        }
        // Native `0x403F80` (`0x404588`): reject creation if a backlog view is already active.
        if backlog.enabled() {
            return Ok(());
        }
        let Some((target_manager, canonical_name)) =
            self.resolve_creation_target(scope.manager, name)?
        else {
            return Ok(());
        };
        if !self.can_create(target_manager, &canonical_name) {
            return Ok(());
        }
        layout.row_max = layout.row_max.clamp(1, 17);
        let surface = ImageSurface::allocate(
            FRAME_WIDTH as i32,
            FRAME_HEIGHT as i32,
            i64::from(FRAME_WIDTH),
            true,
        )?;
        let font_style = self.active_font.clone();
        self.insert_object(
            target_manager,
            &canonical_name,
            Kind::Backlog,
            decimal(priority_tok),
            0,
            0,
            audio,
            |node| {
                Object::Backlog(Box::new(BacklogView {
                    node,
                    layout,
                    font_style,
                    surface,
                    visible_voices: Vec::new(),
                    visible_row_count: 0,
                    hovered_row: None,
                    pressed_row: None,
                    replay_sound_id: None,
                    replay_suspended: false,
                }))
            },
        );
        backlog.set_lines(0);
        backlog.set_enabled(true);
        backlog.dirty = true;
        self.sync_backlog_views(backlog);
        Ok(())
    }

    fn sync_backlog_thumb(&mut self, bar_id: ObjectId, bv_id: ObjectId, backlog: &Backlog) {
        let total_rows = index_backlog_rows(&backlog.code_units).total_rows as i32;
        self.sync_backlog_thumb_with_total(bar_id, bv_id, backlog, total_rows);
    }

    fn sync_backlog_thumb_with_total(
        &mut self,
        bar_id: ObjectId,
        bv_id: ObjectId,
        backlog: &Backlog,
        total_rows: i32,
    ) {
        let Some(Object::Backlog(bv)) = self.objects.get(&bv_id) else {
            return;
        };
        let row_max = bv.layout.row_max.max(1);
        let span = (total_rows - row_max).max(0);
        if let Some(Object::Scrollbar(bar)) = self.objects.get_mut(&bar_id) {
            let extent = bar.extent();
            let pos = if span == 0 || extent == 0 {
                0
            } else {
                let offset = (-backlog.lines()).clamp(0, span);
                (((offset as f64) * (extent as f64)) / (span as f64)) as usize
            };
            bar.set_position(pos);
        }
    }

    /// Re-render all active `BacklogView` surfaces from `backlog` (`0x403890`) and sync any
    /// backlog-bound scrollbar thumbs.
    pub(crate) fn sync_backlog_views(&mut self, backlog: &mut Backlog) {
        let has_views = self
            .objects
            .values()
            .any(|obj| matches!(obj, Object::Backlog(_)));
        if !has_views {
            return;
        }
        let index = index_backlog_rows(&backlog.code_units);
        self.sync_backlog_views_with_index(backlog, &index);
    }

    fn sync_backlog_views_with_index(&mut self, backlog: &mut Backlog, index: &BacklogRowIndex) {
        let ids: Vec<ObjectId> = self
            .objects
            .iter()
            .filter_map(|(&id, obj)| matches!(obj, Object::Backlog(_)).then_some(id))
            .collect();
        if ids.is_empty() {
            return;
        }
        let total = index.total_rows as i32;
        for id in ids {
            self.render_backlog_view(id, &backlog.code_units, index, total, backlog.lines());
        }
        let bound: Vec<(ObjectId, ObjectId)> = self
            .objects
            .iter()
            .filter_map(|(&bar_id, obj)| match obj {
                Object::Scrollbar(bar) => bar.bound_backlog.map(|bv_id| (bar_id, bv_id)),
                _ => None,
            })
            .collect();
        for (bar_id, bv_id) in bound {
            self.sync_backlog_thumb_with_total(bar_id, bv_id, backlog, total);
        }
        backlog.dirty = false;
    }

    fn render_backlog_view(
        &mut self,
        id: ObjectId,
        code_units: &[u16],
        index: &BacklogRowIndex,
        total: i32,
        lines: i32,
    ) {
        let font_engine = Rc::clone(&self.font_engine);
        let voice_icons = &self.voice_icon_frames;
        let Some(Object::Backlog(bv)) = self.objects.get_mut(&id) else {
            return;
        };
        bv.surface.pixels.fill(0);
        bv.visible_voices.clear();
        bv.visible_row_count = 0;

        let row_max = bv.layout.row_max.max(1);
        let min_lines = (row_max - total).min(0);
        let clamped_lines = lines.clamp(min_lines, 0);
        let end = (total + clamped_lines).clamp(row_max.min(total), total) as usize;
        let start = end.saturating_sub(row_max as usize);
        let visible = parse_backlog_row_range(code_units, index, start, end);
        bv.visible_row_count = visible.len();

        let mut engine = font_engine.borrow_mut();
        for (row_idx, row) in visible.iter().enumerate() {
            let row_y = bv
                .layout
                .position_y
                .saturating_add((row_idx as i32).saturating_mul(bv.layout.row_interval));
            if let Some(voice_path) = &row.voice_path {
                let frame_idx = if bv.pressed_row == Some(row_idx) {
                    2
                } else if bv.hovered_row == Some(row_idx) {
                    1
                } else {
                    0
                };
                if let Some(icon) = voice_icons.get(frame_idx).or_else(|| voice_icons.first()) {
                    blit_icon(&mut bv.surface, bv.layout.voice_icon_x, row_y, icon);
                    bv.visible_voices.push(BacklogVoiceButton {
                        row_idx,
                        x: bv.layout.voice_icon_x,
                        y: row_y,
                        width: icon.width,
                        height: icon.height,
                        voice_path: voice_path.clone(),
                    });
                } else {
                    // Headless fallback hitbox when icon PNGs are absent from a synthetic VFS.
                    bv.visible_voices.push(BacklogVoiceButton {
                        row_idx,
                        x: bv.layout.voice_icon_x,
                        y: row_y,
                        width: 24,
                        height: bv.layout.row_interval.max(16),
                        voice_path: voice_path.clone(),
                    });
                }
            }
            let mut x = bv.layout.position_x;
            for &code in &row.chars {
                if code != 0x0020 && code != 0x8140 {
                    let glyph = engine.rasterize(&bv.font_style, code);
                    blit_glyph(&mut bv.surface, x, row_y, &glyph);
                }
                x = x.saturating_add(bv.layout.character_width);
            }
        }
        bv.surface.mark_dirty();
        bv.node.invalidate_spans();
    }

    /// Execute one discrete step (`Increment`/`Decrement`/`Next`/`Prev`/`Home`/`End`) on a scrollbar.
    ///
    /// - `permanent_enable`: `true` for `Request` verbs (`0x4448B0`), permanently setting `bar.enabled`.
    /// - `temp_enable`: `true` for track clicks (`0x44FBB0`) and focused arrow keys (`0x442B80`),
    ///   allowing stepping when `bar.enabled` is `false` without permanently enabling it.
    /// - `warp_on_disabled`: `true` only for keyboard arrow stepping (`0x442B80` line `0x442e6e`),
    ///   warping the cursor to the moved thumb center when `!was_enabled`; `false` for mouse track
    ///   clicks (`0x44FBB0`) and `Request` verbs.
    pub(crate) fn step_scrollbar(
        &mut self,
        bar_id: ObjectId,
        step: ScrollbarStep,
        permanent_enable: bool,
        temp_enable: bool,
        warp_on_disabled: bool,
        backlog: &mut Backlog,
    ) -> UiInteraction {
        self.step_scrollbar_repeated(
            bar_id,
            step,
            1,
            permanent_enable,
            temp_enable,
            warp_on_disabled,
            backlog,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn step_scrollbar_repeated(
        &mut self,
        bar_id: ObjectId,
        step: ScrollbarStep,
        repeat: usize,
        permanent_enable: bool,
        temp_enable: bool,
        warp_on_disabled: bool,
        backlog: &mut Backlog,
    ) -> UiInteraction {
        let Some((manager, name, was_enabled, bound_backlog, extent, pos)) =
            self.objects.get_mut(&bar_id).and_then(|obj| match obj {
                Object::Scrollbar(bar) => {
                    if permanent_enable {
                        bar.enabled = true;
                    }
                    Some((
                        bar.node.manager,
                        bar.node.name.clone(),
                        bar.enabled,
                        bar.bound_backlog,
                        bar.extent(),
                        bar.position,
                    ))
                }
                _ => None,
            })
        else {
            return UiInteraction::default();
        };
        if !was_enabled && !temp_enable {
            return UiInteraction::default();
        }
        let repeat = repeat.max(1);

        if let Some(bv_id) = bound_backlog {
            if let Some(Object::Backlog(bv)) = self.objects.get(&bv_id) {
                let row_max = bv.layout.row_max.max(1);
                let index = index_backlog_rows(&backlog.code_units);
                let total_rows = index.total_rows as i32;
                let min_lines = (row_max - total_rows).min(0);
                let start_lines = backlog.lines();
                let mut cur = start_lines;
                let mut close_backlog = false;
                for _ in 0..repeat {
                    let next = match step {
                        ScrollbarStep::Increment => {
                            if cur >= 0 {
                                close_backlog = true;
                                break;
                            }
                            (cur + 1).min(0)
                        }
                        ScrollbarStep::Decrement => {
                            if cur <= min_lines {
                                break;
                            }
                            (cur - 1).max(min_lines)
                        }
                        ScrollbarStep::Next => {
                            if cur >= 0 {
                                close_backlog = true;
                                break;
                            }
                            (cur + row_max).min(0)
                        }
                        ScrollbarStep::Prev => {
                            if cur <= min_lines {
                                break;
                            }
                            (cur - row_max).max(min_lines)
                        }
                        ScrollbarStep::Home => min_lines,
                        ScrollbarStep::End => {
                            if cur >= 0 {
                                close_backlog = true;
                                break;
                            }
                            0
                        }
                    };
                    if next == cur {
                        break;
                    }
                    cur = next;
                }
                if close_backlog {
                    backlog.set_lines(cur);
                    if cur != start_lines {
                        backlog.dirty = true;
                        if let Some(Object::Backlog(bv)) = self.objects.get_mut(&bv_id) {
                            bv.hovered_row = None;
                            bv.pressed_row = None;
                        }
                    }
                    backlog.set_enabled(false);
                    return UiInteraction {
                        woke_scrollbar: None,
                        close_backlog: true,
                        warp_cursor: None,
                        consumed: true,
                    };
                }
                if cur != start_lines {
                    backlog.set_lines(cur);
                    backlog.dirty = true;
                    // Native `0x402760`/`0x4028C0`/`0x402A50`/`0x402C30`/`0x402E20`/`0x402F80`:
                    // clear stale per-row voice icon hover/press states whenever backlog scrolls.
                    if let Some(Object::Backlog(bv)) = self.objects.get_mut(&bv_id) {
                        bv.hovered_row = None;
                        bv.pressed_row = None;
                    }
                    self.sync_backlog_views_with_index(backlog, &index);
                    return UiInteraction {
                        woke_scrollbar: Some((manager, name)),
                        close_backlog: false,
                        warp_cursor: None,
                        consumed: true,
                    };
                }
                return UiInteraction {
                    consumed: true,
                    ..UiInteraction::default()
                };
            }
        }

        let page_delta = (extent as f64) * f64::from(0.05f32);
        let mut next_pos = pos;
        for _ in 0..repeat {
            let candidate = match step {
                ScrollbarStep::Increment => next_pos.saturating_add(1).min(extent),
                ScrollbarStep::Decrement => next_pos.saturating_sub(1),
                ScrollbarStep::Next => (((next_pos as f64) + page_delta) as usize).min(extent),
                ScrollbarStep::Prev => {
                    let raw = (next_pos as f64) - page_delta;
                    if raw <= 0.0 {
                        0
                    } else {
                        (raw as usize).min(extent)
                    }
                }
                ScrollbarStep::Home => 0,
                ScrollbarStep::End => extent,
            };
            if candidate == next_pos {
                break;
            }
            next_pos = candidate;
        }
        let mut warp_cursor = None;
        if next_pos != pos {
            if let Some(Object::Scrollbar(bar)) = self.objects.get_mut(&bar_id) {
                bar.set_position(next_pos);
                if warp_on_disabled && !was_enabled {
                    warp_cursor = Some(bar.thumb_center());
                }
            }
            return UiInteraction {
                woke_scrollbar: Some((manager, name)),
                close_backlog: false,
                warp_cursor,
                consumed: true,
            };
        }
        UiInteraction::default()
    }

    fn apply_scrollbar_drag(
        &mut self,
        bar_id: ObjectId,
        x: i32,
        y: i32,
        backlog: &mut Backlog,
    ) -> UiInteraction {
        let Some((
            manager,
            name,
            bound_backlog,
            orient,
            min_x,
            max_x,
            min_y,
            max_y,
            tw,
            th,
            extent,
        )) = self.objects.get(&bar_id).and_then(|obj| match obj {
            Object::Scrollbar(bar)
                if bar.node.opacity != 0 && !bar.node.erased && self.choice_visible(&bar.node) =>
            {
                Some((
                    bar.node.manager,
                    bar.node.name.clone(),
                    bar.bound_backlog,
                    bar.orientation,
                    bar.min_x(),
                    bar.max_x(),
                    bar.min_y(),
                    bar.max_y(),
                    bar.surface.width,
                    bar.surface.height,
                    bar.extent(),
                ))
            }
            _ => None,
        })
        else {
            self.dragging_scrollbar = None;
            return UiInteraction::default();
        };

        if let Some(bv_id) = bound_backlog {
            if let Some(Object::Backlog(bv)) = self.objects.get(&bv_id) {
                // Native `0x4030E0`: vertical backlog scrollbar has newest at bottom (`lines=0`)
                // and oldest at top (`lines=row_max - rows`).
                let row_max = bv.layout.row_max.max(1);
                let index = index_backlog_rows(&backlog.code_units);
                let total_rows = index.total_rows as i32;
                let min_lines = (row_max - total_rows).min(0);
                let new_lines = match orient {
                    ScrollbarOrientation::Horizontal => {
                        let span = (max_x - min_x).max(1);
                        if x <= min_x {
                            min_lines
                        } else if x >= max_x {
                            0
                        } else {
                            let t = f64::from(x - min_x) / f64::from(span);
                            ((1.0 - t) * f64::from(min_lines)) as i32
                        }
                    }
                    ScrollbarOrientation::Vertical => {
                        let end_y = max_y.saturating_add(th);
                        let span = (end_y - min_y).max(1);
                        if y <= min_y {
                            min_lines
                        } else if y >= end_y {
                            0
                        } else {
                            let t = f64::from(y - min_y) / f64::from(span);
                            ((1.0 - t) * f64::from(min_lines)) as i32
                        }
                    }
                }
                .clamp(min_lines, 0);
                if new_lines != backlog.lines() {
                    backlog.set_lines(new_lines);
                    backlog.dirty = true;
                    if let Some(Object::Backlog(bv)) = self.objects.get_mut(&bv_id) {
                        bv.hovered_row = None;
                        bv.pressed_row = None;
                    }
                }
                self.sync_backlog_views_with_index(backlog, &index);
                return UiInteraction {
                    woke_scrollbar: Some((manager, name)),
                    close_backlog: false,
                    warp_cursor: None,
                    consumed: true,
                };
            }
        }

        // Unbound scrollbar drag (`0x44FBB0`).
        let new_pos = match orient {
            ScrollbarOrientation::Horizontal => {
                let end_x = max_x.saturating_add(tw);
                let span = (end_x - min_x).max(1);
                if x <= min_x {
                    0
                } else if x >= end_x {
                    extent
                } else {
                    ((f64::from(x - min_x) / f64::from(span)) * (extent as f64)) as usize
                }
            }
            ScrollbarOrientation::Vertical => {
                let end_y = max_y.saturating_add(th);
                let span = (end_y - min_y).max(1);
                if y <= min_y {
                    0
                } else if y >= end_y {
                    extent
                } else {
                    ((f64::from(y - min_y) / f64::from(span)) * (extent as f64)) as usize
                }
            }
        }
        .min(extent);
        if let Some(Object::Scrollbar(bar)) = self.objects.get_mut(&bar_id) {
            bar.set_position(new_pos);
        }
        UiInteraction {
            woke_scrollbar: Some((manager, name)),
            close_backlog: false,
            warp_cursor: None,
            consumed: true,
        }
    }

    /// Update hovered voice replay icon across visible `BacklogView`s and re-render only on change.
    pub(crate) fn update_backlog_hover(
        &mut self,
        point: Option<(i32, i32)>,
        backlog: &mut Backlog,
    ) {
        let mut dirty = false;
        for obj in self.objects.values_mut() {
            let Object::Backlog(bv) = obj else {
                continue;
            };
            if bv.node.opacity == 0 || bv.node.erased {
                if bv.hovered_row.take().is_some() {
                    dirty = true;
                }
                continue;
            }
            let next = point.and_then(|(x, y)| {
                let lx = x.saturating_sub(bv.node.x);
                let ly = y.saturating_sub(bv.node.y);
                bv.visible_voices
                    .iter()
                    .find(|btn| btn.contains(lx, ly))
                    .map(|btn| btn.row_idx)
            });
            if bv.hovered_row != next {
                bv.hovered_row = next;
                dirty = true;
            }
        }
        if dirty {
            self.sync_backlog_views(backlog);
        }
    }

    /// Handle left mouse button press on backlog voice replay icons or scrollbars (`0x44FBB0`,
    /// `0x4030E0`, `0x403B60`).
    pub(crate) fn pointer_press_ui(
        &mut self,
        managers: &[u64],
        x: i32,
        y: i32,
        backlog: &mut Backlog,
        audio: &mut dyn AudioBackend,
    ) -> Result<UiInteraction> {
        // 1. Check visible backlog voice replay buttons (topmost priority/id first).
        let voice_hit = self
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Backlog(bv)
                    if bv.node.opacity != 0 && !bv.node.erased && self.choice_visible(&bv.node) =>
                {
                    let lx = x.saturating_sub(bv.node.x);
                    let ly = y.saturating_sub(bv.node.y);
                    bv.visible_voices
                        .iter()
                        .find(|btn| btn.contains(lx, ly))
                        .map(|btn| {
                            (
                                bv.node.priority,
                                bv.node.id,
                                btn.row_idx,
                                btn.voice_path.clone(),
                            )
                        })
                }
                _ => None,
            })
            .max_by_key(|(prio, id, _, _)| (*prio, *id));

        if let Some((_, bv_id, row_idx, voice_path)) = voice_hit {
            self.play_backlog_voice(bv_id, row_idx, &voice_path, audio)?;
            self.sync_backlog_views(backlog);
            return Ok(UiInteraction {
                consumed: true,
                ..UiInteraction::default()
            });
        }

        if managers.is_empty() {
            return Ok(UiInteraction::default());
        }

        // 2. Check visible scrollbar thumbs (topmost priority/id first).
        let thumb_hit = self
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Scrollbar(bar)
                    if managers.contains(&bar.node.manager)
                        && bar.node.opacity != 0
                        && !bar.node.erased
                        && self.choice_visible(&bar.node) =>
                {
                    if let Some(clip) = self.window_clip_of(&bar.node) {
                        if x < clip.x
                            || y < clip.y
                            || x >= clip.x.saturating_add(clip.width as i32)
                            || y >= clip.y.saturating_add(clip.height as i32)
                        {
                            return None;
                        }
                    }
                    let inside = x >= bar.node.x
                        && y >= bar.node.y
                        && x < bar.node.x.saturating_add(bar.surface.width)
                        && y < bar.node.y.saturating_add(bar.surface.height);
                    inside.then_some((bar.node.priority, bar.node.id))
                }
                _ => None,
            })
            .max_by_key(|&(prio, id)| (prio, id));

        if let Some((_, bar_id)) = thumb_hit {
            self.dragging_scrollbar = Some(bar_id);
            self.focus_in(managers, Some(bar_id), audio);
            return Ok(self.apply_scrollbar_drag(bar_id, x, y, backlog));
        }

        // 3. Check visible scrollbar tracks outside the thumb (page Prev / Next).
        let track_hit = self
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Scrollbar(bar)
                    if managers.contains(&bar.node.manager)
                        && bar.node.opacity != 0
                        && !bar.node.erased
                        && self.choice_visible(&bar.node) =>
                {
                    if let Some(clip) = self.window_clip_of(&bar.node) {
                        if x < clip.x
                            || y < clip.y
                            || x >= clip.x.saturating_add(clip.width as i32)
                            || y >= clip.y.saturating_add(clip.height as i32)
                        {
                            return None;
                        }
                    }
                    let tw = bar.surface.width;
                    let th = bar.surface.height;
                    let step = match bar.orientation {
                        ScrollbarOrientation::Horizontal => {
                            if y >= bar.node.y && y < bar.node.y.saturating_add(th) {
                                if x >= bar.min_x() && x < bar.node.x {
                                    Some(ScrollbarStep::Prev)
                                } else if x >= bar.node.x.saturating_add(tw)
                                    && x <= bar.max_x().saturating_add(tw)
                                {
                                    Some(ScrollbarStep::Next)
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        ScrollbarOrientation::Vertical => {
                            if x >= bar.node.x && x < bar.node.x.saturating_add(tw) {
                                if y >= bar.min_y() && y < bar.node.y {
                                    Some(ScrollbarStep::Prev)
                                } else if y >= bar.node.y.saturating_add(th)
                                    && y <= bar.max_y().saturating_add(th)
                                {
                                    Some(ScrollbarStep::Next)
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                    }?;
                    Some((bar.node.priority, bar.node.id, step))
                }
                _ => None,
            })
            .max_by_key(|&(prio, id, _)| (prio, id));

        if let Some((_, bar_id, step)) = track_hit {
            self.focus_in(managers, Some(bar_id), audio);
            let mut ui = self.step_scrollbar(bar_id, step, false, true, false, backlog);
            // Native `0x44FBB0` (`LABEL_26` at `0x44fd88`): if stepping the track moved the thumb
            // under the click coordinate, begin dragging immediately.
            if let Some(Object::Scrollbar(bar)) = self.objects.get(&bar_id) {
                let inside_thumb = x >= bar.node.x
                    && y >= bar.node.y
                    && x < bar.node.x.saturating_add(bar.surface.width)
                    && y < bar.node.y.saturating_add(bar.surface.height);
                if inside_thumb {
                    self.dragging_scrollbar = Some(bar_id);
                }
            }
            ui.consumed = true;
            return Ok(ui);
        }

        Ok(UiInteraction::default())
    }

    fn play_backlog_voice(
        &mut self,
        bv_id: ObjectId,
        row_idx: usize,
        voice_path: &[u8],
        audio: &mut dyn AudioBackend,
    ) -> Result<()> {
        let asset = match find_asset(&self.vfs, voice_path)? {
            Some(found) => Some(found),
            None if !self.config.voice_path.is_empty() => {
                let mut prefixed =
                    Vec::with_capacity(self.config.voice_path.len() + voice_path.len());
                prefixed.extend_from_slice(&self.config.voice_path);
                prefixed.extend_from_slice(voice_path);
                find_asset(&self.vfs, &prefixed)?
            }
            None => None,
        };
        let Some(Object::Backlog(bv)) = self.objects.get_mut(&bv_id) else {
            return Ok(());
        };
        bv.pressed_row = Some(row_idx);
        if let Some(prev) = bv.replay_sound_id.take() {
            audio.remove(prev);
        }
        bv.replay_suspended = false;
        let Some(asset) = asset else {
            return Ok(());
        };
        let sid = SoundId::next();
        audio.create(
            sid,
            &SoundSource {
                category: Category::Voice,
                asset: Some(asset),
            },
        )?;
        audio.set_volume(sid, 1000);
        audio.set_loop(sid, false);
        audio.set_playback(sid, Playback::Playing);
        bv.replay_sound_id = Some(sid);
        Ok(())
    }

    /// Continue an active scrollbar drag on pointer motion.
    pub(crate) fn pointer_drag_ui(
        &mut self,
        x: i32,
        y: i32,
        backlog: &mut Backlog,
    ) -> UiInteraction {
        let Some(bar_id) = self.dragging_scrollbar else {
            return UiInteraction::default();
        };
        self.apply_scrollbar_drag(bar_id, x, y, backlog)
    }

    /// End any active scrollbar drag and release pressed backlog voice icon highlights.
    pub(crate) fn pointer_release_ui(&mut self, backlog: &mut Backlog) {
        self.dragging_scrollbar = None;
        let mut dirty = false;
        for obj in self.objects.values_mut() {
            if let Object::Backlog(bv) = obj {
                if bv.pressed_row.take().is_some() {
                    dirty = true;
                }
            }
        }
        if dirty {
            self.sync_backlog_views(backlog);
        }
    }

    /// Dispatch mouse wheel or `PageUp`/`PageDown`/`Home`/`End` to enabled scrollbars (`0x442B80`).
    pub(crate) fn wheel_or_page_ui(
        &mut self,
        managers: &[u64],
        step: ScrollbarStep,
        vertical_only: bool,
        backlog: &mut Backlog,
    ) -> UiInteraction {
        self.wheel_or_page_ui_repeated(managers, step, 1, vertical_only, backlog)
    }

    /// Coalesced multi-tick scrollbar dispatch for mouse wheel events (`delta.unsigned_abs()`),
    /// preserving step-by-step scroll-past-bottom close semantics while rendering `BacklogView` once.
    pub(crate) fn wheel_or_page_ui_repeated(
        &mut self,
        managers: &[u64],
        step: ScrollbarStep,
        repeat: usize,
        vertical_only: bool,
        backlog: &mut Backlog,
    ) -> UiInteraction {
        if managers.is_empty() {
            return UiInteraction::default();
        }
        let ids: Vec<ObjectId> = self
            .objects
            .values()
            .filter_map(|obj| match obj {
                Object::Scrollbar(bar)
                    if managers.contains(&bar.node.manager)
                        && bar.enabled
                        && bar.node.opacity != 0
                        && !bar.node.erased
                        && self.choice_visible(&bar.node)
                        && (!vertical_only
                            || bar.orientation == ScrollbarOrientation::Vertical) =>
                {
                    Some(bar.node.id)
                }
                _ => None,
            })
            .collect();
        let mut merged = UiInteraction::default();
        for id in ids {
            let res = self.step_scrollbar_repeated(id, step, repeat, false, false, false, backlog);
            if res.close_backlog {
                merged.close_backlog = true;
            }
            if res.woke_scrollbar.is_some() {
                merged.woke_scrollbar = res.woke_scrollbar;
            }
            if res.consumed {
                merged.consumed = true;
            }
        }
        merged
    }

    /// Keyboard arrow/Tab routing with native `0x442B80` scrollbar support.
    pub(crate) fn navigate_ui(
        &mut self,
        managers: &[u64],
        direction: &[u8],
        backlog: &mut Backlog,
        audio: &mut dyn AudioBackend,
    ) -> UiInteraction {
        let dir_upper = direction.to_ascii_uppercase();
        // `TAB` (`0x442B80` code `261`) follows `RIGHT` focus links without stepping scrollbars.
        if dir_upper == b"TAB" {
            let warp = self.navigate_in(managers, b"RIGHT", audio);
            return UiInteraction {
                warp_cursor: warp,
                consumed: warp.is_some(),
                ..UiInteraction::default()
            };
        }

        // Check if the currently focused widget is a visible scrollbar whose orientation matches the arrow.
        if let Some(focused) = self.focused_target() {
            if let Some(Object::Scrollbar(bar)) = self.objects.get(&focused.id) {
                if managers.contains(&bar.node.manager)
                    && bar.node.opacity != 0
                    && !bar.node.erased
                    && self.choice_visible(&bar.node)
                {
                    let has_link = self.links.contains_key(&(focused.id, dir_upper.clone()));
                    let step = match (bar.orientation, dir_upper.as_slice()) {
                        (ScrollbarOrientation::Horizontal, b"LEFT") if bar.enabled || !has_link => {
                            Some(ScrollbarStep::Decrement)
                        }
                        (ScrollbarOrientation::Horizontal, b"RIGHT")
                            if bar.enabled || !has_link =>
                        {
                            Some(ScrollbarStep::Increment)
                        }
                        (ScrollbarOrientation::Vertical, b"UP") if bar.enabled || !has_link => {
                            Some(ScrollbarStep::Decrement)
                        }
                        (ScrollbarOrientation::Vertical, b"DOWN") if bar.enabled || !has_link => {
                            Some(ScrollbarStep::Increment)
                        }
                        _ => None,
                    };
                    if let Some(step) = step {
                        return self.step_scrollbar(focused.id, step, false, true, true, backlog);
                    }
                }
            }
        }

        // For `UP`/`DOWN`, if there is no focus link on the current target, route to any enabled
        // vertical scrollbar (e.g. `sys_backlog.nss` `BAR` and `extra_tips.nss` `tps_TITLE_BAR`).
        if matches!(dir_upper.as_slice(), b"UP" | b"DOWN") {
            let focused_has_link = self
                .focused_target()
                .filter(|&t| self.is_visible_target(managers, t))
                .is_some_and(|origin| {
                    self.interactive_hit_children(origin)
                        .into_iter()
                        .any(|n| self.links.contains_key(&(n.id, dir_upper.clone())))
                });
            if !focused_has_link {
                let step = if dir_upper == b"UP" {
                    ScrollbarStep::Decrement
                } else {
                    ScrollbarStep::Increment
                };
                let ui = self.wheel_or_page_ui(managers, step, true, backlog);
                if ui.consumed || ui.woke_scrollbar.is_some() || ui.close_backlog {
                    return ui;
                }
            }
        }

        // Fall back to standard `SetNextFocus` traversal.
        let warp = self.navigate_in(managers, &dir_upper, audio);
        UiInteraction {
            warp_cursor: warp,
            consumed: warp.is_some(),
            ..UiInteraction::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_parse_backlog_rows(code_units: &[u16]) -> Vec<ParsedBacklogRow> {
        if code_units.is_empty() {
            return Vec::new();
        }
        let mut rows = Vec::new();
        let mut cur = ParsedBacklogRow {
            voice_path: None,
            chars: Vec::new(),
        };
        let mut i = 0;
        while i < code_units.len() {
            let unit = code_units[i];
            if unit == 0x0010 {
                i += 1;
                let mut path = Vec::new();
                while i < code_units.len() && code_units[i] != 0x0010 {
                    if code_units[i] == 0x0011 {
                        i += 1;
                        while i < code_units.len()
                            && code_units[i] != 0x0011
                            && code_units[i] != 0x0010
                        {
                            i += 1;
                        }
                        if i < code_units.len() && code_units[i] == 0x0011 {
                            i += 1;
                        }
                    } else {
                        path.push((code_units[i] & 0xFF) as u8);
                        i += 1;
                    }
                }
                if i < code_units.len() && code_units[i] == 0x0010 {
                    i += 1;
                }
                if !path.is_empty() {
                    cur.voice_path = Some(path);
                }
            } else if matches!(unit, 0x000A | 0x000D | 0x0009) {
                rows.push(cur);
                cur = ParsedBacklogRow {
                    voice_path: None,
                    chars: Vec::new(),
                };
                i += 1;
            } else {
                cur.chars.push(unit);
                i += 1;
            }
        }
        if cur.voice_path.is_some() || !cur.chars.is_empty() {
            rows.push(cur);
        }
        rows
    }

    #[test]
    fn windowed_backlog_parser_matches_reference_across_checkpoints_and_edge_cases() {
        // 1. Empty buffer.
        let empty_idx = index_backlog_rows(&[]);
        assert_eq!(empty_idx.total_rows, 0);
        assert!(parse_backlog_row_range(&[], &empty_idx, 0, 17).is_empty());

        // 2. Large buffer spanning multiple 256-row checkpoints, empty rows, voice headers,
        //    empty voice headers, soft/hard wraps, and an unterminated trailing row.
        let mut units = Vec::new();
        for r in 0..600usize {
            match r % 7 {
                0 => {
                    // Voice with class + text + hard break.
                    units.extend_from_slice(&[0x0010, 0x0011, b't' as u16, b'k' as u16, 0x0011]);
                    units.extend(format!("v/{r:04}").bytes().map(u16::from));
                    units.push(0x0010);
                    units.extend(format!("row-{r}").bytes().map(u16::from));
                    units.push(0x000A);
                }
                1 => {
                    // Empty line.
                    units.push(0x000A);
                }
                2 => {
                    // Empty voice header followed by soft wrap 0x000D.
                    units.extend_from_slice(&[0x0010, 0x0011, b'c' as u16, 0x0011, 0x0010]);
                    units.extend_from_slice(&[0x82A0, 0x82A2, 0x000D]);
                }
                3 => {
                    // Two voice headers on the same row (second wins), soft wrap 0x0009.
                    units.extend_from_slice(&[0x0010, b'a' as u16, 0x0010]);
                    units.extend_from_slice(&[0x0010, b'b' as u16, 0x0010]);
                    units.push(b'x' as u16);
                    units.push(0x0009);
                }
                _ => {
                    units.extend(format!("line{r}").bytes().map(u16::from));
                    units.push(0x000A);
                }
            }
        }
        // Unterminated trailing row with voice + text.
        units.extend_from_slice(&[0x0010, b'z' as u16, 0x0010, b'!' as u16]);

        let expected = reference_parse_backlog_rows(&units);
        let idx = index_backlog_rows(&units);
        assert_eq!(idx.total_rows, expected.len());
        assert_eq!(idx.total_rows, 601);

        // Check windows crossing every 256-row checkpoint boundary, start, end, and empty/clamped ranges.
        for &(start, end) in &[
            (0, 17),
            (250, 267),
            (255, 256),
            (256, 273),
            (500, 520),
            (511, 513),
            (512, 529),
            (584, 601),
            (600, 601),
            (600, 620),
            (0, expected.len()),
        ] {
            let actual = parse_backlog_row_range(&units, &idx, start, end);
            let clamped_end = end.min(expected.len());
            assert_eq!(
                actual,
                expected[start..clamped_end],
                "window {start}..{end}"
            );
        }
        assert!(parse_backlog_row_range(&units, &idx, 10, 10).is_empty());
        assert!(parse_backlog_row_range(&units, &idx, 700, 720).is_empty());

        // 3. Exact multiple of BACKLOG_CHECKPOINT_STRIDE with trailing empty voice header only.
        let mut exact_256 = Vec::new();
        for _ in 0..BACKLOG_CHECKPOINT_STRIDE {
            exact_256.extend_from_slice(&[b'k' as u16, 0x000A]);
        }
        exact_256.extend_from_slice(&[0x0010, 0x0010]);
        let exp_256 = reference_parse_backlog_rows(&exact_256);
        let idx_256 = index_backlog_rows(&exact_256);
        assert_eq!(idx_256.total_rows, BACKLOG_CHECKPOINT_STRIDE);
        assert_eq!(exp_256.len(), BACKLOG_CHECKPOINT_STRIDE);
        assert_eq!(
            parse_backlog_row_range(&exact_256, &idx_256, 240, 256),
            exp_256[240..256]
        );
    }
}
