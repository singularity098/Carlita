//! Creates a fake main window and fake "plugin editor" windows, then checks
//! that the editor host finds an editor by title, moves it into the main
//! window's area, cuts it down to the part an overlay leaves uncovered (with
//! a snapshot of it for the covered part), hides and shows it, and hands it
//! back.
//! Needs an X server (CI uses Xvfb); skipped when DISPLAY is not set.

use carlita_x11::*;
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::properties::WmSizeHints;
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

fn window(conn: &RustConnection, parent: Window, w: u16, h: u16, title: &[u8]) -> Window {
    let win = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        win,
        parent,
        10,
        10,
        w,
        h,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().background_pixel(0x00FF0000),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title,
    )
    .unwrap();
    win
}

/// The tests share the X server, and one takes any new window as an
/// editor: run them one at a time.
static X_SERVER: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn parent_of(conn: &RustConnection, w: Window) -> Window {
    conn.query_tree(w).unwrap().reply().unwrap().parent
}

fn wait<T>(host: &EditorHost, mut f: impl FnMut(HostEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match host.events().recv_timeout(Duration::from_millis(100)) {
            Ok(HostEvent::Unavailable(e)) => panic!("embedding unavailable: {e}"),
            Ok(e) => {
                if let Some(t) = f(e) {
                    return t;
                }
            }
            Err(_) => {}
        }
    }
    panic!("timed out");
}

/// Polls until `f` holds (the host works on its own connection).
fn until(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn embeds_hides_and_hands_back() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;

    let main = window(&conn, root, 800, 600, b"carlita-test-main");
    conn.map_window(main).unwrap();

    // A fixed-size editor.
    let editor = window(&conn, root, 200, 100, b"carlita-editor-42");
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((200, 100));
    hints.max_size = Some((200, 100));
    hints.set_normal_hints(&conn, editor).unwrap();
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 20,
        y: 50,
        width: 760,
        height: 500,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 42,
        title: "carlita-editor-42".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    let size = wait(&host, |e| match e {
        HostEvent::Attached { key, width, height } => Some((key, width, height)),
        HostEvent::NotFound { .. } => panic!("window not found"),
        _ => None,
    });
    assert_eq!(size, (42, 200, 100));

    // The editor sits in a holder inside the main window, centred in the
    // area and shown.
    let holder = parent_of(&conn, editor);
    assert_ne!(holder, root);
    assert_eq!(parent_of(&conn, holder), main);
    until(|| {
        let g = conn.get_geometry(holder).unwrap().reply().unwrap();
        (g.x, g.y, g.width, g.height) == (20 + 280, 50 + 200, 200, 100)
    });
    let viewable = |w| {
        conn.get_window_attributes(w)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
            == MapState::VIEWABLE
    };
    until(|| viewable(editor));

    let geometry = |w| {
        let g = conn.get_geometry(w).unwrap().reply().unwrap();
        (g.x, g.y, g.width, g.height)
    };

    // A sidebar slides over the left 350 px: the holder keeps the part to
    // its right, and the editor stays where it was inside it. A snapshot of
    // the whole editor (red) comes first.
    let left = Area {
        x: 350,
        y: 0,
        width: 450,
        height: 600,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: left,
    });
    let (x, y, w, h, rgba) = wait(&host, |e| match e {
        HostEvent::Snapshot {
            key: 42,
            x,
            y,
            width,
            height,
            rgba,
        } => Some((x, y, width, height, rgba)),
        _ => None,
    });
    assert_eq!((x, y, w, h), (300, 250, 200, 100));
    assert_eq!(rgba.len(), 200 * 100 * 4);
    assert_eq!(&rgba[..4], &[255, 0, 0, 255]);
    until(|| geometry(holder) == (350, 250, 150, 100));
    until(|| geometry(editor) == (-50, 0, 200, 100));
    assert!(viewable(editor));

    // Covered entirely: hidden, but still embedded.
    host.send(HostCommand::SetArea {
        area,
        uncovered: Area::default(),
    });
    until(|| !viewable(holder));
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    until(|| viewable(editor));
    until(|| geometry(holder) == (300, 250, 200, 100));
    until(|| geometry(editor) == (0, 0, 200, 100));

    // The editor moves itself inside the holder (toolkits do when they
    // resize, to where they were as a window of their own): it is put back.
    conn.configure_window(editor, &ConfigureWindowAux::new().x(400).y(300))
        .unwrap();
    conn.flush().unwrap();
    until(|| geometry(editor) == (0, 0, 200, 100));

    // It changes its own size and moves at once (a plugin's size menu): it
    // is centred again at its new size.
    conn.configure_window(
        editor,
        &ConfigureWindowAux::new()
            .x(500)
            .y(10)
            .width(300)
            .height(160),
    )
    .unwrap();
    conn.flush().unwrap();
    until(|| geometry(holder) == (20 + 230, 50 + 170, 300, 160));
    until(|| geometry(editor) == (0, 0, 300, 160));

    // Detached: back to an unmapped top-level window.
    host.send(HostCommand::Detach { key: 42 });
    until(|| parent_of(&conn, editor) == root);
    assert!(!viewable(editor));

    // A resizable editor is given the whole area, and losing it is reported.
    let editor2 = window(&conn, root, 300, 200, b"carlita-editor-43");
    conn.map_window(editor2).unwrap();
    conn.flush().unwrap();
    host.send(HostCommand::Attach {
        key: 43,
        title: "carlita-editor-43".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 43, .. }).then_some(())
    });
    until(|| {
        let g = conn.get_geometry(editor2).unwrap().reply().unwrap();
        (g.width, g.height) == (760, 500)
    });
    conn.destroy_window(editor2).unwrap();
    conn.flush().unwrap();
    wait(&host, |e| {
        matches!(e, HostEvent::Lost { key: 43 }).then_some(())
    });

    // A JUCE editor's window claims one fixed size (minimum = maximum =
    // its size), but the plugin says it can be resized: it fills the area.
    let editor3 = window(&conn, root, 300, 200, b"carlita-editor-44");
    let mut fixed = WmSizeHints::new();
    fixed.min_size = Some((300, 200));
    fixed.max_size = Some((300, 200));
    fixed.set_normal_hints(&conn, editor3).unwrap();
    conn.map_window(editor3).unwrap();
    conn.flush().unwrap();
    host.send(HostCommand::Attach {
        key: 44,
        title: "carlita-editor-44".into(),
        parent: main,
        resizable: true,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 44, .. }).then_some(())
    });
    until(|| {
        let g = conn.get_geometry(editor3).unwrap().reply().unwrap();
        (g.width, g.height) == (760, 500)
    });
    host.send(HostCommand::Detach { key: 44 });
    until(|| parent_of(&conn, editor3) == root);
}

