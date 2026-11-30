//! The kitty terminal graphics protocol.
//!
//! Images are sent with APC sequences (`ESC _ G <keys> ; <payload> ESC \`).
//! This module keeps the images, their placements on the screen, animation
//! frames and the chunked uploads in progress, and answers the commands.  It
//! knows nothing about X11: `ximage.rs` draws what `Graphics::items` and the
//! Unicode placeholder lookups describe.
//!
//! Placements are anchored to a cell.  Their row is relative to the top of
//! the screen, so it becomes negative once the image scrolls into the
//! history, and the terminal moves them along with the text through
//! `scroll`, `shift` and the anchors used by re-wrapping.
//!
//! The protocol is described in kitty's `docs/graphics-protocol.rst`.

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The Unicode placeholder character for images (`U+10EEEE`).
pub const PLACEHOLDER: u32 = 0x10EEEE;

/// Storage quota per screen, as in kitty.
pub const QUOTA: usize = 320 * 1024 * 1024;
/// Largest accepted image width or height.
pub const MAX_DIM: u32 = 10000;
/// Largest amount of (decoded, decompressed) data accepted for one image.
pub const MAX_DATA: usize = 4 * (MAX_DIM as usize) * (MAX_DIM as usize);
/// Longest chain of relative placements.
pub const MAX_DEPTH: usize = 8;
/// Gap of new animation frames, in milliseconds.
pub const DEFAULT_GAP: u32 = 40;

/// Images with a z-index below this are drawn under non-default cell
/// backgrounds (`INT32_MIN / 2`).
pub const Z_BELOW_BG: i32 = i32::MIN / 2;

/// Combining characters that encode row and column numbers (and the most
/// significant byte of the image id) after a placeholder, in order:
/// kitty's `gen/rowcolumn-diacritics.txt`.
pub static DIACRITICS: [u32; 297] = [
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B,
    0x034C, 0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367,
    0x0368, 0x0369, 0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485,
    0x0486, 0x0487, 0x0592, 0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D,
    0x059E, 0x059F, 0x05A0, 0x05A1, 0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610,
    0x0611, 0x0612, 0x0613, 0x0614, 0x0615, 0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A,
    0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8, 0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF,
    0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB, 0x06EC, 0x0730, 0x0732, 0x0733,
    0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743, 0x0745, 0x0747, 0x0749,
    0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3, 0x0816, 0x0817,
    0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822, 0x0823,
    0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75,
    0x1A76, 0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F,
    0x1B70, 0x1B71, 0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0,
    0x1DC1, 0x1DC3, 0x1DC4, 0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1,
    0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5, 0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC,
    0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1, 0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DFE,
    0x20D0, 0x20D1, 0x20D4, 0x20D5, 0x20D6, 0x20D7, 0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9,
    0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0, 0x2DE1, 0x2DE2, 0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6,
    0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC, 0x2DED, 0x2DEE, 0x2DEF, 0x2DF0, 0x2DF1,
    0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8, 0x2DF9, 0x2DFA, 0x2DFB, 0x2DFC,
    0x2DFD, 0x2DFE, 0x2DFF, 0xA66F, 0xA67C, 0xA67D, 0xA6F0, 0xA6F1, 0xA8E0, 0xA8E1, 0xA8E2,
    0xA8E3, 0xA8E4, 0xA8E5, 0xA8E6, 0xA8E7, 0xA8E8, 0xA8E9, 0xA8EA, 0xA8EB, 0xA8EC, 0xA8ED,
    0xA8EE, 0xA8EF, 0xA8F0, 0xA8F1, 0xAAB0, 0xAAB2, 0xAAB3, 0xAAB7, 0xAAB8, 0xAABE, 0xAABF,
    0xAAC1, 0xFE20, 0xFE21, 0xFE22, 0xFE23, 0xFE24, 0xFE25, 0xFE26, 0x10A0F, 0x10A38,
    0x1D185, 0x1D186, 0x1D187, 0x1D188, 0x1D189, 0x1D1AA, 0x1D1AB, 0x1D1AC, 0x1D1AD, 0x1D242,
    0x1D243, 0x1D244,
];

/// The number a placeholder diacritic stands for.
pub fn diacritic_value(u: u32) -> Option<u32> {
    DIACRITICS.binary_search(&u).ok().map(|i| i as u32)
}

// `Glyph::ph` packs the three diacritics of a placeholder cell, 9 bits each
// (value + 1, 0 when absent): row, column and the image id's high byte.
pub fn ph_get(ph: u32, k: u32) -> Option<u32> {
    match (ph >> (9 * k)) & 0x1ff {
        0 => None,
        v => Some(v - 1),
    }
}

/// Add the next diacritic to a placeholder cell; false when all three are
/// already there.
pub fn ph_push(ph: &mut u32, value: u32) -> bool {
    for k in 0..3 {
        if ph_get(*ph, k).is_none() {
            *ph |= ((value & 0x1ff) + 1) << (9 * k);
            return true;
        }
    }
    false
}

static UID: AtomicU64 = AtomicU64::new(1);

fn uid() -> u64 {
    UID.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// The control data of a graphics command, with the protocol's defaults.
#[allow(non_snake_case)]
#[derive(Clone, Debug)]
pub struct Cmd {
    pub a: u8,
    pub q: u32,
    pub e: u8,
    pub f: u32,
    pub t: u8,
    pub s: u32,
    pub v: u32,
    pub S: u32,
    pub O: u32,
    pub i: u32,
    pub I: u32,
    pub p: u32,
    pub o: u8,
    pub m: u32,
    pub N: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub X: u32,
    pub Y: u32,
    pub c: u32,
    pub r: u32,
    pub C: u32,
    pub U: u32,
    pub z: i32,
    pub P: u32,
    pub Q: u32,
    pub H: i32,
    pub V: i32,
    pub d: u8,
    /// The keys as sent, for feature queries and chunk detection.
    pub keys: Vec<(u8, Vec<u8>)>,
}

impl Default for Cmd {
    fn default() -> Self {
        Cmd {
            a: b't',
            q: 0,
            e: 0,
            f: 32,
            t: b'd',
            s: 0,
            v: 0,
            S: 0,
            O: 0,
            i: 0,
            I: 0,
            p: 0,
            o: 0,
            m: 0,
            N: 0,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            X: 0,
            Y: 0,
            c: 0,
            r: 0,
            C: 0,
            U: 0,
            z: 0,
            P: 0,
            Q: 0,
            H: 0,
            V: 0,
            d: b'a',
            keys: Vec::new(),
        }
    }
}

impl Cmd {
    pub fn has(&self, key: u8) -> bool {
        self.keys.iter().any(|(k, _)| *k == key)
    }
}

fn parse_int(v: &[u8]) -> Option<i64> {
    let (neg, digits) = match v.first() {
        Some(b'-') => (true, &v[1..]),
        Some(b'+') => (false, &v[1..]),
        _ => (false, v),
    };
    if digits.is_empty() || digits.len() > 12 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n: i64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some(if neg { -n } else { n })
}

/// Parse the control data (`a=T,f=100,...`).  Malformed data makes the
/// whole command invalid; unknown keys are ignored.
pub fn parse(ctrl: &[u8]) -> Option<Cmd> {
    let mut c = Cmd::default();
    for kv in ctrl.split(|&b| b == b',') {
        if kv.is_empty() {
            continue;
        }
        if kv.len() < 2 || kv[1] != b'=' {
            return None;
        }
        let key = kv[0];
        let val = &kv[2..];
        match key {
            b'a' | b't' | b'o' | b'd' | b'e' => {
                if val.len() != 1 {
                    return None;
                }
                let ch = val[0];
                match key {
                    b'a' => c.a = ch,
                    b't' => c.t = ch,
                    b'o' => c.o = ch,
                    b'd' => c.d = ch,
                    _ => c.e = ch,
                }
            }
            b'z' | b'H' | b'V' => {
                let n = parse_int(val)?;
                if n < i32::MIN as i64 || n > i32::MAX as i64 {
                    return None;
                }
                let n = n as i32;
                match key {
                    b'z' => c.z = n,
                    b'H' => c.H = n,
                    _ => c.V = n,
                }
            }
            _ => {
                let n = parse_int(val)?;
                if n < 0 || n > u32::MAX as i64 {
                    return None;
                }
                let n = n as u32;
                match key {
                    b'q' => c.q = n,
                    b'f' => c.f = n,
                    b's' => c.s = n,
                    b'v' => c.v = n,
                    b'S' => c.S = n,
                    b'O' => c.O = n,
                    b'i' => c.i = n,
                    b'I' => c.I = n,
                    b'p' => c.p = n,
                    b'm' => c.m = n,
                    b'N' => c.N = n,
                    b'x' => c.x = n,
                    b'y' => c.y = n,
                    b'w' => c.w = n,
                    b'h' => c.h = n,
                    b'X' => c.X = n,
                    b'Y' => c.Y = n,
                    b'c' => c.c = n,
                    b'r' => c.r = n,
                    b'C' => c.C = n,
                    b'U' => c.U = n,
                    b'P' => c.P = n,
                    b'Q' => c.Q = n,
                    _ => {}
                }
            }
        }
        c.keys.push((key, val.to_vec()));
    }
    Some(c)
}

/// The reply to a command, following kitty: only commands that carry an
/// image id or number are answered, `q=1` silences `OK` and `q=2`
/// everything.
pub fn reply(q: u32, id: u32, number: u32, pid: u32, r: u32, res: &Result<(), String>) -> Option<Vec<u8>> {
    match res {
        Ok(()) if q >= 1 => return None,
        Err(_) if q >= 2 => return None,
        _ => {}
    }
    if id == 0 && number == 0 {
        return None;
    }
    let mut keys = Vec::new();
    if id != 0 {
        keys.push(format!("i={}", id));
    }
    if number != 0 {
        keys.push(format!("I={}", number));
    }
    if pid != 0 {
        keys.push(format!("p={}", pid));
    }
    if r != 0 {
        keys.push(format!("r={}", r));
    }
    let msg = match res {
        Ok(()) => "OK",
        Err(e) => e.as_str(),
    };
    Some(format!("\x1b_G{};{}\x1b\\", keys.join(","), msg).into_bytes())
}

/// Whether `key=val` is the key's default value.
fn is_default(key: u8, val: &[u8]) -> bool {
    match key {
        b'f' => val == b"32",
        b't' => val == b"d",
        b'd' => val == b"a",
        b'o' | b'e' | b'a' => false,
        _ => parse_int(val) == Some(0),
    }
}

/// Whether the action `act` supports `key=val` (feature queries).
fn supports(act: u8, key: u8, val: &[u8]) -> bool {
    let n = parse_int(val);
    let unsigned = n.is_some_and(|n| (0..=u32::MAX as i64).contains(&n));
    let signed = n.is_some_and(|n| (i32::MIN as i64..=i32::MAX as i64).contains(&n));
    let flag = matches!(n, Some(0) | Some(1));
    let transmit = |indexed: bool| match key {
        b'f' => matches!(val, b"24" | b"32" | b"100") || (indexed && matches!(val, b"8" | b"16")),
        b't' => matches!(val, b"d" | b"f" | b"t" | b"s"),
        b'o' => val == b"z",
        b's' | b'v' | b'S' | b'O' | b'N' => unsigned,
        _ => false,
    };
    let display = || match key {
        b'p' | b'x' | b'y' | b'w' | b'h' | b'X' | b'Y' | b'c' | b'r' | b'P' | b'Q' => unsigned,
        b'z' | b'H' | b'V' => signed,
        b'C' | b'U' => flag,
        _ => false,
    };
    match act {
        b't' | b'q' => transmit(true),
        b'T' => transmit(true) || display(),
        b'p' => display(),
        b'd' => match key {
            b'd' => val.len() == 1 && b"aAcCfFiInNpPqQrRxXyYzZ".contains(&val[0]),
            b'x' | b'y' | b'p' => unsigned,
            b'z' => signed,
            _ => false,
        },
        b'f' => {
            transmit(false)
                || match key {
                    b'x' | b'y' | b'c' | b'r' | b'Y' => unsigned,
                    b'z' => signed,
                    b'X' => flag,
                    _ => false,
                }
        }
        b'a' => match key {
            b's' => matches!(n, Some(1..=3)),
            b'r' | b'c' | b'v' => unsigned,
            b'z' => signed,
            _ => false,
        },
        b'c' => match key {
            b'r' | b'c' | b'x' | b'y' | b'w' | b'h' | b'X' | b'Y' => unsigned,
            b'C' => flag,
            _ => false,
        },
        _ => false,
    }
}

/// The reply to a feature query (`a=q,e=<action>`).
fn feature_reply(cmd: &Cmd) -> Option<Vec<u8>> {
    if cmd.q >= 1 || (cmd.i == 0 && cmd.I == 0) {
        return None;
    }
    let mut keys = Vec::new();
    if cmd.i != 0 {
        keys.push(format!("i={}", cmd.i));
    }
    if cmd.I != 0 {
        keys.push(format!("I={}", cmd.I));
    }
    if b"tTqpdfac".contains(&cmd.e) {
        keys.push(format!("e={}", cmd.e as char));
        for (k, v) in &cmd.keys {
            if b"aiImqe".contains(k) || is_default(*k, v) || !supports(cmd.e, *k, v) {
                continue;
            }
            keys.push(format!("{}={}", *k as char, String::from_utf8_lossy(v)));
        }
    }
    Some(format!("\x1b_G{};OK\x1b\\", keys.join(",")).into_bytes())
}

// ---------------------------------------------------------------------------
// Payload decoding
// ---------------------------------------------------------------------------

/// Incremental base64 decoder: chunks need not end on a group boundary,
/// whitespace is skipped and padding is optional.
#[derive(Default)]
struct B64 {
    acc: u32,
    n: u8,
}

impl B64 {
    fn flush(&mut self, out: &mut Vec<u8>) {
        match self.n {
            2 => out.push((self.acc >> 4) as u8),
            3 => {
                out.push((self.acc >> 10) as u8);
                out.push((self.acc >> 2) as u8);
            }
            _ => {}
        }
        self.acc = 0;
        self.n = 0;
    }

    fn push(&mut self, src: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
        for &ch in src {
            let v = match ch {
                b'A'..=b'Z' => ch - b'A',
                b'a'..=b'z' => ch - b'a' + 26,
                b'0'..=b'9' => ch - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                b'=' => {
                    self.flush(out);
                    continue;
                }
                b' ' | b'\n' | b'\r' | b'\t' => continue,
                _ => return Err("EINVAL:Invalid base64 data".into()),
            };
            self.acc = (self.acc << 6) | v as u32;
            self.n += 1;
            if self.n == 4 {
                out.push((self.acc >> 16) as u8);
                out.push((self.acc >> 8) as u8);
                out.push(self.acc as u8);
                self.acc = 0;
                self.n = 0;
            }
        }
        Ok(())
    }
}

/// A chunked transmission in progress (`m=1`).
struct Loading {
    cmd: Cmd,
    b64: B64,
    data: Vec<u8>,
}

impl Loading {
    fn new(cmd: Cmd) -> Self {
        Loading {
            cmd,
            b64: B64::default(),
            data: Vec::new(),
        }
    }

    fn push(&mut self, payload: &[u8]) -> Result<(), String> {
        self.b64.push(payload, &mut self.data)?;
        if self.data.len() > MAX_DATA {
            return Err("EFBIG:Image data too large".into());
        }
        Ok(())
    }

    fn finish(mut self) -> (Cmd, Vec<u8>) {
        self.b64.flush(&mut self.data);
        (self.cmd, self.data)
    }
}

/// Decoded pixels: RGBA, or (palette index, alpha) pairs for `f=8/16`.
pub struct Pixels {
    pub w: u32,
    pub h: u32,
    pub indexed: bool,
    pub data: Vec<u8>,
}

fn sensitive(p: &Path) -> bool {
    let shm = Path::new("/dev/shm");
    ["/proc", "/sys", "/dev"]
        .iter()
        .any(|d| p.starts_with(d))
        && !p.starts_with(shm)
}

fn temp_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![PathBuf::from("/tmp"), PathBuf::from("/dev/shm")];
    if let Some(t) = std::env::var_os("TMPDIR") {
        let t = PathBuf::from(t);
        dirs.push(std::fs::canonicalize(&t).unwrap_or(t));
    }
    dirs
}

