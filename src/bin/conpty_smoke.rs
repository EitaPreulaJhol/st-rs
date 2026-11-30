//! Native Windows smoke test for the ConPTY backend.
//!
//! It starts a console through `CreatePseudoConsole`, drives it like a terminal
//! would, and checks three properties that matter for the port:
//!
//! 1. the output really is a VT stream we can read (the child's `echo` comes
//!    back on the output pipe),
//! 2. input written to the pty reaches the child (the shell runs our command),
//! 3. `ResizePseudoConsole` reaches the child (the console reports the new
//!    width).
//!
//! Run it on Windows with `cargo run --bin conpty_smoke`. No Cygwin, no X
//! server, no extra crates.

#[cfg(windows)]
fn main() {
    if let Err(e) = imp::run() {
        eprintln!("conpty_smoke: FAIL: {e}");
        std::process::exit(1);
    }
    println!("conpty_smoke: PASS");
}

#[cfg(not(windows))]
fn main() {
    eprintln!("conpty_smoke: skipped, this test only runs on Windows");
}

#[cfg(windows)]
mod imp {
    use st::pty::{Pty, SpawnConfig};
    use std::time::{Duration, Instant};

    const STARTUP: Duration = Duration::from_secs(30);
    const COMMAND: Duration = Duration::from_secs(60);

    pub fn run() -> Result<(), String> {
        report_environment();

        let shell = std::env::var("COMSPEC")
            .unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".to_string());

        // 0. Does the child get a console at all? Ask it to dump MODE CON to a
        //    file: that answer does not travel through the pty's output pipe.
        {
            let probe = r"C:\Windows\Temp\conpty-probe.txt";
            let _ = std::fs::remove_file(probe);
            let mut h = Harness::new(
                &format!("\"{shell}\" /c mode con > {probe} 2>&1"),
                80,
                24,
            )?;
            let status = h.pty.wait(Some(Duration::from_secs(30)));
            println!("console probe: child status {status:?}");
            match std::fs::read_to_string(probe) {
                Ok(text) => println!("console probe file:\n{}", text.trim()),
                Err(e) => println!("console probe file: {e}"),
            }
            h.pty.hangup();
        }

        // 0b. Does console output from the child reach us at all? Drive a
        //     child that writes many lines straight to the console.
        {
            let line = format!("\"{shell}\" /c for /L %i in (1,1,50) do @echo FLOOD-%i");
            let mut h = Harness::new(&line, 80, 24)?;
            println!("flood probe: CreatePseudoConsole hr 0x{:08x}", h.pty.create_result() as u32);
            let mut collected: Vec<u8> = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let mut buf = vec![0u8; 65536];
            while std::time::Instant::now() < deadline {
                match h.pty.read(&mut buf, Some(Duration::from_millis(500))) {
                    Ok(0) => break,
                    Ok(n) => collected.extend_from_slice(&buf[..n]),
                    Err(_) => {}
                }
            }
            println!("flood probe: {} bytes of console output", collected.len());
            let head = &collected[..collected.len().min(96)];
            println!("flood probe: first bytes {:02x?}", head);
            println!(
                "flood probe: as text {:?}",
                String::from_utf8_lossy(head).escape_debug().to_string()
            );
            match h.pty.wait(Some(Duration::from_secs(5))) {
                Ok(code) => println!("flood probe: child exit {code:?}"),
                Err(e) => println!("flood probe: wait {e}"),
            }
            h.pty.hangup();
        }

        // 1a. Is our own side of the pipes sound? Put a marker into the
        //     console's output end and see whether the reader delivers it.
        {
            let mut h = Harness::new(&format!("\"{shell}\" /Q /K"), 80, 24)?;
            h.pty
                .pipe_self_test()
                .map_err(|e| format!("self test write: {e}"))?;
            match h.pty.read(&mut vec![0u8; 4096], Some(Duration::from_secs(5))) {
                Ok(0) => println!("pipe self test: EOF"),
                Ok(n) => println!("pipe self test: read {n} bytes, reader is sound"),
                Err(e) => println!("pipe self test: {e}"),
            }
            h.pty.hangup();
        }

        // 0c. Does console input reach the child? Ask the shell to create a
        //     file; that only happens if what we write is delivered.
        {
            let probe = r"C:\Windows\Temp\conpty-input.txt";
            let _ = std::fs::remove_file(probe);
            let mut h = Harness::new(&format!("\"{shell}\" /Q /K"), 80, 24)?;
            h.write(&format!("echo INPUT-OK> {probe}\r\n"))?;
            std::thread::sleep(Duration::from_secs(5));
            match std::fs::read_to_string(probe) {
                Ok(text) => println!("input probe: file says {:?}", text.trim()),
                Err(e) => println!("input probe: {e}"),
            }
            h.pty.hangup();
        }

        // 1. Which setup the pseudoconsole accepts? Each variant runs a
        //    one-shot command, so the answer does not depend on whether an
        //    interactive shell stays alive.
        let mut working: Vec<&str> = Vec::new();
        for (name, cfg) in [
            ("documented (private pipes, HPCON by value)", SpawnConfig::default()),
            (
                "HPCON as pointer",
                SpawnConfig {
                    hpc_as_pointer: true,
                    ..SpawnConfig::default()
                },
            ),
            (
                "inheritable pipes",
                SpawnConfig {
                    inheritable_pipes: true,
                    ..SpawnConfig::default()
                },
            ),
            (
                "inheritable pipes, HPCON as pointer",
                SpawnConfig {
                    inheritable_pipes: true,
                    hpc_as_pointer: true,
                    ..SpawnConfig::default()
                },
            ),
            (
                "inheritable pipes + bInheritHandles",
                SpawnConfig {
                    inheritable_pipes: true,
                    inherit_handles: true,
                    ..SpawnConfig::default()
                },
            ),
        ] {
            let line = format!("\"{shell}\" /c echo CONPTY-MARKER");
            let mut h = match Harness::new_with(&line, 80, 24, cfg) {
                Ok(h) => h,
                Err(e) => {
                    println!("variant {name}: spawn failed: {e}");
                    continue;
                }
            };
            match h.expect("CONPTY-MARKER", Duration::from_secs(8)) {
                Ok(()) => {
                    println!("variant {name}: WORKED");
                    working.push(name);
                }
                Err(_) => println!("variant {name}: no output"),
            }
            h.pty.hangup();
        }
        if working.is_empty() {
            return Err("no pseudoconsole setup produced any output".into());
        }
        println!("variants that worked: {}", working.join("; "));

        // 2. An interactive shell exercises input, the initial geometry and
        //    ResizePseudoConsole the way the terminal frontend will.
        let mut harness = Harness::new(&format!("\"{shell}\" /Q /K"), 80, 24)?;
        println!("spawned {shell} inside a pseudoconsole, pid {}", harness.pty.pid());

        harness.write("echo CONPTY-MARKER\r\n")?;
        harness.expect("CONPTY-MARKER", STARTUP)?;
        println!("output pipe and console input work");

        harness.console_width(80, COMMAND)?;
        println!("initial size reported as 80 columns");

        harness.pty.resize(100, 40).map_err(|e| format!("resize: {e}"))?;
        harness.console_width(100, COMMAND)?;
        println!("resize propagated to 100 columns");

        harness.write("exit\r\n")?;
        match harness.pty.wait(Some(Duration::from_secs(30))) {
            Ok(Some(0)) => println!("the shell exited cleanly"),
            Ok(Some(code)) => return Err(format!("the shell exited with status {code}")),
            Ok(None) => return Err("the shell did not exit within 30 seconds".into()),
            Err(e) => return Err(format!("wait: {e}")),
        }
        Ok(())
    }

