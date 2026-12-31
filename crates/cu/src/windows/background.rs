//! Targeted Win32 messages only. Never take foreground focus, attach input queues or use SendInput.
use super::*;
use windows::Win32::{
    Foundation::WPARAM,
    Graphics::Gdi::ScreenToClient,
    System::SystemServices::{MK_CONTROL, MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MK_SHIFT},
};

// Only Ctrl and Shift have Win32 mouse flags. Posting separate modifier
// keys can silently turn a modified click into an ordinary one.
fn mouse_flags(action: &Action) -> Result<usize> {
    let mut flags = 0;
    if let Action::Click { modifiers, .. } | Action::Drag { modifiers, .. } = action {
        for modifier in modifiers {
            flags |= match modifier {
                Modifier::Ctrl => MK_CONTROL.0,
                Modifier::Shift => MK_SHIFT.0,
                _ => return Err("background_modifier_unsupported".into()),
            };
        }
    }
    Ok(flags as usize)
}

pub(crate) fn validate_background(action: &Action) -> Result<()> {
    match action {
        Action::Focus { .. } => Err("background_focus_unsupported".into()),
        Action::Key { key } if !chord(key)?.0.is_empty() => {
            Err("background_modifier_unsupported".into())
        }
        _ => mouse_flags(action).map(|_| ()),
    }
}

fn verify(root: HWND, target: HWND, pid: u32) -> Result<()> {
    unsafe {
        if target.0.is_null()
            || GetAncestor(target, GA_ROOT) != root
            || id(target).0 != pid
            || !IsWindowVisible(target).as_bool()
            || !IsWindowEnabled(target).as_bool()
        {
            return Err("background_target_unavailable".into());
        }
    }
    Ok(())
}

fn client(hwnd: HWND, (x, y): (i32, i32)) -> Result<POINT> {
    let mut p = POINT { x, y };
    unsafe { ScreenToClient(hwnd, &mut p) }
        .ok()
        .map_err(|_| "window_changed")?;
    Ok(p)
}

// Walk only the requested HWND's children, even when another app covers it.
fn hit(root: HWND, pid: u32, point: (i32, i32)) -> Result<HWND> {
    let mut hwnd = root;
    for _ in 0..=MAX_DEPTH {
        verify(root, hwnd, pid)?;
        let p = client(hwnd, point)?;
        let child =
            unsafe { ChildWindowFromPointEx(hwnd, p, CWP_SKIPINVISIBLE | CWP_SKIPTRANSPARENT) };
        if child.0.is_null() {
            return Err("outside_client".into());
        }
        if child == hwnd {
            return Ok(hwnd);
        }
        hwnd = child;
    }
    Err("background_target_unavailable".into())
}

// EnumWindows lists the frontmost windows first. Ignore other applications,
// but don't click through the target app's own dialog or floating panel.
fn check_path(stack: &[Window], target: &Window, path: &[(i32, i32)]) -> Result<()> {
    for w in stack.iter().filter(|w| w.pid == target.pid) {
        if w.id == target.id {
            return if w.bounds == target.bounds {
                Ok(())
            } else {
                Err("window_changed".into())
            };
        }
        if path.iter().any(|&(x, y)| w.bounds.contains(x, y)) {
            return Err("point_obscured".into());
        }
    }
    Err("window_changed".into())
}

fn packed(x: i32, y: i32) -> Result<isize> {
    let word = |n| {
        i16::try_from(n)
            .map(|v| v as u16 as isize)
            .map_err(|_| "coordinate_overflow")
    };
    Ok(word(x)? | (word(y)? << 16))
}

type Message = (u32, usize, isize);
fn pointer(hwnd: HWND, action: &Action) -> Result<Vec<Message>> {
    let mut path = action.points().into_iter().map(|pt| {
        let p = client(hwnd, pt)?;
        packed(p.x, p.y)
    });
    let start = path.next().ok_or("empty_path")??;
    let mods = mouse_flags(action)?;
    let mut events = vec![(WM_MOUSEMOVE, mods, start)];
    match action {
        Action::Move { .. } => (),
        Action::Scroll { x, y, dx, dy } => {
            // The preceding move uses client coordinates, wheel messages use screen coordinates.
            let pos = packed(*x, *y)?;
            for (msg, delta) in [(WM_MOUSEWHEEL, *dy), (WM_MOUSEHWHEEL, *dx)] {
                if delta != 0 {
                    events.push((msg, ((delta * 120) as u16 as usize) << 16, pos));
                }
            }
        }
        Action::Click { button, count, .. } => {
            let (down, double, up, flag) = match button {
                Button::Left => (WM_LBUTTONDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONUP, MK_LBUTTON),
                Button::Right => (WM_RBUTTONDOWN, WM_RBUTTONDBLCLK, WM_RBUTTONUP, MK_RBUTTON),
                Button::Middle => (WM_MBUTTONDOWN, WM_MBUTTONDBLCLK, WM_MBUTTONUP, MK_MBUTTON),
            };
            let dbl = unsafe { GetClassLongW(hwnd, GCL_STYLE) } & CS_DBLCLKS.0 != 0;
            for i in 0..*count {
                events.push((
                    if i == 1 && dbl { double } else { down },
                    mods | flag.0 as usize,
                    start,
                ));
                events.push((up, mods, start));
            }
        }
        Action::Drag { .. } => {
            let held = mods | MK_LBUTTON.0 as usize;
            events.push((WM_LBUTTONDOWN, held, start));
            let mut end = start;
            for p in path {
                end = p?;
                events.push((WM_MOUSEMOVE, held, end));
            }
            events.push((WM_LBUTTONUP, mods, end));
        }
        _ => return Err("invalid_action".into()),
    }
    Ok(events)
}

