//! Win32 window enumeration, UI Automation and input.
use super::*;
#[path = "windows_background.rs"]
mod background;
#[path = "windows_capture.rs"]
mod capture;
pub(super) use background::validate_background;
pub use capture::Capture;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT},
        System::Com::*,
        UI::{
            Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::ShellExecuteW,
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, HSTRING, PCWSTR, w},
};

pub fn launch_app(name: &str) -> Result<()> {
    shell_open(OpenTarget::App(name), SW_SHOWNOACTIVATE)
}

pub fn open(target: OpenTarget<'_>) -> Result<()> {
    shell_open(target, SW_SHOWNORMAL)
}

fn shell_open(target: OpenTarget<'_>, show: SHOW_WINDOW_CMD) -> Result<()> {
    let path = match target {
        OpenTarget::Path(path) => HSTRING::from(path.as_path()),
        OpenTarget::App(name) => {
            if name.to_ascii_lowercase().ends_with(".exe") {
                HSTRING::from(name)
            } else {
                HSTRING::from(format!("{name}.exe"))
            }
        }
    };
    let null = PCWSTR::null();
    let code = unsafe { ShellExecuteW(None, w!("open"), &path, null, null, show) }.0 as isize;
    if code <= 32 {
        return Err(format!("open_failed: {code}"));
    }
    Ok(())
}

pub fn status() -> Status {
    Status {
        platform: "windows",
        supported: true,
        accessibility: None,
        input: None,
        screen_capture: None,
        background: true,
    }
}

// Restore the caller's DPI context even on an early return.
struct Dpi(DPI_AWARENESS_CONTEXT);
impl Dpi {
    fn enter() -> Result<Self> {
        let prev =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if prev.0.is_null() {
            return Err("dpi_context_failed".into());
        }
        Ok(Self(prev))
    }
}
impl Drop for Dpi {
    fn drop(&mut self) {
        unsafe {
            SetThreadDpiAwarenessContext(self.0);
        }
    }
}

fn rect(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        width: r.right.saturating_sub(r.left),
        height: r.bottom.saturating_sub(r.top),
    }
}

fn id(h: HWND) -> (u32, String) {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    (pid, format!("{pid}:{}", h.0 as usize))
}

fn window(h: HWND) -> Option<Window> {
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(h, &mut r).ok()?;
        // WGC excludes the invisible resize margins included by GetWindowRect.
        use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
        let mut visible = RECT::default();
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut visible).cast(),
            size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            r = visible;
        }
        if r.left >= r.right || r.top >= r.bottom {
            return None;
        }
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(h, &mut buf);
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        let (pid, id) = id(h);
        let (app, process_start) = app_info(pid);
        Some(Window {
            id,
            pid,
            process_start,
            app,
            title,
            bounds: rect(r),
        })
    }
}

fn app_info(pid: u32) -> (String, Option<u64>) {
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let start;
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (String::new(), None);
        };
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let mut created = windows::Win32::Foundation::FILETIME::default();
        start = GetProcessTimes(
            process,
            &mut created,
            &mut Default::default(),
            &mut Default::default(),
            &mut Default::default(),
        )
        .ok()
        .map(|_| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime));
        let _ = windows::Win32::Foundation::CloseHandle(process);
        if result.is_err() {
            return (String::new(), start);
        }
    }
    let name = std::path::Path::new(&String::from_utf16_lossy(&buf[..len as usize]))
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    (name, start)
}