/// An editor that does not use the title Carla gives it is still found: it
/// is the one new window of this process that appears after the request.
#[test]
fn finds_an_editor_with_its_own_title() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 800, 600, b"carlita-test-main-2");
    conn.map_window(main).unwrap();
    // Shown before the request: never taken.
    let other = window(&conn, root, 120, 80, b"some other program");
    conn.map_window(other).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 7,
        title: "carlita-editor-7".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    std::thread::sleep(Duration::from_millis(200));
    let editor = window(&conn, root, 240, 160, b"Xythos");
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    wait(&host, |e| match e {
        HostEvent::Attached { key: 7, .. } => Some(()),
        HostEvent::NotFound { .. } => panic!("window not found"),
        _ => None,
    });
    let holder = parent_of(&conn, editor);
    assert_eq!(parent_of(&conn, holder), main);
    assert_eq!(parent_of(&conn, other), root);
    host.send(HostCommand::Detach { key: 7 });
    until(|| parent_of(&conn, editor) == root);
}

/// The edge windows pass clicks over an editor on to the main window, F11
/// is reported even while the editor has the keyboard focus, and the focus
/// goes back to the main window when the pointer leaves the editor.
#[test]
fn edges_f11_and_focus() {
    use x11rb::protocol::xtest::ConnectionExt as _;
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    if conn
        .extension_information(x11rb::protocol::xtest::X11_EXTENSION_NAME)
        .unwrap()
        .is_none()
    {
        eprintln!("no XTEST; skipping");
        return;
    }

    let main = window(&conn, root, 800, 600, b"carlita-test-main-2");
    conn.change_window_attributes(
        main,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
    )
    .unwrap();
    conn.map_window(main).unwrap();
    let editor = window(&conn, root, 200, 100, b"carlita-editor-7");
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((200, 100));
    hints.max_size = Some((200, 100));
    hints.set_normal_hints(&conn, editor).unwrap();
    conn.change_window_attributes(
        editor,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::BUTTON_PRESS),
    )
    .unwrap();
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 7,
        title: "carlita-editor-7".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| match e {
        HostEvent::Attached { .. } => Some(()),
        HostEvent::NotFound { .. } => panic!("window not found"),
        _ => None,
    });
    // The editor is centred: x 300..500, y 250..350. An edge strip covers
    // the left half of the window, and so the editor's left half.
    host.send(HostCommand::SetEdges {
        parent: main,
        edges: vec![Area {
            x: 0,
            y: 0,
            width: 400,
            height: 600,
        }],
    });
    let viewable = |w| {
        conn.get_window_attributes(w)
            .unwrap()
            .reply()
            .unwrap()
            .map_state
            == MapState::VIEWABLE
    };
    until(|| viewable(editor));
    until(|| {
        let children = conn.query_tree(main).unwrap().reply().unwrap().children;
        children.len() == 2 && viewable(*children.last().unwrap())
    });
    let main_at = conn
        .translate_coordinates(main, root, 0, 0)
        .unwrap()
        .reply()
        .unwrap();
    let (ox, oy) = (main_at.dst_x, main_at.dst_y);

    // Drains this connection's events and returns the windows clicked.
    let clicked = |conn: &RustConnection| {
        conn.sync().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let mut out = Vec::new();
        while let Some(ev) = conn.poll_for_event().unwrap() {
            if let x11rb::protocol::Event::ButtonPress(b) = ev {
                out.push(b.event);
            }
        }
        out
    };
    let click = |x: i16, y: i16| {
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, ox + x, oy + y, 0)
            .unwrap();
        conn.xtest_fake_input(BUTTON_PRESS_EVENT, 1, 0, root, 0, 0, 0)
            .unwrap();
        conn.xtest_fake_input(BUTTON_RELEASE_EVENT, 1, 0, root, 0, 0, 0)
            .unwrap();
    };
    clicked(&conn);
    // Over the editor and the strip: the main window gets the click.
    click(350, 300);
    assert_eq!(clicked(&conn), vec![main]);
    // Over the editor alone: the editor does.
    click(450, 300);
    assert_eq!(clicked(&conn), vec![editor]);

    // F11 while the editor has the keyboard focus.
    conn.set_input_focus(InputFocus::PARENT, editor, x11rb::CURRENT_TIME)
        .unwrap();
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = map.keysyms_per_keycode as usize;
    let f11 = min
        + map
            .keysyms
            .chunks(per)
            .position(|s| s.contains(&0xffc8))
            .unwrap() as u8;
    conn.xtest_fake_input(KEY_PRESS_EVENT, f11, 0, root, 0, 0, 0)
        .unwrap();
    conn.xtest_fake_input(KEY_RELEASE_EVENT, f11, 0, root, 0, 0, 0)
        .unwrap();
    conn.flush().unwrap();
    wait(&host, |e| {
        matches!(e, HostEvent::ToggleFullscreen).then_some(())
    });

    // The pointer leaves the editor: the main window gets the focus back.
    let focus = |conn: &RustConnection| conn.get_input_focus().unwrap().reply().unwrap().focus;
    assert_eq!(focus(&conn), editor);
    conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, ox + 700, oy + 50, 0)
        .unwrap();
    conn.flush().unwrap();
    until(|| focus(&conn) == main);

    drop(host);
}