fn gui_info(root: HWND) -> Result<GUITHREADINFO> {
    thread_info(root, unsafe { GetWindowThreadProcessId(root, None) })
}

fn thread_info(root: HWND, thread: u32) -> Result<GUITHREADINFO> {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if thread == 0 || GetGUIThreadInfo(thread, &mut info).is_err() {
            return Err("focus_unavailable".into());
        }
        if !info.hwndFocus.0.is_null() && GetAncestor(info.hwndFocus, GA_ROOT) != root {
            return Err("focus_window_mismatch".into());
        }
    }
    Ok(info)
}

pub(super) fn focus(root: HWND) -> Result<HWND> {
    thread_focus(root, &mut Vec::new())?.ok_or_else(|| "focus_unavailable".into())
}

// Tree traversal already knows the editor HWND. Avoid enumerating all the
// descendants for every node, and preserve UIA evidence when neither queue
// has Win32 focus.
pub(super) fn editor_focused(hwnd: HWND) -> Result<Option<bool>> {
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    let info = gui_info(root)?;
    if !info.hwndFocus.0.is_null() {
        return Ok(Some(info.hwndFocus == hwnd));
    }
    let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    let focused = thread_info(root, tid)?.hwndFocus;
    Ok((!focused.0.is_null()).then_some(focused == hwnd))
}

fn window_threads(root: HWND) -> Vec<u32> {
    struct Threads {
        pid: u32,
        ids: Vec<u32>,
    }
    unsafe extern "system" fn collect(child: HWND, data: LPARAM) -> BOOL {
        let threads = unsafe { &mut *(data.0 as *mut Threads) };
        let mut pid = 0;
        let tid = unsafe { GetWindowThreadProcessId(child, Some(&mut pid)) };
        if pid == threads.pid
            && !threads.ids.contains(&tid)
            && unsafe { IsWindowVisible(child).as_bool() }
        {
            threads.ids.push(tid);
        }
        BOOL(1)
    }
    let mut threads = Threads {
        pid: 0,
        ids: Vec::new(),
    };
    unsafe {
        let tid = GetWindowThreadProcessId(root, Some(&mut threads.pid));
        threads.ids.push(tid);
        let _ = EnumChildWindows(
            Some(root),
            Some(collect),
            LPARAM((&raw mut threads) as isize),
        );
    }
    threads.ids
}

// A top-level window and its child controls can run on different GUI threads.
// Cache the thread list for one action only. Recheck focus for every message.
fn thread_focus(root: HWND, threads: &mut Vec<u32>) -> Result<Option<HWND>> {
    let info = gui_info(root)?;
    if !info.hwndFocus.0.is_null() {
        return Ok(Some(info.hwndFocus));
    }
    if !can_focus(root, &info) {
        return Err("focus_unavailable".into());
    }
    if threads.is_empty() {
        *threads = window_threads(root);
    }
    let mut target = None;
    for &tid in threads.iter().skip(1) {
        let hwnd = thread_info(root, tid)?.hwndFocus;
        if !hwnd.0.is_null() {
            if target.is_some_and(|previous| previous != hwnd) {
                return Err("focus_window_mismatch".into());
            }
            target = Some(hwnd);
        }
    }
    Ok(target)
}

// A native EDIT or RichEdit owns its input. A WebView or WPF host may
// represent many fields, including passwords, under a single focus HWND.
pub(super) fn window_class(hwnd: HWND) -> String {
    let mut buf = [0; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n as usize]).to_ascii_lowercase()
}

pub(super) fn word_document(hwnd: HWND, kind: UIA_CONTROLTYPE_ID) -> bool {
    kind == UIA_DocumentControlTypeId && window_class(hwnd) == "_wwg"
}

// A screenshot click can target a real editor missing from the UIA tree.
// Never infer focus for a virtual field from its shared host HWND.
pub fn editor_focus_at(w: &Window, x: i32, y: i32) -> Result<Option<bool>> {
    let _dpi = Dpi::enter()?;
    let root = handle(w)?;
    let child = hit(root, w.pid, (x, y))?;
    let editor = |hwnd| native_edit(hwnd) || window_class(hwnd) == "_wwg";
    if !editor(child) {
        return Ok(focus(root).ok().filter(|&h| editor(h)).map(|_| false));
    }
    // PostMessage returns before the receiver has handled the click.
    for _ in 0..8 {
        if focus(root).ok() == Some(child) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    verify(root, child, w.pid)?;
    Ok(Some(
        focus(root).ok() == Some(child) && hit(root, w.pid, (x, y))? == child,
    ))
}

pub(super) fn native_edit(hwnd: HWND) -> bool {
    edit_class(&window_class(hwnd))
}

fn edit_class(name: &str) -> bool {
    let class = name.strip_prefix("windowsforms10.").unwrap_or(name);
    matches!(
        class.split('.').next(),
        Some(
            "edit"
                | "richedit"
                | "richedit20w"
                | "richedit20wpt"
                | "richedit50w"
                | "richeditd2d"
                | "richeditd2dpt"
        )
    )
}

// WM_CHAR and Unicode SendInput both deliver characters. Do not synthesize
// VK_RETURN here: it can activate a default button or submit a message.
pub(super) fn editor_input(hwnd: HWND, action: &Action) -> Result<std::borrow::Cow<'_, Action>> {
    use std::borrow::Cow;
    let Action::Type { text, .. } = action else {
        return Ok(Cow::Borrowed(action));
    };
    if !text.contains(['\r', '\n']) {
        return Ok(Cow::Borrowed(action));
    }
    let class = window_class(hwnd);
    let separator = if class == "_wwg" {
        "\r"
    } else if edit_class(&class) {
        if unsafe { GetWindowLongW(hwnd, GWL_STYLE) } & ES_MULTILINE == 0 {
            return Err("multiline_unsupported".into());
        }
        // RichEdit ignores CR/LF character messages but accepts a Unicode
        // paragraph separator. Classic EDIT expands CR to a CRLF pair.
        if class.contains("richedit") {
            "\u{2029}"
        } else {
            "\r"
        }
    } else {
        return Ok(Cow::Borrowed(action));
    };
    Ok(Cow::Owned(Action::Type {
        node: None,
        text: text.replace("\r\n", "\n").replace(['\r', '\n'], separator),
    }))
}