/// Read `size` bytes (all when 0) at `off` from a file of length `len`.
fn read_range(f: &mut File, len: u64, size: u32, off: u32) -> std::io::Result<Vec<u8>> {
    let off = off as u64;
    if off > len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    let want = if size == 0 { len - off } else { size as u64 };
    if want > MAX_DATA as u64 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    f.seek(SeekFrom::Start(off))?;
    let mut buf = vec![0u8; want as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Read an image file (`t=f`) or a temporary file (`t=t`, deleted
/// afterwards when it is in a temporary directory and its path contains
/// `tty-graphics-protocol`).  Only regular files outside `/proc`, `/sys`
/// and `/dev` are opened; the checks run on the resolved path first.
fn read_file(path: &[u8], temp: bool, size: u32, off: u32) -> std::io::Result<Vec<u8>> {
    if path.is_empty() || path.contains(&0) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let canon = std::fs::canonicalize(Path::new(&os_from_bytes(path)))?;
    if sensitive(&canon) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let meta = std::fs::metadata(&canon)?;
    if !meta.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let res = File::open(&canon).and_then(|mut f| read_range(&mut f, meta.len(), size, off));
    if temp
        && contains_bytes(&canon, b"tty-graphics-protocol")
        && temp_dirs().iter().any(|d| canon.starts_with(d))
    {
        let _ = std::fs::remove_file(&canon);
    }
    res
}

/// `t=s` on Unix; Windows has no `shm_open`, so it is rejected the same way a
/// missing object would be.
#[cfg(unix)]
fn read_shared_memory(name: &[u8], size: u32, off: u32) -> std::io::Result<Vec<u8>> {
    read_shm(name, size, off)
}

#[cfg(windows)]
fn read_shared_memory(_name: &[u8], _size: u32, _off: u32) -> std::io::Result<Vec<u8>> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Read a POSIX shared memory object (`t=s`) and unlink it.
#[cfg(unix)]
fn read_shm(name: &[u8], size: u32, off: u32) -> std::io::Result<Vec<u8>> {
    let cname = CString::new(name).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut f = unsafe { File::from_raw_fd(fd) };
    let res = f.metadata().and_then(|m| {
        if m.is_file() {
            read_range(&mut f, m.len(), size, off)
        } else {
            Err(std::io::ErrorKind::InvalidInput.into())
        }
    });
    unsafe { libc::shm_unlink(cname.as_ptr()) };
    res
}

/// A path from the bytes a transmission carries. Windows paths are UTF-16, so
/// the lossy conversion is the closest thing available there.
#[cfg(unix)]
fn os_from_bytes(bytes: &[u8]) -> std::path::PathBuf {
    std::path::PathBuf::from(OsStr::from_bytes(bytes))
}

#[cfg(windows)]
fn os_from_bytes(bytes: &[u8]) -> std::path::PathBuf {
    std::path::PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Whether the path contains `needle`, byte for byte.
#[cfg(unix)]
fn contains_bytes(path: &Path, needle: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str()
        .as_bytes()
        .windows(needle.len())
        .any(|w| w == needle)
}

#[cfg(windows)]
fn contains_bytes(path: &Path, needle: &[u8]) -> bool {
    path.to_string_lossy()
        .as_bytes()
        .windows(needle.len())
        .any(|w| w == needle)
}

/// The bytes of a path, for tests and for the file medium.
fn os_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// The bytes a transmission refers to: the payload itself, or the file or
/// shared memory object it names.
fn read_medium(cmd: &Cmd, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    match cmd.t {
        b'd' => Ok(bytes),
        // All failures look the same, so that a remote program cannot use
        // the replies to learn about local files.
        b'f' | b't' => read_file(&bytes, cmd.t == b't', cmd.S, cmd.O)
            .map_err(|_| "EBADF:Failed to read image file".to_string()),
        b's' => read_shared_memory(&bytes, cmd.S, cmd.O)
            .map_err(|_| "EBADF:Failed to read image from shared memory".to_string()),
        _ => Err("EINVAL:Unknown transmission medium".into()),
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .take(MAX_DATA as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("EINVAL:Failed to inflate image data: {}", e))?;
    if out.len() > MAX_DATA {
        return Err("EFBIG:Image data too large".into());
    }
    Ok(out)
}

fn check_dims(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("EINVAL:Zero width/height not allowed".into());
    }
    if w > MAX_DIM || h > MAX_DIM {
        return Err(format!("EFBIG:Image too large: {}x{}", w, h));
    }
    Ok(())
}

fn decode_png(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let bad = |e: &dyn std::fmt::Display| format!("EBADPNG:{}", e);
    let limits = png::Limits {
        bytes: MAX_DATA + 1024 * 1024,
    };
    let mut dec = png::Decoder::new_with_limits(std::io::Cursor::new(data), limits);
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = dec.read_info().map_err(|e| bad(&e))?;
    let (w, h) = reader.info().size();
    check_dims(w, h)?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "EFBIG:Image too large".to_string())?;
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf).map_err(|e| bad(&e))?;
    buf.truncate(info.buffer_size());
    let n = (w * h) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut v = Vec::with_capacity(n * 4);
            for p in buf.chunks_exact(3) {
                v.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
            v
        }
        png::ColorType::GrayscaleAlpha => {
            let mut v = Vec::with_capacity(n * 4);
            for p in buf.chunks_exact(2) {
                v.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
            v
        }
        png::ColorType::Grayscale => {
            let mut v = Vec::with_capacity(n * 4);
            for &p in &buf {
                v.extend_from_slice(&[p, p, p, 255]);
            }
            v
        }
        png::ColorType::Indexed => return Err("EBADPNG:Unexpected indexed output".into()),
    };
    if rgba.len() < n * 4 {
        return Err("EBADPNG:Truncated image".into());
    }
    Ok((w, h, rgba))
}

/// Turn transmitted bytes into pixels.  `dims` gives the width and height
/// to use when `s`/`v` are absent (animation frames).
fn decode_pixels(cmd: &Cmd, bytes: Vec<u8>, dims: Option<(u32, u32)>) -> Result<Pixels, String> {
    let bytes = match cmd.o {
        0 => bytes,
        b'z' => inflate(&bytes)?,
        _ => return Err("EINVAL:Unknown compression".into()),
    };
    match cmd.f {
        8 | 16 | 24 | 32 => {
            let (dw, dh) = dims.unwrap_or((0, 0));
            let w = if cmd.s != 0 { cmd.s } else { dw };
            let h = if cmd.v != 0 { cmd.v } else { dh };
            check_dims(w, h)?;
            let bpp = (cmd.f / 8) as usize;
            let n = w as usize * h as usize;
            if bytes.len() < n * bpp {
                return Err(format!(
                    "ENODATA:Insufficient image data: {} < {}",
                    bytes.len(),
                    n * bpp
                ));
            }
            let data = match cmd.f {
                32 => {
                    let mut b = bytes;
                    b.truncate(n * 4);
                    b
                }
                24 => {
                    let mut v = Vec::with_capacity(n * 4);
                    for p in bytes[..n * 3].chunks_exact(3) {
                        v.extend_from_slice(&[p[0], p[1], p[2], 255]);
                    }
                    v
                }
                16 => {
                    let mut b = bytes;
                    b.truncate(n * 2);
                    b
                }
                _ => {
                    let mut v = Vec::with_capacity(n * 2);
                    for &p in &bytes[..n] {
                        v.extend_from_slice(&[p, 255]);
                    }
                    v
                }
            };
            Ok(Pixels {
                w,
                h,
                indexed: cmd.f < 24,
                data,
            })
        }
        100 => {
            let (w, h, data) = decode_png(&bytes)?;
            Ok(Pixels {
                w,
                h,
                indexed: false,
                data,
            })
        }
        _ => Err(format!("EINVAL:Unknown image format: {}", cmd.f)),
    }
}

/// Alpha-blend (or with `replace` copy) a `w`x`h` RGBA block onto `dst`,
/// an image `dw` pixels wide, at (`x`, `y`).
#[allow(clippy::too_many_arguments)]
fn blit(dst: &mut [u8], dw: u32, src: &[u8], sw: u32, sx: u32, sy: u32, w: u32, h: u32, x: u32, y: u32, replace: bool) {
    for row in 0..h as usize {
        let so = ((sy as usize + row) * sw as usize + sx as usize) * 4;
        let d0 = ((y as usize + row) * dw as usize + x as usize) * 4;
        let s = &src[so..so + w as usize * 4];
        let d = &mut dst[d0..d0 + w as usize * 4];
        if replace {
            d.copy_from_slice(s);
            continue;
        }
        for (dp, sp) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
            let sa = sp[3] as u32;
            if sa == 255 {
                dp.copy_from_slice(sp);
                continue;
            }
            if sa == 0 {
                continue;
            }
            let da = dp[3] as u32;
            // out = src over dst, non-premultiplied
            let oa = sa * 255 + da * (255 - sa); // scaled by 255
            if oa == 0 {
                dp.copy_from_slice(&[0, 0, 0, 0]);
                continue;
            }
            for k in 0..3 {
                let c = sp[k] as u32 * sa * 255 + dp[k] as u32 * da * (255 - sa);
                dp[k] = (c / oa) as u8;
            }
            dp[3] = (oa / 255) as u8;
        }
    }
}

// ---------------------------------------------------------------------------
// Images and placements
// ---------------------------------------------------------------------------

pub struct Frame {
    /// RGBA, or (index, alpha) pairs for indexed images.
    pub data: Vec<u8>,
    /// Milliseconds before the next frame; 0 is a gapless frame.
    pub gap: u32,
    /// Changes whenever the pixels do, so renderers can cache uploads.
    pub uid: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anim {
    Stopped,
    Loading,
    Running,
}

pub struct Image {
    pub internal: u64,
    /// Client id (`i`), 0 for anonymous images.
    pub id: u32,
    /// Client image number (`I`).
    pub number: u32,
    pub width: u32,
    pub height: u32,
    pub indexed: bool,
    pub frames: Vec<Frame>,
    pub current: usize,
    pub anim: Anim,
    /// Loops to play before stopping; `None` loops forever.
    pub max_loops: Option<u32>,
    pub loops: u32,
    /// When the current frame was shown.
    pub shown: Instant,
    pub placements: Vec<Placement>,
    pub atime: u64,
}

impl Image {
    fn bytes(&self) -> usize {
        self.frames.iter().map(|f| f.data.len()).sum()
    }
}

#[derive(Clone, Debug)]
pub struct Placement {
    pub internal: u64,
    pub id: u32,
    /// Anchor cell; the row is relative to the top of the screen.
    pub row: i32,
    pub col: i32,
    /// Pixel offset inside the anchor cell (`X`, `Y`).
    pub xoff: u32,
    pub yoff: u32,
    /// Source rectangle, inside the image.
    pub sx: f64,
    pub sy: f64,
    pub sw: f64,
    pub sh: f64,
    /// Requested size in cells (0: from the image).
    pub cols: u32,
    pub rows: u32,
    /// Cells covered.
    pub ecols: u32,
    pub erows: u32,
    pub z: i32,
    /// A virtual placement for Unicode placeholders.
    pub virt: bool,
    /// Relative placement: parent (image id, placement id) and the offset
    /// in cells from its top left cell.
    pub parent: Option<(u32, u32)>,
    pub hoff: i32,
    pub voff: i32,
}

/// Pixel geometry of a placement relative to its anchor cell.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geom {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Placement {
    /// Cells covered for a cell size of `cw`x`ch`.
    fn layout(&mut self, cw: i32, ch: i32) {
        let (cw, ch) = (cw as f64, ch as f64);
        let g = self.geom_at(cw, ch);
        let cells = |off: f64, len: f64, cell: f64| ((off + len) / cell).ceil().max(1.0) as u32;
        self.ecols = if self.cols != 0 {
            self.cols
        } else {
            cells(self.xoff as f64, g.w, cw)
        };
        self.erows = if self.rows != 0 {
            self.rows
        } else {
            cells(self.yoff as f64, g.h, ch)
        };
    }

    fn geom_at(&self, cw: f64, ch: f64) -> Geom {
        let (xo, yo) = (self.xoff as f64, self.yoff as f64);
        let (sw, sh) = (self.sw.max(1e-9), self.sh.max(1e-9));
        match (self.cols, self.rows) {
            (0, 0) => Geom {
                x: xo,
                y: yo,
                w: self.sw,
                h: self.sh,
            },
            (c, 0) => {
                let w = (c as f64 * cw - xo).max(1.0);
                Geom {
                    x: xo,
                    y: yo,
                    w,
                    h: w * sh / sw,
                }
            }
            (0, r) => {
                let h = (r as f64 * ch - yo).max(1.0);
                Geom {
                    x: xo,
                    y: yo,
                    w: h * sw / sh,
                    h,
                }
            }
            (c, r) => {
                // Letterboxed or pillarboxed to keep the aspect ratio.
                let bw = (c as f64 * cw - xo).max(1.0);
                let bh = (r as f64 * ch - yo).max(1.0);
                let s = (bw / sw).min(bh / sh);
                let (w, h) = (sw * s, sh * s);
                Geom {
                    x: xo + (bw - w) / 2.0,
                    y: yo + (bh - h) / 2.0,
                    w,
                    h,
                }
            }
        }
    }

    /// Where the image is drawn, in pixels from the anchor cell's corner.
    pub fn geom(&self, cw: i32, ch: i32) -> Geom {
        self.geom_at(cw as f64, ch as f64)
    }

    /// For a virtual placement: the placeholder grid size in cells and the
    /// image's rectangle inside it, fitted with its aspect ratio kept.
    pub fn vgeom(&self, cw: i32, ch: i32) -> (u32, u32, Geom) {
        let (cwf, chf) = (cw as f64, ch as f64);
        let cols = if self.cols != 0 {
            self.cols
        } else {
            (self.sw / cwf).ceil().max(1.0) as u32
        };
        let rows = if self.rows != 0 {
            self.rows
        } else {
            (self.sh / chf).ceil().max(1.0) as u32
        };
        let bw = cols as f64 * cwf;
        let bh = rows as f64 * chf;
        let (sw, sh) = (self.sw.max(1e-9), self.sh.max(1e-9));
        let s = (bw / sw).min(bh / sh);
        let (w, h) = (sw * s, sh * s);
        (
            cols,
            rows,
            Geom {
                x: (bw - w) / 2.0,
                y: (bh - h) / 2.0,
                w,
                h,
            },
        )
    }
}

/// Where the cursor is and how big the screen is, for a command.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ctx {
    pub cx: i32,
    pub cy: i32,
    pub rows: i32,
    pub cols: i32,
}

