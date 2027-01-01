//! Local desktop observation and input. Each call resolves its target afresh.
//! Pointer coordinates default to desktop units. Pass a Frame to use screenshot pixels.
use crate::{Button, Modifier};
use serde::{Deserialize, Serialize};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
#[path = "desktop.rs"]
mod desktop;
pub use desktop::*;
#[path = "snapshot.rs"]
mod snapshot;
pub use snapshot::*;

#[cfg(target_os = "macos")]
#[path = "macos/mod.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod platform;

#[cfg(windows)]
pub use platform::{input_stamp, window_class};

#[cfg(any(windows, target_os = "macos"))]
pub use platform::{
    activate_window, application, editor_focus_at, input_focus, installed, privacy_masks,
    secure_fields,
};
#[cfg(any(windows, target_os = "macos"))]
#[path = "cursor.rs"]
pub mod cursor;

#[derive(Serialize)]
pub struct Application {
    pub executable: Option<String>,
    pub app_id: Option<String>,
    pub windows: Vec<Window>,
}

/// Call on the macOS main thread before routing character keys from a worker.
pub fn refresh_keyboard_layout() {
    #[cfg(target_os = "macos")]
    platform::refresh_keyboard_layout();
}

pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Hash, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn contains(self, x: i32, y: i32) -> bool {
        (self.x..self.x.saturating_add(self.width)).contains(&x)
            && (self.y..self.y.saturating_add(self.height)).contains(&y)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Window {
    /// Opaque process + native window identifier.
    pub id: String,
    pub pid: u32,
    /// OS process creation time, used to detect PID reuse when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_start: Option<u64>,
    pub app: String,
    pub title: String,
    pub bounds: Rect,
}

impl Window {
    // Titles are content. Geometry and process identity bind a mapped action.
    fn same_target(&self, other: &Self) -> bool {
        self.id == other.id
            && self.pid == other.pid
            && self.app == other.app
            && self.process_start == other.process_start
            && self.bounds == other.bounds
    }
}

#[derive(Debug, Serialize, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Node {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default = "default_depth")]
    pub depth: usize,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub help: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub offscreen: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub covered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub bounds: Option<Rect>,
    pub enabled: Option<bool>,
    pub focused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_key: Option<String>,
    pub protected: bool,
    #[serde(skip)]
    native_id: String,
}

// A flat control list has no explicit window root.
fn default_depth() -> usize {
    1
}

#[derive(Debug, Serialize)]
pub struct Tree {
    pub window: Window,
    pub nodes: Vec<Node>,
    pub truncated: bool,
}

fn single_click() -> u8 {
    1
}

/// A self-contained action. Modifiers never carry over to the next call.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Press {
        node: String,
    },
    Focus {
        node: String,
    },
    Move {
        x: i32,
        y: i32,
    },
    Click {
        #[serde(skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        x: i32,
        y: i32,
        #[serde(default)]
        button: Button,
        #[serde(default = "single_click")]
        count: u8,
        #[serde(default)]
        modifiers: Vec<Modifier>,
    },
    Drag {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        #[serde(default)]
        modifiers: Vec<Modifier>,
    },
    /// Line units. Positive dx scrolls right and positive dy scrolls up.
    Scroll {
        x: i32,
        y: i32,
        #[serde(default)]
        dx: i32,
        #[serde(default, alias = "lines")]
        dy: i32,
    },
    Key {
        key: String,
    },
    Type {
        #[serde(skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        text: String,
    },
    Open {
        target: String,
    },
    Wait {
        ms: u64,
    },
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    pub via: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub platform: &'static str,
    pub supported: bool,
    /// None means permissions are evaluated per target.
    pub accessibility: Option<bool>,
    pub input: Option<bool>,
    pub screen_capture: Option<bool>,
    pub background: bool,
}

pub fn status() -> Status {
    platform::status()
}

pub fn windows() -> Result<Vec<Window>> {
    platform::windows()
}

fn resolve(id: &str) -> Result<Window> {
    windows()?
        .into_iter()
        .find(|w| w.id == id)
        .ok_or_else(|| "window_not_found".into())
}

/// Geometry bound to one window. Its token is a freshness check, not a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    window: String,
    process_start: Option<u64>,
    size: (i32, i32),
    pixels: (i32, i32),
}

impl std::fmt::Display for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}/{}x{}/{}x{}",
            self.window, self.size.0, self.size.1, self.pixels.0, self.pixels.1
        )?;
        if let Some(start) = self.process_start {
            write!(f, "@{start}")?;
        }
        Ok(())
    }
}

