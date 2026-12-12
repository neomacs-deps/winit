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
use std::fs::File;
use std::hash::BuildHasher;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use dpi::{LogicalSize, PhysicalSize};
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use sctk::reexports::client::Proxy;
use sctk::reexports::client::backend::ObjectId;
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

/// Limits for one clipboard receive on Winit's data device.
///
/// The read returns the compositor's bytes unchanged. It does not rewrite
/// newlines. A receive that would pass `max_bytes` fails instead of truncating.
#[derive(Debug, Clone, Copy)]
pub struct ClipboardReceiveBound {
    /// Maximum number of bytes accepted from the pipe.
    pub max_bytes: usize,
    /// Give up when this long passes with no new byte.
    pub idle: Duration,
    /// Give up when this long passes from the start of the read.
    pub total: Duration,
}

/// Failure of [`ClipboardOffer::receive`].
///
/// [`Retired`](Self::Retired) means the offer died before the request was
/// marshaled. That is not an empty selection. An empty selection is `Ok` of
/// an empty buffer after the compositor closes the pipe.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClipboardReceiveError {
    /// The offer was destroyed before `wl_data_offer.receive` was queued.
    Retired,
    /// `idle` or `total` elapsed before the pipe closed.
    TimedOut,
    /// The transfer produced more than [`ClipboardReceiveBound::max_bytes`].
    Exceeded,
    /// The pipe, the flush, or the poll failed.
    Io(io::Error),
}

impl std::fmt::Display for ClipboardReceiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retired => write!(f, "clipboard offer was retired before receive"),
            Self::TimedOut => write!(f, "clipboard receive timed out"),
            Self::Exceeded => write!(f, "clipboard receive exceeded its byte bound"),
            Self::Io(error) => write!(f, "clipboard receive failed: {error}"),
        }
    }
}

impl std::error::Error for ClipboardReceiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Retired | Self::TimedOut | Self::Exceeded => None,
        }
    }
}

/// Clipboard selection currently offered to Winit's data device on one seat.
///
/// The `wl_data_offer` stays inside Winit. Callers read it through
/// [`Self::receive`], which marshals the request under the proxy lock so a
/// retire cannot look like an empty transfer.
#[derive(Debug)]
pub struct ClipboardOffer {
    connection: Connection,
    offer: WlDataOffer,
    mime_types: Vec<String>,
    seat: ObjectId,
}

impl ClipboardOffer {
    /// Seat whose data device owns this offer.
    pub fn seat(&self) -> &ObjectId {
        &self.seat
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
    /// A `true` result can go stale before [`Self::receive`] marshals the
    /// request. Retirement is [`ClipboardReceiveError::Retired`], not an
    /// empty buffer.
    pub fn is_alive(&self) -> bool {
        self.offer.is_alive()
    }

    /// Snapshot an offer the caller already holds.
    ///
    /// [`ActiveEventLoop::clipboard_offer`] is the production constructor.
    /// Tests use this to retire the same proxy the snapshot stores.
    pub fn from_live_offer(
        connection: Connection,
        offer: WlDataOffer,
        mime_types: Vec<String>,
        seat: ObjectId,
    ) -> Self {
        Self { connection, offer, mime_types, seat }
    }

    /// Receive `mime` from this offer, up to `bound`.
    ///
    /// Safe to call off the event-loop thread. The request is sent on Winit's
    /// connection and flushed before the read. Bytes are the wire bytes.
    pub fn receive(
        &self,
        mime: &str,
        bound: ClipboardReceiveBound,
    ) -> Result<Vec<u8>, ClipboardReceiveError> {
        let (read_fd, write_fd) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)
            .map_err(|error| ClipboardReceiveError::Io(error.into()))?;
        self.offer
            .send_request(wl_data_offer::Request::Receive {
                mime_type: mime.to_owned(),
                fd: write_fd.as_fd(),
            })
            .map_err(|_| ClipboardReceiveError::Retired)?;
        drop(write_fd);
        self.connection
            .flush()
            .map_err(|error| ClipboardReceiveError::Io(io::Error::other(error.to_string())))?;
        read_bounded(File::from(read_fd), bound)
    }
}

