//! Touchpad pinch-zoom on Linux. winit 0.30 only reports pinch gestures on
//! macOS/iOS, so we listen for them ourselves on a background thread:
//!
//! - X11: a second X connection selects XInput 2.4 `GesturePinch*` events on
//!   our window (no other client selects gestures there, so this is allowed).
//! - Wayland: winit's `wl_display` is shared (`from_foreign_display`), with our
//!   own event queue, our own `wl_pointer` (for the position) and a
//!   `zwp_pointer_gestures_v1` pinch object. Reading the socket from another
//!   thread is fine; libwayland hands each queue its events.
//!
//! The thread accumulates the scale change and the gesture position; the UI
//! takes them once per frame (`Pinch::take`). If the server lacks support
//! (XInput < 2.4, no pointer-gestures global), nothing happens.

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread::JoinHandle;

use parking_lot::Mutex;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

#[derive(Default)]
struct State {
    /// Scale change since the last `take` (1 = none).
    factor: f32,
    /// Where the fingers are, if known.
    pos: Option<Pos>,
}

#[derive(Clone, Copy)]
enum Pos {
    /// Window coordinates in physical pixels (X11).
    Physical(f32, f32),
    /// Surface coordinates in logical pixels (Wayland), i.e. egui points at
    /// the default zoom.
    Logical(f32, f32),
}

pub struct Pinch {
    state: Mutex<State>,
    ctx: egui::Context,
}

impl Pinch {
    fn add(&self, factor: f32, pos: Option<Pos>) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        {
            let mut s = self.state.lock();
            if s.factor == 0.0 {
                s.factor = 1.0;
            }
            s.factor *= factor;
            if pos.is_some() {
                s.pos = pos;
            }
        }
        self.ctx.request_repaint();
    }

    /// Scale change since the last call and the gesture position in egui
    /// points; `None` if there was no pinch.
    pub fn take(&self, pixels_per_point: f32) -> Option<(f32, Option<egui::Pos2>)> {
        let mut s = self.state.lock();
        let f = std::mem::take(&mut s.factor);
        if f == 0.0 || f == 1.0 {
            return None;
        }
        let pos = s.pos.map(|p| match p {
            Pos::Physical(x, y) => egui::pos2(x / pixels_per_point, y / pixels_per_point),
            Pos::Logical(x, y) => egui::pos2(x, y),
        });
        Some((f, pos))
    }
}

/// The listening thread. On Wayland, dropping this ends it, which has to happen
/// before winit disconnects the display it shares.
pub struct Listener {
    pub pinch: Arc<Pinch>,
    wayland: Option<(UnixStream, JoinHandle<()>)>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.wayland.take() {
            drop(stop); // the thread sees the closed socket
            let _ = thread.join();
        }
    }
}

/// Start listening for pinch gestures on the app's window.
pub fn start(cc: &eframe::CreationContext<'_>) -> Option<Listener> {
    let window = cc.window_handle().ok()?.as_raw();
    let display = cc.display_handle().ok()?.as_raw();
    let pinch = Arc::new(Pinch {
        state: Mutex::new(State::default()),
        ctx: cc.egui_ctx.clone(),
    });
    let p = pinch.clone();
    let mut wayland = None;
    match (window, display) {
        (RawWindowHandle::Xlib(w), _) => {
            spawn(move || x11::run(w.window as u32, &p))?;
        }
        (RawWindowHandle::Xcb(w), _) => {
            spawn(move || x11::run(w.window.get(), &p))?;
        }
        (_, RawDisplayHandle::Wayland(d)) => {
            let ptr = d.display.as_ptr() as usize;
            let (stop, stopped) = UnixStream::pair().ok()?;
            let thread = spawn(move || wayland::run(ptr, p, &stopped))?;
            wayland = Some((stop, thread));
        }
        _ => return None,
    }
    Some(Listener { pinch, wayland })
}

fn spawn(
    f: impl FnOnce() -> Result<(), Box<dyn std::error::Error>> + Send + 'static,
) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("gestures".into())
        .spawn(move || {
            if let Err(e) = f()
                && std::env::var_os("PXLV_DEBUG").is_some()
            {
                eprintln!("pinch gestures unavailable: {e}");
            }
        })
        .ok()
}

mod x11 {
    use super::{Pinch, Pos};
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xinput::{self, ConnectionExt as _};

    // XI 2.4 gesture event types (masks 1 << type); x11rb has the events but
    // no mask constants for them.
    const GESTURE_PINCH_BEGIN: u32 = 27;
    const GESTURE_PINCH_UPDATE: u32 = 28;
    const GESTURE_PINCH_END: u32 = 29;
    const ALL_MASTER_DEVICES: u16 = 1;

    fn fp(v: i32) -> f32 {
        v as f32 / 65536.0
    }

    pub fn run(window: u32, pinch: &Pinch) -> Result<(), Box<dyn std::error::Error>> {
        let (conn, _) = x11rb::connect(None)?;
        let v = conn.xinput_xi_query_version(2, 4)?.reply()?;
        if (v.major_version, v.minor_version) < (2, 4) {
            return Err("XInput 2.4 not available".into());
        }
        let mask: u32 =
            (1 << GESTURE_PINCH_BEGIN) | (1 << GESTURE_PINCH_UPDATE) | (1 << GESTURE_PINCH_END);
        conn.xinput_xi_select_events(
            window,
            &[xinput::EventMask {
                deviceid: ALL_MASTER_DEVICES,
                mask: vec![xinput::XIEventMask::from(mask)],
            }],
        )?
        .check()?;
        // `scale` is relative to the start of the gesture.
        let mut last = 1.0;
        loop {
            match conn.wait_for_event()? {
                Event::XinputGesturePinchBegin(e) => last = fp(e.scale).max(f32::EPSILON),
                Event::XinputGesturePinchUpdate(e) => {
                    let scale = fp(e.scale);
                    pinch.add(
                        scale / last,
                        Some(Pos::Physical(fp(e.event_x), fp(e.event_y))),
                    );
                    last = scale.max(f32::EPSILON);
                }
                _ => {}
            }
        }
    }
}

