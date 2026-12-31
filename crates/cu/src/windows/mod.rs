//! Win32 window enumeration, UI Automation and input.
use super::*;
mod apps;
pub use apps::{application, installed, launch_app, open};
mod background;
pub(super) mod cursor;
pub(super) use background::Editor;
pub use background::editor_focus_at;
mod capture;
pub(super) use background::validate_background;
pub use capture::Capture;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        System::Com::*,
        UI::{Accessibility::*, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{BOOL, HSTRING, Interface, PCWSTR, w},
};

/// Collect only redaction geometry for other apps on the monitor. Fetch
/// both properties in one UIA request without ever reading names or values.
pub fn privacy_masks(id: &str) -> Result<Vec<Rect>> {
    let desktop = Desktop::connect()?;
    let window = resolve(id)?;
    let ui = desktop.ui()?;
    unsafe {
        let root = ui
            .automation
            .ElementFromHandle(handle(&window)?)
            .map_err(uia_error)?;
        let cache = ui.automation.CreateCacheRequest().map_err(uia_error)?;
        cache.SetTreeScope(TreeScope_Element).map_err(uia_error)?;
        cache
            .AddProperty(UIA_IsPasswordPropertyId)
            .map_err(uia_error)?;
        cache
            .AddProperty(UIA_BoundingRectanglePropertyId)
            .map_err(uia_error)?;
        let controls = ui.automation.ControlViewCondition().map_err(uia_error)?;
        let elements = root
            .FindAllBuildCache(TreeScope_Subtree, &controls, &cache)
            .map_err(uia_error)?;
        let count = elements.Length().map_err(uia_error)?;
        if count <= 0 {
            return Err("empty_privacy_scan".into());
        }
        let mut masks = Vec::new();
        for i in 0..count {
            let el = elements.GetElement(i).map_err(uia_error)?;
            if el.CachedIsPassword().map_err(uia_error)?.as_bool() {
                let bounds = rect(el.CachedBoundingRectangle().map_err(uia_error)?);
                if bounds.width <= 0 || bounds.height <= 0 {
                    return Ok(vec![window.bounds]);
                }
                masks.push(bounds);
            }
        }
        Ok(masks)
    }
}

// UIA tree paths include ancestor names, which can change on every edit.
// Prefer the provider's runtime ID. Read it only for the focused element.
fn focus_key(el: &IUIAutomationElement) -> Option<String> {
    use windows::Win32::System::{Ole::*, Variant::VT_I4};
    unsafe {
        let ids = el.GetRuntimeId().ok()?;
        if ids.is_null() {
            return None;
        }
        let key = (|| {
            if SafeArrayGetDim(ids) != 1 || SafeArrayGetVartype(ids).ok()? != VT_I4 {
                return None;
            }
            let lo = SafeArrayGetLBound(ids, 1).ok()?;
            let hi = SafeArrayGetUBound(ids, 1).ok()?;
            if !(0..64).contains(&hi.checked_sub(lo)?) {
                return None;
            }
            let mut parts = Vec::new();
            for index in lo..=hi {
                let mut part: i32 = 0;
                SafeArrayGetElement(ids, &index, (&raw mut part).cast()).ok()?;
                parts.push(part);
            }
            Some(format!("{parts:?}"))
        })();
        let _ = SafeArrayDestroy(ids);
        key
    }
}

/// Query only the focused control. An inactive virtual host may need the
/// scoped accessibility fallback. Never read text or inspect a different app.
pub fn input_focus(w: &Window) -> Result<Option<String>> {
    let desktop = Desktop::connect()?;
    let root = handle(w)?;
    let hwnd = background::focus(root)?;
    unsafe {
        if !IsWindowEnabled(root).as_bool() || !IsWindowEnabled(hwnd).as_bool() {
            return Err("disabled_node".into());
        }
        let ui = &desktop.ui()?.automation;
        let el = if background::native_edit(hwnd) || background::window_class(hwnd) == "_wwg" {
            ui.ElementFromHandle(hwnd).map_err(uia_error)?
        } else if GetForegroundWindow() == root {
            ui.GetFocusedElement().map_err(uia_error)?
        } else {
            return Ok(None);
        };
        if el.CurrentProcessId().ok() != Some(w.pid as i32) || background::focus(root)? != hwnd {
            return Err("focus_window_mismatch".into());
        }
        background::check_element(&el)?;
        Ok(focus_key(&el))
    }
}

