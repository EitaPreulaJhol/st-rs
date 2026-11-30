//! ConPTY backend: a Windows pseudoconsole plus the child attached to it.
//!
//! The API (Windows 10 1809 and newer):
//!
//! ```c
//! HRESULT CreatePseudoConsole(COORD size, HANDLE in, HANDLE out, DWORD flags, HPCON *pc);
//! HRESULT ResizePseudoConsole(HPCON pc, COORD size);
//! void    ClosePseudoConsole(HPCON pc);
//! ```
//!
//! The child is started with `CreateProcessW` and a
//! `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` attribute carrying the `HPCON`. The
//! console host then owns the two pipe ends it was handed, and everything the
//! child writes to its console arrives as a stream of VT sequences on the read
//! end we keep; whatever we write to the input pipe is delivered to the child
//! as console input, with the console host doing the line editing.
//!
//! The console host's output stream is UTF-8, which is why this backend needs
//! no locale or code page handling: the bytes go straight into the parser.
//!
//! The three entry points are resolved with `GetProcAddress` rather than linked
//! directly, so the binary starts and can report a useful error on Windows
//! builds older than 1809 instead of failing to load.

#![allow(non_camel_case_types, non_snake_case)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::ptr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Win32 declarations (only what the backend needs, no extra crates)
// ---------------------------------------------------------------------------

type BOOL = i32;
type DWORD = u32;
type HANDLE = isize;
type HPCON = isize;
type HRESULT = i32;

const ERROR_BROKEN_PIPE: DWORD = 109;
const ERROR_NOT_ENOUGH_MEMORY: DWORD = 8;
const EXTENDED_STARTUPINFO_PRESENT: DWORD = 0x0008_0000;
const WAIT_OBJECT_0: DWORD = 0;
const INFINITE: DWORD = 0xFFFF_FFFF;

/// `ProcThreadAttributeValue(22, FALSE, TRUE, FALSE)`, i.e. attribute 22
/// (`PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`) with the "input" bit set.
const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;

/// Console decode buffer: big enough that the reader thread rarely wakes up.
const READ_CHUNK: usize = 64 * 1024;

/// What the reader thread reports.
enum Event {
    Data(Vec<u8>),
    /// ReadFile failed with this Win32 error; the stream is over.
    Failed(u32),
}

#[repr(C)]
struct COORD {
    x: i16,
    y: i16,
}

#[repr(C)]
struct STARTUPINFOW {
    cb: DWORD,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: DWORD,
    dw_y: DWORD,
    dw_x_size: DWORD,
    dw_y_size: DWORD,
    dw_x_count_chars: DWORD,
    dw_y_count_chars: DWORD,
    dw_fill_attribute: DWORD,
    dw_flags: DWORD,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: HANDLE,
    h_std_output: HANDLE,
    h_std_error: HANDLE,
}

#[repr(C)]
struct STARTUPINFOEXW {
    startup_info: STARTUPINFOW,
    lp_attribute_list: *mut c_void,
}

#[repr(C)]
struct PROCESS_INFORMATION {
    h_process: HANDLE,
    h_thread: HANDLE,
    dw_process_id: DWORD,
    dw_thread_id: DWORD,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreatePipe(
        read: *mut HANDLE,
        write: *mut HANDLE,
        sa: *mut c_void,
        size: DWORD,
    ) -> BOOL;
    fn ReadFile(h: HANDLE, buf: *mut c_void, n: DWORD, read: *mut DWORD, ovl: *mut c_void) -> BOOL;
    fn WriteFile(h: HANDLE, buf: *const c_void, n: DWORD, written: *mut DWORD, ovl: *mut c_void) -> BOOL;
    fn CloseHandle(h: HANDLE) -> BOOL;
    #[allow(clippy::too_many_arguments)]
    fn CreateProcessW(
        app: *const u16,
        cmd: *mut u16,
        pa: *mut c_void,
        ta: *mut c_void,
        inherit: BOOL,
        flags: DWORD,
        env: *mut c_void,
        dir: *const u16,
        si: *mut STARTUPINFOW,
        pi: *mut PROCESS_INFORMATION,
    ) -> BOOL;
    fn InitializeProcThreadAttributeList(
        list: *mut c_void,
        count: DWORD,
        flags: DWORD,
        size: *mut usize,
    ) -> BOOL;
    fn UpdateProcThreadAttribute(
        list: *mut c_void,
        flags: DWORD,
        attr: usize,
        value: *mut c_void,
        size: usize,
        prev: *mut c_void,
        ret: *mut usize,
    ) -> BOOL;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
    fn TerminateProcess(h: HANDLE, code: u32) -> BOOL;
    fn WaitForSingleObject(h: HANDLE, ms: DWORD) -> DWORD;
    fn GetExitCodeProcess(h: HANDLE, code: *mut DWORD) -> BOOL;
    fn GetModuleHandleW(name: *const u16) -> HANDLE;
    fn GetProcAddress(module: HANDLE, name: *const u8) -> *mut c_void;
}

type CreatePseudoConsoleFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, DWORD, *mut HPCON) -> HRESULT;
type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

struct Api {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
}

fn load_api() -> io::Result<Api> {
    unsafe {
        let name: Vec<u16> = std::ffi::OsStr::new("kernel32.dll")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let module = GetModuleHandleW(name.as_ptr());
        if module == 0 {
            return Err(io::Error::last_os_error());
        }
        let resolve = |sym: &[u8]| -> *mut c_void {
            debug_assert_eq!(sym.last(), Some(&0));
            GetProcAddress(module, sym.as_ptr())
        };
        let create = resolve(b"CreatePseudoConsole\0");
        let resize = resolve(b"ResizePseudoConsole\0");
        let close = resolve(b"ClosePseudoConsole\0");
        if create.is_null() || resize.is_null() || close.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "ConPTY is unavailable: it requires Windows 10 version 1809 or newer",
            ));
        }
        Ok(Api {
            create: std::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(COORD, HANDLE, HANDLE, DWORD, *mut HPCON) -> HRESULT,
            >(create),
            resize: std::mem::transmute::<
                *mut c_void,
                unsafe extern "system" fn(HPCON, COORD) -> HRESULT,
            >(resize),
            close: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(HPCON)>(close),
        })
    }
}

fn api() -> io::Result<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| load_api().ok())
        .as_ref()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "ConPTY is unavailable: it requires Windows 10 version 1809 or newer",
            )
        })
}

fn cvt(ok: BOOL) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

// ---------------------------------------------------------------------------
// Pty
// ---------------------------------------------------------------------------

/// Knobs that decide how the pipes and the pseudoconsole attribute are set up.
///
/// They exist to pin down, in one CI run, which combination the Windows
/// pseudoconsole actually accepts; `spawn` uses the documented one.  Remove
/// once the smoke test passes.
#[doc(hidden)]
#[derive(Clone, Copy, Default)]
pub struct SpawnConfig {
    /// Create the pipe handles as inheritable.
    pub inheritable_pipes: bool,
    /// Pass a pointer to the HPCON instead of the HPCON itself.
    pub hpc_as_pointer: bool,
    /// Pass bInheritHandles = TRUE to CreateProcessW.
    pub inherit_handles: bool,
}

/// A pseudoconsole and the process attached to it.
///
/// Bytes written with [`Pty::write`] reach the child as console input; bytes it
/// writes to its console come back from [`Pty::read`] as a VT stream.
pub struct Pty {
    hpcon: HPCON,
    api: &'static Api,
    /// Our end of the console input pipe. `None` once the pty was hung up.
    input: Option<OwnedHandle>,
    /// Decoded output from the reader thread. Disconnected means EOF.
    output: Receiver<Event>,
    /// The two pipe ends handed to the console host. It is documented to keep
    /// them alive for the lifetime of the pseudoconsole; closing them as soon
    /// as CreatePseudoConsole returns leaves the console without a stream.
    #[allow(dead_code)] // kept alive on purpose, never read
    console_ends: (OwnedHandle, OwnedHandle),
    /// Bytes of the last chunk that did not fit in the caller's buffer.
    pending: Vec<u8>,
    process: OwnedHandle,
    pid: u32,
    /// HRESULT returned by CreatePseudoConsole, for diagnostics.
    create_hr: i32,
    status: Option<i32>,
}

impl Pty {
    /// Start `command_line` (a Windows command line, run through the shell
    /// rules of `CreateProcessW`) inside a new pseudoconsole.
    pub fn spawn(command_line: &str, cols: u16, rows: u16) -> io::Result<Pty> {
        Pty::spawn_with(command_line, cols, rows, SpawnConfig::default())
    }

