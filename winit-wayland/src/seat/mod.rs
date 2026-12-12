//! Seat handling.

use std::cell::Cell;
use std::sync::Arc;

use foldhash::HashMap;
use sctk::data_device_manager::data_device::DataDevice;
use sctk::primary_selection::device::PrimarySelectionDevice;
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::client::protocol::wl_seat::WlSeat;
use sctk::reexports::client::protocol::wl_touch::WlTouch;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};
use sctk::reexports::protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use sctk::reexports::protocols::wp::text_input::zv3::client::zwp_text_input_v3::ZwpTextInputV3;
use sctk::seat::pointer::{PointerData, ThemeSpec, ThemedPointer};
use sctk::seat::{Capability as SeatCapability, SeatHandler, SeatState};
use tracing::warn;
use wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gesture_hold_v1::ZwpPointerGestureHoldV1;
use wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gesture_pinch_v1::ZwpPointerGesturePinchV1;
use wayland_protocols::wp::tablet::zv2::client::zwp_tablet_seat_v2::ZwpTabletSeatV2;
use winit_core::event::WindowEvent;
use winit_core::keyboard::ModifiersState;

use crate::state::WinitState;
use crate::{SeatKey, WindowId};

mod keyboard;
mod pointer;
mod text_input;
mod touch;

use keyboard::{KeyboardData, KeyboardState};
pub use pointer::pointer_gesture::{PointerGestureData, PointerGesturesState};
pub use pointer::relative_pointer::RelativePointerState;
pub use pointer::{PointerConstraintsState, WinitPointerData, WinitPointerDataExt};
use text_input::TextInputData;
pub use text_input::{ClientState as TextInputClientState, TextInputState};
use touch::TouchPoint;

pub(crate) use crate::seat::text_input::ZwpTextInputV3Ext;

/// Wayland serials tracked per seat in two distinct protocol domains:
///
/// - `input`: explicit user-input events (key press/release, pointer button
///   press), valid for `xdg_popup.grab`. Never overwritten by
///   `wl_keyboard.enter` or cleared by `wl_keyboard.leave`.
/// - `selection`: valid for `wl_data_device.set_selection` / primary selection
///   on the focused seat; updated by both explicit user input and
///   `wl_keyboard.enter`, and cleared on `wl_keyboard.leave`.
#[derive(Debug, Default)]
pub(crate) struct SeatSerials {
    input: Cell<Option<u32>>,
    selection: Cell<Option<u32>>,
}

impl SeatSerials {
    /// Record an explicit user-input serial (key or pointer button press),
    /// valid for both `xdg_popup.grab` and selection requests.
    pub(crate) fn record_input(&self, serial: u32) {
        self.input.set(Some(serial));
        self.selection.set(Some(serial));
    }

    /// Record a `wl_keyboard.enter` serial, valid for selection requests on
    /// the focused seat without overwriting the implicit-grab serial.
    pub(crate) fn record_selection(&self, serial: u32) {
        self.selection.set(Some(serial));
    }

    /// Clear the selection serial when keyboard focus leaves this seat.
    pub(crate) fn clear_selection(&self) {
        self.selection.set(None);
    }

    pub(crate) fn input(&self) -> Option<u32> {
        self.input.get()
    }

    pub(crate) fn selection(&self) -> Option<u32> {
        self.selection.get()
    }
}

/// Whether this seat's compositor has been observed echoing our selection
/// marker MIME back to us on `set_selection`.
///
/// Compositors such as Weston, wlroots, mutter and KWin echo the new selection
/// offer to the focused owner before `wl_display.sync` completes, so silence
/// while focused proves the store was rejected. Untested compositors that
/// accept a store without echoing it back must stay on GNU's optimistic model
/// until an echo has actually been observed on this seat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SeatEchoBehavior {
    /// No marker echo observed on this seat yet; treat silence optimistically.
    #[default]
    Unknown,
    /// At least one marker echo has been observed on this seat; silence while
    /// focused proves rejection.
    Echoes,
}

#[derive(Debug, Default)]
pub struct WinitSeatState {
    /// Registry global key for this seat, used to match across `wl_seat` proxies.
    seat_key: Option<SeatKey>,