/// What the plugin in [`FakeCarla`] does when its window is resized.
#[derive(Clone, Copy)]
enum Plugin {
    /// Keeps 16:9 (as Modometer does): `checkSizeConstraint` gives the
    /// largest 16:9 size inside the one proposed.
    SixteenNine,
    /// Says it can be resized but keeps drawing at its own size in the
    /// top-left corner (as Superior Drummer does through yabridge): Carla
    /// resizes the wrapper it holds, but the window inside stays as it is.
    DoesNotFollow,
    /// Keeps 16:9 and follows its own window, as JUCE's and VSTGUI's
    /// editors do: when its window is resized to a size it does not take,
    /// it puts the window back to the nearest one it does, a moment later
    /// (from its own event loop).
    SixteenNineFollows,
}

/// Plays the part of Carla's own VST3 host (the pinned commit of its main
/// branch): `X11PluginUI` holds the plugin's window and follows it, and
/// `CarlaPluginVST3::handlePluginUIResized` asks the plugin about every new
/// size of its window. Returns the editor window, the plugin's window and
/// how many times the editor window changed size.
struct FakeCarla {
    host: Window,
    child: Window,
    resizes: std::sync::Arc<std::sync::atomic::AtomicU32>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    plugin_thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeCarla {
    fn start(title: &str, w: u16, h: u16, plugin: Plugin) -> FakeCarla {
        Self::start_with(title, w, h, plugin, false, Duration::from_millis(16))
    }

    /// `patched`: Carla resizes the plugin's window too when the plugin
    /// answers a size with another one (`vst3-ui-size.patch`). `idle`: how
    /// often Carla's idle runs (it waits while the engine loads plugins).
    fn start_with(
        title: &str,
        w: u16,
        h: u16,
        plugin: Plugin,
        patched: bool,
        idle: Duration,
    ) -> FakeCarla {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::sync::Arc;
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        // Like Carla's: no background, and it hears about its child.
        let host = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            host,
            root,
            0,
            0,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            host,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .unwrap();
        let child = window(&conn, host, w, h, b"plugin");
        conn.configure_window(child, &ConfigureWindowAux::new().x(0).y(0))
            .unwrap();
        conn.map_window(child).unwrap();
        if let Plugin::DoesNotFollow = plugin {
            let inner = window(&conn, child, w, h, b"wine");
            conn.configure_window(inner, &ConfigureWindowAux::new().x(0).y(0))
                .unwrap();
            conn.map_window(inner).unwrap();
        }
        let constrain = move |(w, h): (u32, u32)| match plugin {
            Plugin::SixteenNine | Plugin::SixteenNineFollows => {
                let w = w.min((h as f32 * 16.0 / 9.0).round() as u32);
                (w, (w as f32 * 9.0 / 16.0).round() as u32)
            }
            Plugin::DoesNotFollow => (w, h),
        };
        let mut min = WmSizeHints::new();
        min.min_size = Some((100, 56));
        min.set_normal_hints(&conn, host).unwrap();
        conn.map_window(host).unwrap();
        conn.flush().unwrap();

        let resizes = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let plugin_thread = matches!(plugin, Plugin::SixteenNineFollows).then(|| {
            let s = Arc::clone(&stop);
            std::thread::spawn(move || {
                let (conn, _) = x11rb::connect(None).unwrap();
                conn.change_window_attributes(
                    child,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )
                .unwrap();
                conn.flush().unwrap();
                let mut tick = 0u64;
                while !s.load(Ordering::Relaxed) {
                    let mut last = None;
                    while let Ok(Some(ev)) = conn.poll_for_event() {
                        if let x11rb::protocol::Event::ConfigureNotify(c) = ev {
                            last = Some((c.width as u32, c.height as u32));
                        }
                    }
                    if let Some(size) = last {
                        let c = constrain(size);
                        if c != size {
                            conn.configure_window(
                                child,
                                &ConfigureWindowAux::new().width(c.0).height(c.1),
                            )
                            .unwrap();
                            conn.flush().unwrap();
                        }
                    }
                    // An event loop that is not in step with Carla's.
                    tick += 1;
                    std::thread::sleep(Duration::from_millis(7 + tick * 13 % 23));
                }
            })
        });
        let (r, s) = (Arc::clone(&resizes), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            let mut ui = (w as u32, h as u32);
            let mut host_size = ui;
            while !s.load(Ordering::Relaxed) {
                // X11PluginUI::idle
                let (mut next_host, mut next_child) = (None, None);
                while let Ok(Some(ev)) = conn.poll_for_event() {
                    if let x11rb::protocol::Event::ConfigureNotify(c) = ev {
                        let size = (c.width as u32, c.height as u32);
                        if c.window == host {
                            next_host = Some(size);
                            if size != host_size {
                                host_size = size;
                                r.fetch_add(1, Ordering::Relaxed);
                            }
                        } else if c.window == child {
                            next_child = Some(size);
                        }
                    }
                }
                if let Some((cw, ch)) = next_child {
                    // applyHintsFromChildWindow, then follow the child.
                    min.set_normal_hints(&conn, host).unwrap();
                    conn.configure_window(host, &ConfigureWindowAux::new().width(cw).height(ch))
                        .unwrap();
                } else if let Some(size) = next_host {
                    conn.configure_window(
                        child,
                        &ConfigureWindowAux::new().width(size.0).height(size.1),
                    )
                    .unwrap();
                    // handlePluginUIResized. Its isResizingFromHost is
                    // always clear by now: uiIdle clears it in the same idle
                    // that set it.
                    if ui != size {
                        let c = constrain(size);
                        if c != size {
                            ui = c;
                            conn.configure_window(
                                host,
                                &ConfigureWindowAux::new().width(c.0).height(c.1),
                            )
                            .unwrap();
                            if patched {
                                conn.configure_window(
                                    child,
                                    &ConfigureWindowAux::new().width(c.0).height(c.1),
                                )
                                .unwrap();
                            }
                        } else {
                            ui = size; // on_size
                        }
                    }
                }
                conn.flush().unwrap();
                std::thread::sleep(idle);
            }
        });
        FakeCarla {
            host,
            child,
            resizes,
            stop,
            thread: Some(thread),
            plugin_thread,
        }
    }