fn read_bounded(
    mut reader: File,
    bound: ClipboardReceiveBound,
) -> Result<Vec<u8>, ClipboardReceiveError> {
    let started = Instant::now();
    let mut last_progress = started;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8 * 1024];
    loop {
        if buf.len() > bound.max_bytes {
            return Err(ClipboardReceiveError::Exceeded);
        }
        let total_left = bound.total.saturating_sub(started.elapsed());
        let idle_left = bound.idle.saturating_sub(last_progress.elapsed());
        if total_left.is_zero() || idle_left.is_zero() {
            return Err(ClipboardReceiveError::TimedOut);
        }
        let wait = total_left.min(idle_left);
        let timeout = Timespec::try_from(wait).unwrap_or(Timespec { tv_sec: 1, tv_nsec: 0 });
        let mut pollfd = [PollFd::new(&reader, PollFlags::IN)];
        match rustix::event::poll(&mut pollfd, Some(&timeout)) {
            Ok(0) => return Err(ClipboardReceiveError::TimedOut),
            Ok(_) => {},
            Err(Errno::INTR) => continue,
            Err(error) => return Err(ClipboardReceiveError::Io(error.into())),
        }
        let room = bound.max_bytes.saturating_sub(buf.len());
        let want = room.min(tmp.len());
        // `room == 0` still has to observe EOF so an exact-sized transfer can succeed.
        let read_into = if want == 0 { &mut tmp[..1] } else { &mut tmp[..want] };
        match reader.read(read_into) {
            Ok(0) => return Ok(buf),
            Ok(n) if want == 0 => {
                let _ = n;
                return Err(ClipboardReceiveError::Exceeded);
            },
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                last_progress = Instant::now();
            },
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(ClipboardReceiveError::Io(error)),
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
    /// focus retires it. [`ClipboardOffer::receive`] reports that as
    /// [`ClipboardReceiveError::Retired`] instead of an empty buffer.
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
    use std::io::Write;
    use std::time::Duration;

    use rustix::pipe::{PipeFlags, pipe_with};
    use wayland_client::protocol::wl_data_offer::WlDataOffer;
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};

    use super::{ClipboardOffer, ClipboardReceiveBound, ClipboardReceiveError, read_bounded};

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

    fn bound(max_bytes: usize, idle_ms: u64, total_ms: u64) -> ClipboardReceiveBound {
        ClipboardReceiveBound {
            max_bytes,
            idle: Duration::from_millis(idle_ms),
            total: Duration::from_millis(total_ms),
        }
    }

    #[test]
    fn exact_transfer_returns_wire_bytes() {
        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        let mut writer = File::from(write_fd);
        writer.write_all(b"a\r\nb").expect("write");
        drop(writer);
        let got = read_bounded(File::from(read_fd), bound(64, 200, 500)).expect("read");
        assert_eq!(got, b"a\r\nb");
    }

    #[test]
    fn idle_without_eof_times_out() {
        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        // Keep the writer alive so the reader never sees EOF.
        let _writer = File::from(write_fd);
        let error = read_bounded(File::from(read_fd), bound(64, 30, 200)).expect_err("timeout");
        assert!(matches!(error, ClipboardReceiveError::TimedOut), "{error}");
    }

    #[test]
    fn oversize_transfer_is_not_truncated() {
        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        let mut writer = File::from(write_fd);
        writer.write_all(b"01234567").expect("write");
        drop(writer);
        let error = read_bounded(File::from(read_fd), bound(4, 200, 500)).expect_err("bound");
        assert!(matches!(error, ClipboardReceiveError::Exceeded), "{error}");
    }

    /// An empty selection is `Ok` of an empty buffer after the pipe closes.
    /// A destroyed offer is [`ClipboardReceiveError::Retired`] and never that
    /// buffer.
    #[test]
    fn retired_offer_is_not_an_empty_selection() {
        let (read_fd, write_fd) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).expect("pipe");
        drop(File::from(write_fd));
        let empty = read_bounded(File::from(read_fd), bound(64, 200, 500)).expect("empty");
        assert_eq!(empty, b"");

        let (client, _server) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let connection = Connection::from_socket(client).expect("connection");
        let queue = connection.new_event_queue::<ProxyState>();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let seat = registry.bind::<WlSeat, _, _>(1, 1, &handle, ()).id();
        let offer = registry.bind::<WlDataOffer, _, _>(2, 1, &handle, ());
        let snapshot = ClipboardOffer {
            connection,
            offer: offer.clone(),
            mime_types: vec!["text/plain".to_owned()],
            seat,
        };
        offer.destroy();
        let error = snapshot.receive("text/plain", bound(64, 200, 500)).expect_err("retired");
        assert!(matches!(error, ClipboardReceiveError::Retired), "{error}");
    }
}
