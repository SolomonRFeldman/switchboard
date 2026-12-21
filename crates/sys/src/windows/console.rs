//! The console as a terminal is on Unix: what is typed read as the bytes a
//! terminal sends (keys, the mouse and pastes as escape sequences), and what
//! is written read by it as a terminal reads it. A program under Windows
//! Terminal, or in a pane, is given its keys as records of presses; with
//! virtual terminal input on, each record holds one character of what a
//! terminal would have sent.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Globalization::CP_UTF8;
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS,
    ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    ENABLE_WINDOW_INPUT, ENABLE_WRAP_AT_EOL_OUTPUT, GetConsoleMode, GetConsoleOutputCP,
    GetConsoleScreenBufferInfo, INPUT_RECORD, KEY_EVENT, ReadConsoleInputW, SetConsoleMode,
    SetConsoleOutputCP, WINDOW_BUFFER_SIZE_EVENT,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_MENU;

/// How many records are read at once.
const RECORDS: usize = 256;

/// What the console gave.
#[derive(Debug, PartialEq, Eq)]
pub enum Got {
    /// What was typed, as a terminal sends it.
    Bytes(Vec<u8>),
    /// The window's size changed.
    Resized,
    /// Nothing within the time given.
    Nothing,
}

/// The console's two ends, opened by name, so a program whose input or
/// output is a pipe still has the terminal it runs in.
pub struct Console {
    input: File,
    output: File,
    /// The first half of a character written in two.
    half: Option<u16>,
}

/// How the console was, to put it back.
#[derive(Clone, Copy, Debug)]
pub struct Saved {
    input: u32,
    output: u32,
    page: u32,
}

fn mode_of(handle: HANDLE) -> io::Result<u32> {
    let mut mode = 0;
    // SAFETY: fills the number given; a handle that is no console fails.
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(mode)
}

fn set_mode(handle: HANDLE, mode: u32) -> io::Result<()> {
    // SAFETY: sets the mode of a console held by the caller.
    if unsafe { SetConsoleMode(handle, mode) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Console {
    pub fn open() -> io::Result<Console> {
        let end = |name| OpenOptions::new().read(true).write(true).open(name);
        Ok(Console {
            input: end("CONIN$")?,
            output: end("CONOUT$")?,
            half: None,
        })
    }

    pub fn try_clone(&self) -> io::Result<Console> {
        Ok(Console {
            input: self.input.try_clone()?,
            output: self.output.try_clone()?,
            half: None,
        })
    }

    /// Makes it raw, giving how it was: no line editing, echo or keys taken
    /// as signals, and nothing written changed on the way.
    pub fn raw(&self) -> io::Result<Saved> {
        let (input, output) = (self.input.as_raw_handle(), self.output.as_raw_handle());
        let saved = Saved {
            input: mode_of(input)?,
            output: mode_of(output)?,
            // SAFETY: reads the console's own code page.
            page: unsafe { GetConsoleOutputCP() },
        };
        let set = set_mode(
            input,
            ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS,
        )
        .and_then(|()| {
            set_mode(
                output,
                ENABLE_PROCESSED_OUTPUT
                    | ENABLE_WRAP_AT_EOL_OUTPUT
                    | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    | DISABLE_NEWLINE_AUTO_RETURN,
            )
        });
        if let Err(e) = set {
            self.restore(&saved);
            return Err(e);
        }
        // SAFETY: sets the console's own code page, so bytes are UTF-8.
        unsafe { SetConsoleOutputCP(CP_UTF8) };
        Ok(saved)
    }

    /// Puts it back as it was.
    pub fn restore(&self, saved: &Saved) {
        let _ = set_mode(self.input.as_raw_handle(), saved.input);
        let _ = set_mode(self.output.as_raw_handle(), saved.output);
        // SAFETY: as above.
        unsafe { SetConsoleOutputCP(saved.page) };
    }

    /// The window's columns and rows.
    pub fn size(&self) -> Option<(u16, u16)> {
        // SAFETY: fills the struct given.
        let info = unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(self.output.as_raw_handle(), &mut info) == 0 {
                return None;
            }
            info
        };
        let w = info.srWindow;
        let span = |from: i16, to: i16| u16::try_from(i32::from(to) - i32::from(from) + 1).ok();
        let (cols, rows) = (span(w.Left, w.Right)?, span(w.Top, w.Bottom)?);
        (cols > 0 && rows > 0).then_some((cols, rows))
    }

    /// Writes all of `bytes`.
    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        io::Write::write_all(&mut &self.output, bytes)
    }

    /// What was typed next, waiting up to `wait` (for good, with none).
    pub fn read(&mut self, wait: Option<Duration>) -> io::Result<Got> {
        let millis = wait.map_or(INFINITE, |w| {
            u32::try_from(w.as_millis()).unwrap_or(INFINITE - 1)
        });
        let handle = self.input.as_raw_handle();
        // SAFETY: waits on a handle held here.
        match unsafe { WaitForSingleObject(handle, millis) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(Got::Nothing),
            _ => return Err(io::Error::last_os_error()),
        }
        // SAFETY: records are plain numbers, filled up to the count given.
        let records = unsafe {
            let mut records: Vec<INPUT_RECORD> = vec![std::mem::zeroed(); RECORDS];
            let mut n = 0;
            if ReadConsoleInputW(handle, records.as_mut_ptr(), RECORDS as u32, &mut n) == 0 {
                return Err(io::Error::last_os_error());
            }
            records.truncate(n as usize);
            records
        };
        let mut units = Vec::new();
        let mut resized = false;
        for record in &records {
            match u32::from(record.EventType) {
                WINDOW_BUFFER_SIZE_EVENT => resized = true,
                KEY_EVENT => {
                    // SAFETY: the event's type says which it holds.
                    let (key, unit) = unsafe {
                        let key = record.Event.KeyEvent;
                        (key, key.uChar.UnicodeChar)
                    };
                    // A character typed by its number with Alt held comes as
                    // Alt goes up; anything else as its key goes down.
                    let typed = key.bKeyDown != 0 || key.wVirtualKeyCode == VK_MENU;
                    if unit != 0 && typed {
                        units.extend(std::iter::repeat_n(
                            unit,
                            usize::from(key.wRepeatCount.max(1)),
                        ));
                    } else if key.bKeyDown != 0 && nul(&key) {
                        units.push(0);
                    }
                }
                _ => {}
            }
        }
        if units.is_empty() {
            return Ok(if resized { Got::Resized } else { Got::Nothing });
        }
        // The size is looked at again whatever was typed with the change.
        Ok(Got::Bytes(self.decode(units)))
    }

    /// Characters as UTF-8, one cut in two held until its other half comes.
    fn decode(&mut self, mut units: Vec<u16>) -> Vec<u8> {
        if let Some(half) = self.half.take() {
            units.insert(0, half);
        }
        if units.last().is_some_and(|u| (0xd800..0xdc00).contains(u)) {
            self.half = units.pop();
        }
        String::from_utf16_lossy(&units).into_bytes()
    }
}

/// Whether a press is Ctrl-Space or Ctrl-@, whose character is zero.
fn nul(key: &windows_sys::Win32::System::Console::KEY_EVENT_RECORD) -> bool {
    use windows_sys::Win32::System::Console::{LEFT_CTRL_PRESSED, RIGHT_CTRL_PRESSED};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_2, VK_SPACE};
    key.dwControlKeyState & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0
        && matches!(key.wVirtualKeyCode, VK_SPACE | VK_2)
}
