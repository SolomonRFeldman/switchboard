//! Windows: its own calls, and PowerShell for the two things only its .NET
//! gives (a notification, the clipboard's picture).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Result, anyhow, bail};
use windows_sys::Win32::Foundation::{CloseHandle, GlobalFree, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredEnumerateW, CredFree, CredReadW, CredWriteW,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::Power::{
    PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use super::Presence;

pub const NAME: &str = "Windows";
pub const REVEAL_LABEL: &str = "Show in File Explorer";
pub const VIEWER_LABEL: &str = "Open in the viewer";
/// rustup is in `~/.cargo/bin` here, or where scoop keeps it, which is on
/// the PATH.
pub const RUSTUP_DIRS: [&str; 0] = [];
pub const TAILSCALE_PATHS: [&str; 1] = [r"C:\Program Files\Tailscale\tailscale.exe"];
pub const CLAUDE_MANAGED_SETTINGS: &str = r"C:\Program Files\ClaudeCode\managed-settings.json";
pub const CHROME_AGENT_SYSTEM: &str = "Windows NT 10.0; Win64; x64";

/// Text as Windows takes it, ended by a zero.
fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

// ── Secrets: the Credential Manager ─────────────────────────────────────────

/// What a secret is called in the Credential Manager: its service, then its
/// account.
fn credential(service: &str, account: &str) -> String {
    format!("{service}/{account}")
}

/// The text a credential holds.
///
/// # Safety
/// `found` is one Windows gave and hasn't been freed.
unsafe fn text_of(found: *const CREDENTIALW) -> Option<String> {
    // SAFETY: the blob is as long as it says.
    let bytes = unsafe {
        let c = &*found;
        if c.CredentialBlob.is_null() {
            return None;
        }
        std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
    };
    String::from_utf8(bytes.to_vec()).ok()
}

/// A secret stored for `service`, under `account` when one is named; else
/// `~/.config/switchboard/secrets.json`'s, for one kept there by hand.
pub fn secret(service: &str, account: Option<&str>) -> Option<String> {
    let kept = match account {
        Some(account) => {
            let name = wide(credential(service, account));
            let mut found = std::ptr::null_mut();
            // SAFETY: reads the name; what it gives is freed here once read.
            unsafe {
                if CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 {
                    None
                } else {
                    let text = text_of(found);
                    CredFree(found.cast());
                    text
                }
            }
        }
        None => {
            let filter = wide(credential(service, "*"));
            let (mut n, mut list) = (0, std::ptr::null_mut());
            // SAFETY: as above; the list holds as many as it says.
            unsafe {
                if CredEnumerateW(filter.as_ptr(), 0, &mut n, &mut list) == 0 {
                    None
                } else {
                    let text = std::slice::from_raw_parts(list, n as usize)
                        .iter()
                        .find_map(|c| text_of(*c));
                    CredFree(list.cast());
                    text
                }
            }
        }
    };
    kept.or_else(|| {
        crate::util::read_json(super::secrets_file())?
            .get(service)?
            .as_str()
            .map(String::from)
    })
}

pub fn set_secret(service: &str, account: &str, value: &str) -> Result<String> {
    if value.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
        bail!("it is longer than the Credential Manager keeps");
    }
    let (mut name, mut user) = (wide(credential(service, account)), wide(account));
    let mut blob = value.as_bytes().to_vec();
    // SAFETY: a struct of numbers and pointers, those set below outliving
    // the call, which copies what they point at.
    let ok = unsafe {
        let mut c: CREDENTIALW = std::mem::zeroed();
        c.Type = CRED_TYPE_GENERIC;
        c.TargetName = name.as_mut_ptr();
        c.UserName = user.as_mut_ptr();
        c.CredentialBlob = blob.as_mut_ptr();
        c.CredentialBlobSize = blob.len() as u32;
        c.Persist = CRED_PERSIST_LOCAL_MACHINE;
        CredWriteW(&c, 0)
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok("the Credential Manager".into())
}

// ── The clipboard ───────────────────────────────────────────────────────────

/// The clipboard held open, closed as it is dropped.
struct Clipboard;

impl Clipboard {
    /// Another program may hold it for a moment, so it is tried a few times.
    fn open() -> Result<Clipboard> {
        for _ in 0..10 {
            // SAFETY: opens the clipboard for this thread, no window owning it.
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Ok(Clipboard);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        bail!("another program holds the clipboard")
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // SAFETY: closes what `open` opened.
        unsafe { CloseClipboard() };
    }
}

pub fn copy(text: &str) -> Result<()> {
    let units = wide(text);
    let _clipboard = Clipboard::open()?;
    // SAFETY: the memory is as long as what is copied into it, and is the
    // clipboard's once it takes it, else freed here.
    unsafe {
        EmptyClipboard();
        let memory = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2);
        if memory.is_null() {
            bail!("no memory for the clipboard");
        }
        let at = GlobalLock(memory).cast::<u16>();
        if at.is_null() {
            GlobalFree(memory);
            bail!("no memory for the clipboard");
        }
        std::ptr::copy_nonoverlapping(units.as_ptr(), at, units.len());
        GlobalUnlock(memory);
        if SetClipboardData(CF_UNICODETEXT.into(), memory).is_null() {
            let e = std::io::Error::last_os_error();
            GlobalFree(memory);
            return Err(e.into());
        }
    }
    Ok(())
}

pub fn paste() -> Option<String> {
    let _clipboard = Clipboard::open().ok()?;
    // SAFETY: the clipboard's own memory, held while it is open, its text
    // ended by a zero.
    unsafe {
        let memory = GetClipboardData(CF_UNICODETEXT.into());
        if memory.is_null() {
            return None;
        }
        let at = GlobalLock(memory).cast::<u16>().cast_const();
        if at.is_null() {
            return None;
        }
        let len = (0..).take_while(|n| *at.add(*n) != 0).count();
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(at, len));
        GlobalUnlock(memory);
        Some(text.replace("\r\n", "\n"))
    }
}

/// PowerShell running `script`, with what it is about in its environment
/// rather than in the script, and no window.
fn powershell(script: &str, vars: &[(&str, &OsStr)]) -> Command {
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
        .envs(vars.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    command
}

pub fn paste_image(file: &Path) -> bool {
    let script = "Add-Type -AssemblyName System.Windows.Forms; \
        $i = [Windows.Forms.Clipboard]::GetImage(); \
        if ($i -eq $null) { exit 1 }; \
        $i.Save($env:SB_FILE, [Drawing.Imaging.ImageFormat]::Png)";
    powershell(script, &[("SB_FILE", file.as_os_str())])
        .status()
        .is_ok_and(|s| s.success())
        && file.is_file()
}

/// A notification under PowerShell's own name, the one app every Windows
/// has that may show them without being installed.
pub fn notify(title: &str, text: &str) {
    let script = "[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; \
        $x = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
        $t = $x.GetElementsByTagName('text'); \
        [void]$t.Item(0).AppendChild($x.CreateTextNode($env:SB_TITLE)); \
        [void]$t.Item(1).AppendChild($x.CreateTextNode($env:SB_TEXT)); \
        $id = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe'; \
        [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($id).Show([Windows.UI.Notifications.ToastNotification]::new($x))";
    let vars = [
        ("SB_TITLE", OsStr::new(title)),
        ("SB_TEXT", OsStr::new(text)),
    ];
    let _ = powershell(script, &vars).status();
}

// ── Whether you're here ─────────────────────────────────────────────────────

pub fn presence() -> Presence {
    // SAFETY: fills the struct given, whose size is set first.
    let idle_ms = unsafe {
        let mut last = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        (GetLastInputInfo(&mut last) != 0)
            // Both count from the start and wrap together.
            .then(|| f64::from(GetTickCount().wrapping_sub(last.dwTime)))
    };
    Presence {
        idle_ms,
        locked: locked(),
    }
}

/// Whether this session's screen is locked.
fn locked() -> Option<bool> {
    /// `WTS_SESSIONSTATE_LOCK` and `_UNLOCK`.
    const LOCKED: i32 = 0;
    const UNLOCKED: i32 = 1;
    // SAFETY: what it gives is a `WTSINFOEXW`, freed here once read.
    unsafe {
        let (mut at, mut len) = (std::ptr::null_mut(), 0);
        let ok = WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut at,
            &mut len,
        );
        if ok == 0 || at.is_null() {
            return None;
        }
        let flags = (len as usize >= size_of::<WTSINFOEXW>()).then(|| {
            let info = at.cast::<WTSINFOEXW>().read_unaligned();
            info.Data.WTSInfoExLevel1.SessionFlags
        });
        WTSFreeMemory(at.cast());
        match flags? {
            LOCKED => Some(true),
            UNLOCKED => Some(false),
            _ => None,
        }
    }
}

/// A request that the computer stay awake, let go of as it is closed.
pub struct KeepAwake(HANDLE);

// SAFETY: a handle to a kernel object, which any thread may close.
unsafe impl Send for KeepAwake {}
// SAFETY: as above; nothing is done through a shared reference.
unsafe impl Sync for KeepAwake {}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: closes the request made, which ends it.
        unsafe { CloseHandle(self.0) };
    }
}

