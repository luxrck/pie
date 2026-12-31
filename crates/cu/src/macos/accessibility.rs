//! AX surfaces that do not necessarily appear under AXWindow, and the
//! independent pixel-redaction check. Keep AX references local to each read.
use super::*;
use std::collections::HashMap;
use std::sync::LazyLock;

unsafe extern "C" {
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> i32;
    fn AXTextMarkerRangeGetTypeID() -> CFTypeID;
    fn AXTextMarkerRangeCopyStartMarker(range: CFTypeRef) -> CFTypeRef;
    fn AXUIElementCopyParameterizedAttributeValue(
        element: CFTypeRef,
        key: CFStringRef,
        parameter: CFTypeRef,
        out: *mut CFTypeRef,
    ) -> i32;
}

// Several streams/scans can share one browser. Restore only a flag Pie set,
// and only in the same instance of the application.
type Process = (u32, u64);
static MANUAL: LazyLock<Mutex<HashMap<Process, usize>>> = LazyLock::new(Default::default);
pub(crate) struct Manual(Process);
impl Manual {
    pub(crate) fn acquire(w: &Window) -> Option<Self> {
        let key = (w.pid, w.process_start?);
        if w.pid == 0 || process_start(w.pid) != Some(key.1) {
            return None;
        }
        let mut refs = MANUAL.lock().ok()?;
        if let Some(count) = refs.get_mut(&key) {
            *count += 1;
            return Some(Self(key));
        }
        let running = NSRunningApplication::runningApplicationWithProcessIdentifier(w.pid as i32)?;
        let bundle = running.bundleIdentifier()?.to_string();
        let browser = [
            "com.google.Chrome",
            "org.chromium.Chromium",
            "com.microsoft.edgemac",
            "com.brave.Browser",
            "com.vivaldi.Vivaldi",
            "company.thebrowser.Browser",
            "com.operasoftware.Opera",
            "ai.perplexity.comet",
        ]
        .iter()
        .any(|id| bundle == *id || bundle.starts_with(&format!("{id}.")));
        if !browser
            && !running
                .bundleURL()
                .and_then(|url| url.path())
                .is_some_and(|path| {
                    std::path::Path::new(&path.to_string())
                        .join("Contents/Frameworks/Electron Framework.framework")
                        .exists()
                })
        {
            return None;
        }
        let app = Element::app(w.pid).ok()?;
        if app
            .copy("AXManualAccessibility")
            .ok()?
            .and_then(|v| v.downcast::<CFBoolean>())
            .is_some_and(bool::from)
            || app.set(
                "AXManualAccessibility",
                CFBoolean::true_value().as_CFTypeRef(),
            ) != 0
        {
            return None;
        }
        refs.insert(key, 1);
        Some(Self(key))
    }
}
impl Drop for Manual {
    fn drop(&mut self) {
        let Ok(mut refs) = MANUAL.lock() else { return };
        let Some(count) = refs.get_mut(&self.0) else {
            return;
        };
        *count -= 1;
        if *count == 0 {
            let (pid, start) = self.0;
            refs.remove(&self.0);
            if process_start(pid) == Some(start)
                && let Ok(app) = Element::app(pid)
            {
                app.set(
                    "AXManualAccessibility",
                    CFBoolean::false_value().as_CFTypeRef(),
                );
            }
        }
    }
}

impl Element {
    pub(super) fn owned(&self, w: &Window) -> bool {
        let mut pid = 0;
        unsafe { AXUIElementGetPid(self.0.as_CFTypeRef(), &mut pid) == 0 && pid == w.pid as i32 }
    }
    fn caret(&self) -> Result<Option<Self>> {
        let Some(range) = self.copy("AXSelectedTextMarkerRange")? else {
            return Ok(None);
        };
        // SAFETY: AX marker APIs require an actual marker range. Both Copy
        // calls return owned CF objects. Check the resulting element's type.
        unsafe {
            if range.type_of() != AXTextMarkerRangeGetTypeID() {
                return Err("invalid_marker".into());
            }
            let marker = AXTextMarkerRangeCopyStartMarker(range.as_CFTypeRef());
            if marker.is_null() {
                return Err("invalid_marker".into());
            }
            let marker = CFType::wrap_under_create_rule(marker);
            let mut out = std::ptr::null();
            let code = AXUIElementCopyParameterizedAttributeValue(
                self.0.as_CFTypeRef(),
                CFString::new("AXUIElementForTextMarker").as_concrete_TypeRef(),
                marker.as_CFTypeRef(),
                &mut out,
            );
            if matches!(code, -25205 | -25212 | -25213) {
                return Ok(None);
            }
            if code != 0 || out.is_null() {
                return Err("invalid_marker".into());
            }
            Self::checked(CFType::wrap_under_create_rule(out))
                .map(Some)
                .ok_or_else(|| "invalid_marker".into())
        }
    }
    fn secure(&self, role: &str) -> Result<bool> {
        Ok(role == "AXSecureTextField" || self.subrole()?.as_deref() == Some("AXSecureTextField"))
    }
    fn field_rect(&self) -> Result<Rect> {
        self.bounds()
            .filter(|r| r.width > 0 && r.height > 0)
            .ok_or_else(|| "protected_bounds_unavailable".into())
    }
}

