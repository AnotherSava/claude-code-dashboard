//! What another process of this user says about itself: when it was created,
//! its command line, and the few variables of its environment that tie it to a
//! Claude Code session.
//!
//! Every process a session's Bash tool starts inherits the session's
//! environment, a detached one included, so `CLAUDE_PID` and
//! `CLAUDE_CODE_SESSION_ID` name the agent that started it. Measured
//! 2026-11-29 on Windows (BlueStacks' adb server, a WOW64 process whose
//! spawner had exited, and this dashboard after a deploy) and on macOS (a
//! `nohup` double-forked process, and the deployed dashboard). Windows reads it
//! from the process's PEB, macOS from the `KERN_PROCARGS2` sysctl, both open to
//! a process of the same user with no elevation.
//!
//! **Only the variables [`pick`] names are kept.** The block also holds
//! `CLAUDE_CODE_MESSAGING_TOKEN`, the session's inbox credential, so nothing
//! here returns, logs or stores the block itself; the test
//! `pick_keeps_only_the_attribution_variables` pins that.

/// What a readable process reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcFacts {
    /// When the process was created, in a unit fixed per platform (100 ns
    /// ticks on Windows, microseconds on macOS). Compared only with values
    /// from [`created_at`] on the same machine.
    pub created: u64,
    pub cmdline: String,
    pub vars: SessionVars,
}

/// The environment variables that tie a process to a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionVars {
    /// `CLAUDE_PID`: the agent process that started it.
    pub claude_pid: Option<u32>,
    /// `CLAUDE_CODE_SESSION_ID`: that agent's session when it started it.
    pub session_id: Option<String>,
    /// `AGTERM_SESSION_ID`: the agterm session it was started in, which is
    /// where its line is shown.
    pub agterm_session: Option<String>,
}

/// The attribution variables from an environment's `NAME=value` entries, and
/// nothing else.
pub fn pick<'a>(entries: impl Iterator<Item = &'a str>) -> SessionVars {
    let mut vars = SessionVars::default();
    for entry in entries {
        let Some((name, value)) = entry.split_once('=') else { continue };
        let value = value.trim();
        match name {
            "CLAUDE_PID" => vars.claude_pid = value.parse().ok(),
            "CLAUDE_CODE_SESSION_ID" if !value.is_empty() => vars.session_id = Some(value.to_string()),
            "AGTERM_SESSION_ID" if !value.is_empty() => vars.agterm_session = Some(value.to_string()),
            _ => {}
        }
    }
    vars
}

#[cfg(windows)]
pub use windows_impl::{created_at, read};

#[cfg(target_os = "macos")]
pub use macos_impl::{created_at, read};