#[derive(Default, Debug)]
pub struct Outcome {
    /// Bytes to send back to the client.
    pub reply: Option<Vec<u8>>,
    /// Where the cursor goes after placing an image (may lie past the right
    /// edge or below the screen).
    pub cursor: Option<(i32, i32)>,
    /// What is displayed changed.
    pub changed: bool,
}

/// Something to draw: a frame of an image with its destination and source
/// rectangles.  Destination coordinates are pixels from the top left corner
/// of the text area.
#[derive(Clone, Copy, Debug)]
pub struct Item {
    pub img: usize,
    pub z: i32,
    pub order: (i32, u32, u64),
    pub dst: Geom,
    pub src: Geom,
}

#[derive(Default)]
pub struct Graphics {
    pub images: Vec<Image>,
    loading: Option<Loading>,
    pub cw: i32,
    pub ch: i32,
    next_internal: u64,
    next_id: u32,
    clock: u64,
    used: usize,
    /// Bumped whenever images, frames or placements change.
    pub gen: u64,
    /// Storage quota in bytes, `QUOTA` when 0.
    pub quota: usize,
}

fn image_err(cmd: &Cmd) -> String {
    format!(
        "ENOENT:No image with id: {} and number: {}",
        cmd.i, cmd.I
    )
}

impl Graphics {
    fn cell(&self) -> (i32, i32) {
        (self.cw.max(1), self.ch.max(1))
    }

    fn internal(&mut self) -> u64 {
        self.next_internal += 1;
        self.next_internal
    }

    fn touch(&mut self, idx: usize) {
        self.clock += 1;
        self.images[idx].atime = self.clock;
    }

    /// A new cell size (font zoom): placements sized from their image
    /// cover a different number of cells.
    pub fn set_cell(&mut self, cw: i32, ch: i32) {
        if cw == self.cw && ch == self.ch {
            return;
        }
        self.cw = cw;
        self.ch = ch;
        let (cw, ch) = self.cell();
        for img in &mut self.images {
            for pl in &mut img.placements {
                pl.layout(cw, ch);
            }
        }
        self.gen += 1;
    }

    /// Any placement at all, so drawing has to look at images.
    pub fn has_content(&self) -> bool {
        self.images.iter().any(|i| !i.placements.is_empty())
    }

    pub fn has_virtual(&self) -> bool {
        self.images
            .iter()
            .any(|i| i.placements.iter().any(|p| p.virt))
    }

    pub fn image_by_id(&self, id: u32) -> Option<usize> {
        if id == 0 {
            return None;
        }
        self.images.iter().position(|i| i.id == id)
    }

    /// The newest image with number `n`.
    pub fn image_by_number(&self, n: u32) -> Option<usize> {
        if n == 0 {
            return None;
        }
        self.images.iter().rposition(|i| i.number == n)
    }

    fn lookup(&self, cmd: &Cmd) -> Option<usize> {
        if cmd.i != 0 {
            self.image_by_id(cmd.i)
        } else {
            self.image_by_number(cmd.I)
        }
    }

    fn find_placement(&self, img_id: u32, pid: u32) -> Option<(usize, usize)> {
        let ii = self.image_by_id(img_id)?;
        let pls = &self.images[ii].placements;
        let pi = if pid == 0 {
            pls.iter().position(|p| p.id == 0).or(if pls.is_empty() { None } else { Some(0) })?
        } else {
            pls.iter().position(|p| p.id == pid)?
        };
        Some((ii, pi))
    }