impl std::str::FromStr for Frame {
    type Err = String;
    fn from_str(s: &str) -> Result<Self> {
        fn pair(s: &str) -> Option<(i32, i32)> {
            let (x, y) = s.split_once('x')?;
            let (x, y) = (x.parse().ok()?, y.parse().ok()?);
            (x > 0 && y > 0).then_some((x, y))
        }
        let (s, process_start) = match s.split_once('@') {
            Some((s, start)) => (s, Some(start.parse().map_err(|_| "invalid_frame")?)),
            None => (s, None),
        };
        let (window, rest) = s
            .split_once('/')
            .filter(|(id, _)| !id.is_empty())
            .ok_or("invalid_frame")?;
        let (size, pixels) = rest.split_once('/').ok_or("invalid_frame")?;
        Ok(Self {
            window: window.to_owned(),
            process_start,
            size: pair(size).ok_or("invalid_frame")?,
            pixels: pair(pixels).ok_or("invalid_frame")?,
        })
    }
}

impl Frame {
    pub fn width(&self) -> i32 {
        self.pixels.0
    }
    fn new(w: &Window, pixels: (i32, i32)) -> Self {
        Self {
            window: w.id.clone(),
            process_start: w.process_start,
            size: (w.bounds.width, w.bounds.height),
            pixels,
        }
    }

    fn check_owner(&self, w: &Window) -> Result<()> {
        if self.process_start.is_some() && self.process_start != w.process_start {
            return Err("window_owner_changed".into());
        }
        Ok(())
    }

    fn map(&self, bounds: Rect, a: &Action) -> Result<Action> {
        if self.size != (bounds.width, bounds.height) {
            return Err("stale_frame".into());
        }
        bounds.map_pixels(self.pixels, a.clone())
    }
}

impl Rect {
    // Use pixel centers for both single-window frames and desktop crops.
    fn map_pixels(self, pixels: (i32, i32), mut out: Action) -> Result<Action> {
        if self.width <= 0 || self.height <= 0 || pixels.0 <= 0 || pixels.1 <= 0 {
            return Err("invalid_capture_size".into());
        }
        let axis = |v: i32, pixels: i32, units: i32, origin: i32| {
            if !(0..pixels).contains(&v) {
                return Err("outside_frame");
            }
            origin
                .checked_add(
                    ((2 * i64::from(v) + 1) * i64::from(units) / (2 * i64::from(pixels))) as i32,
                )
                .ok_or("outside_window")
        };
        let point = |x: &mut i32, y: &mut i32| -> Result<()> {
            *x = axis(*x, pixels.0, self.width, self.x)?;
            *y = axis(*y, pixels.1, self.height, self.y)?;
            Ok(())
        };
        match &mut out {
            Action::Move { x, y } | Action::Click { x, y, .. } | Action::Scroll { x, y, .. } => {
                point(x, y)?
            }
            Action::Drag { x1, y1, x2, y2, .. } => {
                point(x1, y1)?;
                point(x2, y2)?;
                if x1 == x2 && y1 == y2 {
                    return Err("empty_drag".into());
                }
            }
            _ => {}
        }
        Ok(out)
    }
}

#[derive(Debug)]
pub struct Screenshot {
    pub window: Window,
    pub frame: Frame,
    pub width: i32,
    pub height: i32,
    pub png: Vec<u8>,
}

fn capture_png(png: &[u8], expected: Option<(u32, u32)>) -> Result<image::RgbaImage> {
    let reader =
        image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png);
    let (width, height) = reader.into_dimensions().map_err(|_| "invalid_png")?;
    if width > 16384 || height > 16384 || width * height > 32_000_000 {
        return Err("invalid_capture_size".into());
    }
    if expected.is_some_and(|size| size != (width, height)) {
        return Err("stale_frame".into());
    }
    Ok(
        image::load_from_memory_with_format(png, image::ImageFormat::Png)
            .map_err(|_| "invalid_png")?
            .into_rgba8(),
    )
}

/// Perceptual comparison for observation only. Pointer targeting still checks
/// the exact pixels at the destination.
pub struct Luma {
    width: u32,
    height: u32,
    samples: Vec<u8>,
}

impl Luma {
    pub fn new(png: &[u8]) -> Result<Self> {
        let image = capture_png(png, None)?;
        let (width, height) = image.dimensions();
        let (cols, rows) = (width.min(256), height.min(160));
        let mut samples = Vec::with_capacity((cols * rows) as usize);
        for j in 0..rows {
            let y = (2 * j + 1) * height / (2 * rows);
            for i in 0..cols {
                let x = (2 * i + 1) * width / (2 * cols);
                let [r, g, b, _] = image.get_pixel(x, y).0.map(u32::from);
                samples.push(((77 * r + 150 * g + 29 * b) >> 8) as u8);
            }
        }
        Ok(Self {
            width,
            height,
            samples,
        })
    }

