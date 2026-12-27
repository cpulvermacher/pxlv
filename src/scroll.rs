//! Scroll speed, and touchpad scrolling that coasts after the fingers are
//! lifted: Wayland only reports finger movement, and egui drops part of it.

use egui::{Event, Modifiers, MouseWheelSource, MouseWheelUnit, Pos2, TouchPhase, Vec2, vec2};

/// Points per mouse-wheel notch at normal speed, like browsers.
pub const NOTCH: f32 = 120.0;
/// Touchpad: points scrolled per point of finger movement.
const TOUCHPAD: f32 = 4.0;
/// macOS already accelerates (and coasts, the only system that does).
const TOUCHPAD_MACOS: f32 = 3.0;
/// Coasting slows down by a factor of e in this time (seconds).
const DECAY: f32 = 0.5;
/// Slowest coasting, points per second.
const MIN_VELOCITY: f32 = 20.0;
/// Moving the pointer this far (points) stops coasting.
const MAX_POINTER_MOVE: f32 = 10.0;

pub struct Scroll {
    /// 1.0 is normal.
    pub speed: f32,
    /// The last scroll came from a touchpad, not a mouse wheel.
    pub touchpad: bool,
    /// Total distance over time, for the velocity when the fingers lift.
    pos: Vec2,
    history: egui::util::History<Vec2>,
    velocity: Vec2,
    pointer: Option<Pos2>,
}

impl Scroll {
    pub fn new(speed: f32) -> Self {
        Scroll {
            speed,
            touchpad: false,
            pos: Vec2::ZERO,
            history: egui::util::History::new(0..1000, 0.1),
            velocity: Vec2::ZERO,
            pointer: None,
        }
    }

    /// Call once per frame, before anything consumes key presses: replaces
    /// egui's scroll distance for all widgets.
    pub fn update(&mut self, ctx: &egui::Context, pinching: bool) {
        let line = ctx.options(|o| o.input_options.line_scroll_speed);
        let coasting = ctx.input_mut(|i| {
            let mut moved = Vec2::ZERO;
            let mut lifted = false;
            for e in &i.events {
                match e {
                    Event::MouseWheel {
                        unit,
                        delta,
                        phase,
                        source,
                        modifiers,
                    } => {
                        if matches!(phase, TouchPhase::End | TouchPhase::Cancel) {
                            lifted = *source == MouseWheelSource::Unknown;
                            continue;
                        }
                        self.velocity = Vec2::ZERO;
                        if lifted {
                            lifted = false;
                            self.history.clear();
                        }
                        self.touchpad = *unit == MouseWheelUnit::Point;
                        if self.touchpad && !modifiers.command {
                            let factor = match source {
                                MouseWheelSource::Unknown => TOUCHPAD,
                                _ => TOUCHPAD_MACOS,
                            };
                            moved += horizontal_with_shift(*delta, *modifiers) * factor;
                        }
                    }
                    Event::PointerButton { pressed: true, .. }
                    | Event::Key { pressed: true, .. } => {
                        self.velocity = Vec2::ZERO;
                        lifted = false;
                        self.history.clear();
                    }
                    _ => {}
                }
            }
            if !self.touchpad {
                self.history.clear();
                i.smooth_scroll_delta *= NOTCH / line * self.speed;
                return false;
            }
            if pinching || i.zoom_delta() != 1.0 {
                moved = Vec2::ZERO;
                lifted = false;
                self.velocity = Vec2::ZERO;
                self.history.clear();
            }
            if moved != Vec2::ZERO || lifted {
                self.pos += moved;
                self.history.add(i.time, self.pos);
            }
            let pointer = i.pointer.latest_pos();
            if lifted {
                // The end may be reported once per axis.
                if let Some(v) = self.history.velocity() {
                    self.velocity = v;
                    self.pointer = pointer;
                }
                self.history.clear();
            }
            let strayed = match (self.pointer, pointer) {
                (Some(a), Some(b)) => a.distance(b) > MAX_POINTER_MOVE,
                (a, b) => a != b,
            };
            if strayed || self.velocity.length() < MIN_VELOCITY {
                self.velocity = Vec2::ZERO;
            }
            let decay = (-i.stable_dt.min(0.1) / DECAY).exp();
            moved += self.velocity * DECAY * (1.0 - decay);
            self.velocity *= decay;
            i.smooth_scroll_delta = moved * self.speed;
            self.velocity != Vec2::ZERO
        });
        if coasting {
            ctx.request_repaint();
        }
    }
}

