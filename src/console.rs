//! Windows console mode guard and timed input for the shared VT parser.
use super::InputWait;
use std::{
    io::{self, Read, stdin, stdout},
    os::windows::io::AsRawHandle,
    sync::atomic::{AtomicI32, Ordering},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Console::*, Threading::WaitForSingleObject},
};

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
pub struct Modes {
    input: u32,
    output: u32,
}
impl Modes {
    pub fn enter() -> io::Result<Self> {
        let input = stdin().as_raw_handle();
        let output = stdout().as_raw_handle();
        let mut original = Self {
            input: 0,
            output: 0,
        };
        // SAFETY: the standard streams own the handles; mode pointers are valid.
        unsafe {
            check(GetConsoleMode(input, &mut original.input))?;
            check(GetConsoleMode(output, &mut original.output))?;
            check(SetConsoleMode(
                output,
                original.output | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT,
            ))?;
            let raw = (original.input | ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT)
                & !(ENABLE_LINE_INPUT
                    | ENABLE_ECHO_INPUT
                    | ENABLE_PROCESSED_INPUT
                    | ENABLE_QUICK_EDIT_MODE
                    | ENABLE_WINDOW_INPUT
                    | ENABLE_MOUSE_INPUT);
            if let Err(e) = check(SetConsoleMode(input, raw)) {
                original.restore();
                return Err(e);
            }
        }
        Ok(original)
    }
    pub fn restore(&self) {
        unsafe {
            SetConsoleMode(stdin().as_raw_handle(), self.input);
            SetConsoleMode(stdout().as_raw_handle(), self.output);
        }
    }
}
pub struct Size {
    pub ws_col: u16,
    pub ws_row: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}
pub fn window_size() -> io::Result<Size> {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    check(unsafe { GetConsoleScreenBufferInfo(stdout().as_raw_handle(), &mut info) })?;
    let r = info.srWindow;
    Ok(Size {
        ws_col: (r.Right - r.Left + 1) as u16,
        ws_row: (r.Bottom - r.Top + 1) as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    })
}
static SIGNAL: AtomicI32 = AtomicI32::new(0);
unsafe extern "system" fn handle(event: u32) -> i32 {
    match event {
        CTRL_C_EVENT | CTRL_BREAK_EVENT => {
            SIGNAL.store(2, Ordering::Release);
            1
        }
        _ => 0,
    }
}
pub struct SignalWatcher;
impl SignalWatcher {
    pub fn install() -> io::Result<Self> {
        check(unsafe { SetConsoleCtrlHandler(Some(handle), 1) })?;
        Ok(Self)
    }
    pub fn wake_fd(&self) -> &() {
        &()
    }
    pub fn signal(&self) -> Option<i32> {
        let value = SIGNAL.load(Ordering::Acquire);
        (value != 0).then_some(value)
    }
    pub fn take_resized(&self) -> bool {
        false
    } // Window size is sampled on every tick.
}
impl Drop for SignalWatcher {
    fn drop(&mut self) {
        unsafe {
            SetConsoleCtrlHandler(Some(handle), 0);
        }
    }
}
pub fn wait_input(
    mut input: &io::Stdin,
    _wake: &(),
    buf: &mut [u8],
    timeout: Duration,
) -> io::Result<InputWait> {
    if SIGNAL.load(Ordering::Acquire) != 0 {
        return Ok(InputWait::Shutdown);
    }
    let handle = input.as_raw_handle();
    match unsafe { WaitForSingleObject(handle, timeout.as_millis().min(100) as u32) } {
        WAIT_TIMEOUT => return Ok(InputWait::Timeout),
        WAIT_OBJECT_0 => {}
        _ => return Err(io::Error::last_os_error()),
    }
    // Do not block ReadConsole on focus, resize or key-up events.
    let mut record = INPUT_RECORD::default();
    let mut count = 0;
    check(unsafe { PeekConsoleInputW(handle, &mut record, 1, &mut count) })?;
    if count == 0 {
        return Ok(InputWait::Timeout);
    }
    if record.EventType != KEY_EVENT as u16 || unsafe { record.Event.KeyEvent.bKeyDown } == 0 {
        check(unsafe { ReadConsoleInputW(handle, &mut record, 1, &mut count) })?;
        return Ok(InputWait::Timeout);
    }
    match input.read(buf)? {
        0 => Ok(InputWait::Eof),
        n => Ok(InputWait::Read(n)),
    }
}