pub fn keep_awake(why: &str) -> Option<KeepAwake> {
    let mut why = wide(why);
    let context = REASON_CONTEXT {
        Version: POWER_REQUEST_CONTEXT_VERSION,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 {
            SimpleReasonString: why.as_mut_ptr(),
        },
    };
    // SAFETY: reads the context, copying its words; the handle is owned by
    // what is given back.
    unsafe {
        let request = PowerCreateRequest(&context);
        if request.is_null() || request == INVALID_HANDLE_VALUE {
            return None;
        }
        let held = KeepAwake(request);
        (PowerSetRequest(request, PowerRequestSystemRequired) != 0).then_some(held)
    }
}

// ── Files and links ─────────────────────────────────────────────────────────

pub fn chrome_local_state() -> Option<PathBuf> {
    let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    [r"Google\Chrome", "Chromium"]
        .into_iter()
        .map(|app| local.join(app).join(r"User Data\Local State"))
        .find(|f| f.is_file())
}

pub fn front_app() -> Option<String> {
    None
}

pub fn open(target: &str) -> Result<()> {
    let (verb, target) = (wide("open"), wide(target));
    // SAFETY: reads the strings given; more than 32 is success.
    let r = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if r as isize <= 32 {
        return Err(anyhow!("Windows has nothing to open it with"));
    }
    Ok(())
}

