//! The X11 keysyms and modifier bits that the configuration uses.
//!
//! The key tables are keyed on X keysyms, and both frontends have to agree on
//! them: X11 gets a keysym from a key event, Windows derives one from a virtual
//! key. Keeping the constants in one portable module is what lets `config.rs`
//! stay a single source of configuration for both builds.

/// Modifier bits, numbered as X11 does. The Windows frontend builds the same
/// mask from the state of the modifier keys.
pub const ShiftMask: u32 = 1 << 0;
pub const LockMask: u32 = 1 << 1;
pub const ControlMask: u32 = 1 << 2;
pub const Mod1Mask: u32 = 1 << 3;
pub const Mod2Mask: u32 = 1 << 4;
pub const Mod3Mask: u32 = 1 << 5;
pub const Mod4Mask: u32 = 1 << 6;
pub const Mod5Mask: u32 = 1 << 7;


/// Keysyms as 64-bit values, matching `KeySym`.
pub const XK_0: u64 = 0x030;
pub const XK_BackSpace: u64 = 0xFF08;
pub const XK_Break: u64 = 0xFF6B;
pub const XK_C: u64 = 0x043;
pub const XK_Delete: u64 = 0xFFFF;
pub const XK_Down: u64 = 0xFF54;
pub const XK_End: u64 = 0xFF57;
pub const XK_F: u64 = 0x046;
pub const XK_F1: u64 = 0xFFBE;
pub const XK_F10: u64 = 0xFFC7;
pub const XK_F11: u64 = 0xFFC8;
pub const XK_F12: u64 = 0xFFC9;
pub const XK_F13: u64 = 0xFFCA;
pub const XK_F14: u64 = 0xFFCB;
pub const XK_F15: u64 = 0xFFCC;
pub const XK_F16: u64 = 0xFFCD;
pub const XK_F17: u64 = 0xFFCE;
pub const XK_F18: u64 = 0xFFCF;
pub const XK_F19: u64 = 0xFFD0;
pub const XK_F2: u64 = 0xFFBF;
pub const XK_F20: u64 = 0xFFD1;
pub const XK_F21: u64 = 0xFFD2;
pub const XK_F22: u64 = 0xFFD3;
pub const XK_F23: u64 = 0xFFD4;
pub const XK_F24: u64 = 0xFFD5;
pub const XK_F25: u64 = 0xFFD6;
pub const XK_F26: u64 = 0xFFD7;
pub const XK_F27: u64 = 0xFFD8;
pub const XK_F28: u64 = 0xFFD9;
pub const XK_F29: u64 = 0xFFDA;
pub const XK_F3: u64 = 0xFFC0;
pub const XK_F30: u64 = 0xFFDB;
pub const XK_F31: u64 = 0xFFDC;
pub const XK_F32: u64 = 0xFFDD;
pub const XK_F33: u64 = 0xFFDE;
pub const XK_F34: u64 = 0xFFDF;
pub const XK_F35: u64 = 0xFFE0;
pub const XK_F4: u64 = 0xFFC1;
pub const XK_F5: u64 = 0xFFC2;
pub const XK_F6: u64 = 0xFFC3;
pub const XK_F7: u64 = 0xFFC4;
pub const XK_F8: u64 = 0xFFC5;
pub const XK_F9: u64 = 0xFFC6;
pub const XK_Home: u64 = 0xFF50;
pub const XK_ISO_Left_Tab: u64 = 0xfe20;
pub const XK_Insert: u64 = 0xFF63;
pub const XK_KP_0: u64 = 0xFFB0;
pub const XK_KP_1: u64 = 0xFFB1;
pub const XK_KP_2: u64 = 0xFFB2;
pub const XK_KP_3: u64 = 0xFFB3;
pub const XK_KP_4: u64 = 0xFFB4;
pub const XK_KP_5: u64 = 0xFFB5;
pub const XK_KP_6: u64 = 0xFFB6;
pub const XK_KP_7: u64 = 0xFFB7;
pub const XK_KP_8: u64 = 0xFFB8;
pub const XK_KP_9: u64 = 0xFFB9;
pub const XK_KP_Add: u64 = 0xFFAB;
pub const XK_KP_Begin: u64 = 0xFF9D;
pub const XK_KP_Decimal: u64 = 0xFFAE;
pub const XK_KP_Delete: u64 = 0xFF9F;
pub const XK_KP_Divide: u64 = 0xFFAF;
pub const XK_KP_Down: u64 = 0xFF99;
pub const XK_KP_End: u64 = 0xFF9C;
pub const XK_KP_Enter: u64 = 0xFF8D;
pub const XK_KP_Home: u64 = 0xFF95;
pub const XK_KP_Insert: u64 = 0xFF9E;
pub const XK_KP_Left: u64 = 0xFF96;
pub const XK_KP_Multiply: u64 = 0xFFAA;
pub const XK_KP_Next: u64 = 0xFF9B;
pub const XK_KP_Prior: u64 = 0xFF9A;
pub const XK_KP_Right: u64 = 0xFF98;
pub const XK_KP_Subtract: u64 = 0xFFAD;
pub const XK_KP_Up: u64 = 0xFF97;
pub const XK_Left: u64 = 0xFF51;
pub const XK_Next: u64 = 0xFF56;
pub const XK_Num_Lock: u64 = 0xFF7F;
pub const XK_Print: u64 = 0xFF61;
pub const XK_Prior: u64 = 0xFF55;
pub const XK_Return: u64 = 0xFF0D;
pub const XK_Right: u64 = 0xFF53;
pub const XK_Up: u64 = 0xFF52;
pub const XK_V: u64 = 0x056;
pub const XK_Y: u64 = 0x059;
pub const XK_equal: u64 = 0x03d;
pub const XK_minus: u64 = 0x02d;
pub const XK_plus: u64 = 0x02b;
pub const XK_underscore: u64 = 0x05f;

