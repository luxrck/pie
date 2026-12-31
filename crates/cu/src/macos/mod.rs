//! macOS Accessibility, Quartz and ScreenCaptureKit APIs.
use super::*;
mod accessibility;
mod apps;
pub(crate) use accessibility::Manual;
use accessibility::{highlighted, menus};
pub use accessibility::{privacy_masks, secure_fields};
mod background;
mod capture;
pub(super) mod cursor;
pub use apps::{application, installed, launch_app, open};
use background::{background_web_editor, insert_text, route_pointer};
pub(crate) use capture::Capture;
pub use capture::capture;
use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFType, CFTypeID, CFTypeRef, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use core_graphics::{
    event::{
        CGEvent, CGEventFlags as Flags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
        KeyCode, ScrollEventUnit,
    },
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::{CGPoint, CGRect, CGSize},
    window::*,
};
use objc2_app_kit::NSRunningApplication;
use std::ffi::c_void;

// AX references are CF objects. Create/Copy transfer one retain; Get values are borrowed.
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceFlagsState(state: i32) -> u64;
    fn AXIsProcessTrusted() -> bool;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyElementAtPosition(app: CFTypeRef, x: f32, y: f32, out: *mut CFTypeRef)
    -> i32;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementSetMessagingTimeout(el: CFTypeRef, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValue(el: CFTypeRef, name: CFStringRef, out: *mut CFTypeRef) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(
        el: CFTypeRef,
        keys: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> i32;
    fn AXUIElementIsAttributeSettable(el: CFTypeRef, name: CFStringRef, out: *mut u8) -> i32;
    fn AXUIElementSetAttributeValue(el: CFTypeRef, name: CFStringRef, value: CFTypeRef) -> i32;
    fn AXUIElementPerformAction(el: CFTypeRef, name: CFStringRef) -> i32;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueGetValue(val: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
}

pub fn display(anchor: Option<Rect>) -> Result<Window> {
    use core_graphics::display::CGDisplay;
    let mut screen = CGDisplay::main();
    if let Some(anchor) = anchor {
        let ids = CGDisplay::active_displays().map_err(|_| "display_unavailable")?;
        screen = ids
            .into_iter()
            .map(CGDisplay::new)
            .max_by_key(|d| {
                let b = d.bounds();
                anchor.overlap_area(rect(b.origin, b.size))
            })
            .ok_or("display_unavailable")?;
    }
    let b = screen.bounds();
    Ok(display_window(screen.id as usize, rect(b.origin, b.size)))
}

pub fn status() -> Status {
    Status {
        platform: "macos",
        supported: true,
        accessibility: Some(unsafe { AXIsProcessTrusted() }),
        input: Some(unsafe { CGPreflightPostEventAccess() }),
        screen_capture: Some(unsafe { CGPreflightScreenCaptureAccess() }),
        background: true,
    }
}

fn string(v: CFType) -> Option<String> {
    v.downcast::<CFString>().map(|s| s.to_string())
}
fn number(v: CFType) -> Option<i64> {
    v.downcast::<CFNumber>()?.to_i64()
}
fn rect(p: CGPoint, s: CGSize) -> Rect {
    Rect {
        x: p.x.round() as i32,
        y: p.y.round() as i32,
        width: s.width.round() as i32,
        height: s.height.round() as i32,
    }
}

fn process_start(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: proc_pidinfo initializes the entire struct on a full-size result.
    unsafe {
        if libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) != size
        {
            return None;
        }
        let info = info.assume_init();
        Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }
}

fn on_screen(all_layers: bool) -> Result<Vec<Window>> {
    layers(|level| all_layers || level == 0)
}

fn layers(include: impl Fn(i64) -> bool) -> Result<Vec<Window>> {
    let list = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        0,
    )
    .ok_or("window_list_unavailable")?;
    // Quartz returns a front-to-back array of CFDictionary values.
    let mut starts = std::collections::HashMap::new();
    Ok(list
        .iter()
        .filter_map(|entry| unsafe {
            let d: CFDictionary = CFDictionary::wrap_under_get_rule((*entry).cast());
            let get = |key: CFStringRef| {
                d.find(key.cast::<c_void>())
                    .map(|v| CFType::wrap_under_get_rule(*v))
            };
            if !include(number(get(kCGWindowLayer)?)?) {
                return None;
            }
            if get(kCGWindowAlpha)
                .and_then(|a| a.downcast::<CFNumber>())
                .and_then(|v| v.to_f64())
                .is_some_and(|a| a <= 0.)
            {
                return None;
            }
            let pid = number(get(kCGWindowOwnerPID)?)? as u32;
            let id = number(get(kCGWindowNumber)?)?;
            let r = CGRect::from_dict_representation(
                &get(kCGWindowBounds)?.downcast::<CFDictionary>()?,
            )?;
            let app = get(kCGWindowOwnerName).and_then(string).unwrap_or_default();
            let title = get(kCGWindowName)
                .and_then(string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| app.clone());
            Some(Window {
                id: format!("{pid}:{id}"),
                pid,
                process_start: *starts.entry(pid).or_insert_with(|| process_start(pid)),
                app,
                title,
                bounds: rect(r.origin, r.size),
            })
        })
        .collect())
}

pub fn windows() -> Result<Vec<Window>> {
    on_screen(false)
}

// The display stream excludes our cursor. The Dock and the system menu bar
// do not replace the target application's menu items either.
pub(super) fn covers() -> Result<Vec<Window>> {
    let mut windows = layers(|layer| layer > 0 && !matches!(layer, 20 | 24 | 25))?;
    let panel = panel_pid();
    windows.retain(|w| Some(w.pid) != panel && window_number(w).ok() != Some(cursor::window_id()));
    Ok(windows)
}

fn panel_pid() -> Option<u32> {
    std::env::var("PIE_DIVE_PANEL_PID").ok()?.parse().ok()
}

fn window_number(w: &Window) -> Result<u32> {
    w.id.split_once(':')
        .and_then(|(_, n)| n.parse().ok())
        .ok_or_else(|| "invalid_window".into())
}

pub struct Desktop {
    transient: std::cell::RefCell<Vec<Element>>,
    background: bool,
}
impl Desktop {
    pub fn background() -> Result<Self> {
        Ok(Self {
            background: true,
            transient: Default::default(),
        })
    }
}

