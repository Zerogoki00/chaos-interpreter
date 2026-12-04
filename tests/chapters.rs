use anyhow::{bail, Result};
use chaos_interpreter::script::vm::{Action, Value, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::vfs::Vfs;
use std::fs;
use std::sync::Arc;
use tempfile::tempdir;

#[test]
fn chapter_calls_preserve_source_ids_and_share_scene_and_variables() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("root.nss"),
        br#"
chapter main {
    CreateColor("shared", 1, 0, 0, 4, 1, RED);
    Request("shared", Lock);
    Mark();
    $route="child.nss->Entry";
    call_chapter "$route";
    Mark();
}
function Mark() { $log=($log*10)+1; }
"#,
    )?;
    fs::write(
        dir.path().join("child.nss"),
        br#"
#include "helpers.nss"
chapter Entry { Mark(); call_scene @->Visit; $left=1; }
scene Visit { CreateColor("tile", 2, 0, 0, 2, 1, BLUE); DrawDot(); return; $bad=1; }
"#,
    )?;
    fs::write(
        dir.path().join("helpers.nss"),
        br#"
function Mark() { $log=($log*10)+2; }
function DrawDot() { CreateColor("dot", 3, 0, 0, 1, 1, RED); }
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let root = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&root, vfs);
    let mut child = None;
    let mut scene_frame = None;
    let mut saw_helper = false;
    for _ in 0..50 {
        let Some(step) = vm.step()? else { break };
        match step.action {
            Action::CallChapter(id) => child = Some(id),
            Action::CallScene(id) => scene_frame = Some(id),
            Action::CreateColor(_) if vm.frame(step.frame).name == b"DrawDot" => {
                assert_eq!(vm.file(step.frame).path, b"helpers.nss");
                let scene = vm.scene().unwrap();
                assert!(scene.rectangle(b"Visit/tile").is_some());
                assert!(scene.rectangle(b"Visit/dot").is_some());
                assert!(scene.rectangle(b"shared").unwrap().locked);
                saw_helper = true;
            }
            Action::Assign(ref key, _) if key == b"$left" => {
                assert!(vm.scene().unwrap().rectangle(b"Visit/dot").is_none());
            }
            _ => {}
        }
    }
    assert!(vm.position().is_none() && saw_helper);
    let child = child.unwrap();
    assert_ne!(child, root.entry);
    assert_eq!(vm.file(child).path, b"child.nss");
    assert_eq!(vm.frame(child).name, b"Entry");
    assert_eq!(vm.frame(scene_frame.unwrap()).name, b"Visit");
    assert_eq!(vm.file(root.entry).path, b"root.nss");
    assert_eq!(vm.variables.get(b"$log"), Some(&Value::Number(121.0)));
    assert!(vm.variables.get(b"$bad").is_none());
    assert!(vm.scene().unwrap().rectangle(b"shared").unwrap().locked);
    Ok(())
}

#[test]
fn repeated_external_calls_reset_locals_and_keep_parent_workers_running() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("root.nss"),
        br#"
chapter main {
    CreateProcess("timer", 0, 0, 0, "Worker");
    SetAlias("timer", "outertimer"); Request("timer", Lock);
    call_chapter child.nss;
    call_chapter child.nss;
    call_chapter absent.nss;
    call_chapter child.nss->Absent;
    $done=1;
}
function Worker() {
    CreateColor("busy", 1, 0, 0, 1, 1, RED);
    Fade("busy", 2, 0, 0, true);
    $ticks+=1;
}
"#,
    )?;
    fs::write(
        dir.path().join("child.nss"),
        br#"
chapter main {
    call_chapter @->Nested;
    CreateProcess("timer", 0, 0, 0, "Worker"); Request("timer", Start);
    if($count==1) { Request("@outertimer", Start); }
    Wait(3);
    if($count==1) { $ticksInChild=$ticks; }
}
chapter Nested {
    if($count==0) { Sample("first"); } else { Sample(); }
    $count+=1;
}
function Sample("v") { Remember("v"); }
function Remember("$observed") { }
function Worker() {
    CreateColor("busy", 1, 0, 0, 1, 1, BLUE);
    Fade("busy", 20, 0, 0, true);
    $leaked=1;
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let root = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&root, vfs);
    for _ in 0..100 {
        if vm.step()?.is_some() {
            continue;
        }
        if let Some(t) = vm.next_deadline() {
            vm.advance_to(t)?;
        } else {
            break;
        }
    }
    assert!(vm.position().is_none());
    assert_eq!(vm.variables.get(b"$ticks"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$ticksInChild"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$count"), Some(&Value::Number(2.0)));
    assert_eq!(
        vm.variables.get(b"$observed"),
        Some(&Value::Text(Vec::new()))
    );
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert!(vm.variables.get(b"$leaked").is_none());
    Ok(())
}

