use anyhow::{Context, Result};
use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::properties::WmSizeHints;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConfigureNotifyEvent, ConfigureWindowAux,
    ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, ImageFormat, ImageOrder, InputFocus,
    MapState, ModMask, NotifyDetail, NotifyMode, Rectangle, StackMode, UnmapNotifyEvent, Window,
    WindowClass, CONFIGURE_NOTIFY_EVENT, UNMAP_NOTIFY_EVENT,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;

/// How long to keep looking for an editor window after it was requested.
const FIND_TIMEOUT: Duration = Duration::from_secs(30);
/// The same for slow editors (Windows plugins: Wine and yabridge can take
/// well over 15 s to open a large editor, and Carla only shows its window
/// once the plugin has finished).
const SLOW_FIND_TIMEOUT: Duration = Duration::from_secs(120);
/// How often to look for requested windows (new windows also trigger a look).
const SEARCH_INTERVAL: Duration = Duration::from_millis(100);
/// How long to wait for a window with the editor's title before taking a
/// new window from Carlita's own processes instead. Some editors do not use
/// the title Carla gives them.
const FALLBACK_AFTER: Duration = Duration::from_millis(1500);
/// How long to wait for the window manager to let go of an editor window.
const WITHDRAW_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the area must keep its size before resizable editors are
/// resized to it. While the main window is being resized the area changes
/// many times a second, and an editor resized at each step falls behind
/// (it flickers, draws only part of itself, and some crash).
const RESIZE_SETTLE: Duration = Duration::from_millis(300);

/// How long after it is embedded an editor is still settling: if it changes
/// its own size then, it is fitted to the area again. Carla 2.5 follows a
/// plugin's own early resizes (JUCE's editors make some while they open)
/// and undid the first fit.
const EMBED_SETTLE: Duration = Duration::from_secs(2);
/// An editor that changes size by itself, back and forth between two sizes,
/// four times within this long is flipping (see `Embedded::flipping`).
const FLIP_WINDOW: Duration = Duration::from_millis(1500);
/// How often an editor that went back to a size it turned down is given
/// the size it took instead, before Carlita stops trying.
const MAX_REASKS: u32 = 10;
/// How long after giving an editor a size to wait for Carla to resize the
/// window the plugin is in, before deciding that the plugin did not follow
/// (see `Embedder::check_content`). Carla only does it from its idle, which
/// can wait while the engine is busy (loading the other plugins of a
/// preset).
const CONTENT_PATIENCE: Duration = Duration::from_secs(4);
/// How often to put an editor back if something (a window manager) takes it
/// out of Carlita's window again.
const MAX_REEMBED: u32 = 5;
/// The colour behind an editor (Carlita's background, #15151a).
const HOLDER_RGB: u32 = 0x0015_151a;
/// The X keysym of F11.
const KEYSYM_F11: u32 = 0xffc8;
/// Presses of F11 closer together than this (key repeat) count once.
const KEY_REPEAT: Duration = Duration::from_millis(350);
/// How long after the main window (or an editor in it) moved to tell Wine
/// editors where they are on screen (see `tell_wine_positions`): after the
/// moves have settled, and after yabridge's own word on it.
const POSITION_SETTLE: Duration = Duration::from_millis(120);
/// How often to check that Wine editors still know where they are, in case
/// a move was missed.
const POSITION_CHECK: Duration = Duration::from_secs(1);
/// How long an editor is shown whole, once it appears, before an overlay
/// that covers only part of it (the toast, a hover tip, an edge strip's tab)
/// cuts it down. The part cut off shows the editor's snapshot, which is
/// taken as the cut starts: an editor that appeared with the toast already
/// up (a preset loaded) had none, and one just opened had not drawn yet, so
/// the strip under the toast stayed empty (Xythos' bottom bar, for one).
const SNAPSHOT_SETTLE: Duration = Duration::from_millis(600);

/// The part of the main window an editor may use, in physical pixels
/// relative to the main window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Area {
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// The part both areas share (empty if none).
    pub fn intersect(&self, o: &Area) -> Area {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.width as i32).min(o.x + o.width as i32);
        let y1 = (self.y + self.height as i32).min(o.y + o.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return Area::default();
        }
        Area {
            x: x0,
            y: y0,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        }
    }

    /// What is left of it around `hole` (which lies in it): the parts above,
    /// below, left and right of it, relative to its own corner.
    fn around(&self, hole: &Area) -> Vec<Rectangle> {
        let (w, h) = (self.width as i32, self.height as i32);
        let (x0, y0) = (hole.x - self.x, hole.y - self.y);
        let (x1, y1) = (x0 + hole.width as i32, y0 + hole.height as i32);
        [
            (0, 0, w, y0),
            (0, y1, w, h - y1),
            (0, y0, x0, y1 - y0),
            (x1, y0, w - x1, y1 - y0),
        ]
        .into_iter()
        .filter(|&(_, _, w, h)| w > 0 && h > 0)
        .map(|(x, y, w, h)| Rectangle {
            x: x as i16,
            y: y as i16,
            width: w as u16,
            height: h as u16,
        })
        .collect()
    }
}

pub enum HostCommand {
    /// Look for the window titled `title` and show it inside `parent` (the
    /// main window's X11 id). Send it before the editor is opened: if no
    /// window gets that title, a window that appears afterwards from
    /// Carlita's own processes is taken instead.
    Attach {
        key: u64,
        title: String,
        parent: u32,
        /// The plugin says its editor can be resized. Its window's size
        /// hints may still claim a fixed size: JUCE gives an embedded
        /// editor's window a minimum and maximum of its current size, and
        /// Carla copies them onto the editor window.
        resizable: bool,
        /// The editor may take a long time to open (a Windows plugin):
        /// keep looking for it for longer.
        slow: bool,
    },
    /// Stop showing the editor and hand its window back.
    Detach {
        key: u64,
    },
    /// Where editors are shown (`area`), and the part of it nothing covers
    /// (`uncovered`): an editor is cut down to that part while a sidebar or
    /// the track bar slides over the area, and hidden when it is empty.
    SetArea {
        area: Area,
        uncovered: Area,
    },
    /// Where the main window shows a message over the middle of the editor
    /// (empty for none): a hole is left there in the editor, which goes on
    /// working around it. Clicks in the hole reach the main window.
    SetHole(Area),
    /// The main window (`parent`) and its edge strips. Invisible input-only
    /// windows are kept over the strips, above every editor, so touches and
    /// the mouse there reach the main window even where an editor lies
    /// under them (X passes the input on to the parent, which is the main
    /// window). F11 is also taken from the main window and everything in it,
    /// editors included ([`HostEvent::ToggleFullscreen`]).
    SetEdges {
        parent: u32,
        edges: Vec<Area>,
    },
    Shutdown,
}

