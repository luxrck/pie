use super::*;
use std::cell::Cell;

struct Fake {
    label: Cell<&'static str>,
    disabled: Cell<bool>,
    wide_menu: bool,
    calls: Cell<usize>,
    unreadable: Cell<Option<usize>>,
    root_error: Cell<Option<&'static str>>,
}
fn window() -> Window {
    Window {
        id: "42:9".into(),
        pid: 42,
        process_start: None,
        app: "Test".into(),
        title: "Fixture".into(),
        bounds: Rect {
            x: -100,
            y: 10,
            width: 200,
            height: 90,
        },
    }
}

#[test]
fn input_state_is_local_to_a_controller_and_survives_waits() {
    let backend = Fake::connect().unwrap();
    let control = Control::new(true);
    let second_call = control.clone();
    let other = Control::new(true);
    let mut w = window();
    let post =
        |w: &Window, action: Action| control.run(|input| input.execute(&backend, w, &action));
    post(&w, Action::Move { x: 12, y: 30 }).unwrap();
    second_call
        .act(Target::Window(None), &[Action::Wait { ms: 0 }])
        .unwrap();
    assert_eq!(second_call.pointer(), Some((12, 30)));
    assert_eq!(other.pointer(), None);
    w.title.push('*');
    post(
        &w,
        Action::Type {
            node: None,
            text: "hello".into(),
        },
    )
    .unwrap();
    assert_eq!(control.pointer(), Some((12, 30)));
    w.process_start = Some(7);
    post(&w, Action::Key { key: "left".into() }).unwrap();
    assert_eq!(control.pointer(), None);
    post(
        &w,
        parse(r#"{"action":"drag","x1":12,"y1":30,"x2":22,"y2":40}"#),
    )
    .unwrap();
    assert_eq!(control.pointer(), Some((22, 40)));
    assert!(post(&w, Action::Move { x: 999, y: 30 }).is_err());
    assert_eq!(control.pointer(), None);
}

#[test]
fn mapped_target_ignores_title_only() {
    let original = window();
    let mut live = original.clone();
    live.title = "An entirely different title".into();
    assert!(original.same_target(&live));
    for changed in [
        Window {
            pid: 43,
            ..live.clone()
        },
        Window {
            process_start: Some(1),
            ..live.clone()
        },
        Window {
            id: "42:10".into(),
            ..live.clone()
        },
        Window {
            app: "Other".into(),
            ..live.clone()
        },
        Window {
            bounds: Rect {
                x: 0,
                ..live.bounds
            },
            ..live
        },
    ] {
        assert!(!original.same_target(&changed));
    }
}

impl Backend for Fake {
    type Element = usize;
    fn connect() -> Result<Self> {
        Ok(Self {
            label: Cell::new("Accept"),
            disabled: Cell::new(false),
            wide_menu: false,
            calls: Cell::new(0),
            unreadable: Cell::new(None),
            root_error: Cell::new(None),
        })
    }
    fn root(&self, _: &Window) -> Result<usize> {
        if let Some(error) = self.root_error.take() {
            return Err(error.into());
        }
        Ok(0)
    }
    fn skip_scan_error(error: &str) -> bool {
        error == "unreadable"
    }
    fn read(&self, _: &Window, e: &usize) -> Result<Node> {
        if self.unreadable.get() == Some(*e) {
            return Err("unreadable".into());
        }
        Ok(match *e {
            0 => Node {
                role: "window".into(),
                ..Default::default()
            },
            1 if self.wide_menu => Node {
                role: "AXMenu".into(),
                ..Default::default()
            },
            1 => Node {
                role: "button".into(),
                name: self.label.get().into(),
                bounds: Some(Rect {
                    x: -90,
                    y: 15,
                    width: 80,
                    height: 20,
                }),
                enabled: Some(!self.disabled.get()),
                ..Default::default()
            },
            2 => Node {
                protected: true,
                name: "secret".into(),
                value: Some("secret".into()),
                ..Default::default()
            },
            _ => Node {
                role: "label".into(),
                ..Default::default()
            },
        })
    }
    fn children(&self, e: &usize, max: usize) -> Result<Vec<usize>> {
        match *e {
            0 if self.wide_menu => Ok((1..=MAX_NODES).take(max).collect()),
            1 if self.wide_menu => Ok(vec![MAX_NODES + 1]),
            0 => Ok(vec![1, 2].into_iter().take(max).collect()),
            1 => Ok((3..MAX_NODES + 10).take(max).collect()),
            2 => panic!("protected children must not be read"),
            _ => Ok(vec![]),
        }
    }
    fn perform(
        &self,
        _: &Window,
        el: Option<&usize>,
        a: &Action,
        _: &mut InputState,
    ) -> Result<&'static str> {
        if a.target().is_some() {
            assert_eq!(el, Some(&1));
        }
        self.calls.set(self.calls.get() + 1);
        Ok("mock")
    }
}
#[test]
fn late_ax_registration_only_retries_observation() {
    let b = Fake::connect().unwrap();
    let w = window();
    b.root_error.set(Some("ax_window_not_found"));
    let count = Cell::new(0);
    let tree = observe_tree(&b, 0, || {
        let mut current = w.clone();
        count.set(count.get() + 1);
        current.bounds.x = count.get();
        Ok(current)
    })
    .unwrap();
    assert_eq!(tree.window.bounds.x, 2);
    b.root_error.set(Some("ax_window_not_found"));
    assert_eq!(
        lookup(&b, &w, &tree.nodes[0].id).unwrap_err(),
        "ax_window_not_found"
    );
    b.root_error.set(Some("window_changed"));
    assert_eq!(
        observe_tree(&b, 0, || Ok(w.clone())).unwrap_err(),
        "window_changed"
    );
}