    fn resizes(&self) -> u32 {
        self.resizes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Drop for FakeCarla {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.plugin_thread.take() {
            let _ = t.join();
        }
    }
}

/// A resizable editor that keeps its own shape settles at the largest size
/// it takes inside the area, centred, rather than flipping between that and
/// the area's size; one that does not follow a new size is given its own
/// size back, centred, rather than drawing in the top-left corner.
#[test]
fn editors_that_keep_their_shape_or_size() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 800, 600, b"carlita-test-main-4");
    conn.map_window(main).unwrap();
    conn.flush().unwrap();
    let geometry = |w| {
        let g = conn.get_geometry(w).unwrap().reply().unwrap();
        (g.x, g.y, g.width, g.height)
    };

    let host = EditorHost::spawn();
    let area = Area {
        x: 20,
        y: 50,
        width: 760,
        height: 500,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });

    // 16:9 inside 760 x 500 is 760 x 428.
    let carla = FakeCarla::start("carlita-editor-60", 400, 225, Plugin::SixteenNine);
    host.send(HostCommand::Attach {
        key: 60,
        title: "carlita-editor-60".into(),
        parent: main,
        resizable: true,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 60, .. }).then_some(())
    });
    std::thread::sleep(Duration::from_millis(2500));
    let settled = carla.resizes();
    assert_eq!((geometry(carla.host).2, geometry(carla.host).3), (760, 428));
    assert_eq!(
        (geometry(carla.child).2, geometry(carla.child).3),
        (760, 428)
    );
    let holder = parent_of(&conn, carla.host);
    assert_eq!(geometry(holder), (20, 50 + 36, 760, 428));
    assert!(settled <= 6, "the editor changed size {settled} times");
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(carla.resizes(), settled, "the editor keeps changing size");
    host.send(HostCommand::Detach { key: 60 });
    until(|| parent_of(&conn, carla.host) == root);
    drop(carla);

    let carla = FakeCarla::start("carlita-editor-61", 300, 200, Plugin::DoesNotFollow);
    host.send(HostCommand::Attach {
        key: 61,
        title: "carlita-editor-61".into(),
        parent: main,
        resizable: true,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 61, .. }).then_some(())
    });
    until(|| {
        let holder = parent_of(&conn, carla.host);
        geometry(carla.host) == (0, 0, 300, 200)
            && geometry(holder) == (20 + 230, 50 + 150, 300, 200)
    });
    // And it stays so when the area changes.
    let smaller = Area { width: 700, ..area };
    host.send(HostCommand::SetArea {
        area: smaller,
        uncovered: smaller,
    });
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(geometry(carla.host), (0, 0, 300, 200));
    host.send(HostCommand::Detach { key: 61 });
    until(|| parent_of(&conn, carla.host) == root);
    drop(carla);

    // Carla's window has no background of its own, so where the plugin's
    // window does not cover it, the old picture stayed: Carlita paints it.
    let bare = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        bare,
        root,
        0,
        0,
        300,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        bare,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"carlita-editor-62",
    )
    .unwrap();
    let mut fixed = WmSizeHints::new();
    fixed.min_size = Some((300, 200));
    fixed.max_size = Some((300, 200));
    fixed.set_normal_hints(&conn, bare).unwrap();
    let plugin = window(&conn, bare, 100, 200, b"plugin");
    conn.configure_window(plugin, &ConfigureWindowAux::new().x(0).y(0))
        .unwrap();
    conn.map_window(plugin).unwrap();
    conn.map_window(bare).unwrap();
    conn.flush().unwrap();
    host.send(HostCommand::Attach {
        key: 62,
        title: "carlita-editor-62".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 62, .. }).then_some(())
    });
    until(|| {
        let img = conn
            .get_image(ImageFormat::Z_PIXMAP, bare, 200, 100, 1, 1, !0)
            .unwrap()
            .reply()
            .unwrap();
        img.data[..3] == [0x1a, 0x15, 0x15]
    });
    host.send(HostCommand::Detach { key: 62 });
    until(|| parent_of(&conn, bare) == root);
}