    /// Names of the processes whose parent is this one: a working pseudoconsole
    /// has a conhost.exe among them.
    fn child_processes() -> String {
        type BOOL = i32;
        type HANDLE = isize;
        #[repr(C)]
        struct PROCESSENTRY32W {
            dw_size: u32,
            cnt_usage: u32,
            th32_process_id: u32,
            th32_default_heap_id: usize,
            th32_module_id: u32,
            cnt_threads: u32,
            th32_parent_process_id: u32,
            pc_pri_class_base: i32,
            dw_flags: u32,
            sz_exe_file: [u16; 260],
        }
        extern "system" {
            fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
            fn Process32FirstW(snapshot: HANDLE, entry: *mut PROCESSENTRY32W) -> BOOL;
            fn Process32NextW(snapshot: HANDLE, entry: *mut PROCESSENTRY32W) -> BOOL;
            fn CloseHandle(h: HANDLE) -> BOOL;
        }
        const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
        let me = std::process::id();
        let mut found = Vec::new();
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == -1 {
                return "<snapshot failed>".into();
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dw_size = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snapshot, &mut entry);
            while ok != 0 {
                if entry.th32_parent_process_id == me {
                    let end = entry
                        .sz_exe_file
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.sz_exe_file.len());
                    found.push(String::from_utf16_lossy(&entry.sz_exe_file[..end]));
                }
                ok = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        if found.is_empty() {
            "<none>".to_string()
        } else {
            found.join(", ")
        }
    }