pub fn secure_fields(w: &Window, truncated: bool) -> Result<Vec<Rect>> {
    if !w.same_target(&resolve(&w.id)?) {
        return Err("frame_window_mismatch".into());
    }
    let mut masks = if truncated {
        privacy_masks(&w.id)?
    } else {
        Vec::new()
    };
    let desktop = Desktop::connect()?;
    let root = handle(w)?;
    unsafe {
        let ui = &desktop.ui()?.automation;
        let field = if GetForegroundWindow() == root {
            Some(ui.GetFocusedElement().map_err(uia_error)?)
        } else if let Ok(hwnd) = background::focus(root) {
            Some(ui.ElementFromHandle(hwnd).map_err(uia_error)?)
        } else {
            None
        };
        if let Some(el) = field {
            if el.CurrentProcessId().map_err(uia_error)? != w.pid as i32 {
                return Err("focus_window_mismatch".into());
            }
            if el.CurrentIsPassword().map_err(uia_error)?.as_bool() {
                let r = rect(el.CurrentBoundingRectangle().map_err(uia_error)?);
                if r.width <= 0 || r.height <= 0 {
                    return Err("protected_bounds_unavailable".into());
                }
                masks.push(r);
            }
        }
    }
    Ok(masks)
}

/// Only a timestamp and cursor position, never the contents of user input.
pub fn input_stamp() -> Result<(u32, i32, i32)> {
    let mut last = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    let mut point = POINT::default();
    unsafe {
        if !GetLastInputInfo(&mut last).as_bool() || GetPhysicalCursorPos(&mut point).is_err() {
            return Err("input_state_unavailable".into());
        }
    }
    Ok((last.dwTime, point.x, point.y))
}

fn check_buttons() -> Result<()> {
    if [
        VK_ESCAPE,
        VK_LBUTTON,
        VK_RBUTTON,
        VK_MBUTTON,
        VK_XBUTTON1,
        VK_XBUTTON2,
    ]
    .into_iter()
    .any(|vk| unsafe { GetAsyncKeyState(vk.0.into()) } < 0)
    {
        return Err("input_button_held".into());
    }
    Ok(())
}