#[test]
fn incomplete_scan_keeps_sibling_paths_and_strict_lookup() {
    let b = Fake::connect().unwrap();
    let w = window();
    let full = scan(&b, &w, MAX_DEPTH).unwrap();
    b.unreadable.set(Some(1));
    let partial = scan(&b, &w, MAX_DEPTH).unwrap();
    assert!(partial.truncated);
    assert_eq!(partial.nodes.len(), 2);
    assert_eq!(partial.nodes[1].id, full.nodes.last().unwrap().id);
    assert!(partial.nodes[1].protected);
    assert_eq!(lookup(&b, &w, &full.nodes[1].id).unwrap_err(), "unreadable");
    b.unreadable.set(Some(0));
    assert_eq!(scan(&b, &w, MAX_DEPTH).unwrap_err(), "unreadable");
}

#[test]
fn bounded_and_redacted() {
    let b = Fake::connect().unwrap();
    let t = scan(&b, &window(), MAX_DEPTH).unwrap();
    assert_eq!(t.nodes.len(), MAX_NODES);
    assert!(t.truncated);
    assert!(!serde_json::to_string(&t).unwrap().contains("secret"));
    let root = scan(&b, &window(), 0).unwrap();
    assert_eq!(root.nodes.len(), 1);
    assert!(root.truncated);
    assert!(scan(&b, &window(), MAX_DEPTH + 1).is_err());
    let protected = t.nodes.last().unwrap();
    assert_eq!(protected.parent.as_deref(), Some(t.nodes[0].id.as_str()));
    let a = Action::Focus {
        node: protected.id.clone(),
    };
    assert_eq!(
        InputState::default()
            .execute(&b, &window(), &a)
            .unwrap_err(),
        "protected_node"
    );
    assert_eq!(b.calls.get(), 0);
}
#[test]
fn element_ids_are_local_to_one_filtered_snapshot() {
    let raw = scan(&Fake::connect().unwrap(), &window(), 1).unwrap();
    let first = raw.snapshot(Some(100), 150, "").unwrap();
    let next = raw.snapshot(None, 1, "accept").unwrap();
    let token = format!("{}:0", first.id);
    let row = first.element(&token).unwrap();
    assert_eq!(row.rect, Some([5, 2, 40, 10]));
    assert_eq!(row.id, raw.nodes[1].id);
    assert_eq!(next.element(&token).unwrap_err(), "stale_element");
    assert_eq!(
        first.element(&format!("{}:1", first.id)).unwrap_err(),
        "disabled_node"
    );
    for invalid in [
        "",
        "-1",
        "+0",
        "00",
        " 0",
        "0:0",
        "100000000000000000000000",
    ] {
        assert!(first.element(&format!("{}:{invalid}", first.id)).is_err());
    }
}