pub struct Element(CFType);
impl Element {
    fn app(pid: u32) -> Result<Self> {
        if !unsafe { AXIsProcessTrusted() } {
            return Err("accessibility_permission_required".into());
        }
        let app = unsafe { AXUIElementCreateApplication(pid as i32) };
        if app.is_null() {
            return Err("app_unavailable".into());
        }
        unsafe {
            AXUIElementSetMessagingTimeout(app, 0.5);
            Ok(Self(CFType::wrap_under_create_rule(app)))
        }
    }
    fn checked(v: CFType) -> Option<Self> {
        (v.type_of() == unsafe { AXUIElementGetTypeID() }).then_some(Self(v))
    }
    fn copy_raw(&self, key: &str) -> std::result::Result<CFType, i32> {
        let mut out = std::ptr::null();
        let code = unsafe {
            AXUIElementCopyAttributeValue(
                self.0.as_CFTypeRef(),
                CFString::new(key).as_concrete_TypeRef(),
                &mut out,
            )
        };
        if code != 0 || out.is_null() {
            return Err(code);
        }
        Ok(unsafe { CFType::wrap_under_create_rule(out) })
    }
    fn copy(&self, key: &str) -> Result<Option<CFType>> {
        match self.copy_raw(key) {
            Ok(value) => Ok(Some(value)),
            // Unsupported attribute and no value are ordinary on leaf nodes.
            Err(-25205 | -25212) => Ok(None),
            Err(code) => Err(format!("ax_read_failed: {key} ({code})")),
        }
    }
    fn attr(&self, key: &str) -> Option<CFType> {
        self.copy(key).ok().flatten()
    }
    // AX errors for individual attributes are encoded as AXValue, so typed
    // conversions below discard them. Never include secrets in the batch.
    fn attributes<const N: usize>(&self, keys: [&str; N]) -> Result<[Option<CFType>; N]> {
        let names = CFArray::from_CFTypes(&keys.map(CFString::new));
        let mut raw = std::ptr::null();
        let code = unsafe {
            AXUIElementCopyMultipleAttributeValues(
                self.0.as_CFTypeRef(),
                names.as_concrete_TypeRef(),
                0,
                &mut raw,
            )
        };
        if code == 0 && !raw.is_null() {
            let items: CFArray = unsafe { CFArray::wrap_under_create_rule(raw) };
            if items.len() == N as isize {
                return Ok(std::array::from_fn(|i| {
                    let v = *items.get(i as isize)?;
                    if v.is_null() {
                        return None;
                    }
                    Some(unsafe { CFType::wrap_under_get_rule(v) })
                }));
            }
        }
        if matches!(code, -25202 | -25204 | -25211) {
            return Err(format!("ax_read_failed: attributes ({code})"));
        }
        Ok(keys.map(|key| self.attr(key)))
    }
    fn parent(&self) -> Option<Self> {
        self.attr("AXParent").and_then(Self::checked)
    }
    fn sheet_of(&self, root: &Self) -> bool {
        self.text("AXRole").as_deref() == Some("AXSheet")
            && self.attr("AXWindow").as_ref() == Some(&root.0)
            && self.attr("AXParent").as_ref() == Some(&root.0)
    }
    fn within(&self, ancestor: &Self) -> bool {
        if self.0 == ancestor.0 {
            return true;
        }
        let mut current = self.parent();
        for _ in 0..MAX_DEPTH {
            let Some(el) = current else { break };
            if el.0 == ancestor.0 {
                return true;
            }
            current = el.parent();
        }
        false
    }
    fn in_web_area(&self) -> bool {
        let mut current = self.parent();
        for _ in 0..MAX_DEPTH {
            let Some(el) = current else { break };
            match el.text("AXRole").as_deref() {
                Some("AXWebArea") => return true,
                Some("AXWindow" | "AXApplication") => break,
                _ => current = el.parent(),
            }
        }
        false
    }
    fn subrole(&self) -> Result<Option<String>> {
        Ok(self.copy("AXSubrole")?.and_then(string))
    }
    fn elements(&self, key: &str, max: usize) -> Result<Vec<Self>> {
        let Some(values) = self.copy(key)? else {
            return Ok(vec![]);
        };
        let a = values.downcast::<CFArray>().ok_or("invalid_ax_array")?;
        a.iter()
            .take(max)
            .map(|ptr| {
                Self::checked(unsafe { CFType::wrap_under_get_rule(*ptr) })
                    .ok_or_else(|| "invalid_ax_element".into())
            })
            .collect()
    }
    fn text(&self, key: &str) -> Option<String> {
        self.attr(key)
            .and_then(string)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(256).collect())
    }
    fn flag(&self, key: &str) -> Option<bool> {
        self.attr(key)?.downcast::<CFBoolean>().map(bool::from)
    }
    fn bounds(&self) -> Option<Rect> {
        let p = self.attr("AXPosition")?;
        let s = self.attr("AXSize")?;
        Self::decode_bounds(p, s)
    }
    fn decode_bounds(p: CFType, s: CFType) -> Option<Rect> {
        let mut point = CGPoint::new(0., 0.);
        let mut size = CGSize::new(0., 0.);
        // AXValueTypeCGPoint = 1 and AXValueTypeCGSize = 2. Reject mismatched types.
        unsafe {
            if p.type_of() != AXValueGetTypeID()
                || s.type_of() != AXValueGetTypeID()
                || AXValueGetValue(p.as_CFTypeRef(), 1, (&raw mut point).cast()) == 0
                || AXValueGetValue(s.as_CFTypeRef(), 2, (&raw mut size).cast()) == 0
            {
                return None;
            }
        }
        Some(rect(point, size))
    }
    fn set(&self, key: &str, value: CFTypeRef) -> i32 {
        unsafe {
            AXUIElementSetAttributeValue(
                self.0.as_CFTypeRef(),
                CFString::new(key).as_concrete_TypeRef(),
                value,
            )
        }
    }
}

struct Target {
    root: Element,
    // A sheet or transient editor owns the active controls while it is open.
    overlay: Option<Element>,
    focused: bool,
}

// Finder's inline rename editor is an app-level AXTextField in AXWindows.
// It has no AXWindow or AXFocusedWindow. Require the Finder main window,
// the actual focused editor and containment, never just a matching PID.
fn finder_editor(
    app: &Element,
    root: &Element,
    w: &Window,
    windows: &[Element],
) -> Option<Element> {
    let editor = Element::checked(app.attr("AXFocusedUIElement")?)?;
    if editor.text("AXRole")? != "AXTextField"
        || editor.flag("AXFocused") != Some(true)
        || app.attr("AXMainWindow")? != root.0
        || editor.attr("AXParent")? != app.0
        || !windows.iter().any(|el| el.0 == editor.0)
    {
        return None;
    }
    let owner = NSRunningApplication::runningApplicationWithProcessIdentifier(w.pid as i32)?;
    if owner.bundleIdentifier()?.to_string() != "com.apple.finder" {
        return None;
    }
    let r = editor.bounds()?;
    (r.width > 0
        && r.height > 0
        && w.bounds.contains(r.x, r.y)
        && w.bounds.contains(
            r.x.saturating_add(r.width - 1),
            r.y.saturating_add(r.height - 1),
        ))
    .then_some(editor)
}

// On macOS 27 Blender can expose every AXWindows item as the application
// itself. Restrict this case to one canvas. ScreenCaptureKit adds a separate
// "Window" sharing badge six points inside its top left during capture.
fn blender_canvas(w: &Window, ax_count: usize) -> Result<bool> {
    if !(1..=2).contains(&ax_count)
        || w.process_start.is_none()
        || !NSRunningApplication::runningApplicationWithProcessIdentifier(w.pid as i32)
            .and_then(|owner| owner.bundleIdentifier())
            .is_some_and(|id| id.to_string() == "org.blenderfoundation.blender")
    {
        return Ok(false);
    }
    Ok(single_canvas(w, ax_count, &windows()?))
}