#[test]
fn wine_editors_hear_where_they_are() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 800, 600, b"carlita-test-main-7");
    conn.map_window(main).unwrap();

    // A yabridge editor: Carla's window, yabridge's wrapper in it, and
    // Wine's window in that.
    let editor = window(&conn, root, 300, 200, b"carlita-editor-70");
    let mut fixed = WmSizeHints::new();
    fixed.min_size = Some((300, 200));
    fixed.max_size = Some((300, 200));
    fixed.set_normal_hints(&conn, editor).unwrap();
    let wrapper = window(&conn, editor, 300, 200, b"");
    let wine = window(&conn, wrapper, 300, 200, b"Superior Drummer 3");
    conn.change_property8(
        PropMode::REPLACE,
        wine,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"sdrummer3.exe\0sdrummer3.exe\0",
    )
    .unwrap();
    for w in [wrapper, wine] {
        conn.configure_window(w, &ConfigureWindowAux::new().x(0).y(0))
            .unwrap();
        conn.map_window(w).unwrap();
    }
    conn.change_window_attributes(
        wine,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
    )
    .unwrap();
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 70,
        title: "carlita-editor-70".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 70, .. }).then_some(())
    });

    // Where Wine was last told it is, from the synthetic ConfigureNotify
    // events it got (real ones say where it is in its parent).
    let mut told = None;
    let read_told = |told: &mut Option<(i16, i16)>| {
        while let Some(ev) = conn.poll_for_event().unwrap() {
            if let x11rb::protocol::Event::ConfigureNotify(c) = ev {
                if c.window == wine && c.response_type & 0x80 != 0 {
                    *told = Some((c.x, c.y));
                }
            }
        }
    };
    let on_screen = || {
        let t = conn
            .translate_coordinates(wine, root, 0, 0)
            .unwrap()
            .reply()
            .unwrap();
        (t.dst_x, t.dst_y)
    };

    // Once shown, in the middle of the area.
    until(|| {
        read_told(&mut told);
        told.is_some() && told == Some(on_screen())
    });
    assert_eq!(on_screen(), (10 + 250, 10 + 200));

    // Moving the main window (as dragging Carlita's window does) tells it
    // again.
    conn.configure_window(main, &ConfigureWindowAux::new().x(300).y(150))
        .unwrap();
    conn.flush().unwrap();
    until(|| {
        read_told(&mut told);
        told == Some((300 + 250, 150 + 200))
    });

    host.send(HostCommand::Detach { key: 70 });
    until(|| parent_of(&conn, editor) == root);
}

