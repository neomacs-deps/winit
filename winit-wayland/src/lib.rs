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
use std::os::fd::BorrowedFd;
use std::ptr::NonNull;

use dpi::{LogicalSize, PhysicalSize};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::{ObjectId, WaylandError};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::shm::slot::{Buffer, CreateBufferError, SlotPool};
use wayland_client::Connection;
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_shm::Format;
use winit_core::data_transfer::DataTransferId;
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

pub use self::data_transfer::{DataOffer, DragSource, MimeData, MimeType};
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
    #[inline]
    pub const fn from_global_name(global_name: u32) -> Self {
        Self(global_name)
    }

    /// Return the `wl_registry` global name for this seat.
    #[inline]
    pub const fn global_name(self) -> u32 {
        self.0
    }
}

/// Failure of [`ClipboardOffer::start_receive`].
///
/// [`Retired`](Self::Retired) means the offer died before the request was
/// marshaled. That is not an empty selection.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClipboardReceiveError {
    /// The offer was destroyed before `wl_data_offer.receive` was queued.
    Retired,
    /// Flushing Winit's Wayland connection failed.
    Io(io::Error),
}

impl std::fmt::Display for ClipboardReceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retired => write!(f, "clipboard offer was retired before receive"),
            Self::Io(error) => write!(f, "clipboard receive failed: {error}"),
        }
    }
}

impl std::error::Error for ClipboardReceiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Retired => None,
        }
    }
}

/// Clipboard selection currently offered to Winit's data device on one seat.
///
/// The `wl_data_offer` stays inside Winit. Callers initiate transfers through
/// [`Self::start_receive`], which marshals `wl_data_offer.receive` under the
/// proxy lock and flushes Winit's connection without blocking on the selection
/// owner, so a retired offer cannot look like an empty transfer.
#[derive(Debug)]
pub struct ClipboardOffer {
    connection: Connection,
    offer: WlDataOffer,
    mime_types: Vec<String>,
    seat: SeatKey,
}

impl ClipboardOffer {
    /// Registry global key of the seat whose data device owns this offer.
    pub fn seat(&self) -> SeatKey {
        self.seat
    }

    /// Wayland id of the offer. A later snapshot with a different id replaced it.
    pub fn offer_id(&self) -> ObjectId {
        self.offer.id()
    }

    /// MIME types the compositor advertised for this offer, in offer order.
    pub fn mime_types(&self) -> &[String] {
        &self.mime_types
    }

    /// Fast path for a proxy Winit has already destroyed.
    ///
    /// A `true` result can go stale before [`Self::start_receive`] marshals
    /// the request. Retirement is [`ClipboardReceiveError::Retired`], not an
    /// empty selection.
    pub fn is_alive(&self) -> bool {
        self.offer.is_alive()
    }

    /// Snapshot an offer the caller already holds.
    ///
    /// [`ActiveEventLoop::clipboard_offer`] is the production constructor.
    /// Tests use this to pass a [`SeatKey`] or retire the same proxy the
    /// snapshot stores.
    pub fn from_live_offer(
        connection: Connection,
        offer: WlDataOffer,
        mime_types: Vec<String>,
        seat: SeatKey,
    ) -> Self {
        Self { connection, offer, mime_types, seat }
    }

    /// Queue `wl_data_offer.receive` for `mime` into `fd` and flush Winit's
    /// Wayland connection without blocking on the selection owner.
    ///
    /// Safe to call off the event-loop thread. The caller owns the pipe and
    /// drives reading it (with its own poll loop, size cap, and timeouts).
    pub fn start_receive(
        &self,
        mime: &str,
        fd: BorrowedFd<'_>,
    ) -> Result<(), ClipboardReceiveError> {
        self.offer
            .send_request(wl_data_offer::Request::Receive { mime_type: mime.to_owned(), fd })
            .map_err(|_| ClipboardReceiveError::Retired)?;
        match self.connection.flush() {
            Ok(()) => Ok(()),
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(WaylandError::Io(err)) => Err(ClipboardReceiveError::Io(err)),
            Err(error) => Err(ClipboardReceiveError::Io(io::Error::other(error.to_string()))),
        }
    }
}

/// Additional methods on [`ActiveEventLoop`] that are specific to Wayland.
pub trait ActiveEventLoopExtWayland {
    /// True if the [`ActiveEventLoop`] uses Wayland.
    fn is_wayland(&self) -> bool;

    /// Snapshot the focused seat's clipboard offer.
    ///
    /// The offer belongs to Winit's data device for that seat, including a
    /// keyboard-only seat. Dispatching a new selection or losing keyboard
    /// focus retires it. [`ClipboardOffer::start_receive`] reports that as
    /// [`ClipboardReceiveError::Retired`] instead of an empty selection.
    ///
    /// A selection the compositor has sent but this queue has not dispatched
    /// yet is not in the snapshot. The next call after dispatch observes it.
    fn clipboard_offer(&self) -> Option<ClipboardOffer>;
}

impl ActiveEventLoopExtWayland for dyn CoreActiveEventLoop + '_ {
    #[inline]
    fn is_wayland(&self) -> bool {
        self.cast_ref::<ActiveEventLoop>().is_some()
    }

    fn clipboard_offer(&self) -> Option<ClipboardOffer> {
        self.cast_ref::<ActiveEventLoop>()?.clipboard_offer()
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
    use std::os::fd::AsFd;

    use rustix::pipe::{PipeFlags, pipe_with};
    use wayland_client::protocol::wl_data_offer::WlDataOffer;
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};

    use super::{ClipboardOffer, ClipboardReceiveError, SeatKey};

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
        let snapshot = ClipboardOffer::from_live_offer(
            connection,
            offer,
            vec!["text/plain;charset=utf-8".to_owned()],
            SeatKey::from_global_name(1),
        );

        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        snapshot.start_receive("text/plain;charset=utf-8", write_fd.as_fd()).expect("queued");
        drop(write_fd);

        // Because the request and fd were flushed into the Unix socket buffer,
        // the peer still holds a write-end reference and reading returns
        // WouldBlock rather than EOF.
        let mut reader = File::from(read_fd);
        assert_eq!(reader.read(&mut [0]).expect_err("pending peer").kind(), ErrorKind::WouldBlock);
    }

    /// A destroyed offer reports [`ClipboardReceiveError::Retired`] without
    /// transferring the pipe write end to the peer socket.
    #[test]
    fn retired_offer_is_not_queued() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("connection");
        let queue = connection.new_event_queue::<ProxyState>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let offer = registry.bind::<WlDataOffer, _, _>(2, 1, &handle, ());
        let snapshot = ClipboardOffer::from_live_offer(
            connection,
            offer.clone(),
            vec!["text/plain".to_owned()],
            SeatKey::from_global_name(1),
        );
        offer.destroy();

        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        let error = snapshot.start_receive("text/plain", write_fd.as_fd()).expect_err("retired");
        assert!(matches!(error, ClipboardReceiveError::Retired), "{error}");
        drop(write_fd);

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
        let snapshot = ClipboardOffer::from_live_offer(
            connection,
            offer,
            vec!["text/plain".to_owned()],
            SeatKey::from_global_name(1),
        );
        drop(server);

        let (_read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        let error = snapshot.start_receive("text/plain", write_fd.as_fd()).expect_err("io");
        assert!(matches!(error, ClipboardReceiveError::Io(_)), "{error}");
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