fn single_canvas(w: &Window, ax_count: usize, stack: &[Window]) -> bool {
    let same_process = stack.iter().filter(|v| v.pid == w.pid);
    if !same_process
        .clone()
        .any(|v| v.id == w.id && v.process_start == w.process_start)
    {
        return false;
    }
    let mut others = same_process.filter(|v| v.id != w.id);
    let Some(badge) = others.next() else {
        return ax_count == 1;
    };
    let r = badge.bounds;
    others.next().is_none()
        && badge.title == "Window"
        && r.width == 66
        && r.height == 20
        && r.x == w.bounds.x.saturating_add(6)
        && r.y == w.bounds.y.saturating_add(6)
}

// A CG window number is not an AX identifier. Reject indistinguishable windows.
fn locate(w: &Window, foreground: bool) -> Result<Target> {
    let app = Element::app(w.pid)?;
    let ax_windows = app.elements("AXWindows", usize::MAX)?;
    let mut matches = ax_windows.iter().filter(|e| e.bounds() == Some(w.bounds));
    let root = match matches.next() {
        Some(root) => root,
        None if ax_windows.iter().all(|el| el.0 == app.0)
            && blender_canvas(w, ax_windows.len())? =>
        {
            &app
        }
        None => return Err("ax_window_not_found".into()),
    };
    if matches.next().is_some() {
        return Err("ambiguous_window".into());
    }
    let focus = app.copy("AXFocusedWindow")?.and_then(Element::checked);
    let on_root = focus.as_ref().is_some_and(|el| el.0 == root.0);
    let overlay = match focus {
        Some(ref el) if el.0 != root.0 && el.sheet_of(root) => focus,
        None => finder_editor(&app, root, w, &ax_windows),
        _ => None,
    };
    let focused = overlay.is_some() || on_root;
    if foreground && (!focused || app.flag("AXFrontmost") != Some(true)) {
        return Err("not_foreground".into());
    }
    let current = resolve(&w.id)?;
    if current.bounds != w.bounds || current.process_start != w.process_start {
        return Err("window_changed".into());
    }
    Ok(Target {
        root: Element(root.0.clone()),
        overlay,
        focused,
    })
}

// AXIdentifier is optional and often shared by siblings. Keep only recently
// focused handles and compare by CFEqual, including across sampler threads.
struct FocusKeys {
    entries: std::collections::VecDeque<(u64, CFType)>,
    next: u64,
}
// SAFETY: the entries are retained immutable AXUIElement references, never
// AppKit views. All comparisons and retain/release operations are serialized.
unsafe impl Send for FocusKeys {}

fn focus_key(el: &Element) -> String {
    static KEYS: std::sync::Mutex<FocusKeys> = std::sync::Mutex::new(FocusKeys {
        entries: std::collections::VecDeque::new(),
        next: 0,
    });
    let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((id, _)) = keys.entries.iter().find(|(_, other)| el.0 == *other) {
        return format!("ax:{id}");
    }
    if keys.entries.len() >= 64 {
        keys.entries.pop_front();
    }
    keys.next += 1;
    let id = keys.next;
    keys.entries.push_back((id, el.0.clone()));
    format!("ax:{id}")
}

fn live_target(w: &Window) -> Result<Window> {
    let current = resolve(&w.id)?;
    if w.process_start.is_none() || !w.same_target(&current) {
        return Err("window_changed".into());
    }
    Ok(current)
}

// Fast path only for an unambiguous native control. Sheets, inline editors
// and WebKit need the normal tree comparison, including the clicked region.
fn direct_focus(w: &Window) -> Result<Option<Element>> {
    live_target(w)?;
    let app = Element::app(w.pid)?;
    if !menus(w, &app).is_empty() {
        return Ok(None);
    }
    let Some(focused) = app.copy("AXFocusedUIElement")?.and_then(Element::checked) else {
        return Ok(None);
    };
    let target = locate(w, false)?;
    if !target.focused
        || target.overlay.is_some()
        || focused.attr("AXWindow").as_ref() != Some(&target.root.0)
    {
        return Ok(None);
    }
    let role = focused.text("AXRole").ok_or("focus_unavailable")?;
    if role == "AXSecureTextField" || focused.subrole()?.as_deref() == Some("AXSecureTextField") {
        return Err("protected_node".into());
    }
    if focused.flag("AXEnabled") == Some(false) {
        return Err("disabled_node".into());
    }
    if !matches!(
        role.as_str(),
        "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox"
    ) || focused.in_web_area()
        || focused.flag("AXFocused") != Some(true)
    {
        return Ok(None);
    }
    Ok(Some(focused))
}

pub fn input_focus(w: &Window) -> Result<Option<String>> {
    Ok(direct_focus(w)?.as_ref().map(focus_key))
}

fn hit_test(w: &Window, x: i32, y: i32) -> Result<Option<Element>> {
    let app = Element::app(w.pid)?;
    let mut raw = std::ptr::null();
    // SAFETY: a successful AX hit test gives us a retained element.
    let code = unsafe {
        AXUIElementCopyElementAtPosition(app.0.as_CFTypeRef(), x as f32, y as f32, &mut raw)
    };
    if code != 0 || raw.is_null() {
        return Ok(None);
    }
    let hit = Element(unsafe { CFType::wrap_under_create_rule(raw) });
    Ok(Some(hit))
}

// Bind the intended field before posting a click. The old field may still
// have focus when the event is posted, even when both share one AXWindow.
#[derive(Debug)]
pub(super) struct Editor {
    key: String,
    x: i32,
    y: i32,
}

impl Editor {
    fn clicked(w: &Window, x: i32, y: i32) -> Option<Self> {
        let field = hit_test(w, x, y).ok()??;
        if !matches!(
            field.text("AXRole").as_deref(),
            Some("AXTextField" | "AXSearchField" | "AXComboBox" | "AXTextArea")
        ) || field.subrole().ok()?.as_deref() == Some("AXSecureTextField")
            || field.flag("AXEnabled") == Some(false)
            || !field.bounds()?.contains(x, y)
            || field.in_web_area()
        {
            return None;
        }
        let target = locate(w, false).ok()?;
        if target.overlay.is_some() || field.attr("AXWindow")? != target.root.0 {
            return None;
        }
        Some(Self {
            key: focus_key(&field),
            x,
            y,
        })
    }

    fn verify(&self, w: &Window, field: &Element) -> Result<()> {
        if focus_key(field) != self.key || field.flag("AXFocused") != Some(true) {
            return Err("focus_window_mismatch".into());
        }
        if !field.bounds().is_some_and(|r| r.contains(self.x, self.y))
            || !hit_test(w, self.x, self.y)?.is_some_and(|hit| hit.0 == field.0)
        {
            return Err("input_target_changed".into());
        }
        Ok(())
    }
}

pub fn editor_focus_at(w: &Window, x: i32, y: i32) -> Result<Option<bool>> {
    let Some(field) = direct_focus(w)? else {
        return Ok(None);
    };
    let Some(hit) = hit_test(w, x, y)? else {
        return Ok(None);
    };
    if hit.0 == field.0 && field.bounds().is_some_and(|r| r.contains(x, y)) {
        return Ok(Some(true));
    }
    if matches!(
        hit.text("AXRole").as_deref(),
        Some(
            "AXTextField"
                | "AXTextArea"
                | "AXSearchField"
                | "AXComboBox"
                | "AXSecureTextField"
                | "AXWebArea"
        )
    ) {
        return Ok(Some(false));
    }
    Ok(None)
}