    /// The pointer bound on the seat.
    pointer: Option<Arc<ThemedPointer<WinitPointerData>>>,

    /// The touch bound on the seat.
    touch: Option<WlTouch>,

    /// The mapping from touched points to the surfaces they're present.
    touch_map: HashMap<i32, TouchPoint>,

    /// Id of the first touch event.
    first_touch_id: Option<i32>,

    /// The text input bound on the seat.
    text_input: Option<Arc<ZwpTextInputV3>>,

    /// The tablet input bound on the seat.
    tablet: Option<Arc<ZwpTabletSeatV2>>,

    /// The relative pointer bound on the seat.
    relative_pointer: Option<ZwpRelativePointerV1>,

    /// The pinch pointer gesture bound on the seat.
    pointer_gesture_pinch: Option<ZwpPointerGesturePinchV1>,

    /// The hold pointer gesture bound on the seat.
    pointer_gesture_hold: Option<ZwpPointerGestureHoldV1>,

    /// The seat data device for clipboard and drag-and-drop.
    data_device: Option<DataDevice>,

    /// The primary selection state
    primary_selection_device: Option<PrimarySelectionDevice>,

    /// The keyboard bound on the seat.
    keyboard_state: Option<KeyboardState>,

    /// The current modifiers state on the seat.
    modifiers: ModifiersState,

    /// Whether we have pending modifiers.
    modifiers_pending: bool,

    /// Input and selection serials for this seat.
    pub(crate) serials: SeatSerials,

    /// Number of `wl_keyboard` focus transitions on this seat.
    ///
    /// A selection store records this value. If it is unchanged when the
    /// store's `wl_display.sync` completes, the seat stayed focused across the
    /// store, so a compositor that accepted it must have echoed its marker
    /// before the sync; silence therefore means the store was rejected.
    pub(crate) focus_epoch: Cell<u64>,

    /// Learned echo behavior for this seat's compositor.
    echo_behavior: Cell<SeatEchoBehavior>,
}

impl WinitSeatState {
    pub fn new(seat_key: Option<SeatKey>) -> Self {
        Self { seat_key, ..Default::default() }
    }

    pub(crate) fn seat_key(&self) -> Option<SeatKey> {
        self.seat_key
    }

    /// Returns the serial of the most recent explicit user-input event on this
    /// seat (valid for `xdg_popup.grab`), or `None` if none has been received yet.
    pub fn latest_serial(&self) -> Option<u32> {
        self.serials.input()
    }

    /// Returns the serial valid for `set_selection` / `unset_selection` on this
    /// seat while focused, or `None` if unfocused or no serial has arrived.
    pub(crate) fn latest_selection_serial(&self) -> Option<u32> {
        self.serials.selection()
    }

    /// The seat's current keyboard-focus epoch.
    pub(crate) fn focus_epoch(&self) -> u64 {
        self.focus_epoch.get()
    }

    /// Whether this seat has echoed at least one of our selection markers.
    pub(crate) fn echo_behavior(&self) -> SeatEchoBehavior {
        self.echo_behavior.get()
    }

    /// Latch that this seat's compositor echoes accepted selection markers.
    pub(crate) fn mark_echoes(&self) {
        self.echo_behavior.set(SeatEchoBehavior::Echoes);
    }

    pub(crate) fn keyboard_focus(&self) -> Option<(WindowId, u64)> {
        self.keyboard_state.as_ref()?.keyboard.data::<KeyboardData>()?.focus()
    }

    pub(crate) fn data_device(&self) -> Option<&DataDevice> {
        self.data_device.as_ref()
    }

    pub(crate) fn primary_selection_device(&self) -> Option<&PrimarySelectionDevice> {
        self.primary_selection_device.as_ref()
    }

    pub(crate) fn pointer_data(&self) -> Option<&PointerData<WinitPointerData>> {
        self.pointer.as_ref().and_then(|pointer| pointer.pointer().data())
    }
}