    /// Where are we running? ConPTY needs a console host, and a session without
    /// an interactive window station is a common reason for a silent pty.
    fn report_environment() {
        type BOOL = i32;
        type HANDLE = isize;
        #[repr(C)]
        struct BasicLimitInformation {
            per_process_user_time_limit: i64,
            per_job_user_time_limit: i64,
            limit_flags: u32,
            minimum_working_set_size: usize,
            maximum_working_set_size: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }
        extern "system" {
            fn ProcessIdToSessionId(pid: u32, sid: *mut u32) -> BOOL;
            fn GetConsoleWindow() -> isize;
            fn GetStdHandle(which: u32) -> isize;
            fn IsProcessInJob(process: HANDLE, job: HANDLE, result: *mut BOOL) -> BOOL;
            fn QueryInformationJobObject(
                job: HANDLE,
                class: i32,
                info: *mut std::ffi::c_void,
                len: u32,
                ret: *mut u32,
            ) -> BOOL;
        }
        let mut sid: u32 = 0;
        let ok = unsafe { ProcessIdToSessionId(std::process::id(), &mut sid) };
        let window = unsafe { GetConsoleWindow() };
        let stdout = unsafe { GetStdHandle(-11i32 as u32) };
        let mut in_job: BOOL = 0;
        unsafe { IsProcessInJob(-1isize, 0, &mut in_job) };
        let mut ui: u32 = 0;
        let ui_ok = unsafe {
            QueryInformationJobObject(0, 4, &mut ui as *mut u32 as *mut std::ffi::c_void, 4, std::ptr::null_mut())
        };
        let mut basic: BasicLimitInformation = unsafe { std::mem::zeroed() };
        let basic_ok = unsafe {
            QueryInformationJobObject(
                0,
                2,
                &mut basic as *mut BasicLimitInformation as *mut std::ffi::c_void,
                std::mem::size_of::<BasicLimitInformation>() as u32,
                std::ptr::null_mut(),
            )
        };
        println!(
            "environment: session {} (known: {}), console window {:x}, stdout handle {:x}",
            sid,
            ok != 0,
            window as usize,
            stdout as usize
        );
        println!(
            "job object: in job {}, ui restrictions {} (0x{:x}, ui limits: handles={}, desktop={}), limit flags 0x{:x} (known {})",
            in_job,
            ui_ok,
            ui,
            ui & 0x10 != 0,
            ui & 0x40 != 0,
            basic.limit_flags,
            basic_ok
        );
    }

    struct Harness {
        pty: Pty,
        /// Stripped text received so far, so expectations can look back.
        seen: String,
    }

    impl Harness {
        fn new(command_line: &str, cols: u16, rows: u16) -> Result<Harness, String> {
            Harness::new_with(command_line, cols, rows, SpawnConfig::default())
        }

        fn new_with(
            command_line: &str,
            cols: u16,
            rows: u16,
            cfg: SpawnConfig,
        ) -> Result<Harness, String> {
            let pty = Pty::spawn_with(command_line, cols, rows, cfg)
                .map_err(|e| format!("spawn {command_line:?}: {e}"))?;
            Ok(Harness {
                pty,
                seen: String::new(),
            })
        }

        fn write(&mut self, s: &str) -> Result<(), String> {
            let bytes = s.as_bytes();
            let mut done = 0;
            while done < bytes.len() {
                let n = self
                    .pty
                    .write(&bytes[done..])
                    .map_err(|e| format!("write: {e}"))?;
                if n == 0 {
                    return Err("write: the pty accepted no bytes".into());
                }
                done += n;
            }
            Ok(())
        }

        /// Ask the console for its width and wait until it reports `cols`.
        fn console_width(&mut self, cols: u16, within: Duration) -> Result<(), String> {
            self.write("powershell -NoProfile -Command \"'W=' + [Console]::WindowWidth\"\r\n")?;
            self.expect(&format!("W={cols}"), within)
        }

        fn expect(&mut self, needle: &str, within: Duration) -> Result<(), String> {
            let deadline = Instant::now() + within;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match self.pty.read(&mut buf, Some(Duration::from_millis(200))) {
                    Ok(0) => return Err(format!("EOF while waiting for {needle:?}\n{}", self.tail())),
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        self.seen.push_str(&strip_ansi(&text));
                        if self.seen.contains(needle) {
                            return Ok(());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("read: {e}")),
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out after {:?} waiting for {needle:?}, child status {:?}\n{}",
                        within, self.pty.try_wait().ok().flatten(), self.tail()
                    ));
                }
            }
        }

        fn tail(&self) -> String {
            let start = self.seen.len().saturating_sub(800);
            format!("--- console output (tail) ---\n{}", &self.seen[start..])
        }
    }

    /// Drop the escape sequences the console host emits, keeping the text.
    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {}
                '\x1b' => match chars.next() {
                    // CSI: escape, parameters, one final byte in @..~
                    Some('[') => {
                        for c in chars.by_ref() {
                            if ('@'..='~').contains(&c) {
                                break;
                            }
                        }
                    }
                    // OSC: escape, string, terminated by BEL or ST
                    Some(']') => {
                        while let Some(c) = chars.next() {
                            if c == '\x07' {
                                break;
                            }
                            if c == '\x1b' {
                                if chars.peek() == Some(&'\\') {
                                    chars.next();
                                }
                                break;
                            }
                        }
                    }
                    // Any other escape takes exactly one more character.
                    _ => {}
                },
                _ => out.push(c),
            }
        }
        out
    }
}