pub fn activate_window(w: &Window) -> Result<()> {
    // A newly launched window can still be animating. Activation binds
    // identity only. All subsequent mapped input checks exact geometry.
    let current = resolve(&w.id)?;
    if w.process_start.is_none()
        || current.pid != w.pid
        || current.process_start != w.process_start
        || current.app != w.app
    {
        return Err("window_changed".into());
    }
    let w = current;
    let target = locate(&w, false)?;
    let app = Element::app(w.pid)?;
    if app.flag("AXFrontmost") != Some(true) {
        app.set("AXFrontmost", CFBoolean::true_value().as_CFTypeRef());
    }
    if !target.focused || windows()?.iter().find(|v| v.pid == w.pid) != Some(&w) {
        target
            .root
            .set("AXMain", CFBoolean::true_value().as_CFTypeRef());
        // SAFETY: the AX window and action string stay alive through the call.
        unsafe {
            AXUIElementPerformAction(
                target.root.0.as_CFTypeRef(),
                CFString::new("AXRaise").as_concrete_TypeRef(),
            );
        }
    }
    for _ in 0..30 {
        if let Some(live) = windows()?.into_iter().find(|v| v.pid == w.pid)
            && live.id == w.id
            && live.process_start == w.process_start
            && locate(&live, true).is_ok()
        {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    Err("foreground_activation_denied".into())
}

pub(super) fn foreground_act(
    w: &Window,
    action: &Action,
    input: &mut InputState,
) -> Result<Receipt> {
    let live = live_target(w)?;
    input.execute(&Desktop::connect()?, &live, action)
}

impl Backend for Desktop {
    type Element = Element;
    fn connect() -> Result<Self> {
        Ok(Self {
            background: false,
            transient: Default::default(),
        })
    }
    fn root(&self, w: &Window) -> Result<Element> {
        let target = locate(w, false)?;
        Ok(target.overlay.unwrap_or(target.root))
    }
    fn skip_scan_error(error: &str) -> bool {
        matches!(error, "ax_role_unavailable" | "foreign_element")
            || (error.starts_with("ax_read_failed: ")
                && [" (-25200)", " (-25202)", " (-25204)"]
                    .iter()
                    .any(|code| error.ends_with(code)))
    }
    fn read(&self, w: &Window, el: &Element) -> Result<Node> {
        if !el.owned(w) {
            return Err("foreign_element".into());
        }
        let [role, subrole, pos, size, enabled, focused] = el.attributes([
            "AXRole",
            "AXSubrole",
            "AXPosition",
            "AXSize",
            "AXEnabled",
            "AXFocused",
        ])?;
        let role = role.and_then(string).ok_or("ax_role_unavailable")?;
        // AX errors inside a batch look like missing values. An ambiguous
        // field must be checked separately before reading any of its text.
        let subrole = match subrole.and_then(string) {
            Some(subrole) => Some(subrole),
            None if !matches!(
                role.as_str(),
                "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
            ) =>
            {
                None
            }
            None => match el.subrole() {
                Ok(role) => role,
                Err(e) if Self::skip_scan_error(&e) => Some("AXSecureTextField".into()),
                Err(e) => return Err(e),
            },
        };
        let protected =
            subrole.as_deref() == Some("AXSecureTextField") || role == "AXSecureTextField";
        let flag = |v: CFType| v.downcast::<CFBoolean>().map(bool::from);
        let mut n = Node {
            role,
            subrole,
            protected,
            bounds: pos
                .zip(size)
                .and_then(|(p, s)| Element::decode_bounds(p, s)),
            enabled: enabled.and_then(flag),
            focused: focused.and_then(flag),
            ..Default::default()
        };
        if n.focused == Some(true) && !protected {
            n.focus_key = Some(focus_key(el));
        }
        if !protected {
            let [id, title, description, placeholder, help, value] = el.attributes([
                "AXIdentifier",
                "AXTitle",
                "AXDescription",
                "AXPlaceholderValue",
                "AXHelp",
                "AXValue",
            ])?;
            let text = |v: CFType| {
                string(v)
                    .filter(|v| !v.is_empty())
                    .map(|v| v.chars().take(256).collect::<String>())
            };
            n.native_id = id.and_then(text).unwrap_or_default();
            n.name = title.and_then(text).unwrap_or_default();
            n.description = description.and_then(text).unwrap_or_default();
            n.placeholder = placeholder.and_then(text).unwrap_or_default();
            if n.name.is_empty() {
                n.name = if n.description.is_empty() {
                    n.placeholder.clone()
                } else {
                    n.description.clone()
                };
            }
            n.help = help.and_then(text).unwrap_or_default();
            if n.role == "AXMenuItem"
                && (el.flag("AXSelected") == Some(true)
                    || el
                        .parent()
                        .and_then(|menu| menu.elements("AXSelectedChildren", 1).ok()?.pop())
                        .is_some_and(|item| item.0 == el.0))
            {
                n.focused = Some(true);
            }
            n.value = value.and_then(|v| {
                if let Some(s) = v.downcast::<CFString>() {
                    Some(s.to_string().chars().take(256).collect())
                } else if let Some(b) = v.downcast::<CFBoolean>() {
                    Some(bool::from(b).to_string())
                } else {
                    number(v).map(|v| v.to_string())
                }
            });
        }
        Ok(n)
    }
    fn children(&self, el: &Element, max: usize) -> Result<Vec<Element>> {
        let roots = self.transient.borrow();
        let mut children = el.elements("AXChildren", max + roots.len())?;
        children.retain(|c| !roots.iter().any(|r| r.0 == c.0));
        children.truncate(max);
        Ok(children)
    }
    fn branches(&self, w: &Window, el: &Element, max: usize) -> Result<Vec<Element>> {
        self.roots(w, el, max)
    }
    fn perform(
        &self,
        w: &Window,
        el: Option<&Element>,
        a: &Action,
        input: &mut InputState,
    ) -> Result<&'static str> {
        if let Some(el) = el.filter(|_| a.target().is_some()) {
            let target = locate(w, !self.background)?;
            let belongs = match target.overlay {
                Some(ref overlay) => el.within(overlay),
                None => {
                    el.0 == target.root.0 || el.attr("AXWindow").as_ref() == Some(&target.root.0)
                }
            };
            let active_menus = if target.focused {
                menus(w, &Element::app(w.pid)?)
            } else {
                Vec::new()
            };
            let allowed = if active_menus.is_empty() {
                belongs
            } else {
                active_menus.iter().any(|m| el.within(m))
            };
            if !allowed {
                return Err("node_window_changed".into());
            }
            let code = match a {
                Action::Press { .. } => unsafe {
                    AXUIElementPerformAction(
                        el.0.as_CFTypeRef(),
                        CFString::new("AXPress").as_concrete_TypeRef(),
                    )
                },
                Action::Focus { .. } => el.set("AXFocused", CFBoolean::true_value().as_CFTypeRef()),
                _ => return Err("invalid_action".into()),
            };
            // Only explicit unsupported results permit the caller to choose
            // another action. A timeout may mean the press already happened.
            if matches!(a, Action::Press { .. }) && matches!(code, -25205 | -25206) {
                return Err("ax_press_unsupported".into());
            }
            if code != 0 {
                return Err(format!("ax_action_failed: {code}"));
            }
            return Ok(if self.background {
                "ax_background"
            } else {
                "ax"
            });
        }
        let focus = || -> Result<(Element, String)> {
            let (field, role) = checked_focus(w, self.background)?;
            if el.is_some_and(|expected| expected.0 != field.0) {
                return Err("input_target_changed".into());
            }
            if let Some(editor) = &input.editor {
                editor.verify(w, &field)?;
            }
            if let Action::Type { text, .. } = a {
                if role == "AXMenu" {
                    return Err("menu_open".into());
                }
                check_text(&role, text)?;
            }
            Ok((field, role))
        };
        let mut original = None;
        if self.background
            && let Action::Type { text, .. } = a
        {
            let (field, role) = focus()?;
            if insert_text(w, &field, &role, text)? {
                return Ok("ax_insert");
            }
            original = Some(field);
        }
        if !unsafe { CGPreflightPostEventAccess() } {
            return Err("input_permission_required".into());
        }
        let mut destination = w.clone();
        if !self.background
            && (Element::app(w.pid)?.flag("AXFrontmost") != Some(true)
                || !windows()?
                    .iter()
                    .find(|v| v.pid == w.pid)
                    .is_some_and(|v| w.same_target(v)))
        {
            return Err("not_foreground".into());
        }
        if matches!(a, Action::Key { .. } | Action::Type { .. }) {
            let (focused, _) = focus()?;
            if original.is_some_and(|field| field.0 != focused.0) {
                return Err("focus_window_mismatch".into());
            }
        } else {
            let mut stack = on_screen(true)?;
            // Other applications may cover a background target. A sheet or
            // another window of the target app must still block this point.
            if self.background {
                stack.retain(|v| v.pid == w.pid);
            }
            for (x, y) in a.points() {
                if check_point(&stack, w, x, y).is_err() {
                    // An open AppKit menu may be a separate Quartz surface.
                    // Route only a hit verified as this window's own AX menu.
                    let front = stack
                        .iter()
                        .find(|v| v.bounds.contains(x, y))
                        .ok_or("point_obscured")?;
                    if front.pid != w.pid
                        || front.process_start != w.process_start
                        || !matches!(a, Action::Click { .. } | Action::Move { .. })
                        || accessibility::menu_at(w, x, y).is_none()
                    {
                        return Err("point_obscured".into());
                    }
                    destination = front.clone();
                }
            }
        }
        let events = plan_for(a, self.background.then_some(&destination))?;
        let mask = Flags::CGEventFlagCommand
            | Flags::CGEventFlagControl
            | Flags::CGEventFlagShift
            | Flags::CGEventFlagAlternate;
        if !self.background
            && unsafe { CGEventSourceFlagsState(CGEventSourceStateID::HIDSystemState as i32) }
                & mask.bits()
                != 0
        {
            return Err("modifier_held".into());
        }
        if let Action::Click {
            x,
            y,
            button: Button::Left,
            ..
        } = a
        {
            input.editor = Editor::clicked(w, *x, *y);
        }
        for e in events {
            if self.background {
                e.post_to_pid(w.pid as i32);
            } else {
                e.post(CGEventTapLocation::HID);
            }
            if matches!(e.get_type(), CGEventType::LeftMouseDragged) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        // A one-shot CLI may otherwise exit before WindowServer drains
        // process-directed events. This is not a delivery acknowledgement.
        Ok(if self.background {
            std::thread::sleep(std::time::Duration::from_millis(35));
            "cg_event_pid"
        } else {
            "cg_event"
        })
    }
}

// Keyboard events are addressed to a PID, not a window. Never assume that
// an arbitrary window in that process owns its keyboard focus.
fn checked_focus(w: &Window, background: bool) -> Result<(Element, String)> {
    let app = Element::app(w.pid)?;
    let target = locate(w, !background)?;
    if !target.focused {
        return Err("window_changed".into());
    }
    if let Some(menu) = menus(w, &app).first() {
        let item = highlighted(menu).unwrap_or_else(|| Element(menu.0.clone()));
        if !item.owned(w) {
            return Err("foreign_element".into());
        }
        return Ok((item, "AXMenu".into()));
    }
    let focused = match app.copy_raw("AXFocusedUIElement") {
        Ok(value) => Element::checked(value).ok_or("focus_unavailable")?,
        // Only kAXErrorNoValue permits an independent lookup, never a timeout.
        Err(-25212) if background => background_web_editor(&app, w)?,
        Err(_) => return Err("focus_unavailable".into()),
    };
    let role = focused.text("AXRole").ok_or("focus_unavailable")?;
    if role == "AXSecureTextField" || focused.subrole()?.as_deref() == Some("AXSecureTextField") {
        return Err("protected_node".into());
    }
    if focused.flag("AXEnabled") == Some(false) {
        return Err("disabled_node".into());
    }
    if !focused.owned(w) {
        return Err("foreign_element".into());
    }
    if let Some(overlay) = target.overlay {
        if !focused.within(&overlay) {
            return Err("focus_window_mismatch".into());
        }
    } else if background
        && focused.0 != target.root.0
        && focused.attr("AXWindow").as_ref() != Some(&target.root.0)
    {
        return Err("focus_window_mismatch".into());
    }
    Ok((focused, role))
}

fn check_text(role: &str, text: &str) -> Result<()> {
    if matches!(role, "AXTextField" | "AXSearchField" | "AXComboBox") && text.contains(['\r', '\n'])
    {
        return Err("multiline_unsupported".into());
    }
    Ok(())
}

// Include floating panels and higher layers in the hit test. A conservative
// refusal is preferable to routing the click to a covering application.
fn check_point(stack: &[Window], target: &Window, x: i32, y: i32) -> Result<()> {
    match stack.iter().find(|w| w.bounds.contains(x, y)) {
        Some(w)
            if w.id == target.id
                && w.process_start == target.process_start
                && w.bounds == target.bounds =>
        {
            Ok(())
        }
        _ => Err("point_obscured".into()),
    }
}

// TIS is main-thread-only. IPython refreshes before handing a key to
// the capture worker. A worker never synchronously waits for the main queue.
#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: CFStringRef;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> CFTypeRef;
    fn TISGetInputSourceProperty(source: CFTypeRef, key: CFStringRef) -> CFTypeRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const u8,
        key: u16,
        action: u16,
        modifiers: u32,
        keyboard_type: u32,
        options: u32,
        dead: *mut u32,
        max: usize,
        len: *mut usize,
        chars: *mut u16,
    ) -> i32;
}

