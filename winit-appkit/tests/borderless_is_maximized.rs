#[cfg(target_os = "macos")]
fn main() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use dpi::LogicalSize;
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::window::{Window, WindowAttributes, WindowId};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        Settling(Instant),
        ObservingReadOnly(Instant),
        Maximizing(Instant),
        Restoring(Instant),
        Done,
    }

    #[derive(Default)]
    struct Outcome {
        completed: bool,
        failure: Option<String>,
    }

    struct App {
        window: Option<Box<dyn Window>>,
        phase: Option<Phase>,
        spurious_resizes: usize,
        spurious_moves: usize,
        outcome: Rc<RefCell<Outcome>>,
    }

    impl App {
        fn fail(&mut self, event_loop: &dyn ActiveEventLoop, msg: String) {
            self.outcome.borrow_mut().failure = Some(msg);
            self.phase = Some(Phase::Done);
            event_loop.exit();
        }
    }

    impl ApplicationHandler for App {
        fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
            if self.window.is_some() {
                return;
            }
            let attrs = WindowAttributes::default()
                .with_decorations(false)
                .with_surface_size(LogicalSize::new(400.0, 300.0));
            let window = event_loop.create_window(attrs).expect("create borderless window");
            self.window = Some(window);
            self.phase = Some(Phase::Settling(Instant::now() + Duration::from_millis(80)));
        }

        fn window_event(
            &mut self,
            event_loop: &dyn ActiveEventLoop,
            _window_id: WindowId,
            event: WindowEvent,
        ) {
            if matches!(self.phase, Some(Phase::ObservingReadOnly(_))) {
                match event {
                    WindowEvent::SurfaceResized(_) => {
                        self.spurious_resizes += 1;
                        if let Some(window) = &self.window {
                            // Mirror applications that inspect `is_maximized()` on resize.
                            let _ = window.is_maximized();
                        }
                        if self.spurious_resizes >= 10 {
                            self.fail(
                                event_loop,
                                format!(
                                    "is_maximized() on a borderless window triggered a \
                                     SurfaceResized feedback loop ({} resizes, {} moves)",
                                    self.spurious_resizes, self.spurious_moves
                                ),
                            );
                        }
                    },
                    WindowEvent::Moved(_) => {
                        self.spurious_moves += 1;
                    },
                    _ => {},
                }
            }
        }

        fn about_to_wait(&mut self, event_loop: &dyn ActiveEventLoop) {
            let Some(phase) = self.phase else {
                return;
            };
            let Some(window) = &self.window else {
                return;
            };
            let now = Instant::now();
            match phase {
                Phase::Settling(deadline) => {
                    if now >= deadline {
                        self.spurious_resizes = 0;
                        self.spurious_moves = 0;
                        for _ in 0..5 {
                            if window.is_maximized() {
                                self.fail(
                                    event_loop,
                                    "newly created 400x300 borderless window reported \
                                     is_maximized() == true"
                                        .to_owned(),
                                );
                                return;
                            }
                        }
                        let next = now + Duration::from_millis(150);
                        self.phase = Some(Phase::ObservingReadOnly(next));
                        event_loop.set_control_flow(ControlFlow::WaitUntil(next));
                    } else {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                    }
                },
                Phase::ObservingReadOnly(deadline) => {
                    if now >= deadline {
                        if self.spurious_resizes > 0 || self.spurious_moves > 0 {
                            self.fail(
                                event_loop,
                                format!(
                                    "is_maximized() on a borderless window emitted spurious \
                                     events (resizes={}, moves={})",
                                    self.spurious_resizes, self.spurious_moves
                                ),
                            );
                            return;
                        }
                        window.set_maximized(true);
                        let next = now + Duration::from_millis(500);
                        self.phase = Some(Phase::Maximizing(next));
                        event_loop.set_control_flow(ControlFlow::WaitUntil(
                            now + Duration::from_millis(20),
                        ));
                    } else {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                    }
                },
                Phase::Maximizing(deadline) => {
                    if window.is_maximized() {
                        window.set_maximized(false);
                        let next = now + Duration::from_millis(500);
                        self.phase = Some(Phase::Restoring(next));
                        event_loop.set_control_flow(ControlFlow::WaitUntil(
                            now + Duration::from_millis(20),
                        ));
                    } else if now >= deadline {
                        self.fail(
                            event_loop,
                            "set_maximized(true) on a borderless window did not maximize it"
                                .to_owned(),
                        );
                    } else {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(
                            now + Duration::from_millis(20),
                        ));
                    }
                },
                Phase::Restoring(deadline) => {
                    if !window.is_maximized() {
                        self.outcome.borrow_mut().completed = true;
                        self.phase = Some(Phase::Done);
                        event_loop.exit();
                    } else if now >= deadline {
                        self.fail(
                            event_loop,
                            "set_maximized(false) on a borderless window did not restore it"
                                .to_owned(),
                        );
                    } else {
                        event_loop.set_control_flow(ControlFlow::WaitUntil(
                            now + Duration::from_millis(20),
                        ));
                    }
                },
                Phase::Done => event_loop.exit(),
            }
        }
    }

    let event_loop = EventLoop::new().expect("create event loop");
    let outcome = Rc::new(RefCell::new(Outcome::default()));
    let app = App {
        window: None,
        phase: None,
        spurious_resizes: 0,
        spurious_moves: 0,
        outcome: Rc::clone(&outcome),
    };
    event_loop.run_app(Box::new(app)).expect("run event loop");
    let outcome = outcome.borrow();
    if let Some(failure) = outcome.failure.as_deref() {
        panic!("{failure}");
    }
    assert!(outcome.completed, "test exited before completing all phases");
}

#[cfg(not(target_os = "macos"))]
fn main() {}
