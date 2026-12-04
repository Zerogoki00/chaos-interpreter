use anyhow::Result;
use chaos_interpreter::script::vm::{Action, Value, Vm};
use chaos_interpreter::script::ScriptContext;
use chaos_interpreter::vfs::Vfs;
use std::fs;
use std::sync::Arc;
use tempfile::tempdir;

fn context(source: &[u8]) -> Result<ScriptContext> {
    let root = tempdir()?;
    fs::write(root.path().join("test.nss"), source)?;
    let vfs = Vfs::mount(root.path())?;
    ScriptContext::load(&vfs, b"test.nss", b"main")
}

fn run_to_end(vm: &mut Vm) -> Result<()> {
    for _ in 0..100 {
        if vm.step()?.is_none() {
            return Ok(());
        }
    }
    anyhow::bail!("test script did not terminate")
}

#[test]
fn native_grouping_branches_and_loop_back_edges() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    $a = 1+2*3;
    #a = 1+(2*3);
    $b = 2<1<3;
    $c = 0.5<0.9;
    $d = 1||0&&0;
    $e = (5.9%2.2)*10;
    $f = 0.5==0.9;
    while($i < 5) {
        $i = $i+1;
        if ($i == 3) { break; }
    }
    if(0) { $bad=1; }
    else if (1) { $msg="yes,;{}"; }
    else { $bad=2; }
    if (1) { $ok=true; } else if(1) { $bad=3; } else { $bad=4; }
}
"#,
    )?;
    let mut vm = Vm::new(&ctx);
    run_to_end(&mut vm)?;
    for (name, value) in [
        (b"$a".as_slice(), 9.),
        (b"#a", 7.),
        (b"$b", 0.),
        (b"$c", 0.),
        (b"$d", 0.),
        (b"$e", 10.),
        (b"$f", 1.),
        (b"$i", 3.),
        (b"$ok", 1.),
    ] {
        assert_eq!(vm.variables.get(name), Some(&Value::Number(value)));
    }
    assert_eq!(
        vm.variables.get(b"$msg"),
        Some(&Value::Text(b"yes,;{}".to_vec()))
    );
    assert_eq!(vm.variables.get(b"$bad"), None);
    Ok(())
}

#[test]
fn numeric_add_assign_groups_one_atom_and_exposes_each_write() -> Result<()> {
    let ctx = context(
        b"\nchapter main {
            #fresh += 0;
            $n = 5;
            $n += 2*3;
            #n += (2*3);
            $product = ($n += 2*3);
            $double = ($n += ($n += 1));
            $negative = (-$n += 2);
            $sum = (\"$n\" += -1.5) + $n;
            if(0 && ($n += 1)) { $wrong = 1; }
            $\x83\x7c += #n;
        }\n",
    )?;
    let mut vm = Vm::new(&ctx);
    vm.variables.set(b"#n", Value::Number(5.0))?;
    for (name, value) in [
        (b"#fresh".as_slice(), 0.0),
        (b"$n", 5.0),
        (b"$n", 7.0),
        (b"#n", 11.0),
        (b"$product", 27.0),
        (b"$double", 20.0),
        (b"$negative", -22.0),
        (b"$sum", 41.0),
    ] {
        assert_eq!(
            vm.step()?.unwrap().action,
            Action::Assign(name.into(), Value::Number(value)),
        );
        assert_eq!(vm.variables.get(name), Some(&Value::Number(value)));
    }
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$n"), Some(&Value::Number(21.5)));
    assert_eq!(vm.variables.get(b"$\x83\x7c"), Some(&Value::Number(11.0)));
    assert!(vm.variables.get(b"$wrong").is_none());
    Ok(())
}

#[test]
fn numeric_addends_and_ordinary_conditions_resolve_boolean_operands() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    $terminal += TRUE;
    $grouped += (1==true);
    $fraction += 0.5;
    $negated += !(!1);
    $last = 2+true;
    $zero=0;
    if ($zero==true) { $wrong=1; }
    if ($terminal==true) { $seen=1; }
    if (2 <= ($terminal += 1)) { $ok=1; }
}
"#,
    )?;
    let mut vm = Vm::new(&ctx);
    run_to_end(&mut vm)?;
    for (name, value) in [
        (b"$terminal".as_slice(), 2.0),
        (b"$grouped", 1.0),
        (b"$fraction", 0.5),
        (b"$negated", 1.0),
        (b"$last", 3.0),
        (b"$seen", 1.0),
        (b"$ok", 1.0),
    ] {
        assert_eq!(vm.variables.get(name), Some(&Value::Number(value)));
    }
    assert!(vm.variables.get(b"$wrong").is_none());
    Ok(())
}

#[test]
fn unsupported_compound_expressions_park_without_partial_writes() -> Result<()> {
    for (statement, diagnostic) in [
        ("$n+=2/0", "division by zero"),
        ("$out=($n+=2)+($n+=$text)", "numeric += operand required"),
        (
            "if (($n+=1)+\"text\") { $wrong=1; }",
            "numeric operand required",
        ),
        ("$n+=.5", "require a leading digit"),
        ("$out=($n+=1)+($n+=!!1)", "multiple unary prefixes"),
        ("$n+=+-2", "multiple unary prefixes"),
        ("$n+=(true)", "nonterminal boolean"),
        ("$n+=true*2", "nonterminal boolean"),
    ] {
        let script = format!("\nchapter main {{\n{statement};\n}}\n");
        let ctx = context(script.as_bytes())?;
        let mut vm = Vm::new(&ctx);
        vm.variables.set(b"$n", Value::Number(5.0))?;
        vm.variables.set(b"$text", Value::Text(b"7".into()))?;
        for _ in 0..2 {
            let error = format!("{:#}", vm.step().unwrap_err());
            assert!(error.contains(diagnostic), "{error}");
            assert_eq!(vm.position().unwrap().1, script.find(statement).unwrap());
            assert_eq!(vm.variables.get(b"$n"), Some(&Value::Number(5.0)));
            assert_eq!(vm.variables.get(b"$text"), Some(&Value::Text(b"7".into())));
            assert!(vm.variables.get(b"$out").is_none());
            assert!(vm.variables.get(b"$wrong").is_none());
            assert!(vm.variables.get(b"$fresh").is_none());
            assert!(vm.variables.get(b"$r").is_none());
            assert!(vm.variables.get(b"$x").is_none());
        }
    }
    Ok(())
}

#[test]
fn compound_writes_share_a_slot_and_check_capacity_before_committing() -> Result<()> {
    let script = b"\nchapter main { $last+=($last+=1); #out=($last+=1)+($extra+=1); }\n";
    let ctx = context(script)?;
    let mut vm = Vm::new(&ctx);
    for i in 0..2047 {
        vm.variables
            .set(format!("$slot{i}").as_bytes(), Value::Number(0.0))?;
    }
    assert_eq!(
        vm.step()?.unwrap().action,
        Action::Assign(b"$last".into(), Value::Number(2.0)),
    );
    let pc = script.iter().position(|&b| b == b'#').unwrap();
    for _ in 0..2 {
        let error = format!("{:#}", vm.step().unwrap_err());
        assert!(error.contains("NSS variable table full"), "{error}");
        assert_eq!(vm.position().unwrap().1, pc);
        assert_eq!(vm.variables.get(b"$last"), Some(&Value::Number(2.0)));
        assert!(vm.variables.get(b"$extra").is_none());
        assert!(vm.variables.get(b"#out").is_none());
    }
    Ok(())
}

#[test]
fn clear_score_binds_one_scope_in_a_named_scene() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    for (operand, bound, clear_local, clear_global) in [
        ("kind", "lOcAl", true, false),
        ("#scope", "GlObAl", false, true),
        ("aLl, ignored", "aLl", true, true),
        ("LOCALITY", "LOCALITY", false, false),
        (r#""LOCAL""#, r#""LOCAL""#, false, false),
        ("", "", false, false),
    ] {
        let script = format!(
            r#"
chapter main {{ call_scene @->Opening; }}
scene Opening {{ Apply("lOcAl"); }}
function Apply("kind") {{ ClearScore({operand}); Remember("kind"); }}
function Remember("$seen") {{ }}
"#
        );
        let ctx = context(script.as_bytes())?;
        let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
        let local = Value::Text(b"story".into());
        let common = Value::Number(7.0);
        vm.variables.set(b"$score", local.clone())?;
        vm.variables.set(b"#score", common.clone())?;
        vm.variables.set(b"$SYSTEM_skip", Value::Number(1.0))?;
        vm.variables
            .set(b"#SYSTEM_play_speed", Value::Number(3.0))?;
        vm.variables.set(b"#scope", Value::Text(b"GlObAl".into()))?;
        assert!(matches!(vm.step()?.unwrap().action, Action::CallScene(_)));
        assert!(matches!(vm.step()?.unwrap().action, Action::Call(_)));
        assert_eq!(
            vm.step()?.unwrap().action,
            Action::Command {
                name: b"ClearScore".into(),
                args: vec![bound.as_bytes().into()],
            }
        );
        for (name, before, cleared) in [
            (b"$score".as_slice(), local, clear_local),
            (b"#score", common, clear_global),
            (b"$SYSTEM_skip", Value::Number(1.0), clear_local),
            (b"#SYSTEM_play_speed", Value::Number(3.0), clear_global),
        ] {
            assert_eq!(
                vm.variables.get(name),
                (!cleared).then_some(&before),
                "ClearScore({operand}) for {name:?}"
            );
        }
        run_to_end(&mut vm)?;
        assert_eq!(
            vm.variables.get(b"$seen"),
            Some(&Value::Text(b"lOcAl".into()))
        );
    }
    Ok(())
}

#[test]
fn clear_score_releases_variable_slots_and_preserves_the_random_stream() -> Result<()> {
    let ctx = context(
        b"\nchapter main { $slot0=Random(10); ClearScore(ALL); #fresh=$slot2047; $fresh=Random(100); }\n",
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    vm.variables.set_random_seed(1);
    let common_remaining = 2048 - vm.variables.common_entries().len();
    for i in 0..2048 {
        vm.variables
            .set(format!("$slot{i}").as_bytes(), Value::Number(9.0))?;
    }
    for i in 0..common_remaining {
        vm.variables
            .set(format!("#slot{i}").as_bytes(), Value::Number(9.0))?;
    }
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"#fresh"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$fresh"), Some(&Value::Number(67.0)));
    for i in 0..2048 {
        let name = format!("$slot{i}");
        assert!(vm.variables.get(name.as_bytes()).is_none(), "{name}");
    }
    for i in 0..common_remaining {
        let name = format!("#slot{i}");
        assert!(vm.variables.get(name.as_bytes()).is_none(), "{name}");
    }
    Ok(())
}

#[test]
fn inspecting_clear_score_preserves_its_source_position_and_tables() -> Result<()> {
    let ctx = context(b"\nchapter main { ClearScore(ALL); }\n")?;
    let mut vm = Vm::new(&ctx);
    vm.variables.set(b"$saved", Value::Number(1.0))?;
    vm.variables.set(b"#saved", Value::Number(2.0))?;
    for _ in 0..2 {
        let step = vm.step()?.unwrap();
        assert_eq!(
            step.action,
            Action::Command {
                name: b"ClearScore".into(),
                args: vec![b"ALL".into()],
            }
        );
        assert_eq!(vm.position(), Some((step.frame, step.pc)));
        assert_eq!(vm.variables.get(b"$saved"), Some(&Value::Number(1.0)));
        assert_eq!(vm.variables.get(b"#saved"), Some(&Value::Number(2.0)));
    }
    Ok(())
}

#[test]
fn omitted_formals_and_duplicate_functions() -> Result<()> {
    let ctx = context(
        br#"
chapter main { F("one,;two"); F(); Clear(42); Clear(); D(); }
function F("name") { Remember("name"); }
function Remember("$seen") { }
function Clear("$tmp") { }
function D() { D(); }
function D() { $second = 1; }
"#,
    )?;
    let mut vm = Vm::new(&ctx);
    run_to_end(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$seen"),
        Some(&Value::Text(b"one,;two".to_vec()))
    );
    assert_eq!(vm.variables.get(b"$tmp"), Some(&Value::Text(Vec::new())));
    assert_eq!(vm.variables.get(b"$second"), Some(&Value::Number(1.)));
    Ok(())
}

#[test]
fn native_dispatch_precedes_a_script_function_and_parks_at_its_pc() -> Result<()> {
    let ctx = context(
        br#"
chapter main { CreateSound("a", BGM, "p"); $later=1; }
function CreateSound() { $shadow=1; }
"#,
    )?;
    let mut vm = Vm::new(&ctx);
    let first = vm.step()?.unwrap();
    assert_eq!(
        first.action,
        Action::CreateSound {
            name: b"a".into(),
            category: b"BGM".into(),
            path: b"p".into()
        }
    );
    let second = vm.step()?.unwrap();
    assert_eq!((first.pc, first.action), (second.pc, second.action));
    assert!(vm.variables.get(b"$shadow").is_none() && vm.variables.get(b"$later").is_none());
    Ok(())
}

#[test]
fn sound_controls_share_named_objects_and_move_aliases() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateSound("old", SILENT, "unused");
    SetAlias("old", "music");
    SetVolume("@music", 0, 200);
    CreateSound("new", SILENT, "unused");
    SetAlias("new", "music");
    SetVolume("@music", 0, 400, NULL);
    SetLoopPoint("@music", 10, 80);
    CreateSound("new", BGM, "missing");
    SetLoopPoint("missing", 1, 2);
    $done=$done+1;
}
function SetVolume() { $shadow=1; }
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let sounds = vm.sounds().unwrap();
    assert_eq!(sounds.objects().len(), 2);
    let old = sounds.get(b"old").unwrap();
    assert!(old.alias.is_none());
    assert_eq!(old.volume, 200);
    let sound = sounds.get(b"@music").unwrap();
    assert_eq!(sound.name, b"new");
    assert!(sound.asset.is_none());
    assert_eq!(sound.volume, 400);
    assert_eq!(sound.loop_points_ms, Some((10, 80)));
    assert!(sounds.get(b"@new").is_none());
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    assert!(vm.variables.get(b"$shadow").is_none());
    Ok(())
}

#[test]
fn timed_volume_advances_on_the_guest_clock_while_the_caller_continues() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateSound("a", SILENT, "unused");
    SetVolume("a", 100, 200, NULL);
    $later=1;
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$later"), Some(&Value::Number(1.)));
    assert_eq!(vm.sounds().unwrap().get(b"a").unwrap().volume, 1000);
    vm.advance_to(50)?;
    assert_eq!(vm.sounds().unwrap().get(b"a").unwrap().volume, 600);
    vm.advance_to(100)?;
    assert_eq!(vm.sounds().unwrap().get(b"a").unwrap().volume, 200);
    Ok(())
}

#[test]
fn sound_lock_protects_replacement_until_unlock() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateSound("a", SILENT, "first");
    CreateSound("b", SILENT, "other");
    SetAlias("a", "music");
    SetLoopPoint("@music", 10, 80);
    $verb="Lock extra";
    Send("@music", "$verb");
    CreateSound("a", SILENT, "second");
    Request("a", Lock);
    SetVolume("@music", 0, 400);
    $protected=1;
    Request("@music", "UnLock");
    Request("@music", lock);
    Request("@music", LockExtra);
    Request("@missing", Play);
    CreateSound("a", SILENT, "third");
    $done=$done+1;
}
function Send("target", "verb") { Request("target", "verb"); }
function Request() { $shadow=1; }
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut checked_protection = false;
    for _ in 0..50 {
        let Some(step) = vm.step()? else { break };
        if matches!(step.action, Action::Assign(key, _) if key == b"$protected") {
            let sounds = vm.sounds().unwrap();
            let sound = sounds.get(b"@music").unwrap();
            assert!(sound.locked);
            assert_eq!(sound.name, b"a");
            assert_eq!(sound.volume, 400);
            assert_eq!(sound.loop_points_ms, Some((10, 80)));
            assert!(!sounds.get(b"b").unwrap().locked);
            checked_protection = true;
        }
    }
    assert!(checked_protection && vm.position().is_none());
    let sounds = vm.sounds().unwrap();
    assert_eq!(sounds.objects().len(), 2);
    assert!(sounds.get(b"@music").is_none());
    let replacement = sounds.get(b"a").unwrap();
    assert!(!replacement.locked);
    assert_eq!(replacement.volume, 1000);
    assert!(replacement.alias.is_none() && replacement.loop_points_ms.is_none());
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    assert!(vm.variables.get(b"$shadow").is_none());
    Ok(())
}

