//! # Winit's Wayland backend.
//!
//! **Note:** Windows don't appear on Wayland until you draw/present to them.
//!
//! By default, Winit loads system libraries using `dlopen`. This can be
//! disabled by disabling the `"wayland-dlopen"` cargo feature.
//!
//! ## Client-side decorations
//!
//! Winit provides client-side decorations by default, but the behaviour can
//! be controlled with the following feature flags:
//!
//! * `wayland-csd-adwaita` (default).
//! * `wayland-csd-adwaita-crossfont`.
//! * `wayland-csd-adwaita-notitle`.
//! * `wayland-csd-adwaita-notitlebar`.

#![allow(clippy::mutable_key_type)]
#![warn(clippy::exhaustive_enums)]

use std::ffi::c_void;
use std::hash::BuildHasher;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::ptr::NonNull;

use dpi::{LogicalSize, PhysicalSize};
use sctk::primary_selection::offer::PrimarySelectionOffer;
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::{ObjectId, WaylandError};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shm::slot::{Buffer, CreateBufferError, SlotPool};
use wayland_client::Connection;
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_shm::Format;
use winit_core::data_transfer::{DataTransferId, DataTransferSend};
use winit_core::event_loop::ActiveEventLoop as CoreActiveEventLoop;
use winit_core::window::{
    ActivationToken, PlatformWindowAttributes, Window as CoreWindow, WindowId,
};

macro_rules! os_error {
    ($error:expr) => {{ winit_core::error::OsError::new(line!(), file!(), $error) }};
}

mod data_transfer;
mod dialog;
mod event_loop;
mod output;
mod popup;
mod seat;
mod state;
mod types;
mod window;

pub use self::data_transfer::{DataOffer, DragSource, InvalidMimeType, MimeData, MimeType};
pub use self::event_loop::{ActiveEventLoop, EventLoop};
pub use self::popup::Popup;
pub use self::window::Window;
use crate::dialog::Dialog;

/// Wayland registry global name identifying a `wl_seat` across proxies.
///
/// Two `wl_seat` proxies bound for the same global on the same display have
/// distinct Wayland object ids, so comparing `ObjectId` across queues is
/// always false. `SeatKey` carries the `wl_registry` global name, which
/// matches across all bindings of that seat on the same display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SeatKey(u32);

impl SeatKey {
    /// Construct a seat key from its `wl_registry` global name.
    ///
    /// Only the fork's registry binding and its tests may construct one; a
    /// caller cannot name a seat it did not observe.
    #[inline]
    pub(crate) const fn from_global_name(global_name: u32) -> Self {
        Self(global_name)
    }

    /// Return the `wl_registry` global name for this seat.
    #[inline]
    pub const fn global_name(self) -> u32 {
        self.0
    }
}

/// A Wayland selection. Clipboard and primary selection share one typed API,
/// one ownership model, one offer snapshot and one transfer writer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Selection {
    /// The CLIPBOARD selection (`wl_data_device`).
    Clipboard,
    /// The PRIMARY selection (`zwp_primary_selection_device_v1`).
    Primary,
}

/// Identity of a selection source this process created.
///
/// Tokens come from the fork and cannot be forged by a caller. A token names
/// one source; ownership may move to a newer token when a store is accepted or
/// a foreign client takes the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SelectionToken(u64);

/// Who owns a selection.
///
/// Ownership is a property of this process's outgoing source, never of an
/// incoming offer. A source stops being the owner when the compositor sends
/// `cancelled` (another client set the selection, or the compositor replaced
/// it), matching GNU `pgtkselect.c:236-243`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionOwnership {
    /// This process's source is the selection.
    ///
    /// A store is reported as owned from the moment it is queued, which is the
    /// optimistic local value GNU serves immediately after
    /// `gui-set-selection`. A `wl_display.sync` queued with the store settles
    /// it: if the compositor never echoed the candidate's marker while the
    /// previous source is still live, the store was silently rejected and
    /// ownership returns to that previous source.
    Owned(SelectionToken),
    /// Another client owns the selection.
    Foreign,
    /// No client owns the selection.
    None,
    /// No focused seat observes the selection, so ownership is unknown.
    Unobservable,
}