#[test]
fn guarded_click_and_write_never_follow_a_reused_row() {
    let backend = Fake::connect().unwrap();
    let w = window();
    let tree = scan(&backend, &w, 1).unwrap();
    let id = tree.nodes[1].id.clone();
    let mut state = InputState::default();
    let click = |x| Action::Click {
        node: Some(id.clone()),
        x,
        y: 20,
        button: Button::Left,
        count: 1,
        modifiers: vec![],
    };
    state.execute(&backend, &w, &click(-80)).unwrap();
    assert_eq!(
        state.execute(&backend, &w, &click(40)).unwrap_err(),
        "stale_node"
    );
    let write = Action::Type {
        node: Some(id.clone()),
        text: "draft".into(),
    };
    assert_eq!(
        state.execute(&backend, &w, &write).unwrap_err(),
        "input_target_changed"
    );
    backend.disabled.set(true);
    assert_eq!(
        state.execute(&backend, &w, &click(-80)).unwrap_err(),
        "disabled_node"
    );
    backend.label.set("Discard");
    assert_eq!(
        state.execute(&backend, &w, &click(-80)).unwrap_err(),
        "stale_node"
    );
    assert_eq!(backend.calls.get(), 1);
}

#[test]
fn revalidate_across_independent_calls() {
    let t = scan(&Fake::connect().unwrap(), &window(), 1).unwrap();
    let a = Action::Press {
        node: t.nodes[1].id.clone(),
    };
    let b = Fake::connect().unwrap();
    InputState::default().execute(&b, &window(), &a).unwrap();
    b.disabled.set(true);
    assert_eq!(
        InputState::default()
            .execute(&b, &window(), &a)
            .unwrap_err(),
        "disabled_node"
    );
    b.label.set("Different");
    assert_eq!(
        InputState::default()
            .execute(&b, &window(), &a)
            .unwrap_err(),
        "stale_node"
    );
    b.label.set("Accept");
    let mut other = window();
    other.id = "42:10".into();
    assert_eq!(
        InputState::default().execute(&b, &other, &a).unwrap_err(),
        "stale_node"
    );
    assert_eq!(b.calls.get(), 1);
}
fn parse(json: &str) -> Action {
    serde_json::from_str(json).unwrap()
}

#[test]
fn ten_actions_round_trip() {
    let request = r#"[
        {"action":"press","node":"abc"},
        {"action":"focus","node":"abc"},
        {"action":"move","x":-100,"y":10},
        {"action":"click","x":0,"y":10},
        {"action":"drag","x1":-1,"y1":10,"x2":50,"y2":50,"modifiers":["alt"]},
        {"action":"scroll","x":2,"y":10,"dx":3,"dy":-2},
        {"action":"key","key":"shift+f12"},
        {"action":"type","text":"你好"},
        {"action":"open","target":"Safari"},
        {"action":"wait","ms":10000}
    ]"#;
    let actions: Vec<Action> = serde_json::from_str(request).unwrap();
    assert_eq!(actions.len(), 10);
    for (i, a) in actions.iter().enumerate() {
        let wire = serde_json::to_string(a).unwrap();
        assert_eq!(serde_json::to_string(&parse(&wire)).unwrap(), wire);
        a.validate(Some("42:9")).unwrap();
        assert_eq!(a.validate(None).is_ok(), i >= 8);
    }
    assert!(
        matches!(&actions[3],Action::Click{button:Button::Left,count:1,modifiers,..} if modifiers.is_empty())
    );
    assert!(matches!(
        parse(r#"{"action":"scroll","x":10,"y":10,"lines":-1}"#),
        Action::Scroll { dx: 0, dy: -1, .. }
    ));
}

