//! Background editor verification, selection replacement and window-local Quartz routing.
use super::*;

pub(super) fn unique_focused_editor(nodes: &[Node]) -> Option<&str> {
    let mut focused = nodes.iter().filter(|n| n.focused == Some(true));
    let n = focused.next()?;
    (focused.next().is_none() && n.role == "AXTextArea" && n.enabled == Some(true) && !n.protected)
        .then_some(n.id.as_str())
}

// Inactive WebKit can report no AXFocusedUIElement on the application while
// its contenteditable still exposes AXFocused. Resolve that exact node again.
pub(super) fn background_web_editor(app: &Element, w: &Window) -> Result<Element> {
    let target = locate(w, false)?;
    if !target.focused || target.overlay.is_some() || app.flag("AXFrontmost") != Some(false) {
        return Err("focus_unavailable".into());
    }
    let desktop = Desktop::background()?;
    let tree = scan(&desktop, w, MAX_DEPTH)?;
    if tree.truncated {
        return Err("focus_unavailable".into());
    }
    let id = unique_focused_editor(&tree.nodes).ok_or("focus_unavailable")?;
    let editor = lookup(&desktop, w, id)?;
    if !editor.in_web_area()
        || editor.flag("AXFocused") != Some(true)
        || !matches!(app.copy_raw("AXFocusedUIElement"), Err(-25212))
    {
        return Err("focus_unavailable".into());
    }
    Ok(editor)
}

// Insert at the caret or replace the selection. Never overwrite AXValue or
// replay keystrokes when an AX write might already have taken effect.
pub(super) fn insert_text(w: &Window, text: &str) -> Result<bool> {
    let field = checked_focus(w, true)?;
    let role = field.text("AXRole");
    if !matches!(
        role.as_deref(),
        Some("AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField")
    ) || field.flag("AXEnabled") == Some(false)
    {
        return Ok(false);
    }
    // WebKit contenteditable can report AXSelectedText as settable and
    // acknowledge the write without changing the document. Choose keyboard
    // input before attempting a write, never after an ambiguous receipt.
    if role.as_deref() == Some("AXTextArea") && field.in_web_area() {
        return Ok(false);
    }
    let mut writable = 0;
    let name = CFString::new("AXSelectedText");
    let code = unsafe {
        AXUIElementIsAttributeSettable(
            field.0.as_CFTypeRef(),
            name.as_concrete_TypeRef(),
            &mut writable,
        )
    };
    if code != 0 || writable == 0 {
        return Ok(false);
    }
    let read = || field.attr("AXValue").and_then(string);
    let Some(before) = read() else {
        return Ok(false);
    };
    if checked_focus(w, true)?.0 != field.0 {
        return Err("focus_window_mismatch".into());
    }
    match field.set("AXSelectedText", CFString::new(text).as_CFTypeRef()) {
        0 => (),
        -25205 | -25206 | -25208 => return Ok(false),
        code => return Err(format!("ax_insert_failed: {code}")),
    }
    for attempt in 0..=20 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if let Some(after) = read()
            && after != before
            && after.contains(text)
        {
            return Ok(true);
        }
    }
    Err("ax_insert_unconfirmed: inspect the field before retrying".into())
}

// CGEventPostToPid skips WindowServer hit testing. Fields 91/92 alone
// don't deliver AppKit clicks. Field 51 and CGEventSetWindowLocation are
// undocumented. Resolve dynamically and fail closed before posting any event.
pub(super) fn route_pointer(event: &CGEvent, w: &Window) -> Result<()> {
    use foreign_types::ForeignType;
    const WINDOW_NUMBER: u32 = 51;
    let id = i64::from(window_number(w)?);
    let p = event.location();
    let local = CGPoint::new(p.x - f64::from(w.bounds.x), p.y - f64::from(w.bounds.y));
    type SetLocation = unsafe extern "C" fn(*mut c_void, CGPoint);
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"CGEventSetWindowLocation".as_ptr()) };
    if symbol.is_null() {
        return Err("background_pointer_unsupported".into());
    }
    // SAFETY: CoreGraphics takes a live CGEventRef and a CGPoint by value.
    unsafe {
        let set_location = std::mem::transmute::<*mut c_void, SetLocation>(symbol);
        set_location(event.as_ptr().cast(), local);
    }
    event.set_integer_value_field(WINDOW_NUMBER, id);
    // Quartz ignores the two mouse-only fields on scroll wheel events.
    if !matches!(event.get_type(), CGEventType::ScrollWheel) {
        event.set_integer_value_field(EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER, id);
        event.set_integer_value_field(
            EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            id,
        );
    }
    if event.get_integer_value_field(WINDOW_NUMBER) != id {
        return Err("background_pointer_unsupported".into());
    }
    Ok(())
}