/// Settlement of one outgoing selection source.
///
/// Every token created by [`ActiveEventLoopExtWayland::set_selection`] is
/// settled exactly once as `Accepted` or `Rejected`; a token that was accepted
/// can later be displaced and reported `Lost`:
/// - `Accepted`: `token` is now the selection owner and its own payload is the
///   one requests are served from;
/// - `Rejected`: the candidate was discarded and its payload dropped; when a
///   source remains for the rejecting seat, `surviving` identifies its token;
/// - `Lost`: a previously accepted token was superseded, cancelled, or removed,
///   so it no longer serves `selection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionEvent {
    Accepted {
        selection: Selection,
        token: SelectionToken,
    },
    Rejected {
        selection: Selection,
        token: SelectionToken,
        /// The confirmed source token that remains live for the rejecting
        /// seat when the candidate was discarded, if any.
        surviving: Option<SelectionToken>,
    },
    Lost {
        selection: Selection,
        token: SelectionToken,
    },
}

impl SelectionEvent {
    pub const fn selection(self) -> Selection {
        match self {
            Self::Accepted { selection, .. }
            | Self::Rejected { selection, .. }
            | Self::Lost { selection, .. } => selection,
        }
    }

    pub const fn token(self) -> SelectionToken {
        match self {
            Self::Accepted { token, .. }
            | Self::Rejected { token, .. }
            | Self::Lost { token, .. } => token,
        }
    }
}

/// Outcome of [`ActiveEventLoopExtWayland::clear_selection`].
///
/// Releasing our sources needs no input serial, so a disown while no seat has
/// focus still releases them. Clearing the compositor's selection is a
/// separate step that does need the focused seat's serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionRelease {
    /// This process did not own the selection; nothing changed.
    NotOwned,
    /// The sources were released and the compositor's selection was cleared.
    Released,
    /// The sources were released, but no focused seat had a serial, so the
    /// compositor still services the (now destroyed) selection until another
    /// client sets one.
    ReleasedWhileUnfocused,
}

/// Failure of a selection mutation.
#[derive(Debug)]
#[non_exhaustive]
pub enum SelectionError {
    /// The compositor does not advertise the required protocol object.
    NotSupported,
    /// No focused seat has an input serial, so a store cannot be accepted.
    NoFocus,
    /// The request could not be marshaled or flushed.
    Io(io::Error),
}

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSupported => write!(f, "the compositor does not support this selection"),
            Self::NoFocus => write!(f, "no focused seat has an input serial"),
            Self::Io(error) => write!(f, "selection request failed: {error}"),
        }
    }
}

impl std::error::Error for SelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

/// Failure of [`SelectionOffer::start_receive`].
///
/// [`Retired`](Self::Retired) means the offer died before the request was
/// marshaled. That is not an empty selection.
#[derive(Debug)]
#[non_exhaustive]
pub enum SelectionReceiveError {
    /// The offer was destroyed before the receive request was queued.
    Retired,
    /// Flushing Winit's Wayland connection failed.
    Io(io::Error),
}

impl std::fmt::Display for SelectionReceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retired => write!(f, "selection offer was retired before receive"),
            Self::Io(error) => write!(f, "selection receive failed: {error}"),
        }
    }
}

impl std::error::Error for SelectionReceiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Retired => None,
        }
    }
}

/// The focused seat's current offer for one selection.
///
/// The protocol object stays inside Winit. Callers initiate a transfer with
/// [`Self::start_receive`], which queues the receive request under the proxy
/// lock and flushes Winit's connection without blocking on the selection
/// owner. The caller owns the pipe and drives reading it.
#[derive(Debug)]
pub struct SelectionOffer {
    selection: Selection,
    connection: Connection,
    offering: Offering,
    mime_types: Vec<String>,
    seat: SeatKey,
}