mod wayland {
    use super::{Pinch, Pos};
    use wayland_client::backend::{Backend, WaylandError};
    use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
    use wayland_protocols::wp::pointer_gestures::zv1::client::{
        zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
        zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
    };

    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    struct S {
        pinch: Arc<Pinch>,
        seat: Option<wl_seat::WlSeat>,
        gestures: Option<ZwpPointerGesturesV1>,
        pointer: Option<wl_pointer::WlPointer>,
        pinch_obj: Option<ZwpPointerGesturePinchV1>,
        pos: Option<(f64, f64)>,
        last_scale: f64,
    }

    impl S {
        /// Once we have a seat with a pointer and the gestures global, create
        /// our pointer and pinch objects (once).
        fn setup(&mut self, qh: &QueueHandle<Self>) {
            if self.pinch_obj.is_some() {
                return;
            }
            if let (Some(seat), Some(g)) = (&self.seat, &self.gestures) {
                let pointer = seat.get_pointer(qh, ());
                self.pinch_obj = Some(g.get_pinch_gesture(&pointer, qh, ()));
                self.pointer = Some(pointer);
            }
        }
    }

    /// Runs until the other end of `stopped` is closed.
    pub fn run(
        display: usize,
        pinch: Arc<Pinch>,
        stopped: &UnixStream,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // SAFETY: winit's wl_display lives until its event loop ends, which is
        // after `Listener` joined this thread.
        let backend = unsafe { Backend::from_foreign_display(display as *mut _) };
        let conn = Connection::from_backend(backend);
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut s = S {
            pinch,
            seat: None,
            gestures: None,
            pointer: None,
            pinch_obj: None,
            pos: None,
            last_scale: 1.0,
        };
        queue.roundtrip(&mut s)?;
        if s.gestures.is_none() {
            return Err("compositor lacks zwp_pointer_gestures_v1".into());
        }
        loop {
            queue.dispatch_pending(&mut s)?;
            queue.flush()?;
            let Some(guard) = queue.prepare_read() else {
                continue; // more events are pending
            };
            let poll = |fd: i32| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut fds = [
                poll(guard.connection_fd().as_raw_fd()),
                poll(stopped.as_raw_fd()),
            ];
            // SAFETY: two valid pollfds with open fds.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if fds[1].revents != 0 {
                return Ok(());
            }
            match guard.read() {
                // Another thread read the events.
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                r => {
                    r?;
                }
            }
        }
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for S {
        fn event(
            s: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_seat" if s.seat.is_none() => {
                        s.seat = Some(registry.bind(name, version.min(5), qh, ()));
                    }
                    "zwp_pointer_gestures_v1" => {
                        s.gestures = Some(registry.bind(name, version.min(1), qh, ()));
                        s.setup(qh);
                    }
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for S {
        fn event(
            s: &mut Self,
            _: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
                && caps.contains(wl_seat::Capability::Pointer)
            {
                s.setup(qh);
            }
        }
    }

    impl Dispatch<wl_pointer::WlPointer, ()> for S {
        fn event(
            s: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_pointer::Event::Enter {
                    surface_x,
                    surface_y,
                    ..
                }
                | wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => s.pos = Some((surface_x, surface_y)),
                wl_pointer::Event::Leave { .. } => s.pos = None,
                _ => {}
            }
        }
    }

    impl Dispatch<ZwpPointerGesturesV1, ()> for S {
        fn event(
            _: &mut Self,
            _: &ZwpPointerGesturesV1,
            _: <ZwpPointerGesturesV1 as wayland_client::Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwpPointerGesturePinchV1, ()> for S {
        fn event(
            s: &mut Self,
            _: &ZwpPointerGesturePinchV1,
            event: zwp_pointer_gesture_pinch_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwp_pointer_gesture_pinch_v1::Event::Begin { .. } => s.last_scale = 1.0,
                zwp_pointer_gesture_pinch_v1::Event::Update { scale, .. } => {
                    // `scale` is relative to the start of the gesture.
                    let pos = s.pos.map(|(x, y)| Pos::Logical(x as f32, y as f32));
                    s.pinch.add((scale / s.last_scale) as f32, pos);
                    s.last_scale = scale.max(f64::EPSILON);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinch_accumulates_and_converts_positions() {
        let p = Pinch {
            state: Mutex::new(State::default()),
            ctx: egui::Context::default(),
        };
        assert!(p.take(1.0).is_none());
        p.add(1.5, Some(Pos::Physical(200.0, 100.0)));
        p.add(2.0, None);
        p.add(-1.0, None); // ignored
        let (f, pos) = p.take(2.0).unwrap();
        assert!((f - 3.0).abs() < 1e-6);
        assert_eq!(pos, Some(egui::pos2(100.0, 50.0)));
        assert!(p.take(2.0).is_none());
        p.add(0.5, Some(Pos::Logical(10.0, 20.0)));
        assert_eq!(p.take(2.0), Some((0.5, Some(egui::pos2(10.0, 20.0)))));
    }
}