    /// Bounding box of changed samples in screenshot pixels (x, y, w, h).
    pub fn changes(&self, old: &Self) -> Option<[u32; 4]> {
        let (w, h) = (self.width, self.height);
        if (w, h) != (old.width, old.height) {
            return Some([0, 0, w, h]);
        }
        let (cols, rows) = (w.min(256), h.min(160));
        let (mut left, mut top, mut right, mut bottom) = (cols, rows, 0, 0);
        for (index, (&a, &b)) in self.samples.iter().zip(&old.samples).enumerate() {
            if a.abs_diff(b) > 6 {
                let (x, y) = (index as u32 % cols, index as u32 / cols);
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        (right > 0).then(|| {
            let (x, y) = (left * w / cols, top * h / rows);
            [
                x,
                y,
                (right * w).div_ceil(cols) - x,
                (bottom * h).div_ceil(rows) - y,
            ]
        })
    }
}

/// Mask protected desktop rectangles before sharing a window image with a model.
/// Scale outwards so even a one-point field on a downsampled frame is covered.
pub fn mask_png(png: &[u8], window: Rect, fields: &[Rect]) -> Result<Vec<u8>> {
    if window.width <= 0 || window.height <= 0 {
        return Err("invalid_capture_size".into());
    }
    let mut image = capture_png(png, None)?;
    let (width, height) = image.dimensions();
    let axis = |start: i32, len: i32, origin: i32, size: i32, pixels: u32| {
        let pos = i64::from(start) - i64::from(origin);
        let size = i64::from(size);
        let pixels = i64::from(pixels);
        let lo = ((pos - 2) * pixels).div_euclid(size);
        let hi = ((pos + i64::from(len) + 2) * pixels + size - 1).div_euclid(size);
        lo.clamp(0, pixels) as u32..hi.clamp(0, pixels) as u32
    };
    for field in fields {
        if field.width <= 0 || field.height <= 0 {
            return Err("protected_bounds_unavailable".into());
        }
        let xs = axis(field.x, field.width, window.x, window.width, width);
        for y in axis(field.y, field.height, window.y, window.height, height) {
            for x in xs.clone() {
                image.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
            }
        }
    }
    let mut output = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut output, image::ImageFormat::Png)
        .map_err(|_| "mask_failed")?;
    Ok(output.into_inner())
}

fn dimensions(bounds: Rect, width: Option<i32>) -> Result<(i32, i32)> {
    let w = width.unwrap_or(bounds.width);
    if !(1..=16384).contains(&w) || bounds.width <= 0 || bounds.height <= 0 {
        return Err("invalid_capture_size".into());
    }
    let h = ((i64::from(w) * i64::from(bounds.height) + i64::from(bounds.width) / 2)
        / i64::from(bounds.width))
    .max(1);
    if h > 16384 || h * i64::from(w) > 32_000_000 {
        return Err("invalid_capture_size".into());
    }
    Ok((w, h as i32))
}

// A display is a capture source only. Never resolve it as an input target.
fn capture_source(id: &str) -> Result<Window> {
    if id.starts_with("display:") {
        let display = platform::display(None)?;
        if display.id != id {
            return Err("display_changed".into());
        }
        return Ok(display);
    }
    resolve(id)
}

/// Capture just the selected window. Defaults to one pixel per desktop unit.
pub fn screenshot(window: &str, width: Option<i32>) -> Result<Screenshot> {
    let w = capture_source(window)?;
    let pixels = dimensions(w.bounds, width)?;
    let png = platform::capture(&w, pixels)?;
    if capture_source(window)? != w {
        return Err("window_changed".into());
    }
    let frame = Frame::new(&w, pixels);
    Ok(Screenshot {
        window: w,
        frame,
        width: pixels.0,
        height: pixels.1,
        png,
    })
}

/// One capture resource. Closing or replacing it never resets input state.
pub struct Capture {
    #[cfg(target_os = "macos")]
    _manual: Option<platform::Manual>,
    #[cfg(any(windows, target_os = "macos"))]
    capture: platform::Capture,
    frame: Frame,
}

impl Capture {
    pub fn open(window: &str, width: Option<i32>) -> Result<Self> {
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (window, width);
            Err("stream_unsupported".into())
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            let w = capture_source(window)?;
            let pixels = dimensions(w.bounds, width)?;
            let capture = platform::Capture::start(&w, pixels)?;
            let session = Self {
                capture,
                #[cfg(target_os = "macos")]
                _manual: platform::Manual::acquire(&w),
                frame: Frame::new(&w, pixels),
            };
            session.window()?;
            Ok(session)
        }
    }
    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    /// Re-check the capture and target before using cached frame geometry.
    pub fn window(&self) -> Result<Window> {
        #[cfg(target_os = "macos")]
        self.capture.check()?;
        #[cfg(windows)]
        if let Err(error) = self.capture.check() {
            if error == "stream_suspended" {
                self.target()?;
            }
            return Err(error);
        }
        self.target()
    }