pub enum HostEvent {
    /// The editor window was found and is shown in the main window.
    Attached {
        key: u64,
        width: u32,
        height: u32,
    },
    NotFound {
        key: u64,
    },
    /// The editor window went away (closed or crashed).
    Lost {
        key: u64,
    },
    /// A picture of the editor as it was just before something started to
    /// cover it, to draw where the editor is while it is cut down or hidden.
    /// `x` and `y` are in physical pixels relative to the main window;
    /// `rgba` holds `width * height` pixels.
    Snapshot {
        key: u64,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// The editor changed its own size (a plugin's resize corner, dragged,
    /// or its own size menu) and has kept it for a moment: the main window
    /// may follow, so the area fits it again. `width` and `height` are in
    /// physical pixels.
    Resized {
        key: u64,
        width: u32,
        height: u32,
    },
    /// The editor changed size, so its last snapshot no longer matches it:
    /// stop drawing it (show the flat background) until there is a new one.
    SnapshotStale {
        key: u64,
    },
    /// The editor moved in the main window (the area changed: the window
    /// was maximized, say) and kept its size: draw its snapshot at `x`, `y`
    /// now, under where the editor is, rather than where it was.
    SnapshotMoved {
        key: u64,
        x: i32,
        y: i32,
    },
    /// F11 was pressed in Carlita's window, wherever the keyboard focus was
    /// (an editor that has the focus would otherwise keep the key).
    ToggleFullscreen,
    Unavailable(String),
}

/// Handle to the thread that embeds editor windows.
pub struct EditorHost {
    tx: Sender<HostCommand>,
    events: Receiver<HostEvent>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EditorHost {
    pub fn spawn() -> Self {
        let (tx, rx) = unbounded();
        let (ev_tx, ev_rx) = unbounded();
        let thread = std::thread::Builder::new()
            .name("carlita-x11".into())
            .spawn(move || match Embedder::new(ev_tx.clone()) {
                Ok(e) => e.run(rx),
                Err(e) => {
                    log::warn!("editor embedding unavailable: {e:#}");
                    let _ = ev_tx.send(HostEvent::Unavailable(format!("{e:#}")));
                }
            })
            .expect("spawn x11 thread");
        Self {
            tx,
            events: ev_rx,
            thread: Some(thread),
        }
    }

    pub fn send(&self, cmd: HostCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn events(&self) -> &Receiver<HostEvent> {
        &self.events
    }
}

impl Drop for EditorHost {
    /// Hands every editor window back before returning, so none is destroyed
    /// together with the main window.
    fn drop(&mut self) {
        let _ = self.tx.send(HostCommand::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Pending {
    title: String,
    parent: Window,
    since: Instant,
    /// How long to look for the window.
    timeout: Duration,
    /// The windows that were already shown when the editor was asked for:
    /// any other window that appears and belongs to Carlita (or one of its
    /// plugin bridges) is taken as the editor if none has its title.
    known: HashSet<Window>,
}

/// An editor window found and being taken back from the window manager.
struct Withdrawing {
    window: Window,
    parent: Window,
    since: Instant,
}

/// A size Carlita gave a resizable editor (see `Embedder::fit_resizable`).
#[derive(Debug, Clone, Copy)]
struct Fit {
    /// The editor's size before.
    from: (u32, u32),
    /// The size it was given.
    to: (u32, u32),
    /// The size of what it draws in before (see `Embedder::content_size`).
    content: Option<(u32, u32)>,
    /// When it was given.
    at: Instant,
}

/// How far `a` is from `b`, in pixels.
fn distance(a: (u32, u32), b: (u32, u32)) -> u32 {
    a.0.abs_diff(b.0) + a.1.abs_diff(b.1)
}

type Limits = ((u32, u32), (u32, u32));

struct Embedded {
    /// The editor's window.
    window: Window,
    /// Our child of the main window that holds (and clips) it.
    holder: Window,
    /// The main window.
    parent: Window,
    width: u32,
    height: u32,
    reembeds: u32,
    /// When it was embedded (see `EMBED_SETTLE`).
    embedded_at: Instant,
    /// While the holder is mapped: where the whole editor is, and the part
    /// of it the holder shows (the rest is under an overlay).
    shown: Option<(Area, Area)>,
    /// The hole in the holder (see `HostCommand::SetHole`), empty for none.
    hole: Area,
    /// Where the UI draws the editor's last snapshot (see `place`).
    snapped: Option<Area>,
    /// Since when the holder has shown the whole editor, at its place.
    whole_since: Option<Instant>,
    /// When to place it again: an overlay waits to cut it until it has been
    /// shown whole for `SNAPSHOT_SETTLE`.
    place_due: Option<Instant>,
    /// The size limits it was last fitted with: Carla rewrites the same
    /// `WM_NORMAL_HINTS` whenever the plugin's window changes size, and
    /// only a real change should fit the editor again.
    limits: Option<Limits>,
    /// The last size Carlita gave it, while it is settling.
    fit: Option<Fit>,
    /// The size Carlita just asked for: the next size change is Carlita's
    /// own, not the editor's.
    requested: Option<(u32, u32)>,
    /// A size it was given and the size it took instead (it keeps its
    /// shape): it is not given that size again while it has that one.
    answered: Option<((u32, u32), (u32, u32))>,
    /// How often it was given its answer again (see `MAX_REASKS`).
    reasks: u32,
    /// The sizes it changed to by itself lately, and when (see
    /// `FLIP_WINDOW`).
    own_sizes: Vec<(Instant, (u32, u32))>,
    /// It flipped between two sizes and was held at one: it is not fitted
    /// again until the area changes size.
    pinned: bool,
    /// When to look at what it draws in, once it has kept its size.
    content_due: Option<Instant>,
    /// The plugin did not follow a size it was given (see `check_content`):
    /// it is not fitted to the area again.
    no_fit: bool,
    /// Where on screen a Wine window in the editor was last told it is
    /// (see `tell_wine_positions`).
    wine_told: Option<(Window, i32, i32)>,
    /// When to tell the UI the editor changed its own size (see
    /// `HostEvent::Resized`): once it has kept it for `RESIZE_SETTLE`.
    resized_due: Option<Instant>,
}

impl Embedded {
    /// Notes a size it changed to by itself, and returns the two sizes it
    /// keeps going back and forth between, the latest first, if it does.
    fn flipping(&mut self, size: (u32, u32)) -> Option<((u32, u32), (u32, u32))> {
        let now = Instant::now();
        self.own_sizes
            .retain(|(t, _)| now.duration_since(*t) < FLIP_WINDOW);
        self.own_sizes.push((now, size));
        match self.own_sizes.as_slice() {
            [.., (_, a), (_, b), (_, c), (_, d)] if a == c && b == d && a != b => Some((*d, *c)),
            _ => None,
        }
    }

    /// Where the editor belongs inside its holder while it is shown.
    fn offset(&self) -> Option<(i32, i32)> {
        self.shown
            .map(|(full, part)| (full.x - part.x, full.y - part.y))
    }
}

struct Atoms {
    net_wm_name: u32,
    net_wm_pid: u32,
    utf8_string: u32,
    wm_state: u32,
}

struct Embedder {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
    events: Sender<HostEvent>,
    pending: HashMap<u64, Pending>,
    withdrawing: HashMap<u64, Withdrawing>,
    embedded: HashMap<u64, Embedded>,
    area: Area,
    uncovered: Area,
    hole: Area,
    /// The main window the edge windows are in, and the edge windows.
    edge_parent: Option<Window>,
    edges: Vec<Window>,
    /// The key code of F11 taken from `edge_parent`, if it could be.
    f11: Option<u8>,
    last_f11: Option<Instant>,
    /// When resizable editors should next be fitted to the area (set while
    /// the area keeps changing size).
    fit_due: Option<Instant>,
    /// Editors whose plugin says they can be resized, whatever their
    /// window's size hints say.
    resizable: HashSet<u64>,
    /// When to tell Wine editors where they are on screen (set when the
    /// main window or an editor moved), and when that was last checked.
    position_due: Option<Instant>,
    last_position_check: Instant,
    /// The main windows whose moves are listened to.
    watched_parents: HashSet<Window>,
}

impl Embedder {
    fn new(events: Sender<HostEvent>) -> Result<Self> {
        let (conn, screen) =
            x11rb::connect(None).context("cannot connect to the X server (is DISPLAY set?)")?;
        let root = conn.setup().roots[screen].root;
        let atom =
            |name: &[u8]| -> Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        let atoms = Atoms {
            net_wm_name: atom(b"_NET_WM_NAME")?,
            net_wm_pid: atom(b"_NET_WM_PID")?,
            utf8_string: atom(b"UTF8_STRING")?,
            wm_state: atom(b"WM_STATE")?,
        };
        // New and newly mapped windows trigger a search right away, so an
        // editor spends as little time as possible as a window of its own.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()
        .context("cannot watch for new windows")?;
        Ok(Self {
            conn,
            root,
            atoms,
            events,
            pending: HashMap::new(),
            withdrawing: HashMap::new(),
            embedded: HashMap::new(),
            area: Area::default(),
            uncovered: Area::default(),
            hole: Area::default(),
            edge_parent: None,
            edges: Vec::new(),
            f11: None,
            last_f11: None,
            fit_due: None,
            resizable: HashSet::new(),
            position_due: None,
            last_position_check: Instant::now(),
            watched_parents: HashSet::new(),
        })
    }

    fn emit(&self, e: HostEvent) {
        let _ = self.events.send(e);
    }

    fn run(mut self, rx: Receiver<HostCommand>) {
        let mut last_search = Instant::now() - SEARCH_INTERVAL;
        loop {
            match rx.recv_timeout(Duration::from_millis(8)) {
                Ok(HostCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => {
                    if let Err(e) = self.handle(cmd) {
                        log::warn!("editor host: {e:#}");
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let new_windows = self.pump_x_events();
            if !self.pending.is_empty() && (new_windows || last_search.elapsed() > SEARCH_INTERVAL)
            {
                last_search = Instant::now();
                self.search_pending();
            }
            if !self.withdrawing.is_empty() {
                self.check_withdrawing();
            }
            let due: Vec<u64> = self
                .embedded
                .iter()
                .filter(|(_, e)| e.content_due.is_some_and(|t| Instant::now() >= t))
                .map(|(k, _)| *k)
                .collect();
            for key in due {
                self.check_content(key);
                let _ = self.conn.flush();
            }
            let due = self.position_due.is_some_and(|t| Instant::now() >= t);
            if due || self.last_position_check.elapsed() >= POSITION_CHECK {
                self.position_due = None;
                self.last_position_check = Instant::now();
                self.tell_wine_positions(due);
                let _ = self.conn.flush();
            }
            let due: Vec<(u64, u32, u32)> = self
                .embedded
                .iter_mut()
                .filter(|(_, e)| e.resized_due.is_some_and(|t| Instant::now() >= t))
                .map(|(k, e)| {
                    e.resized_due = None;
                    (*k, e.width, e.height)
                })
                .collect();
            for (key, width, height) in due {
                self.emit(HostEvent::Resized { key, width, height });
            }
            let due: Vec<u64> = self
                .embedded
                .iter()
                .filter(|(_, e)| e.place_due.is_some_and(|t| Instant::now() >= t))
                .map(|(k, _)| *k)
                .collect();
            for key in due {
                self.place(key);
                let _ = self.conn.flush();
            }
            if self.fit_due.is_some_and(|t| Instant::now() >= t) {
                self.fit_due = None;
                for key in self.embedded.keys().copied().collect::<Vec<_>>() {
                    self.fit_resizable(key);
                }
                let _ = self.conn.flush();
            }
        }
        for key in self.embedded.keys().copied().collect::<Vec<_>>() {
            self.release(key);
        }
        let _ = self.conn.flush();
    }

    fn handle(&mut self, cmd: HostCommand) -> Result<()> {
        match cmd {
            HostCommand::Attach {
                key,
                title,
                parent,
                resizable,
                slow,
            } => {
                self.withdrawing.remove(&key);
                self.release(key);
                if resizable {
                    self.resizable.insert(key);
                } else {
                    self.resizable.remove(&key);
                }
                let known = self.client_windows().into_iter().collect();
                self.pending.insert(
                    key,
                    Pending {
                        title,
                        parent,
                        since: Instant::now(),
                        timeout: if slow {
                            SLOW_FIND_TIMEOUT
                        } else {
                            FIND_TIMEOUT
                        },
                        known,
                    },
                );
                // Carla may have shown the window already.
                self.search_pending();
            }
            HostCommand::Detach { key } => {
                self.resizable.remove(&key);
                self.pending.remove(&key);
                self.withdrawing.remove(&key);
                self.release(key);
            }
            HostCommand::SetArea { area, uncovered } => {
                let resized = area.width != self.area.width || area.height != self.area.height;
                self.area = area;
                self.uncovered = uncovered;
                if resized {
                    // The editor keeps its size (centred and cut to the
                    // area) until the area stops changing.
                    self.fit_due = Some(Instant::now() + RESIZE_SETTLE);
                    for e in self.embedded.values_mut() {
                        e.pinned = false;
                    }
                }
                for key in self.embedded.keys().copied().collect::<Vec<_>>() {
                    self.place(key);
                }
            }
            HostCommand::SetHole(hole) => {
                self.hole = hole;
                for key in self.embedded.keys().copied().collect::<Vec<_>>() {
                    self.place(key);
                }
            }
            HostCommand::SetEdges { parent, edges } => self.set_edges(parent, &edges)?,
            HostCommand::Shutdown => {}
        }
        self.conn.flush()?;
        Ok(())
    }

    // ------------------------------------------------------------- finding

    fn window_title(&self, w: Window) -> Option<String> {
        let net = self
            .conn
            .get_property(
                false,
                w,
                self.atoms.net_wm_name,
                self.atoms.utf8_string,
                0,
                256,
            )
            .ok()?
            .reply()
            .ok()?;
        if !net.value.is_empty() {
            return Some(String::from_utf8_lossy(&net.value).into_owned());
        }
        let wm = self
            .conn
            .get_property(false, w, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        (!wm.value.is_empty()).then(|| String::from_utf8_lossy(&wm.value).into_owned())
    }

    /// Whether the window has been shown. Carla sets an editor's size limits
    /// before showing it, so a window is only taken once it is mapped.
    fn is_mapped(&self, w: Window) -> bool {
        self.conn
            .get_window_attributes(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state != MapState::UNMAPPED)
    }

    /// The editor's size limits, if it can be resized. `declared` is whether
    /// the plugin says it can: then hints that pin the window to one size
    /// are not believed (JUCE sets them on every embedded editor, and Carla
    /// copies them onto the editor window), and the plugin itself keeps the
    /// size within its own limits.
    fn size_limits(&self, w: Window, declared: bool) -> Option<Limits> {
        let unlimited = ((1, 1), (u32::MAX, u32::MAX));
        let hints = match WmSizeHints::get_normal_hints(&self.conn, w)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(h) => h,
            None => return declared.then_some(unlimited),
        };
        match hints {
            Some(h) => {
                let min = h
                    .min_size
                    .map_or((1, 1), |(w, h)| (w.max(1) as u32, h.max(1) as u32));
                let max = h
                    .max_size
                    .map_or((u32::MAX, u32::MAX), |(w, h)| (w as u32, h as u32));
                if min != max {
                    Some((min, max))
                } else {
                    declared.then_some(unlimited)
                }
            }
            None => Some(unlimited),
        }
    }

    /// Finds a window by title among the top-level windows and, below them,
    /// the window manager's frames.
    fn find_window(&self, root: Window, title: &str, depth: u32) -> Option<Window> {
        let tree = self.conn.query_tree(root).ok()?.reply().ok()?;
        for &child in &tree.children {
            if self.window_title(child).as_deref() == Some(title) && self.is_mapped(child) {
                return Some(child);
            }
        }
        if depth < 3 {
            for &child in &tree.children {
                if let Some(w) = self.find_window(child, title, depth + 1) {
                    return Some(w);
                }
            }
        }
        None
    }

    /// The windows the window manager shows (or would show) as windows of
    /// their own: the top-level windows, or the client windows inside the
    /// window manager's frames. Only those that are shown.
    fn client_windows(&self) -> Vec<Window> {
        let Some(tree) = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &top in &tree.children {
            let Some(attrs) = self
                .conn
                .get_window_attributes(top)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            if attrs.override_redirect || attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            out.push(self.client_in(top, 0).unwrap_or(top));
        }
        out
    }

    /// The window with `WM_STATE` at or below `w` (a frame's client).
    fn client_in(&self, w: Window, depth: u32) -> Option<Window> {
        if self.has_wm_state(w) {
            return Some(w);
        }
        if depth >= 2 {
            return None;
        }
        let tree = self.conn.query_tree(w).ok()?.reply().ok()?;
        tree.children
            .iter()
            .find_map(|&c| self.client_in(c, depth + 1))
    }

    fn has_wm_state(&self, w: Window) -> bool {
        self.conn
            .get_property(false, w, self.atoms.wm_state, self.atoms.wm_state, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|p| !p.value.is_empty())
    }

    fn window_pid(&self, w: Window) -> Option<u32> {
        self.conn
            .get_property(false, w, self.atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    /// A window that appeared after the editor was asked for and that
    /// belongs to Carlita or one of its child processes (plugin bridges,
    /// Wine), if there is exactly one: the editor of a plugin that ignores
    /// the title Carla gives its window.
    fn find_new_window(&self, p: &Pending) -> Option<Window> {
        let ours = own_processes();
        let taken: HashSet<Window> = self
            .embedded
            .values()
            .map(|e| e.window)
            .chain(self.withdrawing.values().map(|w| w.window))
            .collect();
        let candidates: Vec<Window> = self
            .client_windows()
            .into_iter()
            .filter(|w| !p.known.contains(w) && *w != p.parent && !taken.contains(w))
            .filter(|&w| {
                // Windows that say whose they are must be ours; most
                // plugin toolkits do not say.
                !matches!(self.window_pid(w), Some(pid) if !ours.contains(&pid))
            })
            .filter(|&w| {
                self.conn
                    .get_geometry(w)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|g| g.width >= 32 && g.height >= 32)
            })
            .collect();
        match candidates.as_slice() {
            [w] => {
                log::info!(
                    "no window titled {:?}; taking the new window {:#x} ({:?}) as the editor",
                    p.title,
                    w,
                    self.window_title(*w).unwrap_or_default()
                );
                Some(*w)
            }
            [] => None,
            more => {
                log::debug!(
                    "no window titled {:?}; {} new windows, not guessing",
                    p.title,
                    more.len()
                );
                None
            }
        }
    }

    fn search_pending(&mut self) {
        let keys: Vec<u64> = self.pending.keys().copied().collect();
        for key in keys {
            let p = &self.pending[&key];
            let found = self.find_window(self.root, &p.title, 0).or_else(|| {
                (p.since.elapsed() > FALLBACK_AFTER)
                    .then(|| self.find_new_window(p))
                    .flatten()
            });
            if let Some(w) = found {
                let parent = p.parent;
                self.pending.remove(&key);
                self.withdraw(key, w, parent);
            } else if p.since.elapsed() > p.timeout {
                self.pending.remove(&key);
                self.emit(HostEvent::NotFound { key });
            }
        }
    }

    // ----------------------------------------------------------- embedding

    fn is_managed(&self, w: Window) -> bool {
        let has_state = self
            .conn
            .get_property(false, w, self.atoms.wm_state, self.atoms.wm_state, 0, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|p| p.value32().and_then(|mut v| v.next()))
            // 0 = WithdrawnState.
            .is_some_and(|state| state != 0);
        let parent = self
            .conn
            .query_tree(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|t| t.parent);
        has_state || parent.is_some_and(|p| p != self.root)
    }

    /// Takes a found editor window away from the window manager, the way a
    /// program withdraws its own window (ICCCM 4.1.4): unmap it and tell the
    /// window manager. Otherwise the window manager keeps treating the
    /// window as its own and may unmap or move it later.
    fn withdraw(&mut self, key: u64, window: Window, parent: Window) {
        if self.is_managed(window) {
            let _ = self.conn.unmap_window(window);
            let ev = UnmapNotifyEvent {
                response_type: UNMAP_NOTIFY_EVENT,
                sequence: 0,
                event: self.root,
                window,
                from_configure: false,
            };
            let _ = self.conn.send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
            let _ = self.conn.flush();
        }
        self.withdrawing.insert(
            key,
            Withdrawing {
                window,
                parent,
                since: Instant::now(),
            },
        );
        self.check_withdrawing();
    }

    /// Embeds the editors the window manager has let go of.
    fn check_withdrawing(&mut self) {
        let keys: Vec<u64> = self.withdrawing.keys().copied().collect();
        for key in keys {
            let w = &self.withdrawing[&key];
            if self.is_managed(w.window) && w.since.elapsed() < WITHDRAW_TIMEOUT {
                continue;
            }
            let w = self.withdrawing.remove(&key).unwrap();
            if let Err(e) = self.embed(key, w.window, w.parent) {
                log::warn!("cannot embed editor window: {e:#}");
                self.emit(HostEvent::NotFound { key });
            }
        }
    }

    fn embed(&mut self, key: u64, window: Window, parent: Window) -> Result<()> {
        let geo = self.conn.get_geometry(window)?.reply()?;
        // The holder shows wherever the editor does not cover it (for a
        // moment while the editor changes size). Pixel 0 is see-through in a
        // 32-bit (ARGB) main window, which let the desktop show through
        // Carlita there: use opaque dark grey, Carlita's background.
        let depth = self
            .conn
            .get_geometry(parent)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(24, |g| g.depth);
        let background = if depth == 32 {
            0xff00_0000 | HOLDER_RGB
        } else {
            HOLDER_RGB
        };
        let holder = self.conn.generate_id()?;
        self.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                holder,
                parent,
                0,
                0,
                (geo.width as u32).max(1) as u16,
                (geo.height as u32).max(1) as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                // Leaving the editor gives the keyboard back to Carlita.
                &CreateWindowAux::new()
                    .background_pixel(background)
                    .event_mask(EventMask::LEAVE_WINDOW),
            )?
            .check()
            .context("cannot create the editor's holder window")?;
        // The new holder is on top: keep the edge strips above it.
        self.raise_edges();
        self.reembed(window, holder);
        self.embedded.insert(
            key,
            Embedded {
                window,
                holder,
                parent,
                width: geo.width as u32,
                height: geo.height as u32,
                reembeds: 0,
                embedded_at: Instant::now(),
                shown: None,
                hole: Area::default(),
                snapped: None,
                whole_since: None,
                place_due: None,
                limits: None,
                fit: None,
                requested: None,
                answered: None,
                reasks: 0,
                own_sizes: Vec::new(),
                pinned: false,
                content_due: Some(Instant::now() + RESIZE_SETTLE),
                no_fit: false,
                wine_told: None,
                resized_due: None,
            },
        );
        // Moves of the main window (see `tell_wine_positions`). The window
        // manager tells a window it moved with a ConfigureNotify, which
        // every client listening on the window gets.
        if self.watched_parents.insert(parent) {
            let mask = self
                .conn
                .get_window_attributes(parent)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or(EventMask::NO_EVENT, |a| {
                    EventMask::from(a.your_event_mask.bits())
                });
            let _ = self.conn.change_window_attributes(
                parent,
                &ChangeWindowAttributesAux::new().event_mask(mask | EventMask::STRUCTURE_NOTIFY),
            );
        }
        self.paint_wrappers(window);
        self.fit_resizable(key);
        self.place(key);
        self.conn.flush()?;
        self.emit(HostEvent::Attached {
            key,
            width: geo.width as u32,
            height: geo.height as u32,
        });
        Ok(())
    }

    /// Moves the editor into its holder, without hearing about it (the
    /// move unmaps the window, which would look like the editor closing).
    fn reembed(&self, window: Window, holder: Window) {
        let mask = |m| ChangeWindowAttributesAux::new().event_mask(m);
        let _ = self
            .conn
            .change_window_attributes(window, &mask(EventMask::NO_EVENT));
        let _ = self.conn.reparent_window(window, holder, 0, 0);
        let _ = self.conn.map_window(window);
        // Property changes for its size hints (see `PropertyNotify`).
        let _ = self.conn.change_window_attributes(
            window,
            &mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        );
    }

    /// Gives an editor that can resize the whole area (within its limits).
    fn fit_resizable(&mut self, key: u64) {
        let Some(e) = self.embedded.get(&key) else {
            return;
        };
        // Read every time: a plugin may change its mind.
        let declared = self.resizable.contains(&key);
        let limits = self.size_limits(e.window, declared);
        let window = e.window;
        let content = self.content_size(window);
        let e = self.embedded.get_mut(&key).unwrap();
        e.limits = limits;
        let Some((min, max)) = limits else {
            return;
        };
        if e.no_fit || e.pinned || self.area.width == 0 || self.area.height == 0 {
            return;
        }
        let w = self.area.width.clamp(min.0, max.0.max(min.0));
        let h = self.area.height.clamp(min.1, max.1.max(min.1));
        if (w, h) != (e.width, e.height) && e.answered != Some(((w, h), (e.width, e.height))) {
            e.reasks = 0;
            e.fit = Some(Fit {
                from: (e.width, e.height),
                to: (w, h),
                content,
                at: Instant::now(),
            });
            e.requested = Some((w, h));
            let mut aux = ConfigureWindowAux::new().width(w).height(h);
            if let Some((x, y)) = e.offset() {
                aux = aux.x(x).y(y);
            }
            let _ = self.conn.configure_window(e.window, &aux);
        }
    }

    /// Asks for a new size of an editor, where it is in its holder.
    fn request(conn: &RustConnection, e: &mut Embedded, size: (u32, u32)) {
        e.requested = Some(size);
        let mut aux = ConfigureWindowAux::new().width(size.0).height(size.1);
        if let Some((x, y)) = e.offset() {
            aux = aux.x(x).y(y);
        }
        let _ = conn.configure_window(e.window, &aux);
    }

    /// The size of what an editor draws in: following its only child (and
    /// that child's only child...) while it sits in the corner, the deepest
    /// one. Carla's editor window holds the plugin's own window, and a
    /// yabridge editor's holds a wrapper with Wine's window in it. Carla
    /// resizes the window it holds along with its own, but a plugin that
    /// does not follow (Superior Drummer through yabridge) keeps drawing at
    /// its old size in the top-left corner.
    fn content_size(&self, window: Window) -> Option<(u32, u32)> {
        self.content_chain(window)
            .last()
            .and_then(|&w| self.conn.get_geometry(w).ok()?.reply().ok())
            .map(|g| (g.width as u32, g.height as u32))
    }

    /// The windows from `window` down to what the editor draws in (see
    /// `content_size`), not including `window`.
    fn content_chain(&self, window: Window) -> Vec<Window> {
        let mut chain = Vec::new();
        let mut w = window;
        for _ in 0..4 {
            let Some(tree) = self.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) else {
                break;
            };
            let shown: Vec<Window> = tree
                .children
                .iter()
                .copied()
                .filter(|&c| {
                    self.conn
                        .get_window_attributes(c)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .is_some_and(|a| {
                            a.map_state != MapState::UNMAPPED
                                && a.class == WindowClass::INPUT_OUTPUT
                        })
                })
                .collect();
            let [child] = shown.as_slice() else {
                break;
            };
            let in_corner = self
                .conn
                .get_geometry(*child)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|g| g.x == 0 && g.y == 0);
            if !in_corner {
                break;
            }
            chain.push(*child);
            w = *child;
        }
        chain
    }

    /// The windows inside `window` (not `window` itself), a few levels deep.
    fn descendants(&self, window: Window) -> Vec<Window> {
        let mut out = Vec::new();
        let mut level = vec![window];
        for _ in 0..4 {
            let mut next = Vec::new();
            for w in level {
                if let Some(tree) = self.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
                    next.extend(tree.children);
                }
            }
            if next.is_empty() || out.len() + next.len() > 64 {
                break;
            }
            out.extend(next.iter().copied());
            level = next;
        }
        out
    }

    fn background_for(&self, w: Window) -> u32 {
        let depth = self
            .conn
            .get_geometry(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or(24, |g| g.depth);
        if depth == 32 {
            0xff00_0000 | HOLDER_RGB
        } else {
            HOLDER_RGB
        }
    }

    /// While an editor changes size: gives its window and every window in
    /// it Carlita's background, so whatever part the plugin has not drawn
    /// yet at the new size shows flat grey instead of an old, frozen
    /// picture (the X server fills a window's new area with its background,
    /// and leaves whatever was there when it has none). The windows the
    /// plugin draws in get theirs taken away again once the size has
    /// settled (`end_blank`), so they do not flash grey each time they are
    /// shown again.
    fn blank_while_resizing(&self, window: Window) {
        for w in std::iter::once(window).chain(self.descendants(window)) {
            let attrs = self
                .conn
                .get_window_attributes(w)
                .ok()
                .and_then(|c| c.reply().ok());
            if attrs.is_none_or(|a| a.class != WindowClass::INPUT_OUTPUT) {
                continue;
            }
            let _ = self.conn.change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().background_pixel(self.background_for(w)),
            );
        }
        // What shows of the editor's own window (around a smaller plugin) is
        // painted now; inner windows are painted as they grow.
        let _ = self.conn.clear_area(false, window, 0, 0, 0, 0);
        let _ = self.conn.flush();
    }

    /// The size has settled: the windows the plugin draws in go back to
    /// having no background (`paint_wrappers` then paints the wrappers).
    fn end_blank(&self, window: Window) {
        for w in self.descendants(window) {
            let attrs = self
                .conn
                .get_window_attributes(w)
                .ok()
                .and_then(|c| c.reply().ok());
            if attrs.is_none_or(|a| a.class != WindowClass::INPUT_OUTPUT) {
                continue;
            }
            let _ = self.conn.change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().background_pixmap(x11rb::NONE),
            );
        }
    }

    /// Gives an editor's window, and the wrappers inside it, Carlita's
    /// background. Carla's editor window (and yabridge's wrapper) has none,
    /// so wherever the plugin does not draw (while it catches up with a new
    /// size, or when it is smaller) the X server left whatever was there
    /// before: the plugin's old picture, frozen behind it. The window the
    /// plugin draws in is left alone.
    fn paint_wrappers(&self, window: Window) {
        let chain = self.content_chain(window);
        if chain.is_empty() {
            return;
        }
        let wrappers = std::iter::once(window).chain(chain[..chain.len() - 1].iter().copied());
        for w in wrappers {
            let depth = self
                .conn
                .get_geometry(w)
                .ok()
                .and_then(|c| c.reply().ok())
                .map_or(24, |g| g.depth);
            let background = if depth == 32 {
                0xff00_0000 | HOLDER_RGB
            } else {
                HOLDER_RGB
            };
            let _ = self.conn.change_window_attributes(
                w,
                &ChangeWindowAttributesAux::new().background_pixel(background),
            );
            let _ = self.conn.clear_area(false, w, 0, 0, 0, 0);
        }
    }

    /// Once an editor has kept its size for a while: if Carlita gave it a
    /// size and what the plugin draws in did not follow, gives it back the
    /// size of what the plugin draws, so that is centred (rather than drawn
    /// in the top-left corner of a larger window), and stops fitting it.
    fn check_content(&mut self, key: u64) {
        let Some(e) = self.embedded.get(&key) else {
            return;
        };
        // The window Carla holds (the first in the chain) follows Carla's
        // window from Carla's idle: until it has, the plugin has not heard
        // of its new size yet, and keeping its old one says nothing.
        if let Some(fit) = e.fit.filter(|f| f.at.elapsed() < CONTENT_PATIENCE) {
            let (window, size) = (e.window, (e.width, e.height));
            let first = self
                .content_chain(window)
                .first()
                .and_then(|&w| self.conn.get_geometry(w).ok()?.reply().ok())
                .map(|g| (g.width as u32, g.height as u32));
            if first.is_some() && first != Some(size) && first == fit.content {
                let e = self.embedded.get_mut(&key).unwrap();
                e.content_due = Some(Instant::now() + RESIZE_SETTLE);
                return;
            }
        }
        let e = self.embedded.get_mut(&key).unwrap();
        e.content_due = None;
        // Settled: whatever happens next is not an answer to this fit.
        let (window, size, fit) = (e.window, (e.width, e.height), e.fit.take());
        self.end_blank(window);
        self.paint_wrappers(window);
        let Some(fit) = fit else {
            return;
        };
        let Some(content) = self.content_size(window) else {
            return;
        };
        if content == size || Some(content) != fit.content || content.0 < 32 || content.1 < 32 {
            return;
        }
        log::info!(
            "editor did not follow its new size {}x{} (it draws at {}x{}); giving it that size",
            size.0,
            size.1,
            content.0,
            content.1
        );
        let e = self.embedded.get_mut(&key).unwrap();
        e.no_fit = true;
        e.fit = None;
        e.requested = Some(content);
        let mut aux = ConfigureWindowAux::new().width(content.0).height(content.1);
        if let Some((x, y)) = e.offset() {
            aux = aux.x(x).y(y);
        }
        let _ = self.conn.configure_window(window, &aux);
    }

    /// Puts the editor in the middle of the area, as large as it is but no
    /// larger than the area (a larger editor is cut off at the right and
    /// bottom). The holder covers only the part of it nothing else covers,
    /// with the editor moved inside it so it stays where it is; when nothing
    /// is left, the holder is hidden. A message in the middle of the editor
    /// shows through a hole in the holder. Just before an overlay starts to
    /// cover the whole editor, a snapshot of it is sent to draw in its place.
    fn place(&mut self, key: u64) {
        let Some(e) = self.embedded.get(&key) else {
            return;
        };
        let a = self.area;
        let full = if a.is_empty() {
            Area::default()
        } else {
            let w = e.width.min(a.width).max(1);
            let h = e.height.min(a.height).max(1);
            Area {
                x: a.x + (a.width - w) as i32 / 2,
                y: a.y + (a.height - h) as i32 / 2,
                width: w,
                height: h,
            }
        };
        let mut part = full.intersect(&self.uncovered);
        // The UI draws the snapshot where the editor was when it was taken.
        // When the editor moves (the area grew or shrank: the window was
        // maximized, or snapped to a screen edge), the snapshot goes with it,
        // or, when the editor's size changed too, goes away; left behind, it
        // showed beside the editor as a stale copy of it.
        if let Some(s) = e.snapped.filter(|s| *s != full) {
            let e = self.embedded.get_mut(&key).unwrap();
            if (s.width, s.height) == (full.width, full.height) && !full.is_empty() {
                e.snapped = Some(full);
                self.emit(HostEvent::SnapshotMoved {
                    key,
                    x: full.x,
                    y: full.y,
                });
            } else {
                e.snapped = None;
                self.emit(HostEvent::SnapshotStale { key });
            }
        }
        // Only partly covered: until the editor has been shown whole for a
        // moment, it stays whole (over the overlay), so it has drawn itself
        // when the snapshot under the overlay is taken.
        let e = self.embedded.get_mut(&key).unwrap();
        e.place_due = None;
        let whole = e.shown == Some((full, full)) && e.hole.is_empty();
        let drawn = whole
            && e.whole_since
                .is_some_and(|t| t.elapsed() >= SNAPSHOT_SETTLE);
        if !part.is_empty() && part != full && !full.is_empty() {
            // Covered in part already, and there is a snapshot of it: that
            // one still does (a message opens or closes its hole while
            // something else covers the editor's edge).
            let covered =
                !whole && e.shown.is_some_and(|(at, _)| at == full) && e.snapped == Some(full);
            if !drawn && !covered {
                let since = if whole {
                    e.whole_since.unwrap_or_else(Instant::now)
                } else {
                    Instant::now()
                };
                e.place_due = Some(since + SNAPSHOT_SETTLE);
                part = full;
            }
        }
        // A hole does not wait: its message is only there briefly and is all
        // but opaque, so the snapshot hardly shows (at its round corners).
        let hole = part.intersect(&self.hole);
        let covers = part != full || (!hole.is_empty() && drawn);
        if whole && covers && self.snapshot(key, full) {
            self.embedded.get_mut(&key).unwrap().snapped = Some(full);
        }
        if part.is_empty() {
            let e = self.embedded.get_mut(&key).unwrap();
            e.whole_since = None;
            if e.shown.take().is_some() {
                let holder = e.holder;
                self.take_focus_from(holder);
                let _ = self.conn.unmap_window(holder);
            }
            return;
        }
        let e = self.embedded.get_mut(&key).unwrap();
        if e.shown.map(|s| s.1) != Some(part) || e.shown.map(|s| s.0) != Some(full) {
            self.position_due = Some(Instant::now() + POSITION_SETTLE);
            let _ = self.conn.configure_window(
                e.window,
                &ConfigureWindowAux::new()
                    .x(full.x - part.x)
                    .y(full.y - part.y),
            );
            let _ = self.conn.configure_window(
                e.holder,
                &ConfigureWindowAux::new()
                    .x(part.x)
                    .y(part.y)
                    .width(part.width)
                    .height(part.height),
            );
        }
        // A hole is cut from the holder's size, so it is cut again with it.
        let resized = e.shown.map(|s| s.1) != Some(part);
        if hole != e.hole || (resized && !hole.is_empty()) {
            e.hole = hole;
            let _ = if hole.is_empty() {
                self.conn
                    .shape_mask(SO::SET, SK::BOUNDING, e.holder, 0, 0, x11rb::NONE)
            } else {
                self.conn.shape_rectangles(
                    SO::SET,
                    SK::BOUNDING,
                    ClipOrdering::UNSORTED,
                    e.holder,
                    0,
                    0,
                    &part.around(&hole),
                )
            };
        }
        if e.shown.is_none() {
            let _ = self.conn.map_window(e.holder);
        }
        if part != full || !hole.is_empty() {
            e.whole_since = None;
        } else if !whole || e.whole_since.is_none() {
            e.whole_since = Some(Instant::now());
        }
        e.shown = Some((full, part));
    }

    /// If the keyboard focus is in the editor (the user clicked into it),
    /// gives it back to the main window before the editor is hidden, so
    /// typing reaches Carlita (the text prompt) rather than nowhere.
    fn take_focus_from(&self, holder: Window) {
        let Some(focus) = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|f| f.focus)
        else {
            return;
        };
        let mut w = focus;
        for _ in 0..16 {
            if w == holder {
                let main = self
                    .conn
                    .query_tree(holder)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|t| t.parent);
                if let Some(main) = main {
                    let _ =
                        self.conn
                            .set_input_focus(InputFocus::PARENT, main, x11rb::CURRENT_TIME);
                }
                return;
            }
            match self.conn.query_tree(w).ok().and_then(|c| c.reply().ok()) {
                Some(t) if t.parent != 0 && w != self.root => w = t.parent,
                _ => return,
            }
        }
    }

    /// If the keyboard focus went nowhere (an editor that had it was closed,
    /// and X let the focus go with it), gives it to the main window. The
    /// main window would otherwise take no typing until it is focused anew,
    /// which clicking into it does not do while the window manager thinks
    /// it already has the focus.
    fn keep_focus(&self, main: Window) {
        let focus = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|f| f.focus);
        // 0 is None (no focus at all).
        if focus == Some(0) {
            let _ = self
                .conn
                .set_input_focus(InputFocus::PARENT, main, x11rb::CURRENT_TIME);
        }
    }

    /// Reads what the editor shows (it is uncovered, see `place`) and sends
    /// it as RGBA. Returns whether it was sent.
    fn snapshot(&self, key: u64, at: Area) -> bool {
        let Some(e) = self.embedded.get(&key) else {
            return false;
        };
        match self.read_window(e.window, at.width, at.height) {
            Ok(rgba) => {
                self.emit(HostEvent::Snapshot {
                    key,
                    x: at.x,
                    y: at.y,
                    width: at.width,
                    height: at.height,
                    rgba,
                });
                true
            }
            Err(err) => {
                log::debug!("no editor snapshot: {err:#}");
                false
            }
        }
    }

    fn read_window(&self, w: Window, width: u32, height: u32) -> Result<Vec<u8>> {
        let attrs = self.conn.get_window_attributes(w)?.reply()?;
        let img = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                w,
                0,
                0,
                width as u16,
                height as u16,
                !0,
            )?
            .reply()?;
        let setup = self.conn.setup();
        let visual = setup
            .roots
            .iter()
            .flat_map(|s| &s.allowed_depths)
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == attrs.visual)
            .context("unknown visual")?;
        let bpp = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == img.depth)
            .map(|f| f.bits_per_pixel)
            .context("unknown pixmap format")?;
        if bpp != 32 || img.depth < 24 {
            anyhow::bail!("unsupported pixel format (depth {}, {bpp} bpp)", img.depth);
        }
        let n = (width * height) as usize;
        if img.data.len() < n * 4 {
            anyhow::bail!("short image");
        }
        let lsb = setup.image_byte_order == ImageOrder::LSB_FIRST;
        let channel = |p: u32, mask: u32| -> u8 {
            if mask == 0 {
                return 0;
            }
            ((p & mask) >> mask.trailing_zeros()) as u8
        };
        let mut out = Vec::with_capacity(n * 4);
        for px in img.data[..n * 4].chunks_exact(4) {
            let b = [px[0], px[1], px[2], px[3]];
            let p = if lsb {
                u32::from_le_bytes(b)
            } else {
                u32::from_be_bytes(b)
            };
            out.extend_from_slice(&[
                channel(p, visual.red_mask),
                channel(p, visual.green_mask),
                channel(p, visual.blue_mask),
                255,
            ]);
        }
        Ok(out)
    }