/// Explicitly select a window on open. Never activate as an input retry.
pub fn activate_window(w: &Window) -> Result<()> {
    let _dpi = Dpi::enter()?;
    let hwnd = handle(w)?;
    unsafe {
        if GetForegroundWindow() == hwnd {
            return Ok(());
        }
        if !IsWindowEnabled(hwnd).as_bool() {
            return Err("window_disabled".into());
        }
        let _ = SetForegroundWindow(hwnd);
        for _ in 0..30 {
            if GetForegroundWindow() == hwnd && id(hwnd).0 == w.pid {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    Err("foreground_activation_denied".into())
}

/// Input is already in desktop units. Validate the full observed identity
/// before the foreground backend checks occlusion and performs SendInput.
pub(super) fn foreground_act(
    w: &Window,
    action: &Action,
    input: &mut InputState,
) -> Result<Receipt> {
    input.execute(&Desktop::connect()?, w, action)
}

pub fn status() -> Status {
    Status {
        platform: "windows",
        supported: true,
        accessibility: Some(Desktop::connect().is_ok_and(|d| d.ui().is_ok())),
        input: None,
        screen_capture: Some(capture::supported()),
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

fn shell_surface(h: HWND) -> bool {
    let mut buf = [0; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    matches!(
        String::from_utf16_lossy(&buf[..n as usize]).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

fn window(h: HWND) -> Option<Window> {
    read_window(h, false)
}

fn read_window(h: HWND, include_shell: bool) -> Option<Window> {
    unsafe {
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return None;
        }
        use windows::Win32::Graphics::Dwm::DWMWA_CLOAKED;
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            h,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        let shell = shell_surface(h);
        if shell && !include_shell {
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
        // A taskbar still occludes pixels in screen mode, but must never
        // be considered an Explorer application window or an action target.
        let (app, process_start) = if shell {
            (String::new(), None)
        } else {
            let (path, start) = app_info(pid);
            let stem = std::path::Path::new(&path).file_stem().unwrap_or_default();
            (stem.to_string_lossy().into_owned(), start)
        };
        let app = if app.eq_ignore_ascii_case("ApplicationFrameHost") {
            apps::hosted_app(h).unwrap_or_default()
        } else {
            app
        };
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
    (String::from_utf16_lossy(&buf[..len as usize]), start)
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
    enumerate(false)
}

pub(super) fn screen_stack() -> Result<Vec<Window>> {
    enumerate(true)
}

// Only layered windows with WS_EX_TRANSPARENT pass all mouse hits through.
// WS_EX_TRANSPARENT alone can just specify paint order.
fn passes_mouse_hits(style: WINDOW_EX_STYLE) -> bool {
    style.contains(WS_EX_LAYERED | WS_EX_TRANSPARENT)
}

fn enumerate(include_shell: bool) -> Result<Vec<Window>> {
    unsafe extern "system" fn collect(h: HWND, p: LPARAM) -> BOOL {
        let (rows, include_shell) = unsafe { &mut *(p.0 as *mut (Vec<Window>, bool)) };
        if let Some(w) = read_window(h, *include_shell) {
            // Screen layout and dispatch must agree on the window under a
            // click-through overlay. Keep privacy masks and explicit window
            // enumeration intact.
            if *include_shell
                && !w.app.is_empty()
                && !w.sensitive()
                && passes_mouse_hits(WINDOW_EX_STYLE(
                    unsafe { GetWindowLongW(h, GWL_EXSTYLE) } as u32
                ))
            {
                return BOOL(1);
            }
            // EnumWindows calls this synchronously with our live Vec.
            rows.push(w);
        }
        BOOL(1)
    }
    let _dpi = Dpi::enter()?;
    let mut rows: (Vec<Window>, bool) = (vec![], include_shell);
    unsafe { EnumWindows(Some(collect), LPARAM((&raw mut rows) as isize)) }
        .map_err(|e| e.to_string())?;
    Ok(rows.0)
}

// Only disabled owners with a visible, owned window in the same process
// are modal. A floating palette must not redirect the selected target.
pub(super) fn modal_owners(stack: &[Window]) -> std::collections::BTreeMap<String, String> {
    let mut dialogs = std::collections::BTreeMap::new();
    for child in stack {
        let Some((_, raw)) = child.id.split_once(':') else {
            continue;
        };
        let Ok(raw) = raw.parse::<usize>() else {
            continue;
        };
        let hwnd = HWND(raw as *mut _);
        let Ok(owner) = (unsafe { GetWindow(hwnd, GW_OWNER) }) else {
            continue;
        };
        if unsafe { IsWindowEnabled(owner).as_bool() } {
            continue;
        }
        let (pid, key) = id(owner);
        if pid == child.pid
            && child.process_start.is_some()
            && stack.iter().any(|w| {
                w.id == key && w.process_start == child.process_start && w.app == child.app
            })
        {
            dialogs.entry(key).or_insert_with(|| child.id.clone());
        }
    }
    dialogs
}

/// Return the verified class of a live window, never a recycled handle.
pub fn window_class(window_id: &str) -> Result<String> {
    let hwnd = window_id
        .split_once(':')
        .and_then(|(_, s)| s.parse::<usize>().ok())
        .map(|n| HWND(n as *mut _))
        .ok_or("invalid_window")?;
    if id(hwnd).1 != window_id {
        return Err("window_changed".into());
    }
    Ok(background::window_class(hwnd))
}

fn handle(w: &Window) -> Result<HWND> {
    let n =
        w.id.split_once(':')
            .and_then(|(_, s)| s.parse::<usize>().ok())
            .ok_or("invalid_window")?;
    let h = HWND(n as *mut _);
    if !window(h).is_some_and(|live| live.same_target(w)) {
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
    cache: IUIAutomationCacheRequest,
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
                capture::ensure_mta()?;
                CoInitializeEx(None, COINIT_MULTITHREADED)
                    .ok()
                    .map_err(|e| e.to_string())?;
                let com = Apartment;
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                        .map_err(uia_error)?;
                let settings: IUIAutomation2 = automation.cast().map_err(uia_error)?;
                settings.SetConnectionTimeout(500).map_err(uia_error)?;
                settings.SetTransactionTimeout(500).map_err(uia_error)?;
                let walker = automation.ControlViewWalker().map_err(|e| e.to_string())?;
                // Keep traversal bounded by scan's depth/node limits. Never prefetch
                // text before checking IsPassword.
                let cache = automation.CreateCacheRequest().map_err(uia_error)?;
                cache.SetTreeScope(TreeScope_Element).map_err(uia_error)?;
                for property in [
                    UIA_ProcessIdPropertyId,
                    UIA_IsOffscreenPropertyId,
                    UIA_ClassNamePropertyId,
                    UIA_WindowIsModalPropertyId,
                    UIA_ControlTypePropertyId,
                    UIA_IsPasswordPropertyId,
                    UIA_BoundingRectanglePropertyId,
                    UIA_HasKeyboardFocusPropertyId,
                    UIA_IsEnabledPropertyId,
                    UIA_AutomationIdPropertyId,
                    UIA_NativeWindowHandlePropertyId,
                    UIA_ToggleToggleStatePropertyId,
                    UIA_SelectionItemIsSelectedPropertyId,
                    UIA_ExpandCollapseExpandCollapseStatePropertyId,
                ] {
                    cache.AddProperty(property).map_err(uia_error)?;
                }
                // Older versions of UIA do not recognize IsDialog.
                let _ = cache.AddProperty(UIA_IsDialogPropertyId);
                for pattern in [
                    UIA_WindowPatternId,
                    UIA_TogglePatternId,
                    UIA_SelectionItemPatternId,
                    UIA_ExpandCollapsePatternId,
                ] {
                    cache.AddPattern(pattern).map_err(uia_error)?;
                }
                Ok(Automation {
                    cache,
                    automation,
                    walker,
                    _com: com,
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

// LocalizedControlType is display text and varies with the user's language.
#[allow(non_upper_case_globals)]
fn role(kind: UIA_CONTROLTYPE_ID) -> &'static str {
    match kind {
        UIA_AppBarControlTypeId => "UIAAppBar",
        UIA_ButtonControlTypeId => "UIAButton",
        UIA_CalendarControlTypeId => "UIACalendar",
        UIA_CheckBoxControlTypeId => "UIACheckBox",
        UIA_ComboBoxControlTypeId => "UIAComboBox",
        UIA_CustomControlTypeId => "UIACustom",
        UIA_DataGridControlTypeId => "UIADataGrid",
        UIA_DataItemControlTypeId => "UIADataItem",
        UIA_DocumentControlTypeId => "UIADocument",
        UIA_EditControlTypeId => "UIATextField",
        UIA_GroupControlTypeId => "UIAGroup",
        UIA_HeaderControlTypeId => "UIAHeader",
        UIA_HeaderItemControlTypeId => "UIAHeaderItem",
        UIA_HyperlinkControlTypeId => "UIALink",
        UIA_ImageControlTypeId => "UIAImage",
        UIA_ListControlTypeId => "UIAList",
        UIA_ListItemControlTypeId => "UIAListItem",
        UIA_MenuBarControlTypeId => "UIAMenuBar",
        UIA_MenuControlTypeId => "UIAMenu",
        UIA_MenuItemControlTypeId => "UIAMenuItem",
        UIA_PaneControlTypeId => "UIAPane",
        UIA_ProgressBarControlTypeId => "UIAProgressIndicator",
        UIA_RadioButtonControlTypeId => "UIARadioButton",
        UIA_ScrollBarControlTypeId => "UIAScrollBar",
        UIA_SemanticZoomControlTypeId => "UIASemanticZoom",
        UIA_SeparatorControlTypeId => "UIASeparator",
        UIA_SliderControlTypeId => "UIASlider",
        UIA_SpinnerControlTypeId => "UIASpinner",
        UIA_SplitButtonControlTypeId => "UIASplitButton",
        UIA_StatusBarControlTypeId => "UIAStatusBar",
        UIA_TabControlTypeId => "UIATab",
        UIA_TabItemControlTypeId => "UIATabItem",
        UIA_TableControlTypeId => "UIATable",
        UIA_TextControlTypeId => "UIAStaticText",
        UIA_ThumbControlTypeId => "UIAThumb",
        UIA_TitleBarControlTypeId => "UIATitleBar",
        UIA_ToolBarControlTypeId => "UIAToolBar",
        UIA_ToolTipControlTypeId => "UIAToolTip",
        UIA_TreeControlTypeId => "UIATree",
        UIA_TreeItemControlTypeId => "UIATreeItem",
        UIA_WindowControlTypeId => "UIAWindow",
        _ => "UIAUnknown",
    }
}

fn uia_error(e: windows::core::Error) -> String {
    if e.code().0 as u32 == UIA_E_ELEMENTNOTAVAILABLE {
        "uia_element_unavailable".into()
    } else if e.code().0 as u32 == UIA_E_TIMEOUT {
        "uia_timeout".into()
    } else {
        e.to_string()
    }
}

fn pattern<T>(result: windows::core::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(p) => Ok(Some(p)),
        Err(e)
            if e.code() == windows::core::Error::empty().code()
                || e.code().0 as u32 == UIA_E_NOTSUPPORTED =>
        {
            Ok(None)
        }
        Err(e) => Err(uia_error(e)),
    }
}

// Read names and values only for non-password nodes. A label can itself
// be a separate control with independent protection.
fn control_name(el: &IUIAutomationElement, pid: u32) -> Result<String> {
    unsafe {
        match el.CurrentName() {
            Ok(name) if !name.is_empty() => return Ok(short(name)),
            Err(e) if e.code().0 as u32 == UIA_E_ELEMENTNOTAVAILABLE => return Err(uia_error(e)),
            _ => (),
        }
        if let Ok(label) = el.CurrentLabeledBy()
            && label.CurrentProcessId().ok() == Some(pid as i32)
            && label.CurrentIsPassword().is_ok_and(|v| !v.as_bool())
            && let Ok(name) = label.CurrentName()
            && !name.is_empty()
        {
            return Ok(short(name));
        }
        Ok(String::new())
    }
}

fn control_value(el: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let mut values = Vec::new();
        if let Ok(p) = el.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            && let Ok(state) = p.CachedToggleState()
        {
            values.push(
                if state == ToggleState_On {
                    "checked"
                } else if state == ToggleState_Off {
                    "unchecked"
                } else {
                    "mixed"
                }
                .to_owned(),
            );
        }
        if let Ok(p) =
            el.GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            && let Ok(selected) = p.CachedIsSelected()
        {
            values.push(
                if selected.as_bool() {
                    "selected"
                } else {
                    "unselected"
                }
                .to_owned(),
            );
        }
        if let Ok(p) =
            el.GetCachedPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
            && let Ok(state) = p.CachedExpandCollapseState()
            && state != ExpandCollapseState_LeafNode
        {
            values.push(
                if state == ExpandCollapseState_Expanded {
                    "expanded"
                } else if state == ExpandCollapseState_Collapsed {
                    "collapsed"
                } else {
                    "partially expanded"
                }
                .to_owned(),
            );
        }
        if let Ok(text) = el
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .and_then(|p| p.CurrentValue())
            && !text.is_empty()
        {
            values.push(short(text));
        } else if let Ok(value) = el
            .GetCurrentPatternAs::<IUIAutomationRangeValuePattern>(UIA_RangeValuePatternId)
            .and_then(|p| p.CurrentValue())
            && value.is_finite()
        {
            values.push(value.to_string());
        }
        (!values.is_empty()).then(|| values.join(" "))
    }
}

fn is_dialog(el: &IUIAutomationElement) -> bool {
    unsafe {
        el.cast::<IUIAutomationElement9>()
            .and_then(|e| e.CachedIsDialog())
            .is_ok_and(|b| b.as_bool())
            || el
                .GetCachedPatternAs::<IUIAutomationWindowPattern>(UIA_WindowPatternId)
                .and_then(|p| p.CachedIsModal())
                .is_ok_and(|b| b.as_bool())
            || el
                .CachedClassName()
                .is_ok_and(|s| s.to_string() == "#32770")
    }
}

impl Backend for Desktop {
    fn skip_scan_error(error: &str) -> bool {
        matches!(error, "uia_element_unavailable" | "foreign_element")
    }

    type Element = IUIAutomationElement;
    fn connect() -> Result<Self> {
        Ok(Self {
            background: false,
            ui: Default::default(),
            _dpi: Dpi::enter()?,
        })
    }
    fn root(&self, w: &Window) -> Result<Self::Element> {
        let ui = self.ui()?;
        unsafe {
            ui.automation
                .ElementFromHandleBuildCache(handle(w)?, &ui.cache)
        }
        .map_err(uia_error)
    }
    fn read(&self, w: &Window, el: &Self::Element) -> Result<Node> {
        unsafe {
            if el.CachedProcessId().map_err(uia_error)? != w.pid as i32 {
                return Err("foreign_element".into());
            }
            let offscreen = el.CachedIsOffscreen().map_err(uia_error)?.as_bool();
            let dialog = is_dialog(el);
            let protected = el.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(true);
            let kind = el.CachedControlType().map_err(uia_error)?;
            let mut focused = el.CachedHasKeyboardFocus().ok().map(|b| b.as_bool());
            // An inactive native EDIT can still own its GUI thread's input.
            // Never infer virtual control focus from a shared host HWND.
            let hwnd = el.CachedNativeWindowHandle().unwrap_or_default();
            let word = !hwnd.0.is_null() && background::word_document(hwnd, kind);
            if word
                || ([UIA_EditControlTypeId, UIA_DocumentControlTypeId].contains(&kind)
                    && !hwnd.0.is_null()
                    && background::native_edit(hwnd))
            {
                focused = background::editor_focused(hwnd)
                    .unwrap_or(Some(false))
                    .or(focused);
            }
            let mut node = Node {
                role: if word { "UIATextArea" } else { role(kind) }.into(),
                offscreen,
                subrole: if dialog {
                    Some("UIADialog".into())
                } else {
                    word.then(|| "WordDocument".into())
                },
                protected,
                bounds: el.CachedBoundingRectangle().ok().map(rect),
                enabled: el.CachedIsEnabled().ok().map(|b| b.as_bool()),
                focused,
                focus_key: if focused == Some(true) && !protected {
                    focus_key(el)
                } else {
                    None
                },
                ..Default::default()
            };
            if !protected {
                node.name = control_name(el, w.pid)?;
                node.help = el.CurrentHelpText().map(short).unwrap_or_default();
                node.native_id = el.CachedAutomationId().map(short).unwrap_or_default();
                node.value = control_value(el);
            }
            Ok(node)
        }
    }
    fn branches(&self, _w: &Window, el: &Self::Element, max: usize) -> Result<Vec<Self::Element>> {
        // UIA exposes some dialog surfaces inside the owning HWND. Give them
        // priority before the node budget is allocated, also during lookup.
        let mut rows = self.children(el, MAX_NODES + 1)?;
        rows.sort_by_cached_key(|child| unsafe {
            !(is_dialog(child) || child.CachedControlType().ok() == Some(UIA_MenuControlTypeId))
        });
        rows.truncate(max);
        Ok(rows)
    }
    fn children(&self, el: &Self::Element, max: usize) -> Result<Vec<Self::Element>> {
        let mut rows = vec![];
        if max == 0 {
            return Ok(rows);
        }
        unsafe {
            let ui = self.ui()?;
            let mut current = ui.walker.GetFirstChildElementBuildCache(el, &ui.cache);
            for _ in 0..=MAX_NODES {
                let child = match current {
                    Ok(c) => c,
                    // A successful UIA call with a null COM object ends the list.
                    Err(e) if e.code() == windows::core::Error::empty().code() => break,
                    Err(e) => return Err(uia_error(e)),
                };
                // UIA may list a separate owned dialog as a child of its
                // owner. Keep per-HWND trees and their screenshot masks separate.
                let separate = child.CachedControlType().ok() == Some(UIA_WindowControlTypeId)
                    && child.CachedNativeWindowHandle().is_ok_and(|h| {
                        !h.0.is_null()
                            && GetAncestor(h, GA_ROOT) == h
                            && GetWindow(h, GW_OWNER).is_ok()
                    });
                if !separate && rows.len() + 1 == max {
                    rows.push(child);
                    break;
                }
                current = ui.walker.GetNextSiblingElementBuildCache(&child, &ui.cache);
                if !separate {
                    rows.push(child);
                }
            }
        }
        Ok(rows)
    }
    fn perform(
        &self,
        w: &Window,
        el: Option<&Self::Element>,
        action: &Action,
        input: &mut InputState,
    ) -> Result<&'static str> {
        let hwnd = handle(w)?;
        unsafe {
            if !self.background && GetForegroundWindow() != hwnd {
                return Err("not_foreground".into());
            }
            if self.background && !IsWindowEnabled(hwnd).as_bool() {
                return Err("background_target_unavailable".into());
            }
            if let Some(el) = el.filter(|_| action.target().is_some()) {
                if self.background && el.CurrentProcessId().ok() != Some(w.pid as i32) {
                    return Err("background_target_unavailable".into());
                }
                let result = match action {
                    Action::Press { .. } => {
                        if let Some(p) =
                            pattern(el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(
                                UIA_InvokePatternId,
                            ))?
                        {
                            p.Invoke()
                        } else if let Some(p) =
                            pattern(el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(
                                UIA_TogglePatternId,
                            ))?
                        {
                            p.Toggle()
                        } else if let Some(p) =
                            pattern(el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                                UIA_SelectionItemPatternId,
                            ))?
                        {
                            p.Select()
                        } else {
                            return Err("uia_press_unsupported".into());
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
                return background::perform(self, w, hwnd, action, input, el);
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
                if let Some(expected) = el
                    && !self
                        .ui()?
                        .automation
                        .CompareElements(expected, &focused)
                        .is_ok_and(|same| same.as_bool())
                {
                    return Err("input_target_changed".into());
                }
                if focused
                    .CurrentIsPassword()
                    .map(|v| v.as_bool())
                    .unwrap_or(true)
                {
                    return Err("protected_node".into());
                }
            }
            let mut restore = None;
            let mut lengths = Vec::new();
            let initial_focus = if matches!(action, Action::Type { .. }) {
                Some(background::focus(hwnd)?)
            } else {
                None
            };
            let events = if let Action::Type { text, .. } = action
                && background::window_class(hwnd) == "ghost_windowclass"
            {
                // Blender ignores VK_PACKET. Plan the whole string before sending
                // any key so an unmappable character cannot leave a partial line.
                let thread = GetWindowThreadProcessId(hwnd, None);
                let current = GetKeyboardLayout(thread);
                let layout = if matches!(current.0 as usize & 0x3ff, 4 | 17 | 18) {
                    // Avoid IME composition for Blender commands. Never install a layout.
                    let mut installed = [HKL::default(); 64];
                    let n = GetKeyboardLayoutList(Some(&mut installed)).max(0) as usize;
                    installed[..n]
                        .iter()
                        .copied()
                        .find(|k| k.0 as usize & 0xffff == 0x409)
                        .ok_or("blender_requires_english_layout")?
                } else {
                    current
                };
                let caps = GetKeyState(VK_CAPITAL.0.into()) & 1 != 0;
                let mut keys =
                    layout_text(text, caps, |unit| VkKeyScanExW(unit, layout), &mut lengths)?;
                for event in &mut keys {
                    let key = &mut event.Anonymous.ki;
                    let scan = MapVirtualKeyExW(key.wVk.0.into(), MAPVK_VK_TO_VSC, Some(layout));
                    if scan == 0 {
                        return Err("text_not_mappable".into());
                    }
                    key.wScan = scan as u16;
                }
                if layout != current {
                    check_buttons()?;
                    if GetForegroundWindow() != hwnd {
                        return Err("not_foreground".into());
                    }
                    restore = Some(LayoutRestore {
                        hwnd,
                        thread,
                        current,
                        layout,
                    });
                    request_layout(hwnd, layout);
                    if GetKeyboardLayout(thread) != layout {
                        return Err("blender_requires_english_layout".into());
                    }
                }
                keys
            } else {
                let input = background::editor_input(initial_focus.unwrap_or(hwnd), action)?;
                if let Action::Type { text, .. } = input.as_ref() {
                    lengths.extend(text.chars().map(|c| c.len_utf16() * 2));
                }
                inputs(&input)?
            };
            let mut lengths = lengths.into_iter();
            for key in [VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN] {
                if GetAsyncKeyState(key.0.into()) < 0 {
                    return Err("modifier_held".into());
                }
            }
            if GetForegroundWindow() != hwnd || id(hwnd).1 != w.id {
                return Err("not_foreground".into());
            }
            // Keep each Unicode scalar (including surrogate pairs) together.
            // Do not split a click, drag or chord across SendInput calls.
            let mut pending = events.as_slice();
            while !pending.is_empty() {
                check_buttons()?;
                if GetForegroundWindow() != hwnd || id(hwnd).1 != w.id {
                    return Err("not_foreground".into());
                }
                if let Some(focus) = initial_focus
                    && background::focus(hwnd)? != focus
                {
                    return Err("focus_window_mismatch".into());
                }
                let n = lengths.next().unwrap_or(pending.len());
                let (batch, rest) = pending.split_at(n);
                let sent = SendInput(batch, size_of::<INPUT>() as i32);
                if sent as usize != batch.len() {
                    let releases = cleanup(&batch[..sent as usize]);
                    if !releases.is_empty() {
                        SendInput(&releases, size_of::<INPUT>() as i32);
                    }
                    return Err(format!("send_input_partial: {sent}/{}", batch.len()));
                }
                pending = rest;
                if !pending.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            if restore.is_some() {
                // Let the target consume the final key before restoring its IME.
                std::thread::sleep(std::time::Duration::from_millis(30));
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

struct LayoutRestore {
    hwnd: HWND,
    thread: u32,
    current: HKL,
    layout: HKL,
}

fn request_layout(hwnd: HWND, layout: HKL) {
    unsafe {
        let _ = SendMessageTimeoutW(
            hwnd,
            WM_INPUTLANGCHANGEREQUEST,
            WPARAM(0),
            LPARAM(layout.0 as isize),
            SMTO_ABORTIFHUNG,
            300,
            None,
        );
    }
}

impl Drop for LayoutRestore {
    fn drop(&mut self) {
        unsafe {
            if GetWindowThreadProcessId(self.hwnd, None) == self.thread
                && GetKeyboardLayout(self.thread) == self.layout
            {
                request_layout(self.hwnd, self.current);
            }
        }
    }
}

fn layout_text(
    text: &str,
    caps: bool,
    lookup: impl Fn(u16) -> i16,
    lengths: &mut Vec<usize>,
) -> Result<Vec<INPUT>> {
    let mut events = Vec::new();
    for c in text.chars() {
        let unit = u16::try_from(c as u32).map_err(|_| "text_not_mappable")?;
        let mapping = lookup(unit);
        // Never turn text into a shortcut (Ctrl, Alt, AltGr) or an Enter/Tab.
        if c.is_control() || !(0..=0x1ff).contains(&mapping) {
            return Err("text_not_mappable".into());
        }
        let shift = (mapping & 0x100 != 0) ^ (caps && c.is_alphabetic());
        let key = VIRTUAL_KEY(mapping as u16 & 0xff);
        if shift {
            events.push(key_event(VK_SHIFT, false));
        }
        events.push(key_event(key, false));
        events.push(key_event(key, true));
        if shift {
            events.push(key_event(VK_SHIFT, true));
        }
        lengths.push(if shift { 4 } else { 2 });
    }
    Ok(events)
}

fn inputs(a: &Action) -> Result<Vec<INPUT>> {
    let mut events = vec![];
    match a {
        Action::Type { text, .. } => {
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
    fn only_click_through_layers_leave_the_screen_hit_stack() {
        assert!(passes_mouse_hits(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST
        ));
        assert!(!passes_mouse_hits(WS_EX_TOPMOST | WS_EX_LAYERED));
        assert!(!passes_mouse_hits(WS_EX_TRANSPARENT));
    }

    #[test]
    fn distinguish_missing_patterns_from_stale_elements() {
        use windows::core::{Error, HRESULT};
        assert_eq!(pattern::<()>(Err(Error::empty())), Ok(None));
        let stale = Error::from_hresult(HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32));
        let error = pattern::<()>(Err(stale)).unwrap_err();
        assert!(Desktop::skip_scan_error(&error));
        assert!(!Desktop::skip_scan_error("uia_press_unsupported"));
        assert!(!Desktop::skip_scan_error("access_denied"));
    }

    #[test]
    fn layout_typing_keeps_shift_balanced_and_rejects_shortcuts() {
        let mut lengths = Vec::new();
        let events = layout_text(
            "aA",
            false,
            |u| if u == 97 { 65 } else { 321 },
            &mut lengths,
        )
        .unwrap();
        assert_eq!(lengths, [2, 4]);
        assert_eq!(unsafe { events[2].Anonymous.ki.wVk }, VK_SHIFT);
        assert!(cleanup(&events).is_empty());
        for mapping in [-1, 0x241, 0x641] {
            assert!(layout_text("x", false, |_| mapping, &mut vec![]).is_err());
        }
        assert!(layout_text("\n", false, |_| 13, &mut vec![]).is_err());
        assert!(layout_text("😀", false, |_| 0, &mut vec![]).is_err());
    }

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