/// An editor that keeps its shape and follows its own window (as JUCE's
/// do) is resized once and then left alone, with Carla patched to resize
/// the plugin's window along with its own, and with Carla as it is; and it
/// still fills the area when Carla's idle is slow to answer (while the
/// engine loads the other plugins of a preset), rather than being taken for
/// one that does not follow its window.
#[test]
fn editors_that_keep_their_shape_settle_at_once() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 800, 600, b"carlita-test-main-6");
    conn.map_window(main).unwrap();
    conn.flush().unwrap();
    let size = |w| {
        let g = conn.get_geometry(w).unwrap().reply().unwrap();
        (g.width, g.height)
    };
    let host = EditorHost::spawn();
    let area = Area {
        x: 20,
        y: 50,
        width: 760,
        height: 500,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    let cases = [
        (true, 16, 2),
        (false, 16, 4),
        (true, 400, 2),
        (false, 400, 4),
    ];
    for (i, (patched, idle, most)) in cases.into_iter().enumerate() {
        let key = 70 + i as u64;
        let title = format!("carlita-editor-{key}");
        let carla = FakeCarla::start_with(
            &title,
            400,
            225,
            Plugin::SixteenNineFollows,
            patched,
            Duration::from_millis(idle),
        );
        host.send(HostCommand::Attach {
            key,
            title,
            parent: main,
            resizable: true,
            slow: false,
        });
        wait(&host, |e| {
            matches!(e, HostEvent::Attached { key: k, .. } if k == key).then_some(())
        });
        std::thread::sleep(Duration::from_millis(1500 + 6 * idle));
        let settled = carla.resizes();
        let case = format!("patched {patched}, idle every {idle} ms");
        assert_eq!(size(carla.host), (760, 428), "{case}");
        assert_eq!(size(carla.child), (760, 428), "{case}");
        assert!(
            settled <= most,
            "{case}: the editor changed size {settled} times"
        );
        std::thread::sleep(Duration::from_millis(500 + 3 * idle));
        assert_eq!(carla.resizes(), settled, "{case}: it keeps changing size");
        host.send(HostCommand::Detach { key });
        until(|| parent_of(&conn, carla.host) == root);
        drop(carla);
    }
}