/// Unrelated applications only contribute redaction geometry, never their text.
pub fn privacy_masks(id: &str) -> Result<Vec<Rect>> {
    secure_fields(&resolve(id)?, true)
}

// A partial model table is not proof that pixels are safe. A separate,
// geometry-only pass covers truncated trees and ambiguous web focus.
pub fn secure_fields(w: &Window, truncated: bool) -> Result<Vec<Rect>> {
    live_target(w)?;
    let _manual = Manual::acquire(w);
    let app = Element::app(w.pid)?;
    let mut masks = Vec::new();
    let mut pending = Vec::new();
    let focus = match app.copy_raw("AXFocusedUIElement") {
        Ok(value) => Some(value),
        Err(-25212) => None, // no focused element
        Err(_) => return Err("focus_unavailable".into()),
    };
    if let Some(raw) = focus {
        let mut el = Element::checked(raw).ok_or("focus_unavailable")?;
        for depth in 0..=4 {
            if !el.owned(w) {
                return Err("foreign_element".into());
            }
            let role = el
                .copy("AXRole")?
                .and_then(string)
                .ok_or("focus_unavailable")?;
            if el.secure(&role)? {
                masks.push(el.field_rect()?);
                break;
            }
            if role != "AXWebArea" {
                break;
            }
            if depth == 4 {
                return Err("web_focus_unknown".into());
            }
            let inner = match el
                .copy("AXFocusedUIElement")?
                .and_then(Element::checked)
                .filter(|e| e.0 != el.0)
            {
                Some(child) => Some(child),
                None => el.caret()?,
            };
            if let Some(child) = inner.filter(|e| e.0 != el.0) {
                el = child;
            } else {
                let children = el.elements("AXChildren", 8001)?;
                if children.is_empty() {
                    return Err("web_focus_unknown".into());
                }
                pending.extend(children);
                break;
            }
        }
    }
    if truncated {
        let target = locate(w, false)?;
        pending.push(target.root);
        if let Some(overlay) = target.overlay {
            pending.push(overlay);
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(550);
    let mut budget = 8000usize;
    while let Some(el) = pending.pop() {
        if pending.len() >= budget || std::time::Instant::now() > deadline || !el.owned(w) {
            return Err("incomplete_privacy_scan".into());
        }
        budget -= 1;
        let role = el
            .copy("AXRole")?
            .and_then(string)
            .ok_or("incomplete_privacy_scan")?;
        if el.secure(&role)? {
            masks.push(el.field_rect()?);
        } else {
            pending.extend(el.elements("AXChildren", budget + 1)?);
        }
    }
    Ok(masks)
}

fn transient(el: &Element) -> bool {
    matches!(
        el.text("AXRole").as_deref(),
        Some("AXMenu" | "AXPopover" | "AXSheet" | "AXDialog")
    ) || matches!(
        el.text("AXSubrole").as_deref(),
        Some("AXDialog" | "AXSystemDialog" | "AXApplicationDialog" | "AXApplicationAlertDialog")
    )
}

pub(super) fn menu_at(w: &Window, x: i32, y: i32) -> Option<Element> {
    let mut el = hit_test(w, x, y).ok()??;
    for _ in 0..6 {
        if !el.owned(w) {
            return None;
        }
        if el.text("AXRole").as_deref() == Some("AXMenu") {
            let root = locate(w, false).ok()?;
            return (root.focused
                && (el.within(&root.root)
                    || el.attr("AXWindow").as_ref() == Some(&root.root.0)
                    || el
                        .parent()
                        .is_some_and(|p| p.text("AXRole").as_deref() == Some("AXApplication"))))
            .then_some(el);
        }
        el = el.parent()?;
    }
    None
}

// App menus, the selected menu bar entry and menus hanging off a focused
// popup button can all be outside the normal AXWindow subtree.
pub(super) fn menus(w: &Window, app: &Element) -> Vec<Element> {
    let mut menus = Vec::new();
    let mut collect = |parent: &Element| {
        for child in parent.elements("AXChildren", 128).unwrap_or_default() {
            if child.owned(w)
                && child.text("AXRole").as_deref() == Some("AXMenu")
                && child.bounds().is_some_and(|r| r.width > 0 && r.height > 0)
            {
                menus.push(child);
            }
        }
    };
    collect(app);
    if let Some(bar) = app.attr("AXMenuBar").and_then(Element::checked) {
        for item in bar.elements("AXSelectedChildren", 4).unwrap_or_default() {
            collect(&item);
        }
    }
    if let Some(button) = app.attr("AXFocusedUIElement").and_then(Element::checked)
        && button.owned(w)
        && matches!(
            button.text("AXRole").as_deref(),
            Some("AXPopUpButton" | "AXMenuButton" | "AXComboBox")
        )
    {
        collect(&button);
        if menus.is_empty()
            && let Some(r) = button.bounds()
        {
            for y in [
                r.y.saturating_add(r.height / 2),
                r.y.saturating_add(r.height).saturating_add(8),
            ] {
                if let Some(menu) = menu_at(w, r.x.saturating_add(r.width / 2), y) {
                    return vec![menu];
                }
            }
        }
    }
    // NSMenu.popUp can be absent from both AXChildren and AXMenuBar.
    // Use only this process's floating surfaces as hit-test hints.
    if menus.is_empty()
        && let Ok(overlays) = layers(|level| level > 0)
    {
        for v in overlays
            .iter()
            .filter(|v| v.pid == w.pid && v.process_start == w.process_start)
            .take(8)
        {
            let r = v.bounds;
            if let Some(menu) = menu_at(
                w,
                r.x.saturating_add(r.width / 2),
                r.y.saturating_add(r.height / 2),
            ) {
                menus.push(menu);
            }
        }
    }
    menus
}

pub(super) fn highlighted(menu: &Element) -> Option<Element> {
    menu.elements("AXSelectedChildren", 1)
        .ok()?
        .pop()
        .or_else(|| {
            menu.elements("AXChildren", 200)
                .ok()?
                .into_iter()
                .find(|c| c.flag("AXSelected") == Some(true))
        })
}

impl Desktop {
    pub(super) fn roots(&self, w: &Window, root: &Element, max: usize) -> Result<Vec<Element>> {
        let app = Element::app(w.pid)?;
        let active = app.attr("AXFocusedWindow").is_some_and(|f| f == root.0);
        let mut roots = Vec::new();
        let mut add = |el: Element| {
            if el.owned(w) && !roots.iter().any(|r: &Element| r.0 == el.0) && el.0 != root.0 {
                roots.push(el);
            }
        };
        if active {
            for menu in menus(w, &app) {
                add(menu);
            }
            for el in app.elements("AXChildren", 128).unwrap_or_default() {
                if el.text("AXRole").as_deref() == Some("AXPopover")
                    && el.attr("AXWindow").is_none_or(|v| v == root.0)
                {
                    add(el);
                }
            }
            let mut current = app.attr("AXFocusedUIElement").and_then(Element::checked);
            for _ in 0..MAX_DEPTH {
                let Some(el) = current else {
                    break;
                };
                if el.0 == root.0 || !el.owned(w) {
                    break;
                }
                current = el.parent();
                if transient(&el) && el.within(root) {
                    add(el);
                }
            }
        }
        let mut children = root.elements("AXChildren", MAX_NODES + 1)?;
        if root.0 == app.0 {
            // The Blender fallback exposes the app itself and the global menu bar.
            // Open menus were already collected above.
            children
                .retain(|el| el.0 != root.0 && el.text("AXRole").as_deref() != Some("AXMenuBar"));
        }
        for el in children.iter().take(256) {
            if el.owned(w) && transient(el) {
                add(Element(el.0.clone()));
            }
        }
        children.retain(|el| !roots.iter().any(|r| r.0 == el.0));
        *self.transient.borrow_mut() = roots.iter().map(|e| Element(e.0.clone())).collect();
        roots.extend(children);
        roots.truncate(max);
        Ok(roots)
    }
}
