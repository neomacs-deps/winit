use dpi::{PhysicalPosition, PhysicalSize};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW,
};
use winit_core::window::{ImeCapabilities, ImeEnableRequest, ImeRequestData};

use super::*;

struct NativeWindow(HWND);

impl NativeWindow {
    fn new() -> Self {
        let window = unsafe {
            CreateWindowExW(
                0,
                windows_core::w!("STATIC").as_ptr(),
                windows_core::w!("IME contract").as_ptr(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                640,
                480,
                null_mut(),
                null_mut(),
                null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null(), "failed to create native HWND");
        Self(window)
    }

    fn has_input_context(&self) -> bool {
        !unsafe { ImeContext::current(self.0) }.himc.is_null()
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

fn enable_request() -> ImeEnableRequest {
    ImeEnableRequest::new(
        ImeCapabilities::new().with_cursor_area(),
        ImeRequestData::default().with_cursor_area(
            PhysicalPosition::new(10.0, 20.0).into(),
            PhysicalSize::new(1.0, 16.0).into(),
        ),
    )
    .expect("the cursor area capability carries its initial value")
}

#[test]
fn a_window_created_with_the_ime_keeps_its_input_context() {
    assert!(unsafe { ImeContext::system_has_ime() }, "this test needs IMM enabled");
    let window = NativeWindow::new();
    assert!(window.has_input_context(), "a new window shares its thread's default context");
    let enable = enable_request();

    let capabilities = unsafe { ImeContext::initialize(window.0, Some(&enable), 1.0) };

    assert_eq!(capabilities, Some(*enable.capabilities()));
    assert!(window.has_input_context());
}

#[test]
fn a_window_created_without_the_ime_has_its_input_context_detached() {
    assert!(unsafe { ImeContext::system_has_ime() }, "this test needs IMM enabled");
    let window = NativeWindow::new();

    let capabilities = unsafe { ImeContext::initialize(window.0, None, 1.0) };

    assert_eq!(capabilities, None);
    assert!(!window.has_input_context());
}