pub(super) fn check_element(el: &IUIAutomationElement) -> Result<()> {
    unsafe {
        if el.CurrentIsPassword().map(|v| v.as_bool()).unwrap_or(true) {
            return Err("protected_node".into());
        }
        if !el.CurrentIsEnabled().is_ok_and(|v| v.as_bool()) {
            return Err("disabled_node".into());
        }
    }
    Ok(())
}

// Only remember directly addressable native editors. COM elements and text
// never cross calls. The point must still hit this exact child before reuse.
#[derive(Debug)]
pub(in crate::native) struct Editor {
    hwnd: usize,
    thread: u32,
    class: String,
    point: (i32, i32),
}

impl Editor {
    fn clicked(hwnd: HWND, point: (i32, i32)) -> Option<Self> {
        let class = window_class(hwnd);
        (edit_class(&class) || class == "_wwg").then(|| Self {
            hwnd: hwnd.0 as usize,
            thread: unsafe { GetWindowThreadProcessId(hwnd, None) },
            class,
            point,
        })
    }

    fn verify(&self, root: HWND, pid: u32) -> Result<HWND> {
        let hwnd = hit(root, pid, self.point)?;
        if hwnd.0 as usize != self.hwnd
            || window_class(hwnd) != self.class
            || unsafe { GetWindowThreadProcessId(hwnd, None) } != self.thread
        {
            return Err("input_target_changed".into());
        }
        Ok(hwnd)
    }
}

struct KeyboardTarget {
    hwnd: HWND,
    edit_style: bool,
    // A native editor can remain addressable after deactivation clears Win32 focus.
    require_thread_focus: bool,
    // Virtual controls and UIA-only focus need an element-level recheck.
    focused: Option<IUIAutomationElement>,
}

// Count protected and virtual fields too. Discarding them before choosing
// a target could redirect text intended for one field to its sibling.
fn select_editor(
    count: i32,
    typing: bool,
    clicked: Option<usize>,
    mut candidate: impl FnMut(i32) -> Result<(bool, usize)>,
) -> Result<(i32, bool)> {
    let mut selected = None;
    for i in 0..count {
        let (has_focus, hwnd) = candidate(i)?;
        if has_focus && clicked.is_some_and(|expected| expected != hwnd) {
            return Err("focus_window_mismatch".into());
        }
        let intended = clicked.map_or(count == 1, |expected| expected == hwnd);
        if has_focus || (typing && intended) {
            if selected.is_some() {
                return Err("focus_window_mismatch".into());
            }
            selected = Some((i, has_focus));
        }
    }
    selected.ok_or_else(|| "focus_unavailable".into())
}

impl KeyboardTarget {
    fn resolve(
        desktop: &Desktop,
        root: HWND,
        pid: u32,
        typing: bool,
        threads: &mut Vec<u32>,
        editor: Option<&Editor>,
    ) -> Result<Self> {
        let clicked = editor.map(|e| e.verify(root, pid)).transpose()?;
        let mut focus = thread_focus(root, threads)?;
        // A posted click may still be in the recipient's queue. Wait only for
        // a conflicting old focus, never replay the click or any text.
        if let Some(expected) = clicked {
            for _ in 0..4 {
                if focus.is_none_or(|hwnd| hwnd == expected) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
                focus = thread_focus(root, threads)?;
            }
        }
        let Some(hwnd) = focus else {
            return Self::editor(desktop, root, pid, typing, clicked);
        };
        if clicked.is_some_and(|expected| expected != hwnd) {
            return Err("focus_window_mismatch".into());
        }
        verify(root, hwnd, pid)?;
        let ui = &desktop.ui()?.automation;
        unsafe {
            let host = ui
                .ElementFromHandle(hwnd)
                .map_err(|_| "focus_unavailable")?;
            check_element(&host)?;
            if !IsWindowUnicode(hwnd).as_bool() {
                return Err("focus_unavailable".into());
            }
            let kind = host.CurrentControlType().map_err(|_| "focus_unavailable")?;
            let edit_style = native_edit(hwnd);
            let direct = host.CurrentNativeWindowHandle().ok() == Some(hwnd)
                && host.CurrentProcessId().ok() == Some(pid as i32);
            if clicked.is_some() && (!direct || !(edit_style || word_document(hwnd, kind))) {
                return Err("input_target_changed".into());
            }
            if typing && edit_style && GetWindowLongW(hwnd, GWL_STYLE) & ES_READONLY != 0 {
                return Err("readonly_node".into());
            }
            // Standard child controls keep thread-local focus even when their
            // application is inactive and UIA reports no global keyboard focus.
            if direct
                && (edit_style
                    || word_document(hwnd, kind)
                    || [
                        UIA_EditControlTypeId,
                        UIA_ListControlTypeId,
                        UIA_TreeControlTypeId,
                        UIA_ButtonControlTypeId,
                        UIA_CheckBoxControlTypeId,
                        UIA_RadioButtonControlTypeId,
                        UIA_SliderControlTypeId,
                        UIA_TabControlTypeId,
                    ]
                    .contains(&kind))
            {
                return Ok(Self {
                    hwnd,
                    edit_style: edit_style || kind == UIA_EditControlTypeId,
                    // Deactivation may clear focus during the UIA lookup.
                    // Only a revalidated direct text target survives that.
                    require_thread_focus: !typing || clicked.is_none(),
                    focused: None,
                });
            }
            let condition = ui
                .CreatePropertyCondition(UIA_HasKeyboardFocusPropertyId, &true.into())
                .map_err(|_| "focus_unavailable")?;
            let el = host
                .FindFirst(TreeScope_Descendants, &condition)
                .map_err(|_| "focus_unavailable")?;
            check_element(&el)?;
            // A cross-process UIA provider can describe a hosted web control.
            // Never redirect messages to a different native window.
            let native = el
                .CurrentNativeWindowHandle()
                .map_err(|_| "focus_unavailable")?;
            if !native.0.is_null() && native != hwnd {
                return Err("focus_window_mismatch".into());
            }
            Ok(Self {
                hwnd,
                edit_style,
                require_thread_focus: true,
                focused: Some(el),
            })
        }
    }