#[test]
fn playback_request_advances_the_caller_and_preserves_the_sound_lock() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateSound("a", SILENT, "unused");
    Request("a", Lock);
    Request("a", Play);
    $later=1;
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let sound = vm.sounds().unwrap().get(b"a").unwrap();
    assert!(sound.locked);
    assert_eq!(sound.playback, chaos_interpreter::sound::Playback::Playing);
    assert_eq!(vm.variables.get(b"$later"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn unresolved_call_reports_file_frame_and_pc() -> Result<()> {
    let ctx = context(b"\nchapter main { UnknownCmd(); }\n")?;
    let mut vm = Vm::new(&ctx);
    let message = format!("{:#}", vm.step().unwrap_err());
    assert!(
        message.contains("test.nss / main at byte 16")
            && message.contains("unresolved or busy function"),
        "{message}"
    );
    Ok(())
}

#[test]
fn request_visits_every_matching_alias_and_skips_absent_targets() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateSound("a", SILENT, "unused");
    CreateSound("b", SILENT, "unused");
    CreateSound("c", SILENT, "unused");
    SetAlias("c", "solo");
    Request();
    Request("", Play);
    Request("@missing");
    Request("@", Lock);
    SetAlias("@", "pair");
    CreateSound("a", SILENT, "replacement");
    CreateSound("b", SILENT, "replacement");
    Request("@pair", UnLock);
    SetVolume("@pair", 0, 300);
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let sounds = vm.sounds().unwrap();
    for name in [b"a", b"b"] {
        let sound = sounds.get(name).unwrap();
        assert_eq!(sound.alias.as_deref(), Some(b"pair".as_slice()));
        assert!(!sound.locked);
        assert_eq!(sound.volume, 300);
    }
    let solo = sounds.get(b"@solo").unwrap();
    assert!(!solo.locked);
    assert_eq!(solo.volume, 1000);
    Ok(())
}

#[test]
fn request_reads_cp932_spaces_and_escaped_quote_delimiters() -> Result<()> {
    // The alias ends in a CP932 character with trail byte 0x5c. 0x8140 is a full-width space.
    let ctx = context(
        b"\nchapter main {
    CreateSound(\"a\", SILENT, \"unused\");
    SetAlias(\"a\", \"x,\x83\x5c\");
    Request(\"@x,\x83\x5c\"\x81\x40, \"Lock\"\x81\x40);
    Request(\\\"@x,\x83\x5c\\\", \\\"UnLock\\\");
    Request(\"@x,\x83\x5c\", \x81\x40Lock);
    $done=1;
}
",
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    vm.step()?;
    vm.step()?;
    for (verb, locked) in [
        (b"Lock".as_slice(), true),
        (b"UnLock", false),
        (b"@Lock", false),
    ] {
        let step = vm.step()?.unwrap();
        assert_eq!(
            step.action,
            Action::Request {
                target: b"@x,\x83\x5c".into(),
                verb: verb.into()
            }
        );
        assert_eq!(vm.sounds().unwrap().get(b"a").unwrap().locked, locked);
    }
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    Ok(())
}

#[test]
fn lock_requests_distinguish_missing_formals_from_empty_values() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    $empty="";
    CreateSound("$empty", SILENT, "unused");
    CreateSound("empty_path", SILENT, "$empty");
    CreateSound("a", SILENT, "unused");
    CreateSound("b", SILENT, "unused");
    SetAlias("a", "first");
    SetAlias("b", "second");
    SetAlias("$empty", "first");
    Request("@", Play);
    Send("a",Lock);
    Send("",UnLock);
    Send("b",Lock);
    Send(,UnLock);
    Request("b", ,unused);
    Request("b", \"\");
}
function Send("target", "verb") { Request("target", "verb"); }
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let sounds = vm.sounds().unwrap();
    assert_eq!(sounds.objects().len(), 2);
    assert!(!sounds.get(b"@first").unwrap().locked);
    assert!(sounds.get(b"@second").unwrap().locked);
    Ok(())
}

#[test]
fn create_texture_binds_the_name_and_source_in_string_mode() -> Result<()> {
    let script = br#"
chapter main { CreateTexture("logo", "9", center, @2, "art,logo;one.jpg"); }
function CreateTexture() { $shadow=1; }
"#;
    let ctx = context(script)?;
    let mut vm = Vm::new(&ctx);
    for _ in 0..2 {
        let step = vm.step()?.unwrap();
        let Action::CreateTexture(args) = step.action else {
            panic!("expected CreateTexture")
        };
        assert_eq!(
            args.operands(),
            [
                b"logo".as_slice(),
                br#""9""#,
                b"center",
                b"@2",
                b"art,logo;one.jpg"
            ]
        );
        assert_eq!(vm.position(), Some((step.frame, step.pc)));
        assert!(vm.variables.get(b"$shadow").is_none());
    }
    Ok(())
}

#[test]
fn textures_share_sprite_fades_aliases_locks_and_replacement() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    $path="art.dat";
    CreateTexture("logo", 100tail, @7, -2, $path);
    CreateColor("bar", 0, 0, 0, 1, 1, BLACK);
    Fade("@", 0, 500);
    SetAlias("logo", "picture");
    Request("@picture", Lock);
    CreateColor("logo", 0, 0, 0, 1, 1, WHITE);
    CreateTexture("logo", 7, 8, 9, "art.dat");
    $locked=1;
    Request("@picture", UnLock);
    CreateTexture("logo", 5, 10, 20, "missing.jpg");
    $missing=1;
    CreateTexture("logo", 7, INRIGHT, INBOTTOM, "art.dat");
    $replaced=1;
    CreateTexture("logo", 8, BadPosition, 0, "art.dat");
    CreateTexture("bar", 9, 0, 0, "art.dat");
    CreateSound("bar", SILENT, "unused");
}
"#,
    )?;
    let root = tempdir()?;
    fs::write(
        root.path().join("Art.Dat"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut checkpoints = 0;
    while let Some(step) = vm.step()? {
        let Action::Assign(key, _) = step.action else {
            continue;
        };
        let scene = vm.scene().unwrap();
        match key.as_slice() {
            b"$locked" | b"$missing" => {
                let logo = scene.texture(b"@picture").unwrap();
                assert_eq!(logo.name, b"logo");
                assert_eq!(logo.locked, key == b"$locked");
                assert_eq!(
                    (logo.priority, logo.x, logo.y, logo.opacity),
                    (100, 7, -2, 127)
                );
                assert_eq!(scene.rectangle(b"bar").unwrap().opacity, 127);
                assert!(scene.rectangle(b"logo").is_none());
                checkpoints += 1;
            }
            b"$replaced" => {
                let logo = scene.texture(b"logo").unwrap();
                assert!(logo.alias.is_none() && !logo.locked);
                assert_eq!(
                    (logo.priority, logo.x, logo.y, logo.opacity),
                    (7, 797, 598, 255)
                );
                assert_eq!(logo.surface.stride, 12);
                checkpoints += 1;
            }
            _ => {}
        }
    }
    assert_eq!(checkpoints, 3);
    let scene = vm.scene().unwrap();
    assert!(scene.textures().is_empty() && scene.rectangles().is_empty());
    assert!(scene.sounds().get(b"bar").is_some());
    Ok(())
}

#[test]
fn create_texture_skips_an_unrecognized_jpeg_and_continues() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateTexture("logo", 10, 4, 5, "valid.jpg");
    SetAlias("logo", "first");
    CreateTexture("logo", 99, 0, 0, "app1.jpg");
    CreateTexture("absent", 99, 0, 0, "app1.jpg");
    CreateTexture("next", 20, 0, 0, "valid.jpg");
}
"#,
    )?;
    let root = tempdir()?;
    let jpg = include_bytes!("../fixtures/three_by_two.jpg");
    fs::write(root.path().join("valid.jpg"), jpg)?;
    let mut app1 = jpg.to_vec();
    app1[3] = 0xe1;
    fs::write(root.path().join("app1.jpg"), app1)?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let scene = vm.scene().unwrap();
    let old = scene.texture(b"@first").unwrap();
    assert_eq!((old.priority, old.x, old.y), (10, 4, 5));
    assert!(scene.texture(b"absent").is_none());
    assert_eq!(scene.texture(b"next").unwrap().priority, 20);
    Ok(())
}

#[test]
fn pending_texture_sources_park_before_replacing_an_object() -> Result<()> {
    let root = tempdir()?;
    fs::write(root.path().join("png"), b"\x89PNG\r\n\x1a\n")?;
    fs::write(root.path().join("bmp"), b"BM")?;
    fs::write(root.path().join("npsi"), b"NPSI\xc4\xbb\xf2\xf1")?;
    fs::write(
        root.path().join("truncated"),
        &include_bytes!("../fixtures/three_by_two.jpg")[..11],
    )?;
    fs::create_dir(root.path().join("cg"))?;
    fs::write(
        root.path().join("cg/ev123.JPG"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    for (source, reason) in [
        ("png", "reading PNG header"),
        ("bmp", "reading BMP header"),
        ("npsi", "reading NPSI header"),
        ("truncated", "reading JPEG header"),
    ] {
        let script = format!("\nchapter main {{\n CreateColor(\"logo\", 10, 2, 3, 8, 1, BLACK);\n CreateTexture(\"logo\", 1, 4, 5, \"{source}\");\n $done=1;\n}}\n");
        let ctx = context(script.as_bytes())?;
        let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
        vm.step()?.unwrap();
        for _ in 0..2 {
            let err = format!("{:#}", vm.step().unwrap_err());
            assert!(err.contains(reason), "{err}");
            assert_eq!(
                vm.position().unwrap().1,
                script.find("CreateTexture").unwrap()
            );
            let scene = vm.scene().unwrap();
            assert_eq!(scene.rectangle(b"logo").unwrap().priority, 10);
            assert!(scene.textures().is_empty());
            assert!(vm.variables.get(b"$done").is_none());
        }
    }
    Ok(())
}

#[test]
fn screen_transition_captures_per_target_after_clearing_prior_transition() -> Result<()> {
    let script = r#"
chapter main {
    CreateColor("a", 0, 0, 0, 4, 4, WHITE);
    CreateColor("b", 1, 0, 0, 4, 4, RED);
    LoadImage("map", "SCREEN");
    DrawTransition("missing", 0, 0, 1000, 100, LINEAR, "SCREEN", true);
    DrawTransition("map", 0, 0, 1000, 100, LINEAR, "SCREEN", true);
    DrawTransition("a", 120, 0, 1000, 100, LINEAR, "map.jpg", false);
    DrawTransition("a", 80, 0, 1000, 100, LINEAR, "SCREEN", false);
    $done=1;
}
"#;
    let ctx = context(script.as_bytes())?;
    let root = tempdir()?;
    fs::write(
        root.path().join("map.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert_eq!(vm.scene().unwrap().action_left(b"a", b"DrawTransition"), 80);
    Ok(())
}

#[test]
fn color_surfaces_use_the_native_color_reader_and_aligned_width() -> Result<()> {
    let ctx = context(
        br##"
chapter main {
    CreateColor("short", 12junk, center, middle, 5, 3, #abcd);
    CreateColor("quoted", -2, @4, @-8, 5, 3, "#1234");
    CreateColor("name", 3, InRight, OnTop, 1, 3, "rEd");
    Request("name", Smoothing);
    $hex="RGBA(AA, bb, 04, 02)";
    CreateColor("variable", 0, 0, 0, 3, 1, $hex);
    CreateColor("alpha", 0, 0, 0, 1, 1, #12345600);
    CreateColor("empty", 0, 0, 0, 4, 0, BLACK);
    CreateColor("invalid", 0, 0, 0, 4.5, 3, WHITE);
}
"##,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let scene = vm.scene().unwrap();
    assert_eq!(scene.rectangles().len(), 5);
    for (name, priority, position, size, argb) in [
        ("short", 12, (396, 299), (8, 3), 0xddaabbcc),
        ("quoted", -2, (4, -8), (8, 3), 0xff001234),
        ("name", 3, (796, -1), (4, 3), 0xffff0000),
        ("variable", 0, (0, 0), (4, 1), 0x02aabb04),
        ("alpha", 0, (0, 0), (4, 1), 0x00123456),
    ] {
        let rect = scene.rectangle(name.as_bytes()).unwrap();
        assert_eq!(rect.priority, priority, "{name}");
        assert_eq!((rect.x, rect.y), position, "{name}");
        assert_eq!((rect.surface.width, rect.surface.height), size, "{name}");
        assert_eq!((rect.surface.argb, rect.opacity), (argb, 255), "{name}");
    }
    Ok(())
}

#[test]
fn sounds_and_rectangles_share_aliases_locks_and_replacement() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateSound("music", SILENT, "unused");
    SetAlias("music", "current");
    CreateColor("bar", 70, 4, 9, 8, 2, WHITE);
    SetAlias("bar", "current");
    Request("@current", Lock);
    CreateSound("bar", SILENT, "unused");
    CreateColor("bar", 3, 0, 0, 2, 1, RED);
    $inspect=1;
    Request("@current", UnLock);
    CreateSound("bar", SILENT, "unused");
    Request("bar", Lock);
    CreateColor("bar", 1, 0, 0, 2, 2, BLUE);
    $sound=1;
    Request("bar", UnLock);
    CreateColor("bar", 1, 0, 0, 2, 2, BLUE);
    SetAlias("@", "group");
    Request("@group", Lock);
    CreateColor("bar", 42, 0, 0, 0, 2, BLACK);
    CreateColor("gone", 5, 0, 0, 1, 1, BLACK);
    CreateColor("gone", 5, BadPosition, 0, 2, 2, BLACK);
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut checkpoints = 0;
    while let Some(step) = vm.step()? {
        let scene = vm.scene().unwrap();
        match step.action {
            Action::Assign(key, _) if key == b"$inspect" => {
                assert!(scene.sounds().get(b"@current").is_none());
                let bar = scene.rectangle(b"@current").unwrap();
                assert!(bar.locked);
                assert_eq!(
                    (bar.priority, bar.x, bar.y, bar.surface.argb),
                    (70, 4, 9, 0xffffffff)
                );
                checkpoints += 1;
            }
            Action::Assign(key, _) if key == b"$sound" => {
                assert!(scene.rectangle(b"bar").is_none());
                let sound = scene.sounds().get(b"bar").unwrap();
                assert_eq!(sound.name, b"bar");
                assert!(sound.alias.is_none());
                assert!(sound.locked);
                checkpoints += 1;
            }
            _ => {}
        }
    }
    assert_eq!(checkpoints, 2);
    let scene = vm.scene().unwrap();
    let bar = scene.rectangle(b"@group").unwrap();
    assert_eq!(bar.surface.argb, 0xff0000ff);
    assert!(bar.locked);
    assert!(scene.sounds().get(b"@group").unwrap().locked);
    assert!(scene.sounds().get(b"bar").is_none());
    assert!(scene.rectangle(b"gone").is_none());
    Ok(())
}

#[test]
fn wildcard_alias_assignment_clears_each_previous_owner() -> Result<()> {
    for target in ["box12", "missing"] {
        let script = format!(
            r#"
chapter main {{
    CreateColor("box11", 1, 0, 0, 8, 2, BLACK);
    CreateSound("box12", SILENT, "unused");
    SetAlias("box11", "box11");
    SetAlias("box12", "box12");
    SetAlias("{target}", "box*");
    $done=1;
}}
"#
        );
        let ctx = context(script.as_bytes())?;
        let root = tempdir()?;
        let vfs = Vfs::mount(root.path())?;
        let mut vm = Vm::with_vfs(&ctx, vfs);
        run_to_end(&mut vm)?;
        let scene = vm.scene().unwrap();
        assert!(scene.rectangle(b"box11").unwrap().alias.is_none());
        assert_eq!(
            scene.sounds().get(b"box12").unwrap().alias.as_deref(),
            (target == "box12").then_some(b"box*".as_slice())
        );
        assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    }
    Ok(())
}

#[test]
fn instant_fades_apply_to_each_matching_sprite_before_the_caller_resumes() -> Result<()> {
    let ctx = context(
        br##"
chapter main {
    CreateColor("a", 0, 0, 0, 8, 2, #abcd);
    CreateColor("b", 0, 0, 0, 8, 2, WHITE);
    CreateSound("audio", SILENT, "unused");
    Request("a", Lock);
    SetAlias("@", "group");
    $level=500;
    Fade("a", 0, $level, null, false);
    Fade("@group", 0, @-200, ignored, TrUe);
    Fade("a", 0ms, 1600tail);
    Fade("a", 25, 1000);
    Fade("b", 0, "500");
    Fade("audio", 0);
    Fade("missing", 0);
    Fade();
    $done=1;
}
"##,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut snapshots = Vec::new();
    while let Some(step) = vm.step()? {
        if let Action::Fade(_) = &step.action {
            let scene = vm.scene().unwrap();
            snapshots.push([b"a", b"b"].map(|name| scene.rectangle(name).unwrap().opacity));
        }
    }
    assert_eq!(
        snapshots,
        [
            [127, 255],
            [75, 204],
            [255, 204],
            [255, 204],
            [255, 0],
            [255, 0],
            [255, 0],
            [255, 0]
        ]
    );
    let scene = vm.scene().unwrap();
    let a = scene.rectangle(b"a").unwrap();
    assert!(a.locked);
    assert_eq!(a.surface.argb, 0xddaabbcc);
    assert_eq!(scene.sounds().get(b"audio").unwrap().volume, 1000);
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    Ok(())
}

#[test]
fn pending_fades_preserve_the_call_site_and_scene_on_retry() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    for (args, diagnostic) in [
        (r#""a""#, "missing Fade argument 2"),
        (r#""a", 0"#, "missing Fade argument 3"),
    ] {
        let script = format!(
            r#"
chapter main {{
                CreateColor("a", 0, 0, 0, 4, 1, WHITE);
                CreateColor("b", 0, 0, 0, 4, 1, BLACK);
                Fade("b", 0, {half});
                Fade({args});
                $done=1;
            }}"#,
            half = "\x0b500"
        );
        let ctx = context(script.as_bytes())?;
        let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
        for _ in 0..3 {
            vm.step()?.unwrap();
        }
        let pc = script.rfind("Fade(").unwrap();
        for _ in 0..2 {
            let err = format!("{:#}", vm.step().unwrap_err());
            assert!(err.contains(diagnostic), "{err}");
            assert_eq!(vm.position().unwrap().1, pc);
            let scene = vm.scene().unwrap();
            assert_eq!(scene.rectangle(b"a").unwrap().opacity, 255);
            assert_eq!(scene.rectangle(b"b").unwrap().opacity, 127);
            assert!(vm.variables.get(b"$done").is_none());
        }
    }
    Ok(())
}

#[test]
fn load_font_binds_settings_and_allocates_a_handle_per_cp932_glyph() -> Result<()> {
    let ctx = context(
        b"\nchapter main {
            $face=\"Probe Face\";
            $size=20;
            $edge=\"RGBA(12,34,56)\";
            LoadFont(\"first\", $face, $size, #abcd, $edge, ExtraLightSuffix, rightUP, \"\x83\x5c,AA\x81\x40\");
            LoadFont(\"second\", \"Other\", -16, #12345678, 0xAB123456, 700, RIGHTUPsuffix, \"A\");
            LoadFont(\"empty\", , 0, WHITE, BLACK, unknown, null, );
        }\n",
    )?;
    let mut inspector = Vm::new(&ctx);
    for _ in 0..3 {
        inspector.step()?.unwrap();
    }
    let first_step = inspector.step()?.unwrap();
    let Action::LoadFont(args) = &first_step.action else {
        panic!("expected LoadFont")
    };
    assert_eq!(
        args.operands(),
        [
            b"first".as_slice(),
            b"Probe Face",
            b"20",
            b"#abcd",
            b"RGBA(12,34,56)",
            b"ExtraLightSuffix",
            b"rightUP",
            b"\x83\x5c,AA\x81\x40"
        ]
    );
    assert_eq!(
        inspector.position(),
        Some((first_step.frame, first_step.pc))
    );
    assert_eq!(inspector.step()?.unwrap().action, first_step.action);

    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let scene = vm.scene().unwrap();
    let font = scene.font(b"first").unwrap();
    assert_eq!(font.face, b"Probe Face");
    assert_eq!(
        (
            font.size,
            font.fill_rgb,
            font.outline_rgb,
            font.weight,
            font.direction
        ),
        (20, 0xaabbcc, 0x123456, 200, 0x1010)
    );
    assert_eq!(
        font.glyphs
            .iter()
            .map(|glyph| glyph.code)
            .collect::<Vec<_>>(),
        [0x835c, 0x2c, 0x41, 0x41, 0x8140]
    );
    let second = scene.font(b"second").unwrap();
    assert_eq!(
        (
            second.size,
            second.fill_rgb,
            second.outline_rgb,
            second.weight,
            second.direction
        ),
        (-16, 0x123456, 0xab123456, 700, 0)
    );
    let empty = scene.font(b"empty").unwrap();
    assert!(empty.face.is_empty() && empty.glyphs.is_empty());
    assert_eq!((empty.weight, empty.direction), (400, 0));
    let handles: std::collections::HashSet<_> = scene
        .fonts()
        .iter()
        .flat_map(|font| font.glyphs.iter().map(|glyph| glyph.handle))
        .collect();
    assert_eq!(handles.len(), 6);
    assert!(!handles.contains(&0));
    Ok(())
}

#[test]
fn font_colors_keep_ascii_hex_trail_bytes_in_their_original_case() -> Result<()> {
    let ctx = context(
        b"\nchapter main {
            $components=\"RGB(00,\x83\x61,ff)\";
            LoadFont(\"names\", \"Face\", 20, \x83\x61, \x83\x41, 500, null, \"A\");
            LoadFont(\"channels\", \"Face\", 20, #00\x83\x61ff, $components, 500, null, \"A\");
        }\n",
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    let scene = vm.scene().unwrap();
    let names = scene.font(b"names").unwrap();
    assert_eq!((names.fill_rgb, names.outline_rgb), (0, 10));
    let channels = scene.font(b"channels").unwrap();
    assert_eq!((channels.fill_rgb, channels.outline_rgb), (0xff, 0xff));
    Ok(())
}

#[test]
fn missing_font_roster_parks_at_the_call_and_preserves_the_registered_font() -> Result<()> {
    let script = br#"
chapter main {
    LoadFont("item", "Original", 20, WHITE, BLACK, 500, null, "AA");
    SetAlias("item", "current");
    Request("@current", Lock);
    LoadFont("item", "Replacement", 18, RED, WHITE, 600, up);
    $done=1;
}
"#;
    let ctx = context(script)?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    for _ in 0..3 {
        vm.step()?.unwrap();
    }
    let handles = |vm: &Vm| {
        vm.scene()
            .unwrap()
            .font(b"@current")
            .unwrap()
            .glyphs
            .iter()
            .map(|g| g.handle)
            .collect::<Vec<_>>()
    };
    let original = handles(&vm);
    let pc = script
        .windows(b"LoadFont(".len())
        .rposition(|bytes| bytes == b"LoadFont(")
        .unwrap();
    for _ in 0..2 {
        let error = format!("{:#}", vm.step().unwrap_err());
        assert!(error.contains("missing LoadFont argument 8"), "{error}");
        assert_eq!(vm.position().unwrap().1, pc);
        let scene = vm.scene().unwrap();
        let font = scene.font(b"item").unwrap();
        assert_eq!(scene.fonts().len(), 1);
        assert_eq!(font.face, b"Original");
        assert!(font.locked);
        assert_eq!(font.alias.as_deref(), Some(b"current".as_slice()));
        assert_eq!(handles(&vm), original);
        assert!(vm.variables.get(b"$done").is_none());
    }
    Ok(())
}

#[test]
fn fonts_share_aliases_locks_and_replacement_with_other_root_objects() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateColor("bar", 1, 0, 0, 4, 1, WHITE);
    Request("bar", Lock);
    LoadFont("bar", "Blocked", 10, WHITE, BLACK, normal, null, "A");
    CreateSound("item", SILENT, "unused");
    LoadFont("item", "Original", 14, WHITE, BLACK, bold, down, "A");
    SetAlias("item", "current");
    Request("@current", Lock);
    LoadFont("item", "Blocked", 10, WHITE, BLACK, normal, null, "B");
    CreateColor("item", 1, 0, 0, 4, 1, WHITE);
    CreateSound("item", SILENT, "unused");
    Request("@current", Erase);
    Fade("@current", 0);
    $inspect=1;
    Request("@current", UnLock);
    LoadFont("item", "Invalid", "14", WHITE, BLACK, normal, null, "B");
    $invalid=1;
    CreateSound("item", SILENT, "unused");
    Request("bar", UnLock);
    LoadFont("bar", "Other", 10, WHITE, BLACK, normal, null, "C");
    SetAlias("@", "both");
    Request("@both", Lock);
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut checkpoints = 0;
    while let Some(step) = vm.step()? {
        if let Action::Assign(name, _) = step.action {
            let scene = vm.scene().unwrap();
            let font = scene.font(b"@current").unwrap();
            assert_eq!(font.face, b"Original");
            assert_eq!(font.locked, name == b"$inspect");
            assert!(scene.sounds().get(b"item").is_none());
            assert!(scene.rectangle(b"item").is_none());
            assert!(scene.rectangle(b"bar").unwrap().locked);
            checkpoints += 1;
        }
    }
    assert_eq!(checkpoints, 2);
    let scene = vm.scene().unwrap();
    assert!(scene.rectangle(b"bar").is_none());
    assert!(scene.font(b"item").is_none());
    let bar = scene.font(b"@both").unwrap();
    assert_eq!(bar.name, b"bar");
    assert!(bar.locked);
    assert!(scene.sounds().get(b"@both").unwrap().locked);
    Ok(())
}

#[test]
fn timed_actions_wait_once_and_the_key_only_wakes_existing_calls() -> Result<()> {
    let script = br#"
chapter main {
    CreateColor("sprite", 0, 0, 0, 4, 1, BLACK);
    Fade("sprite", 100, 0, null, 40);
    $after_timeout=1;
    Wait(10);
    WaitKey(0);
    WaitKey();
    WaitKey(20);
    Fade("sprite", 100, 1000, null, true);
    $done=1;
}
"#;
    let ctx = context(script)?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let fade_pc = script.windows(5).position(|w| w == b"Fade(").unwrap();
    run_to_end(&mut vm)?;
    assert_eq!(vm.position().unwrap().1, fade_pc);
    assert_eq!(vm.next_deadline(), Some(40));
    vm.key_pressed();
    vm.advance_to(39)?;
    assert!(vm.step()?.is_none());
    let opacity = vm.scene().unwrap().rectangle(b"sprite").unwrap().opacity;
    assert!((1..255).contains(&opacity));
    vm.advance_to(40)?;
    run_to_end(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$after_timeout"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.next_deadline(), Some(50));
    vm.advance_to(50)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.next_deadline(), None);
    vm.confirm();
    run_to_end(&mut vm)?;
    assert_eq!(vm.next_deadline(), Some(70));
    assert!(vm.step()?.is_none());
    vm.advance_to(70)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.next_deadline(), Some(170));
    vm.advance_to(170)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    assert_eq!(
        vm.scene().unwrap().rectangle(b"sprite").unwrap().opacity,
        255
    );
    assert!(vm.advance_to(169).is_err());
    Ok(())
}

#[test]
fn process_initializers_run_to_begin_and_workers_share_the_clock_and_variables() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateProcess("p", 0, 0, 0, "NotAFunction");
    CreateProcess("p", 0, 0, 0, "Worker");
    $before=$setup;
    Request("p", Start);
    Wait(10);
    Request("p", Stop);
    $done=$count;
}
function Worker() {
    Prep();
    begin:
    while(true) {
        $count += 1;
        Wait(6);
    }
}
function Prep() { Wait(2); $setup=3; }
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    assert_eq!(vm.next_deadline(), Some(2));
    assert!(vm.variables.get(b"$before").is_none());
    vm.advance_to(2)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$before"), Some(&Value::Number(3.)));
    assert_eq!(vm.next_deadline(), Some(8));
    vm.advance_to(8)?;
    run_to_end(&mut vm)?;
    vm.advance_to(12)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(2.)));
    assert_eq!(vm.next_deadline(), None);
    Ok(())
}

#[test]
fn a_select_parks_at_its_pc_and_enters_only_the_chosen_case() -> Result<()> {
    let script = br#"
chapter main {
    CreateChoice("a");
    CreateChoice("b");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    CreateColor("b/MouseUsual/hit", 1, 16, 0, 8, 8, WHITE);
    SetNextFocus("a/MouseUsual/hit","b/MouseUsual/hit",RIGHT);
    WaitKey();
    select { case a: { $picked=1; } if($blocked == 0) { case "b": { $picked=2; } } case never: { $picked=3; } }
    $done=1;
}
"#;
    let ctx = context(script)?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    vm.pointer(Some((2, 2)));
    run_to_end(&mut vm)?;
    vm.click(Some((2, 2)));
    run_to_end(&mut vm)?;
    assert!(vm.waiting_for_choice());
    let source = std::str::from_utf8(script)?;
    assert_eq!(vm.position().unwrap().1, source.find("select {").unwrap());
    assert!(vm.step()?.is_none());
    vm.click(Some((200, 200)));
    assert!(vm.waiting_for_choice());
    vm.navigate(b"RIGHT");
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"b".as_slice()));
    vm.confirm();
    assert_eq!(vm.step()?.unwrap().action, Action::Skip);
    assert_eq!(vm.step()?.unwrap().action, Action::Branch(true));
    let step = vm.step()?.unwrap();
    assert_eq!(step.pc, source.find("case \"b\"").unwrap());
    assert_eq!(step.action, Action::SelectedCase(b"b".into()));
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$picked"), Some(&Value::Number(2.)));
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.)));
    Ok(())
}

#[test]
fn seeded_random_uses_the_guest_crt_sequence_and_zero_preserves_it() -> Result<()> {
    let ctx = context(b"\nchapter main { $a=Random(10); $zero=Random(0); $b=Random(100); }\n")?;
    let mut vm = Vm::new(&ctx);
    vm.variables.set_random_seed(1);
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$a"), Some(&Value::Number(1.)));
    assert_eq!(vm.variables.get(b"$zero"), Some(&Value::Number(0.)));
    assert_eq!(vm.variables.get(b"$b"), Some(&Value::Number(67.)));
    Ok(())
}

#[test]
fn active_frames_are_busy_across_processes_and_a_rebound_entry_retires_its_worker() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateProcess("old", 0, 0, 0, "F");
    Request("old",Start);
    Wait(1);
    F();
    CreateProcess("new", 0, 0, 0, "F");
    Wait(20);
    $before=$count;
    Request("new",Start);
}
function F() { Wait(10); $count += 1; }
function F() { $sibling=1; }
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    vm.advance_to(1)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$sibling"), Some(&Value::Number(1.)));
    assert_eq!(vm.next_deadline(), Some(21));
    vm.advance_to(21)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$before"), Some(&Value::Number(0.)));
    vm.advance_to(31)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$count"), Some(&Value::Number(1.)));
    Ok(())
}

#[test]
fn a_paused_process_keeps_its_stack_and_resumes_an_expired_wait() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateProcess("worker", 0, 0, 0, "Worker");
    Request("worker",Start);
    Wait(1);
    Request("worker",Pause);
    Wait(20);
    $before=$count;
    Request("worker",Resume);
}
function Worker() { $start+=1; Helper(); $count+=1; }
function Helper() { Wait(10); }
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    vm.advance_to(1)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.next_deadline(), Some(21));
    vm.advance_to(21)?;
    assert!(vm.variables.get(b"$count").is_none());
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$before"), Some(&Value::Number(0.)));
    assert_eq!(vm.variables.get(b"$start"), Some(&Value::Number(1.)));
    assert_eq!(vm.variables.get(b"$count"), Some(&Value::Number(1.)));
    Ok(())
}