/// No reader on this platform: every process reads as unreadable.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn read(_pid: u32) -> Result<ProcFacts, String> {
    Err("this platform has no process environment reader".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn created_at(_pid: u32) -> Option<u64> {
    None
}

#[cfg(windows)]
mod windows_impl {
    use super::{pick, ProcFacts};

    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_VM_READ: u32 = 0x0010;
    /// `ProcessBasicInformation` and `ProcessWow64Information`.
    const BASIC_INFORMATION: u32 = 0;
    const WOW64_INFORMATION: u32 = 26;
    /// An environment larger than this is not read.
    const ENV_CAP: usize = 1 << 20;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn CloseHandle(handle: isize) -> i32;
        fn GetProcessTimes(process: isize, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
        fn IsWow64Process(process: isize, wow64: *mut i32) -> i32;
        fn ReadProcessMemory(process: isize, base: usize, buffer: *mut u8, size: usize, read: *mut usize) -> i32;
        fn GetLastError() -> u32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(process: isize, class: u32, info: *mut u8, len: u32, ret: *mut u32) -> i32;
    }

    /// A process handle closed when dropped.
    struct Handle(isize);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle came from a successful OpenProcess.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn open(pid: u32, access: u32) -> Result<Handle, String> {
        // SAFETY: a plain Win32 call; a zero handle is the failure value.
        let h = unsafe { OpenProcess(access, 0, pid) };
        if h == 0 {
            return Err(format!("OpenProcess refused (error {})", unsafe { GetLastError() }));
        }
        Ok(Handle(h))
    }

    fn times(h: &Handle) -> Option<u64> {
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: four valid out-pointers on an open handle.
        (unsafe { GetProcessTimes(h.0, &mut creation, &mut exit, &mut kernel, &mut user) } != 0).then_some(creation)
    }

    /// A process's creation time as a `FILETIME` count, or `None` where it
    /// cannot be opened (gone, or protected).
    pub fn created_at(pid: u32) -> Option<u64> {
        times(&open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?)
    }

    fn read_mem(h: &Handle, addr: usize, len: usize) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; len];
        let mut got = 0usize;
        // SAFETY: `buf` holds `len` writable bytes.
        if unsafe { ReadProcessMemory(h.0, addr, buf.as_mut_ptr(), len, &mut got) } == 0 {
            return Err(format!("ReadProcessMemory at {addr:#x} failed (error {})", unsafe { GetLastError() }));
        }
        buf.truncate(got);
        Ok(buf)
    }

    fn word(h: &Handle, addr: usize, size: usize) -> Result<usize, String> {
        let b = read_mem(h, addr, size)?;
        if b.len() < size {
            return Err(format!("short read at {addr:#x}"));
        }
        let mut v = [0u8; 8];
        v[..size].copy_from_slice(&b[..size]);
        Ok(u64::from_le_bytes(v) as usize)
    }

    fn utf16(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16_lossy(&units)
    }

    /// The offsets into `RTL_USER_PROCESS_PARAMETERS` and the pointer size,
    /// for a 64-bit process and for a 32-bit one under WOW64.
    struct Layout {
        ptr: usize,
        params_in_peb: usize,
        cmdline: usize,
        environment: usize,
        environment_size: usize,
    }

    const NATIVE: Layout = Layout { ptr: 8, params_in_peb: 0x20, cmdline: 0x70, environment: 0x80, environment_size: 0x3F0 };
    const WOW64: Layout = Layout { ptr: 4, params_in_peb: 0x10, cmdline: 0x40, environment: 0x48, environment_size: 0x290 };

    pub fn read(pid: u32) -> Result<ProcFacts, String> {
        let h = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let created = times(&h).ok_or("GetProcessTimes failed")?;
        let mut wow = 0i32;
        // SAFETY: a valid out-pointer on an open handle.
        unsafe { IsWow64Process(h.0, &mut wow) };
        let (layout, peb) = if wow != 0 {
            let mut peb32 = 0u64;
            // SAFETY: the class answers a pointer-sized value; 8 bytes are room for it.
            let status = unsafe { NtQueryInformationProcess(h.0, WOW64_INFORMATION, (&mut peb32 as *mut u64).cast(), 8, std::ptr::null_mut()) };
            if status != 0 {
                return Err(format!("NtQueryInformationProcess(Wow64) failed ({status:#x})"));
            }
            (WOW64, peb32 as usize)
        } else {
            // PROCESS_BASIC_INFORMATION: six pointer-sized fields, the PEB second.
            let mut pbi = [0u64; 6];
            // SAFETY: `pbi` is 48 bytes, the size of the structure on 64-bit Windows.
            let status = unsafe { NtQueryInformationProcess(h.0, BASIC_INFORMATION, pbi.as_mut_ptr().cast(), 48, std::ptr::null_mut()) };
            if status != 0 {
                return Err(format!("NtQueryInformationProcess(Basic) failed ({status:#x})"));
            }
            (NATIVE, pbi[1] as usize)
        };
        if peb == 0 {
            return Err("no PEB".into());
        }
        let params = word(&h, peb + layout.params_in_peb, layout.ptr)?;
        // UNICODE_STRING: a u16 length, then the buffer pointer aligned to the pointer size.
        let cmd_len = word(&h, params + layout.cmdline, 2)?;
        let cmd_ptr = word(&h, params + layout.cmdline + layout.ptr, layout.ptr)?;
        let cmdline = utf16(&read_mem(&h, cmd_ptr, cmd_len)?);
        let env_ptr = word(&h, params + layout.environment, layout.ptr)?;
        let env_size = word(&h, params + layout.environment_size, layout.ptr)?;
        if env_size == 0 || env_size > ENV_CAP {
            return Err(format!("environment size {env_size} out of range"));
        }
        let env = utf16(&read_mem(&h, env_ptr, env_size)?);
        Ok(ProcFacts { created, cmdline, vars: pick(env.split('\0')) })
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::{pick, ProcFacts};

    const CTL_KERN: i32 = 1;
    const KERN_ARGMAX: i32 = 8;
    const KERN_PROCARGS2: i32 = 49;
    const PROC_PIDTBSDINFO: i32 = 3;
    /// `sizeof(struct proc_bsdinfo)`; `pbi_start_tvsec` and `pbi_start_tvusec`
    /// are its last two `u64`s.
    const BSDINFO_SIZE: usize = 136;

    extern "C" {
        fn sysctl(name: *mut i32, namelen: u32, oldp: *mut u8, oldlenp: *mut usize, newp: *mut u8, newlen: usize) -> i32;
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut u8, size: i32) -> i32;
    }

    /// The process's start time in microseconds since the epoch.
    pub fn created_at(pid: u32) -> Option<u64> {
        let mut buf = [0u8; BSDINFO_SIZE];
        // SAFETY: `buf` holds the structure's full size.
        let got = unsafe { proc_pidinfo(pid as i32, PROC_PIDTBSDINFO, 0, buf.as_mut_ptr(), BSDINFO_SIZE as i32) };
        if got as usize != BSDINFO_SIZE {
            return None;
        }
        let sec = u64::from_ne_bytes(buf[120..128].try_into().ok()?);
        let usec = u64::from_ne_bytes(buf[128..136].try_into().ok()?);
        Some(sec * 1_000_000 + usec)
    }

    fn argmax() -> usize {
        let mut mib = [CTL_KERN, KERN_ARGMAX];
        let mut value: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        // SAFETY: an int-sized out buffer for an int-valued name.
        let ok = unsafe { sysctl(mib.as_mut_ptr(), 2, (&mut value as *mut i32).cast(), &mut len, std::ptr::null_mut(), 0) } == 0;
        if ok && value > 0 { value as usize } else { 1 << 20 }
    }

    pub fn read(pid: u32) -> Result<ProcFacts, String> {
        let created = created_at(pid).ok_or("proc_pidinfo refused")?;
        let mut mib = [CTL_KERN, KERN_PROCARGS2, pid as i32];
        let mut buf = vec![0u8; argmax()];
        let mut len = buf.len();
        // SAFETY: `buf` holds `len` writable bytes.
        if unsafe { sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr(), &mut len, std::ptr::null_mut(), 0) } != 0 {
            return Err(format!("sysctl(KERN_PROCARGS2) refused: {}", std::io::Error::last_os_error()));
        }
        buf.truncate(len);
        let (cmdline, env) = super::split_procargs(&buf).ok_or("unparseable KERN_PROCARGS2")?;
        Ok(ProcFacts { created, cmdline, vars: pick(env.iter().map(String::as_str)) })
    }
}

