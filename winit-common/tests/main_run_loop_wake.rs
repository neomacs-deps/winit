#[cfg(target_vendor = "apple")]
fn main() {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Instant;

    use objc2::MainThreadMarker;
    use objc2_core_foundation::{
        CFRunLoop, CFRunLoopActivity, CFRunLoopRunResult, CFRunLoopTimer, kCFRunLoopDefaultMode,
    };
    use winit_common::core_foundation::{MainRunLoop, MainRunLoopObserver};

    let mtm = MainThreadMarker::new().expect("harness = false test must run on the main thread");
    let run_loop = MainRunLoop::get(mtm);
    let mode = unsafe { kCFRunLoopDefaultMode.unwrap() };

    // Keep the run loop alive until stopped or timed out (matches `EventLoopWaker::stop`
    // setting a distant-future timer while waiting for events).
    extern "C-unwind" fn noop(_timer: *mut CFRunLoopTimer, _info: *mut std::ffi::c_void) {}
    let keepalive = unsafe {
        CFRunLoopTimer::new(None, f64::MAX, 0.0, 0, 0, Some(noop), std::ptr::null_mut()).unwrap()
    };
    run_loop.run_loop().add_timer(Some(&keepalive), Some(mode));

    let ran = Rc::new(Cell::new(false));
    let armed = Rc::new(Cell::new(false));
    let observer = MainRunLoopObserver::new(
        mtm,
        CFRunLoopActivity::BeforeWaiting,
        true,
        0,
        {
            let ran = Rc::clone(&ran);
            let armed = Rc::clone(&armed);
            move |_| {
                if armed.replace(true) {
                    return;
                }
                let mtm = MainThreadMarker::new().unwrap();
                let rl = MainRunLoop::get(mtm);
                let ran = Rc::clone(&ran);
                rl.queue_closure(move || {
                    ran.set(true);
                    CFRunLoop::main().unwrap().stop();
                });
            }
        },
    );
    run_loop.add_observer(&observer, mode);

    let t0 = Instant::now();
    let result = CFRunLoop::run_in_mode(Some(mode), 0.5, false);
    let elapsed = t0.elapsed();

    drop(observer);
    keepalive.invalidate();

    assert!(armed.get(), "BeforeWaiting observer never fired");
    assert_eq!(
        result,
        CFRunLoopRunResult::Stopped,
        "closure queued inside BeforeWaiting observer did not wake the run loop before timeout \
         (ran={}, elapsed={elapsed:?})",
        ran.get(),
    );
    assert!(ran.get(), "queued closure did not run");
}

#[cfg(not(target_vendor = "apple"))]
fn main() {}