pub fn display(anchor: Option<Rect>) -> Result<Window> {
    use windows::Win32::Graphics::Gdi::*;
    let _dpi = Dpi::enter()?;
    let monitor = unsafe {
        match anchor {
            Some(r) => MonitorFromRect(
                &RECT {
                    left: r.x,
                    top: r.y,
                    right: r.x.saturating_add(r.width),
                    bottom: r.y.saturating_add(r.height),
                },
                MONITOR_DEFAULTTONEAREST,
            ),
            None => MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
        }
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .ok()
        .map_err(|_| "display_unavailable")?;
    Ok(display_window(monitor.0 as usize, rect(info.rcMonitor)))
}

pub fn windows() -> Result<Vec<Window>> {
    unsafe extern "system" fn collect(h: HWND, p: LPARAM) -> BOOL {
        if let Some(w) = window(h) {
            // EnumWindows calls this synchronously with our live Vec.
            unsafe { &mut *(p.0 as *mut Vec<Window>) }.push(w);
        }
        BOOL(1)
    }
    let _dpi = Dpi::enter()?;
    let mut rows: Vec<Window> = vec![];
    unsafe { EnumWindows(Some(collect), LPARAM((&raw mut rows) as isize)) }
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

fn handle(w: &Window) -> Result<HWND> {
    let n =
        w.id.split_once(':')
            .and_then(|(_, s)| s.parse::<usize>().ok())
            .ok_or("invalid_window")?;
    let h = HWND(n as *mut _);
    if window(h).as_ref() != Some(w) {
        return Err("window_changed".into());
    }
    Ok(h)
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

// Field drop order ensures COM interfaces are released before CoUninitialize.
struct Automation {
    automation: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    _com: Apartment,
}

pub struct Desktop {
    background: bool,
    ui: std::cell::OnceCell<Result<Automation>>,
    _dpi: Dpi,
}

fn short(s: windows::core::BSTR) -> String {
    s.to_string().chars().take(256).collect()
}

pub fn capture(w: &Window, pixels: (i32, i32)) -> Result<Vec<u8>> {
    Capture::start(w, pixels)?
        .screenshot(0, std::time::Duration::ZERO)
        .map(|(_, png)| png)
}

impl Desktop {
    pub fn background() -> Result<Self> {
        Ok(Self {
            background: true,
            ..Self::connect()?
        })
    }

    // Mouse events need Win32, but no accessible root or COM apartment.
    fn ui(&self) -> Result<&Automation> {
        self.ui
            .get_or_init(|| unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED)
                    .ok()
                    .map_err(|e| e.to_string())?;
                let com = Apartment;
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| e.to_string())?;
                let walker = automation.ControlViewWalker().map_err(|e| e.to_string())?;
                Ok(Automation {
                    automation,
                    walker,
                    _com: com,
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl Backend for Desktop {
    type Element = IUIAutomationElement;
    fn connect() -> Result<Self> {
        Ok(Self {
            background: false,
            ui: Default::default(),
            _dpi: Dpi::enter()?,
        })
    }
    fn root(&self, w: &Window) -> Result<Self::Element> {
        unsafe { self.ui()?.automation.ElementFromHandle(handle(w)?) }.map_err(|e| e.to_string())
    }
    fn read(&self, el: &Self::Element) -> Result<Node> {
        unsafe {
            let protected = el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true);
            let mut node = Node {
                role: el
                    .CurrentLocalizedControlType()
                    .map(short)
                    .map_err(|e| e.to_string())?,
                protected,
                bounds: el.CurrentBoundingRectangle().ok().map(rect),
                enabled: el.CurrentIsEnabled().ok().map(|b| b.as_bool()),
                focused: el.CurrentHasKeyboardFocus().ok().map(|b| b.as_bool()),
                ..Default::default()
            };
            if !protected {
                node.name = el.CurrentName().map(short).unwrap_or_default();
                node.native_id = el.CurrentAutomationId().map(short).unwrap_or_default();
                node.value = el
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.CurrentValue())
                    .ok()
                    .map(short);
            }
            Ok(node)
        }
    }
    fn children(&self, el: &Self::Element, max: usize) -> Result<Vec<Self::Element>> {
        let mut rows = vec![];
        unsafe {
            let mut current = self.ui()?.walker.GetFirstChildElement(el);
            while rows.len() < max {
                let child = match current {
                    Ok(c) => c,
                    // A successful UIA call with a null COM object is the end of the list.
                    Err(e) if e.code() == windows::core::Error::empty().code() => break,
                    Err(e) => return Err(e.to_string()),
                };
                current = self.ui()?.walker.GetNextSiblingElement(&child);
                rows.push(child);
            }
        }
        Ok(rows)
    }
    fn perform(
        &self,
        w: &Window,
        el: Option<&Self::Element>,
        action: &Action,
    ) -> Result<&'static str> {
        let hwnd = handle(w)?;
        unsafe {
            if !self.background && GetForegroundWindow() != hwnd {
                return Err("not_foreground".into());
            }
            if self.background && !IsWindowEnabled(hwnd).as_bool() {
                return Err("background_target_unavailable".into());
            }
            if let Some(el) = el {
                if self.background && el.CurrentProcessId().ok() != Some(w.pid as i32) {
                    return Err("background_target_unavailable".into());
                }
                let result = match action {
                    Action::Press { .. } => {
                        if let Ok(p) = el
                            .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                        {
                            p.Invoke()
                        } else if let Ok(p) = el
                            .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                        {
                            p.Toggle()
                        } else {
                            el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                                UIA_SelectionItemPatternId,
                            )
                            .and_then(|p| p.Select())
                        }
                    }
                    Action::Focus { .. } if !self.background => el.SetFocus(),
                    _ => return Err("invalid_action".into()),
                };
                result.map_err(|e| e.to_string())?;
                return Ok(if self.background {
                    "uia_background"
                } else {
                    "uia"
                });
            }
            if self.background {
                return background::perform(self, w, hwnd, action);
            }
            for (x, y) in action.points() {
                if GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) != hwnd {
                    return Err("point_obscured".into());
                }
            }
            if matches!(action, Action::Key { .. } | Action::Type { .. }) {
                let focused = self
                    .ui()?
                    .automation
                    .GetFocusedElement()
                    .map_err(|_| "focus_unavailable")?;
                if focused
                    .CurrentIsPassword()
                    .map(|v| v.as_bool())
                    .unwrap_or(true)
                {
                    return Err("protected_node".into());
                }
            }
            let events = inputs(action)?;
            for key in [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN] {
                if GetAsyncKeyState(key.0.into()) < 0 {
                    return Err("modifier_held".into());
                }
            }
            if GetForegroundWindow() != hwnd || id(hwnd).1 != w.id {
                return Err("not_foreground".into());
            }
            let sent = SendInput(&events, size_of::<INPUT>() as i32);
            if sent as usize != events.len() {
                let releases = cleanup(&events[..sent as usize]);
                if !releases.is_empty() {
                    SendInput(&releases, size_of::<INPUT>() as i32);
                }
                return Err(format!("send_input_partial: {sent}/{}", events.len()));
            }
            Ok("send_input")
        }
    }
}

fn keyboard(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
fn mouse(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}
// Event plans nest key/button pairs. If SendInput inserted only a prefix,
// release only the keys and buttons that were pressed in that prefix.
fn cleanup(sent: &[INPUT]) -> Vec<INPUT> {
    let mut pending = vec![];
    for e in sent {
        if e.r#type == INPUT_KEYBOARD {
            let k = unsafe { e.Anonymous.ki };
            if k.dwFlags.contains(KEYEVENTF_KEYUP) {
                pending.pop();
            } else {
                pending.push(keyboard(k.wVk, k.wScan, k.dwFlags | KEYEVENTF_KEYUP));
            }
        } else if e.r#type == INPUT_MOUSE {
            let m = unsafe { e.Anonymous.mi }.dwFlags;
            match m {
                MOUSEEVENTF_LEFTDOWN => pending.push(mouse(0, 0, MOUSEEVENTF_LEFTUP, 0)),
                MOUSEEVENTF_RIGHTDOWN => pending.push(mouse(0, 0, MOUSEEVENTF_RIGHTUP, 0)),
                MOUSEEVENTF_MIDDLEDOWN => pending.push(mouse(0, 0, MOUSEEVENTF_MIDDLEUP, 0)),
                MOUSEEVENTF_LEFTUP | MOUSEEVENTF_RIGHTUP | MOUSEEVENTF_MIDDLEUP => {
                    pending.pop();
                }
                _ => {}
            }
        }
    }
    pending.reverse();
    pending
}