impl SeatHandler for WinitState {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        queue_handle: &QueueHandle<Self>,
        seat: WlSeat,
        capability: SeatCapability,
    ) {
        let seat_state = match self.seats.get_mut(&seat.id()) {
            Some(seat_state) => seat_state,
            None => {
                warn!("Received wl_seat::new_capability for unknown seat");
                return;
            },
        };

        match capability {
            SeatCapability::Touch if seat_state.touch.is_none() => {
                seat_state.touch = self.seat_state.get_touch(queue_handle, &seat).ok();
            },
            SeatCapability::Keyboard if seat_state.keyboard_state.is_none() => {
                let keyboard = seat.get_keyboard(queue_handle, KeyboardData::new(seat.clone()));
                seat_state.keyboard_state =
                    Some(KeyboardState::new(keyboard, self.loop_handle.clone()));
            },
            SeatCapability::Pointer if seat_state.pointer.is_none() => {
                let surface = self.compositor_state.create_surface(queue_handle);
                let viewport = self
                    .viewporter_state
                    .as_ref()
                    .map(|state| state.get_viewport(&surface, queue_handle));
                let surface_id = surface.id();
                let pointer_data = WinitPointerData::new(viewport);
                let themed_pointer = self
                    .seat_state
                    .get_pointer_with_theme_and_data(
                        queue_handle,
                        &seat,
                        self.shm.wl_shm(),
                        surface,
                        ThemeSpec::System,
                        pointer_data,
                    )
                    .expect("failed to create pointer with present capability.");

                seat_state.relative_pointer = self.relative_pointer.as_ref().map(|manager| {
                    manager.get_relative_pointer(
                        themed_pointer.pointer(),
                        queue_handle,
                        sctk::globals::GlobalData,
                    )
                });

                seat_state.pointer_gesture_pinch = self.pointer_gestures.as_ref().map(|manager| {
                    manager.get_pinch_gesture(
                        themed_pointer.pointer(),
                        queue_handle,
                        PointerGestureData::default(),
                    )
                });

                seat_state.pointer_gesture_hold = self.pointer_gestures.as_ref().map(|manager| {
                    manager.get_hold_gesture(
                        themed_pointer.pointer(),
                        queue_handle,
                        PointerGestureData::default(),
                    )
                });

                let themed_pointer = Arc::new(themed_pointer);

                // Register cursor surface.
                self.pointer_surfaces.insert(surface_id, themed_pointer.clone());

                seat_state.pointer = Some(themed_pointer);
            },
            _ => (),
        }

        // A keyboard-only seat still needs both selection devices. Capabilities
        // can arrive in any order, and the primary protocol is independent of
        // pointer capability, so create each device once, on the first
        // capability event, and keep it when a capability is removed.
        if matches!(capability, SeatCapability::Keyboard | SeatCapability::Pointer) {
            if seat_state.data_device.is_none() {
                seat_state.data_device = self
                    .data_device_manager_state
                    .as_ref()
                    .map(|manager| manager.get_data_device(queue_handle, &seat));
            }
            if seat_state.primary_selection_device.is_none() {
                seat_state.primary_selection_device = self
                    .primary_selection_manager_state
                    .as_ref()
                    .map(|manager| manager.get_selection_device(queue_handle, &seat));
            }
        }

        if let Some(text_input_state) =
            seat_state.text_input.is_none().then_some(self.text_input_state.as_ref()).flatten()
        {
            seat_state.text_input = Some(Arc::new(text_input_state.get_text_input(
                &seat,
                queue_handle,
                TextInputData::default(),
            )));
        }

        if let Some(tablet_state) =
            seat_state.tablet.is_none().then_some(self.tablet_state.as_ref()).flatten()
        {
            seat_state.tablet = Some(Arc::new(tablet_state.get_tablet_seat(&seat, queue_handle)));
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _queue_handle: &QueueHandle<Self>,
        seat: WlSeat,
        capability: SeatCapability,
    ) {
        let seat_state = match self.seats.get_mut(&seat.id()) {
            Some(seat_state) => seat_state,
            None => {
                warn!("Received wl_seat::remove_capability for unknown seat");
                return;
            },
        };

        // NOTE: figure out when this should actually be destroyed.
        if let Some(tablet) = seat_state.tablet.take() {
            tablet.destroy();
        }

        match capability {
            SeatCapability::Touch => {
                if let Some(touch) = seat_state.touch.take()
                    && touch.version() >= 3
                {
                    touch.release();
                }
            },
            SeatCapability::Pointer => {
                if let Some(relative_pointer) = seat_state.relative_pointer.take() {
                    relative_pointer.destroy();
                }

                if let Some(pointer_gesture_pinch) = seat_state.pointer_gesture_pinch.take() {
                    pointer_gesture_pinch.destroy();
                }

                if let Some(pointer_gesture_hold) = seat_state.pointer_gesture_hold.take() {
                    pointer_gesture_hold.destroy();
                }

                if let Some(pointer) = seat_state.pointer.take() {
                    let pointer_data = pointer.pointer().winit_data();

                    // Remove the cursor from the mapping.
                    let surface_id = pointer.surface().id();
                    let _ = self.pointer_surfaces.remove(&surface_id);

                    // Remove the inner locks/confines before dropping the pointer.
                    pointer_data.data().unlock_pointer();
                    pointer_data.data().unconfine_pointer();

                    if pointer.pointer().version() >= 3 {
                        pointer.pointer().release();
                    }
                }
            },
            SeatCapability::Keyboard => {
                seat_state.keyboard_state = None;
                self.on_keyboard_destroy(&seat.id());
            },
            _ => (),
        }
    }

    fn new_seat(
        &mut self,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
        seat: WlSeat,
    ) {
        let seat_key = self.pending_seat_global.take().map(SeatKey::from_global_name);
        self.seats.insert(seat.id(), WinitSeatState::new(seat_key));
    }

    fn remove_seat(
        &mut self,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
        seat: WlSeat,
    ) {
        let seat_id = seat.id();
        // Both selection devices vanish with the seat, so their transfer
        // sessions and any outgoing sources stored on this seat must not
        // outlive it.
        let data_device_id = self
            .seats
            .get(&seat_id)
            .and_then(|state| state.data_device())
            .map(|device| device.inner().id());
        let primary_device_id = self
            .seats
            .get(&seat_id)
            .and_then(|state| state.primary_selection_device())
            .map(|device| device.inner().id());
        self.data_transfer_state.remove_seat(&seat_id, data_device_id, primary_device_id);

        if let Some(mut seat_state) = self.seats.remove(&seat_id)
            && let Some(text_input) = seat_state.text_input.take()
        {
            text_input.destroy();
        }
        self.on_keyboard_destroy(&seat_id);
    }
}