    /// See [`SpawnConfig`].
    #[doc(hidden)]
    pub fn spawn_with(
        command_line: &str,
        cols: u16,
        rows: u16,
        cfg: SpawnConfig,
    ) -> io::Result<Pty> {
        let api = api()?;
        let size = COORD {
            x: cols.max(1) as i16,
            y: rows.max(1) as i16,
        };

        // The console host takes ownership of the read end of the input pipe
        // and the write end of the output pipe.
        let (input_read, input_write) = pipe(cfg.inheritable_pipes)?;
        let (output_read, output_write) = pipe(cfg.inheritable_pipes)?;

        let mut hpcon: HPCON = 0;
        let hr = unsafe {
            (api.create)(
                size,
                input_read.as_raw_handle() as HANDLE,
                output_write.as_raw_handle() as HANDLE,
                0,
                &mut hpcon,
            )
        };
        if hr < 0 {
            return Err(io::Error::other(format!(
                "CreatePseudoConsole failed with HRESULT 0x{:08x}",
                hr as u32
            )));
        }
        let (process, pid) = match spawn_child(hpcon, command_line, cfg) {
            Ok(v) => v,
            Err(e) => {
                unsafe { (api.close)(hpcon) };
                return Err(e);
            }
        };

        // The console host writes on its own schedule; a thread keeps the pipe
        // drained so the child never blocks on a full pipe while our message
        // loop is busy drawing.
        let (tx, rx) = mpsc::sync_channel::<Event>(256);
        let reader = thread::Builder::new()
            .name("conpty-reader".into())
            .spawn(move || read_loop(output_read, tx))?;

        // The reader thread owns the read end and exits with it; it is not
        // joined because a blocked ReadFile cannot be cancelled portably.
        drop(reader);

        Ok(Pty {
            hpcon,
            api,
            input: Some(input_write),
            output: rx,
            console_ends: (input_read, output_write),
            pending: Vec::with_capacity(READ_CHUNK),
            process,
            pid,
            create_hr: hr,
            status: None,
        })
    }

    /// Bytes waiting to be consumed by the terminal.
    pub fn read(&mut self, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<usize> {
        if !self.pending.is_empty() {
            return Ok(take(&mut self.pending, buf));
        }
        let chunk = match timeout {
            None => self.output.recv().ok(),
            Some(t) => match self.output.recv_timeout(t) {
                Ok(v) => Some(v),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "no output from the pseudoconsole",
                    ))
                }
                Err(RecvTimeoutError::Disconnected) => None,
            },
        };
        match chunk {
            // Disconnected: the console host closed the pipe, which is EOF.
            None => Ok(0),
            Some(Event::Failed(code)) => Err(io::Error::from_raw_os_error(code as i32)),
            Some(Event::Data(v)) => {
                self.pending = v;
                Ok(take(&mut self.pending, buf))
            }
        }
    }

    /// Send `buf` to the child's console input. Returns how much was accepted;
    /// ConPTY input pipes are drained by the console host, so a short write is
    /// rare and the caller can retry.
    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let input = self
            .input
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "the pty was hung up"))?;
        let mut written: DWORD = 0;
        cvt(unsafe {
            WriteFile(
                input.as_raw_handle() as HANDLE,
                buf.as_ptr() as *const c_void,
                buf.len() as DWORD,
                &mut written,
                ptr::null_mut(),
            )
        })?;
        Ok(written as usize)
    }

    /// Resize the console, which is how the child learns about a new geometry.
    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let size = COORD {
            x: cols.max(1) as i16,
            y: rows.max(1) as i16,
        };
        let hr = unsafe { (self.api.resize)(self.hpcon, size) };
        if hr < 0 {
            return Err(io::Error::other(format!(
                "ResizePseudoConsole failed with HRESULT 0x{:08x}",
                hr as u32
            )));
        }
        Ok(())
    }

    /// Hang up: close the input pipe (the console sees EOF) and terminate the
    /// child, mirroring the SIGHUP that `ttyhangup` sends on Unix.
    pub fn hangup(&mut self) {
        self.input.take();
        if self.status.is_none() {
            unsafe { TerminateProcess(self.process.as_raw_handle() as HANDLE, 1) };
        }
    }

    /// Exit status of the child, if it already finished.
    pub fn try_wait(&mut self) -> io::Result<Option<i32>> {
        if let Some(code) = self.status {
            return Ok(Some(code));
        }
        let rc = unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, 0) };
        if rc != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let mut code: DWORD = 0;
        cvt(unsafe { GetExitCodeProcess(self.process.as_raw_handle() as HANDLE, &mut code) })?;
        let code = code as i32;
        self.status = Some(code);
        Ok(Some(code))
    }

    /// Wait up to `timeout` for the child to exit.
    pub fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Option<i32>> {
        if self.status.is_some() {
            return self.try_wait();
        }
        let ms = match timeout {
            None => INFINITE,
            Some(t) => t.as_millis().min(INFINITE as u128) as DWORD,
        };
        let rc = unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, ms) };
        if rc != WAIT_OBJECT_0 {
            return Ok(None);
        }
        self.try_wait()
    }

    /// Process id of the child, for diagnostics.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The pseudoconsole handle, for diagnostics.
    pub fn handle(&self) -> isize {
        self.hpcon
    }

    /// What CreatePseudoConsole returned, for diagnostics.
    pub fn create_result(&self) -> i32 {
        self.create_hr
    }

    /// Write a marker into the console's own output pipe end and let the reader
    /// thread pick it up. If the marker comes back, the pipe and the reader are
    /// sound and anything missing has to come from the console host.
    #[doc(hidden)]
    pub fn pipe_self_test(&mut self) -> io::Result<()> {
        let mut written: DWORD = 0;
        let marker = b"SELFTEST\r\n";
        cvt(unsafe {
            WriteFile(
                self.console_ends.1.as_raw_handle() as HANDLE,
                marker.as_ptr() as *const c_void,
                marker.len() as DWORD,
                &mut written,
                ptr::null_mut(),
            )
        })?;
        Ok(())
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.input.take();
        if self.status.is_none() {
            unsafe {
                TerminateProcess(self.process.as_raw_handle() as HANDLE, 1);
                WaitForSingleObject(self.process.as_raw_handle() as HANDLE, 5000);
            }
        }
        // Closing the pseudoconsole releases the console host and with it the
        // two pipe ends it owned.
        unsafe { (self.api.close)(self.hpcon) };
    }
}