    fn editor(
        desktop: &Desktop,
        root: HWND,
        pid: u32,
        typing: bool,
        clicked: Option<HWND>,
    ) -> Result<Self> {
        let ui = &desktop.ui()?.automation;
        unsafe {
            let window = ui.ElementFromHandle(root).map_err(uia_error)?;
            check_element(&window)?;
            let kind = |id: UIA_CONTROLTYPE_ID| {
                ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &id.0.into())
                    .map_err(uia_error)
            };
            let condition = ui
                .CreateOrCondition(
                    &kind(UIA_EditControlTypeId)?,
                    &kind(UIA_DocumentControlTypeId)?,
                )
                .map_err(uia_error)?;
            let cache = ui.CreateCacheRequest().map_err(uia_error)?;
            cache
                .AddProperty(UIA_HasKeyboardFocusPropertyId)
                .map_err(uia_error)?;
            cache
                .AddProperty(UIA_NativeWindowHandlePropertyId)
                .map_err(uia_error)?;
            let editors = window
                .FindAllBuildCache(TreeScope_Descendants, &condition, &cache)
                .map_err(uia_error)?;
            let count = editors.Length().map_err(uia_error)?;
            let (index, focused) =
                select_editor(count, typing, clicked.map(|h| h.0 as usize), |i| {
                    let el = editors.GetElement(i).map_err(uia_error)?;
                    Ok((
                        el.CachedHasKeyboardFocus().map_err(uia_error)?.as_bool(),
                        el.CachedNativeWindowHandle().map_err(uia_error)?.0 as usize,
                    ))
                })?;
            let el = editors.GetElement(index).map_err(uia_error)?;
            check_element(&el)?;
            let hwnd = el.CurrentNativeWindowHandle().map_err(uia_error)?;
            verify(root, hwnd, pid)?;
            if el.CurrentProcessId().ok() != Some(pid as i32)
                || !el.CurrentIsKeyboardFocusable().is_ok_and(|v| v.as_bool())
                || !IsWindowUnicode(hwnd).as_bool()
                || clicked.is_some_and(|expected| expected != hwnd)
            {
                return Err("focus_unavailable".into());
            }
            let edit_style = native_edit(hwnd);
            if edit_style {
                if GetWindowLongW(hwnd, GWL_STYLE) & ES_READONLY != 0 {
                    return Err("focus_unavailable".into());
                }
            } else if clicked.is_none()
                || !word_document(hwnd, el.CurrentControlType().map_err(uia_error)?)
            {
                return Err("focus_unavailable".into());
            }
            Ok(Self {
                hwnd,
                edit_style,
                require_thread_focus: false,
                focused: (focused && (!typing || clicked.is_none())).then_some(el),
            })
        }
    }

    fn check(&self, root: HWND, threads: &mut Vec<u32>) -> Result<()> {
        match thread_focus(root, threads)? {
            Some(hwnd) if hwnd == self.hwnd => (),
            None if !self.require_thread_focus => (),
            _ => return Err("focus_window_mismatch".into()),
        }
        if self.edit_style && unsafe { GetWindowLongW(self.hwnd, GWL_STYLE) } & ES_PASSWORD != 0 {
            return Err("protected_node".into());
        }
        if let Some(el) = &self.focused {
            check_element(el)?;
            if !unsafe { el.CurrentHasKeyboardFocus() }.is_ok_and(|v| v.as_bool()) {
                return Err("focus_window_mismatch".into());
            }
        }
        Ok(())
    }
}

fn key_pair(key: VIRTUAL_KEY) -> [Message; 2] {
    let vk = key.0;
    let scan = unsafe { MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC_EX) };
    let flags = 1 | ((scan & 255) << 16) | (u32::from(extended_key(key)) << 24);
    [
        (WM_KEYDOWN, vk as usize, flags as isize),
        (WM_KEYUP, vk as usize, (flags | 0xc0000000) as isize),
    ]
}