#[test]
fn editors_that_resize_themselves_are_reported() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 800, 600, b"carlita-test-main-7");
    conn.map_window(main).unwrap();
    let editor = window(&conn, root, 300, 200, b"carlita-editor-80");
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 20,
        y: 50,
        width: 760,
        height: 500,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 80,
        title: "carlita-editor-80".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 80, .. }).then_some(())
    });
    // Past the settling time after embedding, the plugin resizes its own
    // window (a resize corner, dragged, in steps): reported once it keeps
    // its size.
    std::thread::sleep(Duration::from_millis(2300));
    for (w, h) in [(350, 230), (420, 260), (500, 300)] {
        conn.configure_window(editor, &ConfigureWindowAux::new().width(w).height(h))
            .unwrap();
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    let started = Instant::now();
    let size = wait(&host, |e| match e {
        HostEvent::Resized { key, width, height } => Some((key, width, height)),
        _ => None,
    });
    assert_eq!(size, (80, 500, 300));
    assert!(started.elapsed() >= Duration::from_millis(200));

    host.send(HostCommand::Detach { key: 80 });
    until(|| parent_of(&conn, editor) == root);
}

#[test]
fn snapshots_follow_the_editor_when_the_area_changes() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 1100, 800, b"carlita-test-main-8");
    conn.map_window(main).unwrap();
    // A fixed-size editor.
    let editor = window(&conn, root, 200, 100, b"carlita-editor-90");
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((200, 100));
    hints.max_size = Some((200, 100));
    hints.set_normal_hints(&conn, editor).unwrap();
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 20,
        y: 50,
        width: 760,
        height: 500,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 90,
        title: "carlita-editor-90".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 90, .. }).then_some(())
    });

    // Something covers the editor's top (the track bar, brought down while
    // the window is dragged): a snapshot of it, where it is.
    let below = Area {
        x: 0,
        y: 280,
        width: 1100,
        height: 520,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: below,
    });
    let at = wait(&host, |e| match e {
        HostEvent::Snapshot { key: 90, x, y, .. } => Some((x, y)),
        _ => None,
    });
    assert_eq!(at, (300, 250));

    // The window is maximized: the editor is centred in the larger area,
    // and its snapshot goes with it rather than staying behind.
    let large = Area {
        x: 20,
        y: 50,
        width: 1060,
        height: 700,
    };
    host.send(HostCommand::SetArea {
        area: large,
        uncovered: large,
    });
    let moved = wait(&host, |e| match e {
        HostEvent::SnapshotMoved { key: 90, x, y } => Some((x, y)),
        HostEvent::SnapshotStale { key: 90 } => panic!("snapshot dropped, not moved"),
        _ => None,
    });
    assert_eq!(moved, (20 + 430, 50 + 300));

    // The area gets too short for the editor, which is cut off: the
    // snapshot no longer matches it and goes.
    let short = Area {
        x: 20,
        y: 50,
        width: 1060,
        height: 80,
    };
    host.send(HostCommand::SetArea {
        area: short,
        uncovered: short,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::SnapshotStale { key: 90 }).then_some(())
    });

    host.send(HostCommand::Detach { key: 90 });
    until(|| parent_of(&conn, editor) == root);
}

#[test]
fn an_editor_that_appears_under_the_toast_is_shown_whole_first() {
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 1100, 800, b"carlita-test-main-9");
    conn.map_window(main).unwrap();
    let editor = window(&conn, root, 200, 100, b"carlita-editor-91");
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((200, 100));
    hints.max_size = Some((200, 100));
    hints.set_normal_hints(&conn, editor).unwrap();
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    // The toast is up (a preset was just loaded) and covers the bottom of
    // where the editor goes.
    let host = EditorHost::spawn();
    let area = Area {
        x: 20,
        y: 50,
        width: 760,
        height: 500,
    };
    let above_toast = Area {
        height: 250,
        ..area
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: above_toast,
    });
    let attached_at = Instant::now();
    host.send(HostCommand::Attach {
        key: 91,
        title: "carlita-editor-91".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 91, .. }).then_some(())
    });
    let holder_height = || {
        let holder = parent_of(&conn, editor);
        conn.get_geometry(holder).unwrap().reply().unwrap().height
    };
    // Whole at first, so it draws itself before its snapshot is taken...
    until(|| holder_height() == 100);
    // ... then cut above the toast, with a snapshot of it under the toast.
    wait(&host, |e| {
        matches!(e, HostEvent::Snapshot { key: 91, .. }).then_some(())
    });
    assert!(attached_at.elapsed() >= Duration::from_millis(500));
    // (The editor is centred: 250 to 350; the toast starts at 300.)
    until(|| holder_height() == 50);

    host.send(HostCommand::Detach { key: 91 });
    until(|| parent_of(&conn, editor) == root);
}

