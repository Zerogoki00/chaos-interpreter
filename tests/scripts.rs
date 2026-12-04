use anyhow::Result;
use chaos_interpreter::script::{index_file, Kind, ScriptContext};
use chaos_interpreter::vfs::Vfs;
use std::fs;
use tempfile::tempdir;

#[test]
fn file_slots_follow_depth_first_includes() -> Result<()> {
    let root = tempdir()?;
    fs::write(
        root.path().join("first"),
        b"#include \"child\"\r\nchapter hidden { }\r\nfunction F() { }",
    )?;
    fs::write(root.path().join("child"), b"\r\nfunction F() { }")?;
    fs::write(root.path().join("boot"), b"#include \"first\"\r\n// #include \"missing\"\r\n/* /* #include \"missing\" */ */\r\n#include \"child\"\r\nchapter main { }\r\n")?;
    let vfs = Vfs::mount(root.path())?;
    let ctx = ScriptContext::load(&vfs, b"boot", b"main")?;
    let paths: Vec<_> = ctx.files.iter().map(|s| s.path.as_slice()).collect();
    assert_eq!(paths, [b"boot".as_slice(), b"first", b"child", b"child"]);
    assert_eq!(ctx.files[1].frames.len(), 1);
    assert_eq!(ctx.files[1].frames[0].kind, Kind::Function);
    Ok(())
}

#[test]
fn nested_declarations_revisit_the_file_suffix_in_native_order() -> Result<()> {
    let s = b"\r\nchapter main {\r\n cut inner { Wait(0); }\r\n scene next { Wait(0); }\r\n}\r\nfunction later() { Wait(0); }\r\n";
    let frames = index_file(s, true)?;
    let actual: Vec<_> = frames.iter().map(|f| (f.kind, f.body, f.end)).collect();
    // Offsets and repeated frame instances from the x86 declaration scanner.
    assert_eq!(
        actual,
        [
            (Kind::Chapter, 16, 68),
            (Kind::Cut, 30, 39),
            (Kind::Scene, 56, 65),
            (Kind::Function, 90, 99),
            (Kind::Scene, 56, 65),
            (Kind::Function, 90, 99),
            (Kind::Function, 90, 99),
        ]
    );
    assert_eq!(frames[0].skips, [(19, 40), (44, 66)]);
    Ok(())
}

#[test]
fn readers_keep_their_own_quote_and_whitespace_rules() -> Result<()> {
    let s = b"\nfunction F(\"who\", first , x) {\r\n// begin: fake \xa0\r\n\"\x83\x5c\"; /* { /* } */ } */\r\n<PRE box>\r\n[t1]\r\n\x81\x40text{ x; }\r\n{ y; }[t2]other</PRE>\r\n}\r\n";
    let f = index_file(s, true)?;
    assert_eq!(f.len(), 2);
    let main = &f[0];
    assert_eq!(&s[main.begin..main.begin + 5], b" fake");
    assert!(main.formals[0].quoted);
    assert_eq!(main.formals[1].name, b"first ");
    assert_eq!(main.labels.len(), 2);
    let first = &main.labels[0];
    let last = &main.labels[1];
    assert_eq!(first.box_name, b"box");
    assert_eq!(first.text_id, b"t1");
    assert_eq!(&s[first.start..=first.end], b"\x81\x40text{ x; }\r\n{ y; }");
    assert_eq!(&s[last.start..=last.end], b"other<");
    assert_eq!(f[1].kind, Kind::Inline);
    assert_eq!(&s[f[1].body..=f[1].end], b" x; }\r\n{ y; ");
    assert_eq!(s[main.skips[0].1], b'\r');
    Ok(())
}

#[test]
fn invalid_script_reports_source_offset() {
    let err = index_file(b"\nchapter main { \r\n/* } */", true).unwrap_err();
    assert_eq!(err.to_string(), "unclosed brace at byte 14");
}