fn keyboard_messages(action: &Action) -> Result<Vec<Message>> {
    match action {
        Action::Type { text, .. } => Ok(text
            .encode_utf16()
            .map(|u| (WM_CHAR, u as usize, 1))
            .collect()),
        Action::Key { key } => Ok(key_pair(virtual_key(chord(key)?.1)?).into()),
        _ => Err("invalid_action".into()),
    }
}

fn plain_click(action: &Action) -> bool {
    matches!(action, Action::Click { button: Button::Left, count: 1, modifiers, .. } if modifiers.is_empty())
}

// WM_NEXTDLGCTL belongs to the dialog manager. A generic parent (e.g.
// a browser host) is not necessarily a dialog, even if it contains edits.
fn containing_dialog(root: HWND, target: HWND, pid: u32) -> Option<HWND> {
    let thread = unsafe { GetWindowThreadProcessId(root, None) };
    let mut child = target;
    for _ in 0..MAX_DEPTH {
        if child == root || unsafe { GetWindowThreadProcessId(child, None) } != thread {
            break;
        }
        child = unsafe { GetAncestor(child, GA_PARENT) };
        verify(root, child, pid).ok()?;
        if window_class(child) == "#32770" {
            return (unsafe { GetWindowThreadProcessId(child, None) } == thread).then_some(child);
        }
    }
    None
}

fn direct_editor(desktop: &Desktop, target: HWND, pid: u32) -> Result<bool> {
    let ui = &desktop.ui()?.automation;
    unsafe {
        let el = ui.ElementFromHandle(target).map_err(uia_error)?;
        check_element(&el)?;
        let kind = el.CurrentControlType().map_err(uia_error)?;
        Ok(el.CurrentNativeWindowHandle().ok() == Some(target)
            && el.CurrentProcessId().ok() == Some(pid as i32)
            && (kind == UIA_EditControlTypeId || kind == UIA_DocumentControlTypeId)
            && el.CurrentIsKeyboardFocusable().is_ok_and(|v| v.as_bool()))
    }
}

// A background thread may have no active window, focus or caret after
// dismissing a popup. This is valid for a click, never for keyboard input.
fn can_focus(root: HWND, info: &GUITHREADINFO) -> bool {
    (info.hwndActive == root || info.hwndActive.0.is_null())
        && info.hwndCapture.0.is_null()
        && info.hwndMenuOwner.0.is_null()
}

fn still_pending(root: HWND, target: HWND, old: HWND, info: &GUITHREADINFO, native: bool) -> bool {
    can_focus(root, info)
        && info.hwndFocus == old
        && old != target
        && (info.hwndCaret == target
            || (native && (info.hwndCaret.0.is_null() || info.hwndCaret == old)))
}

// Request focus only through the clicked editor's own dialog. A native
// Edit/Word HWND has an unambiguous input target even without a caret.
// Other hosts must provide positive caret evidence. Never redirect keys.
fn finish_editor_click(
    desktop: &Desktop,
    w: &Window,
    root: HWND,
    target: HWND,
    before: GUITHREADINFO,
    point: (i32, i32),
) {
    let old = before.hwndFocus;
    if !can_focus(root, &before) || old == target {
        return;
    }
    let Some(dialog) = containing_dialog(root, target, w.pid) else {
        return;
    };
    let native = native_edit(target) || window_class(target) == "_wwg";
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        let Ok(info) = gui_info(root) else { return };
        if !can_focus(root, &info) || info.hwndFocus != old {
            return;
        }
        if !still_pending(root, target, old, &info, native) {
            continue;
        }
        // UIA may block. Revalidate the hit and thread state afterwards.
        if direct_editor(desktop, target, w.pid) == Ok(true)
            && handle(w) == Ok(root)
            && hit(root, w.pid, point) == Ok(target)
            && containing_dialog(root, target, w.pid) == Some(dialog)
            && gui_info(root).is_ok_and(|now| still_pending(root, target, old, &now, native))
        {
            let _ = unsafe {
                PostMessageW(
                    Some(dialog),
                    WM_NEXTDLGCTL,
                    WPARAM(target.0 as usize),
                    LPARAM(1),
                )
            };
        }
        return;
    }
}

// Explorer's namespace tree can select the row on a posted mouse down
// without navigating on mouse up. Only complete a verified row activation,
// never an expander, context click, edit control or modified selection.
fn navigation_click(action: &Action) -> Option<(i32, i32)> {
    match action {
        Action::Click {
            x,
            y,
            button: Button::Left,
            count: 1 | 2,
            modifiers,
            ..
        } if modifiers.is_empty() => Some((*x, *y)),
        _ => None,
    }
}

fn tree_selection(tree: HWND) -> Option<usize> {
    use windows::Win32::UI::Controls::{TVGN_CARET, TVM_GETEDITCONTROL, TVM_GETNEXTITEM};
    let query = |msg, param| unsafe {
        let mut out = 0;
        let ok = SendMessageTimeoutW(
            tree,
            msg,
            WPARAM(param),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            100,
            Some(&mut out),
        );
        (ok.0 != 0).then_some(out)
    };
    if query(TVM_GETEDITCONTROL, 0)? != 0 {
        return None;
    }
    query(TVM_GETNEXTITEM, TVGN_CARET as usize).filter(|v| *v != 0)
}