    /// Hands the editor window back as an unmapped top-level window (so it
    /// is not destroyed with the main window) and removes the holder.
    fn release(&mut self, key: u64) {
        if let Some(e) = self.embedded.remove(&key) {
            self.take_focus_from(e.holder);
            let _ = self.conn.change_window_attributes(
                e.window,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
            let _ = self.conn.unmap_window(e.window);
            let _ = self.conn.reparent_window(e.window, self.root, 0, 0);
            let _ = self.conn.destroy_window(e.holder);
            self.keep_focus(e.parent);
            let _ = self.conn.flush();
        }
    }

    /// The editor window is gone or was closed: drop it without touching it.
    fn lost(&mut self, key: u64) {
        if let Some(e) = self.embedded.remove(&key) {
            self.take_focus_from(e.holder);
            let _ = self.conn.destroy_window(e.holder);
            self.keep_focus(e.parent);
            self.emit(HostEvent::Lost { key });
        }
    }

    // -------------------------------------------------------- wine editors

    /// Tells the Wine windows of shown editors (Windows plugins through
    /// yabridge) where on screen they are, with the synthetic
    /// `ConfigureNotify` a window manager sends a window it moved (ICCCM
    /// 4.1.5). Wine works out where a click lands from where it believes
    /// its window is, and only hears that from such events: inside
    /// Carlita's window, which it does not know it is in, it kept the place
    /// it had when it opened, so once Carlita's window moved every click
    /// landed off by as much (until the window was moved back). yabridge
    /// sends these itself, but only for the window it found the editor in
    /// when it opened, before Carlita took the editor in. With `always`
    /// (something moved), every Wine window is told; otherwise only those
    /// that are somewhere else than they were last told.
    fn tell_wine_positions(&mut self, always: bool) {
        let keys: Vec<u64> = self
            .embedded
            .iter()
            .filter(|(_, e)| e.shown.is_some())
            .map(|(k, _)| *k)
            .collect();
        for key in keys {
            let window = self.embedded[&key].window;
            let Some(&wine) = self
                .content_chain(window)
                .iter()
                .rev()
                .find(|&&w| self.is_wine_window(w))
            else {
                continue;
            };
            let Some(geo) = self
                .conn
                .get_geometry(wine)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            let Some(at) = self
                .conn
                .translate_coordinates(wine, self.root, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            let place = (wine, i32::from(at.dst_x), i32::from(at.dst_y));
            let e = self.embedded.get_mut(&key).unwrap();
            if !always && e.wine_told == Some(place) {
                continue;
            }
            e.wine_told = Some(place);
            let event = ConfigureNotifyEvent {
                response_type: CONFIGURE_NOTIFY_EVENT,
                sequence: 0,
                event: wine,
                window: wine,
                above_sibling: x11rb::NONE,
                x: at.dst_x,
                y: at.dst_y,
                width: geo.width,
                height: geo.height,
                border_width: 0,
                override_redirect: false,
            };
            log::debug!(
                "telling the Wine window {wine:#x} it is at {},{}",
                at.dst_x,
                at.dst_y
            );
            let _ = self
                .conn
                .send_event(false, wine, EventMask::STRUCTURE_NOTIFY, event);
        }
    }

    /// Whether a window is Wine's: its `WM_CLASS` or its process names a
    /// Windows program (`yabridge-host.exe`) or Wine.
    fn is_wine_window(&self, w: Window) -> bool {
        let is_wine = |s: &str| {
            let s = s.to_lowercase();
            s.contains(".exe") || s.contains("wine")
        };
        let class = self
            .conn
            .get_property(false, w, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|p| String::from_utf8_lossy(&p.value).replace('\0', " "))
            .unwrap_or_default();
        if is_wine(&class) {
            return true;
        }
        self.window_pid(w)
            .and_then(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).ok())
            .is_some_and(|c| is_wine(&String::from_utf8_lossy(&c)))
    }

    // ---------------------------------------------------------- edge strips

    fn set_edges(&mut self, parent: Window, areas: &[Area]) -> Result<()> {
        if self.edge_parent != Some(parent) {
            for w in self.edges.drain(..) {
                let _ = self.conn.destroy_window(w);
            }
            self.edge_parent = Some(parent);
            self.f11 = self.grab_f11(parent);
        }
        while self.edges.len() > areas.len() {
            let w = self.edges.pop().unwrap();
            let _ = self.conn.destroy_window(w);
        }
        while self.edges.len() < areas.len() {
            let w = self.conn.generate_id()?;
            self.conn
                .create_window(
                    0,
                    w,
                    parent,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_ONLY,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new(),
                )?
                .check()
                .context("cannot create an edge window")?;
            self.edges.push(w);
        }
        for (&w, a) in self.edges.iter().zip(areas) {
            if a.is_empty() {
                let _ = self.conn.unmap_window(w);
                continue;
            }
            let _ = self.conn.configure_window(
                w,
                &ConfigureWindowAux::new()
                    .x(a.x)
                    .y(a.y)
                    .width(a.width)
                    .height(a.height)
                    .stack_mode(StackMode::ABOVE),
            );
            let _ = self.conn.map_window(w);
        }
        Ok(())
    }

    fn raise_edges(&self) {
        for &w in &self.edges {
            let _ = self
                .conn
                .configure_window(w, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        }
    }

    /// Takes F11 from `parent` and everything in it, with any modifiers, so
    /// it reaches Carlita even while an editor has the keyboard focus.
    fn grab_f11(&self, parent: Window) -> Option<u8> {
        let setup = self.conn.setup();
        let (min, max) = (setup.min_keycode, setup.max_keycode);
        let map = self
            .conn
            .get_keyboard_mapping(min, max - min + 1)
            .ok()?
            .reply()
            .ok()?;
        let per = map.keysyms_per_keycode.max(1) as usize;
        let index = map
            .keysyms
            .chunks(per)
            .position(|syms| syms.contains(&KEYSYM_F11))?;
        let code = min + index as u8;
        match self
            .conn
            .grab_key(
                false,
                parent,
                ModMask::ANY,
                code,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map(|c| c.check())
        {
            Ok(Ok(())) => Some(code),
            Ok(Err(e)) => {
                log::info!("cannot take F11 from the main window: {e}");
                None
            }
            Err(e) => {
                log::info!("cannot take F11 from the main window: {e}");
                None
            }
        }
    }

    fn holder_key(&self, w: Window) -> Option<u64> {
        self.embedded
            .iter()
            .find(|(_, e)| e.holder == w)
            .map(|(k, _)| *k)
    }

    fn key_for_window(&self, w: Window) -> Option<u64> {
        self.embedded
            .iter()
            .find(|(_, e)| e.window == w)
            .map(|(k, _)| *k)
    }

    /// Handles X events; returns whether a window appeared.
    fn pump_x_events(&mut self) -> bool {
        let mut new_windows = false;
        while let Ok(Some(ev)) = self.conn.poll_for_event() {
            match ev {
                XEvent::CreateNotify(_) | XEvent::MapNotify(_) => new_windows = true,
                XEvent::KeyPress(k) if Some(k.detail) == self.f11 => {
                    if self.last_f11.is_none_or(|t| t.elapsed() > KEY_REPEAT) {
                        self.emit(HostEvent::ToggleFullscreen);
                    }
                    self.last_f11 = Some(Instant::now());
                }
                // The pointer left an editor for the rest of Carlita: give
                // the keyboard back to the main window, so typing reaches
                // Carlita's own text fields again (an editor that took the
                // focus, as yabridge's do on hover, keeps it otherwise).
                XEvent::LeaveNotify(l)
                    if l.detail != NotifyDetail::INFERIOR
                        && (l.mode == NotifyMode::NORMAL || l.mode == NotifyMode::UNGRAB) =>
                {
                    if self.holder_key(l.event).is_some() {
                        self.take_focus_from(l.event);
                        let _ = self.conn.flush();
                    }
                }
                // The main window moved (or changed size): Wine editors are
                // told where they are now.
                XEvent::ConfigureNotify(c)
                    if c.event == c.window && self.watched_parents.contains(&c.window) =>
                {
                    self.position_due = Some(Instant::now() + POSITION_SETTLE);
                }
                // Events about the editor itself (not the root's children).
                XEvent::ConfigureNotify(c) if c.event == c.window => {
                    if let Some(k) = self.key_for_window(c.window) {
                        let e = self.embedded.get_mut(&k).unwrap();
                        let size = (c.width as u32, c.height as u32);
                        if (e.width, e.height) != size {
                            e.width = size.0;
                            e.height = size.1;
                            // Placed anew below, wherever it moved itself.
                            if let Some((full, _)) = e.shown {
                                e.shown = Some((full, Area::default()));
                            }
                            // Carlita's own resize, or the editor's. Right
                            // after being embedded, an editor that goes back
                            // to its old size (JUCE's, in Carla 2.5) is
                            // fitted again; one that goes nearer the size it
                            // was given keeps its size: the plugin keeps
                            // its own shape (Modometer keeps 16:9), and
                            // fitting it again would make it flip between
                            // the two sizes.
                            //
                            // Carla's VST3 host (before `vst3-ui-size.patch`)
                            // put its window back to the size the plugin
                            // turned down, and asked again, over and over:
                            // the editor is given the size it took again
                            // when it goes back to the one it turned down,
                            // and held at one size when it keeps flipping
                            // between two by itself anyway.
                            let own = e.requested.take() == Some(size);
                            let reverted = e
                                .fit
                                .is_none_or(|f| distance(size, f.to) >= distance(f.from, f.to));
                            if !own {
                                let flipping = e.flipping(size);
                                let turned_down = e
                                    .answered
                                    .filter(|&(asked, took)| asked == size && took != size)
                                    .filter(|_| e.reasks < MAX_REASKS);
                                if let Some((_, took)) = turned_down {
                                    e.reasks += 1;
                                    log::debug!(
                                        "editor went back to {}x{}, which it turned down; \
                                         giving it {}x{} again",
                                        size.0,
                                        size.1,
                                        took.0,
                                        took.1
                                    );
                                    Self::request(&self.conn, e, took);
                                } else if let Some((now, before)) = flipping {
                                    // Keep the one that is not the size
                                    // Carlita asked for, or else the smaller.
                                    let asked = e.fit.map(|f| f.to).or(e.answered.map(|a| a.0));
                                    let keep = if asked == Some(now) {
                                        before
                                    } else if asked == Some(before) {
                                        now
                                    } else if u64::from(before.0) * u64::from(before.1)
                                        < u64::from(now.0) * u64::from(now.1)
                                    {
                                        before
                                    } else {
                                        now
                                    };
                                    let other = if keep == now { before } else { now };
                                    log::info!(
                                        "editor keeps flipping between {}x{} and {}x{}; \
                                         holding it at {}x{}",
                                        now.0,
                                        now.1,
                                        before.0,
                                        before.1,
                                        keep.0,
                                        keep.1
                                    );
                                    e.pinned = true;
                                    // Its first flips looked like its own
                                    // resizes: the window does not follow.
                                    e.resized_due = None;
                                    e.answered = Some((other, keep));
                                    e.own_sizes.clear();
                                    if keep != size {
                                        Self::request(&self.conn, e, keep);
                                    }
                                } else {
                                    match e.fit {
                                        Some(f) if !reverted => {
                                            if size != f.to {
                                                e.answered = Some((f.to, size));
                                            }
                                        }
                                        _ if e.embedded_at.elapsed() < EMBED_SETTLE
                                            && !e.pinned =>
                                        {
                                            self.fit_due = Some(Instant::now() + RESIZE_SETTLE);
                                        }
                                        // A size it took by itself (Kaia's
                                        // resize corner, dragged): the main
                                        // window follows once it settles.
                                        _ if !e.pinned => {
                                            e.resized_due = Some(Instant::now() + RESIZE_SETTLE);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            e.content_due = Some(Instant::now() + RESIZE_SETTLE);
                            // Blanked only for a size Carlita gave it, which
                            // the plugin has yet to catch up with. A plugin
                            // that resizes itself (Kaia's resize corner,
                            // dragged) already draws at its new size, and
                            // blanking its window at each step of the drag
                            // made it flash grey.
                            let blank = own || e.fit.is_some();
                            let window = e.window;
                            if blank {
                                self.blank_while_resizing(window);
                            }
                            self.embedded.get_mut(&k).unwrap().snapped = None;
                            self.emit(HostEvent::SnapshotStale { key: k });
                            self.place(k);
                        } else if let Some((x, y)) = e.offset() {
                            // Many toolkits move their window when they
                            // resize it (a plugin's own small/large menu, or
                            // after Carlita resized it), to where it was as a
                            // window of its own: put it back.
                            let synthetic = c.response_type & 0x80 != 0;
                            if !synthetic && (i32::from(c.x), i32::from(c.y)) != (x, y) {
                                log::debug!(
                                    "editor moved itself to {},{} in its holder; moving it back",
                                    c.x,
                                    c.y
                                );
                                let _ = self.conn.configure_window(
                                    c.window,
                                    &ConfigureWindowAux::new().x(x).y(y),
                                );
                            }
                        }
                    }
                }
                // The editor's size limits changed. Carla 2.5 copies the
                // plugin's own hints onto its editor window only after
                // showing it, with a fixed size until then, so a resizable
                // editor (Kaia's) would otherwise keep its first size until
                // the area next changed.
                XEvent::PropertyNotify(p) if p.atom == u32::from(AtomEnum::WM_NORMAL_HINTS) => {
                    if let Some(k) = self.key_for_window(p.window) {
                        let declared = self.resizable.contains(&k);
                        let limits = self.size_limits(p.window, declared);
                        if limits != self.embedded[&k].limits && !self.embedded[&k].pinned {
                            self.fit_resizable(k);
                        }
                    }
                }
                XEvent::DestroyNotify(d) if d.event == d.window => {
                    if let Some(k) = self.key_for_window(d.window) {
                        self.lost(k);
                    }
                }
                XEvent::UnmapNotify(u) if u.event == u.window => {
                    // The plugin closed its editor (and did not just get
                    // reparented, which unmaps the window too).
                    if let Some(k) = self.key_for_window(u.window) {
                        let holder = self.embedded[&k].holder;
                        let parent = self
                            .conn
                            .query_tree(u.window)
                            .ok()
                            .and_then(|c| c.reply().ok())
                            .map(|t| t.parent);
                        if parent == Some(holder) {
                            self.release(k);
                            self.emit(HostEvent::Lost { key: k });
                        }
                    }
                }
                XEvent::ReparentNotify(r) if r.event == r.window => {
                    // Something (a window manager tidying up) took the editor
                    // out of the holder: put it back.
                    if let Some(k) = self.key_for_window(r.window) {
                        let e = self.embedded.get_mut(&k).unwrap();
                        if r.parent != e.holder {
                            e.reembeds += 1;
                            if e.reembeds > MAX_REEMBED {
                                log::warn!("editor window keeps being taken away; giving up");
                                self.release(k);
                                self.emit(HostEvent::Lost { key: k });
                            } else {
                                let (w, h) = (e.window, e.holder);
                                self.reembed(w, h);
                                // The editor is back at the holder's corner:
                                // move it to where it belongs.
                                let e = self.embedded.get_mut(&k).unwrap();
                                if let Some((full, _)) = e.shown {
                                    e.shown = Some((full, Area::default()));
                                }
                                self.place(k);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let _ = self.conn.flush();
        new_windows
    }
}

/// Carlita's process id and those of all its descendants (plugin bridges,
/// the Wine processes of yabridge plugins), read from /proc.
fn own_processes() -> HashSet<u32> {
    let me = std::process::id();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // "pid (name) state ppid ...": the name may hold spaces and
            // parentheses, so read after the last ')'.
            let ppid = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .and_then(|p| p.parse::<u32>().ok());
            if let Some(ppid) = ppid {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    let mut out = HashSet::from([me]);
    let mut todo = vec![me];
    while let Some(p) = todo.pop() {
        for &c in children.get(&p).into_iter().flatten() {
            if out.insert(c) {
                todo.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_processes_include_children() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let ours = own_processes();
        let _ = child.kill();
        let _ = child.wait();
        assert!(ours.contains(&std::process::id()));
        assert!(ours.contains(&child.id()));
        assert!(!ours.contains(&1) || std::process::id() == 1);
    }
}
