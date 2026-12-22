//! Processes: starting one apart from this one's console, whether one is
//! running, ending one, and what each is (its program, arguments, folder,
//! time and memory), read from the kernel without starting anything.

use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, FILETIME, GetLastError, INVALID_HANDLE_VALUE, UNICODE_STRING, WAIT_TIMEOUT,
};
use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS, GetProcessTimes, GetSystemTimes,
    OpenProcess, PEB, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ, RTL_USER_PROCESS_PARAMETERS,
    TerminateProcess, WaitForSingleObject,
};

/// The parts of Unix's `CommandExt` that mean something here.
pub trait CommandExt {
    /// The program's name for itself, which Windows' programs take from
    /// their own file: left as it is.
    fn arg0(&mut self, name: impl AsRef<std::ffi::OsStr>) -> &mut Command;
    /// In a group of its own, so a Ctrl-C typed here isn't the program's.
    fn process_group(&mut self, group: i32) -> &mut Command;
    /// The program run in this one's place: Windows replaces no process, so
    /// it is started and waited for, and this process ends as it did.
    /// Returns only when it can't be started.
    fn exec(&mut self) -> io::Error;
}

impl CommandExt for Command {
    fn arg0(&mut self, _name: impl AsRef<std::ffi::OsStr>) -> &mut Command {
        self
    }
    fn process_group(&mut self, _group: i32) -> &mut Command {
        self.creation_flags(CREATE_NEW_PROCESS_GROUP)
    }
    fn exec(&mut self) -> io::Error {
        match self.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(e) => e,
        }
    }
}

pub trait ExitStatusExt {
    /// The signal that ended it: Windows has none.
    fn signal(&self) -> Option<i32>;
}

impl ExitStatusExt for ExitStatus {
    fn signal(&self) -> Option<i32> {
        None
    }
}

/// Has a program outlive the terminal it is started from: with a console of
/// its own and no window, so the programs it starts share that one and no
/// window of theirs flashes up. This process's own input and output are
/// kept from what it starts from here on, unless given: a program is handed
/// every handle that may be, so one left running would hold a pipe this one
/// was started with open, and whoever reads it (`$(switchboard headless)`)
/// would wait for good.
pub fn detach(command: &mut Command) -> &mut Command {
    let own = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    for handle in own {
        // SAFETY: changes a flag of this process's own handle. std makes a
        // copy that may be handed on wherever a child is to share it.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
    command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
}

/// Has a program run with no console at all, this process's handles kept
/// from it as `detach` does.
pub fn without_console(command: &mut Command) -> &mut Command {
    detach(command).creation_flags(DETACHED_PROCESS)
}

/// Has what this process starts take Ctrl-C again: a program started in a
/// group of its own (`detach`) passes it over, and so would all it starts.
pub fn take_interrupts() {
    // SAFETY: with no handler, only clears the process's own flag.
    unsafe { SetConsoleCtrlHandler(None, 0) };
}

/// Whether interrupts end it too, and what to run then.
type OnEnd = (bool, fn(i32));
static ON_END: Mutex<Option<OnEnd>> = Mutex::new(None);

/// Runs on a thread Windows makes for it; the process is ended as it
/// returns, so for a terminal closing it waits instead, and the program has
/// the few seconds Windows gives to end by itself.
unsafe extern "system" fn ending(event: u32) -> i32 {
    let Some((interrupts, then)) = *ON_END.lock().unwrap_or_else(|e| e.into_inner()) else {
        return 0;
    };
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT if interrupts => {
            then(SIGINT);
            1
        }
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => {
            then(SIGHUP);
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        _ => 0,
    }
}

/// The numbers Unix has for these, which `then` is given.
const SIGHUP: i32 = 1;
const SIGINT: i32 = 2;

/// Runs `then` when the terminal closes, and with `interrupts` on Ctrl-C
/// too, given the number of the signal Unix would have sent. A later
/// call's `then` takes the place of one before.
pub fn on_end(interrupts: bool, then: fn(i32)) {
    let before = ON_END
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace((interrupts, then));
    if before.is_none() {
        // SAFETY: a handler that lives as long as the process.
        unsafe { SetConsoleCtrlHandler(Some(ending), 1) };
    }
}

/// Ends this process as `signal` would have, from `on_end`'s `then`.
pub fn end_as(signal: i32) {
    std::process::exit(128 + signal);
}

unsafe extern "system" fn passed_over(event: u32) -> i32 {
    i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
}

/// Leaves Ctrl-C to the program this one started and waits for.
pub fn ignore_interrupts() {
    // SAFETY: a handler that lives as long as the process; asking Windows
    // to ignore Ctrl-C itself would pass that on to what is started.
    unsafe { SetConsoleCtrlHandler(Some(passed_over), 1) };
}

/// Has a pipe closed by what reads it end this process quietly: here it is
/// an error like any other, and Rust's panic on it said nothing of.
pub fn end_with_the_pipe() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let said = info.payload().downcast_ref::<String>();
        if said.is_some_and(|s| s.starts_with("failed printing to std")) {
            std::process::exit(1);
        }
        before(info);
    }));
}

fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
    // SAFETY: gives a new handle, owned from here on, or null.
    unsafe {
        let handle = OpenProcess(access, 0, pid);
        (!handle.is_null()).then(|| OwnedHandle::from_raw_handle(handle))
    }
}

fn is_running(process: &OwnedHandle) -> bool {
    // SAFETY: asks of a handle held here, waiting for no time.
    unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

/// Whether a process is running. One that is there but may not be opened
/// (an elevated one, another user's) counts as running.
pub fn is_alive(pid: i64) -> bool {
    let Some(pid) = u32::try_from(pid).ok().filter(|p| *p > 0) else {
        return false;
    };
    match open(pid, PROCESS_SYNCHRONIZE) {
        // An ended process that some handle still names can be opened.
        Some(process) => is_running(&process),
        // SAFETY: reads this thread's last error.
        None => unsafe { GetLastError() == ERROR_ACCESS_DENIED },
    }
}

/// Ends a process. Windows has no way to ask a program with no window to
/// end, so this is how both of Unix's are done here. Whether it was ended.
pub fn terminate(pid: i64) -> bool {
    kill(pid)
}

/// Ends a process at once.
pub fn kill(pid: i64) -> bool {
    let Some(pid) = u32::try_from(pid).ok().filter(|p| *p > 0) else {
        return false;
    };
    open(pid, PROCESS_TERMINATE)
        // SAFETY: ends the process a handle held here names.
        .is_some_and(|p| unsafe { TerminateProcess(p.as_raw_handle(), 1) } != 0)
}

/// Ends a process started in a group of its own and everything it started.
pub fn terminate_group(pid: i64) -> bool {
    kill_group(pid)
}

/// Ends a process and everything it started, at once.
pub fn kill_group(pid: i64) -> bool {
    let Some(root) = u32::try_from(pid).ok().filter(|p| *p > 0) else {
        return false;
    };
    let below = descendants(&list(), root);
    let ended = kill(pid);
    for pid in below {
        kill(pid.into());
    }
    ended
}

/// A process as the kernel lists it: its id, the one that started it, and
/// its program's name, without the `.exe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

/// Every process.
pub fn list() -> Vec<Listed> {
    let mut found = Vec::new();
    // SAFETY: the snapshot is owned here, and each call fills the entry it
    // is given, whose size is set first.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return found;
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry) != 0;
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            found.push(Listed {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name: without_exe(&String::from_utf16_lossy(&entry.szExeFile[..len])),
            });
            more = Process32NextW(snapshot.as_raw_handle(), &mut entry) != 0;
        }
    }
    found
}

/// A program's name as it is typed: `claude`, not `claude.exe`.
fn without_exe(name: &str) -> String {
    match name.len().checked_sub(4) {
        Some(at) if name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(".exe") => {
            name[..at].to_string()
        }
        _ => name.to_string(),
    }
}

/// The processes `root` started, and theirs, the nearest first. One whose
/// parent has ended keeps its id, which another process may have since, so
/// a child must have started after its parent.
pub fn descendants(all: &[Listed], root: u32) -> Vec<u32> {
    let mut found: Vec<u32> = Vec::new();
    let mut from = vec![root];
    while !from.is_empty() {
        let next: Vec<u32> = all
            .iter()
            .filter(|p| p.pid != 0 && p.pid != root && from.contains(&p.parent))
            .filter(|p| !found.contains(&p.pid))
            .filter(|p| match (started_at(p.parent), started_at(p.pid)) {
                (Some(parent), Some(child)) => child >= parent,
                _ => true,
            })
            .map(|p| p.pid)
            .collect();
        found.extend(&next);
        from = next;
    }
    found
}