fn modifiers(mods: &[Modifier]) -> Result<Vec<VIRTUAL_KEY>> {
    mods.iter()
        .map(|m| match m {
            Modifier::Win => Ok(VK_LWIN),
            Modifier::Ctrl => Ok(VK_CONTROL),
            Modifier::Alt => Ok(VK_MENU),
            Modifier::Shift => Ok(VK_SHIFT),
            Modifier::Cmd => Err("unsupported_modifier".into()),
        })
        .collect()
}

fn virtual_key(k: &str) -> Result<VIRTUAL_KEY> {
    Ok(match k {
        "enter" => VK_RETURN,
        "escape" => VK_ESCAPE,
        "tab" => VK_TAB,
        "backspace" => VK_BACK,
        "space" => VK_SPACE,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "delete" => VK_DELETE,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        f if f.len() > 1 && f.starts_with('f') => {
            VIRTUAL_KEY(VK_F1.0 + f[1..].parse::<u16>().map_err(|_| "unknown_key")? - 1)
        }
        _ => VIRTUAL_KEY(k.as_bytes()[0].to_ascii_uppercase() as u16),
    })
}

fn extended_key(v: VIRTUAL_KEY) -> bool {
    matches!(
        v,
        VK_LEFT
            | VK_RIGHT
            | VK_UP
            | VK_DOWN
            | VK_DELETE
            | VK_LWIN
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
    )
}

