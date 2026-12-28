//! X11 keyboard mapping (evdev + 8 -> keysyms) and the fallback XKB keymap for
//! `zwp_virtual_keyboard_v1`.

/// Return `(normal_keysym, shifted_keysym)` for an X11 keycode (`8..=255`).
/// Standard Linux evdev mapping: `x11_keycode = evdev_keycode + 8`.
pub fn keysyms_for_x11_keycode(kc: u8) -> (u32, u32) {
    match kc {
        9 => (0xff1b, 0xff1b),   // Escape
        10 => (0x0031, 0x0021),  // 1 !
        11 => (0x0032, 0x0040),  // 2 @
        12 => (0x0033, 0x0023),  // 3 #
        13 => (0x0034, 0x0024),  // 4 $
        14 => (0x0035, 0x0025),  // 5 %
        15 => (0x0036, 0x005e),  // 6 ^
        16 => (0x0037, 0x0026),  // 7 &
        17 => (0x0038, 0x002a),  // 8 *
        18 => (0x0039, 0x0028),  // 9 (
        19 => (0x0030, 0x0029),  // 0 )
        20 => (0x002d, 0x005f),  // - _
        21 => (0x003d, 0x002b),  // = +
        22 => (0xff08, 0xff08),  // BackSpace
        23 => (0xff09, 0xfe20),  // Tab / ISO_Left_Tab
        24 => (0x0071, 0x0051),  // q Q
        25 => (0x0077, 0x0057),  // w W
        26 => (0x0065, 0x0045),  // e E
        27 => (0x0072, 0x0052),  // r R
        28 => (0x0074, 0x0054),  // t T
        29 => (0x0079, 0x0059),  // y Y
        30 => (0x0075, 0x0055),  // u U
        31 => (0x0069, 0x0049),  // i I
        32 => (0x006f, 0x004f),  // o O
        33 => (0x0070, 0x0050),  // p P
        34 => (0x005b, 0x007b),  // [ {
        35 => (0x005d, 0x007d),  // ] }
        36 => (0xff0d, 0xff0d),  // Return
        37 => (0xffe3, 0xffe3),  // Control_L
        38 => (0x0061, 0x0041),  // a A
        39 => (0x0073, 0x0053),  // s S
        40 => (0x0064, 0x0044),  // d D
        41 => (0x0066, 0x0046),  // f F
        42 => (0x0067, 0x0047),  // g G
        43 => (0x0068, 0x0048),  // h H
        44 => (0x006a, 0x004a),  // j J
        45 => (0x006b, 0x004b),  // k K
        46 => (0x006c, 0x004c),  // l L
        47 => (0x003b, 0x003a),  // ; :
        48 => (0x0027, 0x0022),  // ' "
        49 => (0x0060, 0x007e),  // ` ~
        50 => (0xffe1, 0xffe1),  // Shift_L
        51 => (0x005c, 0x007c),  // \ |
        52 => (0x007a, 0x005a),  // z Z
        53 => (0x0078, 0x0058),  // x X
        54 => (0x0063, 0x0043),  // c C
        55 => (0x0076, 0x0056),  // v V
        56 => (0x0062, 0x0042),  // b B
        57 => (0x006e, 0x004e),  // n N
        58 => (0x006d, 0x004d),  // m M
        59 => (0x002c, 0x003c),  // , <
        60 => (0x002e, 0x003e),  // . >
        61 => (0x002f, 0x003f),  // / ?
        62 => (0xffe2, 0xffe2),  // Shift_R
        64 => (0xffe9, 0xffe9),  // Alt_L
        65 => (0x0020, 0x0020),  // space
        66 => (0xffe5, 0xffe5),  // Caps_Lock
        67 => (0xffbe, 0xffbe),  // F1
        68 => (0xffbf, 0xffbf),  // F2
        69 => (0xffc0, 0xffc0),  // F3
        70 => (0xffc1, 0xffc1),  // F4
        71 => (0xffc2, 0xffc2),  // F5
        72 => (0xffc3, 0xffc3),  // F6
        73 => (0xffc4, 0xffc4),  // F7
        74 => (0xffc5, 0xffc5),  // F8
        75 => (0xffc6, 0xffc6),  // F9
        76 => (0xffc7, 0xffc7),  // F10
        77 => (0xff7f, 0xff7f),  // Num_Lock
        95 => (0xffc8, 0xffc8),  // F11
        96 => (0xffc9, 0xffc9),  // F12
        104 => (0xff8d, 0xff8d), // KP_Enter
        105 => (0xffe4, 0xffe4), // Control_R
        108 => (0xffea, 0xffea), // Alt_R
        110 => (0xff50, 0xff50), // Home
        111 => (0xff52, 0xff52), // Up
        112 => (0xff55, 0xff55), // Page_Up
        113 => (0xff51, 0xff51), // Left
        114 => (0xff53, 0xff53), // Right
        115 => (0xff57, 0xff57), // End
        116 => (0xff54, 0xff54), // Down
        117 => (0xff56, 0xff56), // Page_Down
        118 => (0xff63, 0xff63), // Insert
        119 => (0xffff, 0xffff), // Delete
        133 => (0xffeb, 0xffeb), // Super_L
        134 => (0xffec, 0xffec), // Super_R
        _ => (0, 0),
    }
}

/// Minimal complete XKB keymap string for `zwp_virtual_keyboard_v1`.
/// Used only when the seat has no keyboard to copy the layout from.
///
/// The compositor expands the includes and forwards the result to every client, XWayland among
/// them, so this has to be a complete keymap: XWayland crashes on one that leaves out the
/// canonical key types.
pub const VIRTUAL_XKB_KEYMAP: &str = r#"xkb_keymap {
    xkb_keycodes { include "evdev+aliases(qwerty)" };
    xkb_types { include "complete" };
    xkb_compat { include "complete" };
    xkb_symbols { include "pc+us+inet(evdev)" };
};
"#;
