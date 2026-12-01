use anyhow::{bail, Result};
use nss_emulator::script::vm::{Action, Value, Vm};
use nss_emulator::script::ScriptContext;
use nss_emulator::vfs::Vfs;
use std::fs;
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
    let mut vm = Vm::with_vfs(&root, &vfs);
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
    let mut vm = Vm::with_vfs(&root, &vfs);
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
    let mut vm = Vm::with_vfs(&root, &vfs);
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
    let mut vm = Vm::with_vfs(&root, &vfs);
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
fn worker_can_call_a_local_chapter_and_parks_before_opening_an_external_one() -> Result<()> {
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
    fs::write(&child, b"chapter main {")?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    let call = b"call_chapter child.nss";
    let pc = source.windows(call.len()).position(|w| w == call).unwrap();
    let check = |error: anyhow::Error| {
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!("root.nss / Task at byte {pc}")),
            "{message}"
        );
        assert!(
            message.contains("external call_chapter from a worker is pending"),
            "{message}"
        );
    };
    for _ in 0..20 {
        if let Err(error) = vm.step() {
            check(error);
            fs::write(&child, b"chapter main { $entered=1; }")?;
            check(vm.step().unwrap_err());
            assert_eq!(vm.variables.get(b"$local"), Some(&Value::Number(1.0)));
            assert!(
                vm.variables.get(b"$entered").is_none() && vm.variables.get(b"$past").is_none()
            );
            return Ok(());
        }
    }
    bail!("worker did not reach its external chapter call")
}