#[derive(Debug)]
enum Offering {
    Clipboard(WlDataOffer),
    Primary(PrimarySelectionOffer),
}

impl SelectionOffer {
    /// Which selection this offer carries.
    pub fn selection(&self) -> Selection {
        self.selection
    }

    /// Registry global key of the seat whose device owns this offer.
    pub fn seat(&self) -> SeatKey {
        self.seat
    }

    /// MIME types the compositor advertised for this offer, in offer order.
    pub fn mime_types(&self) -> &[String] {
        &self.mime_types
    }

    /// Fast path for a proxy Winit has already destroyed.
    ///
    /// A `true` result can go stale before [`Self::start_receive`] marshals the
    /// request. For CLIPBOARD, retirement is
    /// [`SelectionReceiveError::Retired`]; sctk's primary offer exposes no
    /// liveness query, so PRIMARY retirement surfaces as an empty transfer.
    pub fn is_alive(&self) -> bool {
        match &self.offering {
            Offering::Clipboard(offer) => offer.is_alive(),
            Offering::Primary(_) => true,
        }
    }

    /// Snapshot an offer for tests in this crate.
    #[cfg(test)]
    pub(crate) fn from_live_offer(
        selection: Selection,
        connection: Connection,
        offering: Offering,
        mime_types: Vec<String>,
        seat: SeatKey,
    ) -> Self {
        Self { selection, connection, offering, mime_types, seat }
    }

    /// Queue a receive for `mime` into `fd` and flush Winit's connection
    /// without blocking on the selection owner.
    ///
    /// Safe to call off the event-loop thread.
    pub fn start_receive(&self, mime: &str, fd: OwnedFd) -> Result<(), SelectionReceiveError> {
        match &self.offering {
            Offering::Clipboard(offer) => {
                offer
                    .send_request(wl_data_offer::Request::Receive {
                        mime_type: mime.to_owned(),
                        fd: fd.as_fd(),
                    })
                    .map_err(|_| SelectionReceiveError::Retired)?;
            },
            Offering::Primary(offer) => {
                offer.receive_to_fd(mime.to_owned(), fd);
            },
        }
        match self.connection.flush() {
            Ok(()) => Ok(()),
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(WaylandError::Io(err)) => Err(SelectionReceiveError::Io(err)),
            Err(error) => Err(SelectionReceiveError::Io(io::Error::other(error.to_string()))),
        }
    }
}

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
///
/// One typed selection API covers CLIPBOARD and PRIMARY. Winit owns the only
/// per-seat device for each selection.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;

    /// Whether the compositor advertises the protocol for `selection`.
    ///
    /// A caller that needs a fallback for a selection the compositor does not
    /// implement (for example process-local PRIMARY on Weston) can choose it
    /// without treating a focused-seat absence as "unsupported".
    fn selection_supported(&self, selection: Selection) -> bool;

    /// Current ownership of `selection`.
    ///
    /// Derived from this process's outgoing source liveness, never from an
    /// incoming offer. `Foreign` means another client owns it; `None` means
    /// nobody does.
    fn selection_ownership(&self, selection: Selection) -> SelectionOwnership;

    /// The focused seat's current offer for `selection`, if one exists.
    ///
    /// This dispatches events already received by Winit's queue without
    /// blocking; it performs no compositor round trip. A selection that arrived
    /// after this drain is observed by the next query.
    fn selection_offer(&self, selection: Selection) -> Option<SelectionOffer>;

    /// Drain settlement events for this process's outgoing selection sources.
    ///
    /// Dispatches events already received by Winit's queue before draining, so
    /// callers observe accepted/rejected/lost transitions without a separate
    /// ownership poll.
    fn take_selection_events(&self) -> Vec<SelectionEvent>;

    /// Store `send_data` as `selection`.
    ///
    /// Returns the token naming the candidate source. The previous source is
    /// kept until the compositor's echoed selection proves the candidate was
    /// accepted; if it was rejected, ownership stays on the previous token.
    fn set_selection(
        &self,
        selection: Selection,
        send_data: Box<dyn DataTransferSend>,
    ) -> Result<SelectionToken, SelectionError>;

    /// Disown `selection`, but only when this process owns it.
    ///
    /// Releasing our sources happens regardless of focus; clearing the
    /// compositor's selection uses the focused seat's serial when there is
    /// one. Disowning a selection another client owns is a no-op, as in GNU
    /// `pgtkselect.c:1702-1704`.
    fn clear_selection(&self, selection: Selection) -> Result<SelectionRelease, SelectionError>;
}