/// `KERN_PROCARGS2`'s layout: a native `int` argc, the executable path, NUL
/// padding, `argc` NUL-terminated arguments, then the environment's
/// NUL-terminated entries up to an empty one. Answers the arguments joined by
/// spaces and the environment entries.
#[cfg(any(target_os = "macos", test))]
fn split_procargs(buf: &[u8]) -> Option<(String, Vec<String>)> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let mut rest = &buf[4..];
    // The executable path, then the NULs padding it.
    let path_end = rest.iter().position(|&b| b == 0)?;
    rest = &rest[path_end..];
    let start = rest.iter().position(|&b| b != 0)?;
    rest = &rest[start..];
    let mut fields = rest.split(|&b| b == 0);
    let args: Vec<String> = fields.by_ref().take(argc).map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    let env: Vec<String> = fields.take_while(|f| !f.is_empty()).map(|f| String::from_utf8_lossy(f).into_owned()).collect();
    Some((args.join(" "), env))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_keeps_only_the_attribution_variables() {
        let env = ["PATH=/bin", "CLAUDE_PID=51504", "CLAUDE_CODE_SESSION_ID=abc", "CLAUDE_CODE_MESSAGING_TOKEN=secret", "AGTERM_SESSION_ID=s1", "CLAUDECODE=1"];
        let vars = pick(env.iter().copied());
        assert_eq!(vars, SessionVars { claude_pid: Some(51504), session_id: Some("abc".into()), agterm_session: Some("s1".into()) });
        assert!(!format!("{vars:?}").contains("secret"), "the messaging token must never be carried");
    }

    #[test]
    fn a_malformed_pid_is_no_pid() {
        assert_eq!(pick(["CLAUDE_PID=notanumber"].into_iter()).claude_pid, None);
    }

    #[test]
    fn procargs_split_into_arguments_and_environment() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/bin/python3\0\0\0python3\0-c\0CLAUDE_PID=7\0HOME=/x\0\0junk");
        let (cmd, env) = split_procargs(&buf).unwrap();
        assert_eq!(cmd, "python3 -c");
        assert_eq!(env, ["CLAUDE_PID=7", "HOME=/x"]);
    }

    /// The live read against this test process: it was started by cargo, so
    /// it is readable, and its creation time agrees with `created_at`.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn this_process_reads_back() {
        let facts = read(std::process::id()).expect("readable");
        assert_eq!(Some(facts.created), created_at(std::process::id()));
        assert!(!facts.cmdline.is_empty());
    }
}