fn selected_row(desktop: &Desktop, tree: HWND, pid: u32) -> Option<Rect> {
    unsafe {
        let host = desktop.ui().ok()?.automation.ElementFromHandle(tree).ok()?;
        let selection = host
            .GetCurrentPatternAs::<IUIAutomationSelectionPattern>(UIA_SelectionPatternId)
            .ok()?;
        let items = selection.GetCurrentSelection().ok()?;
        if items.Length().ok()? != 1 {
            return None;
        }
        let row = items.GetElement(0).ok()?;
        if row.CurrentProcessId().ok()? != pid as i32
            || row.CurrentControlType().ok()? != UIA_TreeItemControlTypeId
            || row.CurrentIsOffscreen().ok()?.as_bool()
        {
            return None;
        }
        check_element(&row).ok()?;
        Some(rect(row.CurrentBoundingRectangle().ok()?))
    }
}

fn on_navigation_row(row: Rect, (x, y): (i32, i32)) -> bool {
    // The hit test separately bounds x to the tree's client area. UIA
    // exposes only the label, so allow its right-hand whitespace but
    // exclude expansion glyphs on the left.
    x >= row.x && row.contains(row.x, y)
}

fn finish_navigation_click(
    desktop: &Desktop,
    w: &Window,
    root: HWND,
    tree: HWND,
    point: (i32, i32),
) -> bool {
    if !w.app.eq_ignore_ascii_case("explorer")
        || window_class(root) != "cabinetwclass"
        || window_class(tree) != "systreeview32"
        || window_class(unsafe { GetAncestor(tree, GA_PARENT) }) != "namespacetreecontrol"
    {
        return false;
    }
    // Allow the queued button-up and Explorer's own navigation to run.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let Some(item) = tree_selection(tree) else {
        return false;
    };
    let Some(row) = selected_row(desktop, tree, w.pid) else {
        return false;
    };
    if !on_navigation_row(row, point)
        || window(root).as_ref() != Some(w)
        || hit(root, w.pid, point) != Ok(tree)
        || tree_selection(tree) != Some(item)
        || [
            VK_CONTROL, VK_MENU, VK_SHIFT, VK_LWIN, VK_RWIN, VK_LBUTTON, VK_RBUTTON,
        ]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0)
    {
        return false;
    }
    for (msg, wp, lp) in key_pair(VK_RETURN) {
        if unsafe { PostMessageW(Some(tree), msg, WPARAM(wp), LPARAM(lp)) }.is_err() {
            return false;
        }
    }
    true
}

pub(super) fn perform(
    desktop: &Desktop,
    w: &Window,
    root: HWND,
    action: &Action,
    input: &mut InputState,
    expected: Option<&IUIAutomationElement>,
) -> Result<&'static str> {
    let mut threads = Vec::new();
    let typing = matches!(action, Action::Type { .. });
    let ghost = w.app.eq_ignore_ascii_case("blender") && window_class(root) == "ghost_windowclass";
    if ghost && (typing || matches!(action, Action::Key { .. })) {
        return Err(
            "background_keyboard_unsupported: Blender requires --foreground for keyboard input"
                .into(),
        );
    }
    let keyboard = (typing || matches!(action, Action::Key { .. }))
        .then(|| {
            KeyboardTarget::resolve(
                desktop,
                root,
                w.pid,
                typing,
                &mut threads,
                input.editor.as_ref(),
            )
        })
        .transpose()?;
    let (target, messages) = if let Some(k) = &keyboard {
        if let Some(expected) = expected {
            // A virtual control may share its HWND with a different editor.
            let ui = &desktop.ui()?.automation;
            let actual = match &k.focused {
                Some(el) => el.clone(),
                None => unsafe { ui.ElementFromHandle(k.hwnd) }.map_err(uia_error)?,
            };
            if !unsafe { ui.CompareElements(expected, &actual) }.is_ok_and(|same| same.as_bool()) {
                return Err("input_target_changed".into());
            }
        }
        let input = editor_input(k.hwnd, action)?;
        (k.hwnd, keyboard_messages(&input)?)
    } else {
        let path = action.points();
        check_path(&windows()?, w, &path)?;
        let point = path.first().copied().ok_or("empty_path")?;
        let hwnd = hit(root, w.pid, point)?;
        (hwnd, pointer(hwnd, action)?)
    };
    let previous = if plain_click(action) {
        gui_info(root).ok()
    } else {
        None
    };
    handle(w)?;
    // An inactive Blender GHOST canvas processes hover but drops button events.
    // Bracket the batch with window-local notifications, not SetForegroundWindow.
    // Always balance them on failure unless the user has actually activated it.
    let notify = ghost
        && target == root
        && matches!(
            action,
            Action::Click { .. } | Action::Drag { .. } | Action::Scroll { .. }
        )
        && unsafe { GetForegroundWindow() } != root;
    let activate = |state: u32| {
        verify(root, root, w.pid)?;
        unsafe { PostMessageW(Some(root), WM_ACTIVATE, WPARAM(state as usize), LPARAM(0)) }
            .map_err(|e| format!("post_activation_failed: {e}"))
    };
    if notify {
        activate(WA_ACTIVE)?;
    }
    let sent = post_messages(
        root,
        target,
        w.pid,
        messages,
        keyboard.as_ref(),
        &mut threads,
    );
    if notify && unsafe { GetForegroundWindow() } != root {
        sent.and(activate(WA_INACTIVE))?;
    } else {
        sent?;
    }
    if let Some(point) = navigation_click(action)
        && finish_navigation_click(desktop, w, root, target, point)
    {
        return Ok("post_message_navigation");
    }
    if let (Some(old), Action::Click { x, y, .. }) = (previous, action) {
        finish_editor_click(desktop, w, root, target, old, (*x, *y));
        input.editor = Editor::clicked(target, (*x, *y));
    }
    Ok("post_message")
}