    /// A fresh id for an image created with an image number.
    fn alloc_id(&mut self) -> u32 {
        loop {
            // Stay out of the way of the small ids clients pick themselves.
            self.next_id = self.next_id.wrapping_add(1).max(0x10000);
            let id = self.next_id;
            if self.image_by_id(id).is_none() {
                return id;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    /// Handle the body of a graphics APC sequence (after the `G`).
    pub fn handle(&mut self, data: &[u8], ctx: &Ctx, now: Instant) -> Outcome {
        let mut out = Outcome::default();
        let (ctrl, payload) = match data.iter().position(|&b| b == b';') {
            Some(p) => (&data[..p], &data[p + 1..]),
            None => (data, &data[data.len()..]),
        };
        let Some(cmd) = parse(ctrl) else {
            return out;
        };

        if let Some(mut ld) = self.loading.take() {
            let more = cmd.keys.iter().all(|(k, v)| {
                matches!(k, b'm' | b'q') || (*k == b'a' && ld.cmd.a == b'f' && v == b"f")
            });
            if more {
                if cmd.has(b'q') {
                    ld.cmd.q = cmd.q;
                }
                if let Err(e) = ld.push(payload) {
                    let c = &ld.cmd;
                    out.reply = reply(c.q, c.i, c.I, c.p, 0, &Err(e));
                    return out;
                }
                if cmd.m != 0 {
                    self.loading = Some(ld);
                    return out;
                }
                let (c, bytes) = ld.finish();
                self.transmitted(c, Ok(bytes), ctx, now, &mut out);
                return out;
            }
            // Anything else aborts the upload, except feature queries.
            if cmd.a == b'q' && cmd.e != 0 {
                self.loading = Some(ld);
            }
        }

        if cmd.e != 0 {
            out.reply = if cmd.a == b'q' {
                feature_reply(&cmd)
            } else {
                reply(cmd.q, cmd.i, cmd.I, 0, 0, &Err("EINVAL:The e key is only allowed in queries".into()))
            };
            return out;
        }
        if cmd.i != 0 && cmd.I != 0 {
            out.reply = reply(
                cmd.q,
                cmd.i,
                cmd.I,
                0,
                0,
                &Err("EINVAL:Must not specify both image id and image number".into()),
            );
            return out;
        }

        match cmd.a {
            b't' | b'T' | b'q' | b'f' => {
                let mut ld = Loading::new(cmd);
                if let Err(e) = ld.push(payload) {
                    let c = &ld.cmd;
                    out.reply = reply(c.q, c.i, c.I, c.p, 0, &Err(e));
                    return out;
                }
                if ld.cmd.m != 0 && ld.cmd.t == b'd' {
                    self.loading = Some(ld);
                    return out;
                }
                let (c, bytes) = ld.finish();
                self.transmitted(c, Ok(bytes), ctx, now, &mut out);
            }
            b'p' => {
                let res = match self.lookup(&cmd) {
                    Some(idx) => self.put(idx, &cmd, ctx).map(|cur| {
                        out.cursor = cur;
                        out.changed = true;
                    }),
                    None if cmd.i == 0 && cmd.I == 0 => {
                        Err("EINVAL:Put command without image id or number".into())
                    }
                    None => Err(image_err(&cmd)),
                };
                let id = self.lookup(&cmd).map(|i| self.images[i].id).unwrap_or(cmd.i);
                out.reply = reply(cmd.q, id, cmd.I, cmd.p, 0, &res);
            }
            b'd' => match self.delete(&cmd, ctx) {
                Ok(changed) => out.changed = changed,
                Err(e) => out.reply = reply(cmd.q, cmd.i, cmd.I, cmd.p, 0, &Err(e)),
            },
            b'a' => {
                if let Err(e) = self.animate(&cmd, now) {
                    out.reply = reply(cmd.q, cmd.i, cmd.I, 0, cmd.r, &Err(e));
                }
                out.changed = true;
            }
            b'c' => {
                if let Err(e) = self.compose(&cmd) {
                    out.reply = reply(cmd.q, cmd.i, cmd.I, 0, 0, &Err(e));
                }
                out.changed = true;
            }
            _ => {
                out.reply = reply(
                    cmd.q,
                    cmd.i,
                    cmd.I,
                    0,
                    0,
                    &Err(format!("EINVAL:Unknown action: {}", cmd.a as char)),
                );
            }
        }
        out
    }

    /// All the data of a transmission arrived.
    fn transmitted(&mut self, cmd: Cmd, bytes: Result<Vec<u8>, String>, ctx: &Ctx, now: Instant, out: &mut Outcome) {
        let bytes = bytes.and_then(|b| read_medium(&cmd, b));
        match cmd.a {
            b'q' => {
                let res = bytes.and_then(|b| decode_pixels(&cmd, b, None)).map(|_| ());
                out.reply = reply(cmd.q, cmd.i, cmd.I, 0, 0, &res);
            }
            b'f' => {
                let res = bytes.and_then(|b| self.add_frame(&cmd, b));
                out.changed = res.is_ok();
                let id = self.lookup(&cmd).map(|i| self.images[i].id).unwrap_or(cmd.i);
                out.reply = reply(cmd.q, id, cmd.I, 0, cmd.r, &res.map(|_| ()));
            }
            _ => {
                let px = match bytes.and_then(|b| decode_pixels(&cmd, b, None)) {
                    Ok(px) => px,
                    Err(e) => {
                        out.reply = reply(cmd.q, cmd.i, cmd.I, cmd.p, 0, &Err(e));
                        return;
                    }
                };
                // An anonymous image that is not displayed can never be
                // referred to again.
                if cmd.i == 0 && cmd.I == 0 && cmd.a != b'T' {
                    return;
                }
                let idx = self.create(&cmd, px, now);
                let id = self.images[idx].id;
                let mut res = Ok(());
                if cmd.a == b'T' {
                    match self.put(idx, &cmd, ctx) {
                        Ok(cur) => {
                            out.cursor = cur;
                            out.changed = true;
                        }
                        Err(e) => res = Err(e),
                    }
                }
                let pid = if cmd.a == b'T' && id != 0 { cmd.p } else { 0 };
                out.reply = reply(cmd.q, id, cmd.I, pid, 0, &res);
                self.enforce_quota();
            }
        }
    }

    /// Store a new image, replacing one with the same id.
    fn create(&mut self, cmd: &Cmd, px: Pixels, now: Instant) -> usize {
        let id = if cmd.I != 0 {
            self.alloc_id()
        } else {
            cmd.i
        };
        if id != 0 {
            if let Some(old) = self.image_by_id(id) {
                self.remove_images(&[old]);
            }
        }
        let internal = self.internal();
        self.used += px.data.len();
        self.images.push(Image {
            internal,
            id,
            number: cmd.I,
            width: px.w,
            height: px.h,
            indexed: px.indexed,
            frames: vec![Frame {
                data: px.data,
                gap: 0,
                uid: uid(),
            }],
            current: 0,
            anim: Anim::Stopped,
            max_loops: None,
            loops: 0,
            shown: now,
            placements: Vec::new(),
            atime: 0,
        });
        let idx = self.images.len() - 1;
        self.touch(idx);
        self.gen += 1;
        idx
    }

    /// Display image `idx` (`a=p` or `a=T`).  Returns where the cursor goes.
    fn put(&mut self, idx: usize, cmd: &Cmd, ctx: &Ctx) -> Result<Option<(i32, i32)>, String> {
        let img_id = self.images[idx].id;
        // Placement ids need an image id.
        let pid = if img_id == 0 { 0 } else { cmd.p };
        let virt = cmd.U == 1;
        if virt && (cmd.P != 0 || cmd.Q != 0) {
            return Err("EINVAL:A virtual placement cannot be relative".into());
        }
        if cmd.P != 0 {
            let mut cur = self.find_placement(cmd.P, cmd.Q);
            if cur.is_none() {
                return Err(format!(
                    "ENOPARENT:No parent placement with image id: {} and placement id: {}",
                    cmd.P, cmd.Q
                ));
            }
            let mut depth = 1;
            while let Some((ii, pi)) = cur {
                let pl = &self.images[ii].placements[pi];
                if ii == idx && pid != 0 && pl.id == pid {
                    return Err("ECYCLE:Relative placement would create a cycle".into());
                }
                match pl.parent {
                    Some((a, b)) => {
                        depth += 1;
                        if depth > MAX_DEPTH {
                            return Err("ETOODEEP:Too many nested relative placements".into());
                        }
                        cur = self.find_placement(a, b);
                    }
                    None => break,
                }
            }
        }

        let img = &self.images[idx];
        let (iw, ih) = (img.width, img.height);
        let sx = cmd.x.min(iw);
        let sy = cmd.y.min(ih);
        let sw = if cmd.w == 0 { iw - sx } else { cmd.w.min(iw - sx) };
        let sh = if cmd.h == 0 { ih - sy } else { cmd.h.min(ih - sy) };
        let (cw, ch) = self.cell();
        let internal = self.internal();
        let mut pl = Placement {
            internal,
            id: pid,
            row: ctx.cy,
            col: ctx.cx,
            xoff: cmd.X.min(cw as u32 - 1),
            yoff: cmd.Y.min(ch as u32 - 1),
            sx: sx as f64,
            sy: sy as f64,
            sw: sw as f64,
            sh: sh as f64,
            cols: cmd.c,
            rows: cmd.r,
            ecols: 1,
            erows: 1,
            z: cmd.z,
            virt,
            parent: (cmd.P != 0).then_some((cmd.P, cmd.Q)),
            hoff: cmd.H,
            voff: cmd.V,
        };
        pl.layout(cw, ch);

        let img = &mut self.images[idx];
        if pid != 0 {
            // Replacing a placement keeps relative placements attached: they
            // refer to it by id.
            img.placements.retain(|p| p.id != pid);
        }
        let cursor = if virt || pl.parent.is_some() || cmd.C == 1 {
            None
        } else {
            Some((ctx.cx + pl.ecols as i32, ctx.cy + pl.erows as i32 - 1))
        };
        img.placements.push(pl);
        self.touch(idx);
        self.gen += 1;
        Ok(cursor)
    }

    /// Positions of all placements that have one, resolving relative
    /// placements.  `vpos` holds where virtual placements were seen on
    /// screen through their placeholders.
    pub fn positions(&self, vpos: &HashMap<u64, (i32, i32)>) -> HashMap<u64, (i32, i32)> {
        let mut byid: HashMap<(u32, u32), u64> = HashMap::new();
        let mut info: HashMap<u64, &Placement> = HashMap::new();
        for img in &self.images {
            for p in &img.placements {
                if img.id != 0 {
                    byid.entry((img.id, p.id)).or_insert(p.internal);
                    // Q=0 refers to the first placement of the image.
                    byid.entry((img.id, 0)).or_insert(p.internal);
                }
                info.insert(p.internal, p);
            }
        }
        let mut pos = HashMap::new();
        for (&k, &p) in &info {
            let mut cur = p;
            let mut dr = 0;
            let mut dc = 0;
            let mut found = None;
            for _ in 0..=MAX_DEPTH {
                if let Some((a, b)) = cur.parent {
                    dr += cur.voff;
                    dc += cur.hoff;
                    match byid.get(&(a, b)).and_then(|i| info.get(i)) {
                        Some(&pp) => cur = pp,
                        None => break,
                    }
                } else {
                    let base = if cur.virt {
                        vpos.get(&cur.internal).copied()
                    } else {
                        Some((cur.row, cur.col))
                    };
                    found = base.map(|(r, c)| (r + dr, c + dc));
                    break;
                }
            }
            if let Some(f) = found {
                pos.insert(k, f);
            }
        }
        pos
    }

    // -----------------------------------------------------------------------
    // Deleting
    // -----------------------------------------------------------------------

    /// Remove placements (with their relative placements) and then the
    /// images that lost all their placements when they are anonymous, when
    /// `free` is set, or when they held relative placements.  `matched`
    /// images are freed with `free` even if they had no placements.
    fn remove_placements(&mut self, mut gone: HashSet<u64>, free: bool, matched: &HashSet<u64>) -> bool {
        if gone.is_empty() && !(free && !matched.is_empty()) {
            return false;
        }
        // Children follow their parents.
        let mut lost_child: HashSet<u64> = HashSet::new();
        loop {
            let mut byid: HashMap<(u32, u32), u64> = HashMap::new();
            for img in &self.images {
                if img.id == 0 {
                    continue;
                }
                for p in &img.placements {
                    byid.entry((img.id, p.id)).or_insert(p.internal);
                    byid.entry((img.id, 0)).or_insert(p.internal);
                }
            }
            let mut more = false;
            for img in &self.images {
                for p in &img.placements {
                    if gone.contains(&p.internal) {
                        continue;
                    }
                    if let Some(par) = p.parent.and_then(|k| byid.get(&k)) {
                        if gone.contains(par) {
                            gone.insert(p.internal);
                            lost_child.insert(img.internal);
                            more = true;
                        }
                    }
                }
            }
            if !more {
                break;
            }
        }
        let mut touched: HashSet<u64> = matched.clone();
        for img in &mut self.images {
            let before = img.placements.len();
            img.placements.retain(|p| !gone.contains(&p.internal));
            if img.placements.len() != before {
                touched.insert(img.internal);
            }
        }
        let doomed: Vec<usize> = self
            .images
            .iter()
            .enumerate()
            .filter(|(_, img)| {
                img.placements.is_empty()
                    && touched.contains(&img.internal)
                    && (free || img.id == 0 || lost_child.contains(&img.internal))
            })
            .map(|(i, _)| i)
            .collect();
        self.remove_images(&doomed);
        self.gen += 1;
        true
    }

    /// Drop images (by index) and every placement relative to theirs.
    fn remove_images(&mut self, idx: &[usize]) {
        if idx.is_empty() {
            return;
        }
        let set: HashSet<usize> = idx.iter().copied().collect();
        let mut gone = HashSet::new();
        for &i in idx {
            for p in &self.images[i].placements {
                gone.insert(p.internal);
            }
        }
        let mut k = 0;
        self.images.retain(|_| {
            let keep = !set.contains(&k);
            k += 1;
            keep
        });
        self.used = self.images.iter().map(Image::bytes).sum();
        self.gen += 1;
        if !gone.is_empty() {
            // Relative placements of the removed ones go too.
            self.remove_orphans();
        }
    }

    /// Remove relative placements whose parent no longer exists.
    fn remove_orphans(&mut self) {
        loop {
            let mut exists: HashSet<(u32, u32)> = HashSet::new();
            for img in &self.images {
                if img.id == 0 {
                    continue;
                }
                for p in &img.placements {
                    exists.insert((img.id, p.id));
                    exists.insert((img.id, 0));
                }
            }
            let mut gone = HashSet::new();
            for img in &self.images {
                for p in &img.placements {
                    if let Some(par) = p.parent {
                        if !exists.contains(&par) {
                            gone.insert(p.internal);
                        }
                    }
                }
            }
            if gone.is_empty() {
                return;
            }
            self.remove_placements(gone, false, &HashSet::new());
        }
    }

    fn enforce_quota(&mut self) {
        let quota = if self.quota == 0 { QUOTA } else { self.quota };
        while self.used > quota && self.images.len() > 1 {
            // Images without placements go first, oldest first.
            let newest = self.images.iter().map(|i| i.atime).max().unwrap_or(0);
            let victim = self
                .images
                .iter()
                .enumerate()
                .filter(|(_, i)| i.atime != newest)
                .min_by_key(|(_, i)| (!i.placements.is_empty(), i.atime))
                .map(|(k, _)| k);
            match victim {
                Some(k) => self.remove_images(&[k]),
                None => break,
            }
        }
    }

    /// `a=d`.  Returns whether anything changed.
    fn delete(&mut self, cmd: &Cmd, ctx: &Ctx) -> Result<bool, String> {
        let free = cmd.d.is_ascii_uppercase();
        let pos = self.positions(&HashMap::new());
        let hits = |p: &Placement, row: i32, col: i32| -> bool {
            match pos.get(&p.internal) {
                Some(&(r, c)) => {
                    r <= row && row < r + p.erows as i32 && c <= col && col < c + p.ecols as i32
                }
                None => false,
            }
        };
        let mut matched = HashSet::new();
        let mut gone = HashSet::new();
        let select = |sel: &dyn Fn(&Image, &Placement) -> bool, imgs: &[Image]| -> HashSet<u64> {
            imgs.iter()
                .flat_map(|img| img.placements.iter().filter(move |p| sel(img, p)))
                .map(|p| p.internal)
                .collect()
        };
        match cmd.d.to_ascii_lowercase() {
            b'a' => gone = select(
                &|_, p| !p.virt && pos.get(&p.internal).is_some_and(|&(r, _)| r + p.erows as i32 > 0),
                &self.images,
            ),
            b'i' | b'n' => {
                let idx = if cmd.d.eq_ignore_ascii_case(&b'i') {
                    self.image_by_id(cmd.i)
                } else {
                    self.image_by_number(cmd.I)
                };
                if let Some(idx) = idx {
                    let img = &self.images[idx];
                    for p in &img.placements {
                        if cmd.p == 0 || p.id == cmd.p {
                            gone.insert(p.internal);
                        }
                    }
                    if cmd.p == 0 {
                        matched.insert(img.internal);
                    }
                }
            }
            b'r' => {
                if cmd.x > cmd.y {
                    return Err("EINVAL:Invalid id range".into());
                }
                for img in &self.images {
                    if img.id != 0 && cmd.x <= img.id && img.id <= cmd.y {
                        matched.insert(img.internal);
                        for p in &img.placements {
                            gone.insert(p.internal);
                        }
                    }
                }
            }
            b'c' => gone = select(&|_, p| !p.virt && hits(p, ctx.cy, ctx.cx), &self.images),
            b'p' => {
                let (row, col) = (cmd.y as i32 - 1, cmd.x as i32 - 1);
                gone = select(&|_, p| !p.virt && hits(p, row, col), &self.images)
            }
            b'q' => {
                let (row, col) = (cmd.y as i32 - 1, cmd.x as i32 - 1);
                gone = select(&|_, p| !p.virt && p.z == cmd.z && hits(p, row, col), &self.images)
            }
            b'x' => {
                let col = cmd.x as i32 - 1;
                gone = select(
                    &|_, p| {
                        !p.virt
                            && pos
                                .get(&p.internal)
                                .is_some_and(|&(_, c)| c <= col && col < c + p.ecols as i32)
                    },
                    &self.images,
                )
            }
            b'y' => {
                let row = cmd.y as i32 - 1;
                gone = select(
                    &|_, p| {
                        !p.virt
                            && pos
                                .get(&p.internal)
                                .is_some_and(|&(r, _)| r <= row && row < r + p.erows as i32)
                    },
                    &self.images,
                )
            }
            b'z' => gone = select(&|_, p| !p.virt && p.z == cmd.z, &self.images),
            b'f' => {
                let idx = self.lookup(cmd).ok_or_else(|| image_err(cmd))?;
                let img = &mut self.images[idx];
                if img.frames.len() > 1 {
                    img.frames.truncate(1);
                    img.current = 0;
                    img.anim = Anim::Stopped;
                    img.loops = 0;
                    self.used = self.images.iter().map(Image::bytes).sum();
                    self.gen += 1;
                    return Ok(true);
                }
                return Ok(false);
            }
            _ => return Err(format!("EINVAL:Unknown delete specifier: {}", cmd.d as char)),
        }
        Ok(self.remove_placements(gone, free, &matched))
    }

    // -----------------------------------------------------------------------
    // Animation
    // -----------------------------------------------------------------------

    /// `a=f`: add a frame or edit one.  Returns the 1-based frame number.
    fn add_frame(&mut self, cmd: &Cmd, bytes: Vec<u8>) -> Result<u32, String> {
        let idx = self.lookup(cmd).ok_or_else(|| image_err(cmd))?;
        let (w, h) = (self.images[idx].width, self.images[idx].height);
        if self.images[idx].indexed {
            return Err("EINVAL:Indexed color images cannot be animated".into());
        }
        let px = decode_pixels(cmd, bytes, Some((w, h)))?;
        if px.indexed {
            return Err("EINVAL:Animation frames cannot use indexed colors".into());
        }
        if cmd.x as u64 + px.w as u64 > w as u64 || cmd.y as u64 + px.h as u64 > h as u64 {
            return Err("EINVAL:Frame data does not fit in the image".into());
        }
        let nframes = self.images[idx].frames.len();
        let replace = cmd.X == 1;
        let img = &mut self.images[idx];
        let number = if cmd.r != 0 {
            let k = cmd.r as usize - 1;
            if k >= nframes {
                return Err(format!("ENOENT:No frame number {}", cmd.r));
            }
            let f = &mut img.frames[k];
            blit(&mut f.data, w, &px.data, px.w, 0, 0, px.w, px.h, cmd.x, cmd.y, replace);
            f.uid = uid();
            if cmd.z > 0 {
                f.gap = cmd.z as u32;
            } else if cmd.z < 0 {
                f.gap = 0;
            }
            cmd.r
        } else {
            let mut canvas = if cmd.c != 0 {
                let k = cmd.c as usize - 1;
                if k >= nframes {
                    return Err(format!("ENOENT:No base frame number {}", cmd.c));
                }
                img.frames[k].data.clone()
            } else {
                let [r, g, b, a] = cmd.Y.to_be_bytes();
                [r, g, b, a].repeat(w as usize * h as usize)
            };
            blit(&mut canvas, w, &px.data, px.w, 0, 0, px.w, px.h, cmd.x, cmd.y, replace);
            let gap = match cmd.z {
                z if z > 0 => z as u32,
                z if z < 0 => 0,
                _ => DEFAULT_GAP,
            };
            self.used += canvas.len();
            img.frames.push(Frame {
                data: canvas,
                gap,
                uid: uid(),
            });
            img.frames.len() as u32
        };
        self.touch(idx);
        self.gen += 1;
        self.enforce_quota();
        Ok(number)
    }

    /// `a=a`: animation control.
    fn animate(&mut self, cmd: &Cmd, now: Instant) -> Result<(), String> {
        let idx = self.lookup(cmd).ok_or_else(|| image_err(cmd))?;
        let img = &mut self.images[idx];
        if img.indexed {
            return Err("EINVAL:Indexed color images cannot be animated".into());
        }
        if cmd.r != 0 {
            let f = img
                .frames
                .get_mut(cmd.r as usize - 1)
                .ok_or_else(|| format!("ENOENT:No frame number {}", cmd.r))?;
            if cmd.z > 0 {
                f.gap = cmd.z as u32;
            } else if cmd.z < 0 {
                f.gap = 0;
            }
        }
        if cmd.c != 0 {
            if (cmd.c as usize) <= img.frames.len() {
                img.current = cmd.c as usize - 1;
                img.shown = now;
            } else {
                return Err(format!("ENOENT:No frame number {}", cmd.c));
            }
        }
        if cmd.v != 0 {
            img.max_loops = if cmd.v == 1 { None } else { Some(cmd.v - 1) };
        }
        match cmd.s {
            1 => {
                img.anim = Anim::Stopped;
                img.loops = 0;
            }
            2 | 3 => {
                if img.anim == Anim::Stopped {
                    img.shown = now;
                }
                img.anim = if cmd.s == 2 { Anim::Loading } else { Anim::Running };
            }
            _ => {}
        }
        self.gen += 1;
        Ok(())
    }

    /// `a=c`: compose a rectangle of one frame onto another.
    fn compose(&mut self, cmd: &Cmd) -> Result<(), String> {
        let idx = self.lookup(cmd).ok_or_else(|| image_err(cmd))?;
        let img = &mut self.images[idx];
        if img.indexed {
            return Err("EINVAL:Indexed color images cannot be animated".into());
        }
        let n = img.frames.len();
        if cmd.r == 0 || cmd.r as usize > n {
            return Err(format!("ENOENT:No source frame number {}", cmd.r));
        }
        if cmd.c == 0 || cmd.c as usize > n {
            return Err(format!("ENOENT:No destination frame number {}", cmd.c));
        }
        let (iw, ih) = (img.width, img.height);
        let w = if cmd.w == 0 { iw } else { cmd.w };
        let h = if cmd.h == 0 { ih } else { cmd.h };
        let fits = |x: u32, y: u32| x as u64 + w as u64 <= iw as u64 && y as u64 + h as u64 <= ih as u64;
        if !fits(cmd.X, cmd.Y) || !fits(cmd.x, cmd.y) {
            return Err("EINVAL:Rectangle out of bounds".into());
        }
        let (s, d) = (cmd.r as usize - 1, cmd.c as usize - 1);
        if s == d {
            let overlap = cmd.X < cmd.x + w && cmd.x < cmd.X + w && cmd.Y < cmd.y + h && cmd.y < cmd.Y + h;
            if overlap {
                return Err("EINVAL:Source and destination rectangles overlap".into());
            }
        }
        let src = img.frames[s].data.clone();
        let f = &mut img.frames[d];
        blit(&mut f.data, iw, &src, iw, cmd.X, cmd.Y, w, h, cmd.x, cmd.y, cmd.C == 1);
        f.uid = uid();
        self.gen += 1;
        Ok(())
    }

    /// Advance running animations.  Returns whether a displayed frame
    /// changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for img in &mut self.images {
            if img.anim == Anim::Stopped || img.frames.len() < 2 || img.placements.is_empty() {
                continue;
            }
            // Do not try to catch up after a long pause.
            if now.saturating_duration_since(img.shown) > Duration::from_secs(1) {
                img.shown = now;
            }
            let mut guard = 0;
            loop {
                let due = img.shown + Duration::from_millis(img.frames[img.current].gap as u64);
                if due > now {
                    break;
                }
                let mut next = img.current + 1;
                if next >= img.frames.len() {
                    if img.anim == Anim::Loading {
                        break; // wait for more frames
                    }
                    img.loops += 1;
                    if img.max_loops.is_some_and(|m| img.loops >= m) {
                        img.anim = Anim::Stopped;
                        img.loops = 0;
                        break;
                    }
                    next = 0;
                }
                img.current = next;
                img.shown = due;
                changed = true;
                guard += 1;
                if guard > 2 * img.frames.len() {
                    // Every frame is gapless.
                    img.shown = now + Duration::from_millis(DEFAULT_GAP as u64);
                    break;
                }
            }
        }
        if changed {
            self.gen += 1;
        }
        changed
    }

    /// When the next animation frame is due.
    pub fn next_tick(&self) -> Option<Instant> {
        self.images
            .iter()
            .filter(|i| i.anim != Anim::Stopped && i.frames.len() > 1 && !i.placements.is_empty())
            .filter(|i| !(i.anim == Anim::Loading && i.current + 1 >= i.frames.len()))
            .map(|i| i.shown + Duration::from_millis(i.frames[i.current].gap as u64))
            .min()
    }

    // -----------------------------------------------------------------------
    // Interaction with the text
    // -----------------------------------------------------------------------

    /// Scroll placements with the text.  `amt` is negative for scrolling up.
    /// Without margins (`full`) everything moves and placements that end at
    /// or above `limit` are dropped; with margins only placements entirely
    /// inside `top..=bot` move, clipped to the region.
    pub fn scroll(&mut self, top: i32, bot: i32, amt: i32, full: bool, limit: i32) {
        if amt == 0 || self.images.is_empty() {
            return;
        }
        let (cw, ch) = self.cell();
        let mut gone = HashSet::new();
        let mut moved = false;
        for img in &mut self.images {
            for p in &mut img.placements {
                if p.virt || p.parent.is_some() {
                    continue;
                }
                if full {
                    p.row += amt;
                    moved = true;
                    if p.row + p.erows as i32 <= limit {
                        gone.insert(p.internal);
                    }
                    continue;
                }
                let end = |p: &Placement| p.row + p.erows as i32 - 1;
                if p.row < top || end(p) > bot {
                    continue;
                }
                p.row += amt;
                moved = true;
                if end(p) < top || p.row > bot {
                    gone.insert(p.internal);
                    continue;
                }
                if p.row < top {
                    let n = top - p.row;
                    if !clip_rows(p, n, true, cw, ch) {
                        gone.insert(p.internal);
                        continue;
                    }
                    p.row = top;
                } else if end(p) > bot {
                    let n = end(p) - bot;
                    if !clip_rows(p, n, false, cw, ch) {
                        gone.insert(p.internal);
                    }
                }
            }
        }
        if moved {
            self.gen += 1;
        }
        self.remove_placements(gone, false, &HashSet::new());
    }

    /// Move every placement by `amt` rows (the screen lost rows at the top on
    /// a resize).
    pub fn shift(&mut self, amt: i32, limit: i32) {
        self.scroll(0, 0, amt, true, limit);
    }

    /// Anchors of the placements that follow the text when it is re-wrapped,
    /// as (row, column).
    pub fn anchors(&self) -> Vec<(i32, i32)> {
        let mut v = Vec::new();
        for img in &self.images {
            for p in &img.placements {
                if !p.virt && p.parent.is_none() {
                    v.push((p.row, p.col));
                }
            }
        }
        v
    }

    /// Set the anchors returned by `anchors`, in the same order, and drop
    /// placements that ended up above `limit`.
    pub fn set_anchors(&mut self, anchors: &[(i32, i32)], limit: i32) {
        let mut k = 0;
        let mut gone = HashSet::new();
        for img in &mut self.images {
            for p in &mut img.placements {
                if !p.virt && p.parent.is_none() {
                    if let Some(&(r, c)) = anchors.get(k) {
                        p.row = r;
                        p.col = c;
                        if r + p.erows as i32 <= limit {
                            gone.insert(p.internal);
                        }
                    }
                    k += 1;
                }
            }
        }
        self.gen += 1;
        self.remove_placements(gone, false, &HashSet::new());
    }

    /// Clear the screen (`ED 2`): placements that are not entirely in the
    /// scrollback go, and with them anonymous images.
    pub fn clear_screen(&mut self) {
        let gone: HashSet<u64> = self
            .images
            .iter()
            .flat_map(|i| i.placements.iter())
            .filter(|p| !p.virt && p.parent.is_none() && p.row + p.erows as i32 > 0)
            .map(|p| p.internal)
            .collect();
        self.remove_placements(gone, false, &HashSet::new());
    }

    /// Forget everything (reset, alternate screen cleared).
    pub fn clear_all(&mut self) {
        if !self.images.is_empty() || self.loading.is_some() {
            self.gen += 1;
        }
        self.images.clear();
        self.loading = None;
        self.used = 0;
    }

    // -----------------------------------------------------------------------
    // Drawing
    // -----------------------------------------------------------------------

    /// Placements to draw on a view of `rows` rows scrolled back by `scr`
    /// lines, in stacking order.  Unicode placeholders are not included.
    pub fn items(&self, scr: i32, rows: i32, vpos: &HashMap<u64, (i32, i32)>) -> Vec<Item> {
        let (cw, ch) = self.cell();
        let pos = self.positions(vpos);
        let mut items = Vec::new();
        for (k, img) in self.images.iter().enumerate() {
            for p in &img.placements {
                if p.virt {
                    continue;
                }
                let Some(&(r, c)) = pos.get(&p.internal) else {
                    continue;
                };
                let vr = r + scr;
                if vr + p.erows as i32 <= 0 || vr >= rows {
                    continue;
                }
                let g = p.geom(cw, ch);
                items.push(Item {
                    img: k,
                    z: p.z,
                    order: (p.z, img.id, p.internal),
                    dst: Geom {
                        x: (c * cw) as f64 + g.x,
                        y: (vr * ch) as f64 + g.y,
                        w: g.w,
                        h: g.h,
                    },
                    src: Geom {
                        x: p.sx,
                        y: p.sy,
                        w: p.sw,
                        h: p.sh,
                    },
                });
            }
        }
        items.sort_by_key(|i| i.order);
        items
    }

    /// The virtual placement a placeholder refers to: any virtual placement
    /// of the image when `pid` is 0.
    pub fn find_virtual(&self, img_id: u32, pid: u32) -> Option<(usize, usize)> {
        let ii = self.image_by_id(img_id)?;
        let pi = self.images[ii]
            .placements
            .iter()
            .position(|p| p.virt && (pid == 0 || p.id == pid))?;
        Some((ii, pi))
    }
}

/// A Unicode placeholder cell, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhCell {
    pub x: usize,
    /// Image id: the foreground colour plus the third diacritic as its most
    /// significant byte.
    pub img: u32,
    /// Placement id, from the underline colour (0: any).
    pub pid: u32,
    pub row: u32,
    pub col: u32,
}

