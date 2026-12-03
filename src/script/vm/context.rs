use super::chapter::Chapter;
use super::scheduler::Process;
use super::select::Selection;
use crate::scene::Scene;
use crate::script::FrameId;
use std::collections::HashMap;
use std::rc::Rc;

pub(crate) struct Activation {
    pub(crate) id: FrameId,
    pub(crate) pc: usize,
    pub(crate) chapter: Chapter,
    pub(crate) prefix: Option<Rc<[u8]>>,
    /// True when this activation created a named scene group on entry (`call_scene`, `call_cut`,
    /// `shift_scene`, `shift_cut`) and therefore deletes that group on return/shift (`0x463F81`).
    pub(crate) owns_group: bool,
    // The native frame has one saved while condition/end and one active select start/end.
    pub(crate) active_loop: Option<(usize, usize)>,
    /// Active `select { ... }` block and optional confirmed choice name (`None` on first pass or
    /// non-choice wakeups such as right-click / `$SYSTEM_*` changes).
    pub(crate) selecting: Option<(Selection, Option<Vec<u8>>)>,
}

impl Activation {
    pub(crate) fn new(id: FrameId, pc: usize, chapter: Chapter, prefix: Option<Rc<[u8]>>) -> Self {
        Self {
            id,
            pc,
            chapter,
            prefix,
            owns_group: false,
            active_loop: None,
            selecting: None,
        }
    }

    pub(crate) fn new_grouped(
        id: FrameId,
        pc: usize,
        chapter: Chapter,
        prefix: Option<Rc<[u8]>>,
    ) -> Self {
        Self {
            owns_group: true,
            ..Self::new(id, pc, chapter, prefix)
        }
    }
}

/// Per-execution-context runtime state matching native gameplay (`0x54B754`, display list `0`)
/// vs overlay (`0x558EE4`, display list `7`, mode `400`).
pub(crate) struct ExecutionContext {
    pub(crate) processes: Vec<Process>,
    pub(crate) locals: HashMap<(u64, FrameId), Vec<Vec<u8>>>,
    pub(crate) running: usize,
    pub(crate) next_process: usize,
    pub(crate) clock_ms: u64,
    pub(crate) pointer_position: Option<(i32, i32)>,
    /// Last logical cursor coordinates observed (retained for `CursorPosition` when pointer leaves).
    pub(crate) last_cursor: (i32, i32),
    pub(crate) scene: Option<Scene>,
    pub(crate) needs_present_process_sync: bool,
    pub(crate) is_overlay: bool,
}

impl ExecutionContext {
    pub(crate) fn new(
        entry: FrameId,
        body: usize,
        chapter: Chapter,
        scene: Option<Scene>,
        is_overlay: bool,
    ) -> Self {
        Self {
            processes: vec![Process::new(None, None, entry, body, chapter)],
            locals: HashMap::new(),
            running: 0,
            next_process: 0,
            clock_ms: 0,
            pointer_position: None,
            last_cursor: (0, 0),
            scene,
            needs_present_process_sync: true,
            is_overlay,
        }
    }
}