impl ActiveEventLoopExtWayland for dyn CoreActiveEventLoop + '_ {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.cast_ref::<ActiveEventLoop>().is_some()
    }

    fn selection_supported(&self, selection: Selection) -> bool {
        self.cast_ref::<ActiveEventLoop>()
            .is_some_and(|event_loop| event_loop.selection_supported(selection))
    }

    fn selection_ownership(&self, selection: Selection) -> SelectionOwnership {
        self.cast_ref::<ActiveEventLoop>()
            .map(|event_loop| event_loop.selection_ownership(selection))
            .unwrap_or(SelectionOwnership::Unobservable)
    }

    fn selection_offer(&self, selection: Selection) -> Option<SelectionOffer> {
        self.cast_ref::<ActiveEventLoop>()?.selection_offer(selection)
    }

    fn take_selection_events(&self) -> Vec<SelectionEvent> {
        self.cast_ref::<ActiveEventLoop>()
            .map(|event_loop| event_loop.take_selection_events())
            .unwrap_or_default()
    }

    fn set_selection(
        &self,
        selection: Selection,
        send_data: Box<dyn DataTransferSend>,
    ) -> Result<SelectionToken, SelectionError> {
        self.cast_ref::<ActiveEventLoop>()
            .ok_or(SelectionError::NotSupported)?
            .set_selection(selection, send_data)
    }

    fn clear_selection(&self, selection: Selection) -> Result<SelectionRelease, SelectionError> {
        self.cast_ref::<ActiveEventLoop>()
            .ok_or(SelectionError::NotSupported)?
            .clear_selection(selection)
    }
}

/// Additional methods on [`EventLoop`] that are specific to Wayland.
pub trait EventLoopExtWayland {
    /// True if the [`EventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;
}

/// Additional methods when building event loop that are specific to Wayland.
pub trait EventLoopBuilderExtWayland {
    /// Force using Wayland.
    fn with_wayland(&mut self) -> &mut Self;

    /// Whether to allow the event loop to be created off of the main thread.
    ///
    /// By default, the window is only allowed to be created on the main
    /// thread, to make platform compatibility easier.
    fn with_any_thread(&mut self, any_thread: bool) -> &mut Self;
}

/// Additional methods on [`Window`] that are specific to Wayland.
///
/// [`Window`]: crate::window::Window
pub trait WindowExtWayland {
    /// Returns `xdg_toplevel` of the window or [`None`] if the window is X11 window.
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>>;
}