    fn target(&self) -> Result<Window> {
        let w = capture_source(&self.frame().window)?;
        self.frame().check_owner(&w)?;
        if self.frame().size != (w.bounds.width, w.bounds.height) {
            return Err("stale_frame".into());
        }
        Ok(w)
    }

    /// Read the latest complete frame newer than 'after'. Zero accepts any
    /// frame. An unchanged window may time out without producing another one.
    pub fn read(&self, after: u64, wait_ms: u64) -> Result<(u64, Screenshot)> {
        if wait_ms > MAX_WAIT_MS {
            return Err("invalid_wait".into());
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = after;
            Err("stream_unsupported".into())
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            // A suspended stream has no current pixels, but may resume
            // during the requested wait. Keep input gated on window().
            #[cfg(windows)]
            self.capture.check_visibility()?;
            self.target()?;
            let (seq, png) = self
                .capture
                .screenshot(after, std::time::Duration::from_millis(wait_ms))?;
            let window = self.window()?;
            Ok((
                seq,
                Screenshot {
                    window,
                    frame: self.frame().clone(),
                    width: self.frame().pixels.0,
                    height: self.frame().pixels.1,
                    png,
                },
            ))
        }
    }
    pub fn tree(&self, depth: usize) -> Result<Tree> {
        if self.frame().window.starts_with("display:") {
            return Err("window_required".into());
        }
        observe_tree(&platform::Desktop::connect()?, depth, || self.window())
    }
}

pub const MAX_DEPTH: usize = 32;
const MAX_NODES: usize = 4000;

trait Backend: Sized {
    type Element;
    fn connect() -> Result<Self>;
    fn root(&self, w: &Window) -> Result<Self::Element>;
    fn read(&self, w: &Window, el: &Self::Element) -> Result<Node>;
    fn children(&self, el: &Self::Element, max: usize) -> Result<Vec<Self::Element>>;
    // Scanning and action lookup must use the same order for transient roots.
    fn branches(&self, _w: &Window, el: &Self::Element, max: usize) -> Result<Vec<Self::Element>> {
        self.children(el, max)
    }
    // Only observation can omit an unreadable subtree. Lookup stays strict.
    fn skip_scan_error(_error: &str) -> bool {
        false
    }
    fn perform(
        &self,
        w: &Window,
        el: Option<&Self::Element>,
        action: &Action,
        input: &mut InputState,
    ) -> Result<&'static str>;
}

// The numeric path lets a second process resolve the node in O(depth) reads.
// A fingerprint also covers the window and every ancestor. It is a freshness
// check, not an authorization token or a persistent OS identifier.
fn describe(
    mut node: Node,
    w: &Window,
    parent: Option<String>,
    level: usize,
    index: usize,
) -> Node {
    if node.protected {
        node.name.clear();
        node.description.clear();
        node.help.clear();
        node.placeholder.clear();
        node.focus_key = None;
        node.value = None;
    }
    let mut hash = DefaultHasher::new();
    (
        &w.id,
        w.process_start,
        &parent,
        index,
        &node.native_id,
        &node.role,
        &node.subrole,
        (&node.name, &node.description, &node.placeholder, &node.help),
        node.bounds,
    )
        .hash(&mut hash);
    let path = match parent.as_deref().and_then(|id| id.split_once(':')) {
        None => "0".to_string(),
        Some((path, _)) => format!("{path}.{index}"),
    };
    node.id = format!("{path}:{:016x}", hash.finish());
    node.parent = parent;
    node.depth = level;
    node
}

fn lookup<B: Backend>(b: &B, w: &Window, id: &str) -> Result<(B::Element, Node)> {
    let (path, _) = id.split_once(':').ok_or("invalid_node")?;
    let mut parts = path.split('.');
    if parts.next() != Some("0") || path.len() > MAX_DEPTH * 5 + 1 {
        return Err("invalid_node".into());
    }
    let mut el = b.root(w)?;
    let mut node = describe(b.read(w, &el)?, w, None, 0, 0);
    for part in parts {
        if node.protected {
            return Err("protected_node".into());
        }
        let i = part.parse::<usize>().map_err(|_| "invalid_node")?;
        if i >= MAX_NODES || node.depth >= MAX_DEPTH {
            return Err("invalid_node".into());
        }
        el = if node.depth == 0 {
            b.branches(w, &el, i + 1)
        } else {
            b.children(&el, i + 1)
        }?
        .into_iter()
        .nth(i)
        .ok_or("stale_node")?;
        node = describe(b.read(w, &el)?, w, Some(node.id), node.depth + 1, i);
    }
    if node.id != id {
        return Err("stale_node".into());
    }
    if node.protected {
        return Err("protected_node".into());
    }
    if node.offscreen {
        return Err("offscreen_node".into());
    }
    if node.enabled == Some(false) {
        return Err("disabled_node".into());
    }
    Ok((el, node))
}