fn post_messages(
    root: HWND,
    target: HWND,
    pid: u32,
    messages: Vec<Message>,
    keyboard: Option<&KeyboardTarget>,
    threads: &mut Vec<u32>,
) -> Result<()> {
    let mut held = Vec::new();
    for (i, (msg, wp, lp)) in messages.into_iter().enumerate() {
        let mut post = || {
            verify(root, target, pid)?;
            if let Some(k) = keyboard {
                k.check(root, threads)?;
            }
            unsafe { PostMessageW(Some(target), msg, WPARAM(wp), LPARAM(lp)) }
                .map_err(|e| format!("post_message_failed[{i}]: {e}"))
        };
        if let Err(e) = post() {
            // Release only keys actually posted, and only to the original child.
            for key in held.into_iter().rev() {
                if verify(root, target, pid).is_err() {
                    break;
                }
                let (m, w, l) = key_pair(key)[1];
                let _ = unsafe { PostMessageW(Some(target), m, WPARAM(w), LPARAM(l)) };
            }
            return Err(e);
        }
        if msg == WM_KEYDOWN {
            held.push(VIRTUAL_KEY(wp as u16));
        } else if msg == WM_KEYUP {
            held.pop();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_editor_classes_include_direct2d_but_not_virtual_hosts() {
        for class in [
            "edit",
            "windowsforms10.richedit50w.app.0",
            "richeditd2d",
            "richeditd2dpt",
        ] {
            assert!(edit_class(class), "{class}");
        }
        for class in ["richedit_host", "chrome_renderwidgethosthwnd", "webview"] {
            assert!(!edit_class(class), "{class}");
        }
    }

    #[test]
    fn only_text_can_use_an_unfocused_single_editor() {
        assert_eq!(
            select_editor(1, true, None, |_| Ok((false, 1))),
            Ok((0, false))
        );
        assert!(select_editor(1, false, None, |_| Ok((false, 1))).is_err());
        for typing in [false, true] {
            assert!(select_editor(0, typing, None, |_| unreachable!()).is_err());
            assert!(select_editor(2, typing, None, |_| Ok((false, 1))).is_err());
            assert_eq!(
                select_editor(2, typing, None, |i| Ok((i == 1, 1))),
                Ok((1, true))
            );
            assert_eq!(
                select_editor(2, typing, None, |_| Ok((true, 1))).unwrap_err(),
                "focus_window_mismatch"
            );
            assert!(select_editor(1, typing, None, |_| Err("stale".into())).is_err());
        }
    }

    #[test]
    fn clicked_editor_disambiguates_text_but_cannot_override_focus() {
        let fields = |i: i32| Ok((false, i as usize + 10));
        assert_eq!(select_editor(2, true, Some(11), fields), Ok((1, false)));
        assert!(select_editor(2, false, Some(11), fields).is_err());
        assert!(select_editor(1, true, Some(11), fields).is_err());
        assert_eq!(
            select_editor(2, true, Some(11), |i| Ok((i == 0, i as usize + 10))).unwrap_err(),
            "focus_window_mismatch"
        );
    }

    #[test]
    fn explorer_navigation_requires_a_plain_click_on_the_selected_row() {
        let click = |button, count, modifiers| Action::Click {
            node: None,
            x: 78,
            y: 318,
            button,
            count,
            modifiers,
        };
        for count in [1, 2] {
            assert_eq!(
                navigation_click(&click(Button::Left, count, vec![])),
                Some((78, 318))
            );
        }
        for action in [
            click(Button::Right, 1, vec![]),
            click(Button::Middle, 1, vec![]),
            click(Button::Left, 1, vec![Modifier::Ctrl]),
            click(Button::Left, 2, vec![Modifier::Shift]),
            Action::Move { x: 78, y: 318 },
        ] {
            assert_eq!(navigation_click(&action), None);
        }
        let row = Rect {
            x: 61,
            y: 303,
            width: 27,
            height: 31,
        };
        assert!(on_navigation_row(row, (78, 318)));
        assert!(on_navigation_row(row, (100, 319)));
        assert!(!on_navigation_row(row, (40, 318)));
        assert!(!on_navigation_row(row, (78, 302)));
        assert!(!on_navigation_row(row, (78, 334)));
    }

    #[test]
    fn only_plain_clicks_can_request_dialog_focus() {
        let click = |button, count, modifiers| Action::Click {
            node: None,
            x: 12,
            y: 24,
            button,
            count,
            modifiers,
        };
        assert!(plain_click(&click(Button::Left, 1, vec![])));
        assert!(!plain_click(&click(Button::Right, 1, vec![])));
        assert!(!plain_click(&click(Button::Left, 2, vec![])));
        assert!(!plain_click(&click(Button::Left, 1, vec![Modifier::Shift])));
        assert!(!plain_click(&Action::Move { x: 12, y: 24 }));
    }

    #[test]
    fn caret_repair_requires_unchanged_focus_and_exact_caret_owner() {
        let hwnd = |id: usize| HWND(id as *mut _);
        let (root, old, target, other) = (hwnd(1), hwnd(2), hwnd(3), hwnd(4));
        let info = GUITHREADINFO {
            hwndActive: root,
            hwndFocus: old,
            hwndCaret: target,
            ..Default::default()
        };
        assert!(still_pending(root, target, old, &info, false));
        for changed in [
            GUITHREADINFO {
                hwndActive: other,
                ..info
            },
            GUITHREADINFO {
                hwndFocus: target,
                ..info
            },
            GUITHREADINFO {
                hwndFocus: other,
                ..info
            },
            GUITHREADINFO {
                hwndCaret: old,
                ..info
            },
            GUITHREADINFO {
                hwndCapture: target,
                ..info
            },
            GUITHREADINFO {
                hwndMenuOwner: other,
                ..info
            },
        ] {
            assert!(!still_pending(root, target, old, &changed, false));
        }
    }

    #[test]
    fn inactive_dialog_can_restore_native_focus_but_never_infer_virtual_focus() {
        let (root, target) = (HWND(1usize as *mut _), HWND(3usize as *mut _));
        let empty = GUITHREADINFO::default();
        assert!(still_pending(root, target, HWND::default(), &empty, true));
        assert!(!still_pending(root, target, HWND::default(), &empty, false));
        let other = HWND(4usize as *mut _);
        for busy in [
            GUITHREADINFO {
                hwndActive: other,
                ..empty
            },
            GUITHREADINFO {
                hwndFocus: other,
                ..empty
            },
            GUITHREADINFO {
                hwndCaret: other,
                ..empty
            },
            GUITHREADINFO {
                hwndCapture: target,
                ..empty
            },
            GUITHREADINFO {
                hwndMenuOwner: other,
                ..empty
            },
        ] {
            assert!(!still_pending(root, target, HWND::default(), &busy, true));
        }
    }

    #[test]
    fn same_app_overlay_blocks_intermediate_drag_points_only_when_above_target() {
        let target = Window {
            id: "1:2".into(),
            pid: 1,
            process_start: None,
            app: "Test".into(),
            title: String::new(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        };
        let mut cover = Window {
            id: "1:3".into(),
            bounds: Rect {
                x: 45,
                y: 0,
                width: 10,
                height: 100,
            },
            ..target.clone()
        };
        let path = Action::Drag {
            x1: 10,
            y1: 10,
            x2: 90,
            y2: 10,
            modifiers: vec![],
        }
        .points();
        let stack = [cover.clone(), target.clone()];
        assert_eq!(
            check_path(&stack, &target, &path).unwrap_err(),
            "point_obscured"
        );
        assert!(check_path(&[target.clone(), cover.clone()], &target, &path).is_ok());
        cover.pid = 2;
        assert!(check_path(&[cover, target.clone()], &target, &path).is_ok());
    }

    #[test]
    fn signed_wheel_coordinates_and_deltas() {
        let wheel = Action::Scroll {
            x: -2,
            y: -3,
            dx: 1,
            dy: -2,
        };
        let events = pointer(unsafe { GetDesktopWindow() }, &wheel).unwrap();
        assert_eq!(events[0].0, WM_MOUSEMOVE);
        let events = &events[1..];
        assert_eq!(
            events[0],
            (WM_MOUSEWHEEL, 0xff10_0000, 0xfffd_fffe_u32 as isize)
        );
        assert_eq!(events[1].0, WM_MOUSEHWHEEL);
        assert_eq!(events[1].1, 120 << 16);
        assert!(packed(32768, 0).is_err());
    }

    #[test]
    fn alt_and_win_are_foreground_only_for_mouse_actions() {
        let background = Control::new(true);
        for modifier in [Modifier::Alt, Modifier::Win] {
            let modifiers = vec![Modifier::Ctrl, modifier];
            for action in [
                Action::Click {
                    node: None,
                    x: 0,
                    y: 0,
                    button: Button::Left,
                    count: 1,
                    modifiers: modifiers.clone(),
                },
                Action::Drag {
                    x1: 0,
                    y1: 0,
                    x2: 1,
                    y2: 1,
                    modifiers,
                },
            ] {
                Control::default()
                    .validate(Target::Window(Some("w")), &action)
                    .unwrap();
                assert_eq!(
                    background
                        .validate(Target::Window(Some("w")), &action)
                        .unwrap_err(),
                    "background_modifier_unsupported"
                );
            }
        }
    }

    #[test]
    fn validate_entire_batch_before_first_dispatch() {
        let control = Control::new(true);
        for (last, reason) in [
            (
                Action::Key {
                    key: "ctrl+a".into(),
                },
                "background_modifier_unsupported",
            ),
            (
                Action::Focus { node: "0".into() },
                "background_focus_unsupported",
            ),
        ] {
            let actions = [Action::Move { x: 0, y: 0 }, last];
            assert_eq!(
                control
                    .act(Target::Window(Some("invalid")), &actions)
                    .unwrap_err(),
                format!("action[1]: {reason}")
            );
        }
    }

    #[test]
    fn unicode_and_key_release() {
        let input = keyboard_messages(&Action::Type {
            node: None,
            text: "😀".into(),
        })
        .unwrap();
        assert_eq!(input, [(WM_CHAR, 0xd83d, 1), (WM_CHAR, 0xde00, 1)]);
        let key = keyboard_messages(&Action::Key { key: "left".into() }).unwrap();
        assert_eq!(key[0].0, WM_KEYDOWN);
        assert_eq!(key[1].0, WM_KEYUP);
        assert_eq!(key[1].2 as u32 & 0xc100_0000, 0xc100_0000);
    }
}
