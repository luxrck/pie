//! Layout of a shared display or a private application. All input still
//! resolves to one real, identity-checked native window.
//! Capture policy follows Freefall 9c899c0 (MIT, see the workspace LICENSE).
use super::*;

impl Rect {
    fn right(self) -> i32 {
        self.x.saturating_add(self.width)
    }
    fn bottom(self) -> i32 {
        self.y.saturating_add(self.height)
    }

    fn intersection(self, other: Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = self.right().min(other.right()).saturating_sub(x);
        let height = self.bottom().min(other.bottom()).saturating_sub(y);
        (width > 0 && height > 0).then_some(Rect {
            x,
            y,
            width,
            height,
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn overlap_area(self, other: Self) -> i64 {
        self.intersection(other)
            .map_or(0, |r| i64::from(r.width) * i64::from(r.height))
    }

    // Both operands have already been clipped to one display.
    fn union(self, other: Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect {
            x,
            y,
            width: self.right().max(other.right()) - x,
            height: self.bottom().max(other.bottom()) - y,
        }
    }

    fn padded(self, limit: Rect) -> Rect {
        const PAD: i32 = 8;
        let x = self.x.saturating_sub(PAD).max(limit.x);
        let y = self.y.saturating_sub(PAD).max(limit.y);
        Rect {
            x,
            y,
            width: self.right().saturating_add(PAD).min(limit.right()) - x,
            height: self.bottom().saturating_add(PAD).min(limit.bottom()) - y,
        }
    }

    // Split only previously visible pixels. No covered area is counted twice.
    fn subtract(self, cover: Rect, out: &mut Vec<Rect>) {
        let Some(r) = self.intersection(cover) else {
            out.push(self);
            return;
        };
        let strips = [
            Rect {
                height: r.y - self.y,
                ..self
            },
            Rect {
                y: r.bottom(),
                height: self.bottom() - r.bottom(),
                ..self
            },
            Rect {
                x: self.x,
                width: r.x - self.x,
                ..r
            },
            Rect {
                x: r.right(),
                width: self.right() - r.right(),
                ..r
            },
        ];
        out.extend(strips.into_iter().filter(|r| r.width > 0 && r.height > 0));
    }
}

impl Window {
    pub(super) fn sensitive(&self) -> bool {
        fn normalized(name: &str) -> String {
            name.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        }
        let app = normalized(self.app.rsplit(['/', '\\']).next().unwrap_or_default());
        let app = app.strip_suffix("exe").unwrap_or(&app);
        matches!(app, "passwords" | "密码" | "密碼" | "securityagent")
            || [
                "1password",
                "bitwarden",
                "keepass",
                "dashlane",
                "lastpass",
                "protonpass",
                "credentialuibroker",
                "seahorse",
                "gcrprompter",
                "kwalletmanager",
            ]
            .iter()
            .any(|prefix| app.starts_with(prefix))
            || (app == "explorer" && normalized(&self.title) == "credentialmanager")
            || (app.starts_with("kwalletd") && normalized(&self.title) == "kdewallet")
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub(super) fn display_window(id: usize, bounds: Rect) -> Window {
    Window {
        id: format!("display:{id}"),
        pid: 0,
        process_start: None,
        app: String::new(),
        title: String::new(),
        bounds,
    }
}

pub fn launch_app(name: &str) -> Result<()> {
    let OpenTarget::App(name) = open_target(name)? else {
        return Err("app_name_required".into());
    };
    platform::launch_app(name)
}

#[derive(Serialize)]
pub struct Layout {
    pub surface: Window,
    pub windows: Vec<Window>,
    pub hidden: Vec<String>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub modal: std::collections::BTreeMap<String, String>,
    pub visible: std::collections::BTreeMap<String, Vec<Rect>>,
}

fn desktop_stack(private: bool) -> Result<Vec<Window>> {
    #[cfg(windows)]
    if !private {
        return platform::screen_stack();
    }
    let _ = private;
    windows()
}

pub fn desktop_layout(binding: Option<(u32, u64)>) -> Result<Layout> {
    scoped_layout(binding, None)
}

/// Restrict a shared Windows host to the selected packaged application.
pub fn scoped_layout(binding: Option<(u32, u64)>, app: Option<&str>) -> Result<Layout> {
    let mut stack = desktop_stack(binding.is_some())?;
    let anchor = if let Some((pid, start)) = binding {
        restrict_app(&mut stack, pid, start, app);
        Some(stack.first().ok_or("app_window_not_found")?.bounds)
    } else {
        None
    };
    let layout = layout(platform::display(anchor)?, stack, binding)?;
    #[cfg(target_os = "macos")]
    if binding.is_none() {
        let mut layout = layout;
        let covers = platform::covers()?;
        for window in &layout.windows {
            let Some(parts) = layout.visible.get_mut(&window.id) else {
                continue;
            };
            let mut next = Vec::new();
            for front in covers.iter().filter(|v| v.pid != window.pid) {
                for part in parts.drain(..) {
                    part.subtract(front.bounds, &mut next);
                }
                std::mem::swap(parts, &mut next);
                if parts.is_empty() {
                    break;
                }
            }
        }
        return Ok(layout);
    }
    Ok(layout)
}

fn restrict_app(stack: &mut Vec<Window>, pid: u32, start: u64, app: Option<&str>) {
    stack.retain(|w| {
        w.pid == pid && w.process_start == Some(start) && app.is_none_or(|id| w.app == id)
    });
}

fn layout(
    mut surface: Window,
    mut stack: Vec<Window>,
    binding: Option<(u32, u64)>,
) -> Result<Layout> {
    let screen = surface.bounds;
    stack.retain(|w| {
        screen.intersection(w.bounds).is_some()
            && binding.is_none_or(|(pid, start)| w.pid == pid && w.process_start == Some(start))
    });
    if let Some((pid, start)) = binding {
        let crop = stack
            .iter()
            .filter_map(|w| screen.intersection(w.bounds))
            .reduce(Rect::union)
            .ok_or("app_window_not_found")?;
        surface.bounds = crop.padded(screen);
        surface.id = format!("app:{pid}:{}", surface.id);
        surface.pid = pid;
        surface.process_start = Some(start);
        surface.app = stack[0].app.clone();
    }
    let mut hidden = Vec::new();
    let mut visible = std::collections::BTreeMap::new();
    for (i, w) in stack.iter().enumerate() {
        if w.sensitive() || w.app.is_empty() {
            hidden.push(w.id.clone());
        }
        let mut parts: Vec<_> = screen.intersection(w.bounds).into_iter().collect();
        let mut next = Vec::new();
        for front in &stack[..i] {
            if parts.is_empty() {
                break;
            }
            for part in parts.drain(..) {
                part.subtract(front.bounds, &mut next);
            }
            std::mem::swap(&mut parts, &mut next);
        }
        visible.insert(w.id.clone(), parts);
    }
    Ok(Layout {
        surface,
        #[cfg(windows)]
        modal: platform::modal_owners(&stack),
        #[cfg(not(windows))]
        modal: Default::default(),
        windows: stack,
        hidden,
        visible,
    })
}

/// Reproject exactly the pixels presented to the model, including private crop offsets.
pub fn map_pointer(bounds: Rect, frame: [u32; 2], action: Action) -> Result<Action> {
    if !matches!(
        action,
        Action::Click { .. } | Action::Move { .. } | Action::Scroll { .. } | Action::Drag { .. }
    ) {
        return Err("pointer_action_required".into());
    }
    let [w, h] = frame;
    let size = (
        i32::try_from(w).map_err(|_| "invalid_capture_size")?,
        i32::try_from(h).map_err(|_| "invalid_capture_size")?,
    );
    bounds.map_pixels(size, action)
}

/// Never redirect an input to a newly exposed window or a recycled PID.
pub(super) fn post(
    expected: &Window,
    action: &Action,
    private: bool,
    input: &mut InputState,
) -> Result<Receipt> {
    let stack = desktop_stack(private)?;
    let expected = stack
        .iter()
        .find(|w| w.same_target(expected))
        .ok_or("window_changed")?;
    for (x, y) in action.points() {
        if stack.iter().find(|w| {
            (!private || (w.pid == expected.pid && w.app == expected.app))
                && w.bounds.contains(x, y)
        }) != Some(expected)
        {
            return Err("point_obscured".into());
        }
    }
    input.execute(&platform::Desktop::background()?, expected, action)
}

/// Private capture never reads display pixels. Inputs are the target process's
/// individual one-pixel-per-point window captures, in front-to-back order.
pub fn compose_windows(
    bounds: Rect,
    layers: Vec<(Rect, Vec<u8>)>,
    max_width: u32,
) -> Result<(u32, u32, Vec<u8>)> {
    dimensions(bounds, None)?;
    if max_width == 0 || layers.is_empty() {
        return Err("invalid_capture_size".into());
    }
    use image::{Rgba, RgbaImage, imageops};
    let mut out = RgbaImage::from_pixel(
        bounds.width as u32,
        bounds.height as u32,
        Rgba([0, 0, 0, 255]),
    );
    // Decode one layer at a time. Overlay clips offscreen pixels, handles
    // transparent corners and keeps the output opaque over black.
    for (rect, png) in layers.into_iter().rev() {
        dimensions(rect, None)?;
        let img = capture_png(&png, Some((rect.width as u32, rect.height as u32)))?;
        imageops::overlay(
            &mut out,
            &img,
            i64::from(rect.x) - i64::from(bounds.x),
            i64::from(rect.y) - i64::from(bounds.y),
        );
    }
    if max_width < out.width() {
        let (_, h) = dimensions(bounds, Some(max_width as i32))?;
        out = imageops::resize(&out, max_width, h as u32, imageops::FilterType::Triangle);
    }
    let mut png = std::io::Cursor::new(Vec::new());
    out.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|_| "png_encoding_failed")?;
    Ok((out.width(), out.height(), png.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pid: u32, id: &str, x: i32) -> Window {
        Window {
            id: id.into(),
            app: "Test".into(),
            title: String::new(),
            pid,
            process_start: Some(123),
            bounds: Rect {
                x,
                y: -50,
                width: 200,
                height: 150,
            },
        }
    }

    #[test]
    fn shared_host_is_filtered_before_selecting_display_and_crop() {
        let mut calc = row(5, "5:2", 100);
        calc.app = "Package!Calculator".into();
        let mut sibling = row(5, "5:1", -400);
        sibling.app = "Package!Settings".into();
        let mut reused = calc.clone();
        reused.process_start = Some(124);
        let mut stack = vec![sibling, reused, calc.clone()];
        restrict_app(&mut stack, 5, 123, Some(&calc.app));
        assert_eq!(stack, vec![calc]);
    }

    #[test]
    fn private_crop_only_includes_the_bound_process_instance() {
        let mut display = row(0, "display:1", -500);
        display.bounds.width = 1000;
        let mut reused = row(5, "5:20", 250);
        reused.process_start = Some(124);
        let app = layout(
            display.clone(),
            vec![
                row(9, "9:10", -450),
                row(5, "5:1", -200),
                row(5, "5:2", 0),
                reused,
            ],
            Some((5, 123)),
        )
        .unwrap();
        assert_eq!(app.windows.len(), 2);
        assert_eq!(
            app.surface.bounds,
            Rect {
                x: -208,
                y: -50,
                width: 416,
                height: 150
            }
        );
        assert!(layout(display, app.windows, Some((5, 777))).is_err());
        let a = map_pointer(
            app.surface.bounds,
            [208, 75],
            Action::Move { x: 100, y: 24 },
        )
        .unwrap();
        assert_eq!(a.points(), [(-7, -1)]);
        assert!(
            map_pointer(
                app.surface.bounds,
                [208, 75],
                Action::Move { x: 208, y: 24 }
            )
            .is_err()
        );
    }

    #[test]
    fn screen_preserves_z_order_and_marks_visible_vault_pixels() {
        let mut vault = row(5, "5:1", 50);
        vault.app = "Bitwarden".into();
        let screen = layout(
            row(0, "display:1", 0),
            vec![row(1, "1:2", -50), vault],
            None,
        )
        .unwrap();
        assert_eq!(screen.hidden, ["5:1"]);
        assert_eq!(screen.visible["5:1"][0].x, 150);
        assert_eq!(screen.windows[0].id, "1:2");
    }

    #[test]
    fn visible_regions_are_disjoint_and_clipped_to_display() {
        let display = row(0, "display:1", 0);
        let mut top = row(1, "front", 30);
        top.bounds = Rect {
            x: 30,
            y: 0,
            width: 15,
            height: 20,
        };
        let back = row(2, "back", -100);
        let view = layout(
            display,
            vec![top.clone(), back.clone(), row(3, "covered", -100)],
            None,
        )
        .unwrap();
        let pieces = &view.visible["back"];
        assert!(view.visible["covered"].is_empty());
        assert_eq!(
            pieces.iter().map(|r| r.width * r.height).sum::<i32>(),
            100 * 150 - 15 * 20
        );
        for (i, part) in pieces.iter().enumerate() {
            assert_eq!(part.intersection(view.surface.bounds), Some(*part));
            assert!(part.intersection(top.bounds).is_none());
            assert!(pieces[..i].iter().all(|r| part.intersection(*r).is_none()));
        }
    }

    #[test]
    fn private_image_clips_edges_and_preserves_transparent_corners() {
        use image::{Rgba, RgbaImage};
        fn encode(image: RgbaImage) -> Vec<u8> {
            let mut png = std::io::Cursor::new(Vec::new());
            image.write_to(&mut png, image::ImageFormat::Png).unwrap();
            png.into_inner()
        }
        let crop = Rect {
            x: -4,
            y: 10,
            width: 6,
            height: 4,
        };
        let rect = Rect {
            width: 3,
            height: 2,
            ..crop
        };
        let mut front = RgbaImage::from_pixel(3, 2, Rgba([255, 0, 0, 255]));
        front.put_pixel(0, 0, Rgba([255, 0, 0, 0]));
        let layers = vec![
            (rect, encode(front)),
            (
                Rect { x: -5, ..rect },
                encode(RgbaImage::from_pixel(3, 2, Rgba([0, 0, 255, 255]))),
            ),
        ];
        let (_, _, bytes) = compose_windows(crop, layers.clone(), 6).unwrap();
        let image = capture_png(&bytes, Some((6, 4))).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(3, 0).0, [0, 0, 0, 255]);
        let (w, h, _) = compose_windows(crop, layers, 3).unwrap();
        assert_eq!((w, h), (3, 2));
        assert_eq!(
            compose_windows(crop, vec![(rect, bytes)], 6).unwrap_err(),
            "stale_frame"
        );
    }

    #[test]
    fn sensitive_window_detection_checks_owner_not_browser_title() {
        let mut window = row(3, "app", 0);
        window.title = "Credential Manager".into();
        assert!(!window.sensitive());
        for app in [
            "Explorer.EXE",
            "1Password",
            "密码",
            "KeePassXC",
            "Proton Pass",
        ] {
            window.app = app.into();
            assert!(window.sensitive(), "{app}");
        }
    }
}