/// A message in the middle of the window ("Loaded ...") shows through a hole
/// in the editor, which stays where it is and whole around it.
#[test]
fn a_message_shows_through_a_hole() {
    use x11rb::protocol::shape::{ConnectionExt as _, SK};
    use x11rb::protocol::xtest::ConnectionExt as _;
    if std::env::var_os("DISPLAY").is_none() {
        eprintln!("no DISPLAY; skipping");
        return;
    }
    let _x = X_SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let main = window(&conn, root, 800, 600, b"carlita-test-main-10");
    conn.map_window(main).unwrap();
    let editor = window(&conn, root, 400, 300, b"carlita-editor-92");
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((400, 300));
    hints.max_size = Some((400, 300));
    hints.set_normal_hints(&conn, editor).unwrap();
    conn.map_window(editor).unwrap();
    conn.flush().unwrap();

    let host = EditorHost::spawn();
    let area = Area {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    host.send(HostCommand::Attach {
        key: 92,
        title: "carlita-editor-92".into(),
        parent: main,
        resizable: false,
        slow: false,
    });
    wait(&host, |e| {
        matches!(e, HostEvent::Attached { key: 92, .. }).then_some(())
    });
    let holder = parent_of(&conn, editor);
    let geometry = |w| {
        let g = conn.get_geometry(w).unwrap().reply().unwrap();
        (g.x, g.y, g.width, g.height)
    };
    let shape = || {
        let r = conn.shape_get_rectangles(holder, SK::BOUNDING).unwrap();
        let mut r: Vec<_> = (r.reply().unwrap().rectangles.iter())
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect();
        r.sort_by_key(|r| (r.1, r.0));
        r
    };
    // The window under the pointer, there: the main window or its child.
    let under = |x: i16, y: i16| {
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, root, 10 + x, 10 + y, 0)
            .unwrap();
        conn.query_pointer(main).unwrap().reply().unwrap().child
    };
    let drain = || while host.events().try_recv().is_ok() {};
    until(|| geometry(holder) == (200, 150, 400, 300));
    until(|| shape() == [(0, 0, 400, 300)]);
    // Let it draw itself (see `SNAPSHOT_SETTLE`).
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(under(400, 300), holder);

    // The message comes up: a snapshot of the editor for its corners, and
    // the hole; the editor itself neither moves nor changes size.
    let hole = Area {
        x: 300,
        y: 280,
        width: 200,
        height: 40,
    };
    host.send(HostCommand::SetHole(hole));
    wait(&host, |e| {
        matches!(e, HostEvent::Snapshot { key: 92, .. }).then_some(())
    });
    let around = [
        (0, 0, 400, 130),
        (0, 130, 100, 40),
        (300, 130, 100, 40),
        (0, 170, 400, 130),
    ];
    until(|| shape() == around);
    assert_eq!(geometry(holder), (200, 150, 400, 300));
    assert_eq!(geometry(editor), (0, 0, 400, 300));
    // A click on the message reaches the main window, one beside it the
    // editor.
    assert_eq!(under(400, 300), x11rb::NONE);
    assert_eq!(under(250, 300), holder);

    // Something covers the editor's bottom meanwhile: cut right away (there
    // is a snapshot), with the hole where it was. No new snapshot, which
    // would have the message in it.
    drain();
    let above = Area {
        height: 400,
        ..area
    };
    host.send(HostCommand::SetArea {
        area,
        uncovered: above,
    });
    until(|| geometry(holder) == (200, 150, 400, 250));
    let cut = [
        (0, 0, 400, 130),
        (0, 130, 100, 40),
        (300, 130, 100, 40),
        (0, 170, 400, 80),
    ];
    until(|| shape() == cut);

    // The message goes: the hole closes, and the cut stays.
    host.send(HostCommand::SetHole(Area::default()));
    until(|| shape() == [(0, 0, 400, 250)]);
    assert_eq!(geometry(holder), (200, 150, 400, 250));
    while let Ok(e) = host.events().try_recv() {
        assert!(!matches!(e, HostEvent::Snapshot { .. }));
    }
    host.send(HostCommand::SetArea {
        area,
        uncovered: area,
    });
    until(|| geometry(holder) == (200, 150, 400, 300));
    until(|| shape() == [(0, 0, 400, 300)]);
    assert_eq!(under(400, 300), holder);

    host.send(HostCommand::Detach { key: 92 });
    until(|| parent_of(&conn, editor) == root);
}