type Layout = std::collections::BTreeMap<u8, (u16, u32)>;
static KEYS: std::sync::RwLock<Layout> = std::sync::RwLock::new(Layout::new());

fn add_layout(keys: &mut Layout, mut translate: impl FnMut(u16, u32) -> Option<u8>) {
    for layer in [0, 2, 8, 10] {
        // Carbon Shift and Option flags, shifted right eight bits
        for code in (0..=50).chain([93, 94]) {
            if let Some(c) = translate(code, layer)
                && c.is_ascii_alphanumeric()
            {
                keys.entry(c.to_ascii_lowercase()).or_insert((code, layer));
            }
        }
    }
}

pub fn refresh_keyboard_layout() {
    use core_foundation::data::CFData;
    if unsafe { libc::pthread_main_np() } == 0 {
        return;
    }
    let mut keys = Layout::new();
    // SAFETY: copied TIS sources own their layout data throughout translation.
    // UCKeyTranslate writes at most four UTF-16 units into our stack buffer.
    unsafe {
        let kind = u32::from(LMGetKbdType());
        for get in [
            TISCopyCurrentKeyboardLayoutInputSource as unsafe extern "C" fn() -> CFTypeRef,
            TISCopyCurrentASCIICapableKeyboardLayoutInputSource,
        ] {
            let source = get();
            if source.is_null() {
                continue;
            }
            let source = CFType::wrap_under_create_rule(source);
            let raw =
                TISGetInputSourceProperty(source.as_CFTypeRef(), kTISPropertyUnicodeKeyLayoutData);
            if raw.is_null() {
                continue;
            }
            let Some(data) = CFType::wrap_under_get_rule(raw).downcast::<CFData>() else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            add_layout(&mut keys, |key, flags| {
                let mut units = [0u16; 4];
                let mut len = 0;
                let mut dead = 0;
                let status = UCKeyTranslate(
                    data.bytes().as_ptr(),
                    key,
                    0,
                    flags,
                    kind,
                    1,
                    &mut dead,
                    units.len(),
                    &mut len,
                    units.as_mut_ptr(),
                );
                (status == 0 && len == 1)
                    .then(|| u8::try_from(units[0]).ok())
                    .flatten()
            });
            if keys.len() == 36 {
                break;
            }
        }
    }
    *KEYS.write().unwrap_or_else(|e| e.into_inner()) = keys;
}