fn horizontal_with_shift(d: Vec2, modifiers: Modifiers) -> Vec2 {
    if modifiers.shift {
        vec2(d.x + d.y, 0.0)
    } else {
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Input {
        ctx: egui::Context,
        scroll: Scroll,
        time: f64,
    }

    impl Input {
        fn new(speed: f32) -> Self {
            Input {
                ctx: egui::Context::default(),
                scroll: Scroll::new(speed),
                time: 0.0,
            }
        }

        /// Vertical distance scrolled in one frame with these events.
        fn frame(&mut self, events: Vec<Event>) -> f32 {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let mut d = 0.0;
            let mut out = self.ctx.run_ui(input, |ui| {
                self.scroll.update(ui.ctx(), false);
                d = ui.input(|i| i.smooth_scroll_delta.y);
            });
            out.textures_delta.clear();
            d
        }

        fn frames(&mut self, n: usize) -> f32 {
            (0..n).map(|_| self.frame(vec![])).sum()
        }

        /// Five frames of 10 points each, the first one starts the gesture.
        fn swipe(&mut self, modifiers: Modifiers) -> f32 {
            let mut phases = vec![TouchPhase::Start];
            phases.extend([TouchPhase::Move; 4]);
            phases
                .into_iter()
                .map(|p| self.frame(vec![touch(10.0, p, modifiers)]))
                .sum()
        }

        fn lift(&mut self) -> f32 {
            self.frame(vec![touch(0.0, TouchPhase::End, Modifiers::NONE)])
        }
    }

    fn wheel(
        unit: MouseWheelUnit,
        y: f32,
        phase: TouchPhase,
        source: MouseWheelSource,
        modifiers: Modifiers,
    ) -> Event {
        Event::MouseWheel {
            unit,
            delta: vec2(0.0, y),
            phase,
            source,
            modifiers,
        }
    }

    fn touch(y: f32, phase: TouchPhase, modifiers: Modifiers) -> Event {
        let source = MouseWheelSource::Unknown;
        wheel(MouseWheelUnit::Point, y, phase, source, modifiers)
    }

    #[test]
    fn mouse_wheel_notch() {
        for speed in [1.0, 2.0] {
            let mut t = Input::new(speed);
            let notch = wheel(
                MouseWheelUnit::Line,
                1.0,
                TouchPhase::Move,
                MouseWheelSource::Unknown,
                Modifiers::NONE,
            );
            let d = t.frame(vec![notch]) + t.frames(60);
            assert!((d - NOTCH * speed).abs() < 0.1, "{d}");
        }
    }

    #[test]
    fn touchpad_scrolls_and_coasts() {
        for speed in [1.0, 2.0] {
            let mut t = Input::new(speed);
            let d = t.swipe(Modifiers::NONE);
            assert!((d - 50.0 * TOUCHPAD * speed).abs() < 0.1, "{d}");
            // 10 points per frame, minus the frame in which the fingers lift.
            let velocity = 40.0 * TOUCHPAD * speed / (5.0 / 60.0);
            let coast = t.lift() + t.frames(300);
            let want = velocity * DECAY;
            assert!((coast - want).abs() < want * 0.05, "{coast} {want}");
            assert_eq!(t.frame(vec![]), 0.0);
        }
    }

    #[test]
    fn no_coasting_after_resting() {
        let mut t = Input::new(1.0);
        t.swipe(Modifiers::NONE);
        assert_eq!(t.frames(10), 0.0);
        assert_eq!(t.lift() + t.frames(10), 0.0);
    }

    #[test]
    fn key_or_pointer_stops_coasting() {
        let key = Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        for stop in [key, Event::PointerMoved(egui::pos2(300.0, 300.0))] {
            let mut t = Input::new(1.0);
            t.frame(vec![Event::PointerMoved(egui::pos2(100.0, 100.0))]);
            t.swipe(Modifiers::NONE);
            assert!(t.lift() > 0.0);
            assert_eq!(t.frame(vec![stop]) + t.frames(10), 0.0);
        }
    }

    #[test]
    fn input_in_the_same_frame_as_the_lift() {
        let lift = touch(0.0, TouchPhase::End, Modifiers::NONE);
        let click = Event::PointerButton {
            pos: egui::pos2(100.0, 100.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let swipe = touch(10.0, TouchPhase::Start, Modifiers::NONE);
        for (next, scrolled) in [(click, 0.0), (swipe, 10.0 * TOUCHPAD)] {
            let mut t = Input::new(1.0);
            t.swipe(Modifiers::NONE);
            let d = t.frame(vec![lift.clone(), next]) + t.frames(10);
            assert_eq!(d, scrolled);
        }
    }

    #[test]
    fn zooming_does_not_scroll() {
        let mut t = Input::new(1.0);
        assert_eq!(t.swipe(Modifiers::COMMAND), 0.0);
        assert_eq!(t.lift() + t.frames(10), 0.0);
    }

    #[test]
    fn macos_coasts_itself() {
        let mut t = Input::new(1.0);
        let source = MouseWheelSource::Trackpad;
        let event = |y, phase| wheel(MouseWheelUnit::Point, y, phase, source, Modifiers::NONE);
        t.frame(vec![event(0.0, TouchPhase::Start)]);
        for _ in 0..5 {
            let d = t.frame(vec![event(10.0, TouchPhase::Move)]);
            assert_eq!(d, 10.0 * TOUCHPAD_MACOS);
        }
        assert_eq!(t.frame(vec![event(0.0, TouchPhase::End)]), 0.0);
        assert_eq!(t.frames(10), 0.0);
    }
}