#[test]
fn path_and_bounds() {
    let b = Fake::connect().unwrap();
    let drag = parse(r#"{"action":"drag","x1":-100,"y1":10,"x2":99,"y2":55}"#);
    assert_eq!(drag.points().first(), Some(&(-100, 10)));
    assert_eq!(drag.points().last(), Some(&(99, 55)));
    assert!(drag.points().len() > 2);
    InputState::default().execute(&b, &window(), &drag).unwrap();
    for a in [
        r#"{"action":"click","x":100,"y":30}"#,
        r#"{"action":"move","x":-101,"y":30}"#,
        r#"{"action":"drag","x1":-100,"y1":10,"x2":101,"y2":30}"#,
        r#"{"action":"drag","x1":-2147483648,"y1":10,"x2":2147483647,"y2":30}"#,
        r#"{"action":"scroll","x":0,"y":100,"dy":1}"#,
        r#"{"action":"press","node":"0.100000:bad"}"#,
    ] {
        assert!(
            InputState::default()
                .execute(&b, &window(), &parse(a))
                .is_err()
        );
    }
    assert_eq!(b.calls.get(), 1);
}

#[test]
fn invalid_payloads_are_rejected() {
    for bad in [
        r#"{"action":"press","node":"x","x":123}"#,
        r#"{"action":"click","x":42}"#,
        r#"{"action":"set_value","node":"n","value":"s"}"#,
        r#"{"action":"click","x":0,"y":0,"button":"back"}"#,
        r#"{"action":"wait","ms":-1}"#,
        r#"{"action":"click","x":0,"y":0,"modifiers":["other"]}"#,
    ] {
        assert!(serde_json::from_str::<Action>(bad).is_err());
    }
    for bad in [
        r#"{"action":"scroll","x":0,"y":10,"dx":-2147483648}"#,
        r#"{"action":"scroll","x":0,"y":10,"dy":0}"#,
        r#"{"action":"click","x":0,"y":10,"count":4}"#,
        r#"{"action":"click","x":0,"y":10,"count":0}"#,
        r#"{"action":"drag","x1":2,"y1":2,"x2":2,"y2":2}"#,
        r#"{"action":"drag","x1":2,"y1":2,"x2":5,"y2":5,"modifiers":["alt","alt"]}"#,
        r#"{"action":"type","text":"\u0000"}"#,
        r#"{"action":"wait","ms":10001}"#,
    ] {
        assert!(parse(bad).validate(Some("42:9")).is_err(), "{bad}");
    }
}

#[test]
fn shortcuts() {
    assert_eq!(
        chord("ctrl+shift+a").unwrap(),
        (vec![Modifier::Ctrl, Modifier::Shift], "a")
    );
    for key in ["home", "end", "pageup", "pagedown", "alt+f4", "f1", "f12"] {
        assert!(chord(key).is_ok());
    }
    for key in [
        "",
        "cmd+",
        "ctrl+ctrl+x",
        "a+b",
        "shift+abc",
        "f0",
        "f13",
        "f01",
    ] {
        assert!(chord(key).is_err());
    }
}

#[test]
fn wait_and_batch_preflight() {
    let start = std::time::Instant::now();
    let receipts = Control::default()
        .act(
            Target::Window(None),
            &[Action::Wait { ms: 1 }, Action::Wait { ms: 5 }],
        )
        .unwrap();
    assert!(start.elapsed() >= std::time::Duration::from_millis(6));
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0].window, None);
    assert!(Control::default().act(Target::Window(None), &[]).is_err());
    let actions = [Action::Move { x: 0, y: 0 }, Action::Wait { ms: 10001 }];
    assert_eq!(
        Control::default()
            .act(Target::Window(Some("missing")), &actions)
            .unwrap_err(),
        "action[1]: invalid_wait"
    );
    assert_eq!(
        Control::default()
            .act(Target::Window(None), &actions[..1])
            .unwrap_err(),
        "action[0]: window_required"
    );
}
#[test]
fn open_accepts_only_app_names_and_paths() {
    assert_eq!(
        open_target("TextEdit").unwrap(),
        OpenTarget::App("TextEdit")
    );
    assert!(matches!(open_target(".").unwrap(),OpenTarget::Path(p) if p.is_absolute()));
    for target in [
        "",
        "--args",
        "https://example.org",
        "./missing/name",
        "Cargo.toml",
        "x\0y",
    ] {
        assert!(open_target(target).is_err(), "{target}");
    }
}