fn keycode(key: &str, mods: &mut Vec<Modifier>) -> Result<u16> {
    Ok(match key {
        "enter" => KeyCode::RETURN,
        "escape" => KeyCode::ESCAPE,
        "tab" => KeyCode::TAB,
        "space" => KeyCode::SPACE,
        "backspace" => KeyCode::DELETE,
        "delete" => KeyCode::FORWARD_DELETE,
        "left" => KeyCode::LEFT_ARROW,
        "right" => KeyCode::RIGHT_ARROW,
        "up" => KeyCode::UP_ARROW,
        "down" => KeyCode::DOWN_ARROW,
        "home" => KeyCode::HOME,
        "end" => KeyCode::END,
        "pageup" => KeyCode::PAGE_UP,
        "pagedown" => KeyCode::PAGE_DOWN,
        "f1" => KeyCode::F1,
        "f2" => KeyCode::F2,
        "f3" => KeyCode::F3,
        "f4" => KeyCode::F4,
        "f5" => KeyCode::F5,
        "f6" => KeyCode::F6,
        "f7" => KeyCode::F7,
        "f8" => KeyCode::F8,
        "f9" => KeyCode::F9,
        "f10" => KeyCode::F10,
        "f11" => KeyCode::F11,
        "f12" => KeyCode::F12,
        _ => {
            refresh_keyboard_layout();
            let &(code, layer) = KEYS
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key.as_bytes()[0])
                .ok_or("keyboard_layout_unavailable")?;
            for (mask, modifier) in [(2, Modifier::Shift), (8, Modifier::Alt)] {
                if layer & mask != 0 && !mods.contains(&modifier) {
                    mods.push(modifier);
                }
            }
            code
        }
    })
}

// Some applications track physical modifier transitions. Sending flags only
// on the primary event can leave the modifier latched in the HID state.
fn modifier_key(m: Modifier) -> Result<(u16, Flags)> {
    Ok(match m {
        Modifier::Cmd => (KeyCode::COMMAND, Flags::CGEventFlagCommand),
        Modifier::Ctrl => (KeyCode::CONTROL, Flags::CGEventFlagControl),
        Modifier::Shift => (KeyCode::SHIFT, Flags::CGEventFlagShift),
        Modifier::Alt => (KeyCode::OPTION, Flags::CGEventFlagAlternate),
        Modifier::Win => return Err("unsupported_modifier".into()),
    })
}

#[cfg(test)]
fn plan(a: &Action) -> Result<Vec<CGEvent>> {
    plan_for(a, None)
}