pub fn reveal(file: &Path) -> Result<()> {
    // Explorer reads its own command line, quotes and all, and says nothing
    // by how it exits.
    let file = file.to_string_lossy().replace('/', "\\");
    Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{file}\""))
        .spawn()?;
    Ok(())
}

pub fn preview(file: &Path) -> Result<()> {
    open(&file.to_string_lossy())
}

pub fn video_frame(_video: &Path, _out: &Path, _size: u32) -> bool {
    false
}

pub fn clone_tree(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Windows' own disks can't copy a folder without copying its files",
    ))
}

pub fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .unwrap_or_default()
        .to_lowercase()
}

// ── What only a Mac has ─────────────────────────────────────────────────────

pub fn option_as_alt(_app: super::TerminalApp) -> Option<(bool, String)> {
    None
}

pub fn set_option_as_alt(_app: super::TerminalApp) -> Result<()> {
    bail!("only a Mac's terminals have an Option key")
}

const NO_SANDBOX: &str = "Windows has no sandbox Switchboard can run it in; macOS does";

pub fn sandbox_ready() -> Result<(), String> {
    Err(NO_SANDBOX.into())
}

pub fn sandboxed(_profile: &Path, _program: &Path) -> Result<Vec<String>, String> {
    Err(NO_SANDBOX.into())
}

pub fn user_dir() -> Option<PathBuf> {
    None
}

pub fn sealed_build() -> (Vec<PathBuf>, Vec<(String, String)>) {
    (Vec::new(), Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read alone: the tests change nothing of the person's, the clipboard
    /// and the Credential Manager among it.
    #[test]
    fn whether_you_are_here_is_read() {
        let p = presence();
        assert!(p.idle_ms.is_none_or(|ms| ms >= 0.0));
    }

    #[test]
    fn a_secret_never_stored_is_none() {
        assert_eq!(
            secret("switchboard-test-never-stored", Some("nobody")),
            None
        );
        assert_eq!(secret("switchboard-test-never-stored", None), None);
    }

    #[test]
    fn the_computer_is_kept_awake_while_it_is_held() {
        assert!(keep_awake("Switchboard's tests").is_some());
    }
}