#[test]
fn frame_maps_pixels_after_move_and_rejects_resize() {
    let frame: Frame = "42:9/200x90/400x180".parse().unwrap();
    assert_eq!(frame.to_string(), "42:9/200x90/400x180");
    let mut b = window().bounds;
    for json in [
        r#"{"action":"click","x":200,"y":90}"#,
        r#"{"action":"move","x":200,"y":90}"#,
        r#"{"action":"scroll","x":200,"y":90,"dy":1}"#,
    ] {
        assert_eq!(frame.map(b, &parse(json)).unwrap().points(), [(0, 55)]);
    }
    b.x = 500;
    let drag = parse(r#"{"action":"drag","x1":0,"y1":0,"x2":399,"y2":179}"#);
    let points = frame.map(b, &drag).unwrap().points();
    assert_eq!(points.first(), Some(&(500, 10)));
    assert_eq!(points.last(), Some(&(699, 99)));
    b.width += 1;
    assert_eq!(frame.map(b, &drag).unwrap_err(), "stale_frame");
}

#[test]
fn frame_batch_fails_before_dispatch() {
    let control = Control::default();
    let frame = "42:9/200x90/400x180".parse().unwrap();
    let w = Target::Frame("42:9", &frame);
    let first = Action::Move { x: 1, y: 2 };
    assert_eq!(
        control
            .validate(Target::Frame("42:8", &frame), &first)
            .unwrap_err(),
        "frame_window_mismatch"
    );
    let second = Action::Move { x: 400, y: 3 };
    assert_eq!(
        control.act(w, &[first, second]).unwrap_err(),
        "action[1]: outside_frame"
    );
    assert_eq!(
        control
            .validate(w, &Action::Move { x: -1, y: 0 })
            .unwrap_err(),
        "outside_frame"
    );
    let drag = parse(r#"{"action":"drag","x1":0,"y1":0,"x2":1,"y2":0}"#);
    assert_eq!(control.validate(w, &drag).unwrap_err(), "empty_drag");
}

#[test]
fn background_never_launches_or_activates_an_app() {
    let control = Control::new(true);
    let open = Action::Open {
        target: "PieCUFixture".into(),
    };
    assert_eq!(
        control
            .validate(Target::Window(Some("42:9")), &open)
            .unwrap_err(),
        "background_open_unsupported"
    );
    #[cfg(not(any(windows, target_os = "macos")))]
    assert_eq!(
        control
            .validate(Target::Window(Some("42:9")), &Action::Move { x: 0, y: 0 })
            .unwrap_err(),
        "background_unsupported"
    );
}

#[test]
fn capture_size_and_frame_validation() {
    let b = window().bounds;
    assert_eq!(dimensions(b, None).unwrap(), (200, 90));
    assert_eq!(dimensions(b, Some(101)).unwrap(), (101, 45));
    for bad in [0, -1, 16385, i32::MAX] {
        assert!(dimensions(b, Some(bad)).is_err());
    }
    assert!(
        dimensions(
            Rect {
                height: i32::MAX,
                ..b
            },
            Some(16384)
        )
        .is_err()
    );
    for bad in [
        "",
        "/1x1/1x1",
        "42:9/1x1/0x1",
        "42:9/-1x1/1x1",
        "42:9/1x1/1x1/2",
    ] {
        assert!(bad.parse::<Frame>().is_err());
    }
}

#[test]
fn control_checks_stream_before_each_step_and_preflights_batch() {
    let checks = Cell::new(0);
    let guard = || {
        checks.set(checks.get() + 1);
        if checks.get() == 2 {
            Err("stream_stopped".to_owned())
        } else {
            Ok(())
        }
    };
    let control = Control::default();
    let result = control.batch(
        Target::Window(None),
        &[
            Action::Wait { ms: 0 },
            Action::Wait {
                ms: MAX_WAIT_MS + 1,
            },
        ],
        guard,
    );
    assert_eq!(result.unwrap_err(), "action[1]: invalid_wait");
    assert_eq!(checks.get(), 0);
    let result = control.batch(
        Target::Window(None),
        &[
            Action::Wait { ms: 0 },
            Action::Wait { ms: 0 },
            Action::Wait { ms: 0 },
        ],
        guard,
    );
    assert_eq!(result.unwrap_err(), "action[1]: stream_stopped");
    assert_eq!(checks.get(), 2);
}

#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn stream_is_explicitly_unsupported() {
    assert_eq!(
        Capture::open("42:1", None).err().as_deref(),
        Some("stream_unsupported")
    );
}

#[test]
fn target_check_ignores_distant_pixels_but_checks_the_drag_path() {
    fn png(mark: Option<(u32, u32)>) -> Vec<u8> {
        let mut pixels = image::RgbImage::new(160, 100);
        if let Some((x, y)) = mark {
            pixels.put_pixel(x, y, image::Rgb([255, 255, 255]));
        }
        let mut data = std::io::Cursor::new(Vec::new());
        pixels.write_to(&mut data, image::ImageFormat::Png).unwrap();
        data.into_inner()
    }
    let original = png(None);
    let click = parse(r#"{"action":"click","x":1,"y":2}"#);
    let drag = parse(r#"{"action":"drag","x1":1,"y1":2,"x2":159,"y2":98}"#);
    let middle = png(Some((80, 50)));
    assert!(click.same_target(&original, &middle).unwrap());
    assert!(!click.same_target(&original, &png(Some((0, 0)))).unwrap());
    assert!(!drag.same_target(&original, &middle).unwrap());
    assert!(!drag.same_target(&original, &png(Some((159, 99)))).unwrap());
    assert!(drag.same_target(&original, &png(Some((1, 99)))).unwrap());
    assert!(click.same_target(&original, b"garbage").is_err());
}

#[test]
fn reused_pid_invalidates_frames_and_node_ids() {
    let b = Fake::connect().unwrap();
    let mut w = window();
    w.process_start = Some(100);
    let frame = Frame::new(&w, (200, 90));
    let token = frame.to_string().parse::<Frame>().unwrap();
    assert_eq!(token, frame);
    let root = scan(&b, &w, 0).unwrap().nodes[0].id.clone();
    for next in [Some(200), None] {
        w.process_start = next;
        assert_eq!(token.check_owner(&w).unwrap_err(), "window_owner_changed");
        assert_eq!(lookup(&b, &w, &root).unwrap_err(), "stale_node");
    }
}

#[test]
fn secure_rects_mask_outwards_and_clip_to_image() {
    let data = image::RgbImage::from_pixel(100, 45, image::Rgb([255, 255, 255]));
    let mut png = std::io::Cursor::new(Vec::new());
    data.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let field = Rect {
        x: -110,
        y: 13,
        width: 25,
        height: 9,
    };
    let masked = mask_png(png.get_ref(), window().bounds, &[field]).unwrap();
    let pixels = image::load_from_memory(&masked).unwrap().into_rgb8();
    assert_eq!(pixels.get_pixel(0, 1).0, [0, 0, 0]);
    assert_eq!(pixels.get_pixel(7, 5).0, [0, 0, 0]);
    assert_eq!(pixels.get_pixel(12, 1).0, [255, 255, 255]);
    assert_eq!(
        mask_png(
            png.get_ref(),
            window().bounds,
            &[Rect { width: 0, ..field }]
        )
        .unwrap_err(),
        "protected_bounds_unavailable"
    );
}

#[test]
fn menu_children_displace_pending_siblings_without_renumbering() {
    let backend = Fake {
        wide_menu: true,
        ..Fake::connect().unwrap()
    };
    let w = window();
    let tree = scan(&backend, &w, MAX_DEPTH).unwrap();
    assert!(tree.truncated);
    assert_eq!(tree.nodes.len(), MAX_NODES);
    let child = &tree.nodes[2];
    assert_eq!(child.parent.as_ref(), Some(&tree.nodes[1].id));
    assert_eq!(lookup(&backend, &w, &child.id).unwrap().0, MAX_NODES + 1);
}