/// The id a colour encodes: a 24-bit true colour or a 256-colour index.
fn colour_id(c: u32) -> u32 {
    if crate::app::is_truecolor(c) {
        c & 0xffffff
    } else if c < 256 {
        c
    } else {
        0
    }
}

/// Decode the placeholder cells of a line, inferring omitted diacritics
/// from the cell to the left as the protocol describes.
pub fn placeholder_cells(line: &[crate::app::Glyph]) -> Vec<PhCell> {
    let mut out = Vec::new();
    // (fg, underline colour, row, col, msb) of the previous cell
    let mut prev: Option<(u32, u32, u32, u32, u32)> = None;
    for (x, g) in line.iter().enumerate() {
        if g.u != PLACEHOLDER {
            prev = None;
            continue;
        }
        let same = prev.filter(|p| p.0 == g.fg && p.1 == g.ucolor);
        let (row, col, msb) = match (ph_get(g.ph, 0), ph_get(g.ph, 1), ph_get(g.ph, 2)) {
            (None, _, _) => match same {
                Some(p) => (p.2, p.3 + 1, p.4),
                None => (0, 0, 0),
            },
            (Some(r), None, _) => match same {
                Some(p) if p.2 == r => (r, p.3 + 1, p.4),
                _ => (r, 0, 0),
            },
            (Some(r), Some(c), None) => match same {
                Some(p) if p.2 == r && p.3 + 1 == c => (r, c, p.4),
                _ => (r, c, 0),
            },
            (Some(r), Some(c), Some(m)) => (r, c, m),
        };
        prev = Some((g.fg, g.ucolor, row, col, msb));
        let pid = if g.ucolor & crate::app::UCOLOR_SET != 0 {
            colour_id(g.ucolor & !crate::app::UCOLOR_SET)
        } else {
            0
        };
        out.push(PhCell {
            x,
            img: colour_id(g.fg) | ((msb & 0xff) << 24),
            pid,
            row,
            col,
        });
    }
    out
}