#[test]
fn external_managers_share_display_order_and_aliases_but_own_their_roots() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("root.nss"),
        br#"
chapter main {
    CreateColor("tile", 3, 0, 0, 4, 1, RED); SetAlias("tile", "outer");
    CreateName("group"); SetAlias("group", "outergroup");
    CreateColor("group/item", 6, 8, 0, 4, 1, RED);
    call_chapter child.nss;
    $after=1;
}
"#,
    )?;
    fs::write(
        dir.path().join("child.nss"),
        br#"
chapter main {
    CreateColor("tile", 3, 2, 0, 4, 1, BLUE); SetAlias("tile", "inner");
    Request("tile", Lock);
    CreateName("group");
    CreateColor("group/item", 6, 12, 0, 4, 1, BLUE);
    Move("@outergroup/item", 0, 10, 0); Move("group/item", 0, 16, 0);
    CreateTexture("proof", 100, 0, 2, "SCREEN");
    $captured=1;
    call_chapter nested.nss;
    $returned=1;
    call_chapter @->Same;
    $same=1;
}
chapter Same { CreateColor("plain", 0, 0, 0, 1, 1, WHITE); }
"#,
    )?;
    fs::write(
        dir.path().join("nested.nss"),
        br#"
chapter main {
    CreateColor("tile", 3, 4, 0, 4, 1, WHITE);
    SetAlias("tile", "nested"); Request("tile", Lock);
    Delete("group");
    $deep=1;
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let root = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&root, vfs);
    let mut stages = Vec::new();
    while let Some(step) = vm.step()? {
        let Action::Assign(key, _) = step.action else {
            continue;
        };
        stages.push(key.clone());
        let scene = vm.scene().unwrap();
        // The unlocked caller stays visible throughout the call. An alias to
        // its parent resolves descendants only in that parent's object tree.
        assert!(!scene.rectangle(b"@outer").unwrap().locked);
        assert_eq!(scene.rectangle(b"@outergroup/item").unwrap().x, 10);
        match key.as_slice() {
            b"$captured" => {
                let pixels = &scene.texture(b"proof").unwrap().surface.pixels;
                for (x, bgra) in [
                    (0, [0, 0, 255, 255]),
                    (3, [255, 0, 0, 255]),
                    (10, [0, 0, 255, 255]),
                    (16, [255, 0, 0, 255]),
                ] {
                    assert_eq!(pixels[x * 4..x * 4 + 4], bgra, "SCREEN pixel {x}");
                }
            }
            b"$deep" => {
                assert!(scene.rectangle(b"@nested").unwrap().locked);
                assert!(scene.rectangle(b"@inner").unwrap().locked);
                assert_eq!(scene.rectangles().len(), 5);
            }
            b"$returned" => {
                assert!(scene.rectangle(b"@nested").is_none());
                assert!(scene.rectangle(b"@inner").unwrap().locked);
                assert_eq!(scene.rectangles().len(), 4);
            }
            b"$same" => {
                assert!(scene.rectangle(b"@inner").unwrap().locked);
                assert!(scene.texture(b"proof").is_none());
                assert_eq!(scene.rectangles().len(), 3);
            }
            b"$after" => {
                assert!(scene.rectangle(b"@inner").is_none());
                assert_eq!(scene.rectangles().len(), 2);
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(
        stages,
        [
            b"$captured".as_slice(),
            b"$deep",
            b"$returned",
            b"$same",
            b"$after"
        ]
    );
    Ok(())
}

#[test]
fn a_failed_chapter_index_can_be_retried_at_the_calling_byte() -> Result<()> {
    let dir = tempdir()?;
    let bytes = b"\nchapter main { call_chapter child.nss; $after=1; }\n";
    fs::write(dir.path().join("root.nss"), bytes)?;
    let child = dir.path().join("child.nss");
    fs::write(&child, b"\nchapter main {")?;
    let vfs = Vfs::mount(dir.path())?;
    let root = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&root, vfs);
    for _ in 0..2 {
        let error = format!("{:#}", vm.step().unwrap_err());
        assert!(error.contains("root.nss / main at byte 16"));
        assert_eq!(vm.position(), Some((root.entry, 16)));
    }
    fs::write(&child, b"\nchapter main { $entered=1; }\n")?;
    for _ in 0..10 {
        if vm.step()?.is_none() {
            assert_eq!(vm.variables.get(b"$entered"), Some(&Value::Number(1.0)));
            assert_eq!(vm.variables.get(b"$after"), Some(&Value::Number(1.0)));
            return Ok(());
        }
    }
    bail!("chapter did not return")
}

#[test]
fn worker_can_call_local_and_external_chapters_and_retries_invalid_child() -> Result<()> {
    let dir = tempdir()?;
    let source = br#"
chapter main {
    CreateProcess("timer", 0, 0, 0, "Task");
    Request("timer", Lock); Request("timer", Start);
    Wait(100);
}
chapter Local { $local=1; }
function Task() { call_chapter @->Local; call_chapter child.nss; $past=1; }
"#;
    fs::write(dir.path().join("root.nss"), source)?;
    let child = dir.path().join("child.nss");
    fs::write(&child, b"\nchapter main {")?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let call = b"call_chapter child.nss";
    let pc = source.windows(call.len()).position(|w| w == call).unwrap();
    let mut saw_error = false;
    for _ in 0..20 {
        if let Err(error) = vm.step() {
            let message = format!("{error:#}");
            assert!(
                message.contains(&format!("root.nss / Task at byte {pc}")),
                "{message}"
            );
            assert_eq!(vm.variables.get(b"$local"), Some(&Value::Number(1.0)));
            assert!(
                vm.variables.get(b"$entered").is_none() && vm.variables.get(b"$past").is_none()
            );
            saw_error = true;
            break;
        }
    }
    assert!(saw_error, "worker did not reach its external chapter call");

    // Repair child.nss and retry at the parked call_chapter PC; child scene objects must clean up on return.
    fs::write(
        &child,
        b"\nchapter main { CreateColor(\"wbox\", 1, 0, 0, 8, 8, RED); $entered=1; }\n",
    )?;
    for _ in 0..30 {
        if vm.step()?.is_none() {
            break;
        }
    }
    assert_eq!(vm.variables.get(b"$local"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$entered"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$past"), Some(&Value::Number(1.0)));
    assert!(vm.scene().unwrap().rectangle(b"wbox").is_none());
    Ok(())
}

#[test]
fn external_chapter_select_scopes_pointer_navigation_and_confirm_to_waiting_manager() -> Result<()>
{
    let dir = tempdir()?;
    fs::write(
        dir.path().join("root.nss"),
        br#"
chapter main {
    CreateChoice("outer_a");
    CreateColor("outer_a/MouseUsual/hit", 500, 0, 0, 100, 20, WHITE);
    CreateColor("outer_a/MouseOver/over", 501, 0, 0, 4, 4, RED);
    CreateColor("outer_a/MouseClick/click", 502, 0, 0, 4, 4, BLUE);
    CreateProcess("outer_a/MouseOver/proc", 0, 0, 0, "OuterHover");
    CreateChoice("outer_b");
    CreateColor("outer_b/MouseUsual/hit", 500, 120, 0, 40, 20, WHITE);
    SetNextFocus("outer_a/MouseUsual/hit", "outer_b/MouseUsual/hit", DOWN);
    Fade("*/*/*", 0, 0, null, true);

    select {
        case outer_a: {
            $outer_picked = 1;
            call_chapter child.nss;
        }
        case outer_b: { $outer_picked = 2; }
    }
    select {
        case outer_a: { $resumed = 1; }
        case outer_b: { $resumed = 2; }
    }
}
function OuterHover() {
    $outer_hovers += 1;
}
"#,
    )?;
    fs::write(
        dir.path().join("child.nss"),
        br#"
chapter main {
    CreateChoice("inner_a");
    CreateColor("inner_a/MouseUsual/hit", 10, 0, 0, 40, 20, WHITE);
    CreateChoice("inner_b");
    CreateColor("inner_b/MouseUsual/hit", 10, 44, 0, 40, 20, WHITE);
    SetNextFocus("inner_a/MouseUsual/hit", "inner_b/MouseUsual/hit", DOWN);
    select {
        case inner_a: { $inner_picked = 1; }
        case inner_b: { $inner_picked = 2; }
    }
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let run = |vm: &mut Vm| -> Result<()> {
        for _ in 0..200 {
            if vm.step()?.is_none() {
                return Ok(());
            }
        }
        bail!("chapter test did not yield")
    };

    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    // Hover and confirm outer_a at (80, 10) (outside child's inner_a, inside outer_a).
    vm.pointer(Some((80, 10)));
    run(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$outer_hovers"),
        Some(&Value::Number(1.0))
    );
    vm.confirm();
    run(&mut vm)?;
    // Now child.nss is waiting on select; pointer_position is still (80, 10), which
    // hits inner_b in child.nss — move to (95, 10) which ONLY hits outer_a in manager 0.
    vm.pointer(Some((95, 10)));
    run(&mut vm)?;
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
    assert_eq!(
        vm.variables.get(b"$outer_hovers"),
        Some(&Value::Number(1.0))
    );

    // Clicking (95, 10) hits only manager 0's outer_a and must be ignored.
    vm.click(Some((95, 10)));
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert!(vm.variables.get(b"$inner_picked").is_none());
    assert_eq!(
        vm.variables.get(b"$outer_hovers"),
        Some(&Value::Number(1.0))
    );

    // Hovering (10, 10) hits both higher-priority outer_a (manager 0) and lower-priority
    // inner_a (manager 1); only manager 1 is waiting, so inner_a takes focus.
    vm.pointer(Some((10, 10)));
    run(&mut vm)?;
    assert_eq!(
        vm.scene().unwrap().focused_choice(),
        Some(b"inner_a".as_slice())
    );
    assert_eq!(
        vm.variables.get(b"$outer_hovers"),
        Some(&Value::Number(1.0))
    );

    // Clearing focus and navigating with keyboard starts from child's first choice
    // (inner_a), not parent's outer_a.
    vm.pointer(None);
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
    let warped = vm.navigate(b"DOWN");
    assert_eq!(warped, Some((64, 10)));
    assert_eq!(
        vm.scene().unwrap().focused_choice(),
        Some(b"inner_b".as_slice())
    );

    vm.confirm();
    run(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$inner_picked"),
        Some(&Value::Number(2.0))
    );
    assert!(vm.waiting_for_choice());

    // After child.nss returns, root.nss's second select receives input normally.
    vm.click(Some((130, 10)));
    run(&mut vm)?;
    assert_eq!(vm.variables.get(b"$resumed"), Some(&Value::Number(2.0)));
    assert!(vm.position().is_none());
    Ok(())
}

#[test]
fn external_chapter_cache_reuses_slots_across_equivalent_guest_paths() -> Result<()> {
    let dir = tempdir()?;
    let sub = dir.path().join("sub");
    fs::create_dir(&sub)?;
    let mut root_script = Vec::new();
    root_script.extend_from_slice(
        br#"
chapter main {
    call_chapter sub/child.nss;
    call_chapter SUB\CHILD.NSS;
    call_chapter ./sub/./child.nss;
    call_chapter file:sub//child.nss;
    call_chapter ROOT.NSS->Sub;
    $cp932_a = "sub/"#,
    );
    // CP932 bytes 83 5C 83 41 decode to "ソア" (contains backslash and uppercase-ASCII trail bytes).
    root_script.extend_from_slice(b"\x83\x5c\x83\x41");
    root_script.extend_from_slice(
        br#".nss";
    $cp932_b = "SUB\"#,
    );
    root_script.extend_from_slice(b"\x83\x5c\x83\x41");
    root_script.extend_from_slice(
        br#".NSS";
    call_chapter "$cp932_a";
    call_chapter "$cp932_b";
}
chapter Sub { $sub += 1; }
"#,
    );
    fs::write(dir.path().join("root.nss"), &root_script)?;
    fs::write(sub.join("child.nss"), b"\nchapter main { $child += 1; }\n")?;
    fs::write(sub.join("ソア.nss"), b"\nchapter main { $cp932 += 1; }\n")?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut called = Vec::new();
    while let Some(step) = vm.step()? {
        if let Action::CallChapter(id) = step.action {
            called.push(id);
        }
    }
    assert_eq!(called.len(), 7);
    assert_eq!(called[0], called[1]);
    assert_eq!(called[0], called[2]);
    assert_eq!(called[0], called[3]);
    assert_eq!(called[4].slot, ctx.entry.slot);
    assert_eq!(called[5], called[6]);
    assert_ne!(called[0].slot, called[5].slot);
    assert_eq!(vm.variables.get(b"$child"), Some(&Value::Number(4.0)));
    assert_eq!(vm.variables.get(b"$sub"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$cp932"), Some(&Value::Number(2.0)));
    Ok(())
}

fn npa_archive(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut toc = Vec::new();
    let mut payload = Vec::new();
    for (i, &(name, data)) in entries.iter().enumerate() {
        toc.extend((name.len() as u32).to_le_bytes());
        let base = 0xe1u8
            .wrapping_add(0x96)
            .wrapping_add(0x7f)
            .wrapping_add(0x98);
        toc.extend(name.iter().enumerate().map(|(j, b)| {
            b.wrapping_add(base)
                .wrapping_add(i as u8)
                .wrapping_add(4 * j as u8)
        }));
        toc.push(2);
        toc.extend(0u32.to_le_bytes());
        toc.extend((payload.len() as u32).to_le_bytes());
        toc.extend((data.len() as u32).to_le_bytes());
        toc.extend((data.len() as u32).to_le_bytes());
        payload.extend_from_slice(data);
    }
    let count = (entries.len() as u32).to_le_bytes();
    let mut file = b"NPA\x01\0\0\0NAGATO!!".to_vec();
    file.extend([0, 0]);
    file.extend(count);
    file.extend([0; 4]);
    file.extend(count);
    file.extend([0; 8]);
    file.extend((toc.len() as u32).to_le_bytes());
    file.extend(toc);
    file.extend(payload);
    file
}

#[test]
fn external_chapter_cache_separates_archive_from_loose_and_deduplicates_archive_hints() -> Result<()>
{
    let dir = tempdir()?;
    let nss = dir.path().join("nss");
    fs::create_dir(&nss)?;
    fs::write(
        dir.path().join("nss.npa"),
        npa_archive(&[(b"child.nss", b"\nchapter main { $packed += 1; }\n")]),
    )?;
    fs::write(nss.join("child.nss"), b"\nchapter main { $loose += 1; }\n")?;
    fs::write(
        dir.path().join("root.nss"),
        br#"
chapter main {
    // Interior /./ misses NPA lookup (0x401350) and opens loose nss/child.nss.
    // This must NOT poison the cache for archived nss/child.nss.
    call_chapter nss/./child.nss;
    call_chapter nss/child.nss;
    call_chapter NSS\CHILD.NSS;
    call_chapter ./nss/child.nss;
    call_chapter ex/child.nss;
    call_chapter nss//child.nss;
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut called = Vec::new();
    while let Some(step) = vm.step()? {
        if let Action::CallChapter(id) = step.action {
            called.push(id);
        }
    }
    assert_eq!(called.len(), 6);
    // Loose paths share one slot; packed paths (including cross-hint ex/child.nss) share another.
    assert_ne!(called[0], called[1]);
    assert_eq!(called[1], called[2]);
    assert_eq!(called[1], called[3]);
    assert_eq!(called[1], called[4]);
    assert_eq!(called[0], called[5]);
    assert_eq!(vm.variables.get(b"$loose"), Some(&Value::Number(2.0)));
    assert_eq!(vm.variables.get(b"$packed"), Some(&Value::Number(4.0)));
    Ok(())
}

#[test]
fn pausing_stopping_restarting_or_deleting_selecting_worker_clears_stale_focus() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("root.nss"),
        br#"
chapter main {
    CreateChoice("c");
    CreateColor("c/MouseUsual/hit", 1, 0, 0, 10, 10, WHITE);
    CreateProcess("w", 0, 0, 0, "Selector");
    Request("w", Start);
    Wait(5);
    Request("w", Pause);
    Wait(5);
    Request("w", Resume);
    Wait(5);
    Request("w", Stop);
    Wait(5);
    Request("w", Start);
    Wait(5);
    $hold = 1;
    Request("w", Start);
    Wait(5);
    $hold = 0;
    Wait(5);
    Delete("w");
    $done = 1;
}
function Selector() {
    if ($hold == 1) {
        Wait(5);
    }
    select {
        case c: { $picked += 1; }
    }
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    let run = |vm: &mut Vm| -> Result<()> {
        for _ in 0..100 {
            if vm.step()?.is_none() {
                return Ok(());
            }
        }
        bail!("worker focus test did not yield")
    };

    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));

    // t = 5: Request("w", Pause) clears stale focus.
    vm.advance_to(5)?;
    run(&mut vm)?;
    assert!(!vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);

    // t = 10: Request("w", Resume) makes choice selectable again; hover, then Stop at t = 15.
    vm.advance_to(10)?;
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));
    vm.advance_to(15)?;
    run(&mut vm)?;
    assert!(!vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);

    // t = 20: Start makes choice selectable again; hover, then Start while selecting at t = 25
    // restarts the worker into Wait(5) and must clear stale focus.
    vm.advance_to(20)?;
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));
    vm.advance_to(25)?;
    run(&mut vm)?;
    assert!(!vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);

    // t = 30: Worker finishes Wait(5) and re-enters select (with pointer moved off, no stale focus);
    // hover, then Delete("w") at t = 35 clears stale focus.
    vm.pointer(None);
    vm.advance_to(30)?;
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));
    vm.advance_to(35)?;
    run(&mut vm)?;
    assert!(!vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));

    // Immediate restart clears keyboard focus before re-entering select, and two concurrent
    // selecting workers in one manager keep focus until the last selecting worker leaves select.
    fs::write(
        dir.path().join("concurrent.nss"),
        br#"
chapter main {
    CreateChoice("c");
    CreateColor("c/MouseUsual/hit", 1, 0, 0, 10, 10, WHITE);
    CreateProcess("w1", 0, 0, 0, "Selector1");
    Request("w1", Start);
    Wait(5);
    // Immediate restart of sole selecting worker (no Wait before re-entering select).
    Request("w1", Start);
    Wait(5);
    CreateProcess("w2", 0, 0, 0, "Selector2");
    Request("w2", Start);
    Wait(5);
    $hold1 = 1;
    Request("w1", Start);
    Wait(5);
    $hold2 = 1;
    Request("w2", Start);
    $done = 1;
}
function Selector1() {
    if ($hold1 == 1) {
        Wait(10);
    }
    select {
        case c: { $picked1 += 1; }
    }
}
function Selector2() {
    if ($hold2 == 1) {
        Wait(10);
    }
    select {
        case c: { $picked2 += 1; }
    }
}
"#,
    )?;
    let concurrent_ctx = ScriptContext::load(&vfs, b"concurrent.nss", b"main")?;
    let mut vm = Vm::with_vfs(&concurrent_ctx, vfs);

    // t = 0: w1 enters select; focus via keyboard with pointer_position == None.
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.navigate(b"DOWN"), None);
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));

    // t = 5: Request("w1", Start) immediately restarts w1 back into select; stale keyboard focus
    // must have been cleared by Start rather than surviving across the restart.
    vm.advance_to(5)?;
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);

    // t = 10: w2 also enters select in manager 0; hover choice c.
    vm.advance_to(10)?;
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));

    // t = 15: Restarting w1 into Wait(10) must preserve focus while w2 is still selecting.
    vm.advance_to(15)?;
    run(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"c".as_slice()));

    // t = 20: Restarting w2 leaves no selecting worker in manager 0 and clears focus.
    vm.advance_to(20)?;
    run(&mut vm)?;
    assert!(!vm.waiting_for_choice());
    assert_eq!(vm.scene().unwrap().focused_choice(), None);
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}