fn take(pending: &mut Vec<u8>, out: &mut [u8]) -> usize {
    let n = pending.len().min(out.len());
    out[..n].copy_from_slice(&pending[..n]);
    pending.drain(..n);
    n
}

#[repr(C)]
struct SECURITY_ATTRIBUTES {
    n_length: DWORD,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: BOOL,
}

fn pipe(inheritable: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = 0;
    let mut write: HANDLE = 0;
    let mut sa = SECURITY_ATTRIBUTES {
        n_length: std::mem::size_of::<SECURITY_ATTRIBUTES>() as DWORD,
        lp_security_descriptor: ptr::null_mut(),
        b_inherit_handle: inheritable as BOOL,
    };
    let sa_ptr = if inheritable {
        &mut sa as *mut SECURITY_ATTRIBUTES
    } else {
        ptr::null_mut()
    };
    cvt(unsafe { CreatePipe(&mut read, &mut write, sa_ptr as *mut c_void, 0) })?;
    unsafe {
        Ok((
            OwnedHandle::from_raw_handle(read as RawHandle),
            OwnedHandle::from_raw_handle(write as RawHandle),
        ))
    }
}

fn read_loop(source: OwnedHandle, tx: SyncSender<Event>) {
    let handle = source.as_raw_handle() as HANDLE;
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        let mut n: DWORD = 0;
        let ok = unsafe {
            ReadFile(
                handle,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as DWORD,
                &mut n,
                ptr::null_mut(),
            )
        };
        if ok == 0 || n == 0 {
            let err = io::Error::last_os_error().raw_os_error().unwrap_or(0) as DWORD;
            if ok == 0 && err == ERROR_NOT_ENOUGH_MEMORY {
                continue;
            }
            if ok == 0 && err != ERROR_BROKEN_PIPE {
                let _ = tx.send(Event::Failed(err));
            }
            break;
        }
        if tx.send(Event::Data(buf[..n as usize].to_vec())).is_err() {
            break;
        }
    }
}

fn spawn_child(
    hpcon: HPCON,
    command_line: &str,
    cfg: SpawnConfig,
) -> io::Result<(OwnedHandle, u32)> {
    // The attribute list has to be sized first: the call fails with
    // ERROR_INSUFFICIENT_BUFFER and writes the required size.
    let mut size: usize = 0;
    unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let words = size.div_ceil(std::mem::size_of::<usize>());
    let mut storage = vec![0usize; words];
    let list = storage.as_mut_ptr() as *mut c_void;
    cvt(unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut size) })?;

    // Handle-valued attribute, like PROC_THREAD_ATTRIBUTE_PARENT_PROCESS: the
    // value is the HPCON itself, not a pointer to it.
    let mut hpcon_copy = hpcon;
    let value = if cfg.hpc_as_pointer {
        &mut hpcon_copy as *mut HPCON as *mut c_void
    } else {
        hpcon as *mut c_void
    };
    let updated = cvt(unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            value,
            std::mem::size_of::<HPCON>(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    });
    if let Err(e) = updated {
        unsafe { DeleteProcThreadAttributeList(list) };
        return Err(e);
    }

    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.startup_info.cb = std::mem::size_of::<STARTUPINFOEXW>() as DWORD;
    si.lp_attribute_list = list;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let mut cmd = wide(command_line);

    let ok = unsafe {
        CreateProcessW(
            ptr::null(),
            cmd.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            cfg.inherit_handles as BOOL,
            EXTENDED_STARTUPINFO_PRESENT,
            ptr::null_mut(),
            ptr::null(),
            &mut si.startup_info,
            &mut pi,
        )
    };
    let result = cvt(ok);
    unsafe {
        DeleteProcThreadAttributeList(list);
        if ok != 0 {
            CloseHandle(pi.h_thread);
        }
    }
    result?;
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(pi.h_process as RawHandle),
            pi.dw_process_id,
        )
    })
}
