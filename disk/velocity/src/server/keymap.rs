//! What the keys mean, as Linux programs want to be told: a table in the
//! language of xkb. It's a US keyboard, as in Velora's own terminal, whose
//! table of characters it's made from.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use crate::sys;
use crate::terminal::keys::{SHIFT, character};

/// Keys without a character, by Linux's number and xkb's name.
const NAMED: [(u32, &str); 51] = [
    (1, "Escape"), (14, "BackSpace"), (15, "Tab, ISO_Left_Tab"), (28, "Return"),
    (59, "F1"), (60, "F2"), (61, "F3"), (62, "F4"), (63, "F5"), (64, "F6"),
    (65, "F7"), (66, "F8"), (67, "F9"), (68, "F10"), (87, "F11"), (88, "F12"),
    // The numbers' block, which always gives numbers.
    (55, "KP_Multiply"), (71, "KP_7"), (72, "KP_8"), (73, "KP_9"), (74, "KP_Subtract"), (75, "KP_4"), (76, "KP_5"), (77, "KP_6"),
    (78, "KP_Add"), (79, "KP_1"), (80, "KP_2"), (81, "KP_3"), (82, "KP_0"), (83, "KP_Decimal"), (96, "KP_Enter"), (98, "KP_Divide"),
    (70, "Scroll_Lock"), (86, "less, greater"), (99, "Print"), (102, "Home"), (103, "Up"), (104, "Prior"), (105, "Left"), (106, "Right"),
    (107, "End"), (108, "Down"), (109, "Next"), (110, "Insert"), (111, "Delete"),
    (113, "XF86AudioMute"), (114, "XF86AudioLowerVolume"), (115, "XF86AudioRaiseVolume"), (117, "KP_Equal"), (119, "Pause"), (127, "Menu"),
];

/// Those that are held down with others, and which of xkb's eight each is.
const HELD: [(u32, &str, &str); 10] = [
    (42, "Shift_L", "Shift"), (54, "Shift_R", "Shift"), (58, "Caps_Lock", "Lock"), (29, "Control_L", "Control"), (97, "Control_R", "Control"),
    (56, "Alt_L", "Mod1"), (100, "Alt_R", "Mod1"), (69, "Num_Lock", "Mod2"), (125, "Super_L", "Mod4"), (126, "Super_R", "Mod4"),
];

/// How they're shifted, and what those that are held do.
const RULES: &str = r#"xkb_types "velora" {
    virtual_modifiers NumLock, Alt, Super;
    type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; };
    type "TWO_LEVEL" { modifiers = Shift; map[Shift] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Shift"; };
    type "ALPHABETIC" { modifiers = Shift + Lock; map[Shift] = Level2; map[Lock] = Level2; level_name[Level1] = "Base"; level_name[Level2] = "Caps"; };
};
xkb_compatibility "velora" {
    virtual_modifiers NumLock, Alt, Super;
    interpret Num_Lock + AnyOf(all) { virtualModifier = NumLock; action = LockMods(modifiers = NumLock); };
    interpret Alt_L + AnyOf(all) { virtualModifier = Alt; action = SetMods(modifiers = modMapMods, clearLocks); };
    interpret Alt_R + AnyOf(all) { virtualModifier = Alt; action = SetMods(modifiers = modMapMods, clearLocks); };
    interpret Super_L + AnyOf(all) { virtualModifier = Super; action = SetMods(modifiers = modMapMods, clearLocks); };
    interpret Super_R + AnyOf(all) { virtualModifier = Super; action = SetMods(modifiers = modMapMods, clearLocks); };
    interpret Any + Exactly(Lock) { action = LockMods(modifiers = Lock); };
    interpret Any + AnyOf(all) { action = SetMods(modifiers = modMapMods, clearLocks); };
};
"#;

/// All of it.
fn text() -> String {
    // (xkb counts the keys from 8.)
    let mut codes = String::from("xkb_keymap {\nxkb_keycodes \"velora\" {\n    minimum = 8;\n    maximum = 255;\n");
    let mut meanings = String::from("xkb_symbols \"velora\" {\n    name[Group1] = \"English (US)\";\n");
    let mut add = |code: u32, how: &str, means: &str| {
        codes += &format!("    <K{code}> = {};\n", code + 8);
        meanings += &format!("    key <K{code}> {{ {how}[ {means} ] }};\n");
    };
    for (code, name) in NAMED {
        add(code, "", name);
    }
    for (code, name, _) in HELD {
        add(code, "repeat = no, ", name);
    }
    for code in (0..128).filter(|code| NAMED.iter().all(|(named, _)| named != code)) {
        if let (Some(plain), Some(shifted)) = (character(code, 0), character(code, SHIFT)) {
            add(code, "", &format!("{:#x}, {:#x}", plain as u32, shifted as u32));
        }
    }
    for (code, _, which) in HELD {
        meanings += &format!("    modifier_map {which} {{ <K{code}> }};\n");
    }
    format!("{codes}}};\n{RULES}{meanings}}};\n}};\n")
}

/// A file with it, for one program (which could write to it), and how long it
/// is.
pub fn file() -> io::Result<(File, u32)> {
    // It ends with a 0, as in C.
    let text = text() + "\0";
    let file = sys::shared_memory(c"keymap", text.len())?;
    file.write_all_at(text.as_bytes(), 0)?;
    Ok((file, text.len() as u32))
}

#[test]
fn has_every_key_once() {
    let text = text();
    if let Ok(path) = std::env::var("KEYMAP") {
        std::fs::write(path, &text).unwrap();
    }
    for code in (0..128).filter(|&code| character(code, 0).is_some()) {
        assert_eq!(text.matches(&format!("key <K{code}> ")).count(), 1, "key {code}");
    }
    assert!(text.contains("key <K30> { [ 0x61, 0x41 ] };") && text.contains("key <K3> { [ 0x32, 0x40 ] };"));
    assert_eq!(text.matches('{').count(), text.matches('}').count());
}