fn scan<B: Backend>(backend: &B, w: &Window, depth: usize) -> Result<Tree> {
    if depth > MAX_DEPTH {
        return Err(format!("depth must be at most {MAX_DEPTH}"));
    }
    #[cfg(target_os = "macos")]
    let _manual = platform::Manual::acquire(w);
    let mut tree = Tree {
        window: w.clone(),
        nodes: vec![],
        truncated: false,
    };
    let mut stack = vec![(backend.root(w)?, None::<String>, 0, 0usize, false)];
    while let Some((el, parent, level, index, overlay)) = stack.pop() {
        let data = match backend.read(w, &el) {
            Ok(data) => data,
            Err(e) if level > 0 && B::skip_scan_error(&e) => {
                tree.truncated = true;
                continue;
            }
            Err(e) => return Err(e),
        };
        let node = describe(data, w, parent, level, index);
        if !node.protected {
            // A wide window can reserve every slot for ordinary siblings
            // before we reach the menu's children. Let the layer displace
            // those pending siblings, keeping the original child indices.
            let overlay = overlay || snapshot::layer(&node).is_some();
            let budget = MAX_NODES - tree.nodes.len() - 1;
            let remaining = if level < depth {
                if overlay {
                    budget
                } else {
                    budget - stack.len()
                }
            } else {
                0
            };
            let children = if level == 0 {
                backend.branches(w, &el, remaining + 1)
            } else {
                backend.children(&el, remaining + 1)
            };
            let mut children = match children {
                Ok(children) => children,
                Err(e) if level > 0 && B::skip_scan_error(&e) => {
                    tree.truncated = true;
                    vec![]
                }
                Err(e) => return Err(e),
            };
            if children.len() > remaining {
                tree.truncated = true;
                children.truncate(remaining);
            }
            if children.len() + stack.len() > budget {
                tree.truncated = true;
                stack.drain(..children.len() + stack.len() - budget);
            }
            for (i, child) in children.into_iter().enumerate().rev() {
                stack.push((child, Some(node.id.clone()), level + 1, i, overlay));
            }
        }
        tree.nodes.push(node);
    }
    Ok(tree)
}

/// Depth zero returns the active root (window, sheet or editor). Password subtrees are skipped.
pub fn tree(window: &str, depth: usize) -> Result<Tree> {
    observe_tree(&platform::Desktop::connect()?, depth, || resolve(window))
}

// WindowServer can report intermediate geometry during a launch animation.
// Re-resolve the same ID for observation only. Session::window still enforces
// the captured size, and action lookup never retries.
fn observe_tree<B: Backend>(
    backend: &B,
    depth: usize,
    window: impl Fn() -> Result<Window>,
) -> Result<Tree> {
    match scan(backend, &window()?, depth) {
        Err(e) if e == "ax_window_not_found" => {
            std::thread::sleep(std::time::Duration::from_millis(150));
            scan(backend, &window()?, depth)
        }
        result => result,
    }
}

pub const MAX_WAIT_MS: u64 = 10_000;

