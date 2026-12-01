use anyhow::Result;
use nss_emulator::script::vm::{Action, Value, Vm};
use nss_emulator::script::ScriptContext;
use nss_emulator::vfs::Vfs;
use std::fs;
use tempfile::tempdir;

fn context(source: &[u8]) -> Result<ScriptContext> {
    let root = tempdir()?;
    fs::write(root.path().join("test.nss"), source)?;
    ScriptContext::load(&Vfs::mount(root.path())?, b"test.nss", b"main")
}

fn run_to_end(vm: &mut Vm<'_>) -> Result<()> {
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
        ("$text+=3", "text += is pending"),
        ("$n+=.5", "require a leading digit"),
        ("$n+=++$x", "multiple unary prefixes"),
        ("$n+=--$x", "multiple unary prefixes"),
        ("$out=($n+=1)+($n+=!!1)", "multiple unary prefixes"),
        ("$n+=+-2", "multiple unary prefixes"),
        ("$n+=$x++", "postfix increment"),
        ("$n+=(true)", "nonterminal boolean"),
        ("$n+=true*2", "nonterminal boolean"),
        (
            "$r=(($n+=2)==7)",
            "equality with a compound assignment operand",
        ),
        (
            "$r=($fresh+=2==2)",
            "equality with a compound assignment operand",
        ),
        (
            "$r=($n==($n+=2))",
            "equality with a compound assignment operand",
        ),
        ("$n-=1", "unsupported assignment"),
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
        let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    vm.variables.set_random_seed(1);
    for i in 0..2048 {
        for prefix in ['$', '#'] {
            vm.variables
                .set(format!("{prefix}slot{i}").as_bytes(), Value::Number(9.0))?;
        }
    }
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"#fresh"), Some(&Value::Number(0.0)));
    assert_eq!(vm.variables.get(b"$fresh"), Some(&Value::Number(67.0)));
    for i in 0..2048 {
        for prefix in ['$', '#'] {
            let name = format!("{prefix}slot{i}");
            assert!(vm.variables.get(name.as_bytes()).is_none(), "{name}");
        }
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    run_to_end(&mut vm)?;
    let sound = vm.sounds().unwrap().get(b"a").unwrap();
    assert!(sound.locked);
    assert_eq!(sound.playback, nss_emulator::sound::Playback::Playing);
    assert_eq!(vm.variables.get(b"$later"), Some(&Value::Number(1.0)));
    Ok(())
}

#[test]
fn pending_handler_reports_file_frame_and_pc() -> Result<()> {
    let ctx = context(b"\nchapter main { WaitText(); }\n")?;
    let mut vm = Vm::new(&ctx);
    let message = format!("{:#}", vm.step().unwrap_err());
    assert!(
        message.contains("test.nss / main at byte 16")
            && message.contains("native handler WaitText")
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
        ("VIDEO", "VIDEO capture is pending"),
        ("png", "reading PNG header"),
        ("bmp", "BMP texture decoding is pending"),
        ("npsi", "NPSI texture decoding is pending"),
        ("truncated", "reading JPEG header"),
        ("cg/ev123.JPG", "gallery progress is pending"),
    ] {
        let script = format!("\nchapter main {{\n CreateColor(\"logo\", 10, 2, 3, 8, 1, BLACK);\n CreateTexture(\"logo\", 1, 4, 5, \"{source}\");\n $done=1;\n}}\n");
        let ctx = context(script.as_bytes())?;
        let mut vm = Vm::with_vfs(&ctx, &vfs);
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
fn pending_screen_transition_preserves_the_existing_action_on_retry() -> Result<()> {
    let script = r#"
chapter main {
    CreateColor("sprite", 0, 0, 0, 4, 1, WHITE);
    LoadImage("map", "SCREEN");
    DrawTransition("missing", 0, 0, 1000, 100, LINEAR, "SCREEN", true);
    DrawTransition("map", 0, 0, 1000, 100, LINEAR, "SCREEN", true);
    DrawTransition("sprite", 120, 0, 1000, 100, LINEAR, "map.jpg", false);
    DrawTransition("sprite", 0, 0, 1000, 100, LINEAR, "SCREEN", true);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    for _ in 0..5 {
        vm.step()?.unwrap();
    }
    let pc = script.rfind("DrawTransition").unwrap();
    for _ in 0..2 {
        let err = format!("{:#}", vm.step().unwrap_err());
        assert!(
            err.contains("DrawTransition SCREEN capture per target is pending"),
            "{err}"
        );
        assert_eq!(vm.position().unwrap().1, pc);
        assert_eq!(
            vm.scene()
                .unwrap()
                .action_left(b"sprite", b"DrawTransition"),
            120
        );
        assert!(vm.variables.get(b"$done").is_none());
    }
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
        let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
        (r#""@", 0, @$delta"#, "relative Fade variable"),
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
        let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    for _ in 0..3 {
        vm.step()?.unwrap();
    }
    let handles = |vm: &Vm<'_>| {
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
    run_to_end(&mut vm)?;
    assert_eq!(vm.variables.get(b"$continued"), Some(&Value::Number(1.)));
    assert_eq!(vm.scene().unwrap().rectangle(b"same").unwrap().priority, 7);
    Ok(())
}

#[test]
fn screen_textures_capture_each_statement_before_replacing_its_destination() -> Result<()> {
    use nss_emulator::scene::TextureSource;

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
    let mut vm = Vm::with_vfs(&ctx, &vfs);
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