impl WinitState {
    fn on_keyboard_destroy(&mut self, seat: &ObjectId) {
        for (window_id, window) in self.windows.get_mut() {
            let mut window = window.lock().unwrap();
            let had_focus = window.has_focus();
            window.remove_seat_focus(seat);
            if had_focus != window.has_focus() {
                self.events_sink.push_window_event(WindowEvent::Focused(false), *window_id);
            }
        }
    }
}

#[cfg(test)]
mod serial_tests {
    use super::WinitSeatState;

    #[test]
    fn keyboard_enter_and_leave_do_not_clobber_popup_grab_serial() {
        let seat = WinitSeatState::new(None);
        assert_eq!(seat.latest_serial(), None);
        assert_eq!(seat.latest_selection_serial(), None);

        // Fresh focus enter sets selection serial only; not an implicit grab serial.
        seat.serials.record_selection(10);
        assert_eq!(seat.latest_serial(), None);
        assert_eq!(seat.latest_selection_serial(), Some(10));

        // Pointer button press sets both grab and selection serials.
        seat.serials.record_input(14);
        assert_eq!(seat.latest_serial(), Some(14));
        assert_eq!(seat.latest_selection_serial(), Some(14));

        // Popup focus transfer sends wl_keyboard.leave then wl_keyboard.enter(17):
        // selection serial updates to 17, but popup grab serial MUST stay 14.
        seat.serials.clear_selection();
        assert_eq!(seat.latest_serial(), Some(14));
        assert_eq!(seat.latest_selection_serial(), None);
        seat.serials.record_selection(17);
        assert_eq!(seat.latest_serial(), Some(14));
        assert_eq!(seat.latest_selection_serial(), Some(17));
    }
}