#[test]
fn an_unresolved_process_entry_preserves_the_previous_scene_object() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateColor("same", 7, 0, 0, 8, 4, RED);
    CreateProcess("same", 0, 0, 0, "Missing");
    $continued=1;
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$continued"), Some(&Value::Number(1.)));
    assert_eq!(vm.scene().unwrap().rectangle(b"same").unwrap().priority, 7);
    Ok(())
}

#[test]
fn screen_textures_capture_each_statement_before_replacing_its_destination() -> Result<()> {
    use chaos_interpreter::scene::TextureSource;

    let ctx = context(
        br#"
chapter main {
    CreateColor("first", 1, 0, 0, 4, 1, RED);
    CreateColor("bottom", 1, 796, 599, 4, 1, BLUE);
    CreateTexture("first", 2, 0, 0, "SCREEN");
    CreateColor("tint", 3, 0, 0, 4, 1, #00ff0080);
    CreateTexture("second", 4, 0, 0, "SCREEN");
    Delete("tint");
    Delete("bottom");
    CreateTexture("file", 5, 0, 50, "screen");
}
"#,
    )?;
    let root = tempdir()?;
    fs::write(
        root.path().join("SCREEN"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    let scene = vm.scene().unwrap();
    assert!(scene.rectangles().is_empty());
    for (name, top) in [
        (b"first".as_slice(), [0, 0, 255, 255]),
        (b"second", [0, 127, 127, 255]),
    ] {
        let texture = scene.texture(name).unwrap();
        assert!(matches!(texture.source, TextureSource::Screen));
        let image = &texture.surface;
        assert_eq!((image.width, image.height, image.stride), (800, 600, 3200));
        assert_eq!(image.pixels.len(), 600 * 3200);
        assert!(!image.has_alpha);
        // Half-alpha green blended over red leaves alpha 191 on the canvas.
        // The native SCREEN copy keeps the blended RGB and sets alpha to 255.
        assert_eq!(&image.pixels[..4], &top);
        assert_eq!(&image.pixels[16..20], &[0, 0, 0, 255]);
        assert_eq!(image.pixels.last_chunk::<4>(), Some(&[255, 0, 0, 255]));
    }
    let file = scene.texture(b"file").unwrap();
    assert!(matches!(file.source, TextureSource::Asset(_)));
    assert_eq!((file.surface.width, file.surface.height), (3, 2));
    Ok(())
}

#[test]
fn break_inside_select_case_and_nested_loops_preserves_control_boundaries() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;

    // 1. break inside a case inside a while exits the while without jumping back to select end.
    let ctx = context(
        br#"
chapter main {
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    $run = 1;
    while ($run) {
        select {
            case a: { $hit = 1; break; }
            case b: { $b = 1; }
        }
        $after_select = 1;
    }
    $after_while = 1;
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    run_to_end(&mut vm)?;
    assert!(vm.waiting_for_choice());
    vm.click(Some((2, 2)));
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$hit"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$b"), None);
    assert_eq!(vm.variables.get(b"$after_select"), None);
    assert_eq!(vm.variables.get(b"$after_while"), Some(&Value::Number(1.0)));

    // 2. Shipped menu pattern (sys_menu.nss:163-220, sys_load.nss:241-289): a matched case
    //    clears select and falls through inside select, skipping later cases while executing
    //    trailing statements (including `if (!$run) { break; }` to exit the enclosing while).
    let ctx = context(
        br#"
chapter main {
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    $run = 1;
    while ($run) {
        select {
            case a: { $run = 0; }
            case b: { $b = 1; }
            if (!$run) { $exited_trailing = 1; break; }
            $trailing_passes += 1;
        }
        $after_select = 1;
    }
    $after_while = 1;
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    run_to_end(&mut vm)?;
    assert!(vm.waiting_for_choice());
    // Native `0x464FE0` executes the select body once on first entry before looping at `}` to block.
    assert_eq!(
        vm.variables.get(b"$trailing_passes"),
        Some(&Value::Number(1.0))
    );
    vm.click(Some((2, 2)));
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$b"), None);
    assert_eq!(
        vm.variables.get(b"$exited_trailing"),
        Some(&Value::Number(1.0))
    );
    // Second pass after `case a` took `break` before reaching `$trailing_passes += 1` or `$after_select`.
    assert_eq!(
        vm.variables.get(b"$trailing_passes"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$after_select"), None);
    assert_eq!(vm.variables.get(b"$after_while"), Some(&Value::Number(1.0)));

    // 3. break inside a while nested inside a case exits only that inner while; execution
    //    then falls through the rest of select, skipping later cases and running trailing code.
    //    A trailing break in a standalone select (sys_close.nss:78) is a native no-op.
    let ctx = context(
        br#"
chapter main {
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    select {
        case a: {
            while ($i < 3) {
                $i += 1;
                if ($i == 2) { break; }
            }
            $after_inner = 1;
        }
        case b: { $b = 1; }
        if ($after_inner) { $trailing_in_select = 1; break; }
    }
    $after_select = 1;
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    run_to_end(&mut vm)?;
    vm.click(Some((2, 2)));
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$i"), Some(&Value::Number(2.0)));
    assert_eq!(vm.variables.get(b"$after_inner"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$b"), None);
    assert_eq!(
        vm.variables.get(b"$trailing_in_select"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_select"),
        Some(&Value::Number(1.0))
    );

    // 4. Native `0x464FE0`: pre-case statements run immediately on first entry into `select`,
    //    so `if ($cancel) { break; }` exits select immediately without blocking while keeping
    //    an outer while intact, and a pre-case `while` break exits only that inner while.
    let ctx = context(
        br#"
chapter main {
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 1, 0, 0, 8, 8, WHITE);
    $run = 1;
    $cancel = 1;
    while ($run) {
        select {
            if ($cancel) { $cancelled = 1; break; }
            case a: { $a = 1; }
        }
        $after_select += 1;
        $run = 0;
    }
    select {
        if ($cancel) { break; }
        case a: { $a2 = 1; }
    }
    select {
        while ($k < 3) {
            $k += 1;
            if ($k == 2) { break; }
        }
        case a: { $a3 = 1; }
    }
    $done = 1;
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;
    // First two selects exited immediately via pre-case `break`; third select ran its pre-case
    // while loop to `$k == 2` and then parked at `}` waiting for choice `a`.
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.variables.get(b"$cancelled"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$after_select"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$k"), Some(&Value::Number(2.0)));
    vm.click(Some((2, 2)));
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$a"), None);
    assert_eq!(vm.variables.get(b"$a2"), None);
    assert_eq!(vm.variables.get(b"$a3"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn deleting_a_process_retires_its_worker_and_wakes_initializer_wait() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateProcess("p", 0, 0, 0, "Worker");
    Request("p", Start);
    Wait(5);
    Delete("p");
    Worker();
    $called_directly = 1;

    CreateProcess("killer", 0, 0, 0, "Killer");
    Request("killer", Start);
    CreateProcess("slow", 0, 0, 0, "SlowInit");
    $unblocked = 1;

    CreateProcess("selfrep", 0, 0, 0, "SelfReplace");
    Request("selfrep", Start);
    Wait(5);
    $done = 1;
}
function Worker() {
    $runs += 1;
    if ($runs == 1) { Wait(100); }
}
function Killer() {
    Wait(2);
    call_chapter @->KillSlow;
}
chapter KillSlow {
    Delete("slow");
}
function SlowInit() {
    Wait(100);
    begin:
    $slow_started = 1;
}
function SelfReplace() {
    call_chapter @->ReplaceSelf;
}
chapter ReplaceSelf {
    CreateProcess("selfrep", 0, 0, 0, "Noop");
    $replaced_self = 1;
}
function Noop() {
    $noop_init = 1;
    begin:
}
"#,
    )?;
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    for _ in 0..200 {
        if vm.step()?.is_some() {
            continue;
        }
        let Some(t) = vm.next_deadline() else {
            break;
        };
        vm.advance_to(t)?;
    }
    assert!(vm.position().is_none());
    assert_eq!(vm.variables.get(b"$runs"), Some(&Value::Number(2.0)));
    assert_eq!(
        vm.variables.get(b"$called_directly"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$unblocked"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$slow_started"), None);
    assert_eq!(vm.variables.get(b"$replaced_self"), None);
    assert_eq!(vm.variables.get(b"$noop_init"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn scene_and_process_image_sources_resolve_prefixed_named_images_and_vfs_files() -> Result<()> {
    use chaos_interpreter::scene::TextureSource;

    let ctx = context(
        br#"
chapter main {
    LoadImage("root_img", "art.jpg");
    SetAlias("root_img", "shared_art");
    // Native LoadImage (0x40A8C0) does not resolve named images.
    LoadImage("copy_named", "root_img");
    CreateTexture("from_copy_named", 1, 0, 0, "copy_named");

    // Raw source containing '/': CreateTexture checks named image first, CreateMask checks file first.
    CreateName("sub");
    LoadImage("sub/img.jpg", "SCREEN");
    CreateTexture("slash_tex", 2, 0, 0, "sub/img.jpg");
    CreateMask("slash_mask", 3, 0, 0, "sub/img.jpg", false);
    CreateColor("slash_mask/fill", 3, 0, 0, 4, 1, RED);

    CreateProcess("proc", 0, 0, 0, "Worker");
    Request("proc", Start);
    Wait(10);
    call_scene @->Visit;
    $done = 1;
}
function Worker() {
    LoadImage("art", "art.jpg");
    CreateTexture("from_named", 1, 0, 0, "art");
    CreateMask("mask", 2, 0, 0, "art", false);
    CreateColor("mask/fill", 2, 0, 0, 3, 2, RED);
    // Native DrawTransition (0x440440) loads files only (not named images) and skips gallery hook.
    DrawTransition("from_named", 100, 0, 1000, 100, null, "art", false);
    DrawTransition("from_named", 100, 0, 1000, 100, null, "bg_mask.jpg", false);
    CreateMask("bg_mask_node", 2, 0, 0, "bg_mask.jpg", false);
    CreateTexture("from_file", 3, 0, 0, "art.jpg");
    CreateTexture("from_alias", 4, 0, 0, "@shared_art");
    CreateTexture("from_screen", 5, 0, 0, "SCREEN");
    $worker_done = 1;
}
scene Visit {
    LoadImage("art", "art.jpg");
    CreateTexture("from_named", 6, 0, 0, "art");
    CreateMask("mask", 7, 0, 0, "art", false);
    CreateColor("mask/fill", 7, 0, 0, 3, 2, BLUE);
    DrawTransition("from_named", 50, 0, 1000, 100, null, "art", false);
    $no_named_trans = 1;
    DrawTransition("from_named", 50, 0, 1000, 100, null, "art.jpg", false);
    $file_trans = 1;
    DrawTransition("from_named", 50, 0, 1000, 100, null, "NULL", false);
    $null_trans = 1;
}
"#,
    )?;
    let root = tempdir()?;
    let jpg = include_bytes!("../fixtures/three_by_two.jpg");
    fs::write(root.path().join("art.jpg"), jpg)?;
    fs::write(root.path().join("bg_mask.jpg"), jpg)?;
    fs::create_dir(root.path().join("sub"))?;
    fs::write(root.path().join("sub/img.jpg"), jpg)?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut checkpoints = 0;
    for _ in 0..250 {
        if let Some(step) = vm.step()? {
            if let Action::Assign(k, _) = &step.action {
                let scene = vm.scene().unwrap();
                match k.as_slice() {
                    b"$no_named_trans" => {
                        assert!(scene.texture(b"Visit/from_named").is_some());
                        assert_eq!(scene.action_left(b"Visit/from_named", b"DrawTransition"), 0);
                        checkpoints += 1;
                    }
                    b"$file_trans" => {
                        assert_eq!(
                            scene.action_left(b"Visit/from_named", b"DrawTransition"),
                            50
                        );
                        checkpoints += 1;
                    }
                    b"$null_trans" => {
                        assert_eq!(scene.action_left(b"Visit/from_named", b"DrawTransition"), 0);
                        checkpoints += 1;
                    }
                    _ => {}
                }
            }
            continue;
        }
        let Some(t) = vm.next_deadline() else {
            break;
        };
        vm.advance_to(t)?;
    }
    assert_eq!(checkpoints, 3);
    assert_eq!(vm.variables.get(b"$worker_done"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    let scene = vm.scene().unwrap();
    assert!(scene.texture(b"from_copy_named").is_none());
    // CreateTexture with '/' picked the 800x600 SCREEN named image; CreateMask picked the 3x2 file.
    let slash_tex = scene.texture(b"slash_tex").unwrap();
    assert!(matches!(slash_tex.source, TextureSource::Screen));
    assert_eq!(
        (slash_tex.surface.width, slash_tex.surface.height),
        (800, 600)
    );
    let mask_sizes: Vec<_> = scene
        .layers()
        .iter()
        .filter_map(|l| l.mask.map(|m| (m.destination.width, m.destination.height)))
        .collect();
    assert_eq!(mask_sizes, vec![(3, 2), (3, 2)]);
    let named = scene.texture(b"proc/from_named").unwrap();
    let file = scene.texture(b"proc/from_file").unwrap();
    let alias = scene.texture(b"proc/from_alias").unwrap();
    let shot = scene.texture(b"proc/from_screen").unwrap();
    assert_eq!((named.surface.width, named.surface.height), (3, 2));
    assert_eq!((file.surface.width, file.surface.height), (3, 2));
    assert_eq!((alias.surface.width, alias.surface.height), (3, 2));
    assert!(matches!(shot.source, TextureSource::Screen));
    assert_eq!(scene.action_left(b"proc/from_named", b"DrawTransition"), 90);
    Ok(())
}

#[test]
fn zero_delta_tweens_match_native_wait_semantics() -> Result<()> {
    let ctx = context(
        br#"
chapter main {
    CreateColor("box", 1, 10, 20, 4, 2, WHITE);
    CreateSound("bgm", SILENT, "unused");
    // Fade (0x43F7B3) and SetVolume (0x460B52) complete immediately when from == to.
    Fade("box", 200, 1000, null, true);
    SetVolume("bgm", 200, 1000, null);
    $after_instant = 1;
    // Move (0x43E1FA), Zoom (0x43FA04), and DrawTransition (0x44080F) wait for duration > 0 even when from == to.
    Move("box", 100, @0, @0, null, true);
    $after_move = 1;
    Zoom("box", 150, 1000, 1000, null, true);
    $after_zoom = 1;
    DrawTransition("box", 120, 500, 500, 100, null, "art.jpg", true);
    $done = 1;
}
"#,
    )?;
    let root = tempdir()?;
    fs::write(
        root.path().join("art.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let mut vm = Vm::with_vfs(&ctx, vfs);

    // Instant Fade and SetVolume do not suspend; Move parks at t = 100.
    run_to_end(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$after_instant"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(vm.variables.get(b"$after_move"), None);
    assert_eq!(vm.next_deadline(), Some(100));

    vm.advance_to(100)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$after_move"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$after_zoom"), None);
    assert_eq!(vm.next_deadline(), Some(250));

    vm.advance_to(250)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$after_zoom"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$done"), None);
    assert_eq!(vm.next_deadline(), Some(370));

    vm.advance_to(370)?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert!(vm.position().is_none());
    Ok(())
}

#[test]
fn vm_and_scene_are_static_and_outlive_script_context_and_vfs_handles() -> Result<()> {
    use chaos_interpreter::scene::{Scene, Texture, TextureArgs, TextureSource};
    use std::path::Path;

    fn assert_static<T: 'static>() {}
    assert_static::<Scene>();
    assert_static::<Texture>();
    assert_static::<TextureSource>();
    assert_static::<Vm>();

    fn build_scene(root: &Path) -> Result<Scene> {
        let vfs = Vfs::mount(root)?;
        Ok(Scene::new(vfs))
    }

    fn build_vm(root: &Path) -> Result<Vm> {
        let vfs = Vfs::mount(root)?;
        let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
        Ok(Vm::with_vfs(&ctx, vfs))
    }

    fn build_inspector(root: &Path) -> Result<Vm> {
        let vfs = Vfs::mount(root)?;
        let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
        Ok(Vm::new(&ctx))
    }

    let root = tempdir()?;
    fs::write(
        root.path().join("art.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    fs::write(root.path().join("bgm.ogg"), b"OggSsynthetic")?;
    fs::write(
        root.path().join("root.nss"),
        br#"
chapter main {
    CreateTexture("pic", 1, 0, 0, "art.jpg");
    CreateSound("song", BGM, "bgm");
    call_chapter child.nss;
}
"#,
    )?;
    fs::write(
        root.path().join("child.nss"),
        b"\nchapter main { $from_child = 42; }\n",
    )?;

    // Scene owns Arc<Vfs> and continues loading assets after the mount handle is gone.
    let mut scene = build_scene(root.path())?;
    scene.execute_command(b"LoadImage", &[b"named".into(), b"art.jpg".into()])?;
    scene.execute_command(
        b"CreateMask",
        &[
            b"masked".into(),
            b"1".into(),
            b"0".into(),
            b"0".into(),
            b"named".into(),
            b"false".into(),
        ],
    )?;
    assert_eq!(scene.layers().len(), 0);

    // Script-only Vm::new clones Arc<ScriptFile>s and outlives ScriptContext.
    let mut inspector = build_inspector(root.path())?;
    assert_eq!(
        inspector.step()?.unwrap().action,
        Action::CreateTexture(TextureArgs {
            name: b"pic".into(),
            priority: b"1".into(),
            x: b"0".into(),
            y: b"0".into(),
            source: b"art.jpg".into(),
        })
    );

    // Full Vm::with_vfs outlives both ScriptContext and the local Arc<Vfs>, resolves external
    // chapters and textures, and yields a Send + 'static sound Asset usable on another thread.
    let mut vm = build_vm(root.path())?;
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$from_child"), Some(&Value::Number(42.0)));
    let scene = vm.scene().unwrap();
    assert_eq!(
        (
            scene.texture(b"pic").unwrap().surface.width,
            scene.texture(b"pic").unwrap().surface.height
        ),
        (3, 2)
    );
    let sound_asset = vm
        .sounds()
        .unwrap()
        .get(b"song")
        .unwrap()
        .asset
        .clone()
        .unwrap();
    drop(vm);
    let bytes = std::thread::spawn(move || sound_asset.read_all())
        .join()
        .expect("sound asset thread panicked")?;
    assert_eq!(bytes, b"OggSsynthetic");
    Ok(())
}

#[test]
fn vm_with_host_wires_audio_clock_and_eval_context_intrinsics() -> Result<()> {
    use chaos_interpreter::host::{DisplayProfile, HeadlessHost, Host, HostRequest, WallDateTime};
    use chaos_interpreter::sound::{AudioBackend, Category, Playback, SoundId, SoundSource};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;

    #[derive(Debug, PartialEq, Eq)]
    enum AudioEvent {
        Create(SoundId, Category),
        Remove(SoundId),
        Playback(SoundId, Playback),
        Volume(SoundId, i32),
        Loop(SoundId, bool),
        LoopPoint(SoundId, i32, i32),
        CategoryGain(Category, bool, i32),
    }

    struct MockAudio {
        events: Rc<RefCell<Vec<AudioEvent>>>,
        amplitudes: Rc<RefCell<HashMap<SoundId, u32>>>,
    }

    impl AudioBackend for MockAudio {
        fn create(&mut self, id: SoundId, src: &SoundSource) -> Result<()> {
            self.events
                .borrow_mut()
                .push(AudioEvent::Create(id, src.category));
            Ok(())
        }
        fn remove(&mut self, id: SoundId) {
            self.events.borrow_mut().push(AudioEvent::Remove(id));
        }
        fn set_playback(&mut self, id: SoundId, p: Playback) {
            self.events.borrow_mut().push(AudioEvent::Playback(id, p));
        }
        fn set_volume(&mut self, id: SoundId, vol: i32) {
            self.events.borrow_mut().push(AudioEvent::Volume(id, vol));
        }
        fn set_loop(&mut self, id: SoundId, looping: bool) {
            self.events.borrow_mut().push(AudioEvent::Loop(id, looping));
        }
        fn set_loop_point(&mut self, id: SoundId, start_ms: i32, end_ms: i32) {
            self.events
                .borrow_mut()
                .push(AudioEvent::LoopPoint(id, start_ms, end_ms));
        }
        fn set_category_gain(&mut self, cat: Category, enabled: bool, vol: i32) {
            self.events
                .borrow_mut()
                .push(AudioEvent::CategoryGain(cat, enabled, vol));
        }
        fn amplitude(&self, id: SoundId) -> u32 {
            self.amplitudes.borrow().get(&id).copied().unwrap_or(0)
        }
    }

    struct RecordingHost {
        inner: HeadlessHost,
        requests: Rc<RefCell<Vec<HostRequest>>>,
    }

    impl Host for RecordingHost {
        fn wall_datetime(&self) -> WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.inner.set_guest_time_ms(ms);
        }
        fn audio(&self) -> &dyn AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn AudioBackend {
            self.inner.audio_mut()
        }
        fn save_exists(&self, slot: u32) -> bool {
            self.inner.save_exists(slot)
        }
        fn delete_save(&mut self, slot: u32) -> Result<()> {
            self.inner.delete_save(slot)
        }
        fn read_user_file(&self, path: &[u8]) -> Result<Option<Vec<u8>>> {
            self.inner.read_user_file(path)
        }
        fn write_user_file(&mut self, path: &[u8], bytes: &[u8]) -> Result<()> {
            self.inner.write_user_file(path, bytes)
        }
        fn display_profile(&self) -> DisplayProfile {
            self.inner.display_profile()
        }
        fn on_request(&mut self, request: HostRequest) {
            self.requests.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let root = tempdir()?;
    let sub = root.path().join("sub");
    fs::create_dir(&sub)?;
    fs::write(
        root.path().join("art.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    // CP932 bytes 83 5C 83 41 decode to "ソア" (0x5C trail byte must not split ModuleFileName).
    let mut main_script = Vec::new();
    main_script.extend_from_slice(
        br#"
chapter main {
    $t_unix = Time();
    $t_ms0 = MilliTime();
    $hal = EnableDirect3DHAL();
    $mod_root = ModuleFileName();
    $save_yes = ExistSave(7);
    $save_no = ExistSave(8);
    $save_neg = ExistSave(-1);
    $file_text = ReadFile("memo.txt");
    $file_long = ReadFile("long.txt");
    $file_missing = ReadFile("absent.txt");
    $trunc_pos = Integer(2.9);
    $trunc_neg = Integer(-2.9);

    CreateTexture("pic", 1, 0, 0, "art.jpg");
    $img_w = ImageHorizon("pic");
    $img_h = ImageVertical("pic");
    $img_missing = ImageHorizon("none");

    CreateSound("bgm", SILENT, "unused");
    Request("bgm", Play);
    SetLoop("bgm", true);
    SetLoopPoint("bgm", 100, 900);
    SetVolume("bgm", 200, 500, NULL);
    Fade("pic", 100, 0, null, false);
    Wait(40);
    $t_ms40 = MilliTime();
    $rem = RemainTime("pic");
    $dur = DurationTime("pic");
    $pass = PassageTime("pic");
    $amp = SoundAmplitude("bgm");
    $amp_missing = SoundAmplitude("none");

    call_scene @->Scoped;
    call_chapter "sub/"#,
    );
    main_script.extend_from_slice(b"\x83\x5c\x83\x41");
    main_script.extend_from_slice(
        br#".nss";
    CreateChoice("btn");
    CreateColor("btn/MouseUsual/hit", 1, 0, 0, 20, 20, WHITE);
    CreateSound("btn/MouseOver/se", SILENT, "unused");
    CreateSound("btn/MouseClick/se", SILENT, "unused");
    select {
        case btn: { $clicked = 1; }
    }
    Delete("bgm");
    $done = 1;
}
scene Scoped {
    CreateColor("box", 2, 0, 0, 12, 6, WHITE);
    $scoped_w = ImageHorizon("box");
    $scoped_h = ImageVertical("box");
}
"#,
    );
    fs::write(root.path().join("main.nss"), &main_script)?;
    fs::write(
        sub.join("ソア.nss"),
        br#"
chapter main {
    $mod_cp932 = ModuleFileName();
    CreateSound("child_se", SILENT, "unused");
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let events = Rc::new(RefCell::new(Vec::new()));
    let amplitudes = Rc::new(RefCell::new(HashMap::new()));
    let requests = Rc::new(RefCell::new(Vec::new()));

    let mut headless = HeadlessHost::new()
        .with_unix_time_secs(1_700_000_000)
        .with_audio(Box::new(MockAudio {
            events: Rc::clone(&events),
            amplitudes: Rc::clone(&amplitudes),
        }));
    headless.saves.insert(7);
    headless
        .files
        .insert(b"memo.txt".to_vec(), b"hello world".to_vec());
    headless.files.insert(b"long.txt".to_vec(), vec![b'X'; 700]);

    let mut vm = Vm::with_host(
        &ctx,
        vfs,
        Box::new(RecordingHost {
            inner: headless,
            requests: Rc::clone(&requests),
        }),
    );

    // Run until Wait(40), then populate amplitude for the created sound and advance clock.
    run_to_end(&mut vm)?;
    assert_eq!(vm.next_deadline(), Some(40));
    let bgm_id = vm
        .scene()
        .unwrap()
        .sound_id(chaos_interpreter::scene::SceneScope::ROOT, b"bgm")
        .unwrap();
    amplitudes.borrow_mut().insert(bgm_id, 4321);

    vm.advance_to(40)?;
    assert_eq!(vm.host().milli_time_ms(), 40);
    run_to_end(&mut vm)?;
    assert!(vm.waiting_for_choice());
    let hover_se_id = vm
        .scene()
        .unwrap()
        .sound_id(
            chaos_interpreter::scene::SceneScope::ROOT,
            b"btn/MouseOver/se",
        )
        .unwrap();
    let click_se_id = vm
        .scene()
        .unwrap()
        .sound_id(
            chaos_interpreter::scene::SceneScope::ROOT,
            b"btn/MouseClick/se",
        )
        .unwrap();
    // Pointer hover and confirm route choice sound playback through `self.host.audio_mut()`.
    vm.pointer(Some((5, 5)));
    vm.confirm();
    run_to_end(&mut vm)?;
    assert!(vm.position().is_none());
    assert_eq!(vm.variables.get(b"$clicked"), Some(&Value::Number(1.0)));

    assert_eq!(
        vm.variables.get(b"$t_unix"),
        Some(&Value::Number(1_700_000_000.0))
    );
    assert_eq!(vm.variables.get(b"$t_ms0"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$t_ms40"), Some(&Value::Number(40.0)));
    assert_eq!(vm.variables.get(b"$hal"), Some(&Value::Number(1.0)));
    assert_eq!(
        vm.variables.get(b"$mod_root"),
        Some(&Value::Text(b"main.nss".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"$mod_cp932"),
        Some(&Value::Text(b"\x83\x5c\x83\x41.nss".to_vec()))
    );
    assert_eq!(vm.variables.get(b"$save_yes"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$save_no"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$save_neg"), Some(&Value::Number(0.0)));
    assert_eq!(
        vm.variables.get(b"$file_text"),
        Some(&Value::Text(b"hello world".to_vec()))
    );
    assert_eq!(
        vm.variables.get(b"$file_long"),
        Some(&Value::Text(vec![b'X'; 512]))
    );
    assert_eq!(
        vm.variables.get(b"$file_missing"),
        Some(&Value::Text(Vec::new()))
    );
    assert_eq!(vm.variables.get(b"$trunc_pos"), Some(&Value::Number(2.0)));
    assert_eq!(vm.variables.get(b"$trunc_neg"), Some(&Value::Number(-2.0)));
    assert_eq!(vm.variables.get(b"$img_w"), Some(&Value::Number(3.0)));
    assert_eq!(vm.variables.get(b"$img_h"), Some(&Value::Number(2.0)));
    assert_eq!(vm.variables.get(b"$img_missing"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$scoped_w"), Some(&Value::Number(12.0)));
    assert_eq!(vm.variables.get(b"$scoped_h"), Some(&Value::Number(6.0)));
    assert_eq!(vm.variables.get(b"$rem"), Some(&Value::Number(60.0)));
    assert_eq!(vm.variables.get(b"$dur"), Some(&Value::Number(100.0)));
    assert_eq!(vm.variables.get(b"$pass"), Some(&Value::Number(40.0)));
    assert_eq!(vm.variables.get(b"$amp"), Some(&Value::Number(4321.0)));
    assert_eq!(vm.variables.get(b"$amp_missing"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));

    // Verify Scene routed all audio mutations (create, play, loop, loop point, timed volume,
    // external chapter drop_manager removal, and explicit Delete removal) to `self.host.audio_mut()`.
    let recorded = events.borrow();
    assert!(recorded.contains(&AudioEvent::Create(bgm_id, Category::Silent)));
    assert!(recorded.contains(&AudioEvent::Playback(bgm_id, Playback::Playing)));
    assert!(recorded.contains(&AudioEvent::Loop(bgm_id, true)));
    assert!(recorded.contains(&AudioEvent::LoopPoint(bgm_id, 100, 900)));
    assert!(recorded.contains(&AudioEvent::Volume(bgm_id, 900)));
    assert!(recorded.contains(&AudioEvent::Playback(hover_se_id, Playback::Playing)));
    assert!(recorded.contains(&AudioEvent::Playback(click_se_id, Playback::Playing)));
    assert!(recorded.contains(&AudioEvent::Remove(bgm_id)));
    // Child chapter's sound was created and then removed when `drop_manager` ran on chapter return.
    let child_creates = recorded
        .iter()
        .filter(|e| {
            matches!(
                e,
                AudioEvent::Create(id, _)
                    if *id != bgm_id && *id != hover_se_id && *id != click_se_id
            )
        })
        .count();
    let child_removes = recorded
        .iter()
        .filter(|e| {
            matches!(
                e,
                AudioEvent::Remove(id)
                    if *id != bgm_id && *id != hover_se_id && *id != click_se_id
            )
        })
        .count();
    assert_eq!((child_creates, child_removes), (1, 1));
    assert!(requests.borrow().is_empty());
    Ok(())
}

#[test]
fn transactional_system_hooks_dispatch_audio_and_host_requests_only_on_commit() -> Result<()> {
    use chaos_interpreter::host::{DisplayProfile, HeadlessHost, Host, HostRequest, WallDateTime};
    use chaos_interpreter::sound::{AudioBackend, Category};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct GainRecorder {
        gains: Rc<RefCell<Vec<(Category, bool, i32)>>>,
    }

    impl AudioBackend for GainRecorder {
        fn set_category_gain(&mut self, cat: Category, enabled: bool, vol: i32) {
            self.gains.borrow_mut().push((cat, enabled, vol));
        }
    }

    struct HookHost {
        inner: HeadlessHost,
        requests: Rc<RefCell<Vec<HostRequest>>>,
    }

    impl Host for HookHost {
        fn wall_datetime(&self) -> WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.inner.set_guest_time_ms(ms);
        }
        fn audio(&self) -> &dyn AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn AudioBackend {
            self.inner.audio_mut()
        }
        fn save_exists(&self, slot: u32) -> bool {
            self.inner.save_exists(slot)
        }
        fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
            self.inner.write_save(slot, bytes)
        }
        fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
            self.inner.read_save(slot)
        }
        fn delete_save(&mut self, slot: u32) -> Result<()> {
            self.inner.delete_save(slot)
        }
        fn display_profile(&self) -> DisplayProfile {
            self.inner.display_profile()
        }
        fn on_request(&mut self, request: HostRequest) {
            self.requests.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    #SYSTEM_sound_bgm = false;
    #SYSTEM_sound_volume_bgm = 1500;
    #SYSTEM_sound_volume_bgm = -25;
    $SYSTEM_sound_se = true;
    #SYSTEM_sound_volume_se = 600;
    $SYSTEM_sound_voice = 0;
    #SYSTEM_sound_volume_voice = 350;
    if (($SYSTEM_sound_volume_se += 100) > 0) {
        $SYSTEM_window_full = 1;
        $SYSTEM_window_full = 1;
        $SYSTEM_window_full = 0;
    }
    $SYSTEM_show_cursor = 0;
    $SYSTEM_video_aspect_fixed = 2;
    $SYSTEM_video_aspect_fixed = 9;
    #SYSTEM_loading_image_x = 1280;
    $SYSTEM_unknown_custom = "ignored";
    $SYSTEM_skip = 1;
    $SYSTEM_skip_lock = 1;
    $SYSTEM_text_speed = 500;
    $fail = ($SYSTEM_sound_bgm += 1) + (1 / 0);
}
"#,
    )?;

    let gains = Rc::new(RefCell::new(Vec::new()));
    let requests = Rc::new(RefCell::new(Vec::new()));
    let headless = HeadlessHost::new().with_audio(Box::new(GainRecorder {
        gains: Rc::clone(&gains),
    }));
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HookHost {
            inner: headless,
            requests: Rc::clone(&requests),
        }),
    );

    // Raw Variables::set seeding must NOT emit hooks.
    vm.variables.set(b"#SYSTEM_sound_bgm", Value::Number(0.0))?;
    vm.variables
        .set(b"$SYSTEM_window_full", Value::Number(1.0))?;
    assert!(gains.borrow().is_empty());
    assert!(requests.borrow().is_empty());
    assert!(vm.system().sound_bgm);
    assert!(!vm.system().window_full);

    // Execute up to the failing division-by-zero statement.
    let err = loop {
        match vm.step() {
            Ok(Some(_)) => continue,
            Ok(None) => anyhow::bail!("expected failing expression"),
            Err(err) => break err,
        }
    };
    assert!(format!("{err:#}").contains("division by zero"));

    // Verify exact committed audio category gain calls (and zero from the failed expression).
    assert_eq!(
        *gains.borrow(),
        vec![
            (Category::Bgm, false, 1000),
            (Category::Bgm, false, 1000), // 1500 clamped to 1000
            (Category::Bgm, false, 0),    // -25 clamped to 0
            (Category::Se, true, 1000),
            (Category::Se, true, 600),
            (Category::Voice, false, 1000),
            (Category::Voice, false, 350),
            // `$SYSTEM_sound_volume_se += 100` inside `if (...)` started from 0 in `$` table -> 100.
            (Category::Se, true, 100),
        ]
    );
    // Verify deduplicated SetFullscreen + SetCursorVisible + SetVideoAspectMode (mode 9 -> reset 0).
    assert_eq!(
        *requests.borrow(),
        vec![
            HostRequest::SetFullscreen(true),
            HostRequest::SetFullscreen(false),
            HostRequest::SetCursorVisible(false),
            HostRequest::SetVideoAspectMode(2),
            HostRequest::SetVideoAspectMode(0),
        ]
    );
    assert_eq!(
        vm.variables.get(b"$SYSTEM_video_aspect_fixed"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"#SYSTEM_loading_image_x"),
        Some(&Value::Number(1280.0))
    );
    assert_eq!(vm.system().skip, 0);
    assert!(vm.system().skip_lock);
    assert!(!vm.system().show_cursor);
    assert!(!vm.system().break_play_movie);
    assert_eq!(vm.system().text_speed, 0.5);
    assert!(vm.variables.get(b"$fail").is_none());
    // Failed expression must not have mutated `$SYSTEM_sound_bgm`.
    assert!(vm.variables.get(b"$SYSTEM_sound_bgm").is_none());

    // Direct3D HAL disabled rejects `SYSTEM_video_aspect_fixed = 1` without emitting a request,
    // and failing compound expressions park without emitting hooks.
    let hal_ctx = context(
        br#"
chapter main {
    $hal = EnableDirect3DHAL();
    $SYSTEM_video_aspect_fixed = 1;
    $park = ($SYSTEM_window_full += 1) + (1 / 0);
}
"#,
    )?;
    let hal_requests = Rc::new(RefCell::new(Vec::new()));
    let mut hal_vm = Vm::with_host(
        &hal_ctx,
        Arc::clone(&vfs),
        Box::new(HookHost {
            inner: HeadlessHost::new().with_display_profile(DisplayProfile {
                direct3d_hal: false,
                ..DisplayProfile::default()
            }),
            requests: Rc::clone(&hal_requests),
        }),
    );
    hal_vm.step()?.unwrap(); // $hal = EnableDirect3DHAL()
    hal_vm.step()?.unwrap(); // $SYSTEM_video_aspect_fixed = 1
    let div_err = format!("{:#}", hal_vm.step().unwrap_err());
    assert!(div_err.contains("division by zero"), "{div_err}");
    assert_eq!(hal_vm.variables.get(b"$hal"), Some(&Value::Number(0.0)));
    assert_eq!(
        hal_vm.variables.get(b"$SYSTEM_video_aspect_fixed"),
        Some(&Value::Number(0.0))
    );
    assert!(hal_vm.variables.get(b"$SYSTEM_window_full").is_none());
    assert!(hal_requests.borrow().is_empty());

    // Full common variable table rolls back `#SYSTEM_window_full = 1` with zero host requests.
    let full_ctx = context(b"\nchapter main { #SYSTEM_window_full = 1; }\n")?;
    let full_requests = Rc::new(RefCell::new(Vec::new()));
    let mut full_vm = Vm::with_host(
        &full_ctx,
        vfs,
        Box::new(HookHost {
            inner: HeadlessHost::new(),
            requests: Rc::clone(&full_requests),
        }),
    );
    let remaining = 2048 - full_vm.variables.common_entries().len();
    for i in 0..remaining {
        full_vm
            .variables
            .set(format!("#fill{i}").as_bytes(), Value::Number(0.0))?;
    }
    let full_err = format!("{:#}", full_vm.step().unwrap_err());
    assert!(full_err.contains("NSS variable table full"), "{full_err}");
    assert!(full_vm.variables.get(b"#SYSTEM_window_full").is_none());
    assert!(full_requests.borrow().is_empty());
    Ok(())
}

#[test]
fn command_table_public_api_covers_all_81_commands_and_modes() {
    use chaos_interpreter::script::vm::{
        lookup_command, ArgMode, CommandId, CommandStatus, COMMANDS,
    };

    assert_eq!(COMMANDS.len(), 81);
    let dt = lookup_command(b"DateTime").unwrap();
    assert_eq!(dt.id, CommandId::DateTime);
    assert_eq!(dt.status, CommandStatus::Implemented);
    assert_eq!(dt.args, &[ArgMode::OutVar; 6]);
    assert!(COMMANDS
        .iter()
        .all(|spec| spec.status == CommandStatus::Implemented));

    let bm = lookup_command(b"BezierMove").unwrap();
    assert_eq!(bm.id, CommandId::BezierMove);
    assert_eq!(
        bm.args,
        &[
            ArgMode::Target,
            ArgMode::Ordinary,
            ArgMode::PointList,
            ArgMode::Ordinary,
            ArgMode::Ordinary,
        ]
    );

    let sb = lookup_command(b"SetScrollbar").unwrap();
    assert_eq!(sb.args, &[ArgMode::Target, ArgMode::Target]);

    let cs = lookup_command(b"ClearScore").unwrap();
    assert_eq!(cs.status, CommandStatus::Implemented);
    assert_eq!(cs.args, &[ArgMode::Ordinary]);
}

#[test]
fn backlog_commands_and_intrinsics_round_trip() -> Result<()> {
    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    $init_en = EnableBacklog();
    $init_row = BacklogRow();
    $init_line = BacklogLine();
    SetBacklog("hello", "null", "cls");
    SetBacklog("12345678901234567890123456789012345", "voice/01", "takumi");
    $rows_after = BacklogRow();
    ClearBacklog();
    $rows_cleared = BacklogRow();
    $en_cleared = EnableBacklog();
    $line_cleared = BacklogLine();
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    vm.backlog.set_enabled(true);
    vm.backlog.set_lines(4);
    run_to_end(&mut vm)?;

    assert_eq!(vm.variables.get(b"$init_en"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$init_row"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$init_line"), Some(&Value::Number(4.0)));
    // "hello" = 1 row; 35 chars wraps at word_in_row=30 into 2 rows -> total 3 rows.
    assert_eq!(vm.variables.get(b"$rows_after"), Some(&Value::Number(3.0)));
    assert_eq!(
        vm.variables.get(b"$rows_cleared"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(vm.variables.get(b"$en_cleared"), Some(&Value::Number(0.0)));
    assert_eq!(
        vm.variables.get(b"$line_cleared"),
        Some(&Value::Number(0.0))
    );
    assert!(vm.backlog.is_empty());
    Ok(())
}

#[test]
fn standalone_action_waits_cover_masks_timeouts_movies_and_processes() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    CreateColor("box", 1, 0, 0, 8, 8, WHITE);
    Fade("box", 100, 0, null, false);
    // WaitMove ignores active Fade and resumes immediately.
    WaitMove("box", null);
    $after_wait_move = MilliTime();
    // WaitFade with bounded timeout stops at 40ms.
    WaitFade("box", 40);
    $after_wait_fade_bounded = MilliTime();
    // WaitPlay checks aggregate actions: the remaining 60ms Fade keeps it suspended.
    WaitPlay("box", null);
    $after_wait_play = MilliTime();
    // Zero timeout / false never suspends even when an action is running.
    Move("box", 500, 10, 20, null, false);
    WaitMove("box", 0);
    $after_zero = MilliTime();
    WaitAction("box", false);
    $after_false = MilliTime();
    WaitMove("box", true);
    $after_move_done = MilliTime();

    // WaitZoom ignores active Fade, respects bounded timeouts, and waits for Zoom completion.
    Fade("box", 200, 1000, null, false);
    WaitZoom("box", null);
    $after_wait_zoom_idle = MilliTime();
    Zoom("box", 100, 2000, 2000, null, false);
    WaitZoom("box", 40);
    $after_wait_zoom_bounded = MilliTime();
    WaitZoom("box", null);
    $after_wait_zoom_done = MilliTime();
    // WaitRotate and WaitShake execute as implemented standalone wait handlers.
    WaitRotate("box", null);
    WaitShake("box", null);
    $after_wait_rotate_shake = MilliTime();
    WaitFade("box", null);

    // WaitAction on a non-looping Movie waits until EOF (200ms movie sampled every 32ms -> 224ms).
    CreateMovie("m", 10, 0, 0, false, false, "clip.nut");
    Request("m", Play);
    WaitAction("m", null);
    $after_movie = MilliTime();

    // WaitAction on a Process worker waits until the worker finishes without spinning.
    CreateProcess("w", 0, 0, 0, "Worker");
    Request("w", Start);
    WaitAction("w", null);
    $after_worker = MilliTime();
}
function Worker() {
    Wait(250);
    $worker_ran = 1;
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    for _ in 0..2000 {
        if vm.step()?.is_some() {
            continue;
        }
        let Some(deadline) = vm.next_deadline() else {
            break;
        };
        vm.advance_to(deadline)?;
    }
    assert!(vm.position().is_none());
    assert_eq!(
        vm.variables.get(b"$after_wait_move"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wait_fade_bounded"),
        Some(&Value::Number(40.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wait_play"),
        Some(&Value::Number(100.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_zero"),
        Some(&Value::Number(100.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_false"),
        Some(&Value::Number(100.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_move_done"),
        Some(&Value::Number(600.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wait_zoom_idle"),
        Some(&Value::Number(600.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wait_zoom_bounded"),
        Some(&Value::Number(640.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wait_zoom_done"),
        Some(&Value::Number(700.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_wait_rotate_shake"),
        Some(&Value::Number(700.0))
    );
    // WaitFade finishes the 200ms fade at t=800; 200ms movie starts at t=800 -> finishes at 1024ms.
    assert_eq!(
        vm.variables.get(b"$after_movie"),
        Some(&Value::Number(1024.0))
    );
    assert_eq!(vm.variables.get(b"$worker_ran"), Some(&Value::Number(1.0)));
    // Worker ran 250ms starting at 1024 -> finished at 1274ms.
    assert_eq!(
        vm.variables.get(b"$after_worker"),
        Some(&Value::Number(1274.0))
    );
    Ok(())
}

#[test]
fn reset_and_exit_emit_host_requests_and_halt_vm() -> Result<()> {
    use chaos_interpreter::host::{HeadlessHost, Host, HostRequest};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct ReqHost {
        inner: HeadlessHost,
        requests: Rc<RefCell<Vec<HostRequest>>>,
    }
    impl Host for ReqHost {
        fn wall_datetime(&self) -> chaos_interpreter::host::WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn audio(&self) -> &dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn chaos_interpreter::sound::AudioBackend {
            self.inner.audio_mut()
        }
        fn on_request(&mut self, request: HostRequest) {
            self.requests.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    for (cmd, expected) in [
        ("Reset()", HostRequest::Reset),
        ("Exit()", HostRequest::Exit),
    ] {
        let script = format!("\nchapter main {{ $before = 1; {cmd}; $after = 2; }}\n");
        let ctx = context(script.as_bytes())?;
        let requests = Rc::new(RefCell::new(Vec::new()));
        let mut vm = Vm::with_host(
            &ctx,
            Arc::clone(&vfs),
            Box::new(ReqHost {
                inner: HeadlessHost::new(),
                requests: Rc::clone(&requests),
            }),
        );
        run_to_end(&mut vm)?;
        assert_eq!(vm.variables.get(b"$before"), Some(&Value::Number(1.0)));
        assert!(vm.variables.get(b"$after").is_none());
        assert!(vm.position().is_none());
        assert_eq!(*requests.borrow(), vec![expected]);
    }
    Ok(())
}

#[test]
fn prologue_setup_present_process_gallery_window_vertex_pan_frequency() -> Result<()> {
    let root = tempdir()?;
    fs::create_dir_all(root.path().join("cg/bg"))?;
    fs::create_dir_all(root.path().join("cg/sys"))?;
    let jpg = include_bytes!("../fixtures/three_by_two.jpg");
    fs::write(root.path().join("cg/bg/bg001_test.jpg"), jpg)?;
    fs::write(root.path().join("cg/ev999.JPG"), jpg)?;
    fs::write(root.path().join("cg/BG_upper.jpg"), jpg)?;
    fs::write(root.path().join("cg/sys/logo.jpg"), jpg)?;
    fs::write(root.path().join("rain.ogg"), b"OggS")?;
    fs::write(
        root.path().join("child.nss"),
        br#"
chapter main {
    $in_child = $SYSTEM_present_process;
    Helper();
    $after_helper = $SYSTEM_present_process;
}
function Helper() {
    $in_helper = $SYSTEM_present_process;
}
"#,
    )?;
    fs::write(
        root.path().join("root.nss"),
        br#"
chapter main {
    $in_main = $SYSTEM_present_process;
    call_scene @->Sub;
    $back_in_main = $SYSTEM_present_process;
}
scene Sub {
    $in_scene = $SYSTEM_present_process;
    ClearScore(LOCAL);
    $cleared_pp = $SYSTEM_present_process;
    call_chapter child.nss;
    $after_child = $SYSTEM_present_process;

    CreateTexture("bg", 100, 0, 0, "cg/bg/bg001_test.jpg");
    LoadImage("ev_img", "cg/ev999.JPG");
    CreateTexture("up", 100, 0, 0, "cg/BG_upper.jpg");
    CreateTexture("logo", 100, 0, 0, "cg/sys/logo.jpg");
    SetVertex("bg", 2, 0);
    Request("bg", Smoothing);
    Zoom("bg", 0, 2000, 2000, null, false);

    CreateWindow("box10", 20500, 50, 260, 800, 130, true);
    CreateSound("rain", SE, "rain");
    $pan_delta = -250;
    $freq_delta = 500;
    SetPan("rain", 0, 100, null);
    SetPan("rain", 0, @$pan_delta, null);
    SetPan("rain", 0, @$missing_var, null);
    SetFrequency("rain", 0, 1000, null);
    SetFrequency("rain", 0, @$freq_delta, null);
    SetFrequency("rain", 0, @$missing_var, null);
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    run_to_end(&mut vm)?;

    // `$SYSTEM_present_process` tracks foreground chapters, scenes, functions, and returns.
    assert_eq!(vm.variables.get(b"$cleared_pp"), Some(&Value::Number(0.0)));
    assert_eq!(
        vm.variables.get(b"$in_child"),
        Some(&Value::Text(b"main".into()))
    );
    assert_eq!(
        vm.variables.get(b"$in_helper"),
        Some(&Value::Text(b"Helper".into()))
    );
    assert_eq!(
        vm.variables.get(b"$after_helper"),
        Some(&Value::Text(b"main".into()))
    );
    assert_eq!(
        vm.variables.get(b"$after_child"),
        Some(&Value::Text(b"Sub".into()))
    );
    assert_eq!(
        vm.variables.get(b"$back_in_main"),
        Some(&Value::Text(b"main".into()))
    );

    // Gallery progress writes `#<basename> = 1.0` for lowercase `bg*`/`ev*` in CreateTexture & LoadImage.
    assert_eq!(vm.variables.get(b"#bg001_test"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"#ev999"), Some(&Value::Number(1.0)));
    assert!(vm.variables.get(b"#BG_upper").is_none());
    assert!(vm.variables.get(b"#logo").is_none());

    // Note scene Sub cleans up its group on return; re-run stopping inside Sub to inspect scene objects.
    let vfs2 = Vfs::mount(root.path())?;
    let ctx2 = ScriptContext::load(&vfs2, b"root.nss", b"main")?;
    let mut vm2 = Vm::with_vfs(&ctx2, vfs2);
    while let Some(step) = vm2.step()? {
        if matches!(step.action, Action::Command { ref name, .. } if name == b"SetFrequency")
            && vm2
                .scene()
                .unwrap()
                .sounds()
                .get(b"Sub/rain")
                .unwrap()
                .frequency
                == 1500
        {
            break;
        }
    }
    let scene = vm2.scene().unwrap();
    let bg = scene.texture(b"Sub/bg").unwrap();
    assert_eq!(bg.pivot, Some((2, 0)));
    assert!(bg.smoothing);
    // 3x2 texture at (0, 0) with pivot (2, 0) zoomed 2000% -> x = 0 + 2 - 4 = -2, y = 0, w = 6, h = 4.
    assert_eq!(
        scene.sprite_rect(b"Sub/bg"),
        Some(chaos_interpreter::render::Rect {
            x: -2,
            y: 0,
            width: 6,
            height: 4,
        })
    );
    let win = scene.window(b"Sub/box10").unwrap();
    assert_eq!(
        (win.x, win.y, win.width, win.height, win.inherit_transform),
        (50, 260, 800, 130, true)
    );
    let sound = scene.sounds().get(b"Sub/rain").unwrap();
    assert_eq!((sound.pan, sound.frequency), (-150, 1500));
    Ok(())
}

#[test]
fn save_and_load_round_trip_vm_scene_backlog_workers_screen_and_common() -> Result<()> {
    use chaos_interpreter::host::{DiskSaveStore, Host, WallDateTime};
    use chaos_interpreter::save::{Snapshot, SCHEMA_VERSION};
    use chaos_interpreter::sound::{AudioBackend, Playback, SoundId, SoundSource};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum AudioEv {
        Create(SoundId),
        Remove(SoundId),
        Play(SoundId, Playback),
        Vol(SoundId, i32),
        Pan(SoundId, i32),
        Freq(SoundId, i32),
        Loop(SoundId, bool),
    }
    #[derive(Default)]
    struct TrackingAudio(Rc<RefCell<Vec<AudioEv>>>);
    impl AudioBackend for TrackingAudio {
        fn create(&mut self, id: SoundId, _src: &SoundSource) -> Result<()> {
            self.0.borrow_mut().push(AudioEv::Create(id));
            Ok(())
        }
        fn remove(&mut self, id: SoundId) {
            self.0.borrow_mut().push(AudioEv::Remove(id));
        }
        fn set_playback(&mut self, id: SoundId, p: Playback) {
            self.0.borrow_mut().push(AudioEv::Play(id, p));
        }
        fn set_volume(&mut self, id: SoundId, vol: i32) {
            self.0.borrow_mut().push(AudioEv::Vol(id, vol));
        }
        fn set_pan(&mut self, id: SoundId, pan: i32) {
            self.0.borrow_mut().push(AudioEv::Pan(id, pan));
        }
        fn set_frequency(&mut self, id: SoundId, factor: i32) {
            self.0.borrow_mut().push(AudioEv::Freq(id, factor));
        }
        fn set_loop(&mut self, id: SoundId, looping: bool) {
            self.0.borrow_mut().push(AudioEv::Loop(id, looping));
        }
    }

    struct DiskTestHost {
        guest_time_ms: u64,
        audio: TrackingAudio,
        store: DiskSaveStore,
    }
    impl Host for DiskTestHost {
        fn wall_datetime(&self) -> WallDateTime {
            WallDateTime::from_unix_secs(0)
        }
        fn unix_time_secs(&self) -> i64 {
            0
        }
        fn milli_time_ms(&self) -> u64 {
            self.guest_time_ms
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.guest_time_ms = ms;
        }
        fn audio(&self) -> &dyn AudioBackend {
            &self.audio
        }
        fn audio_mut(&mut self) -> &mut dyn AudioBackend {
            &mut self.audio
        }
        fn save_exists(&self, slot: u32) -> bool {
            self.store.save_exists(slot)
        }
        fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
            self.store.write_save(slot, bytes)
        }
        fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
            self.store.read_save(slot)
        }
        fn delete_save(&mut self, slot: u32) -> Result<()> {
            self.store.delete_save(slot)
        }
        fn write_common(&mut self, bytes: &[u8]) -> Result<()> {
            self.store.write_common(bytes)
        }
        fn read_common(&self) -> Result<Option<Vec<u8>>> {
            self.store.read_common()
        }
    }

    let root = tempdir()?;
    let save_dir = tempdir()?;
    fs::write(
        root.path().join("card.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    fs::write(root.path().join("bgm.ogg"), b"OggS")?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    fs::write(
        root.path().join("child.nss"),
        br#"
chapter main {
    CreateColor("backdrop", 1, 0, 0, 800, 600, #112233);
    CreateTexture("shot", 2, 0, 0, "SCREEN");
    CreateTexture("card", 3, 10, 20, "card.jpg");
    SetVertex("card", 1, 0);
    Request("card", Smoothing);
    Zoom("card", 100, 2000, 2000, null, false);
    CreateWindow("win", 4, 5, 6, 300, 120, true);
    CreateSound("bgm", BGM, "bgm");
    SetVolume("bgm", 0, 750, null);
    SetPan("bgm", 0, -300, null);
    SetFrequency("bgm", 0, 1250, null);
    SetLoop("bgm", true);
    Request("bgm", Play);
    CreateMovie("mv", 5, 0, 0, true, false, "clip.nut");
    LoadFont("f", "Arial", 20, #FFFFFF, #000000, 500, LEFTDOWN, "AB");
    SetBacklog("line one", "voice/01", "cls");
    CreateProcess("bg_proc", 0, 0, 0, "Worker");
    Request("bg_proc", Start);
    Wait(50);
    $before_save = 42;
    #common_persist = 7;
    Save(9999);
    // Everything below replays after Load(9999, true)!
    $after_save = $before_save + 1;
    $saved_still_exists = ExistSave(9999);
    Wait(50);
    $final_time = MilliTime();
    if (#did_reload == 0) {
        #did_reload = 1;
        $before_save = 999;
        Delete("card");
        ClearBacklog();
        Load(9999, true);
    }
    $done = 1;
}
function Worker() {
    while ($worker_ticks < 2) {
        Wait(40);
        $worker_ticks += 1;
    }
}
"#,
    )?;
    fs::write(
        root.path().join("root.nss"),
        br#"
chapter main {
    // Out-of-range slots are safe no-ops matching native.
    Save(-1);
    Load(0);
    Load(10000);
    DeleteSaveFile(0);
    call_chapter child.nss;
    $returned = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let audio_log = Rc::new(RefCell::new(Vec::new()));
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(DiskTestHost {
            guest_time_ms: 0,
            audio: TrackingAudio(Rc::clone(&audio_log)),
            store: DiskSaveStore::new(save_dir.path().to_path_buf()),
        }),
    );

    // Run until right after Save(9999) writes the disk file so we can also copy slot 9999
    // into slot 5 to test cross-restart loading into a completely fresh Vm!
    let mut copied_for_restart = false;
    let store = DiskSaveStore::new(save_dir.path().to_path_buf());
    for _ in 0..4000 {
        if let Some(step) = vm.step()? {
            if !copied_for_restart
                && matches!(step.action, Action::Command { ref name, .. } if name == b"Save")
                && store.save_exists(9999)
            {
                let bytes = store.read_save(9999)?.unwrap();
                let parsed = Snapshot::from_json_bytes(&bytes)?;
                assert_eq!(parsed.schema_version, SCHEMA_VERSION);
                store.write_save(5, &bytes)?;
                copied_for_restart = true;
                audio_log.borrow_mut().clear();
            }
            continue;
        }
        let Some(deadline) = vm.next_deadline() else {
            break;
        };
        vm.advance_to(deadline)?;
    }

    assert!(copied_for_restart);
    assert_eq!(vm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$returned"), Some(&Value::Number(1.0)));
    // Scenario var was restored to 42 (not 999) and common `#did_reload = 1` survived Load!
    assert_eq!(
        vm.variables.get(b"$before_save"),
        Some(&Value::Number(42.0))
    );
    assert_eq!(vm.variables.get(b"$after_save"), Some(&Value::Number(43.0)));
    assert_eq!(vm.variables.get(b"#did_reload"), Some(&Value::Number(1.0)));
    // Consuming Load(9999, true) deleted slot 9999 after successful restore!
    assert_eq!(
        vm.variables.get(b"$saved_still_exists"),
        Some(&Value::Number(0.0))
    );
    assert!(!store.save_exists(9999));
    // Guest time rolled back to 50ms at Save(9999) and replayed +50ms -> 100ms!
    assert_eq!(
        vm.variables.get(b"$final_time"),
        Some(&Value::Number(100.0))
    );
    // Backlog was restored from Save(9999) even though ClearBacklog() ran before Load!
    assert_eq!(vm.backlog.rows(), 1);
    assert_eq!(vm.backlog.entries.len(), 1);
    assert_eq!(vm.backlog.entries[0].text, b"line one");
    // Audio backend received teardown + full re-sync of restored sound state on Load!
    assert!(audio_log
        .borrow()
        .iter()
        .any(|ev| matches!(ev, AudioEv::Pan(_, -300))));
    assert!(audio_log
        .borrow()
        .iter()
        .any(|ev| matches!(ev, AudioEv::Freq(_, 1250))));

    // Simulated full process restart: brand-new Vm loads common vars and slot 5 from disk!
    let mut fresh_vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(DiskTestHost {
            guest_time_ms: 0,
            audio: TrackingAudio(Rc::new(RefCell::new(Vec::new()))),
            store: DiskSaveStore::new(save_dir.path().to_path_buf()),
        }),
    );
    assert!(fresh_vm.load_common()?);
    assert_eq!(
        fresh_vm.variables.get(b"#common_persist"),
        Some(&Value::Number(7.0))
    );
    // Load slot 5 non-destructively (`delete_after = false`).
    fresh_vm.load_save(5, false)?;
    assert!(store.save_exists(5));
    assert_eq!(fresh_vm.guest_time_ms(), 50);
    assert_eq!(
        fresh_vm.variables.get(b"$before_save"),
        Some(&Value::Number(42.0))
    );
    // Verify restored scene objects (SCREEN pixels, Window, Vertex, Smoothing, Sound, Font, Movie)!
    let scene = fresh_vm.scene().unwrap();
    let shot = scene.texture(b"shot").unwrap();
    assert_eq!(shot.surface.pixels[0..4], [0x33, 0x22, 0x11, 0xff]);
    let card = scene.texture(b"card").unwrap();
    assert_eq!(card.pivot, Some((1, 0)));
    assert!(card.smoothing);
    let win = scene.window(b"win").unwrap();
    assert_eq!((win.x, win.y, win.width, win.height), (5, 6, 300, 120));
    let bgm = scene.sounds().get(b"bgm").unwrap();
    assert_eq!(
        (
            bgm.volume,
            bgm.pan,
            bgm.frequency,
            bgm.looping,
            bgm.playback
        ),
        (750, -300, 1250, true, Playback::Playing)
    );
    assert_eq!(scene.font(b"f").unwrap().glyphs.len(), 2);
    assert!(scene.movie(b"mv").unwrap().is_playing());

    // Failure atomicity: corrupt slot / wrong schema / missing asset MUST NOT mutate live VM
    // and MUST NOT delete the slot even when `delete_after == true`!
    let pos_before = fresh_vm.position();
    store.write_save(77, b"{not valid json")?;
    assert!(fresh_vm.load_save(77, true).is_err());
    assert!(store.save_exists(77));
    assert_eq!(fresh_vm.position(), pos_before);

    // Valid JSON snapshot referencing a deleted asset fails cleanly without mutating VM or slot.
    let mut broken = Snapshot::from_json_bytes(&store.read_save(5)?.unwrap())?;
    for obj in &mut broken.scene.as_mut().unwrap().objects {
        if let chaos_interpreter::save::SavedObjectPayload::Texture {
            source: chaos_interpreter::save::SavedImageSource::Asset { path },
            ..
        } = &mut obj.payload
        {
            *path = b"cg/definitely_missing.jpg".as_slice().into();
        }
    }
    store.write_save(78, &broken.to_json_bytes()?)?;
    assert!(fresh_vm.load_save(78, true).is_err());
    assert!(store.save_exists(78));
    assert_eq!(fresh_vm.position(), pos_before);
    assert_eq!(
        fresh_vm.variables.get(b"$before_save"),
        Some(&Value::Number(42.0))
    );

    // DeleteSaveFile(5) removes slot 5 from disk.
    let del_ctx = context(b"\nchapter main { DeleteSaveFile(5); $exists = ExistSave(5); }\n")?;
    let mut del_vm = Vm::with_host(
        &del_ctx,
        vfs,
        Box::new(DiskTestHost {
            guest_time_ms: 0,
            audio: TrackingAudio(Rc::new(RefCell::new(Vec::new()))),
            store: DiskSaveStore::new(save_dir.path().to_path_buf()),
        }),
    );
    run_to_end(&mut del_vm)?;
    assert_eq!(del_vm.variables.get(b"$exists"), Some(&Value::Number(0.0)));
    assert!(!store.save_exists(5));
    Ok(())
}

#[test]
fn save_and_load_mid_select_transition_movies_paused_worker_and_present_process() -> Result<()> {
    use chaos_interpreter::save::Snapshot;

    let root = tempdir()?;
    fs::write(
        root.path().join("mask.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    fs::write(
        root.path().join("sub.nss"),
        br#"
chapter main {
    $sub_pp = $SYSTEM_present_process;
    CreateColor("target", 1, 0, 0, 8, 8, WHITE);
    DrawTransition("target", 200, 0, 1000, 100, null, "mask.jpg", false);
    CreateMovie("playing_mv", 2, 0, 0, false, false, "clip.nut");
    CreateMovie("paused_mv", 3, 0, 0, false, false, "clip.nut");
    Request("paused_mv", Pause);
    CreateProcess("worker", 0, 0, 0, "Worker");
    Request("worker", Start);
    Wait(50);
    Request("worker", Pause);
    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 10, 0, 0, 8, 8, WHITE);
    CreateChoice("b");
    CreateColor("b/MouseUsual/hit", 10, 20, 0, 8, 8, WHITE);
    SetNextFocus("a/MouseUsual/hit", "b/MouseUsual/hit", RIGHT);
    select {
        case a: { $picked = 1; }
        case b: {
            $picked = 2;
            Request("worker", Resume);
            WaitAction("worker", null);
            WaitAction("target", null);
        }
    }
    $sub_done = 1;
}
function Worker() {
    $worker_steps += 1;
    Wait(100);
    $worker_steps += 1;
}
"#,
    )?;
    fs::write(
        root.path().join("root.nss"),
        br#"
chapter main {
    call_chapter sub.nss;
    $root_pp_after = $SYSTEM_present_process;
    $root_done = 1;
}
"#,
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"root.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));

    // 1. Capture immediately after `call_chapter sub.nss` while `needs_present_process_sync` is true.
    let step = vm.step()?.unwrap();
    assert!(matches!(step.action, Action::CallChapter(_)));
    let after_call_json = vm.save_snapshot()?.to_json_bytes()?;
    let mut fresh_pp = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    fresh_pp.restore_snapshot(&Snapshot::from_json_bytes(&after_call_json)?)?;
    // First step in restored sub.nss must sync `$SYSTEM_present_process` to "main".
    fresh_pp.step()?.unwrap();
    assert_eq!(
        fresh_pp.variables.get(b"$sub_pp"),
        Some(&Value::Text(b"main".into()))
    );

    // 2. Step to t = 32 (sampling playing_mv with last_copy = 32, pts = 0), then to Wait::Choice
    //    at t = 50 (50 - 32 < 32 so playing_mv keeps last_copy = 32 and pts = 0 before save!).
    while vm.step()?.is_some() {}
    vm.advance_to(32)?;
    while vm.step()?.is_some() {}
    vm.advance_to(50)?;
    while vm.step()?.is_some() {}
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.guest_time_ms(), 50);
    assert_eq!(
        vm.scene()
            .unwrap()
            .movie(b"playing_mv")
            .unwrap()
            .frame_pts_us(),
        0
    );
    vm.pointer(Some((2, 2)));
    vm.navigate(b"RIGHT");
    assert_eq!(vm.scene().unwrap().focused_choice(), Some(b"b".as_slice()));

    // Save mid-select (Wait::Choice) with active DrawTransition, playing/paused Movies, paused Worker.
    let mid_select_bytes = vm.save_snapshot()?.to_json_bytes()?;
    let mid_select = Snapshot::from_json_bytes(&mid_select_bytes)?;

    // Restore into a completely fresh VM and confirm the focused choice `b`.
    let mut restored = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    restored.restore_snapshot(&mid_select)?;
    assert!(restored.waiting_for_choice());
    assert_eq!(restored.guest_time_ms(), 50);
    assert_eq!(
        restored.scene().unwrap().focused_choice(),
        Some(b"b".as_slice())
    );
    // Exact movie frame PTS (from last_copy=32, NOT now=50) must be preserved!
    assert_eq!(
        restored
            .scene()
            .unwrap()
            .movie(b"playing_mv")
            .unwrap()
            .frame_pts_us(),
        0
    );
    assert!(restored
        .scene()
        .unwrap()
        .movie(b"playing_mv")
        .unwrap()
        .is_playing());
    assert!(!restored
        .scene()
        .unwrap()
        .movie(b"paused_mv")
        .unwrap()
        .is_playing());
    assert_eq!(
        restored
            .scene()
            .unwrap()
            .action_left(b"target", b"DrawTransition"),
        150
    );

    // Confirm choice `b` -> now `top.selecting` is `Some((sel, b"b"))` BEFORE `case a:`/`case b:` runs!
    restored.confirm();
    let mid_selecting_bytes = restored.save_snapshot()?.to_json_bytes()?;
    let mut restored2 = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    restored2.restore_snapshot(&Snapshot::from_json_bytes(&mid_selecting_bytes)?)?;

    // Run restored2 to completion: enters case b, resumes paused worker, waits for transition, returns to root.nss.
    for _ in 0..2000 {
        if restored2.step()?.is_some() {
            continue;
        }
        let Some(deadline) = restored2.next_deadline() else {
            break;
        };
        restored2.advance_to(deadline)?;
    }
    assert!(restored2.position().is_none());
    assert_eq!(
        restored2.variables.get(b"$picked"),
        Some(&Value::Number(2.0))
    );
    assert_eq!(
        restored2.variables.get(b"$worker_steps"),
        Some(&Value::Number(2.0))
    );
    assert_eq!(
        restored2.variables.get(b"$sub_done"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        restored2.variables.get(b"$root_done"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(
        restored2.variables.get(b"$root_pp_after"),
        Some(&Value::Text(b"main".into()))
    );

    // 3. Non-looping 200ms movie saved at t=210 (last_copy=192, not yet EOF-sampled) MUST stay
    //    Playing on restore rather than prematurely flipping to Stopped!
    let mv_ctx = context(
        br#"
chapter main {
    CreateMovie("m", 1, 0, 0, false, false, "clip.nut");
    WaitAction("m", null);
    $done = 1;
}
"#,
    )?;
    let mut mv_vm = Vm::with_vfs(&mv_ctx, Arc::clone(&vfs));
    for tick in [0, 32, 64, 96, 128, 160, 192, 210] {
        mv_vm.advance_to(tick)?;
        while mv_vm.step()?.is_some() {}
    }
    assert!(mv_vm.scene().unwrap().movie(b"m").unwrap().is_playing());
    assert_eq!(
        mv_vm.scene().unwrap().movie(b"m").unwrap().frame_pts_us(),
        160_000
    );
    let snap210 = Snapshot::from_json_bytes(&mv_vm.save_snapshot()?.to_json_bytes()?)?;
    let mut mv_restored = Vm::with_vfs(&mv_ctx, vfs);
    mv_restored.restore_snapshot(&snap210)?;
    assert!(mv_restored
        .scene()
        .unwrap()
        .movie(b"m")
        .unwrap()
        .is_playing());
    assert_eq!(
        mv_restored
            .scene()
            .unwrap()
            .movie(b"m")
            .unwrap()
            .frame_pts_us(),
        160_000
    );
    mv_restored.advance_to(224)?;
    while mv_restored.step()?.is_some() {}
    assert_eq!(
        mv_restored.variables.get(b"$done"),
        Some(&Value::Number(1.0))
    );
    Ok(())
}

#[test]
fn save_restore_reconciles_system_hooks_atomically_and_rolls_back_audio_failures() -> Result<()> {
    use chaos_interpreter::host::{DisplayProfile, HeadlessHost, HostRequest};
    use chaos_interpreter::save::Snapshot;
    use chaos_interpreter::sound::{AudioBackend, SoundId, SoundSource};
    use std::cell::RefCell;
    use std::rc::Rc;

    let root = tempdir()?;
    fs::write(root.path().join("s.ogg"), b"OggS")?;
    let vfs = Vfs::mount(root.path())?;

    // 1. `$SYSTEM_show_cursor = true; $SYSTEM_break_play_movie = false;` must survive Save/Load
    //    without `show_cursor`'s fallthrough clobbering `break_play_movie`, and without emitting
    //    spurious duplicate `SetCursorVisible(true)` when cursor pin was already active.
    let ctx1 = context(
        br#"
chapter main {
    $SYSTEM_window_full = true;
    $SYSTEM_show_cursor = true;
    $SYSTEM_break_play_movie = false;
    $SYSTEM_video_aspect_fixed = 2;
    Save(1);
    $after = 1;
}
"#,
    )?;
    let mut vm1 = Vm::with_host(&ctx1, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    run_to_end(&mut vm1)?;
    assert!(vm1.system().show_cursor);
    assert!(!vm1.system().break_play_movie);
    assert!(vm1.system().window_full);
    assert_eq!(vm1.system().video_aspect_fixed, 2);
    let snap1 = Snapshot::from_json_bytes(&vm1.host().read_save(1)?.unwrap())?;

    // Test with ObsHost to observe exact HostRequests across restore scenarios.
    struct ObsHost {
        inner: HeadlessHost,
        reqs: Rc<RefCell<Vec<HostRequest>>>,
    }
    impl chaos_interpreter::host::Host for ObsHost {
        fn wall_datetime(&self) -> chaos_interpreter::host::WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.inner.set_guest_time_ms(ms);
        }
        fn audio(&self) -> &dyn AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn AudioBackend {
            self.inner.audio_mut()
        }
        fn save_exists(&self, slot: u32) -> bool {
            self.inner.save_exists(slot)
        }
        fn write_save(&mut self, slot: u32, bytes: &[u8]) -> Result<()> {
            self.inner.write_save(slot, bytes)
        }
        fn read_save(&self, slot: u32) -> Result<Option<Vec<u8>>> {
            self.inner.read_save(slot)
        }
        fn delete_save(&mut self, slot: u32) -> Result<()> {
            self.inner.delete_save(slot)
        }
        fn display_profile(&self) -> DisplayProfile {
            self.inner.display_profile()
        }
        fn on_request(&mut self, request: HostRequest) {
            self.reqs.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let reqs = Rc::new(RefCell::new(Vec::new()));
    let mut obs_vm = Vm::with_host(
        &ctx1,
        Arc::clone(&vfs),
        Box::new(ObsHost {
            inner: HeadlessHost::new(),
            reqs: Rc::clone(&reqs),
        }),
    );
    run_to_end(&mut obs_vm)?;
    reqs.borrow_mut().clear();
    obs_vm.restore_snapshot(&snap1)?;
    assert!(obs_vm.system().show_cursor);
    assert!(!obs_vm.system().break_play_movie);
    assert!(
        reqs.borrow().is_empty(),
        "unchanged window state emitted spurious requests: {:?}",
        *reqs.borrow()
    );

    // 2. Restoring a snapshot with NO SYSTEM_* variables resets all three changed window props
    //    (with SetVideoAspectMode emitted before SetFullscreen), and restoring back into fullscreen
    //    also sets aspect mode before entering fullscreen.
    let empty_ctx = context(b"\nchapter main { $plain = 1; }\n")?;
    let empty_vm = Vm::with_vfs(&empty_ctx, Arc::clone(&vfs));
    let empty_snap = empty_vm.save_snapshot()?;
    obs_vm.restore_snapshot(&empty_snap)?;
    assert_eq!(
        *reqs.borrow(),
        vec![
            HostRequest::SetVideoAspectMode(0),
            HostRequest::SetFullscreen(false),
            HostRequest::SetCursorVisible(false),
        ]
    );
    reqs.borrow_mut().clear();
    obs_vm.restore_snapshot(&snap1)?;
    assert_eq!(
        *reqs.borrow(),
        vec![
            HostRequest::SetVideoAspectMode(2),
            HostRequest::SetFullscreen(true),
            HostRequest::SetCursorVisible(true),
        ]
    );

    // 3. When direct3d_hal == false and live VM has aspect=2, loading a genuine portable snapshot
    //    captured with `video_aspect_fixed == 1` (both with `$SYSTEM_video_aspect_fixed = 1` and
    //    after `ClearScore(ALL)` where only `saved_base.video_aspect_fixed == 1` remains) resets
    //    both `SystemState::video_aspect_fixed` and the variable to 0 and emits SetVideoAspectMode(0).
    let hal_ctx = context(
        br#"
chapter main {
    if (EnableDirect3DHAL()) {
        $SYSTEM_video_aspect_fixed = 1;
        Save(1);
        ClearScore(ALL);
        Save(2);
    } else {
        $SYSTEM_video_aspect_fixed = 2;
    }
}
"#,
    )?;
    let mut hal_vm = Vm::with_host(&hal_ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));
    run_to_end(&mut hal_vm)?;
    assert_eq!(hal_vm.system().video_aspect_fixed, 1);
    let real_snap_mode1 = Snapshot::from_json_bytes(&hal_vm.host().read_save(1)?.unwrap())?;
    let cleared_snap_mode1 = Snapshot::from_json_bytes(&hal_vm.host().read_save(2)?.unwrap())?;
    assert_eq!(
        real_snap_mode1.system.as_ref().unwrap().video_aspect_fixed,
        1
    );
    assert_eq!(
        cleared_snap_mode1
            .system
            .as_ref()
            .unwrap()
            .video_aspect_fixed,
        1
    );

    let reqs_nohal = Rc::new(RefCell::new(Vec::new()));
    let mut nohal_vm = Vm::with_host(
        &hal_ctx,
        Arc::clone(&vfs),
        Box::new(ObsHost {
            inner: HeadlessHost::new().with_display_profile(DisplayProfile {
                direct3d_hal: false,
                ..DisplayProfile::default()
            }),
            reqs: Rc::clone(&reqs_nohal),
        }),
    );
    run_to_end(&mut nohal_vm)?;
    assert_eq!(nohal_vm.system().video_aspect_fixed, 2);
    reqs_nohal.borrow_mut().clear();

    nohal_vm.restore_snapshot(&real_snap_mode1)?;
    assert_eq!(nohal_vm.system().video_aspect_fixed, 0);
    assert_eq!(
        nohal_vm.variables.get(b"$SYSTEM_video_aspect_fixed"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        *reqs_nohal.borrow(),
        vec![HostRequest::SetVideoAspectMode(0)]
    );

    // Also verify ClearScore(ALL) snapshot whose saved_base had mode 1 cannot leak mode 1 onto a
    // non-HAL host.
    let mut nohal_vm2 = Vm::with_host(
        &hal_ctx,
        Arc::clone(&vfs),
        Box::new(ObsHost {
            inner: HeadlessHost::new().with_display_profile(DisplayProfile {
                direct3d_hal: false,
                ..DisplayProfile::default()
            }),
            reqs: Rc::clone(&reqs_nohal),
        }),
    );
    run_to_end(&mut nohal_vm2)?;
    assert_eq!(nohal_vm2.system().video_aspect_fixed, 2);
    reqs_nohal.borrow_mut().clear();
    nohal_vm2.restore_snapshot(&cleared_snap_mode1)?;
    assert_eq!(nohal_vm2.system().video_aspect_fixed, 0);
    assert_eq!(
        *reqs_nohal.borrow(),
        vec![HostRequest::SetVideoAspectMode(0)]
    );

    // 4. Transactional rollback when `AudioBackend::create` fails on the 2nd restored sound:
    //    live VM fields and old scene sound must remain completely intact!
    let two_sounds_ctx = context(
        br#"
chapter main {
    CreateSound("a", SE, "s");
    CreateSound("b", SE, "s");
    $target_state = 99;
}
"#,
    )?;
    let mut two_vm = Vm::with_vfs(&two_sounds_ctx, Arc::clone(&vfs));
    run_to_end(&mut two_vm)?;
    let two_snap = two_vm.save_snapshot()?;

    let one_sound_ctx = context(
        br#"
chapter main {
    CreateSound("orig", BGM, "s");
    $orig_var = 123;
    Wait(50);
}
"#,
    )?;
    struct FailOnceAudio {
        live: Rc<RefCell<Vec<SoundId>>>,
        fail_on_call: Rc<RefCell<Option<usize>>>,
        calls: usize,
    }
    impl AudioBackend for FailOnceAudio {
        fn create(&mut self, id: SoundId, _src: &SoundSource) -> Result<()> {
            self.calls += 1;
            if *self.fail_on_call.borrow() == Some(self.calls) {
                *self.fail_on_call.borrow_mut() = None;
                anyhow::bail!("simulated audio failure on create #{}", self.calls);
            }
            self.live.borrow_mut().push(id);
            Ok(())
        }
        fn remove(&mut self, id: SoundId) {
            self.live.borrow_mut().retain(|&x| x != id);
        }
    }
    let live_ids = Rc::new(RefCell::new(Vec::new()));
    let fail_on = Rc::new(RefCell::new(None));
    let mut live_vm = Vm::with_host(
        &one_sound_ctx,
        vfs,
        Box::new(HeadlessHost::new().with_audio(Box::new(FailOnceAudio {
            live: Rc::clone(&live_ids),
            fail_on_call: Rc::clone(&fail_on),
            calls: 0,
        }))),
    );
    run_to_end(&mut live_vm)?;
    let orig_id = live_vm
        .scene()
        .unwrap()
        .sounds()
        .get(b"orig")
        .unwrap()
        .sound_id();
    assert_eq!(*live_ids.borrow(), vec![orig_id]);
    // Call #1 already happened for `orig`; restore will do call #2 (`a`) then fail on call #3 (`b`).
    *fail_on.borrow_mut() = Some(3);
    let pos_before = live_vm.position();
    assert!(live_vm.restore_snapshot(&two_snap).is_err());
    assert_eq!(live_vm.position(), pos_before);
    assert_eq!(
        live_vm.variables.get(b"$orig_var"),
        Some(&Value::Number(123.0))
    );
    assert!(live_vm.variables.get(b"$target_state").is_none());
    assert!(live_vm.scene().unwrap().sounds().get(b"orig").is_some());
    assert!(live_vm.scene().unwrap().sounds().get(b"a").is_none());
    assert_eq!(*live_ids.borrow(), vec![orig_id]);
    Ok(())
}

#[test]
fn malformed_snapshots_are_rejected_without_panicking_or_mutating_live_vm() -> Result<()> {
    use chaos_interpreter::save::{
        CommonSnapshot, GuestBytes, SavedEase, SavedImageSource, SavedMovieClock,
        SavedObjectPayload, SavedTransition, SavedTween1, SavedValue, SavedVar, SavedWait,
        Snapshot, SCHEMA_VERSION,
    };

    let root = tempdir()?;
    fs::write(
        root.path().join("card.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    CreateName("grp");
    CreateColor("grp/box", 1, 0, 0, 8, 8, WHITE);
    CreateMovie("mv", 2, 0, 0, false, false, "clip.nut");
    CreateProcess("w1", 0, 0, 0, "W1");
    CreateProcess("w2", 0, 0, 0, "W2");
    Fade("grp/box", 200, 0, null, false);
    Wait(50);
    $ok = 1;
}
function W1() { Wait(100); }
function W2() { Wait(100); }
"#,
    )?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    run_to_end(&mut vm)?;
    vm.advance_to(25)?;
    let base = vm.save_snapshot()?;
    let live_pos = vm.position();

    let assert_rejected = |vm: &mut Vm, bad: Snapshot, label: &str| {
        let err = vm
            .restore_snapshot(&bad)
            .expect_err(&format!("expected malformed snapshot '{label}' to fail"));
        assert!(!err.to_string().is_empty(), "{label}");
        assert_eq!(vm.position(), live_pos, "VM mutated on '{label}'");
        assert_eq!(vm.guest_time_ms(), 25, "clock mutated on '{label}'");
    };

    // 1. Tween start > end (would panic in Tween::value on u64 underflow).
    let mut s = base.clone();
    s.scene.as_mut().unwrap().objects[1].node.fade = Some(SavedTween1 {
        start: 200,
        end: 100,
        from: [255],
        to: [0],
        ease: SavedEase::Linear,
    });
    assert_rejected(&mut vm, s, "tween start > end");

    // 2. Tween start == end > now (would divide 0.0 / 0.0 = NaN).
    let mut s = base.clone();
    s.scene.as_mut().unwrap().objects[1].node.fade = Some(SavedTween1 {
        start: 500,
        end: 500,
        from: [255],
        to: [0],
        ease: SavedEase::Linear,
    });
    assert_rejected(&mut vm, s, "tween start == end > now");

    // 3. Invalid negative ease power.
    let mut s = base.clone();
    s.scene.as_mut().unwrap().objects[1].node.fade = Some(SavedTween1 {
        start: 0,
        end: 100,
        from: [255],
        to: [0],
        ease: SavedEase::Accel { power: -1 },
    });
    assert_rejected(&mut vm, s, "negative ease power");

    // 4. Duplicate child IDs on parent node.
    let mut s = base.clone();
    let child_id = s.scene.as_ref().unwrap().objects[0].node.children[0];
    s.scene.as_mut().unwrap().objects[0]
        .node
        .children
        .push(child_id);
    assert_rejected(&mut vm, s, "duplicate children");

    // 5. Orphan child (child.parent = Some(P), but P.children does not list child).
    let mut s = base.clone();
    s.scene.as_mut().unwrap().objects[0].node.children.clear();
    assert_rejected(&mut vm, s, "orphan child not in parent.children");

    // 6. Cross-manager parent/child mismatch.
    let mut s = base.clone();
    s.scene.as_mut().unwrap().objects[1].node.manager = 99;
    assert_rejected(&mut vm, s, "cross-manager parent/child");

    // 7. Foreground process referencing a scene object_id.
    let mut s = base.clone();
    s.vm.processes[0].object_id = Some(1);
    assert_rejected(&mut vm, s, "foreground process object_id");

    // 8. Worker object_id referencing non-Process object (grp/box).
    let mut s = base.clone();
    let box_id = s.scene.as_ref().unwrap().objects[1].node.id;
    s.vm.processes[1].object_id = Some(box_id);
    assert_rejected(&mut vm, s, "worker object_id pointing to non-Process");

    // 9. Duplicate worker object_id across two workers.
    let mut s = base.clone();
    s.vm.processes[2].object_id = s.vm.processes[1].object_id;
    assert_rejected(&mut vm, s, "duplicate worker object_id");

    // 10. Wait::Initializer self-wait and cycle.
    let mut s = base.clone();
    s.vm.processes[1].wait = Some(SavedWait::Initializer { worker: 1 });
    assert_rejected(&mut vm, s, "self Wait::Initializer");

    let mut s = base.clone();
    s.vm.processes[1].wait = Some(SavedWait::Initializer { worker: 2 });
    s.vm.processes[2].wait = Some(SavedWait::Initializer { worker: 1 });
    assert_rejected(&mut vm, s, "cyclic Wait::Initializer");

    // 11. Mismatched guest_time_ms vs scene.now.
    let mut s = base.clone();
    s.scene.as_mut().unwrap().now = 999;
    assert_rejected(&mut vm, s, "scene.now != guest_time_ms");

    // 12. Movie started_at > saved.now and last_copy > saved.now.
    let mut s = base.clone();
    if let SavedObjectPayload::Movie { clock, .. } =
        &mut s.scene.as_mut().unwrap().objects[2].payload
    {
        *clock = SavedMovieClock::Playing { started_at: 100 };
    }
    assert_rejected(&mut vm, s, "movie started_at > now");

    let mut s = base.clone();
    if let SavedObjectPayload::Movie { last_copy, .. } =
        &mut s.scene.as_mut().unwrap().objects[2].payload
    {
        *last_copy = 100;
    }
    assert_rejected(&mut vm, s, "movie last_copy > now");

    // 13. Focus pointing to non-Choice object.
    let mut s = base.clone();
    s.scene.as_mut().unwrap().focus = Some(box_id);
    assert_rejected(&mut vm, s, "focus non-Choice");

    // 14. Transition on non-drawable object (Group).
    let mut s = base.clone();
    let grp_id = s.scene.as_ref().unwrap().objects[0].node.id;
    s.scene.as_mut().unwrap().transitions.push(SavedTransition {
        target_id: grp_id,
        source: SavedImageSource::Asset {
            path: b"card.jpg".as_slice().into(),
        },
        time: SavedTween1 {
            start: 0,
            end: 100,
            from: [0],
            to: [255],
            ease: SavedEase::Linear,
        },
        edge: 100,
        from: 0,
        to: 1000,
    });
    assert_rejected(&mut vm, s, "transition on non-drawable");

    // 15. Invalid backlog word_in_row = 0.
    let mut s = base.clone();
    s.backlog.word_in_row = 0;
    assert_rejected(&mut vm, s, "backlog word_in_row = 0");

    // 16. Oversized inline Screen dimensions (prevents multi-GB allocation).
    let mut s = base.clone();
    s.scene.as_mut().unwrap().objects[1].payload = SavedObjectPayload::Texture {
        source: SavedImageSource::Screen {
            width: 32_768,
            height: 32_768,
            has_alpha: false,
            pixels_zlib_b64: String::new(),
        },
        filter: Default::default(),
    };
    assert_rejected(&mut vm, s, "oversized inline screen");

    // 17. Direct NaN in Snapshot::restore and CommonSnapshot::restore + duplicate common var.
    let mut s = base.clone();
    s.variables.scenario.push(SavedVar {
        name: GuestBytes(b"$nan".to_vec()),
        value: SavedValue::Number(f64::NAN),
    });
    assert_rejected(&mut vm, s, "NaN scenario variable");

    let bad_common = CommonSnapshot {
        schema_version: SCHEMA_VERSION,
        common: vec![SavedVar {
            name: GuestBytes(b"#nan".to_vec()),
            value: SavedValue::Number(f64::INFINITY),
        }],
        read_text: Vec::new(),
    };
    assert!(bad_common
        .restore(&mut vm.variables, &mut vm.read_text)
        .is_err());

    let dup_common = CommonSnapshot {
        schema_version: SCHEMA_VERSION,
        common: vec![
            SavedVar {
                name: GuestBytes(b"#dup".to_vec()),
                value: SavedValue::Number(1.0),
            },
            SavedVar {
                name: GuestBytes(b"#dup".to_vec()),
                value: SavedValue::Number(2.0),
            },
        ],
        read_text: Vec::new(),
    };
    assert!(dup_common
        .restore(&mut vm.variables, &mut vm.read_text)
        .is_err());
    Ok(())
}

#[test]
fn disused_process_pruning_full_common_gallery_and_string_relative_audio() -> Result<()> {
    let root = tempdir()?;
    fs::create_dir_all(root.path().join("cg/bg"))?;
    fs::write(
        root.path().join("cg/bg/bg001.jpg"),
        include_bytes!("../fixtures/three_by_two.jpg"),
    )?;
    fs::write(root.path().join("rain.ogg"), b"OggS")?;
    let vfs = Vfs::mount(root.path())?;

    // 1. Disused process worker finishes -> vm.advance_to prunes it AND immediately retires the
    //    worker slot so save_snapshot() right after advance_to (before step()) round-trips cleanly!
    let proc_ctx = context(
        br#"
chapter main {
    CreateProcess("p", 0, 0, 0, "Worker");
    Request("p", Start);
    Request("p", Disused);
    Wait(50);
    $done = 1;
}
function Worker() {
    Wait(20);
    $worker_finished = 1;
}
"#,
    )?;
    let mut vm = Vm::with_vfs(&proc_ctx, Arc::clone(&vfs));
    run_to_end(&mut vm)?;
    vm.advance_to(20)?;
    run_to_end(&mut vm)?;
    assert_eq!(
        vm.variables.get(b"$worker_finished"),
        Some(&Value::Number(1.0))
    );
    // Advance to t=30: prune_disused deletes `p` AND advance_to drains ProcessEvent::Delete!
    vm.advance_to(30)?;
    let snap = vm.save_snapshot()?;
    let mut restored = Vm::with_vfs(&proc_ctx, Arc::clone(&vfs));
    restored.restore_snapshot(&snap)?;
    restored.advance_to(50)?;
    run_to_end(&mut restored)?;
    assert_eq!(restored.variables.get(b"$done"), Some(&Value::Number(1.0)));

    // 2. Full 2048-slot `#` common table + CreateTexture gallery path does NOT park/fail half-mutated,
    //    and SetPan/SetFrequency accept string-typed relative `@$var` operands!
    let full_ctx = context(
        br#"
chapter main {
    CreateTexture("bg", 100, 0, 0, "cg/bg/bg001.jpg");
    CreateSound("rain", SE, "rain");
    $pan_str = "-250";
    $freq_str = "500";
    SetPan("rain", 0, @$pan_str, null);
    SetFrequency("rain", 0, @$freq_str, null);
    $reached_end = 1;
}
"#,
    )?;
    let mut full_vm = Vm::with_vfs(&full_ctx, vfs);
    let remaining = 2048 - full_vm.variables.common_entries().len();
    for i in 0..remaining {
        full_vm
            .variables
            .set(format!("#slot{i}").as_bytes(), Value::Number(0.0))?;
    }
    run_to_end(&mut full_vm)?;
    assert_eq!(
        full_vm.variables.get(b"$reached_end"),
        Some(&Value::Number(1.0))
    );
    assert!(full_vm.scene().unwrap().texture(b"bg").is_some());
    assert!(full_vm.variables.get(b"#bg001").is_none());
    let rain = full_vm.scene().unwrap().sounds().get(b"rain").unwrap();
    assert_eq!((rain.pan, rain.frequency), (-250, 1500));
    Ok(())
}

#[test]
fn save_snapshot_preserves_input_triggered_choice_processes_and_negative_window_is_safe(
) -> Result<()> {
    use chaos_interpreter::save::Snapshot;

    let root = tempdir()?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    // Negative window dimensions must not register an unloadable Window object.
    CreateWindow("neg_w", 10, 0, 0, -10, 100, false);
    CreateWindow("neg_h", 10, 0, 0, 100, -5, false);
    CreateWindow("zero_ok", 10, 0, 0, 0, 0, false);

    CreateChoice("a");
    CreateColor("a/MouseUsual/hit", 10, 0, 0, 8, 8, WHITE);
    CreateProcess("a/MouseOver/p", 0, 0, 0, "OnOverA");
    CreateProcess("a/MouseLeave/p", 0, 0, 0, "OnLeaveA");

    CreateChoice("b");
    CreateColor("b/MouseUsual/hit", 10, 20, 0, 8, 8, WHITE);
    CreateProcess("b/MouseOver/p", 0, 0, 0, "OnOverB");
    CreateProcess("b/MouseClick/p", 0, 0, 0, "OnClickB");

    SetNextFocus("a/MouseUsual/hit", "b/MouseUsual/hit", RIGHT);

    select {
        case a: { $picked = 1; }
        case b: { $picked = 2; }
    }
    $done = 1;
}
function OnOverA() { $over_a += 1; }
function OnLeaveA() { $leave_a += 1; }
function OnOverB() { $over_b += 1; }
function OnClickB() { $click_b += 1; }
"#,
    )?;

    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    run_to_end(&mut vm)?;
    assert!(vm.waiting_for_choice());
    assert!(vm.scene().unwrap().window(b"neg_w").is_none());
    assert!(vm.scene().unwrap().window(b"neg_h").is_none());
    assert!(vm.scene().unwrap().window(b"zero_ok").is_some());

    // 1. Save immediately after pointer hover (before vm.step()) and verify OnOverA runs on restore.
    vm.pointer(Some((2, 2)));
    let after_pointer = Snapshot::from_json_bytes(&vm.save_snapshot()?.to_json_bytes()?)?;
    let mut r_pointer = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    r_pointer.restore_snapshot(&after_pointer)?;
    run_to_end(&mut r_pointer)?;
    assert_eq!(
        r_pointer.variables.get(b"$over_a"),
        Some(&Value::Number(1.0))
    );

    // 2. Save immediately after keyboard navigate (before vm.step()) and verify OnLeaveA + OnOverB run on restore.
    r_pointer.navigate(b"RIGHT");
    let after_nav = Snapshot::from_json_bytes(&r_pointer.save_snapshot()?.to_json_bytes()?)?;
    let mut r_nav = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    r_nav.restore_snapshot(&after_nav)?;
    run_to_end(&mut r_nav)?;
    assert_eq!(r_nav.variables.get(b"$leave_a"), Some(&Value::Number(1.0)));
    assert_eq!(r_nav.variables.get(b"$over_b"), Some(&Value::Number(1.0)));

    // 3. Save immediately after confirm (before vm.step()) and verify OnClickB runs on restore.
    r_nav.confirm();
    let after_confirm = Snapshot::from_json_bytes(&r_nav.save_snapshot()?.to_json_bytes()?)?;
    let mut r_confirm = Vm::with_vfs(&ctx, vfs);
    r_confirm.restore_snapshot(&after_confirm)?;
    run_to_end(&mut r_confirm)?;
    assert_eq!(
        r_confirm.variables.get(b"$picked"),
        Some(&Value::Number(2.0))
    );
    assert_eq!(
        r_confirm.variables.get(b"$click_b"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(r_confirm.variables.get(b"$done"), Some(&Value::Number(1.0)));
    Ok(())
}

fn synth_wav_16(sample_rate: u32, channels: u16, frames: &[[i16; 2]]) -> Vec<u8> {
    let block_align = channels * 2;
    let byte_rate = sample_rate * u32::from(block_align);
    let mut pcm = Vec::with_capacity(frames.len() * usize::from(block_align));
    for &[l, r] in frames {
        pcm.extend_from_slice(&l.to_le_bytes());
        if channels >= 2 {
            pcm.extend_from_slice(&r.to_le_bytes());
        }
    }
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVEfmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&channels.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&block_align.to_le_bytes());
    body.extend_from_slice(&16u16.to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    body.extend_from_slice(&pcm);
    let mut wav = Vec::with_capacity(8 + body.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
    wav.extend_from_slice(&body);
    wav
}

#[test]
fn software_audio_drives_remain_duration_passage_amplitude_set_stream_suspend_and_wait_play(
) -> Result<()> {
    use chaos_interpreter::host::HeadlessHost;

    let root = tempdir()?;
    // 400 ms mono voice: [0..200ms) = 4000, [200..400ms) = 12000.
    let mut voice_frames = Vec::with_capacity(17_640);
    voice_frames.extend(std::iter::repeat_n([4_000i16, 4_000i16], 8_820));
    voice_frames.extend(std::iter::repeat_n([12_000i16, 12_000i16], 8_820));
    fs::write(
        root.path().join("voice.wav"),
        synth_wav_16(44_100, 1, &voice_frames),
    )?;
    // 600 ms stereo BGM with constant amplitude 6000.
    let bgm_frames = vec![[6_000i16, -6_000i16]; 26_460];
    fs::write(
        root.path().join("bgm.wav"),
        synth_wav_16(44_100, 2, &bgm_frames),
    )?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    CreateSound("bgm", BGM, "bgm");
    CreateSound("voice", VOICE, "voice");
    CreateColor("box", 1, 0, 0, 8, 8, WHITE);
    CreateMovie("mv", 1, 0, 0, false, false, "clip.nut");

    // DurationTime works even while Stopped; RemainTime is 0 while Stopped (native 0x461235).
    $dur_stopped = DurationTime("voice");
    $rem_stopped = RemainTime("voice");
    $amp_stopped = SoundAmplitude("voice");

    // CompulsorySuspend / EntrustSuspend toggle Sound::compulsory_suspend and safely skip non-sounds.
    Request("*", CompulsorySuspend);
    Request("bgm", Play);
    SetLoop("bgm", true);
    SetLoopPoint("bgm", 100, 400);

    Request("voice", Play);
    Request("voice", Disused);
    $rem_0 = RemainTime("voice");
    $amp_0 = SoundAmplitude("voice");

    Wait(100);
    $rem_100 = RemainTime("voice");
    $pass_100 = PassageTime("voice");

    // Valid SetStream seeks sound into the 12000-amplitude half; negative and >= duration are ignored.
    SetStream("voice", 250);
    $rem_seek = RemainTime("voice");
    $pass_seek = PassageTime("voice");
    $amp_seek = SoundAmplitude("voice");
    SetStream("voice", -50);
    SetStream("voice", 400);
    SetStream("voice", 9999);
    $pass_after_ignored = PassageTime("voice");

    // Seek movie with SetStream as well.
    SetStream("mv", 80);

    // Accelerate voice to 2x speed: remaining 150 ms finishes in 75 ms and wakes WaitPlay!
    SetFrequency("voice", 0, 2000, null);
    WaitPlay("voice", null);
    $woke_at = MilliTime();
    $rem_eof = RemainTime("voice");
    $amp_eof = SoundAmplitude("voice");

    // Switch BGM back to EntrustSuspend and verify loop-point wrap via SetStream + Wait.
    Request("bgm", EntrustSuspend);
    SetStream("bgm", 350);
    Wait(100);
    $bgm_pos = PassageTime("bgm");
}
"#,
    )?;

    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    let mut steps = 0;
    while steps < 500 {
        steps += 1;
        if vm.step()?.is_some() {
            continue;
        }
        if let Some(deadline) = vm.next_deadline() {
            vm.advance_to(deadline)?;
        } else {
            break;
        }
    }
    assert!(vm.position().is_none(), "VM stalled at {:?}", vm.position());

    assert_eq!(
        vm.variables.get(b"$dur_stopped"),
        Some(&Value::Number(400.0))
    );
    assert_eq!(vm.variables.get(b"$rem_stopped"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$amp_stopped"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$rem_0"), Some(&Value::Number(400.0)));
    assert_eq!(vm.variables.get(b"$amp_0"), Some(&Value::Number(4_000.0)));
    assert_eq!(vm.variables.get(b"$rem_100"), Some(&Value::Number(300.0)));
    assert_eq!(vm.variables.get(b"$pass_100"), Some(&Value::Number(100.0)));
    assert_eq!(vm.variables.get(b"$rem_seek"), Some(&Value::Number(150.0)));
    assert_eq!(vm.variables.get(b"$pass_seek"), Some(&Value::Number(250.0)));
    assert_eq!(
        vm.variables.get(b"$amp_seek"),
        Some(&Value::Number(12_000.0))
    );
    assert_eq!(
        vm.variables.get(b"$pass_after_ignored"),
        Some(&Value::Number(250.0))
    );
    // Woke at t = 100 (Wait) + 75 ms (150 ms remaining at 2x speed = 3307.5 output frames):
    // floor(175 * 44.1) = 7717 leaves 0.5 output frame (1 source frame), so EOF completes on ms 176.
    assert_eq!(vm.variables.get(b"$woke_at"), Some(&Value::Number(176.0)));
    // Disused voice auto-pruned on EOF -> queries return 0 and object is removed.
    assert_eq!(vm.variables.get(b"$rem_eof"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$amp_eof"), Some(&Value::Number(0.0)));
    assert!(vm.scene().unwrap().sounds().get(b"voice").is_none());

    // BGM seeked to 350 ms with loop points [100, 400), advanced 100 ms -> wrapped to 150 ms.
    assert_eq!(vm.variables.get(b"$bgm_pos"), Some(&Value::Number(150.0)));
    let bgm = vm.scene().unwrap().sounds().get(b"bgm").unwrap();
    assert!(!bgm.compulsory_suspend);
    assert!(!bgm.suspends_in_menu());
    Ok(())
}

#[test]
fn save_and_load_persists_audio_positions_compulsory_suspend_and_syncs_clock_on_rollback(
) -> Result<()> {
    use chaos_interpreter::host::HeadlessHost;
    use chaos_interpreter::save::Snapshot;
    use chaos_interpreter::scene::SceneScope;
    use chaos_interpreter::sound::Playback;

    let root = tempdir()?;
    let bgm_frames = vec![[5_000i16, -5_000i16]; 44_100]; // 1000 ms stereo
    let voice_frames = vec![[9_000i16, 9_000i16]; 22_050]; // 500 ms mono
    fs::write(
        root.path().join("bgm.wav"),
        synth_wav_16(44_100, 2, &bgm_frames),
    )?;
    fs::write(
        root.path().join("voice.wav"),
        synth_wav_16(44_100, 1, &voice_frames),
    )?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    CreateSound("bgm", BGM, "bgm");
    CreateSound("voice", VOICE, "voice");
    Request("bgm", CompulsorySuspend);
    Request("bgm", Play);
    SetLoop("bgm", true);
    Request("voice", Play);

    Wait(150);
    Request("voice", Pause);
    Wait(50);

    // At t = 200 ms: bgm is Playing at 200 ms, voice is Paused at 150 ms.
    Save(1);

    if (#reloaded == 0) {
        #reloaded = 1;
        // Advance far ahead to t = 700 ms, then Load(1) jumps guest time backwards to 200 ms!
        Wait(500);
        Load(1, false);
    }

    $after_load_bgm_pos = PassageTime("bgm");
    $after_load_voice_rem = RemainTime("voice");
    $after_load_voice_pass = PassageTime("voice");

    // Advance 50 ms after backward clock jump: audio clock MUST advance from 200 -> 250!
    Request("voice", Resume);
    Wait(50);
    $bgm_pos_250 = PassageTime("bgm");
    $voice_pos_250 = PassageTime("voice");
    $voice_rem_250 = RemainTime("voice");
}
"#,
    )?;

    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    for _ in 0..500 {
        if vm.step()?.is_some() {
            continue;
        }
        if let Some(deadline) = vm.next_deadline() {
            vm.advance_to(deadline)?;
        } else {
            break;
        }
    }
    assert!(vm.position().is_none(), "VM stalled at {:?}", vm.position());

    assert_eq!(
        vm.variables.get(b"$after_load_bgm_pos"),
        Some(&Value::Number(200.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_load_voice_rem"),
        Some(&Value::Number(350.0))
    );
    assert_eq!(
        vm.variables.get(b"$after_load_voice_pass"),
        Some(&Value::Number(150.0))
    );
    assert_eq!(
        vm.variables.get(b"$bgm_pos_250"),
        Some(&Value::Number(250.0))
    );
    assert_eq!(
        vm.variables.get(b"$voice_pos_250"),
        Some(&Value::Number(200.0))
    );
    assert_eq!(
        vm.variables.get(b"$voice_rem_250"),
        Some(&Value::Number(300.0))
    );
    let bgm = vm.scene().unwrap().sounds().get(b"bgm").unwrap();
    assert!(bgm.compulsory_suspend);
    assert!(bgm.suspends_in_menu());
    assert_eq!(bgm.playback, Playback::Playing);

    // Verify snapshot rollback when audio creation fails restores the live VM's audio positions.
    let bgm_id = vm
        .scene()
        .unwrap()
        .sound_id(SceneScope::ROOT, b"bgm")
        .unwrap();
    let live_pos_before = vm.host().audio().position_ms(bgm_id);
    assert_eq!(live_pos_before, 250);

    // Corrupt a saved snapshot by replacing `bgm.wav` with invalid audio on disk, capture a bad
    // snapshot referencing it, and verify restore fails transactionally leaving `bgm` at 250 ms.
    let saved = vm.host().read_save(1)?.unwrap();
    let mut bad_snapshot = Snapshot::from_json_bytes(&saved)?;
    fs::write(root.path().join("corrupt.wav"), b"not a wav")?;
    if let Some(scene) = &mut bad_snapshot.scene {
        for obj in &mut scene.objects {
            if let chaos_interpreter::save::SavedObjectPayload::Sound { path, .. } =
                &mut obj.payload
            {
                if path.0 == b"voice" {
                    path.0 = b"corrupt".to_vec();
                }
            }
        }
    }
    assert!(vm.restore_snapshot(&bad_snapshot).is_err());
    assert_eq!(vm.host().audio().position_ms(bgm_id), live_pos_before);
    assert!(vm.host().audio().is_playing(bgm_id));

    // Restoring a Playing non-looping sound whose saved position_ms >= duration_ms must stop at
    // EOF rather than restarting from frame 0, while a Playing looping sound wraps to loop_start.
    let mut eof_snapshot = Snapshot::from_json_bytes(&saved)?;
    if let Some(scene) = &mut eof_snapshot.scene {
        for obj in &mut scene.objects {
            if let chaos_interpreter::save::SavedObjectPayload::Sound {
                path,
                playback,
                looping,
                loop_points_ms,
                position_ms,
                ..
            } = &mut obj.payload
            {
                if path.0 == b"voice" {
                    *playback = chaos_interpreter::save::SavedPlayback::Playing;
                    *looping = false;
                    *position_ms = 500; // == duration_ms
                } else if path.0 == b"bgm" {
                    *playback = chaos_interpreter::save::SavedPlayback::Playing;
                    *looping = true;
                    *loop_points_ms = Some((200, 1000));
                    *position_ms = 1200; // > duration_ms
                }
            }
        }
    }
    vm.restore_snapshot(&eof_snapshot)?;
    let voice_after = vm.scene().unwrap().sounds().get(b"voice").unwrap();
    let voice_id = voice_after.sound_id();
    assert_eq!(voice_after.playback, Playback::Stopped);
    assert!(!vm.host().audio().is_playing(voice_id));
    assert_eq!(vm.host().audio().remain_ms(voice_id), 0);

    let bgm_after = vm.scene().unwrap().sounds().get(b"bgm").unwrap();
    let bgm_after_id = bgm_after.sound_id();
    assert_eq!(bgm_after.playback, Playback::Playing);
    assert!(vm.host().audio().is_playing(bgm_after_id));
    assert_eq!(vm.host().audio().position_ms(bgm_after_id), 200);
    Ok(())
}

#[test]
fn native_play_is_noop_while_playing_or_paused_and_set_stream_before_play_seeks_start() -> Result<()>
{
    use chaos_interpreter::host::HeadlessHost;
    use chaos_interpreter::sound::Playback;

    let root = tempdir()?;
    // 500 ms stereo WAV: [0..250ms) = 3,000, [250..500ms) = 15,000.
    let mut frames = Vec::with_capacity(22_050);
    frames.extend(std::iter::repeat_n([3_000i16, 3_000i16], 11_025));
    frames.extend(std::iter::repeat_n([15_000i16, 15_000i16], 11_025));
    fs::write(root.path().join("se.wav"), synth_wav_16(44_100, 2, &frames))?;

    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    // 1. SetStream before Play (real game pattern in ch03_064 / ch10_214) starts at the sought offset.
    CreateSound("s1", SE, "se");
    SetStream("s1", 300);
    Request("s1", Play);
    $s1_pos0 = PassageTime("s1");
    $s1_amp0 = SoundAmplitude("s1");

    // 2. Request(Play) on an already-Playing sound is a native no-op (0x4609D0): does not restart!
    Wait(50);
    Request("s1", Play);
    $s1_pos_after_replay = PassageTime("s1");

    // 3. Request(Play) on a Paused sound is a native no-op (0x4609D0): stays Paused until Resume!
    Request("s1", Pause);
    Request("s1", Play);
    Wait(50);
    $s1_pos_still_paused = PassageTime("s1");
    Request("s1", Resume);
    Wait(50);
    $s1_pos_after_resume = PassageTime("s1");

    // 4. Choice re-hover retriggers a still-playing MouseOver SE from frame 0 (native 0x441819).
    CreateChoice("btn");
    CreateColor("btn/MouseUsual/hit", 1, 0, 0, 20, 20, WHITE);
    CreateSound("btn/MouseOver/hover", SE, "se");
    select {
        case btn: {}
    }
}
"#,
    )?;

    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    for _ in 0..200 {
        if vm.step()?.is_some() {
            continue;
        }
        if vm.waiting_for_choice() {
            break;
        }
        if let Some(deadline) = vm.next_deadline() {
            vm.advance_to(deadline)?;
        } else {
            break;
        }
    }
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.variables.get(b"$s1_pos0"), Some(&Value::Number(300.0)));
    assert_eq!(
        vm.variables.get(b"$s1_amp0"),
        Some(&Value::Number(15_000.0))
    );
    assert_eq!(
        vm.variables.get(b"$s1_pos_after_replay"),
        Some(&Value::Number(350.0))
    );
    assert_eq!(
        vm.variables.get(b"$s1_pos_still_paused"),
        Some(&Value::Number(350.0))
    );
    assert_eq!(
        vm.variables.get(b"$s1_pos_after_resume"),
        Some(&Value::Number(400.0))
    );

    // Hover button -> advance 120 ms (hover SE still playing at 120 ms) -> leave -> hover again ->
    // hover SE must retrigger from 0 ms!
    let now = vm.guest_time_ms();
    vm.pointer(Some((5, 5)));
    let hover_id = vm
        .scene()
        .unwrap()
        .sounds()
        .get(b"btn/MouseOver/hover")
        .unwrap()
        .sound_id();
    assert!(vm.host().audio().is_playing(hover_id));
    vm.advance_to(now + 120)?;
    assert_eq!(vm.host().audio().position_ms(hover_id), 120);
    vm.pointer(None);
    vm.pointer(Some((5, 5)));
    assert!(vm.host().audio().is_playing(hover_id));
    assert_eq!(vm.host().audio().position_ms(hover_id), 0);

    // Advance only the backend past `hover`'s 500 ms duration (simulating a real-time SdlAudio
    // EOF before `Scene::advance_to_with` reconciles playback), and verify `Snapshot::capture`
    // records Stopped with position_ms = 0 instead of Playing @ 0.
    assert_eq!(
        vm.scene()
            .unwrap()
            .sounds()
            .get(b"btn/MouseOver/hover")
            .unwrap()
            .playback,
        Playback::Playing
    );
    vm.host_mut().audio_mut().advance_to(now + 700);
    assert!(!vm.host().audio().is_playing(hover_id));
    let snap = chaos_interpreter::save::Snapshot::capture(&vm, None)?;
    let hover_saved = snap
        .scene
        .as_ref()
        .unwrap()
        .objects
        .iter()
        .find_map(|o| match &o.payload {
            chaos_interpreter::save::SavedObjectPayload::Sound {
                playback,
                position_ms,
                ..
            } if o.node.name.0 == b"btn/MouseOver/hover" => Some((*playback, *position_ms)),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        hover_saved,
        (chaos_interpreter::save::SavedPlayback::Stopped, 0)
    );
    Ok(())
}

#[test]
fn choice_retriggers_paused_or_seeked_sound_movie_set_stream_ignores_eof_and_pause_after_eof_stops(
) -> Result<()> {
    use chaos_interpreter::host::HeadlessHost;
    use chaos_interpreter::sound::Playback;

    let root = tempdir()?;
    let frames = vec![[6_000i16, 6_000i16]; 22_050]; // 500 ms WAV
    fs::write(root.path().join("se.wav"), synth_wav_16(44_100, 2, &frames))?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = context(
        br#"
chapter main {
    // 1. Choice sound seeked while Stopped or Paused mid-stream must restart from 0 ms on hover.
    CreateChoice("btn");
    CreateColor("btn/MouseUsual/hit", 1, 0, 0, 20, 20, WHITE);
    CreateSound("btn/MouseOver/hover", SE, "se");
    SetStream("btn/MouseOver/hover", 300);

    // 2. Movie SetStream >= duration_ms (200 ms) must be ignored without stopping or corrupting frame.
    CreateMovie("mv", 1, 0, 0, false, false, "clip.nut");
    Wait(40);
    SetStream("mv", 9999);
    SetStream("mv", 200);
    $mv_dur = DurationTime("mv");
    $mv_rem = RemainTime("mv");

    // 3. Separate sound for EOF-then-Pause race check.
    CreateSound("s", SE, "se");
    Request("s", Play);
    WaitKey();
    Request("s", Pause);
    $s_rem_after_pause = RemainTime("s");

    select {
        case btn: {}
    }
}
"#,
    )?;

    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    // Run until WaitKey() (after Wait(40) and out-of-range Movie SetStream calls).
    for _ in 0..200 {
        if vm.step()?.is_some() {
            continue;
        }
        if let Some(deadline) = vm.next_deadline() {
            vm.advance_to(deadline)?;
        } else {
            break;
        }
    }

    // Movie must still be playing at its 40 ms picture (not stopped/clobbered by SetStream(9999/200)).
    let mv = vm.scene().unwrap().movie(b"mv").unwrap();
    assert!(mv.is_playing(), "out-of-range SetStream stopped movie");
    assert_eq!(mv.frame_pts_us(), 40_000);
    assert_eq!(vm.variables.get(b"$mv_dur"), Some(&Value::Number(200.0)));
    assert_eq!(vm.variables.get(b"$mv_rem"), Some(&Value::Number(160.0)));

    // Simulate real-time SdlAudio reaching EOF on "s" right before `Request("s", Pause)`, then
    // restore the headless mixer clock epoch back to `now` for subsequent `vm.advance_to` calls.
    let s_id = vm.scene().unwrap().sounds().get(b"s").unwrap().sound_id();
    let now = vm.guest_time_ms();
    vm.host_mut().audio_mut().advance_to(now + 600);
    vm.host_mut().audio_mut().sync_clock_ms(now);
    assert!(!vm.host().audio().is_playing(s_id));

    // Wake WaitKey -> executes `Request("s", Pause)` and parks at `select`.
    vm.key_pressed();
    for _ in 0..200 {
        if vm.step()?.is_some() {
            continue;
        }
        if vm.waiting_for_choice() {
            break;
        }
    }
    assert!(vm.waiting_for_choice());
    assert_eq!(
        vm.scene().unwrap().sounds().get(b"s").unwrap().playback,
        Playback::Stopped,
        "Pause after backend EOF must settle to Stopped, not resurrect Paused at 0 ms"
    );
    assert_eq!(
        vm.variables.get(b"$s_rem_after_pause"),
        Some(&Value::Number(0.0))
    );

    // Hover button whose sound was pre-seeked to 300 ms while Stopped -> must restart from 0 ms!
    let hover_id = vm
        .scene()
        .unwrap()
        .sounds()
        .get(b"btn/MouseOver/hover")
        .unwrap()
        .sound_id();
    assert_eq!(vm.host().audio().position_ms(hover_id), 300);
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.host().audio().playback_state(hover_id), (true, 0));

    // Advance 150 ms, pause hover sound manually on backend & scene, leave and re-hover -> restarts at 0 ms!
    let t = vm.guest_time_ms();
    vm.advance_to(t + 150)?;
    assert_eq!(vm.host().audio().position_ms(hover_id), 150);
    vm.pointer(None);
    vm.host_mut().audio_mut().pause_if_playing(hover_id);
    assert_eq!(vm.host().audio().playback_state(hover_id), (false, 150));
    vm.pointer(Some((5, 5)));
    assert_eq!(vm.host().audio().playback_state(hover_id), (true, 0));
    Ok(())
}

#[test]
fn movie_eof_save_restore_paused_ignored_set_stream_and_audio_sync_hardening() -> Result<()> {
    use chaos_interpreter::host::HeadlessHost;
    use chaos_interpreter::scene::SceneScope;
    use chaos_interpreter::sound::{AudioBackend, Playback, SoundId, SoundSource};
    use std::cell::RefCell;
    use std::rc::Rc;

    let root = tempdir()?;
    let frames = vec![[8_000i16, 8_000i16]; 8_820]; // 200 ms WAV
    fs::write(root.path().join("se.wav"), synth_wav_16(44_100, 2, &frames))?;
    fs::write(
        root.path().join("se2.wav"),
        synth_wav_16(44_100, 2, &frames),
    )?;
    fs::write(
        root.path().join("clip.nut"),
        include_bytes!("../fixtures/movie_timestamps.nut"),
    )?;
    let vfs = Vfs::mount(root.path())?;

    // 1. Finished non-looping movie saved at EOF must stay at EOF (final frame + RemainTime==0)
    //    across Save/Load even if SetStream was previously used before EOF.
    let ctx = context(
        br#"
chapter main {
    CreateMovie("mv", 1, 0, 0, false, false, "clip.nut");
    SetStream("mv", 80);
    Wait(224);
    $rem_before = RemainTime("mv");
    Save(1);
    WaitKey();
}
"#,
    )?;
    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    for _ in 0..200 {
        if vm.step()?.is_some() {
            continue;
        }
        if let Some(d) = vm.next_deadline() {
            vm.advance_to(d)?;
        } else {
            break;
        }
    }
    assert_eq!(vm.variables.get(b"$rem_before"), Some(&Value::Number(0.0)));
    assert_eq!(
        vm.scene().unwrap().movie(b"mv").unwrap().frame_pts_us(),
        160_000
    );
    assert!(vm.scene().unwrap().movie(b"mv").unwrap().is_finished());

    vm.load_save(1, false)?;
    let mv_restored = vm.scene().unwrap().movie(b"mv").unwrap();
    assert!(!mv_restored.is_playing());
    assert!(mv_restored.is_finished());
    assert_eq!(mv_restored.frame_pts_us(), 160_000);
    assert_eq!(
        vm.scene()
            .unwrap()
            .remain_time_with(SceneScope::ROOT, b"mv", vm.host().audio()),
        0
    );

    // 2. Paused movie on container without header duration (`clip.nut`) must keep its exact
    //    displayed frame when an out-of-range SetStream(9999) is ignored.
    let ctx2 = context(
        br#"
chapter main {
    CreateMovie("mv", 1, 0, 0, false, false, "clip.nut");
    Wait(39);
    Wait(6);
    Request("mv", Pause);
    SetStream("mv", 9999);
    WaitKey();
}
"#,
    )?;
    let mut vm2 = Vm::with_host(
        &ctx2,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    while vm2.step()?.is_some() {}
    vm2.advance_to(39)?;
    while vm2.step()?.is_some() {}
    vm2.advance_to(45)?;
    while vm2.step()?.is_some() {}
    let mv2 = vm2.scene().unwrap().movie(b"mv").unwrap();
    assert!(!mv2.is_playing());
    assert_eq!(mv2.frame_pts_us(), 0);

    // 3. Restoring a Stopped sound with out-of-range position_ms >= duration_ms must ignore the
    //    out-of-range offset so a subsequent Request(Play) plays normally from frame 0, while
    //    restoring a Paused non-looping sound at position_ms >= duration_ms settles to Stopped.
    let ctx3 = context(
        br#"
chapter main {
    CreateSound("s_stop", SE, "se");
    CreateSound("s_pause", SE, "se2");
    Request("s_pause", Play);
    Request("s_pause", Pause);
    Save(2);
    WaitKey();
    Request("s_stop", Play);
    $rem_play = RemainTime("s_stop");
    $rem_pause = RemainTime("s_pause");
}
"#,
    )?;
    let mut vm3 = Vm::with_host(
        &ctx3,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::with_software_audio()),
    );
    while vm3.step()?.is_some() {}
    let raw = vm3.host().read_save(2)?.unwrap();
    let json = String::from_utf8(raw)?;
    let tampered = json.replace("\"position_ms\": 0", "\"position_ms\": 500");
    assert_ne!(json, tampered);
    vm3.host_mut().write_save(2, tampered.as_bytes())?;
    vm3.load_save(2, false)?;
    assert_eq!(
        vm3.scene()
            .unwrap()
            .sounds()
            .get(b"s_pause")
            .unwrap()
            .playback,
        Playback::Stopped
    );
    while vm3.step()?.is_some() {}
    vm3.key_pressed();
    while vm3.step()?.is_some() {}
    assert_eq!(vm3.variables.get(b"$rem_play"), Some(&Value::Number(200.0)));
    assert_eq!(vm3.variables.get(b"$rem_pause"), Some(&Value::Number(0.0)));

    // 4. Two-phase `sync_all_audio` rollback: if restoring sound #2 fails `audio.create`, sound #1
    //    must NEVER be started (`Playback::Playing`) on the backend before rollback!
    // 5. `activate_state` on a non-tracking backend must emit `Stopped` before `Playing` when a
    //    choice sound was `Paused` even at `position_ms == 0`.
    struct SpyAudio {
        events: Rc<RefCell<Vec<(SoundId, &'static str)>>>,
        fail_on_create_count: Rc<RefCell<Option<usize>>>,
        creates: usize,
    }
    impl AudioBackend for SpyAudio {
        fn create(&mut self, id: SoundId, _src: &SoundSource) -> Result<()> {
            self.creates += 1;
            self.events.borrow_mut().push((id, "create"));
            if *self.fail_on_create_count.borrow() == Some(self.creates) {
                anyhow::bail!("simulated audio create failure");
            }
            Ok(())
        }
        fn remove(&mut self, id: SoundId) {
            self.events.borrow_mut().push((id, "remove"));
        }
        fn set_playback(&mut self, id: SoundId, p: Playback) {
            let tag = match p {
                Playback::Stopped => "stop",
                Playback::Playing => "play",
                Playback::Paused => "pause",
            };
            self.events.borrow_mut().push((id, tag));
        }
    }

    let events = Rc::new(RefCell::new(Vec::new()));
    let fail_on = Rc::new(RefCell::new(None));
    let ctx4 = context(
        br#"
chapter main {
    CreateSound("a", SE, "se");
    Request("a", Play);
    CreateSound("b", SE, "se2");
    Request("b", Play);
    CreateChoice("btn");
    CreateColor("btn/MouseUsual/hit", 1, 0, 0, 20, 20, WHITE);
    CreateSound("btn/MouseOver/hover", SE, "se");
    Request("btn/MouseOver/hover", Play);
    Request("btn/MouseOver/hover", Pause);
    Save(3);
    select {
        case btn: {}
    }
}
"#,
    )?;
    let mut vm4 = Vm::with_host(
        &ctx4,
        Arc::clone(&vfs),
        Box::new(HeadlessHost::new().with_audio(Box::new(SpyAudio {
            events: Rc::clone(&events),
            fail_on_create_count: Rc::clone(&fail_on),
            creates: 0,
        }))),
    );
    while vm4.step()?.is_some() {}
    assert!(vm4.waiting_for_choice());

    // Hover button whose sound is Paused at pos 0 on non-tracking backend -> must Stop then Play!
    events.borrow_mut().clear();
    let hover_id = vm4
        .scene()
        .unwrap()
        .sounds()
        .get(b"btn/MouseOver/hover")
        .unwrap()
        .sound_id();
    vm4.pointer(Some((5, 5)));
    assert_eq!(
        *events.borrow(),
        vec![(hover_id, "stop"), (hover_id, "play")],
        "Paused choice sound at pos=0 on non-tracking backend must stop before playing"
    );

    // Fail Load on the 2nd sound's create (after 3 initial creates -> create #5 fails):
    // Sound #1 ("a") must NEVER receive "play" during the failed new-scene sync!
    events.borrow_mut().clear();
    *fail_on.borrow_mut() = Some(5);
    assert!(vm4.load_save(3, false).is_err());
    let log = events.borrow();
    let first_remove_idx = log.iter().position(|&(_, tag)| tag == "remove").unwrap();
    // After clearing old scene (3 removes), new scene creates #1, fails #2, removes #1, then rolls back.
    // Find the window between the initial clear and the rollback creates.
    let new_sync_start = log[first_remove_idx..]
        .iter()
        .position(|&(_, tag)| tag == "create")
        .unwrap()
        + first_remove_idx;
    let rollback_remove = log[new_sync_start..]
        .iter()
        .position(|&(_, tag)| tag == "remove")
        .unwrap()
        + new_sync_start;
    assert!(
        !log[new_sync_start..=rollback_remove]
            .iter()
            .any(|&(_, tag)| tag == "play"),
        "failed sync_all_audio started playback on sound #1 before sound #2 opened: {:?}",
        &log[new_sync_start..=rollback_remove]
    );
    Ok(())
}

#[test]
fn toggle_and_sync_fullscreen_update_common_var_and_handle_full_table() -> Result<()> {
    use chaos_interpreter::host::{HeadlessHost, Host, HostRequest, WallDateTime};
    use chaos_interpreter::sound::AudioBackend;
    use std::cell::RefCell;
    use std::rc::Rc;

    let dir = tempdir()?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = context(
        br#"
chapter main {
    CreateChoice("ok");
    CreateColor("ok/MouseUsual/hit", 1, 0, 0, 16, 16, WHITE);
    WaitKey();
    select {
        case ok: { $picked = 1; }
    }
    $after_select = 1;
}
"#,
    )?;

    let requests = Rc::new(RefCell::new(Vec::new()));
    struct RecordHost {
        inner: HeadlessHost,
        requests: Rc<RefCell<Vec<HostRequest>>>,
    }
    impl Host for RecordHost {
        fn wall_datetime(&self) -> WallDateTime {
            self.inner.wall_datetime()
        }
        fn unix_time_secs(&self) -> i64 {
            self.inner.unix_time_secs()
        }
        fn milli_time_ms(&self) -> u64 {
            self.inner.milli_time_ms()
        }
        fn set_guest_time_ms(&mut self, ms: u64) {
            self.inner.set_guest_time_ms(ms);
        }
        fn audio(&self) -> &dyn AudioBackend {
            self.inner.audio()
        }
        fn audio_mut(&mut self) -> &mut dyn AudioBackend {
            self.inner.audio_mut()
        }
        fn write_common(&mut self, bytes: &[u8]) -> Result<()> {
            self.inner.write_common(bytes)
        }
        fn read_common(&self) -> Result<Option<Vec<u8>>> {
            self.inner.read_common()
        }
        fn on_request(&mut self, request: HostRequest) {
            self.requests.borrow_mut().push(request.clone());
            self.inner.on_request(request);
        }
    }

    let mut vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(RecordHost {
            inner: HeadlessHost::new(),
            requests: Rc::clone(&requests),
        }),
    );
    while vm.step()?.is_some() {}
    assert!(!vm.system().window_full);

    // Toggle fullscreen on -> updates SystemState, #SYSTEM_window_full, emits SetFullscreen(true).
    vm.toggle_fullscreen();
    assert!(vm.system().window_full);
    assert_eq!(
        vm.variables.get(b"#SYSTEM_window_full"),
        Some(&Value::Number(1.0))
    );
    assert_eq!(*requests.borrow(), vec![HostRequest::SetFullscreen(true)]);
    // Must not wake WaitKey().
    assert!(vm.step()?.is_none());

    // Advance into `select`: neither `toggle_fullscreen` nor `sync_fullscreen_state` may wake or
    // dismiss an active `select` choice wait (native `0x4744E0`/`0x4746B0`).
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(vm.waiting_for_choice());
    vm.toggle_fullscreen();
    assert!(vm.step()?.is_none());
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.variables.get(b"$after_select"), None);
    vm.toggle_fullscreen();
    assert!(vm.step()?.is_none());
    assert!(vm.waiting_for_choice());
    assert_eq!(vm.variables.get(b"$after_select"), None);

    // sync_fullscreen_state updates both state and variable without emitting SetFullscreen
    // or waking `select`.
    vm.sync_fullscreen_state(false);
    assert!(vm.step()?.is_none());
    assert!(vm.waiting_for_choice());
    assert!(!vm.system().window_full);
    assert_eq!(
        vm.variables.get(b"#SYSTEM_window_full"),
        Some(&Value::Number(0.0))
    );
    assert_eq!(
        *requests.borrow(),
        vec![
            HostRequest::SetFullscreen(true),
            HostRequest::SetFullscreen(false),
            HostRequest::SetFullscreen(true),
        ]
    );

    // Redundant sync_fullscreen_state(false) is a no-op.
    vm.sync_fullscreen_state(false);
    assert_eq!(
        *requests.borrow(),
        vec![
            HostRequest::SetFullscreen(true),
            HostRequest::SetFullscreen(false),
            HostRequest::SetFullscreen(true),
        ]
    );

    // Save common and reload into a fresh VM -> fullscreen + aspect state persist across restarts,
    // emitting SetVideoAspectMode before SetFullscreen so startup never flashes STRETCH.
    vm.toggle_fullscreen();
    vm.variables
        .set(b"#SYSTEM_video_aspect_fixed", Value::Number(2.0))?;
    vm.save_common()?;
    let saved_common = vm.host().read_common()?.expect("common saved");
    let mut fresh_host = HeadlessHost::new();
    fresh_host.common_data = Some(saved_common);
    let fresh_requests = Rc::new(RefCell::new(Vec::new()));
    let mut fresh_vm = Vm::with_host(
        &ctx,
        Arc::clone(&vfs),
        Box::new(RecordHost {
            inner: fresh_host,
            requests: Rc::clone(&fresh_requests),
        }),
    );
    assert!(fresh_vm.load_common()?);
    assert!(fresh_vm.system().window_full);
    assert_eq!(fresh_vm.system().video_aspect_fixed, 2);
    assert_eq!(
        *fresh_requests.borrow(),
        vec![
            HostRequest::SetVideoAspectMode(2),
            HostRequest::SetFullscreen(true),
        ]
    );

    // Full common variable table: toggle_fullscreen must still toggle SystemState and emit
    // HostRequest::SetFullscreen cleanly without panicking (native `0x474695` null-check).
    let cap_requests = Rc::new(RefCell::new(Vec::new()));
    let mut cap_vm = Vm::with_host(
        &ctx,
        vfs,
        Box::new(RecordHost {
            inner: HeadlessHost::new(),
            requests: Rc::clone(&cap_requests),
        }),
    );
    let remaining = 2048 - cap_vm.variables.common_entries().len();
    for i in 0..remaining {
        cap_vm
            .variables
            .set(format!("#cap{i}").as_bytes(), Value::Number(0.0))?;
    }
    cap_vm.toggle_fullscreen();
    assert!(cap_vm.system().window_full);
    assert!(cap_vm.variables.get(b"#SYSTEM_window_full").is_none());
    assert_eq!(
        *cap_requests.borrow(),
        vec![HostRequest::SetFullscreen(true)]
    );
    Ok(())
}

#[test]
fn cursor_auto_hide_allowed_matches_native_0x466d80_and_show_cursor_gates() -> Result<()> {
    use chaos_interpreter::host::HeadlessHost;

    let dir = tempdir()?;
    fs::write(
        dir.path().join("menu.nss"),
        br#"
chapter main {
    WaitKey();
}
"#,
    )?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    WaitKey();
    $SYSTEM_show_cursor = true;
    WaitKey();
    $SYSTEM_show_cursor = false;
    WaitKey();
    $SYSTEM_menu_lock = true;
    WaitKey();
    $SYSTEM_menu_lock = false;
    WaitKey();
    $SYSTEM_menu_enable = true;
    WaitKey();
    $SYSTEM_menu_enable = false;
    WaitKey();
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, Arc::clone(&vfs), Box::new(HeadlessHost::new()));

    // Default startup (`0x465F1A`): show_cursor == false, unlocked gameplay -> auto-hide allowed.
    assert!(!vm.system().show_cursor);
    while vm.step()?.is_some() {}
    assert!(vm.cursor_auto_hide_allowed());

    // `$SYSTEM_show_cursor = true` pins cursor visible (disables auto-hide).
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(vm.system().show_cursor);
    assert!(!vm.cursor_auto_hide_allowed());

    // `$SYSTEM_show_cursor = false` releases pin (auto-hide allowed again).
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(!vm.system().show_cursor);
    assert!(vm.cursor_auto_hide_allowed());

    // `$SYSTEM_menu_lock = true` (title screen / credits) disables auto-hide.
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(!vm.cursor_auto_hide_allowed());
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(vm.cursor_auto_hide_allowed());

    // `$SYSTEM_menu_enable = true` (e.g. extra_tips / menus) disables auto-hide.
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(!vm.cursor_auto_hide_allowed());
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(vm.cursor_auto_hide_allowed());

    // Overlay mode `400` (`0x190`) disables auto-hide even when `$SYSTEM_menu_enable == 0`.
    assert!(vm.open_overlay(b"menu.nss", true)?);
    while vm.step()?.is_some() {}
    assert!(vm.is_overlay_active());
    assert!(!vm.cursor_auto_hide_allowed());
    vm.key_pressed();
    while vm.step()?.is_some() {}
    assert!(!vm.is_overlay_active());
    assert!(vm.cursor_auto_hide_allowed());
    Ok(())
}

#[test]
fn native_script_quirks_missing_include_fallback_empty_rhs_and_braced_assign() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("present.nss"),
        br#"
function 215_GoodEnd() {
    $good_end = 42;
}
function ReEntrant($x) {
    if ($first == 0) {
        $first = 1;
        ReEntrant($busy_arg += 7);
        ReEntrant(Center, NULL);
    }
}
"#,
    )?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
#include "missing_intermission.nss"
#include "present.nss"
chapter main {
    // 1. Stray unrecognized token (`>` in ch01_006:47330) and `< 3`-byte expression starters (`0x42D25B`).
    >
    +
    -
    $
    #
    ()
    $after_stray = 1;

    // 2. Suffix function call (`ch10_215_...()` -> `215_...()`), zero-arg missing call,
    //    typo calls (`Wai(100)`, `CraeteBG(100, 500, "x")`, bare-arg `TypoBare(Center, @bg)`),
    //    and busy re-entrant calls (both expression side-effect and bare-arg fallback).
    ch10_215_GoodEnd();
    MissingZeroArg();
    Wai(100);
    CraeteBG(100, 500, "x");
    TypoBare(Center, @bg, NULL);
    ReEntrant(0);

    // 3. Empty RHS assignment split at newline (`ch08_156:28174` `{#TIPS = \ntrue;}`).
    #empty_num =
    true;
    $empty_str = "keep_type";
    $empty_str =
    $after_empty = 9;

    // 4. Semicolon-less braced single statements (boot ch10 lines 103..120).
    $a = 1;
    $b = 0;
    $c = 1;
    $count = 0;
    if($a == 1){$count+=1}
    if($b == 1){$count+=1}
    if($c == 1){$count+=1}
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, Arc::clone(&vfs));
    for _ in 0..500 {
        if vm.step()?.is_none() {
            break;
        }
    }
    assert!(vm.position().is_none(), "VM stalled at {:?}", vm.position());
    assert_eq!(vm.variables.get(b"$after_stray"), Some(&Value::Number(1.0)));
    assert_eq!(vm.variables.get(b"$good_end"), Some(&Value::Number(42.0)));
    assert_eq!(vm.variables.get(b"$busy_arg"), Some(&Value::Number(7.0)));
    assert_eq!(vm.variables.get(b"#empty_num"), Some(&Value::Number(0.0)));
    assert_eq!(
        vm.variables.get(b"$empty_str"),
        Some(&Value::Text(Vec::new()))
    );
    assert_eq!(vm.variables.get(b"$after_empty"), Some(&Value::Number(9.0)));
    assert_eq!(vm.variables.get(b"$count"), Some(&Value::Number(2.0)));

    // Inspection mode (`Vm::new`, no scene) still reports strict errors on unknown statements/calls.
    let strict_ctx = context(b"\nchapter main {\n    >\n}\n")?;
    let mut strict_vm = Vm::new(&strict_ctx);
    assert!(strict_vm.step().is_err());
    Ok(())
}

#[test]
fn set_volume_and_set_loop_point_skip_non_digit_args_per_0x412060() -> Result<()> {
    use chaos_interpreter::host::HeadlessHost;

    let dir = tempdir()?;
    let frames = vec![[3_000i16, -3_000i16]; 44_100]; // 1000 ms stereo
    fs::write(dir.path().join("bgm.wav"), synth_wav_16(44_100, 2, &frames))?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    CreateSound("bgm", BGM, "bgm");
    Request("bgm", Play);
    SetVolume("bgm", 0, 800, null);
    SetPan("bgm", 0, -250, null);
    SetFrequency("bgm", 0, 1200, null);
    SetLoopPoint("bgm", 100, 400);
    // Translation typo arguments (`ch08_166:1011` `200&`, `0&`) must be silently skipped
    // across all four `0x412060`-validated audio commands (`SetVolume`, `SetPan`, `SetFrequency`, `SetLoopPoint`).
    SetVolume("bgm", 200&, 0&, false);
    SetPan("bgm", 200&, 500, null);
    SetFrequency("bgm", 200&, 800, null);
    SetLoopPoint("bgm", 10&, 300);
    SetLoopPoint("bgm", 50, 300&);
    // Valid arg 2 with atoi-parsed arg 3 still applies (native `0x40ED30`).
    SetVolume("bgm", 0, 650&, null);
    // Native `0x460A80` relative `@<n>` / `@$var` volume (and missing `@$undef` no-op).
    SetVolume("bgm", 0, @-150, null);
    $dv = 75;
    SetVolume("bgm", 0, @$dv, null);
    SetVolume("bgm", 0, @$undef_delta, null);
    // Omitted arg 3 parses as `""` -> `0`, stopping playback on a separate track (`0x460C11`).
    CreateSound("bgm2", BGM, "bgm");
    Request("bgm2", Play);
    SetVolume("bgm2", 0);
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_host(&ctx, vfs, Box::new(HeadlessHost::with_software_audio()));
    while vm.step()?.is_some() {}
    assert!(vm.position().is_none(), "VM stalled at {:?}", vm.position());
    let bgm = vm.scene().unwrap().sounds().get(b"bgm").unwrap();
    assert_eq!(bgm.volume, 575);
    assert_eq!(bgm.pan, -250);
    assert_eq!(bgm.frequency, 1200);
    assert_eq!(bgm.loop_points_ms, Some((100, 400)));
    assert_eq!(bgm.playback, chaos_interpreter::sound::Playback::Playing);
    let bgm2 = vm.scene().unwrap().sounds().get(b"bgm2").unwrap();
    assert_eq!(bgm2.volume, 0);
    assert_eq!(bgm2.playback, chaos_interpreter::sound::Playback::Stopped);
    Ok(())
}

#[test]
fn worker_positive_wait_under_skip_yields_without_starving_foreground() -> Result<()> {
    let dir = tempdir()?;
    fs::write(
        dir.path().join("main.nss"),
        br#"
chapter main {
    $SYSTEM_skip_absolute = true;
    $SYSTEM_skip = true;
    CreateProcess("lip", 150, 0, 0, "LipWorker");
    CreateProcess("lower", 150, 0, 0, "LowerWorker");
    Request("lip", Start);
    Request("lower", Start);
    // Foreground Wait(10) still truncates to 0 ms under 32x skip.
    $t0 = MilliTime();
    Wait(10);
    $t1 = MilliTime();
    // Foreground Wait(128) advances 4 ms under 32x skip while workers advance cooperatively.
    Wait(128);
    $t2 = MilliTime();
    Delete("lip");
    Delete("lower");
}
function LipWorker() {
    while (1) {
        $lip_ticks += 1;
        Wait(20);
    }
}
function LowerWorker() {
    while (1) {
        $lower_ticks += 1;
        wait 20;
    }
}
"#,
    )?;
    let vfs = Vfs::mount(dir.path())?;
    let ctx = ScriptContext::load(&vfs, b"main.nss", b"main")?;
    let mut vm = Vm::with_vfs(&ctx, vfs);
    let mut steps = 0usize;
    while steps < 2_000 {
        if vm.step()?.is_some() {
            steps += 1;
            continue;
        }
        let Some(d) = vm.next_deadline() else { break };
        vm.advance_to(d)?;
    }
    assert!(vm.position().is_none(), "VM stalled at {:?}", vm.position());
    assert!(
        steps < 500,
        "workers must not busy-loop under skip (steps={steps})"
    );
    assert_eq!(vm.variables.get(b"$t0"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$t1"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$t2"), Some(&Value::Number(4.0)));
    let lip = match vm.variables.get(b"$lip_ticks") {
        Some(Value::Number(n)) => *n as i32,
        other => panic!("expected numeric $lip_ticks, got {other:?}"),
    };
    let lower = match vm.variables.get(b"$lower_ticks") {
        Some(Value::Number(n)) => *n as i32,
        other => panic!("expected numeric $lower_ticks, got {other:?}"),
    };
    assert!(
        (1..=6).contains(&lip),
        "expected bounded lip ticks, got {lip}"
    );
    assert!(
        (1..=6).contains(&lower),
        "expected bounded lower ticks, got {lower}"
    );
    Ok(())
}