/// Mouse buttons, numbered as X11 does. `config.rs` binds them to actions and
/// the Windows frontend maps WM_*BUTTON* to the same numbers.
pub const Button1: u32 = 1;
pub const Button2: u32 = 2;
pub const Button3: u32 = 3;
pub const Button4: u32 = 4;
pub const Button5: u32 = 5;

/// Letter keysyms, needed by the search bar.
pub const XK_Escape: u64 = 0xFF1B;
pub const XK_a: u64 = 0x61;
pub const XK_b: u64 = 0x62;
pub const XK_c: u64 = 0x63;
pub const XK_d: u64 = 0x64;
pub const XK_e: u64 = 0x65;
pub const XK_f: u64 = 0x66;
pub const XK_g: u64 = 0x67;
pub const XK_h: u64 = 0x68;
pub const XK_i: u64 = 0x69;
pub const XK_j: u64 = 0x6A;
pub const XK_k: u64 = 0x6B;
pub const XK_l: u64 = 0x6C;
pub const XK_m: u64 = 0x6D;
pub const XK_n: u64 = 0x6E;
pub const XK_o: u64 = 0x6F;
pub const XK_p: u64 = 0x70;
pub const XK_q: u64 = 0x71;
pub const XK_r: u64 = 0x72;
pub const XK_s: u64 = 0x73;
pub const XK_t: u64 = 0x74;
pub const XK_u: u64 = 0x75;
pub const XK_v: u64 = 0x76;
pub const XK_w: u64 = 0x77;
pub const XK_x: u64 = 0x78;
pub const XK_y: u64 = 0x79;
pub const XK_z: u64 = 0x7A;
pub const XK_A: u64 = 0x41;
pub const XK_B: u64 = 0x42;
pub const XK_D: u64 = 0x44;
pub const XK_E: u64 = 0x45;
pub const XK_G: u64 = 0x47;
pub const XK_H: u64 = 0x48;
pub const XK_I: u64 = 0x49;
pub const XK_J: u64 = 0x4A;
pub const XK_K: u64 = 0x4B;
pub const XK_L: u64 = 0x4C;
pub const XK_M: u64 = 0x4D;
pub const XK_N: u64 = 0x4E;
pub const XK_O: u64 = 0x4F;
pub const XK_P: u64 = 0x50;
pub const XK_Q: u64 = 0x51;
pub const XK_R: u64 = 0x52;
pub const XK_S: u64 = 0x53;
pub const XK_T: u64 = 0x54;
pub const XK_U: u64 = 0x55;
pub const XK_W: u64 = 0x57;
pub const XK_X: u64 = 0x58;
pub const XK_Z: u64 = 0x5A;

pub const XK_Tab: u64 = 0xFF09;

/// Button state bits, as X11 numbers them.
pub const Button1Mask: u32 = 1 << 8;
pub const Button2Mask: u32 = 1 << 9;
pub const Button3Mask: u32 = 1 << 10;
pub const Button4Mask: u32 = 1 << 11;
pub const Button5Mask: u32 = 1 << 12;