/// Whether a process's program has windows rather than a terminal: it was
/// linked so, which is how a shell too knows not to wait for one.
pub fn is_windowed(pid: u32) -> bool {
    /// `ProcessImageInformation`, and where in it the subsystem is.
    const IMAGE: i32 = 37;
    const SUBSYSTEM: usize = 8;
    const WINDOWS_GUI: u32 = 2;
    let Some(process) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else {
        return false;
    };
    // `SECTION_IMAGE_INFORMATION`, 64 bytes on a 64-bit Windows.
    let mut info = [0u32; 16];
    // SAFETY: fills the buffer given, whose size is passed.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            IMAGE,
            info.as_mut_ptr().cast(),
            size_of_val(&info) as u32,
            std::ptr::null_mut(),
        )
    };
    status == 0 && info[SUBSYSTEM] == WINDOWS_GUI
}

fn time_of(t: FILETIME) -> u64 {
    u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
}

/// When a process started, and the time it has used since (user and system
/// together), in nanoseconds.
fn times(pid: u32) -> Option<(SystemTime, u64)> {
    /// From 1601, where Windows counts from, to 1970, in 100 ns.
    const TO_1970: u64 = 116_444_736_000_000_000;
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    // SAFETY: fills the four times given.
    let [created, _, kernel, user] = unsafe {
        let mut t: [FILETIME; 4] = std::mem::zeroed();
        let [a, b, c, d] = &mut t;
        if GetProcessTimes(process.as_raw_handle(), a, b, c, d) == 0 {
            return None;
        }
        t
    };
    let since = time_of(created).checked_sub(TO_1970)?;
    let started = UNIX_EPOCH + Duration::from_nanos(since.saturating_mul(100));
    let used = (time_of(kernel) + time_of(user)).saturating_mul(100);
    Some((started, used))
}

pub fn started_at(pid: u32) -> Option<SystemTime> {
    times(pid).map(|(started, _)| started)
}

/// The time a process has used, in nanoseconds, and the memory it holds, in
/// bytes; `None` for one that may not be asked.
pub fn usage(pid: u32) -> Option<(u64, u64)> {
    let (_, used) = times(pid)?;
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    // SAFETY: fills the struct given, whose size is passed.
    let memory = unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(process.as_raw_handle(), &mut m, size) == 0 {
            return None;
        }
        m.WorkingSetSize as u64
    };
    Some((used, memory))
}

/// The computer's own: the time its processors were busy and the time that
/// passed on them, in 100 ns, and the memory in use and in all, in bytes.
pub struct System {
    pub busy: u64,
    pub total: u64,
    pub memory_used: u64,
    pub memory_total: u64,
}

pub fn system() -> Option<System> {
    // SAFETY: each call fills the structs given, the second's size set first.
    unsafe {
        let mut t: [FILETIME; 3] = std::mem::zeroed();
        let [idle, kernel, user] = &mut t;
        let mut memory: MEMORYSTATUSEX = std::mem::zeroed();
        memory.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GetSystemTimes(idle, kernel, user) == 0 || GlobalMemoryStatusEx(&mut memory) == 0 {
            return None;
        }
        // The kernel's time holds the idle time.
        let total = time_of(t[1]) + time_of(t[2]);
        Some(System {
            busy: total.saturating_sub(time_of(t[0])),
            total,
            memory_used: memory.ullTotalPhys.saturating_sub(memory.ullAvailPhys),
            memory_total: memory.ullTotalPhys,
        })
    }
}

/// Reads a value of plain numbers out of another process's memory.
///
/// # Safety
/// `T` must be a type any bytes make a valid value of.
unsafe fn read_at<T>(process: &OwnedHandle, at: *const T) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let mut read = 0;
    // SAFETY: writes at most `T`'s size into `value`, which is read only
    // when all of it was written.
    unsafe {
        let ok = ReadProcessMemory(
            process.as_raw_handle(),
            at.cast(),
            value.as_mut_ptr().cast(),
            size_of::<T>(),
            &mut read,
        );
        (ok != 0 && read == size_of::<T>()).then(|| value.assume_init())
    }
}