fn plan_for(a: &Action, target: Option<&Window>) -> Result<Vec<CGEvent>> {
    let src = CGEventSource::new(if target.is_some() {
        CGEventSourceStateID::Private
    } else {
        CGEventSourceStateID::HIDSystemState
    })
    .map_err(|_| "event_source_failed")?;
    let mut events = vec![];
    let (mods, key) = match a {
        Action::Key { key } => {
            let (mut mods, k) = chord(key)?;
            let code = keycode(k, &mut mods)?;
            (mods, Some(code))
        }
        Action::Click { modifiers, .. } | Action::Drag { modifiers, .. } => {
            (modifiers.clone(), None)
        }
        _ => (vec![], None),
    };
    let mut active = Flags::empty();
    let mut releases = vec![];
    for m in mods {
        let (code, flag) = modifier_key(m)?;
        let up = CGEvent::new_keyboard_event(src.clone(), code, false)
            .map_err(|_| "keyboard_event_failed")?;
        up.set_flags(active);
        releases.push(up);
        active |= flag;
        let down = CGEvent::new_keyboard_event(src.clone(), code, true)
            .map_err(|_| "keyboard_event_failed")?;
        down.set_flags(active);
        events.push(down);
    }
    let mut pair = |code, flags, text: Option<&str>| -> Result<()> {
        for down in [true, false] {
            let e = CGEvent::new_keyboard_event(src.clone(), code, down)
                .map_err(|_| "keyboard_event_failed")?;
            e.set_flags(flags);
            if let Some(s) = text {
                e.set_string(s);
            }
            events.push(e);
        }
        Ok(())
    };
    match a {
        Action::Type { text, .. } => {
            // Some apps (including Blender) read only the first character of
            // a keyboard event. Keep both UTF-16 units of a non-BMP scalar together.
            for c in text.chars() {
                pair(0, Flags::empty(), Some(c.encode_utf8(&mut [0; 4])))?;
            }
        }
        Action::Key { key: chord, .. } => {
            let text = match (target, chord.as_str()) {
                (Some(_), "enter") => Some("\r"),
                (Some(_), "tab") => Some("\t"),
                _ => None,
            };
            pair(key.ok_or("unknown_key")?, active, text)?;
        }
        Action::Move { .. }
        | Action::Drag { .. }
        | Action::Click { .. }
        | Action::Scroll { .. } => {
            use CGEventType::*;
            let mut mouse = |kind, (x, y): (i32, i32), button, state| -> Result<()> {
                let e = CGEvent::new_mouse_event(
                    src.clone(),
                    kind,
                    CGPoint::new(x as f64, y as f64),
                    button,
                )
                .map_err(|_| "mouse_event_failed")?;
                e.set_flags(active);
                e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, state);
                events.push(e);
                Ok(())
            };
            // Hover-routed views pick their active pane from the last move.
            // Use the same validated path for hit testing and event delivery.
            let mut path = a.points().into_iter();
            let start = path.next().ok_or("empty_path")?;
            mouse(MouseMoved, start, CGMouseButton::Left, 0)?;
            match a {
                Action::Move { .. } => (),
                Action::Scroll { dx, dy, .. } => {
                    // Quartz reports a positive horizontal wheel delta to the left.
                    let event =
                        CGEvent::new_scroll_event(src, ScrollEventUnit::LINE, 2, *dy, -*dx, 0)
                            .map_err(|_| "scroll_event_failed")?;
                    event.set_location(CGPoint::new(start.0 as f64, start.1 as f64));
                    events.push(event);
                }
                Action::Click { button, count, .. } => {
                    let (b, down, up) = match button {
                        Button::Left => (CGMouseButton::Left, LeftMouseDown, LeftMouseUp),
                        Button::Right => (CGMouseButton::Right, RightMouseDown, RightMouseUp),
                        Button::Middle => (CGMouseButton::Center, OtherMouseDown, OtherMouseUp),
                    };
                    for n in 1..=i64::from(*count) {
                        mouse(down, start, b, n)?;
                        mouse(up, start, b, n)?;
                    }
                }
                Action::Drag { x2, y2, .. } => {
                    mouse(LeftMouseDown, start, CGMouseButton::Left, 1)?;
                    for p in path {
                        mouse(LeftMouseDragged, p, CGMouseButton::Left, 1)?;
                    }
                    mouse(LeftMouseUp, (*x2, *y2), CGMouseButton::Left, 1)?;
                }
                _ => unreachable!(),
            }
        }
        _ => return Err("invalid_action".into()),
    }
    if let Some(w) = target {
        for event in &events {
            if !matches!(
                event.get_type(),
                CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged
            ) {
                route_pointer(event, w)?;
            }
        }
    }
    events.extend(releases.into_iter().rev());
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{apps::open_command, background::unique_focused_editor};
    #[test]
    fn blender_sharing_badge_is_not_a_second_canvas() {
        let canvas = Window {
            id: "22:123".into(),
            pid: 22,
            process_start: Some(123),
            app: "Blender".into(),
            title: "Untitled".into(),
            bounds: Rect {
                x: -800,
                y: 38,
                width: 800,
                height: 600,
            },
        };
        let badge = Window {
            id: "22:124".into(),
            title: "Window".into(),
            bounds: Rect {
                x: -794,
                y: 44,
                width: 66,
                height: 20,
            },
            ..canvas.clone()
        };
        let second = Window {
            id: "22:125".into(),
            ..canvas.clone()
        };
        let mut stack = vec![canvas.clone()];
        assert!(single_canvas(&canvas, 1, &stack));
        assert!(!single_canvas(&canvas, 2, &stack));
        stack.push(badge.clone());
        assert!(single_canvas(&canvas, 2, &stack));
        assert!(!single_canvas(&badge, 2, &stack));
        stack.push(second);
        assert!(!single_canvas(&canvas, 2, &stack));
        stack.remove(1);
        assert!(!single_canvas(&canvas, 2, &stack));
    }

    #[test]
    fn controller_keeps_editor_after_rejected_input() {
        let control = Control::new(true);
        let w = Window {
            id: "1:5".into(),
            pid: 1,
            process_start: Some(1),
            app: "Test".into(),
            title: "Editor".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 300,
                height: 200,
            },
        };
        let other = Window {
            id: "1:6".into(),
            ..w.clone()
        };
        let backend = Desktop::background().unwrap();
        control
            .run(|input| {
                input.window = Some(w.clone());
                input.editor = Some(Editor {
                    key: "ax:1".into(),
                    x: 10,
                    y: 20,
                });
                Ok(())
            })
            .unwrap();
        let shared = control.clone();
        shared
            .act(crate::Target::Window(None), &[Action::Wait { ms: 0 }])
            .unwrap();
        assert_eq!(Control::new(true).editor_window(), None);
        for a in [
            Action::Type {
                node: None,
                text: "draft".into(),
            },
            Action::Key {
                key: "enter".into(),
            },
        ] {
            assert_eq!(
                shared
                    .run(|input| input.execute(&backend, &other, &a))
                    .unwrap_err(),
                "input_target_changed"
            );
            assert_eq!(control.editor_window().as_deref(), Some("1:5"));
        }
    }

    #[test]
    fn single_line_editors_reject_line_breaks_before_insertion() {
        for role in ["AXTextField", "AXSearchField", "AXComboBox"] {
            check_text(role, "你好🌙").unwrap();
            for text in ["a\nb", "\r", "a\r\n", "\n\n"] {
                assert_eq!(check_text(role, text).unwrap_err(), "multiline_unsupported");
                check_text("AXTextArea", text).unwrap();
            }
        }
    }

    #[test]
    fn background_editor_requires_one_enabled_unprotected_focus() {
        let mut nodes = vec![Node {
            id: "body".into(),
            role: "AXTextArea".into(),
            enabled: Some(true),
            focused: Some(true),
            ..Default::default()
        }];
        assert_eq!(unique_focused_editor(&nodes), Some("body"));
        nodes[0].protected = true;
        assert_eq!(unique_focused_editor(&nodes), None);
        nodes[0].protected = false;
        nodes[0].enabled = None;
        assert_eq!(unique_focused_editor(&nodes), None);
        nodes[0].enabled = Some(true);
        nodes.push(Node {
            role: "AXTextField".into(),
            enabled: Some(true),
            focused: Some(true),
            ..Default::default()
        });
        assert_eq!(unique_focused_editor(&nodes), None);
        nodes[0].focused = Some(false);
        assert_eq!(unique_focused_editor(&nodes), None);
    }

    #[test]
    fn only_transient_node_errors_allow_partial_scan() {
        for err in [
            "ax_read_failed: AXSubrole (-25200)",
            "ax_read_failed: AXChildren (-25202)",
            "ax_role_unavailable",
            "ax_read_failed: AXRole (-25204)",
        ] {
            assert!(Desktop::skip_scan_error(err));
        }
        for err in [
            "accessibility_permission_required",
            "ax_read_failed: AXRole (-25211)",
            "window_changed",
            "ax_action_failed: -25200",
        ] {
            assert!(!Desktop::skip_scan_error(err));
        }
    }

    #[test]
    fn window_routing_without_posting() {
        let w = Window {
            id: "22:123".into(),
            pid: 22,
            process_start: None,
            app: "Test".into(),
            title: "Fixture".into(),
            bounds: Rect {
                x: -40,
                y: 50,
                width: 200,
                height: 180,
            },
        };
        for json in [
            r#"{"action":"click","x":10,"y":85}"#,
            r#"{"action":"scroll","x":10,"y":85,"dy":1}"#,
            r#"{"action":"move","x":10,"y":85}"#,
            r#"{"action":"drag","x1":10,"y1":85,"x2":80,"y2":101}"#,
        ] {
            let action = serde_json::from_str(json).unwrap();
            let events = match plan_for(&action, Some(&w)) {
                Err(e) if e == "background_pointer_unsupported" => return,
                result => result.unwrap(),
            };
            let p = events[0].location();
            assert_eq!((p.x, p.y), (10., 85.));
            for e in events {
                assert_eq!(e.get_integer_value_field(51), 123);
                if matches!(e.get_type(), CGEventType::ScrollWheel) {
                    continue;
                }
                for field in [91, 92] {
                    assert_eq!(
                        e.get_integer_value_field(field),
                        123,
                        "{json} field {field}"
                    );
                }
            }
        }
        let keys = plan_for(
            &Action::Key {
                key: "shift+left".into(),
            },
            Some(&w),
        )
        .unwrap();
        assert_eq!(keys.len(), 4);
        assert!(keys[3].get_flags().is_empty());
    }

    #[test]
    fn blocked_by_a_floating_window() {
        let target = Window {
            id: "1:1".into(),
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
        let panel = Window {
            id: "1:2".into(),
            bounds: Rect {
                x: 10,
                y: 10,
                width: 20,
                height: 30,
            },
            ..target.clone()
        };
        let stack = [panel, target.clone()];
        assert_eq!(
            check_point(&stack, &target, 15, 15).unwrap_err(),
            "point_obscured"
        );
        check_point(&stack, &target, 12, 45).unwrap();
    }

    #[test]
    fn open_passes_one_argument_without_a_shell() {
        let cmd = open_command(OpenTarget::App("Activity Monitor"));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["-a", "Activity Monitor"]
        );
        let cmd = open_command(OpenTarget::Path("/tmp/Pie Folder".into()));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["--", "/tmp/Pie Folder"]
        );
    }

    #[test]
    fn pointer_sequences_without_posting() {
        let make = |json: &str| plan(&serde_json::from_str(json).unwrap()).unwrap();
        let moved = make(r#"{"action":"move","x":10,"y":30}"#);
        assert!(matches!(moved[0].get_type(), CGEventType::MouseMoved));
        let click = make(
            r#"{"action":"click","x":0,"y":50,"button":"right","count":3,"modifiers":["cmd","shift"]}"#,
        );
        assert_eq!(click.len(), 11);
        assert!(click.last().unwrap().get_flags().is_empty());
        assert!(matches!(click[2].get_type(), CGEventType::MouseMoved));
        let click = &click[3..9];
        for (i, pair) in click.as_chunks::<2>().0.iter().enumerate() {
            assert!(matches!(pair[0].get_type(), CGEventType::RightMouseDown));
            assert!(matches!(pair[1].get_type(), CGEventType::RightMouseUp));
            for event in pair {
                assert_eq!(
                    event.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE),
                    i as i64 + 1
                );
                assert!(
                    event
                        .get_flags()
                        .contains(Flags::CGEventFlagCommand | Flags::CGEventFlagShift)
                );
            }
        }
        let middle = make(r#"{"action":"click","x":0,"y":50,"button":"middle"}"#);
        assert!(matches!(middle[1].get_type(), CGEventType::OtherMouseDown));
        assert!(matches!(middle[2].get_type(), CGEventType::OtherMouseUp));
        let drag = make(r#"{"action":"drag","x1":-4,"y1":10,"x2":25,"y2":90,"modifiers":["alt"]}"#);
        assert!(drag.last().unwrap().get_flags().is_empty());
        let drag = &drag[1..drag.len() - 1];
        assert!(matches!(drag[1].get_type(), CGEventType::LeftMouseDown));
        assert!(matches!(drag[2].get_type(), CGEventType::LeftMouseDragged));
        assert!(matches!(drag[0].get_type(), CGEventType::MouseMoved));
        let up = drag.last().unwrap();
        assert!(matches!(up.get_type(), CGEventType::LeftMouseUp));
        assert_eq!((up.location().x, up.location().y), (25., 90.));
        assert!(
            drag.iter()
                .all(|e| e.get_flags().contains(Flags::CGEventFlagAlternate))
        );
    }

    #[test]
    fn layout_preserves_primary_letters_and_shifted_digits() {
        let mut keys = Layout::new();
        add_layout(&mut keys, |code, flags| match (code, flags) {
            (0, 0) => Some(b'q'),
            (12, 0) => Some(b'a'),
            (18, 2) => Some(b'1'),
            _ => None,
        });
        add_layout(&mut keys, |code, _| (code == 0).then_some(b'a'));
        assert_eq!(keys[&b'a'], (12, 0));
        assert_eq!(keys[&b'1'], (18, 2));
    }

    #[test]
    fn plan_without_posting() {
        KEYS.write()
            .unwrap()
            .extend([(b'a', (0, 0)), (b'x', (7, 0))]);
        let events = plan(&Action::Key {
            key: "cmd+shift+a".into(),
        })
        .unwrap();
        assert_eq!(events.len(), 6);
        let codes: Vec<_> = events
            .iter()
            .map(|e| e.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE))
            .collect();
        assert_eq!(codes, [55, 56, 0, 0, 56, 55]);
        assert!(events[5].get_flags().is_empty());
        assert_eq!(events[4].get_flags(), Flags::CGEventFlagCommand);
        let events = &events[2..4];
        assert!(matches!(events[0].get_type(), CGEventType::KeyDown));
        assert!(matches!(events[1].get_type(), CGEventType::KeyUp));
        assert!(
            events[0]
                .get_flags()
                .contains(Flags::CGEventFlagCommand | Flags::CGEventFlagShift)
        );
        assert_eq!(keycode("x", &mut vec![]).unwrap(), KeyCode::ANSI_X);
        assert!(
            plan(&Action::Key {
                key: "win+a".into()
            })
            .is_err()
        );
        let pair =
            plan(&serde_json::from_str(r#"{"action":"click","x":-44,"y":10}"#).unwrap()).unwrap();
        assert_eq!(pair[0].location().x, -44.);
        assert!(matches!(pair[0].get_type(), CGEventType::MouseMoved));
        assert!(matches!(pair[1].get_type(), CGEventType::LeftMouseDown));
        assert!(matches!(pair[2].get_type(), CGEventType::LeftMouseUp));
        assert_eq!(
            plan(&Action::Type {
                node: None,
                text: "ab字猫🐈".repeat(10)
            })
            .unwrap()
            .len(),
            100
        );
        let scroll = plan(&Action::Scroll {
            x: 50,
            y: 40,
            dx: 2,
            dy: 3,
        })
        .unwrap();
        assert!(matches!(scroll[0].get_type(), CGEventType::MouseMoved));
        assert!(matches!(scroll[1].get_type(), CGEventType::ScrollWheel));
        assert_eq!(
            scroll[1].get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
            3
        );
        assert_eq!(
            scroll[1].get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
            -2
        );
        assert_eq!(keycode("f12", &mut vec![]).unwrap(), KeyCode::F12);
        assert_eq!(keycode("pageup", &mut vec![]).unwrap(), KeyCode::PAGE_UP);
    }
}