impl Action {
    /// Compare screenshot pixels around the points we will actually hit-test.
    /// Changes elsewhere (e.g. title bar activation) do not invalidate a click.
    pub fn same_target(&self, before: &[u8], after: &[u8]) -> Result<bool> {
        fn decode(png: &[u8]) -> Result<image::RgbImage> {
            let reader =
                image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png);
            let (w, h) = reader.into_dimensions().map_err(|_| "invalid_png")?;
            if w > 16384 || h > 16384 || w * h > 32_000_000 {
                return Err("invalid_capture_size".into());
            }
            image::load_from_memory_with_format(png, image::ImageFormat::Png)
                .map(|img| img.into_rgb8())
                .map_err(|_| "invalid_png".into())
        }
        let points = self.points();
        if points.is_empty() {
            return Err("pointer_action_required".into());
        }
        let old = decode(before)?;
        let new = decode(after)?;
        if old.dimensions() != new.dimensions() {
            return Ok(false);
        }
        let (width, height) = old.dimensions();
        const RADIUS: u32 = 16;
        for (x, y) in points {
            let (x, y) = (x as u32, y as u32);
            if x >= width || y >= height {
                return Err("outside_frame".into());
            }
            for j in y.saturating_sub(RADIUS)..=(y + RADIUS).min(height - 1) {
                for i in x.saturating_sub(RADIUS)..=(x + RADIUS).min(width - 1) {
                    if old.get_pixel(i, j) != new.get_pixel(i, j) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn target(&self) -> Option<&str> {
        match self {
            Self::Press { node } | Self::Focus { node } => Some(node),
            _ => None,
        }
    }

    // Both platforms hit-test the same path that they send. Interpolate in i64
    // so even signed coordinates on opposite sides of the desktop are safe.
    fn points(&self) -> Vec<(i32, i32)> {
        match *self {
            Self::Move { x, y } | Self::Click { x, y, .. } | Self::Scroll { x, y, .. } => {
                vec![(x, y)]
            }
            Self::Drag { x1, y1, x2, y2, .. } => {
                let steps = i64::from(x1.abs_diff(x2).max(y1.abs_diff(y2))).clamp(1, 32);
                let axis = |a: i32, b: i32, t: i64| {
                    (i64::from(a) + (i64::from(b) - i64::from(a)) * t / steps) as i32
                };
                (0..=steps)
                    .map(|i| (axis(x1, x2, i), axis(y1, y2, i)))
                    .collect()
            }
            _ => vec![],
        }
    }

    fn validate(&self, window: Option<&str>) -> Result<()> {
        match self {
            Self::Open { target } => return open_target(target).map(|_| ()),
            Self::Wait { ms } => {
                return if *ms <= MAX_WAIT_MS {
                    Ok(())
                } else {
                    Err("invalid_wait".into())
                };
            }
            Self::Click { count, .. } if !(1..=3).contains(count) => {
                return Err("invalid_click_count".into());
            }
            Self::Drag { x1, y1, x2, y2, .. } if x1 == x2 && y1 == y2 => {
                return Err("empty_drag".into());
            }
            Self::Click { modifiers, .. } | Self::Drag { modifiers, .. } => {
                validate_modifiers(modifiers)?
            }
            Self::Scroll { dx, dy, .. }
                if (*dx == 0 && *dy == 0) || dx.unsigned_abs().max(dy.unsigned_abs()) > 100 =>
            {
                return Err("invalid_scroll".into());
            }
            Self::Type { text, .. } if text.len() > 4096 || text.contains('\0') => {
                return Err("invalid_text".into());
            }
            Self::Type { text, .. } if text.is_empty() => return Err("empty_text".into()),
            Self::Key { key } => {
                chord(key)?;
            }
            _ => {}
        }
        if window.is_none_or(str::is_empty) {
            return Err("window_required".into());
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
enum OpenTarget<'a> {
    App(&'a str),
    Path(std::path::PathBuf),
}

// Permit a single application name or an existing directory/application path.
// Never interpret the target as a shell command, URI or list of arguments.
fn open_target(target: &str) -> Result<OpenTarget<'_>> {
    let name = target.trim();
    if name.is_empty()
        || name.starts_with('-')
        || name.chars().any(char::is_control)
        || name.contains("://")
    {
        return Err("invalid_open_target".into());
    }
    let path = std::path::Path::new(name);
    if path.is_dir()
        || (cfg!(windows)
            && path.is_file()
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe")))
    {
        return Ok(OpenTarget::Path(
            std::path::absolute(path).map_err(|e| e.to_string())?,
        ));
    }
    if name.contains(['/', '\\', ':', '"']) || path.exists() {
        return Err("invalid_open_target".into());
    }
    Ok(OpenTarget::App(name))
}

#[derive(Debug, Default)]
struct InputState {
    window: Option<Window>,
    pointer: Option<(i32, i32)>,
    editor: Option<platform::Editor>,
}

impl InputState {
    fn execute<B: Backend>(&mut self, backend: &B, w: &Window, action: &Action) -> Result<Receipt> {
        if !self.window.as_ref().is_some_and(|old| old.same_target(w)) {
            if self.editor.is_some() && matches!(action, Action::Type { .. } | Action::Key { .. }) {
                return Err("input_target_changed".into());
            }
            *self = Self {
                window: Some(w.clone()),
                ..Self::default()
            };
        }
        let points = action.points();
        if points.iter().any(|&(x, y)| !w.bounds.contains(x, y)) {
            return Err("outside_window".into());
        }
        // A snapshot target constrains the ordinary pointer/keyboard route.
        // Re-resolve immediately before each event, including inside batches.
        let element = match action {
            Action::Click {
                node: Some(id),
                x,
                y,
                ..
            } => {
                let (_, node) = lookup(backend, w, id)?;
                if !node.bounds.is_some_and(|b| b.contains(*x, *y)) {
                    return Err("stale_node".into());
                }
                None
            }
            Action::Type { node: Some(id), .. } => {
                let (target, node) = lookup(backend, w, id)?;
                if node.focused != Some(true) {
                    return Err("input_target_changed".into());
                }
                Some(target)
            }
            _ => action
                .target()
                .map(|id| lookup(backend, w, id).map(|v| v.0))
                .transpose()?,
        };
        if !matches!(
            action,
            Action::Move { .. } | Action::Type { .. } | Action::Key { .. }
        ) {
            self.editor = None;
        }
        let via = backend.perform(w, element.as_ref(), action, self)?;
        if let Action::Key { key } = action
            && matches!(key.as_str(), "tab" | "shift+tab" | "enter" | "escape")
        {
            self.editor = None;
        }
        if let Some(&position) = points.last() {
            self.pointer = Some(position);
        }
        Ok(Receipt {
            window: Some(w.id.clone()),
            via,
        })
    }
}

/// Coordinates are desktop units unless a frame or capture is supplied.
/// Desktop and App bind actions to an already observed window and stacking scope.
#[derive(Clone, Copy)]
pub enum Target<'a> {
    Window(Option<&'a str>),
    Frame(&'a str, &'a Frame),
    Capture(&'a Capture),
    Desktop(&'a Window),
    App(&'a Window),
}

impl Target<'_> {
    fn window(&self) -> Option<&str> {
        match self {
            Self::Window(id) => *id,
            Self::Frame(id, _) => Some(id),
            Self::Capture(c) => Some(&c.frame.window),
            Self::Desktop(w) | Self::App(w) => Some(&w.id),
        }
    }

    fn frame(&self) -> Option<&Frame> {
        match self {
            Self::Frame(_, frame) => Some(frame),
            Self::Capture(c) => Some(c.frame()),
            _ => None,
        }
    }
}

/// Clones share one input sequence. Independent controllers never share targets.
#[derive(Debug, Default, Clone)]
pub struct Control {
    background: bool,
    input: Arc<Mutex<InputState>>,
}

impl Control {
    pub fn new(background: bool) -> Self {
        Self {
            background,
            ..Self::default()
        }
    }

    /// Last posted pointer position in desktop units, independent of the system cursor.
    pub fn pointer(&self) -> Option<(i32, i32)> {
        self.input.lock().ok()?.pointer
    }

    /// A remembered click, not proof of focus. Delivery revalidates the editor.
    pub fn editor_window(&self) -> Option<String> {
        let state = self.input.lock().ok()?;
        state.editor.as_ref()?;
        Some(state.window.as_ref()?.id.clone())
    }

    fn run<T>(&self, f: impl FnOnce(&mut InputState) -> Result<T>) -> Result<T> {
        let mut input = self.input.lock().map_err(|_| "input_unavailable")?;
        let result = f(&mut input);
        if result.is_err() {
            // An input failure must not let a retry target a different field.
            input.pointer = None;
        }
        result
    }

    fn validate(&self, target: Target<'_>, action: &Action) -> Result<()> {
        let window = target.window();
        action.validate(window)?;
        if matches!(target, Target::Desktop(_) | Target::App(_))
            && (matches!(action, Action::Wait { .. } | Action::Open { .. })
                || (!self.background && action.target().is_some()))
        {
            return Err("window_action_required".into());
        }
        if !self.background && matches!(target, Target::App(_) | Target::Capture(_)) {
            return Err("background_required".into());
        }
        if self.background && matches!(action, Action::Open { .. }) {
            return Err("background_open_unsupported".into());
        }
        #[cfg(windows)]
        if self.background {
            platform::validate_background(action)?;
        }
        if self.background && !cfg!(any(windows, target_os = "macos")) {
            return Err("background_unsupported".into());
        }
        if let Some(frame) = target.frame() {
            if window != Some(frame.window.as_str()) {
                return Err("frame_window_mismatch".into());
            }
            if matches!(action, Action::Open { .. }) {
                return Err("invalid_frame_action".into());
            }
            // Check the whole batch before posting its first event.
            frame.map(
                Rect {
                    x: 0,
                    y: 0,
                    width: frame.size.0,
                    height: frame.size.1,
                },
                action,
            )?;
        }
        Ok(())
    }

    fn dispatch(
        &self,
        target: Target<'_>,
        action: &Action,
        input: &mut InputState,
    ) -> Result<Receipt> {
        if let Target::Desktop(w) | Target::App(w) = target {
            if self.background {
                return desktop::post(w, action, matches!(target, Target::App(_)), input);
            }
            #[cfg(any(windows, target_os = "macos"))]
            return platform::foreground_act(w, action, input);
            #[cfg(not(any(windows, target_os = "macos")))]
            return Err("foreground_unsupported".into());
        }
        let window = target.window();
        match action {
            Action::Wait { ms } => {
                std::thread::sleep(std::time::Duration::from_millis(*ms));
                Ok(Receipt {
                    window: None,
                    via: "wait",
                })
            }
            Action::Open { target } => {
                *input = InputState::default();
                platform::open(open_target(target)?)?;
                Ok(Receipt {
                    window: None,
                    via: "open",
                })
            }
            _ => {
                let w = resolve(window.ok_or("window_required")?)?;
                let mapped;
                let action = if let Some(frame) = target.frame() {
                    frame.check_owner(&w)?;
                    mapped = frame.map(w.bounds, action)?;
                    &mapped
                } else {
                    action
                };
                let backend = if self.background {
                    platform::Desktop::background()?
                } else {
                    platform::Desktop::connect()?
                };
                input.execute(&backend, &w, action)
            }
        }
    }

    /// Validate the whole batch before the first event, then recheck each target.
    pub fn act(&self, target: Target<'_>, actions: &[Action]) -> Result<Vec<Receipt>> {
        self.batch(target, actions, || match target {
            Target::Capture(c) => c.window().map(|_| ()),
            _ => Ok(()),
        })
    }
    fn batch(
        &self,
        target: Target<'_>,
        actions: &[Action],
        check: impl Fn() -> Result<()>,
    ) -> Result<Vec<Receipt>> {
        self.run(|input| {
            if actions.is_empty() {
                return Err("empty_actions".into());
            }
            for (i, a) in actions.iter().enumerate() {
                self.validate(target, a)
                    .map_err(|e| format!("action[{i}]: {e}"))?;
            }
            actions
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    check()
                        .and_then(|_| self.dispatch(target, a, input))
                        .map_err(|e| format!("action[{i}]: {e}"))
                })
                .collect()
        })
    }
}

fn validate_modifiers(mods: &[Modifier]) -> Result<()> {
    for (i, m) in mods.iter().enumerate() {
        if mods[..i].contains(m) {
            return Err("duplicate_modifier".into());
        }
        if (cfg!(target_os = "macos") && *m == Modifier::Win)
            || (cfg!(windows) && *m == Modifier::Cmd)
        {
            return Err("unsupported_modifier".into());
        }
    }
    Ok(())
}

fn chord(key: &str) -> Result<(Vec<Modifier>, &str)> {
    let mut parts = key.split('+');
    let key = parts.next_back().unwrap();
    let alnum = key.len() == 1
        && (key.as_bytes()[0].is_ascii_lowercase() || key.as_bytes()[0].is_ascii_digit());
    if !alnum && !crate::NAMED_KEYS.contains(&key) {
        return Err("unknown_key".into());
    }
    let mods = parts
        .map(|part| match part {
            "ctrl" => Ok(Modifier::Ctrl),
            "shift" => Ok(Modifier::Shift),
            "alt" => Ok(Modifier::Alt),
            "cmd" => Ok(Modifier::Cmd),
            "win" => Ok(Modifier::Win),
            _ => Err("invalid_modifier"),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    validate_modifiers(&mods)?;
    Ok((mods, key))
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use super::*;
    pub struct Desktop;
    #[derive(Debug)]
    pub enum Editor {}
    pub fn capture(_: &Window, _: (i32, i32)) -> Result<Vec<u8>> {
        unsupported()
    }
    impl Desktop {
        pub fn background() -> Result<Self> {
            unsupported()
        }
    }
    pub fn status() -> Status {
        Status {
            platform: std::env::consts::OS,
            supported: false,
            accessibility: None,
            input: None,
            screen_capture: None,
            background: false,
        }
    }
    fn unsupported<T>() -> Result<T> {
        Err("unsupported_platform".into())
    }
    pub fn display(_: Option<Rect>) -> Result<Window> {
        unsupported()
    }
    pub fn launch_app(_: &str) -> Result<()> {
        unsupported()
    }
    pub fn open(_: OpenTarget<'_>) -> Result<()> {
        unsupported()
    }
    pub fn windows() -> Result<Vec<Window>> {
        unsupported()
    }
    impl Backend for Desktop {
        type Element = ();
        fn connect() -> Result<Self> {
            unsupported()
        }
        fn root(&self, _: &Window) -> Result<()> {
            unsupported()
        }
        fn read(&self, _: &Window, _: &()) -> Result<Node> {
            unsupported()
        }
        fn children(&self, _: &(), _: usize) -> Result<Vec<()>> {
            unsupported()
        }
        fn perform(
            &self,
            _: &Window,
            _: Option<&()>,
            _: &Action,
            _: &mut InputState,
        ) -> Result<&'static str> {
            unsupported()
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