/// A string out of another process's memory.
fn read_text(process: &OwnedHandle, text: &UNICODE_STRING) -> Option<Vec<u16>> {
    let mut units = vec![0u16; usize::from(text.Length) / 2];
    let mut read = 0;
    // SAFETY: writes at most the buffer's size into it.
    let ok = unsafe {
        ReadProcessMemory(
            process.as_raw_handle(),
            text.Buffer.cast::<c_void>(),
            units.as_mut_ptr().cast(),
            units.len() * 2,
            &mut read,
        )
    };
    (ok != 0 && read == units.len() * 2).then_some(units)
}

/// `RTL_USER_PROCESS_PARAMETERS` as far as the current directory, which the
/// bindings leave among its reserved fields: 16 bytes of flags, the console
/// and the three standard handles, then the directory.
#[repr(C)]
struct ParametersStart {
    flags: [u32; 4],
    console: [*mut c_void; 5],
    directory: UNICODE_STRING,
}

/// A process's parameters: where they are in its memory, with a handle that
/// may read it.
fn parameters(pid: u32) -> Option<(OwnedHandle, *const RTL_USER_PROCESS_PARAMETERS)> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ)?;
    // SAFETY: fills the struct given, whose size is passed; each address
    // read is one the process itself gave.
    unsafe {
        let mut basic: PROCESS_BASIC_INFORMATION = std::mem::zeroed();
        let mut len = 0;
        let status = NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut basic).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            &mut len,
        );
        if status != 0 || basic.PebBaseAddress.is_null() {
            return None;
        }
        let peb: PEB = read_at(&process, basic.PebBaseAddress)?;
        (!peb.ProcessParameters.is_null()).then_some((process, peb.ProcessParameters.cast_const()))
    }
}

/// A process's working directory.
pub fn cwd(pid: u32) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let (process, at) = parameters(pid)?;
    // SAFETY: a struct of numbers and pointers, read as they are.
    let start: ParametersStart = unsafe { read_at(&process, at.cast()) }?;
    let mut text = read_text(&process, &start.directory)?;
    // Windows ends it with a backslash, which only a drive's root keeps.
    if text.len() > 3 && text.last() == Some(&u16::from(b'\\')) {
        text.pop();
    }
    (!text.is_empty()).then(|| std::ffi::OsString::from_wide(&text).into())
}

/// A process's arguments, its program first.
pub fn args(pid: u32) -> Option<Vec<String>> {
    let (process, at) = parameters(pid)?;
    // SAFETY: as above.
    let params: RTL_USER_PROCESS_PARAMETERS = unsafe { read_at(&process, at) }?;
    let line = read_text(&process, &params.CommandLine)?;
    Some(split(&String::from_utf16_lossy(&line)))
}

/// A command line split as Microsoft's C runtime splits it: blanks part the
/// arguments but inside quotes, and a backslash is itself but before a
/// quote. The program's own name takes no backslashes as anything more.
pub fn split(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = line.trim_start().chars().peekable();
    let mut program = String::new();
    let mut quoted = false;
    for c in chars.by_ref() {
        match c {
            '"' => quoted = !quoted,
            ' ' | '\t' if !quoted => break,
            c => program.push(c),
        }
    }
    if program.is_empty() {
        return args;
    }
    args.push(program);
    loop {
        while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
        if chars.peek().is_none() {
            return args;
        }
        let mut arg = String::new();
        let mut quoted = false;
        while let Some(&c) = chars.peek() {
            match c {
                ' ' | '\t' if !quoted => break,
                '\\' => {
                    let mut n = 0;
                    while chars.next_if_eq(&'\\').is_some() {
                        n += 1;
                    }
                    if chars.peek() == Some(&'"') {
                        arg.extend(std::iter::repeat_n('\\', n / 2));
                        if n % 2 == 1 {
                            chars.next();
                            arg.push('"');
                        }
                    } else {
                        arg.extend(std::iter::repeat_n('\\', n));
                    }
                }
                '"' => {
                    chars.next();
                    // Two inside quotes are one of them.
                    if quoted && chars.next_if_eq(&'"').is_some() {
                        arg.push('"');
                    } else {
                        quoted = !quoted;
                    }
                }
                c => {
                    chars.next();
                    arg.push(c);
                }
            }
        }
        args.push(arg);
    }
}

/// The process that started this one.
pub fn parent() -> Option<u32> {
    let me = std::process::id();
    list().into_iter().find(|p| p.pid == me).map(|p| p.parent)
}