/// Cut `n` rows off the top (or bottom) of a placement scrolled against the
/// margins.  False when nothing is left.
fn clip_rows(p: &mut Placement, n: i32, top: bool, cw: i32, ch: i32) -> bool {
    if n as u32 >= p.erows {
        return false;
    }
    let g = p.geom(cw, ch);
    if g.h <= 0.0 {
        return false;
    }
    let scale = p.sh / g.h;
    let cut = if top {
        n as f64 * ch as f64 - g.y
    } else {
        g.y + g.h - (p.erows as i32 - n) as f64 * ch as f64
    };
    let cut = cut.clamp(0.0, g.h);
    let src_cut = cut * scale;
    if src_cut >= p.sh {
        return false;
    }
    if top {
        p.sy += src_cut;
        p.yoff = 0;
    }
    p.sh -= src_cut;
    if p.rows != 0 {
        p.rows -= n as u32;
    }
    p.layout(cw, ch);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(cx: i32, cy: i32) -> Ctx {
        Ctx {
            cx,
            cy,
            rows: 24,
            cols: 80,
        }
    }

    fn gfx() -> Graphics {
        let mut g = Graphics::default();
        g.set_cell(10, 20);
        g
    }

    fn b64(data: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in data.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for k in 0..4 {
                if k <= c.len() {
                    s.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
                } else {
                    s.push('=');
                }
            }
        }
        s
    }

    fn cmd(g: &mut Graphics, s: &str, c: &Ctx) -> Outcome {
        g.handle(s.as_bytes(), c, Instant::now())
    }

    fn rgba(w: u32, h: u32, px: [u8; 4]) -> String {
        b64(&px.repeat((w * h) as usize))
    }

    fn reply_str(o: &Outcome) -> String {
        String::from_utf8_lossy(o.reply.as_deref().unwrap_or_default()).into_owned()
    }

    #[test]
    fn parses_control_data() {
        let c = parse(b"a=T,f=100,i=7,z=-3,H=-1,q=2").unwrap();
        assert_eq!((c.a, c.f, c.i, c.z, c.H, c.q), (b'T', 100, 7, -3, -1, 2));
        assert!(parse(b"a=TT").is_none());
        assert!(parse(b"i=-1").is_none());
        assert!(parse(b"i").is_none());
        let d = parse(b"").unwrap();
        assert_eq!((d.a, d.f, d.t, d.d), (b't', 32, b'd', b'a'));
    }

    #[test]
    fn base64_handles_chunks_and_padding() {
        let mut out = Vec::new();
        let mut d = B64::default();
        d.push(b"aGVsbG8", &mut out).unwrap();
        d.push(b"gd29y", &mut out).unwrap();
        d.flush(&mut out);
        assert_eq!(out, b"hello wor");
        let mut out = Vec::new();
        let mut d = B64::default();
        d.push(b"YQ==Yg==", &mut out).unwrap();
        assert_eq!(out, b"ab");
        assert!(B64::default().push(b"a*b", &mut Vec::new()).is_err());
    }

    #[test]
    fn transmit_and_reply() {
        let mut g = gfx();
        let o = cmd(&mut g, &format!("a=t,f=32,s=2,v=2,i=5;{}", rgba(2, 2, [1, 2, 3, 4])), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=5;OK\x1b\\");
        assert_eq!(g.images.len(), 1);
        assert_eq!(g.images[0].frames[0].data, [1, 2, 3, 4].repeat(4));
        // q=1 silences OK, but not errors; q=2 silences both.
        let o = cmd(&mut g, &format!("a=t,f=24,s=2,v=2,i=6,q=1;{}", b64(&[0; 12])), &ctx(0, 0));
        assert!(o.reply.is_none());
        let o = cmd(&mut g, &format!("a=t,f=24,s=2,v=2,i=6,q=1;{}", b64(&[0; 3])), &ctx(0, 0));
        assert!(reply_str(&o).starts_with("\x1b_Gi=6;ENODATA:"));
        let o = cmd(&mut g, &format!("a=t,f=24,s=2,v=2,i=6,q=2;{}", b64(&[0; 3])), &ctx(0, 0));
        assert!(o.reply.is_none());
        // No id, no reply.
        let o = cmd(&mut g, &format!("a=t,f=24,s=2,v=2;{}", b64(&[0; 3])), &ctx(0, 0));
        assert!(o.reply.is_none());
        // Both i and I.
        let o = cmd(&mut g, "a=t,i=1,I=2", &ctx(0, 0));
        assert!(reply_str(&o).contains("EINVAL"));
    }

    #[test]
    fn rgb_is_expanded_and_zlib_inflated() {
        use std::io::Write;
        let mut g = gfx();
        let raw = [10u8, 20, 30, 40, 50, 60];
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&raw).unwrap();
        let comp = z.finish().unwrap();
        let o = cmd(&mut g, &format!("a=t,f=24,o=z,s=2,v=1,i=1;{}", b64(&comp)), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=1;OK\x1b\\");
        assert_eq!(g.images[0].frames[0].data, [10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn png_is_decoded() {
        let mut png_data = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_data, 2, 1);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 0, 255, 0]).unwrap();
        }
        let mut g = gfx();
        let o = cmd(&mut g, &format!("a=t,f=100,i=3;{}", b64(&png_data)), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=3;OK\x1b\\");
        let img = &g.images[0];
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.frames[0].data, [255, 0, 0, 255, 0, 255, 0, 255]);
        let o = cmd(&mut g, &format!("a=t,f=100,i=4;{}", b64(b"not a png")), &ctx(0, 0));
        assert!(reply_str(&o).contains("EBADPNG"));
    }

    #[test]
    fn chunked_transmission() {
        let mut g = gfx();
        let data = b64(&[7u8; 4 * 4 * 4]);
        let (a, b) = data.split_at(40);
        let o = cmd(&mut g, &format!("a=T,f=32,s=4,v=4,i=9,m=1;{}", a), &ctx(3, 2));
        assert!(o.reply.is_none() && g.images.is_empty());
        let o = cmd(&mut g, &format!("m=0;{}", b), &ctx(5, 6));
        assert_eq!(reply_str(&o), "\x1b_Gi=9;OK\x1b\\");
        // The cursor at the final chunk is used.
        let p = &g.images[0].placements[0];
        assert_eq!((p.row, p.col), (6, 5));
        assert_eq!(o.cursor, Some((6, 6)));
    }

    #[test]
    fn other_commands_abort_uploads() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=1,v=1,i=1,m=1;{}", &rgba(1, 1, [1; 4])[..4]), &ctx(0, 0));
        cmd(&mut g, "a=d", &ctx(0, 0));
        let o = cmd(&mut g, "m=0;", &ctx(0, 0));
        assert!(o.reply.is_none());
        assert!(g.images.is_empty());
    }

    #[test]
    fn image_numbers_get_ids() {
        let mut g = gfx();
        let o = cmd(&mut g, &format!("a=t,f=32,s=1,v=1,I=13;{}", rgba(1, 1, [0; 4])), &ctx(0, 0));
        let id = g.images[0].id;
        assert_ne!(id, 0);
        assert_eq!(reply_str(&o), format!("\x1b_Gi={},I=13;OK\x1b\\", id));
        let o = cmd(&mut g, &format!("a=t,f=32,s=1,v=1,I=13;{}", rgba(1, 1, [0; 4])), &ctx(0, 0));
        assert_eq!(g.images.len(), 2);
        let id2 = g.images[1].id;
        assert_ne!(id, id2);
        assert!(reply_str(&o).contains(&format!("i={}", id2)));
        // Put by number uses the newest.
        cmd(&mut g, "a=p,I=13", &ctx(0, 0));
        assert_eq!(g.images[1].placements.len(), 1);
        assert!(g.images[0].placements.is_empty());
    }

    #[test]
    fn put_sizes_and_cursor() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=25,v=30,i=1;{}", rgba(25, 30, [9; 4])), &ctx(0, 0));
        // Natural size: 25x30 px in 10x20 cells -> 3x2 cells.
        let o = cmd(&mut g, "a=p,i=1,p=1", &ctx(4, 5));
        assert_eq!(reply_str(&o), "\x1b_Gi=1,p=1;OK\x1b\\");
        assert_eq!(o.cursor, Some((7, 6)));
        let p = &g.images[0].placements[0];
        assert_eq!((p.ecols, p.erows), (3, 2));
        // Only columns: rows follow the aspect ratio (50px wide -> 60px).
        let o = cmd(&mut g, "a=p,i=1,p=2,c=5", &ctx(0, 0));
        assert_eq!(o.cursor, Some((5, 2)));
        // Both: the box, image letterboxed inside.
        let o = cmd(&mut g, "a=p,i=1,p=3,c=10,r=2", &ctx(0, 0));
        assert_eq!(o.cursor, Some((10, 1)));
        let p = g.images[0].placements.iter().find(|p| p.id == 3).unwrap();
        let geom = p.geom(10, 20);
        assert!((geom.h - 40.0).abs() < 1e-6);
        assert!((geom.w - 25.0 * 40.0 / 30.0).abs() < 1e-6);
        assert!(geom.x > 0.0);
        // C=1 keeps the cursor; same placement id replaces.
        let o = cmd(&mut g, "a=p,i=1,p=3,C=1", &ctx(1, 1));
        assert_eq!(o.cursor, None);
        assert_eq!(g.images[0].placements.iter().filter(|p| p.id == 3).count(), 1);
        // Missing image.
        let o = cmd(&mut g, "a=p,i=99", &ctx(0, 0));
        assert!(reply_str(&o).starts_with("\x1b_Gi=99;ENOENT"));
        // Source rectangle is clipped to the image.
        cmd(&mut g, "a=p,i=1,p=4,x=20,y=10,w=100,h=100", &ctx(0, 0));
        let p = g.images[0].placements.iter().find(|p| p.id == 4).unwrap();
        assert_eq!((p.sx, p.sy, p.sw, p.sh), (20.0, 10.0, 5.0, 20.0));
    }

    #[test]
    fn retransmission_replaces_image_and_placements() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=T,f=32,s=1,v=1,i=1;{}", rgba(1, 1, [1; 4])), &ctx(0, 0));
        assert_eq!(g.images[0].placements.len(), 1);
        cmd(&mut g, &format!("a=t,f=32,s=1,v=1,i=1;{}", rgba(1, 1, [2; 4])), &ctx(0, 0));
        assert_eq!(g.images.len(), 1);
        assert!(g.images[0].placements.is_empty());
        assert_eq!(g.images[0].frames[0].data, [2; 4]);
    }

    #[test]
    fn delete_variants() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=10,v=20,i=1;{}", rgba(10, 20, [1; 4])), &ctx(0, 0));
        cmd(&mut g, &format!("a=t,f=32,s=10,v=20,i=2;{}", rgba(10, 20, [1; 4])), &ctx(0, 0));
        cmd(&mut g, "a=p,i=1,p=1,z=5", &ctx(0, 0));
        cmd(&mut g, "a=p,i=1,p=2", &ctx(5, 3));
        cmd(&mut g, "a=p,i=2,p=1", &ctx(9, 9));
        // By cell (1-based).
        cmd(&mut g, "a=d,d=p,x=6,y=4", &ctx(0, 0));
        assert_eq!(g.images[0].placements.len(), 1);
        // By z-index.
        cmd(&mut g, "a=d,d=z,z=5", &ctx(0, 0));
        assert!(g.images[0].placements.is_empty());
        assert_eq!(g.images.len(), 2, "lowercase keeps the data");
        // By id, freeing the data.
        cmd(&mut g, "a=d,d=I,i=2", &ctx(0, 0));
        assert_eq!(g.images.len(), 1);
        assert_eq!(g.images[0].id, 1);
        // Uppercase all: images that lose their placements are freed.
        cmd(&mut g, "a=p,i=1", &ctx(0, 0));
        cmd(&mut g, "a=d,d=A", &ctx(0, 0));
        assert!(g.images.is_empty());
    }

    #[test]
    fn anonymous_images_go_with_their_placement() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=T,f=32,s=1,v=1;{}", rgba(1, 1, [1; 4])), &ctx(0, 0));
        assert_eq!(g.images.len(), 1);
        cmd(&mut g, "a=d", &ctx(0, 0));
        assert!(g.images.is_empty());
        // Not displayed and not addressable: not kept at all.
        cmd(&mut g, &format!("a=t,f=32,s=1,v=1;{}", rgba(1, 1, [1; 4])), &ctx(0, 0));
        assert!(g.images.is_empty());
    }

    #[test]
    fn scrolling_moves_and_drops_placements() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=10,v=40,i=1;{}", rgba(10, 40, [1; 4])), &ctx(0, 0));
        cmd(&mut g, "a=p,i=1,p=1", &ctx(0, 5));
        g.scroll(0, 23, -3, true, -100);
        assert_eq!(g.images[0].placements[0].row, 2);
        g.scroll(0, 23, -50, true, -100);
        assert_eq!(g.images[0].placements[0].row, -48);
        g.scroll(0, 23, -60, true, -100);
        assert!(g.images[0].placements.is_empty());
        assert_eq!(g.images.len(), 1, "images with ids stay");

        // Margins: inside the region moves and is clipped at the top.
        cmd(&mut g, "a=p,i=1,p=2", &ctx(0, 10));
        g.scroll(10, 15, -1, false, 0);
        let p = &g.images[0].placements[0];
        assert_eq!((p.row, p.erows), (10, 1));
        assert!((p.sy - 20.0).abs() < 1e-6 && (p.sh - 20.0).abs() < 1e-6);
        // Outside the region: untouched.
        cmd(&mut g, "a=p,i=1,p=3", &ctx(0, 2));
        g.scroll(10, 15, -1, false, 0);
        assert!(g.images[0].placements.iter().any(|p| p.id == 3 && p.row == 2));
    }

    #[test]
    fn relative_placements() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=10,v=20,i=1;{}", rgba(10, 20, [1; 4])), &ctx(0, 0));
        cmd(&mut g, &format!("a=t,f=32,s=10,v=20,i=2;{}", rgba(10, 20, [1; 4])), &ctx(0, 0));
        let o = cmd(&mut g, "a=p,i=2,p=1,P=1,Q=1", &ctx(0, 0));
        assert!(reply_str(&o).contains("ENOPARENT"));
        cmd(&mut g, "a=p,i=1,p=1", &ctx(3, 4));
        let o = cmd(&mut g, "a=p,i=2,p=1,P=1,Q=1,H=2,V=-1", &ctx(0, 0));
        assert_eq!(o.cursor, None, "relative placements never move the cursor");
        let pos = g.positions(&HashMap::new());
        let child = g.images[1].placements[0].internal;
        assert_eq!(pos[&child], (3, 5));
        // A cycle: 1/1 relative to 2/1, which is relative to 1/1.
        let o = cmd(&mut g, "a=p,i=1,p=1,P=2,Q=1", &ctx(0, 0));
        assert!(reply_str(&o).contains("ECYCLE"));
        // Deleting the parent deletes the child, and the child's image.
        cmd(&mut g, "a=d,d=i,i=1", &ctx(0, 0));
        assert_eq!(g.images.len(), 1);
        assert_eq!(g.images[0].id, 1);
        // Virtual placements cannot be relative.
        let o = cmd(&mut g, "a=p,i=1,U=1,P=1,Q=1", &ctx(0, 0));
        assert!(reply_str(&o).contains("EINVAL"));
    }

    #[test]
    fn relative_chain_depth() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=1,v=1,i=1;{}", rgba(1, 1, [1; 4])), &ctx(0, 0));
        cmd(&mut g, "a=p,i=1,p=1", &ctx(0, 0));
        for k in 2..=MAX_DEPTH as u32 + 1 {
            let o = cmd(&mut g, &format!("a=p,i=1,p={},P=1,Q={}", k, k - 1), &ctx(0, 0));
            assert!(reply_str(&o).contains("OK"), "{}", k);
        }
        let o = cmd(&mut g, &format!("a=p,i=1,p=100,P=1,Q={}", MAX_DEPTH + 1), &ctx(0, 0));
        assert!(reply_str(&o).contains("ETOODEEP"));
    }

    #[test]
    fn virtual_placements() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=20,v=10,i=42;{}", rgba(20, 10, [1; 4])), &ctx(0, 0));
        let o = cmd(&mut g, "a=p,U=1,i=42,c=4,r=2,q=2", &ctx(7, 7));
        assert_eq!(o.cursor, None);
        assert!(g.has_virtual());
        let (ii, pi) = g.find_virtual(42, 0).unwrap();
        let (cols, rows, geom) = g.images[ii].placements[pi].vgeom(10, 20);
        assert_eq!((cols, rows), (4, 2));
        // 20x10 in a 40x40 box: 40x20, centred vertically.
        assert_eq!(geom, Geom { x: 0.0, y: 10.0, w: 40.0, h: 20.0 });
        // Position based deletes leave it alone; d=i removes it.
        cmd(&mut g, "a=d,d=a", &ctx(0, 0));
        cmd(&mut g, "a=d,d=z,z=0", &ctx(0, 0));
        assert!(g.find_virtual(42, 0).is_some());
        cmd(&mut g, "a=d,d=i,i=42", &ctx(0, 0));
        assert!(g.find_virtual(42, 0).is_none());
        assert!(g.items(0, 24, &HashMap::new()).is_empty());
    }

    #[test]
    fn feature_queries() {
        let mut g = gfx();
        let o = cmd(&mut g, "a=q,i=31,e=T,U=1,C=1,f=999", &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=31,e=T,U=1,C=1;OK\x1b\\");
        let o = cmd(&mut g, "a=q,i=31,e=f,r=1,X=1", &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=31,e=f,r=1,X=1;OK\x1b\\");
        let o = cmd(&mut g, "a=q,i=31,e=W", &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=31;OK\x1b\\");
        let o = cmd(&mut g, "a=t,i=31,e=T", &ctx(0, 0));
        assert!(reply_str(&o).contains("EINVAL"));
        // A plain query stores nothing.
        let o = cmd(&mut g, "i=31,s=1,v=1,a=q,t=d,f=24;AAAA", &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=31;OK\x1b\\");
        assert!(g.images.is_empty());
        // Indexed formats are supported.
        let o = cmd(&mut g, "a=q,i=1,s=1,v=1,f=8;AA==", &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=1;OK\x1b\\");
    }

    #[test]
    fn files_and_temporary_files() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("st-tty-graphics-protocol-{}.rgba", std::process::id()));
        std::fs::write(&path, [0u8, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let p = b64(&os_bytes(&path));
        let mut g = gfx();
        let o = cmd(&mut g, &format!("a=t,t=f,f=32,s=1,v=1,O=4,S=4,i=1;{}", p), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=1;OK\x1b\\");
        assert_eq!(g.images[0].frames[0].data, [1, 2, 3, 4]);
        assert!(path.exists(), "t=f keeps the file");
        let o = cmd(&mut g, &format!("a=t,t=f,f=32,s=1,v=1,O=10,S=4,i=2;{}", p), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=2;EBADF:Failed to read image file\x1b\\");
        let o = cmd(&mut g, &format!("a=t,t=f,f=32,s=1,v=1,i=2;{}", b64(b"/proc/self/environ")), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=2;EBADF:Failed to read image file\x1b\\");
        let o = cmd(&mut g, &format!("a=t,t=f,f=32,s=1,v=1,i=2;{}", b64(b"/dev/zero")), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=2;EBADF:Failed to read image file\x1b\\");
        let o = cmd(&mut g, &format!("a=t,t=t,f=32,s=1,v=1,i=3,S=4;{}", p), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=3;OK\x1b\\");
        assert!(!path.exists(), "t=t deletes the temporary file");
    }

    #[test]
    fn shared_memory() {
        let name = format!("/st-gfx-test-{}", std::process::id());
        let cname = CString::new(name.clone()).unwrap();
        unsafe {
            let fd = libc::shm_open(cname.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o600);
            assert!(fd >= 0);
            let data = [9u8, 8, 7, 6];
            assert_eq!(libc::write(fd, data.as_ptr() as *const _, 4), 4);
            libc::close(fd);
        }
        let mut g = gfx();
        let o = cmd(&mut g, &format!("a=t,t=s,f=32,s=1,v=1,i=1;{}", b64(name.as_bytes())), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=1;OK\x1b\\");
        assert_eq!(g.images[0].frames[0].data, [9, 8, 7, 6]);
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0) };
        assert!(fd < 0, "the object is unlinked");
    }

    #[test]
    fn animation_frames_and_playback() {
        let mut g = gfx();
        let t0 = Instant::now();
        let c = ctx(0, 0);
        g.handle(format!("a=T,f=32,s=2,v=1,i=1;{}", rgba(2, 1, [255, 0, 0, 255])).as_bytes(), &c, t0);
        // Frame 2: green pixel at x=1 over a copy of frame 1.
        let o = g.handle(format!("a=f,i=1,c=1,x=1,s=1,v=1,z=100;{}", rgba(1, 1, [0, 255, 0, 255])).as_bytes(), &c, t0);
        assert_eq!(reply_str(&o), "\x1b_Gi=1;OK\x1b\\");
        // Frame 3: blank canvas with background colour, half transparent blue blended.
        g.handle(format!("a=f,i=1,Y={},s=1,v=1;{}", 0x000000ffu32, rgba(1, 1, [0, 0, 255, 128])).as_bytes(), &c, t0);
        let img = &g.images[0];
        assert_eq!(img.frames.len(), 3);
        assert_eq!(img.frames[1].data, [255, 0, 0, 255, 0, 255, 0, 255]);
        assert_eq!(img.frames[1].gap, 100);
        assert_eq!(img.frames[2].gap, DEFAULT_GAP);
        assert_eq!(&img.frames[2].data[4..], [0, 0, 0, 255]);
        assert_eq!(img.frames[2].data[3], 255);
        assert!(img.frames[2].data[2] > 120 && img.frames[2].data[2] < 136);
        // Edit frame 3 in place, replacing.
        g.handle(format!("a=f,i=1,r=3,X=1,x=1,s=1,v=1;{}", rgba(1, 1, [1, 2, 3, 4])).as_bytes(), &c, t0);
        assert_eq!(&g.images[0].frames[2].data[4..], [1, 2, 3, 4]);
        // Out of bounds frame data.
        let o = g.handle(format!("a=f,i=1,x=2,s=1,v=1;{}", rgba(1, 1, [0; 4])).as_bytes(), &c, t0);
        assert!(reply_str(&o).contains("EINVAL"));

        // Root frame is gapless: running skips straight to frame 2.
        assert!(g.next_tick().is_none());
        g.handle(b"a=a,i=1,s=3", &c, t0);
        assert!(g.tick(t0));
        assert_eq!(g.images[0].current, 1);
        assert_eq!(g.next_tick(), Some(t0 + Duration::from_millis(100)));
        assert!(!g.tick(t0 + Duration::from_millis(50)));
        assert!(g.tick(t0 + Duration::from_millis(100)));
        assert_eq!(g.images[0].current, 2);
        // Client driven: set the current frame, stop.
        g.handle(b"a=a,i=1,c=1,s=1", &c, t0);
        assert_eq!(g.images[0].current, 0);
        assert!(g.next_tick().is_none());
        // Loop count: v=2 plays one loop and stops.
        g.handle(b"a=a,i=1,r=1,z=10", &c, t0);
        g.handle(b"a=a,i=1,v=2,s=3", &c, t0);
        let mut t = t0;
        for _ in 0..20 {
            t += Duration::from_millis(30);
            g.tick(t);
        }
        assert_eq!(g.images[0].anim, Anim::Stopped);
        // Loading mode waits at the last frame.
        g.handle(b"a=a,i=1,c=3,s=2", &c, t);
        g.tick(t + Duration::from_millis(500));
        assert_eq!(g.images[0].current, 2);
        assert!(g.next_tick().is_none());
    }

    #[test]
    fn frame_composition() {
        let mut g = gfx();
        let c = ctx(0, 0);
        cmd(&mut g, &format!("a=t,f=32,s=2,v=2,i=1;{}", rgba(2, 2, [255, 0, 0, 255])), &c);
        cmd(&mut g, &format!("a=f,i=1,s=2,v=2;{}", rgba(2, 2, [0, 0, 255, 255])), &c);
        let o = cmd(&mut g, "a=c,i=1,r=2,c=1,w=1,h=1,X=1,Y=1,x=0,y=0,C=1", &c);
        assert!(o.reply.is_none());
        assert_eq!(&g.images[0].frames[0].data[..8], [0, 0, 255, 255, 255, 0, 0, 255]);
        let o = cmd(&mut g, "a=c,i=1,r=1,c=1,w=2,h=1,X=0,Y=0,x=0,y=0", &c);
        assert!(reply_str(&o).contains("EINVAL"));
        let o = cmd(&mut g, "a=c,i=1,r=1,c=9", &c);
        assert!(reply_str(&o).contains("ENOENT"));
        let o = cmd(&mut g, "a=c,i=1,r=1,c=2,x=1,w=2", &c);
        assert!(reply_str(&o).contains("EINVAL"));
    }

    #[test]
    fn delete_frames() {
        let mut g = gfx();
        let c = ctx(0, 0);
        cmd(&mut g, &format!("a=t,f=32,s=1,v=1,i=1;{}", rgba(1, 1, [1; 4])), &c);
        cmd(&mut g, &format!("a=f,i=1;{}", rgba(1, 1, [2; 4])), &c);
        assert_eq!(g.images[0].frames.len(), 2);
        cmd(&mut g, "a=d,d=f,i=1", &c);
        assert_eq!(g.images[0].frames.len(), 1);
    }

    #[test]
    fn indexed_images() {
        let mut g = gfx();
        let o = cmd(&mut g, &format!("a=t,f=16,s=2,v=1,i=1;{}", b64(&[3, 255, 248, 0])), &ctx(0, 0));
        assert_eq!(reply_str(&o), "\x1b_Gi=1;OK\x1b\\");
        assert!(g.images[0].indexed);
        assert_eq!(g.images[0].frames[0].data, [3, 255, 248, 0]);
        let o = cmd(&mut g, &format!("a=f,i=1;{}", rgba(2, 1, [0; 4])), &ctx(0, 0));
        assert!(reply_str(&o).contains("EINVAL"));
        cmd(&mut g, &format!("a=t,f=8,s=2,v=1,i=2;{}", b64(&[1, 2])), &ctx(0, 0));
        assert_eq!(g.images[1].frames[0].data, [1, 255, 2, 255]);
    }

    #[test]
    fn quota_evicts_unplaced_images_first() {
        let mut g = gfx();
        g.quota = 1000;
        let side = 8u32; // 256 bytes each
        let data = b64(&vec![0u8; (side * side * 4) as usize]);
        for i in 1..=10u32 {
            let a = if i == 1 { "T" } else { "t" };
            cmd(&mut g, &format!("a={},f=32,s={},v={},i={},q=2;{}", a, side, side, i, data), &ctx(0, 0));
        }
        assert!(g.used <= 1000);
        assert!(g.image_by_id(1).is_some(), "the displayed image survives");
        assert!(g.image_by_id(2).is_none(), "the oldest unplaced image went");
        assert!(g.image_by_id(10).is_some());
    }

    #[test]
    fn placeholder_diacritics() {
        assert_eq!(diacritic_value(0x0305), Some(0));
        assert_eq!(diacritic_value(0x030D), Some(1));
        assert_eq!(diacritic_value(0x1D244), Some(296));
        assert_eq!(diacritic_value(0x0300), None);
        let mut ph = 0;
        assert!(ph_push(&mut ph, 4));
        assert!(ph_push(&mut ph, 0));
        assert_eq!((ph_get(ph, 0), ph_get(ph, 1), ph_get(ph, 2)), (Some(4), Some(0), None));
        assert!(ph_push(&mut ph, 296));
        assert!(!ph_push(&mut ph, 1));
        assert_eq!(ph_get(ph, 2), Some(296));
    }

    #[test]
    fn placeholder_inference() {
        use crate::app::{truecolor, Glyph, UCOLOR_SET};
        let ph = |fg: u32, d: &[u32]| {
            let mut g = Glyph {
                u: PLACEHOLDER,
                fg,
                ..Glyph::default()
            };
            for &v in d {
                ph_push(&mut g.ph, v);
            }
            g
        };
        // Row only on the first cell; the rest inferred.
        let line = vec![ph(42, &[1]), ph(42, &[]), ph(42, &[]), Glyph::default(), ph(42, &[])];
        let cells = placeholder_cells(&line);
        let rc: Vec<(usize, u32, u32)> = cells.iter().map(|c| (c.x, c.row, c.col)).collect();
        assert_eq!(rc, vec![(0, 1, 0), (1, 1, 1), (2, 1, 2), (4, 0, 0)]);
        assert!(cells.iter().all(|c| c.img == 42 && c.pid == 0));
        // Third diacritic, true colour id and placement id.
        let mut g = ph(truecolor(0, 1, 2), &[0, 3, 2]);
        g.ucolor = UCOLOR_SET | 7;
        let mut g2 = g;
        g2.ph = 0;
        ph_push(&mut g2.ph, 0);
        ph_push(&mut g2.ph, 4);
        let cells = placeholder_cells(&[g, g2]);
        assert_eq!(cells[0], PhCell { x: 0, img: (2 << 24) | 0x102, pid: 7, row: 0, col: 3 });
        assert_eq!(cells[1].img, (2 << 24) | 0x102, "msb inherited");
        // A different colour breaks the inference.
        let cells = placeholder_cells(&[ph(1, &[2, 5]), ph(2, &[])]);
        assert_eq!((cells[1].row, cells[1].col), (0, 0));
    }

    #[test]
    fn zoom_resizes_natural_placements() {
        let mut g = gfx();
        cmd(&mut g, &format!("a=t,f=32,s=30,v=40,i=1;{}", rgba(30, 40, [1; 4])), &ctx(0, 0));
        cmd(&mut g, "a=p,i=1,p=1", &ctx(0, 0));
        cmd(&mut g, "a=p,i=1,p=2,c=2,r=2", &ctx(0, 0));
        g.set_cell(20, 40);
        let p = &g.images[0].placements;
        assert_eq!((p[0].ecols, p[0].erows), (2, 1));
        assert_eq!((p[1].ecols, p[1].erows), (2, 2));
    }
}