fn key_event(v: VIRTUAL_KEY, up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if extended_key(v) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(v, 0, flags)
}

fn cursor((x, y): (i32, i32)) -> Result<INPUT> {
    let axis = |v: i32, base, len| {
        let (min, n) = unsafe { (GetSystemMetrics(base), GetSystemMetrics(len)) };
        if n < 2 || v < min || v >= min.saturating_add(n) {
            return Err("outside_desktop");
        }
        // Aim at the center of the pixel in the normalized virtual desktop.
        Ok((((i64::from(v) - i64::from(min)) * 2 + 1) * 32768 / i64::from(n)) as i32)
    };
    Ok(mouse(
        axis(x, SM_XVIRTUALSCREEN, SM_CXVIRTUALSCREEN)?,
        axis(y, SM_YVIRTUALSCREEN, SM_CYVIRTUALSCREEN)?,
        MOUSEEVENTF_ABSOLUTE
            | MOUSEEVENTF_VIRTUALDESK
            | MOUSEEVENTF_MOVE
            | MOUSEEVENTF_MOVE_NOCOALESCE,
        0,
    ))
}

fn inputs(a: &Action) -> Result<Vec<INPUT>> {
    let mut events = vec![];
    match a {
        Action::Type { text } => {
            for unit in text.encode_utf16() {
                events.push(keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE));
                events.push(keyboard(
                    VIRTUAL_KEY(0),
                    unit,
                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                ));
            }
        }
        Action::Key { key } => {
            let (mods, k) = chord(key)?;
            let mut keys = modifiers(&mods)?;
            keys.push(virtual_key(k)?);
            events.extend(keys.iter().map(|&v| key_event(v, false)));
            events.extend(keys.iter().rev().map(|&v| key_event(v, true)));
        }
        Action::Move { x, y } => events.push(cursor((*x, *y))?),
        Action::Scroll { x, y, dx, dy } => {
            events.push(cursor((*x, *y))?);
            if *dy != 0 {
                events.push(mouse(0, 0, MOUSEEVENTF_WHEEL, (dy * 120) as u32));
            }
            if *dx != 0 {
                events.push(mouse(0, 0, MOUSEEVENTF_HWHEEL, (dx * 120) as u32));
            }
        }
        Action::Click {
            modifiers: mods, ..
        }
        | Action::Drag {
            modifiers: mods, ..
        } => {
            let keys = modifiers(mods)?;
            let mut path = a.points().into_iter();
            events.push(cursor(path.next().ok_or("empty_path")?)?);
            events.extend(keys.iter().map(|&v| key_event(v, false)));
            if let Action::Click { button, count, .. } = a {
                let (down, up) = match button {
                    Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                    Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                    Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                };
                for _ in 0..*count {
                    events.push(mouse(0, 0, down, 0));
                    events.push(mouse(0, 0, up, 0));
                }
            } else {
                events.push(mouse(0, 0, MOUSEEVENTF_LEFTDOWN, 0));
                for p in path {
                    events.push(cursor(p)?);
                }
                events.push(mouse(0, 0, MOUSEEVENTF_LEFTUP, 0));
            }
            events.extend(keys.iter().rev().map(|&v| key_event(v, true)));
        }
        _ => return Err("invalid_action".into()),
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_only_unmatched_keys_and_buttons() {
        let modifiers = inputs(&Action::Key {
            key: "ctrl+shift+f12".into(),
        })
        .unwrap();
        assert_eq!(modifiers.len(), 6);
        assert_eq!(unsafe { modifiers[2].Anonymous.ki.wVk }, VK_F12);
        assert!(cleanup(&modifiers).is_empty());
        let mut partial = modifiers[..2].to_vec();
        partial.push(mouse(0, 0, MOUSEEVENTF_LEFTDOWN, 0));
        partial.push(mouse(20, 0, MOUSEEVENTF_MOVE, 0));
        let release = cleanup(&partial);
        assert_eq!(release.len(), 3);
        unsafe {
            assert_eq!(release[0].Anonymous.mi.dwFlags, MOUSEEVENTF_LEFTUP);
            assert_eq!(release[1].Anonymous.ki.wVk, VK_SHIFT);
            assert_eq!(release[2].Anonymous.ki.wVk, VK_CONTROL);
            assert!(release[2].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
        }
    }
}
