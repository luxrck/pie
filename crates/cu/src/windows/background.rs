//! Targeted Win32 messages only. Never activate, attach input queues or use SendInput.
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
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let thread = GetWindowThreadProcessId(root, None);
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
    let hwnd = gui_info(root)?.hwndFocus;
    if hwnd.0.is_null() {
        return Err("focus_unavailable".into());
    }
    Ok(hwnd)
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
    let name = window_class(hwnd);
    let class = name.strip_prefix("windowsforms10.").unwrap_or(&name);
    matches!(
        class.split('.').next(),
        Some("edit" | "richedit" | "richedit20w" | "richedit20wpt" | "richedit50w")
    )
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

struct KeyboardTarget {
    hwnd: HWND,
    edit_style: bool,
    // For virtual controls the HWND alone cannot detect an internal focus change.
    focused: Option<IUIAutomationElement>,
}

impl KeyboardTarget {
    fn resolve(desktop: &Desktop, root: HWND, pid: u32) -> Result<Self> {
        let hwnd = focus(root)?;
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
                focused: Some(el),
            })
        }
    }

    fn check(&self, root: HWND) -> Result<()> {
        if focus(root)? != self.hwnd {
            return Err("focus_window_mismatch".into());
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
        Action::Type { text } => Ok(text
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
) -> Result<&'static str> {
    let keyboard = matches!(action, Action::Type { .. } | Action::Key { .. })
        .then(|| KeyboardTarget::resolve(desktop, root, w.pid))
        .transpose()?;
    let (target, messages) = if let Some(k) = &keyboard {
        (k.hwnd, keyboard_messages(action)?)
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
    let mut held = Vec::new();
    for (i, (msg, wp, lp)) in messages.into_iter().enumerate() {
        let post = || {
            verify(root, target, w.pid)?;
            if let Some(k) = &keyboard {
                k.check(root)?;
            }
            unsafe { PostMessageW(Some(target), msg, WPARAM(wp), LPARAM(lp)) }
                .map_err(|e| format!("post_message_failed[{i}]: {e}"))
        };
        if let Err(e) = post() {
            // Release only keys actually posted, and only to the original child.
            for key in held.into_iter().rev() {
                if verify(root, target, w.pid).is_err() {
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
    if let Some(point) = navigation_click(action)
        && finish_navigation_click(desktop, w, root, target, point)
    {
        return Ok("post_message_navigation");
    }
    if let (Some(old), Action::Click { x, y, .. }) = (previous, action) {
        finish_editor_click(desktop, w, root, target, old, (*x, *y));
    }
    Ok("post_message")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_navigation_requires_a_plain_click_on_the_selected_row() {
        let click = |button, count, modifiers| Action::Click {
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
        let background = Control {
            background: true,
            frame: None,
        };
        for modifier in [Modifier::Alt, Modifier::Win] {
            let modifiers = vec![Modifier::Ctrl, modifier];
            for action in [
                Action::Click {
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
                Control::default().validate(Some("w"), &action).unwrap();
                assert_eq!(
                    background.validate(Some("w"), &action).unwrap_err(),
                    "background_modifier_unsupported"
                );
            }
        }
    }

    #[test]
    fn validate_entire_batch_before_first_dispatch() {
        let control = Control {
            background: true,
            frame: None,
        };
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
                control.act_many(Some("invalid"), &actions).unwrap_err(),
                format!("action[1]: {reason}")
            );
        }
    }

    #[test]
    fn unicode_and_key_release() {
        let input = keyboard_messages(&Action::Type {
            text: "😀".into()
        })
        .unwrap();
        assert_eq!(input, [(WM_CHAR, 0xd83d, 1), (WM_CHAR, 0xde00, 1)]);
        let key = keyboard_messages(&Action::Key { key: "left".into() }).unwrap();
        assert_eq!(key[0].0, WM_KEYDOWN);
        assert_eq!(key[1].0, WM_KEYUP);
        assert_eq!(key[1].2 as u32 & 0xc100_0000, 0xc100_0000);
    }
}