impl WindowExtWayland for dyn CoreWindow + '_ {
    #[inline]
    fn xdg_toplevel(&self) -> Option<NonNull<c_void>> {
        if let Some(window) = self.cast_ref::<Window>() {
            return window.xdg_toplevel();
        }
        self.cast_ref::<Dialog>()?.xdg_toplevel()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApplicationName {
    pub(crate) general: String,
    pub(crate) instance: String,
}

/// Window attributes methods specific to Wayland.
#[derive(Debug, Default, Clone)]
pub struct WindowAttributesWayland {
    pub(crate) name: Option<ApplicationName>,
    pub(crate) activation_token: Option<ActivationToken>,
    pub(crate) prefer_csd: bool,
}

impl WindowAttributesWayland {
    /// Build window with the given name.
    ///
    /// The `general` name sets an application ID, which should match the `.desktop`
    /// file distributed with your program. The `instance` is a `no-op`.
    ///
    /// For details about application ID conventions, see the
    /// [Desktop Entry Spec](https://specifications.freedesktop.org/desktop-entry-spec/desktop-entry-spec-latest.html#desktop-file-id)
    #[inline]
    pub fn with_name(mut self, general: impl Into<String>, instance: impl Into<String>) -> Self {
        self.name = Some(ApplicationName { general: general.into(), instance: instance.into() });
        self
    }

    /// Sets an activation token to use when creating the window.
    ///
    /// The activation token allows the compositor to grant focus to the new window,
    /// overriding focus-stealing prevention. Obtain a token via
    /// [`Window::request_activation_token`].
    #[inline]
    pub fn with_activation_token(mut self, token: ActivationToken) -> Self {
        self.activation_token = Some(token);
        self
    }

    /// Builds the window with a given preference for client-side decorations.
    ///
    /// When set to `true`, the window will tell the compositor that it prefers
    /// client-side decorations, even if server-side decorations are available.
    /// When set to `false` (the default), the window will indicate a preference
    /// for server-side decorations.
    #[inline]
    pub fn with_prefer_csd(mut self, prefer_csd: bool) -> Self {
        self.prefer_csd = prefer_csd;
        self
    }
}

impl PlatformWindowAttributes for WindowAttributesWayland {
    fn box_clone(&self) -> Box<dyn PlatformWindowAttributes> {
        Box::from(self.clone())
    }
}

/// Get the WindowId out of the surface.
#[inline]
fn make_wid(surface: &WlSurface) -> WindowId {
    WindowId::from_raw(surface.id().as_ptr() as usize)
}

/// Create a `DataTransferId` for the given data device and serial.
///
/// It's currently unclear if this will result in the same ID when transferring to the same
/// application.
#[inline]
fn make_data_transfer_id(data_device_id: ObjectId, serial: u32) -> DataTransferId {
    const BUILD_HASHER: foldhash::fast::FixedState = foldhash::fast::FixedState::with_seed(0);

    DataTransferId::from_raw(BUILD_HASHER.hash_one((data_device_id, serial)) as i64)
}

/// The default routine does floor, but we need round on Wayland.
fn logical_to_physical_rounded(size: LogicalSize<u32>, scale_factor: f64) -> PhysicalSize<u32> {
    let width = size.width as f64 * scale_factor;
    let height = size.height as f64 * scale_factor;
    (width.round(), height.round()).into()
}

/// Converts an image buffer to a Wayland buffer (`wl_buffer`)
fn image_to_buffer(
    width: i32,
    height: i32,
    data: &[u8],
    format: Format,
    pool: &mut SlotPool,
) -> Result<Buffer, CreateBufferError> {
    let (buffer, canvas) = pool.create_buffer(width, height, 4 * width, format)?;

    let data_chunks = data.as_chunks::<4>();
    let canvas_chunks = canvas.as_chunks_mut::<4>();
    for (canvas_chunk, rgba) in canvas_chunks.0.iter_mut().zip(data_chunks.0.iter()) {
        // Alpha in buffer is premultiplied.
        let alpha = rgba[3] as f32 / 255.;
        let r = (rgba[0] as f32 * alpha) as u32;
        let g = (rgba[1] as f32 * alpha) as u32;
        let b = (rgba[2] as f32 * alpha) as u32;
        let color = ((rgba[3] as u32) << 24) + (r << 16) + (g << 8) + b;
        *canvas_chunk = color.to_le_bytes();
    }

    Ok(buffer)
}

#[cfg(test)]
mod clipboard_receive_tests {
    use std::fs::File;
    use std::io::{ErrorKind, Read};

    use rustix::pipe::{PipeFlags, pipe_with};
    use wayland_client::protocol::wl_data_offer::WlDataOffer;
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};

    use super::{Offering, SeatKey, Selection, SelectionOffer, SelectionReceiveError};

    struct ProxyState;

    impl Dispatch<WlRegistry, ()> for ProxyState {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wayland_client::protocol::wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    delegate_noop!(ProxyState: ignore WlDataOffer);
    delegate_noop!(ProxyState: ignore WlSeat);

    #[test]
    fn start_receive_queues_request_and_flushes_fd_without_blocking() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("connection");
        let queue = connection.new_event_queue::<ProxyState>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let offer = registry.bind::<WlDataOffer, _, _>(2, 1, &handle, ());
        let snapshot = SelectionOffer::from_live_offer(
            Selection::Clipboard,
            connection,
            Offering::Clipboard(offer),
            vec!["text/plain;charset=utf-8".to_owned()],
            SeatKey::from_global_name(1),
        );

        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        snapshot.start_receive("text/plain;charset=utf-8", write_fd).expect("queued");

        // Because the request and fd were flushed into the Unix socket buffer,
        // the peer still holds a write-end reference and reading returns
        // WouldBlock rather than EOF.
        let mut reader = File::from(read_fd);
        assert_eq!(reader.read(&mut [0]).expect_err("pending peer").kind(), ErrorKind::WouldBlock);
    }

    /// A destroyed offer reports [`SelectionReceiveError::Retired`] without
    /// transferring the pipe write end to the peer socket.
    #[test]
    fn retired_offer_is_not_queued() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("connection");
        let queue = connection.new_event_queue::<ProxyState>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let offer = registry.bind::<WlDataOffer, _, _>(2, 1, &handle, ());
        let snapshot = SelectionOffer::from_live_offer(
            Selection::Clipboard,
            connection,
            Offering::Clipboard(offer.clone()),
            vec!["text/plain".to_owned()],
            SeatKey::from_global_name(1),
        );
        offer.destroy();

        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        let error = snapshot.start_receive("text/plain", write_fd).expect_err("retired");
        assert!(matches!(error, SelectionReceiveError::Retired), "{error}");

        // Nothing was transferred, so dropping the local writer reaches EOF immediately.
        let mut reader = File::from(read_fd);
        assert_eq!(reader.read(&mut [0]).expect("eof"), 0);
    }

    #[test]
    fn closed_connection_reports_io_error_not_retired() {
        let (client, server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("connection");
        let queue = connection.new_event_queue::<ProxyState>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let offer = registry.bind::<WlDataOffer, _, _>(2, 1, &handle, ());
        let snapshot = SelectionOffer::from_live_offer(
            Selection::Clipboard,
            connection,
            Offering::Clipboard(offer),
            vec!["text/plain".to_owned()],
            SeatKey::from_global_name(1),
        );
        drop(server);

        let (_read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        let error = snapshot.start_receive("text/plain", write_fd).expect_err("io");
        assert!(matches!(error, SelectionReceiveError::Io(_)), "{error}");
    }

    #[test]
    fn seat_key_matches_registry_global_across_distinct_proxies() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("connection");
        let queue = connection.new_event_queue::<ProxyState>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let seat_a = registry.bind::<WlSeat, _, _>(7, 1, &handle, ());
        let seat_b = registry.bind::<WlSeat, _, _>(7, 1, &handle, ());
        assert_ne!(seat_a.id(), seat_b.id());

        let key_a = SeatKey::from_global_name(7);
        let key_b = SeatKey::from_global_name(7);
        let key_other = SeatKey::from_global_name(9);
        assert_eq!(key_a, key_b);
        assert_eq!(key_a.global_name(), 7);
        assert_ne!(key_a, key_other);
    }
}
