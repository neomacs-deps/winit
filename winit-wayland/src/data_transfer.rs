//! Types related to data transfer (drag-and-drop and clipboard).

use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::io::{self, BufRead, Cursor, ErrorKind, Write};
use std::ops::{BitOr, Deref};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fmt, mem};

use calloop::timer::{TimeoutAction, Timer};
use calloop::PostAction;
use dpi::{LogicalPosition, PhysicalPosition};
use foldhash::{HashMap, HashSet};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::pipe::{self, PipeFlags};
use sctk::compositor::Surface;
use sctk::data_device_manager::data_device::{DataDeviceData, DataDeviceHandler};
use sctk::data_device_manager::data_offer::{
    DataOfferHandler, DragOffer, SelectionOffer as ClipboardOffer, receive_to_fd,
};
use sctk::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler, DragSource as SctkDragSource,
};
use sctk::data_device_manager::{ReadPipe, WritePipe};
use sctk::primary_selection::device::{PrimarySelectionDeviceData, PrimarySelectionDeviceHandler};
use sctk::primary_selection::offer::PrimarySelectionOffer;
use sctk::primary_selection::selection::{
    PrimarySelectionSource as SctkPrimarySelectionSource, PrimarySelectionSourceHandler,
};
use sctk::reexports::client::backend::ObjectId;
use sctk::reexports::protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1;
use sctk::reexports::protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1;
use sctk::shell::WaylandSurface;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_data_device::WlDataDevice;
use wayland_client::protocol::wl_data_device_manager::DndAction as WlDndAction;
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::WlDataSource;
use wayland_client::protocol::wl_shm::Format;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use winit_core::data_transfer::{
    DataTransfer, DataTransferId, DataTransferSend, SendData, TransferType, TypeHint, TypedData,
};
use winit_core::error::{NotSupportedError, TransferError, UnknownTransfer,FetchError};
use crate::{
    Selection, SelectionError, SelectionEvent, SelectionOwnership, SelectionRelease,
    SelectionToken,
};
use winit_core::event::WindowEvent;
use winit_core::event_loop::{AsyncRequestSerial, DndAction, DragIcon};
use winit_core::icon::RgbaIcon;
use winit_core::window::WindowId;

use crate::state::WinitState;
use crate::{image_to_buffer, make_data_transfer_id};

#[derive(Default, Debug, PartialEq, Eq, Clone, Hash)]
enum Charset {
    #[default]
    Utf8,
}

/// MIME type as string, with an optional hint detected from the MIME type.
#[derive(Debug, PartialEq, Eq, Clone, Hash)]
pub struct MimeType {
    mime: Arc<str>,
    hint: Option<TypeHint>,
}

/// Error returned by [`MimeType::new`] for an invalid exact MIME spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidMimeType(String);

impl fmt::Display for InvalidMimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidMimeType {}

// MIME types
// Files
const TEXT_URI_LIST: &str = "text/uri-list";
// Plaintext
const TEXT_PLAIN: &str = "text/plain";
const TEXT_PLAIN_CHARSET_UTF8: &str = "text/plain;charset=utf-8";
// Used mostly when transferring to Xwayland.
const TEXT_PLAIN_UTF8_STRING: &str = "UTF8_STRING";
// HTML
const TEXT_HTML: &str = "text/html";
const TEXT_HTML_CHARSET_UTF8: &str = "text/html;charset=utf-8";
// RTF
const APPLICATION_RTF: &str = "application/rtf";
// Audio
const AUDIO_AAC: &str = "audio/aac";
const AUDIO_AIFF: &str = "audio/aiff";
const AUDIO_FLAC: &str = "audio/flac";
const AUDIO_WAV: &str = "audio/wav";
const AUDIO_WAVE: &str = "audio/wave";
const AUDIO_X_WAV: &str = "audio/x-wav";
const AUDIO_VND_WAV: &str = "audio/vnd.wav";
const AUDIO_VND_WAVE: &str = "audio/vnd.wave";
const AUDIO_MPEG: &str = "audio/mpeg";
const AUDIO_OGG: &str = "audio/ogg";
// Image
const IMAGE_BMP: &str = "image/bmp";
const IMAGE_GIF: &str = "image/gif";
const IMAGE_JPEG: &str = "image/jpeg";
const IMAGE_PJPEG: &str = "image/pjpeg";
const IMAGE_PNG: &str = "image/png";
const IMAGE_SVG: &str = "image/svg+xml";
const IMAGE_TIFF: &str = "image/tiff";
const IMAGE_WEBP: &str = "image/webp";
const IMAGE_X_ICON: &str = "image/x-icon";
const IMAGE_RAW: &str = "image/x-panasonic-raw";

#[derive(Debug)]
struct UnexpectedCharsetError<'a>(&'a str);

impl std::error::Error for UnexpectedCharsetError<'_> {}

impl fmt::Display for UnexpectedCharsetError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Unsupported charset: {}", self.0)
    }
}

impl MimeType {
    /// Construct a MIME type whose wire spelling is kept exactly as given.
    ///
    /// Unlike [`TypeHint`], this does not expand known hints into sibling
    /// spellings: a source advertising `MimeType::new("application/x-custom")`
    /// offers exactly that string. Validation only rejects the empty string
    /// and embedded NUL, since Wayland admits arbitrary UTF-8 target names.
    pub fn new(mime: impl Into<String>) -> Result<Self, InvalidMimeType> {
        let mime = mime.into();
        if mime.is_empty() {
            return Err(InvalidMimeType("MIME type is empty".to_owned()));
        }
        if mime.as_bytes().contains(&0) {
            return Err(InvalidMimeType("MIME type contains NUL".to_owned()));
        }
        Ok(Self::parse(mime))
    }

    /// The exact wire spelling of this MIME type.
    pub fn as_str(&self) -> &str {
        &self.mime
    }

    const MIME_HINT_MAP: &[(&str, TypeHint)] = &[
        // Files
        (TEXT_URI_LIST, TypeHint::UriList),
        // Plaintext
        (TEXT_PLAIN_CHARSET_UTF8, TypeHint::Plaintext),
        (TEXT_PLAIN, TypeHint::Plaintext),
        (TEXT_PLAIN_UTF8_STRING, TypeHint::Plaintext),
        // HTML
        (TEXT_HTML, TypeHint::Html),
        (TEXT_HTML_CHARSET_UTF8, TypeHint::Html),
        // RTF
        (APPLICATION_RTF, TypeHint::Rtf),
        // Audio
        (AUDIO_AAC, TypeHint::Audio { extension_hint: Some("aac") }),
        (AUDIO_AIFF, TypeHint::Audio { extension_hint: Some("aif") }),
        (AUDIO_FLAC, TypeHint::Audio { extension_hint: Some("flac") }),
        (AUDIO_VND_WAV, TypeHint::Audio { extension_hint: Some("wav") }),
        (AUDIO_VND_WAVE, TypeHint::Audio { extension_hint: Some("wav") }),
        (AUDIO_WAV, TypeHint::Audio { extension_hint: Some("wav") }),
        (AUDIO_WAVE, TypeHint::Audio { extension_hint: Some("wav") }),
        (AUDIO_X_WAV, TypeHint::Audio { extension_hint: Some("wav") }),
        (AUDIO_OGG, TypeHint::Audio { extension_hint: Some("ogg") }),
        (AUDIO_MPEG, TypeHint::Audio { extension_hint: Some("mp3") }),
        // Image
        (IMAGE_BMP, TypeHint::Image { extension_hint: Some("bmp") }),
        (IMAGE_GIF, TypeHint::Image { extension_hint: Some("gif") }),
        (IMAGE_JPEG, TypeHint::Image { extension_hint: Some("jpg") }),
        (IMAGE_PJPEG, TypeHint::Image { extension_hint: Some("jpg") }),
        (IMAGE_PNG, TypeHint::Image { extension_hint: Some("png") }),
        (IMAGE_RAW, TypeHint::Image { extension_hint: Some("raw") }),
        (IMAGE_SVG, TypeHint::Image { extension_hint: Some("svg") }),
        (IMAGE_TIFF, TypeHint::Image { extension_hint: Some("tiff") }),
        (IMAGE_WEBP, TypeHint::Image { extension_hint: Some("webp") }),
        (IMAGE_X_ICON, TypeHint::Image { extension_hint: Some("ico") }),
    ];

    // Returns an iterator so that things like the multiple charsets for plaintext/HTML
    // and the multiple ways of expressing .wav work correctly.
    fn from_dyn(type_: &dyn TransferType) -> impl Iterator<Item = Self> {
        let downcast = type_.cast_ref::<Self>().cloned();
        let downcast_failed = downcast.is_none();
        // This filter is a bit hacky, but it's the only way to ensure that we always
        // return the same type.
        let from_hint = downcast_failed
            .then_some(
                Self::MIME_HINT_MAP
                    .iter()
                    .filter(move |(_, haystack)| TransferType::matches(haystack, type_))
                    .map(move |(mime, _)| Self {
                        mime: mime.to_string().into(),
                        hint: type_.hint(),
                    }),
            )
            .into_iter()
            .flatten();

        downcast.into_iter().chain(from_hint)
    }

    // TODO: We should properly parse MIME types using `mime` or a similar crate.
    fn parse_charset(&self) -> Result<Charset, UnexpectedCharsetError<'_>> {
        let Some((_, charset)) = self
            .mime
            .split_once(';')
            .and_then(|(_essence, options)| options.split_once("charset="))
        else {
            return Ok(Default::default());
        };

        let charset = charset.split_once(',').map(|(first, _)| first).unwrap_or(charset).trim();

        if charset == "utf-8" { Ok(Charset::Utf8) } else { Err(UnexpectedCharsetError(charset)) }
    }

    fn parse(mime: String) -> Self {
        let hint = Self::MIME_HINT_MAP
            .iter()
            .find_map(|(haystack, hint)| (*haystack == &*mime).then_some(*hint))
            .or_else(|| {
                if mime.starts_with("image/") {
                    Some(TypeHint::Image { extension_hint: None })
                } else if mime.starts_with("audio/") {
                    Some(TypeHint::Audio { extension_hint: None })
                } else {
                    None
                }
            });

        Self { mime: mime.into(), hint }
    }
}

impl fmt::Display for MimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.mime.fmt(f)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct UnknownTypeHint(pub TypeHint);

impl fmt::Display for UnknownTypeHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Unknown type hint: {:?}", self.0)
    }
}

impl TryFrom<TypeHint> for MimeType {
    type Error = UnknownTypeHint;

    fn try_from(hint: TypeHint) -> Result<Self, Self::Error> {
        let mime = Self::MIME_HINT_MAP
            .iter()
            .find_map(|(mime, haystack)| (*haystack == hint).then_some(*mime))
            .ok_or(UnknownTypeHint(hint))?;

        Ok(Self { mime: mime.to_owned().into(), hint: Some(hint) })
    }
}

impl TransferType for MimeType {
    fn hint(&self) -> Option<TypeHint> {
        self.hint
    }

    fn matches(&self, other: &dyn TransferType) -> bool {
        if let Some(other_mime) = other.cast_ref::<Self>() {
            *self == *other_mime
        } else {
            // If either hint is `None`, return false
            self.hint().is_some_and(|hint| other.hint() == Some(hint))
        }
    }
}

type BytesResult = Result<Vec<u8>, Arc<io::Error>>;

#[derive(Debug)]
pub struct MimeData {
    mime_type: MimeType,
    result: BytesResult,
}

impl MimeData {
    fn new(mime_type: MimeType, result: BytesResult) -> Self {
        Self { mime_type, result }
    }

    fn data(&self) -> io::Result<&[u8]> {
        fn arc_to_io_error(arc: Arc<io::Error>) -> io::Error {
            io::Error::new(arc.kind(), arc)
        }

        self.result.as_deref().map_err(|e| arc_to_io_error(e.clone()))
    }
}

impl TypedData for MimeData {
    fn type_(&self) -> &dyn TransferType {
        &self.mime_type
    }

    fn try_read(&self) -> Option<Box<dyn io::BufRead>> {
        let data = self.data().ok()?.to_owned();

        Some(Box::new(io::Cursor::new(data)))
    }

    fn try_as_bytes(&self) -> io::Result<Vec<u8>> {
        self.data().map(ToOwned::to_owned)
    }

    fn try_as_uris(&self) -> io::Result<Vec<String>> {
        let data = self.data()?;

        Cursor::new(&data)
            .lines()
            .filter(|result| match result {
                Ok(s) => !s.starts_with('#'),
                // We want to maintain errors, so the final `collect` returns an error too
                Err(_) => true,
            })
            .collect()
    }

    fn try_as_string(&self) -> io::Result<String> {
        let charset = self.mime_type.parse_charset();

        let data = self.data()?;

        match charset {
            Ok(Charset::Utf8) => {
                let text = String::from_utf8(data.to_vec())
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if self.mime_type.mime.contains(TEXT_PLAIN) {
                    // Normalize CR and CRLF into LF.
                    //
                    // 'text' mime types require CRLF line ending according to
                    // RFC-2046, however the platform line terminator and what applications
                    // expect is LF.
                    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
                } else {
                    Ok(text)
                }
            },
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    }
}

/// A snapshot of a data transfer offered by the compositor, implementing [`DataTransfer`].
#[derive(Debug, Clone)]
pub struct DataOffer {
    mime_types: Arc<[MimeType]>,
    transfer_id: DataTransferId,
}

impl DataOffer {
    fn new(mime_types: &[String], transfer_id: DataTransferId) -> Self {
        Self {
            mime_types: mime_types.iter().map(|mime| MimeType::parse(mime.clone())).collect(),
            transfer_id,
        }
    }

    fn transfer_id(&self) -> DataTransferId {
        self.transfer_id
    }

    fn first_mime_type(&self) -> Option<&MimeType> {
        self.mime_types.first()
    }

    fn find_type_dyn<'a>(&'a self, type_: &'a dyn TransferType) -> Option<&'a MimeType> {
        match type_.cast_ref::<MimeType>() {
            Some(mime_type) => Some(mime_type),
            None => {
                let hint = type_.hint()?;
                self.mime_types.iter().find(|mime_type| {
                    mime_type.hint().is_some_and(|haystack| haystack.matches(&hint))
                })
            },
        }
    }
}

impl DataTransfer for DataOffer {
    fn for_each_available_type<'this>(
        &'this self,
        func: &'_ mut dyn FnMut(&'this dyn TransferType) -> std::ops::ControlFlow<()>,
    ) {
        let _ = self.mime_types.iter().map(|mime| mime as &dyn TransferType).try_for_each(func);
    }
}

#[derive(Debug)]
struct DataFetch {
    id: DataTransferId,
    serial: AsyncRequestSerial,
    window_id: WindowId,
    mime_type: Option<MimeType>,
    buffer: Vec<u8>,
}

impl DataFetch {
    fn new(
        id: DataTransferId,
        serial: AsyncRequestSerial,
        mime_type: MimeType,
        window_id: WindowId,
    ) -> Self {
        Self { id, serial, window_id, mime_type: Some(mime_type), buffer: Vec::new() }
    }

    fn read(&mut self, file: &mut impl io::Read, state: &mut WinitState) -> PostAction {
        let result = match file.read_to_end(&mut self.buffer) {
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                return PostAction::Continue;
            },
            Ok(0) => Ok(mem::take(&mut self.buffer)),
            Ok(_) => {
                return PostAction::Continue;
            },
            Err(e) => Err(Arc::new(e)),
        };

        state.events_sink.push_window_event(
            WindowEvent::DataTransferReceived {
                id: self.id,
                serial: self.serial,
                // `unwrap` is safe here, as completion happens exactly once.
                value: Arc::new(MimeData::new(self.mime_type.take().unwrap(), result)),
            },
            self.window_id,
        );

        state.dispatched_events = true;

        state.data_transfer_state.fetch_completed(self.id, self.serial);

        PostAction::Remove
    }
}

enum Session<'a> {
    Drag(&'a mut DragSession),
    Clipboard(&'a mut ClipboardSession),
}

impl Session<'_> {
    fn data(&self) -> &DataOffer {
        match self {
            Session::Drag(session) => &session.data,
            Session::Clipboard(session) => &session.data,
        }
    }

    fn start_fetch(self, mime_type: String, writefd: OwnedFd, serial: AsyncRequestSerial) {
        match self {
            Session::Drag(session) => session.start_fetch(mime_type, writefd, serial),
            Session::Clipboard(session) => session.start_fetch(mime_type, writefd, serial),
        }
    }

    fn fetch_completed(self, serial: AsyncRequestSerial) {
        let fetches = match self {
            Session::Drag(session) => &mut session.fetches,
            Session::Clipboard(session) => &mut session.fetches,
        };

        let removed = fetches.remove(&serial);
        debug_assert!(removed, "fetch completed without a matching start_fetch");
    }
}

/// Inactivity and hard deadlines for one outgoing selection transfer.
///
/// A reader that stops draining a pipe must never block the display thread:
/// writes are non-blocking and the transfer is dropped when either deadline
/// passes.
const SEND_IDLE_TIMEOUT: Duration = Duration::from_secs(3);
const SEND_TOTAL_TIMEOUT: Duration = Duration::from_millis(4_500);
/// How often the writer watchdog checks the idle deadline.
const SEND_IDLE_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// One outgoing selection source this process created.
///
/// A source is only a channel: the bytes it serves come from the selection
/// slot's single local value, so a source the compositor accepted earlier can
/// serve a newer store the compositor rejected.
struct SourceEntry<S> {
    token: SelectionToken,
    /// Input serial passed to `set_selection` for this source.
    serial: u32,
    /// Private MIME the compositor echoes in the focused seat's selection
    /// offer when it accepted this source. It confirms a store without a
    /// compositor round trip.
    marker: String,
    seat: ObjectId,
    source: S,
    /// Text MIME types this source advertised, without the marker.
    mime_types: Vec<String>,
    /// Payload served only through this source. A different-MIME replacement
    /// that the compositor rejects keeps this source's previous payload
    /// without retaining any global history.
    payload: Box<dyn DataTransferSend>,
}

/// Upper bound on distinct-serial undecided groups retained per seat while its
/// [`SeatEchoBehavior`](crate::seat::SeatEchoBehavior) is still
/// [`Unknown`](crate::seat::SeatEchoBehavior::Unknown).
///
/// Same-serial stores collapse onto the oldest uncancelled entry in their
/// serial group at sync `done`, so this bound is only a backstop against
/// unbounded growth across distinct input serials on a hypothetical
/// non-echoing compositor that never sends `cancelled`.
const UNKNOWN_SEAT_UNDECIDED_CAP: usize = 8;

/// Wayland modular serial order: true when `older` strictly precedes `newer`.
fn serial_precedes(older: u32, newer: u32) -> bool {
    let delta = newer.wrapping_sub(older);
    delta != 0 && delta < (u32::MAX / 2)
}

/// One store awaiting its `wl_display.sync` callback.
struct Candidate<S> {
    entry: SourceEntry<S>,
    /// Done callback of the `wl_display.sync` queued right after this store.
    ///
    /// Requests are processed in order, so when this fires the compositor has
    /// either echoed the source's marker (the echo event was queued first and
    /// is already dispatched) or silently ignored the store.
    _sync: WlCallback,
    /// Keyboard-focus epoch of this store's seat when the store was issued.
    focus_epoch: u64,
}

/// Undecided sources retained for one seat after `wl_display.sync` completed
/// without an echo, typed by the seat's
/// [`SeatEchoBehavior`](crate::seat::SeatEchoBehavior).
///
/// - `Echoes`: the seat is known to echo markers, so silence occurs only after focus loss; keeping
///   the single latest source per seat is enforced by the variant itself.
/// - `Unknown`: no echo has been observed on this seat yet, so silence proves neither acceptance
///   nor rejection. Entries are grouped by input `serial` in Wayland serial order (oldest serial
///   first, newest serial last): within one serial group only the oldest uncancelled entry can be
///   the compositor's live selection, so newer same-serial entries fold onto it at sync `done`
///   (adopting their token when MIME types match and dropping their proxies). Distinct serials stay
///   separate up to [`UNKNOWN_SEAT_UNDECIDED_CAP`], where the backstop evicts a middle group so
///   neither the oldest nor the newest group is lost (R8-1).
enum UndecidedSources<S> {
    Echoes(SourceEntry<S>),
    Unknown(Vec<SourceEntry<S>>),
}

impl<S> UndecidedSources<S> {
    fn fold_into_unknown(
        entries: &mut Vec<SourceEntry<S>>,
        incoming: SourceEntry<S>,
        events: &mut Vec<SlotEvent>,
    ) {
        // Within one serial group only the oldest uncancelled entry can be the
        // live selection: fold any newer same-serial store onto it and destroy
        // the rejected proxy immediately.
        if let Some(oldest) = entries.iter_mut().find(|existing| existing.serial == incoming.serial)
        {
            if oldest.mime_types == incoming.mime_types {
                let SourceEntry { token, payload, .. } = incoming;
                events.push(SlotEvent::Rejected { token: oldest.token, surviving: Some(token) });
                oldest.token = token;
                oldest.payload = payload;
            } else {
                events.push(SlotEvent::Rejected {
                    token: incoming.token,
                    surviving: Some(oldest.token),
                });
            }
            return;
        }
        // Distinct serial: insert in Wayland modular serial order (oldest
        // serial first, newest serial last).
        let insert_at = entries
            .iter()
            .position(|existing| serial_precedes(incoming.serial, existing.serial))
            .unwrap_or(entries.len());
        entries.insert(insert_at, incoming);

        if entries.len() > UNKNOWN_SEAT_UNDECIDED_CAP {
            // Backstop cap reached across distinct uncancelled serials: keep
            // the oldest (index 0) and newest (last) groups, evicting the
            // second-oldest group.
            let evicted = entries.remove(1);
            events.push(SlotEvent::Rejected {
                token: evicted.token,
                surviving: entries.last().map(|entry| entry.token),
            });
            tracing::warn!(
                seat = ?evicted.seat,
                serial = evicted.serial,
                token = evicted.token.0,
                cap = UNKNOWN_SEAT_UNDECIDED_CAP,
                "unknown-echo seat exceeded distinct-serial undecided selection cap; evicting middle group"
            );
        }
    }

    fn new_unknown(entry: SourceEntry<S>) -> Self {
        Self::Unknown(vec![entry])
    }

    fn push_unknown(self, entry: SourceEntry<S>, events: &mut Vec<SlotEvent>) -> Self {
        let mut entries = match self {
            Self::Unknown(entries) => entries,
            Self::Echoes(prev) => vec![prev],
        };
        Self::fold_into_unknown(&mut entries, entry, events);
        Self::Unknown(entries)
    }

    fn newest(&self) -> Option<&SourceEntry<S>> {
        match self {
            Self::Echoes(entry) => Some(entry),
            Self::Unknown(entries) => entries.last(),
        }
    }

    fn any_source(&self, matches: impl Fn(&S) -> bool) -> bool {
        match self {
            Self::Echoes(entry) => matches(&entry.source),
            Self::Unknown(entries) => entries.iter().any(|entry| matches(&entry.source)),
        }
    }

    fn payload_mut(&mut self, matches: impl Fn(&S) -> bool) -> Option<&mut dyn DataTransferSend> {
        match self {
            Self::Echoes(entry) => matches(&entry.source).then_some(entry.payload.as_mut()),
            Self::Unknown(entries) => entries
                .iter_mut()
                .find(|entry| matches(&entry.source))
                .map(|entry| entry.payload.as_mut()),
        }
    }

    /// Remove matching sources and return `(removed_any, now_empty, removed_tokens)`.
    fn cancel(&mut self, matches: impl Fn(&S) -> bool) -> (bool, bool, Vec<SelectionToken>) {
        match self {
            Self::Echoes(entry) => {
                if matches(&entry.source) {
                    (true, true, vec![entry.token])
                } else {
                    (false, false, Vec::new())
                }
            },
            Self::Unknown(entries) => {
                let before = entries.len();
                let mut removed = Vec::new();
                entries.retain(|entry| {
                    if matches(&entry.source) {
                        removed.push(entry.token);
                        false
                    } else {
                        true
                    }
                });
                (entries.len() != before, entries.is_empty(), removed)
            },
        }
    }

    fn matches_marker(&self, mimes: &[String]) -> Option<usize> {
        match self {
            Self::Echoes(entry) => mimes.iter().any(|mime| mime == &entry.marker).then_some(0),
            Self::Unknown(entries) => {
                entries.iter().rposition(|entry| mimes.iter().any(|mime| mime == &entry.marker))
            },
        }
    }

    fn into_vec(self) -> Vec<SourceEntry<S>> {
        match self {
            Self::Echoes(entry) => vec![entry],
            Self::Unknown(entries) => entries,
        }
    }

    fn tokens(&self) -> Vec<SelectionToken> {
        match self {
            Self::Echoes(entry) => vec![entry.token],
            Self::Unknown(entries) => entries.iter().map(|entry| entry.token).collect(),
        }
    }
}

/// The local value and the outgoing sources of one selection.
///
/// `value` is THE selection value of this process: GNU keeps one local value
/// per selection (`pgtkselect.c:176-200`, `:1644-1655`) and so does this, so
/// nothing is keyed per source and nothing can be evicted. The sources live in
/// `current`/`undecided`/`pending`; whichever one the compositor holds serves
/// `value`.
/// - `current` holds at most one confirmed source per seat (newest last), so promoting a candidate
///   on one seat never destroys another seat's live source.
/// - `undecided` maps each seat (unique by construction) to its post-sync ambiguous sources, with
///   per-state retention encoded in [`UndecidedSources`].
/// - `pending` holds stores whose `wl_display.sync` has not completed yet, oldest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotEvent {
    Accepted(SelectionToken),
    Rejected { token: SelectionToken, surviving: Option<SelectionToken> },
    Lost(SelectionToken),
}

struct SelectionSlot<S> {
    current: Vec<SourceEntry<S>>,
    undecided: HashMap<ObjectId, UndecidedSources<S>>,
    pending: Vec<Candidate<S>>,
    events: Vec<SlotEvent>,
}

impl<S> Default for SelectionSlot<S> {
    fn default() -> Self {
        Self {
            current: Vec::new(),
            undecided: HashMap::default(),
            pending: Vec::new(),
            events: Vec::new(),
        }
    }
}

impl<S> std::fmt::Debug for SelectionSlot<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SelectionSlot")
            .field("current", &self.current.iter().map(|entry| entry.token).collect::<Vec<_>>())
            .field(
                "undecided",
                &self.undecided.values().flat_map(UndecidedSources::tokens).collect::<Vec<_>>(),
            )
            .field(
                "pending",
                &self.pending.iter().map(|candidate| candidate.entry.token).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl<S> SelectionSlot<S> {
    #[cfg(test)]
    fn token(&self) -> Option<SelectionToken> {
        self.pending
            .last()
            .map(|candidate| candidate.entry.token)
            .or_else(|| {
                self.undecided
                    .values()
                    .filter_map(UndecidedSources::newest)
                    .max_by_key(|entry| entry.token.0)
                    .map(|entry| entry.token)
            })
            .or_else(|| self.current.last().map(|entry| entry.token))
    }

    /// The token that owns `selection` for `seat`, if this process does.
    ///
    /// A selection is per seat; a source this process stores on another seat
    /// says nothing about the focused seat's selection.
    fn token_for_seat(&self, seat: &ObjectId) -> Option<SelectionToken> {
        self.pending
            .iter()
            .rev()
            .find(|candidate| &candidate.entry.seat == seat)
            .map(|candidate| candidate.entry.token)
            .or_else(|| {
                self.undecided.get(seat).and_then(UndecidedSources::newest).map(|entry| entry.token)
            })
            .or_else(|| {
                self.current.iter().rev().find(|entry| &entry.seat == seat).map(|entry| entry.token)
            })
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.current.is_empty() && self.undecided.is_empty() && self.pending.is_empty()
    }

    /// The seat of the newest source, for a disown issued without focus.
    fn newest_seat(&self) -> Option<ObjectId> {
        self.current
            .last()
            .map(|entry| entry.seat.clone())
            .or_else(|| {
                self.undecided
                    .iter()
                    .filter_map(|(seat, sources)| {
                        sources.newest().map(|entry| (entry.token.0, seat))
                    })
                    .max_by_key(|(token, _)| *token)
                    .map(|(_, seat)| seat.clone())
            })
            .or_else(|| self.pending.last().map(|candidate| candidate.entry.seat.clone()))
    }

    fn has_source_on(&self, seat: &ObjectId) -> bool {
        self.current.iter().any(|entry| &entry.seat == seat)
            || self.undecided.contains_key(seat)
            || self.pending.iter().any(|candidate| &candidate.entry.seat == seat)
    }

    fn has_undecided_on(&self, seat: &ObjectId) -> bool {
        self.undecided.contains_key(seat)
    }

    /// The payload owned by the source `matches` names, if this slot still
    /// holds that source.
    fn data_mut(&mut self, matches: impl Fn(&S) -> bool) -> Option<&mut dyn DataTransferSend> {
        if let Some(candidate) =
            self.pending.iter_mut().find(|candidate| matches(&candidate.entry.source))
        {
            return Some(candidate.entry.payload.as_mut());
        }
        if let Some((_, sources)) =
            self.undecided.iter_mut().find(|(_, sources)| sources.any_source(&matches))
        {
            if let Some(payload) = sources.payload_mut(&matches) {
                return Some(payload);
            }
        }
        if let Some(entry) = self.current.iter_mut().find(|entry| matches(&entry.source)) {
            return Some(entry.payload.as_mut());
        }
        None
    }

    fn record_rejected_sources(
        &mut self,
        removed: impl IntoIterator<Item = SelectionToken>,
        surviving: Option<SelectionToken>,
    ) {
        for token in removed {
            self.events.push(SlotEvent::Rejected { token, surviving });
        }
    }

    fn current_token_on_seat(&self, seat: &ObjectId) -> Option<SelectionToken> {
        self.current.iter().rev().find(|entry| &entry.seat == seat).map(|entry| entry.token)
    }

    fn cancel(&mut self, matches: impl Fn(&S) -> bool) -> bool {
        let pending_before = self.pending.len();
        let mut removed_sources: Vec<(ObjectId, SelectionToken)> = Vec::new();
        self.pending.retain(|candidate| {
            if matches(&candidate.entry.source) {
                removed_sources.push((candidate.entry.seat.clone(), candidate.entry.token));
                false
            } else {
                true
            }
        });

        let mut removed_undecided = false;
        self.undecided.retain(|seat, sources| {
            let (removed, empty, tokens) = sources.cancel(&matches);
            removed_undecided |= removed;
            removed_sources.extend(tokens.into_iter().map(|token| (seat.clone(), token)));
            !empty
        });

        let current_before = self.current.len();
        let mut lost_tokens = Vec::new();
        self.current.retain(|entry| {
            if matches(&entry.source) {
                lost_tokens.push(entry.token);
                false
            } else {
                true
            }
        });
        for token in lost_tokens {
            self.events.push(SlotEvent::Lost(token));
        }
        for (seat, token) in removed_sources {
            let surviving = self.current_token_on_seat(&seat);
            self.events.push(SlotEvent::Rejected { token, surviving });
        }
        pending_before != self.pending.len()
            || removed_undecided
            || current_before != self.current.len()
    }

    /// Drop every source owned on `seat`, after that seat disappeared or a
    /// disown targeted it.
    fn clear_seat(&mut self, seat: &ObjectId) {
        let mut removed_tokens = Vec::new();
        self.pending.retain(|candidate| {
            if &candidate.entry.seat == seat {
                removed_tokens.push(candidate.entry.token);
                false
            } else {
                true
            }
        });
        self.record_rejected_sources(removed_tokens, None);
        if let Some(sources) = self.undecided.remove(seat) {
            self.record_rejected_sources(sources.tokens(), None);
        }
        let mut lost_tokens = Vec::new();
        self.current.retain(|entry| {
            if &entry.seat == seat {
                lost_tokens.push(entry.token);
                false
            } else {
                true
            }
        });
        for token in lost_tokens {
            self.events.push(SlotEvent::Lost(token));
        }
    }

    fn take_events(&mut self) -> Vec<SlotEvent> {
        mem::take(&mut self.events)
    }

    fn candidate_seat(&self, token: SelectionToken) -> Option<ObjectId> {
        self.pending
            .iter()
            .find(|candidate| candidate.entry.token == token)
            .map(|candidate| candidate.entry.seat.clone())
    }

    fn push_undecided(
        &mut self,
        seat: ObjectId,
        entry: SourceEntry<S>,
        echo_behavior: crate::seat::SeatEchoBehavior,
    ) {
        match echo_behavior {
            crate::seat::SeatEchoBehavior::Echoes => {
                // If this seat still had an `Unknown` queue (e.g. the seat
                // latched to `Echoes` via the sibling selection), settle that
                // queue explicitly under the focus-return rule before storing
                // the single focus-lost `Echoes` entry (N-a).
                if matches!(self.undecided.get(&seat), Some(UndecidedSources::Unknown(_))) {
                    self.drain_undecided_on(&seat);
                }
                let entry_token = entry.token;
                if let Some(previous) = self.undecided.insert(seat, UndecidedSources::Echoes(entry))
                {
                    for previous in previous.into_vec() {
                        self.events.push(SlotEvent::Rejected {
                            token: previous.token,
                            surviving: Some(entry_token),
                        });
                    }
                }
            },
            crate::seat::SeatEchoBehavior::Unknown => {
                let updated = match self.undecided.remove(&seat) {
                    Some(existing) => existing.push_unknown(entry, &mut self.events),
                    None => UndecidedSources::new_unknown(entry),
                };
                self.undecided.insert(seat, updated);
            },
        }
    }

    fn take_undecided_on(&mut self, seat: &ObjectId) -> Option<UndecidedSources<S>> {
        self.undecided.remove(seat)
    }

    fn drain_undecided_on(&mut self, seat: &ObjectId) {
        let Some(sources) = self.take_undecided_on(seat) else { return };
        let current_live = self.current.iter().any(|entry| &entry.seat == seat);
        for entry in sources.into_vec() {
            if current_live {
                self.adopt_entry(entry);
            } else {
                self.events.push(SlotEvent::Rejected { token: entry.token, surviving: None });
                drop(entry);
            }
        }
    }

    /// Decide one candidate when its `wl_display.sync` completes.
    ///
    /// A compositor that echoes accepted selections (`SeatEchoBehavior::Echoes`)
    /// echoes our marker to the keyboard-focused client before the sync's done,
    /// so a candidate still pending at done while its seat's focus epoch is
    /// unchanged was silently ignored: adopt onto a live own source or destroy
    /// it. When focus changed before the sync, or when this seat has never been
    /// observed echoing a marker (`SeatEchoBehavior::Unknown`), silence is
    /// ambiguous so the candidate moves into [`UndecidedSources`] (optimistic
    /// GNU model) until an echo, `cancelled`, a foreign offer, or a focus-return
    /// sync decides it.
    fn settle(
        &mut self,
        token: SelectionToken,
        focus_epoch: u64,
        echo_behavior: crate::seat::SeatEchoBehavior,
    ) {
        let Some(index) = self.pending.iter().position(|candidate| candidate.entry.token == token)
        else {
            return;
        };
        let candidate = self.pending.remove(index);
        let seat = candidate.entry.seat.clone();
        let current_live = self.current.iter().any(|entry| entry.seat == seat);
        if current_live {
            // The compositor kept an earlier source of ours, so this store was
            // not accepted: hand its token to the live channel, which now
            // serves the rejected candidate's payload when the target set
            // matches (R4-2), or keep the earlier payload and drop it.
            self.adopt_entry(candidate.entry);
            return;
        }
        match echo_behavior {
            crate::seat::SeatEchoBehavior::Echoes if candidate.focus_epoch == focus_epoch => {
                // No live source, the seat never lost focus, and this seat's
                // compositor is known to echo markers on acceptance: silence
                // proves the store was silently ignored. Destroy it (R4-1).
                self.events
                    .push(SlotEvent::Rejected { token: candidate.entry.token, surviving: None });
                drop(candidate);
            },
            crate::seat::SeatEchoBehavior::Echoes | crate::seat::SeatEchoBehavior::Unknown => {
                // Focus changed before the sync, or this seat has not yet been
                // seen echoing our markers (R6-2, R7-1). Per-state retention is
                // encoded by `UndecidedSources`.
                self.push_undecided(seat, candidate.entry, echo_behavior);
            },
        }
    }

    /// Settle undecided candidates on `seat` after focus returns and a
    /// `wl_display.sync` completes with no echo for them (R6-1).
    ///
    /// Only applies once the seat is known to echo markers
    /// (`SeatEchoBehavior::Echoes`). Any undecided source on `seat` that
    /// survived the focus-return offer without its marker matching was not the
    /// compositor's selection: adopt onto a live own source on `seat`, or
    /// destroy it (clearing `value` if no sources remain).
    fn settle_undecided_on_seat(
        &mut self,
        seat: &ObjectId,
        echo_behavior: crate::seat::SeatEchoBehavior,
    ) {
        match echo_behavior {
            crate::seat::SeatEchoBehavior::Unknown => {},
            crate::seat::SeatEchoBehavior::Echoes => self.drain_undecided_on(seat),
        }
    }

    /// A store the compositor rejected while one of our sources is live on the
    /// same seat: the live source keeps its identity and now reports the
    /// rejected entry's token, so own reads see the newest value (GNU keeps the
    /// newest value locally, `pgtkselect.c:176-200`). The value itself was
    /// already replaced when the candidate was stored; only the rejected
    /// entry's proxy is destroyed here.
    fn mime_sets_equal(left: &[String], right: &[String]) -> bool {
        if left.len() != right.len() {
            return false;
        }
        let mut left: Vec<&str> = left.iter().map(String::as_str).collect();
        let mut right: Vec<&str> = right.iter().map(String::as_str).collect();
        left.sort_unstable();
        right.sort_unstable();
        left == right
    }

    fn adopt_entry(&mut self, rejected: SourceEntry<S>) {
        let token = rejected.token;
        let same_seat_current =
            self.current.iter().find(|entry| entry.seat == rejected.seat).map(|entry| entry.token);
        match same_seat_current {
            Some(replaced_token) => {
                let Some(current) =
                    self.current.iter_mut().find(|entry| entry.seat == rejected.seat)
                else {
                    return;
                };
                if !Self::mime_sets_equal(&current.mime_types, &rejected.mime_types) {
                    self.events
                        .push(SlotEvent::Rejected { token, surviving: Some(replaced_token) });
                    return;
                }
                let SourceEntry { mime_types, payload, .. } = rejected;
                current.token = token;
                current.mime_types = mime_types;
                current.payload = payload;
                self.events.push(SlotEvent::Lost(replaced_token));
                self.events.push(SlotEvent::Accepted(token));
            },
            None => {
                self.events.push(SlotEvent::Rejected { token, surviving: None });
            },
        }
    }

    /// Promote the source whose marker the compositor echoed for `seat`,
    /// returning `true` when one of our markers matched (so the caller can
    /// latch [`crate::seat::SeatEchoBehavior::Echoes`] on `seat`).
    ///
    /// - A match in `pending` promotes that candidate, supersedes older `pending` entries and all
    ///   `undecided` entries on `seat`, and leaves other seats untouched (R4-5).
    /// - A match in `undecided` promotes that source, drops older undecided entries on `seat`, and
    ///   adopts any newer undecided entries on `seat` onto the promoted source (their syncs already
    ///   completed while this source is the compositor's live selection).
    /// - A non-matching `Some(mimes)` is a foreign offer queued after every `undecided` source's
    ///   sync completed, so it settles `undecided` on `seat` while leaving `current` (settled only
    ///   by `cancelled`) and in-flight `pending` untouched.
    /// - `None` (cleared or unfocused offer) settles nothing on its own.
    fn reconcile(&mut self, seat: &ObjectId, mimes: Option<&[String]>) -> bool {
        let Some(mimes) = mimes else { return false };
        if let Some(index) = self.pending.iter().rposition(|candidate| {
            &candidate.entry.seat == seat
                && mimes.iter().any(|mime| mime == &candidate.entry.marker)
        }) {
            let candidate = self.pending.remove(index);
            let accepted = candidate.entry.token;
            // Entries before `index` in `pending` and every `undecided` source
            // on `seat` were stored before the accepted one: the compositor
            // services one selection per seat, so they are superseded here.
            let mut dropped_tokens = Vec::new();
            self.pending = self
                .pending
                .drain(..)
                .enumerate()
                .filter_map(|(position, entry)| {
                    if &entry.entry.seat == seat && position < index {
                        dropped_tokens.push(entry.entry.token);
                        None
                    } else {
                        Some(entry)
                    }
                })
                .collect();
            self.record_rejected_sources(dropped_tokens, Some(accepted));
            if let Some(sources) = self.take_undecided_on(seat) {
                self.record_rejected_sources(sources.tokens(), Some(accepted));
            }
            let replaced: Vec<_> = self
                .current
                .iter()
                .filter(|entry| &entry.seat == seat)
                .map(|entry| entry.token)
                .collect();
            self.current.retain(|entry| &entry.seat != seat);
            for token in replaced {
                self.events.push(SlotEvent::Lost(token));
            }
            self.current.push(candidate.entry);
            self.events.push(SlotEvent::Accepted(accepted));
            return true;
        }
        if let Some(matched) =
            self.undecided.get(seat).and_then(|sources| sources.matches_marker(mimes))
        {
            let sources = self.take_undecided_on(seat).expect("seat just matched");
            let mut entries = sources.into_vec();
            let newer = entries.split_off(matched + 1);
            let promoted = entries.pop().expect("matched index in bounds");
            let accepted = promoted.token;
            self.record_rejected_sources(
                entries.into_iter().map(|entry| entry.token),
                Some(accepted),
            );
            let replaced: Vec<_> = self
                .current
                .iter()
                .filter(|entry| &entry.seat == seat)
                .map(|entry| entry.token)
                .collect();
            self.current.retain(|entry| &entry.seat != seat);
            for token in replaced {
                self.events.push(SlotEvent::Lost(token));
            }
            self.current.push(promoted);
            self.events.push(SlotEvent::Accepted(accepted));
            for rejected in newer {
                // Each newer rejected entry either transfers its payload to
                // the live source when MIME sets match (recording acceptance)
                // or drops its payload (recording rejection).
                self.adopt_entry(rejected);
            }
            return true;
        }
        if self
            .current
            .iter()
            .any(|entry| &entry.seat == seat && mimes.iter().any(|mime| mime == &entry.marker))
        {
            self.drain_undecided_on(seat);
            return true;
        }
        // Foreign offer: every undecided source on this seat already finished
        // its sync before this offer arrived, so none is the live selection.
        self.drain_undecided_on(seat);
        false
    }
}

/// Reconcile `selection`'s slot against an echoed offer on `seat` and latch
/// `SeatEchoBehavior::Echoes` on a marker match without eagerly draining the
/// sibling selection's `Unknown` queue (R9-1).
///
/// On keyboard focus return, the compositor sends CLIPBOARD and PRIMARY offers
/// back to back; draining the sibling slot on the first offer's latch would
/// destroy the sibling's live source before its own echo is dispatched. Any
/// un-echoed sibling queue is settled in order by the focus-enter sync or by
/// `push_undecided`.
fn reconcile_selection_slots<C, P>(
    clipboard: &mut SelectionSlot<C>,
    primary: &mut SelectionSlot<P>,
    selection: Selection,
    seat: &ObjectId,
    mimes: Option<&[String]>,
    echo_behavior: &mut crate::seat::SeatEchoBehavior,
) -> bool {
    let matched = match selection {
        Selection::Clipboard => clipboard.reconcile(seat, mimes),
        Selection::Primary => primary.reconcile(seat, mimes),
    };
    if matched {
        *echo_behavior = crate::seat::SeatEchoBehavior::Echoes;
    }
    matched
}

/// Clear the sources of one seat, returning the seat that was cleared.
///
/// A disown targets the focused seat, or the seat of the newest source when it
/// arrives unfocused. `None` means this slot has no source on that seat.
fn clear_slot_seat<S>(slot: &mut SelectionSlot<S>, focused: Option<ObjectId>) -> Option<ObjectId> {
    let seat = focused.or_else(|| slot.newest_seat())?;
    if !slot.has_source_on(&seat) {
        return None;
    }
    slot.clear_seat(&seat);
    Some(seat)
}

fn marker_mime(token: SelectionToken) -> String {
    format!("application/x-neomacs-selection-owner-{:016x}-{}", marker_nonce(), token.0)
}

/// A per-process random nonce for marker MIMEs.
///
/// A pid is not unique across pid namespaces, so two sandboxed instances
/// could otherwise mint the same marker. `RandomState` seeds from the OS.
fn marker_nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    use std::sync::OnceLock;

    static NONCE: OnceLock<u64> = OnceLock::new();
    *NONCE.get_or_init(|| RandomState::new().build_hasher().finish())
}

/// User data for the `wl_display.sync` queued after one selection store.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SelectionSyncData {
    selection: Selection,
    token: SelectionToken,
}

impl Dispatch<WlCallback, SelectionSyncData> for WinitState {
    fn event(
        state: &mut WinitState,
        _: &WlCallback,
        event: <WlCallback as Proxy>::Event,
        data: &SelectionSyncData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.settle_selection(data.selection, data.token);
        }
    }
}

/// User data for the `wl_display.sync` queued when keyboard focus returns to a
/// seat holding undecided selection candidates (R6-1).
#[derive(Debug, Clone)]
pub(crate) struct FocusEnterSyncData {
    seat: ObjectId,
    focus_epoch: u64,
}

impl FocusEnterSyncData {
    pub(crate) fn new(seat: ObjectId, focus_epoch: u64) -> Self {
        Self { seat, focus_epoch }
    }
}

impl Dispatch<WlCallback, FocusEnterSyncData> for WinitState {
    fn event(
        state: &mut WinitState,
        _: &WlCallback,
        event: <WlCallback as Proxy>::Event,
        data: &FocusEnterSyncData,
        _: &Connection,
        _: &QueueHandle<WinitState>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.settle_undecided_on_focus_return(&data.seat, data.focus_epoch);
        }
    }
}

#[derive(Debug, Default)]
pub struct DataTransferState {
    drags: HashMap<ObjectId, DragSession>,
    clipboards: HashMap<ObjectId, ClipboardSession>,
    primary_selections: HashMap<ObjectId, ClipboardSession>,
    send_drag: Option<DragSource>,
    clipboard_selection: SelectionSlot<CopyPasteSource>,
    primary_selection: SelectionSlot<SctkPrimarySelectionSource>,
    clipboard_serial: u32,
    next_selection_token: u64,
}

impl DataTransferState {
    fn session_mut(&mut self, id: DataTransferId) -> Option<Session<'_>> {
        if let Some(session) = self.drags.values_mut().find(|drag| drag.data.transfer_id() == id) {
            return Some(Session::Drag(session));
        }

        self.clipboards
            .values_mut()
            .chain(self.primary_selections.values_mut())
            .find(|clipboard| clipboard.data.transfer_id() == id)
            .map(Session::Clipboard)
    }

    fn fetch_completed(&mut self, id: DataTransferId, serial: AsyncRequestSerial) {
        if let Some(session) = self.session_mut(id) {
            session.fetch_completed(serial);
        }
    }

    /// Forget everything a removed seat owned.
    ///
    /// Incoming transfer sessions are keyed by that seat's data devices, and
    /// outgoing sources stored on it can never be confirmed or cancelled
    /// again, so all of it goes with the seat.
    pub(crate) fn remove_seat(
        &mut self,
        seat: &ObjectId,
        data_device_id: Option<ObjectId>,
        primary_device_id: Option<ObjectId>,
    ) {
        if let Some(device_id) = data_device_id {
            self.clipboards.remove(&device_id);
            self.drags.remove(&device_id);
        }
        if let Some(device_id) = primary_device_id {
            self.primary_selections.remove(&device_id);
        }
        self.clipboard_selection.clear_seat(seat);
        self.primary_selection.clear_seat(seat);
    }

    fn send_data_mut(&mut self, source: &WlDataSource) -> Option<&mut dyn DataTransferSend> {
        if let Some(drag) =
            self.send_drag.as_mut().filter(|drag| drag.data_source.inner() == source)
        {
            return Some(drag.data.as_mut());
        }

        self.clipboard_selection.data_mut(|candidate| candidate.inner() == source)
    }
}

impl WinitState {
    pub(crate) fn fetch_data_transfer(
        &mut self,
        id: DataTransferId,
        type_: &dyn TransferType,
    ) -> Result<AsyncRequestSerial, FetchError> {
        let Some(session) = self.data_transfer_state.session_mut(id) else {
            return Err(FetchError::UnknownTransfer(id));
        };

        let Some(mime_type) = session.data().find_type_dyn(type_).cloned() else {
            return Err(FetchError::TransferType);
        };

        let window_id = match &session {
            Session::Drag(session) => session.window_id,
            Session::Clipboard(session) => {
                let seat = &session.seat;
                let windows = self.windows.borrow();

                windows
                    .iter()
                    .find_map(|(window_id, window)| {
                        let window = window.lock().unwrap();
                        window.focused_seats().any(|id| id == seat).then_some(*window_id)
                    })
                    .or_else(|| self.seats.get(seat)?.pointer_data()?.data().focused_window())
                    .or_else(|| windows.keys().next().copied())
                    .ok_or_else(|| os_error!("unable to determine focused window"))?
            },
        };

        let mime_type_str = mime_type.to_string();

        let (readfd, writefd) =
            pipe::pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(|e| os_error!(e))?;

        let async_request_serial = AsyncRequestSerial::get();

        let mut fetch = DataFetch::new(id, async_request_serial, mime_type, window_id);

        self.loop_handle
            .insert_source(ReadPipe::from(readfd), move |_, file, state| {
                // SAFETY: We do not overwrite the referent of `file`
                let file = unsafe { file.get_mut() };

                fetch.read(file, state)
            })
            .map_err(|err| os_error!(io::Error::other(err.to_string())))?;

        session.start_fetch(mime_type_str, writefd, async_request_serial);

        Ok(async_request_serial)
    }

    pub(crate) fn data_transfer(
        &mut self,
        id: DataTransferId,
    ) -> Result<Box<dyn DataTransfer>, UnknownTransfer> {
        match self.data_transfer_state.session_mut(id) {
            Some(session) => Ok(Box::new(session.data().clone())),
            None => Err(UnknownTransfer(id)),
        }
    }

    pub(crate) fn set_valid_dnd_actions(
        &mut self,
        id: DataTransferId,
        actions: &[DndAction],
    ) -> Result<(), UnknownTransfer> {
        let Some(Session::Drag(session)) = self.data_transfer_state.session_mut(id) else {
            return Err(UnknownTransfer(id));
        };

        session.set_actions(actions);

        Ok(())
    }
}

fn encode_uri_list<I>(uri_list: I) -> Vec<u8>
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    let mut out = Vec::new();

    for uri in uri_list {
        out.extend_from_slice(OsStr::new(&uri).as_encoded_bytes());
        out.extend_from_slice(b"\r\n");
    }

    out
}

impl WinitState {
    /// Serve one `send` request without ever blocking the display thread.
    ///
    /// The pipe is non-blocking and the transfer is dropped when no byte moves
    /// for `SEND_IDLE_TIMEOUT` or the whole transfer exceeds
    /// `SEND_TOTAL_TIMEOUT`. `SendData::SharedBytes` lets a source serve the
    /// same allocation to several requestors without cloning it.
    fn write_send_data(&self, mime: MimeType, send_data: SendData, fd: WritePipe) {
        let mut encoder: Box<dyn BufRead> = match send_data {
            SendData::Uris(strings) => Box::new(Cursor::new(encode_uri_list(strings))),
            SendData::String(str) => match mime.parse_charset() {
                Ok(Charset::Utf8) => Box::new(Cursor::new(str.into_bytes())),
                Err(e) => {
                    tracing::error!("{e}");
                    return;
                },
            },
            SendData::Bytes(binary) => Box::new(Cursor::new(binary)),
            SendData::SharedBytes(binary) => Box::new(Cursor::new(binary)),
            _ => return,
        };

        if let Err(error) = rustix::fs::fcntl_getfl(fd.as_fd())
            .and_then(|flags| fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK))
        {
            tracing::warn!(%error, "cannot make the selection pipe non-blocking");
            return;
        }

        let started = Instant::now();
        let last_progress = Arc::new(Mutex::new(started));
        let finished = Arc::new(AtomicBool::new(false));
        let writer_progress = Arc::clone(&last_progress);
        let writer_finished = Arc::clone(&finished);
        let Ok(writer_token) = self.loop_handle.insert_source(fd, move |_, file, _| {
            if started.elapsed() >= SEND_TOTAL_TIMEOUT {
                writer_finished.store(true, Ordering::Relaxed);
                return PostAction::Remove;
            }

            // SAFETY: We only mutate `file` in-place and do not replace and drop it.
            let file = unsafe { file.get_mut() };
            loop {
                let Ok(encoded_bytes) = encoder.fill_buf() else {
                    writer_finished.store(true, Ordering::Relaxed);
                    return PostAction::Remove;
                };
                if encoded_bytes.is_empty() {
                    writer_finished.store(true, Ordering::Relaxed);
                    return PostAction::Remove;
                }

                match file.write(encoded_bytes) {
                    Ok(0) => {
                        writer_finished.store(true, Ordering::Relaxed);
                        return PostAction::Remove;
                    },
                    Ok(consumed) => {
                        encoder.consume(consumed);
                        if let Ok(mut progress) = writer_progress.lock() {
                            *progress = Instant::now();
                        }
                        writer_finished.store(false, Ordering::Relaxed);
                    },
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        return PostAction::Continue;
                    },
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => {
                        writer_finished.store(true, Ordering::Relaxed);
                        return PostAction::Remove;
                    },
                }
            }
        }) else {
            return;
        };

        // A reader that stops draining the pipe produces no further readiness
        // events, so a deadline check inside the writer callback can never
        // run. The hard timer bounds the whole transfer; the watchdog enforces
        // the idle deadline even without writability, and both make removal of
        // an already-finished writer a no-op.
        let hard_handle = self.loop_handle.clone();
        let hard_finished = Arc::clone(&finished);
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(SEND_TOTAL_TIMEOUT),
            move |_, _, _| {
                hard_handle.remove(writer_token);
                hard_finished.store(true, Ordering::Relaxed);
                TimeoutAction::Drop
            },
        );

        let idle_handle = self.loop_handle.clone();
        let idle_progress = Arc::clone(&last_progress);
        let idle_finished = Arc::clone(&finished);
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(SEND_IDLE_CHECK_INTERVAL),
            move |_, _, _| {
                if idle_finished.load(Ordering::Relaxed) {
                    return TimeoutAction::Drop;
                }
                let idle = idle_progress
                    .lock()
                    .map(|progress| progress.elapsed() >= SEND_IDLE_TIMEOUT)
                    .unwrap_or(false);
                if idle {
                    idle_handle.remove(writer_token);
                    idle_finished.store(true, Ordering::Relaxed);
                    return TimeoutAction::Drop;
                }
                TimeoutAction::ToDuration(SEND_IDLE_CHECK_INTERVAL)
            },
        );
    }
}

impl DataSourceHandler for WinitState {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
        // This method isn't a necessary part of the protocol, it's a holdover from the first
        // version of DnD in Wayland and now just serves as a hint.
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        fd: WritePipe,
    ) {
        let Some(data) = self.data_transfer_state.send_data_mut(source) else {
            // TODO: Is there a way to explicitly express that the data was not sent?
            return;
        };

        let mime = MimeType::parse(mime);

        let Some(send_data) = data.data_for_type(&mime) else {
            return;
        };

        self.write_send_data(mime, send_data, fd);
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        if self
            .data_transfer_state
            .clipboard_selection
            .cancel(|candidate| candidate.inner() == source)
        {
            return;
        }

        let Some(current_drag) =
            self.data_transfer_state.send_drag.take_if(|drag| drag.data_source.inner() == source)
        else {
            return;
        };

        let window_id = current_drag.window_id;
        let id = current_drag.data_transfer_id;

        self.events_sink.push_window_event(WindowEvent::OutgoingDragCanceled { id }, window_id);
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {
        let Some(current_drag) = self.data_transfer_state.send_drag() else {
            return;
        };

        let window_id = current_drag.window_id;
        let id = current_drag.data_transfer_id;
        let selected_action = current_drag.selected_action;

        self.events_sink.push_window_event(
            WindowEvent::OutgoingDragDropped {
                id,
                action: dnd_action_wl_to_winit(selected_action),
            },
            window_id,
        );
    }

    fn dnd_finished(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wayland_client::protocol::wl_data_source::WlDataSource,
    ) {
        self.data_transfer_state.clear_send_drag();
    }

    fn action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        action: WlDndAction,
    ) {
        self.data_transfer_state.set_target_drag_action(action);
    }
}

#[derive(Debug)]
enum SelectionOffer {
    Clipboard(ClipboardOffer),
    Primary(PrimarySelectionOffer),
}

impl SelectionOffer {
    fn receive_to_fd(&self, mime_type: String, writefd: OwnedFd) {
        match self {
            Self::Clipboard(offer) => receive_to_fd(offer.inner(), mime_type, writefd),
            Self::Primary(offer) => offer.receive_to_fd(mime_type, writefd),
        }
    }
}

#[derive(Debug)]
struct ClipboardSession {
    offer: SelectionOffer,
    data: DataOffer,
    seat: ObjectId,
    fetches: HashSet<AsyncRequestSerial>,
}

impl ClipboardSession {
    fn start_fetch(&mut self, mime_type: String, writefd: OwnedFd, serial: AsyncRequestSerial) {
        self.offer.receive_to_fd(mime_type, writefd);
        self.fetches.insert(serial);
    }
}

impl DataTransferState {
    fn clipboard_id(&self) -> Option<DataTransferId> {
        self.clipboards.values().next().map(|clipboard| clipboard.data.transfer_id())
    }

    fn primary_selection_id(&self) -> Option<DataTransferId> {
        self.primary_selections.values().next().map(|primary| primary.data.transfer_id())
    }
}

fn selection_transfer_error(error: SelectionError) -> TransferError {
    match error {
        SelectionError::NotSupported => {
            TransferError::NotSupported(NotSupportedError::new("selection is not supported"))
        },
        SelectionError::NoFocus => TransferError::NotSupported(NotSupportedError::new(
            "no focused seat has an input serial",
        )),
        SelectionError::Io(error) => TransferError::Os(os_error!(error)),
    }
}

impl WinitState {
    /// The seat with the most recent keyboard focus whose window still
    /// exists. One decision is shared by snapshots, stores and disowns.
    pub(crate) fn focused_seat_entry(&self) -> Option<(ObjectId, &crate::seat::WinitSeatState)> {
        let windows = self.windows.borrow();
        self.seats
            .iter()
            .filter_map(|(seat_id, seat)| {
                let (window_id, order) = seat.keyboard_focus()?;
                windows.contains_key(&window_id).then_some((order, seat_id, seat))
            })
            .max_by_key(|(order, ..)| *order)
            .map(|(_, seat_id, seat)| (seat_id.clone(), seat))
    }

    fn allocate_selection_token(&mut self) -> SelectionToken {
        let token = self.data_transfer_state.next_selection_token.wrapping_add(1).max(1);
        self.data_transfer_state.next_selection_token = token;
        SelectionToken(token)
    }

    /// Reconcile the outgoing source slot with the selection the compositor
    /// echoed for `seat`. Only that seat's candidates are considered.
    fn reconcile_selection(
        &mut self,
        selection: Selection,
        seat: &ObjectId,
        mimes: Option<&[String]>,
    ) {
        let mut echo_behavior = self
            .seats
            .get(seat)
            .map(|seat_state| seat_state.echo_behavior())
            .unwrap_or(crate::seat::SeatEchoBehavior::Unknown);
        let matched = reconcile_selection_slots(
            &mut self.data_transfer_state.clipboard_selection,
            &mut self.data_transfer_state.primary_selection,
            selection,
            seat,
            mimes,
            &mut echo_behavior,
        );
        if matched && let Some(seat_state) = self.seats.get(seat) {
            seat_state.mark_echoes();
        }
    }

    /// Ownership is a property of this process's outgoing source on the
    /// focused seat, never of an incoming offer. An unresolved candidate is
    /// reported as owned until its sync settles it.
    /// Drain settlement events from both outgoing selection slots.
    pub(crate) fn take_selection_events(&mut self) -> Vec<SelectionEvent> {
        let clipboard = self.data_transfer_state.clipboard_selection.take_events();
        let primary = self.data_transfer_state.primary_selection.take_events();
        let translate = |selection: Selection, event: SlotEvent| match event {
            SlotEvent::Accepted(token) => SelectionEvent::Accepted { selection, token },
            SlotEvent::Rejected { token, surviving } => {
                SelectionEvent::Rejected { selection, token, surviving }
            },
            SlotEvent::Lost(token) => SelectionEvent::Lost { selection, token },
        };
        clipboard
            .into_iter()
            .map(|event| translate(Selection::Clipboard, event))
            .chain(primary.into_iter().map(|event| translate(Selection::Primary, event)))
            .collect()
    }

    pub(crate) fn selection_ownership(&self, selection: Selection) -> SelectionOwnership {
        let Some((seat_id, seat)) = self.focused_seat_entry() else {
            return SelectionOwnership::Unobservable;
        };
        let token = match selection {
            Selection::Clipboard => {
                self.data_transfer_state.clipboard_selection.token_for_seat(&seat_id)
            },
            Selection::Primary => {
                self.data_transfer_state.primary_selection.token_for_seat(&seat_id)
            },
        };
        if let Some(token) = token {
            return SelectionOwnership::Owned(token);
        }

        let has_offer = match selection {
            Selection::Clipboard => seat
                .data_device()
                .and_then(|device| device.inner().data::<DataDeviceData>())
                .and_then(|data| data.selection_offer())
                .is_some(),
            Selection::Primary => seat
                .primary_selection_device()
                .and_then(|device| device.inner().data::<PrimarySelectionDeviceData>())
                .and_then(|data| data.selection_offer())
                .is_some(),
        };
        if has_offer { SelectionOwnership::Foreign } else { SelectionOwnership::None }
    }

    /// Store `send_data` as `selection` and return the candidate's token.
    ///
    /// The store is followed by a `wl_display.sync`. When that callback fires,
    /// requests are processed in order, so the compositor has either echoed
    /// the candidate's marker or silently ignored the store; the slot then
    /// keeps the accepted `current` source or destroys the rejected candidate.
    pub(crate) fn set_selection(
        &mut self,
        connection: &Connection,
        selection: Selection,
        queue_handle: &QueueHandle<Self>,
        send_data: Box<dyn DataTransferSend>,
    ) -> Result<SelectionToken, SelectionError> {
        let (seat_id, serial, focus_epoch) = self
            .focused_seat_entry()
            .and_then(|(seat_id, seat)| {
                seat.latest_selection_serial().map(|serial| (seat_id, serial, seat.focus_epoch()))
            })
            .ok_or(SelectionError::NoFocus)?;

        let token = self.allocate_selection_token();
        let marker = marker_mime(token);
        let mut mime_types: Vec<MimeType> =
            send_data.available_types().into_iter().flat_map(MimeType::from_dyn).collect();
        // The text types without the marker: a rejected store is only adopted
        // onto a live source that advertised the same types, so the
        // compositor's accepted channel keeps describing what it serves.
        let text_types: Vec<String> =
            mime_types.iter().map(|mime_type| format!("{mime_type:?}")).collect();
        mime_types.push(MimeType::parse(marker.clone()));

        let sync_data = SelectionSyncData { selection, token };
        match selection {
            Selection::Clipboard => {
                let manager =
                    self.data_device_manager_state.as_ref().ok_or(SelectionError::NotSupported)?;
                let seat = self.seats.get(&seat_id).ok_or(SelectionError::NoFocus)?;
                let device = seat.data_device().ok_or(SelectionError::NotSupported)?;
                let source = manager.create_copy_paste_source(queue_handle, mime_types);
                source.set_selection(device, serial);
                let sync = connection.display().sync(queue_handle, sync_data);
                let slot = &mut self.data_transfer_state.clipboard_selection;
                slot.pending.push(Candidate {
                    entry: SourceEntry {
                        token,
                        serial,
                        marker,
                        seat: seat_id,
                        source,
                        mime_types: text_types,
                        payload: send_data,
                    },
                    _sync: sync,
                    focus_epoch,
                });
            },
            Selection::Primary => {
                let manager = self
                    .primary_selection_manager_state
                    .as_ref()
                    .ok_or(SelectionError::NotSupported)?;
                let seat = self.seats.get(&seat_id).ok_or(SelectionError::NoFocus)?;
                let device = seat.primary_selection_device().ok_or(SelectionError::NotSupported)?;
                let source = manager.create_selection_source(queue_handle, mime_types);
                source.set_selection(device, serial);
                let sync = connection.display().sync(queue_handle, sync_data);
                let slot = &mut self.data_transfer_state.primary_selection;
                slot.pending.push(Candidate {
                    entry: SourceEntry {
                        token,
                        serial,
                        marker,
                        seat: seat_id,
                        source,
                        mime_types: text_types,
                        payload: send_data,
                    },
                    _sync: sync,
                    focus_epoch,
                });
            },
        }

        Ok(token)
    }

    /// Decide a candidate when its sync callback completes.
    ///
    /// A candidate is only decided relative to its seat's keyboard-focus
    /// continuity: the compositor echoes an accepted store to the focused
    /// client before the sync's done, so silence with an unchanged focus epoch
    /// is a rejection.
    fn settle_selection(&mut self, selection: Selection, token: SelectionToken) {
        let seat = match selection {
            Selection::Clipboard => {
                self.data_transfer_state.clipboard_selection.candidate_seat(token)
            },
            Selection::Primary => self.data_transfer_state.primary_selection.candidate_seat(token),
        };
        let Some(seat) = seat else { return };
        let (focus_epoch, echo_behavior) = self
            .seats
            .get(&seat)
            .map(|seat| (seat.focus_epoch(), seat.echo_behavior()))
            .unwrap_or((0, crate::seat::SeatEchoBehavior::Unknown));
        match selection {
            Selection::Clipboard => self.data_transfer_state.clipboard_selection.settle(
                token,
                focus_epoch,
                echo_behavior,
            ),
            Selection::Primary => {
                self.data_transfer_state.primary_selection.settle(token, focus_epoch, echo_behavior)
            },
        }
    }

    /// Settle any undecided selection candidates on `seat` after keyboard focus
    /// returns and a `wl_display.sync` finishes with the same focus epoch (R6-1).
    fn settle_undecided_on_focus_return(&mut self, seat: &ObjectId, expected_epoch: u64) {
        let Some(seat_state) = self.seats.get(seat) else { return };
        if seat_state.focus_epoch() != expected_epoch {
            return;
        }
        let echo_behavior = seat_state.echo_behavior();
        self.data_transfer_state.clipboard_selection.settle_undecided_on_seat(seat, echo_behavior);
        self.data_transfer_state.primary_selection.settle_undecided_on_seat(seat, echo_behavior);
    }

    /// Disown `selection` only when this process owns it.
    ///
    /// Releasing our sources never needs an input serial: destroying the
    /// source releases the selection on the compositor's side too. Clearing
    /// the compositor's current selection for CLIPBOARD additionally needs
    /// the focused seat's serial, so an unfocused disown reports
    /// [`SelectionRelease::ReleasedWhileUnfocused`] after the local release.
    /// Disowning a selection another client owns is a no-op, as in GNU
    /// `pgtkselect.c:1702-1704`.
    pub(crate) fn clear_selection(
        &mut self,
        selection: Selection,
    ) -> Result<SelectionRelease, SelectionError> {
        let focused = self.focused_seat_entry().and_then(|(seat_id, seat)| {
            seat.latest_selection_serial().map(|serial| (seat_id, serial))
        });
        let focused_id = self.focused_seat_entry().map(|(seat_id, _)| seat_id);
        // A disown targets one seat: the focused one, or the seat that held
        // the newest source when the disown arrives unfocused. Releasing the
        // sources of another seat would clear a selection this command has no
        // serial for.
        let cleared = match selection {
            Selection::Clipboard => clear_slot_seat(
                &mut self.data_transfer_state.clipboard_selection,
                focused_id.clone(),
            ),
            Selection::Primary => {
                clear_slot_seat(&mut self.data_transfer_state.primary_selection, focused_id.clone())
            },
        };
        let Some(seat) = cleared else {
            return Ok(SelectionRelease::NotOwned);
        };

        match selection {
            Selection::Clipboard => {
                let Some((seat_id, serial)) = focused else {
                    return Ok(SelectionRelease::ReleasedWhileUnfocused);
                };
                if seat_id == seat
                    && let Some(device) =
                        self.seats.get(&seat_id).and_then(|seat| seat.data_device())
                {
                    device.unset_selection(serial);
                }
                Ok(SelectionRelease::Released)
            },
            Selection::Primary => Ok(if focused.is_some() {
                SelectionRelease::Released
            } else {
                SelectionRelease::ReleasedWhileUnfocused
            }),
        }
    }

    pub(crate) fn clipboard(&self) -> Result<Option<DataTransferId>, TransferError> {
        self.data_device_manager_state.as_ref().ok_or(NotSupportedError::new(
            "Tried to read the clipboard, but data device not enabled",
        ))?;

        Ok(self.data_transfer_state.clipboard_id())
    }

    pub(crate) fn set_clipboard(
        &mut self,
        connection: &Connection,
        queue_handle: &QueueHandle<Self>,
        send_data: Box<dyn DataTransferSend>,
    ) -> Result<(), TransferError> {
        self.set_selection(connection, Selection::Clipboard, queue_handle, send_data)
            .map(|_| ())
            .map_err(selection_transfer_error)
    }

    pub(crate) fn clear_clipboard(&mut self) -> Result<(), TransferError> {
        self.clear_selection(Selection::Clipboard).map(|_| ()).map_err(selection_transfer_error)
    }

    pub(crate) fn primary_selection(&self) -> Result<Option<DataTransferId>, TransferError> {
        self.primary_selection_manager_state.as_ref().ok_or(NotSupportedError::new(
            "Tried to read the primary selection, but it is not supported",
        ))?;

        Ok(self.data_transfer_state.primary_selection_id())
    }

    pub(crate) fn set_primary_selection(
        &mut self,
        connection: &Connection,
        queue_handle: &QueueHandle<Self>,
        send_data: Box<dyn DataTransferSend>,
    ) -> Result<(), TransferError> {
        self.set_selection(connection, Selection::Primary, queue_handle, send_data)
            .map(|_| ())
            .map_err(selection_transfer_error)
    }
}

fn dnd_action_winit_to_wl(winit: DndAction) -> WlDndAction {
    match winit {
        DndAction::Move => WlDndAction::Move,
        DndAction::Copy => WlDndAction::Copy,
        DndAction::Ask => WlDndAction::Ask,
        _ => WlDndAction::empty(),
    }
}

fn dnd_action_wl_to_winit(wl: WlDndAction) -> Option<DndAction> {
    match wl {
        WlDndAction::Move => Some(DndAction::Move),
        WlDndAction::Copy => Some(DndAction::Copy),
        WlDndAction::Ask => Some(DndAction::Ask),
        _ => None,
    }
}

#[derive(Debug)]
struct OfferHandle {
    data: WlDataOffer,
    serial: u32,
}

impl Deref for OfferHandle {
    type Target = WlDataOffer;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

#[derive(Debug)]
struct DragSession {
    offer: OfferHandle,
    data: DataOffer,
    window_id: WindowId,
    source_actions: WlDndAction,
    selected_action: WlDndAction,
    accepted: bool,
    fetches: HashSet<AsyncRequestSerial>,
    phase: Phase,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    Hovering,
    Dropped,
    Concluding,
}

impl DragSession {
    fn new(
        offer: OfferHandle,
        data: DataOffer,
        window_id: WindowId,
        source_actions: WlDndAction,
    ) -> Self {
        Self {
            offer,
            data,
            window_id,
            source_actions,
            selected_action: WlDndAction::empty(),
            accepted: false,
            fetches: HashSet::default(),
            phase: Phase::Hovering,
        }
    }

    fn proposed_action(&self) -> Option<DndAction> {
        // `selected_action` should only contain a single flag, but we check with `contains`
        // just in case we or the compositor misunderstood the spec.
        if self.selected_action.contains(WlDndAction::Move) {
            Some(DndAction::Move)
        } else if self.selected_action.contains(WlDndAction::Copy) {
            Some(DndAction::Copy)
        } else if self.selected_action.contains(WlDndAction::Ask) {
            Some(DndAction::Ask)
        } else {
            None
        }
    }

    fn set_actions(&mut self, action_set: &[DndAction]) {
        let preferred_action = action_set.iter().find_map(|winit| {
            let wl = dnd_action_winit_to_wl(*winit);
            self.source_actions.intersects(wl).then_some(wl)
        });

        let all_actions = action_set
            .iter()
            .copied()
            .map(dnd_action_winit_to_wl)
            .fold(WlDndAction::empty(), BitOr::bitor);

        self.offer.set_actions(all_actions, preferred_action.unwrap_or(WlDndAction::empty()));

        // Some compositors won't even send the "dropped" event if no type
        // has been accepted, so we need to accept _something_ here. The
        // application can accept further types by fetching the data, but
        // this will at least mean that waiting until the drop to start
        // fetching data won't prevent the drop from working at all.
        let accepted_type =
            preferred_action.and(self.data.first_mime_type()).map(|mime| mime.to_string());
        self.accepted = accepted_type.is_some();
        self.offer.accept(self.offer.serial, accepted_type);
    }

    fn start_fetch(&mut self, mime_type: String, writefd: OwnedFd, serial: AsyncRequestSerial) {
        self.accepted = true;
        self.offer.accept(self.offer.serial, Some(mime_type.clone()));
        receive_to_fd(&self.offer, mime_type, writefd);
        self.fetches.insert(serial);
    }

    fn ready_to_conclude(&self) -> bool {
        self.phase == Phase::Concluding && self.fetches.is_empty()
    }

    fn conclude(self) {
        if self.accepted && !self.selected_action.is_empty() && self.offer.version() >= 3 {
            self.offer.finish();
        }
        self.offer.destroy();
    }

    fn abort(self) {
        self.offer.destroy();
    }
}

#[derive(Debug)]
pub struct DragSource {
    data_transfer_id: DataTransferId,
    data_source: SctkDragSource,
    data: Box<dyn DataTransferSend>,
    selected_action: WlDndAction,
    window_id: WindowId,
    _icon: Option<Surface>,
}

impl DragSource {
    fn new(
        data_transfer_id: DataTransferId,
        data_source: SctkDragSource,
        data: Box<dyn DataTransferSend>,
        icon: Option<Surface>,
        window_id: WindowId,
    ) -> Self {
        Self {
            data_transfer_id,
            data_source,
            data,
            selected_action: WlDndAction::None,
            window_id,
            _icon: icon,
        }
    }
}

impl WinitState {
    pub(crate) fn start_drag(
        &mut self,
        queue_handle: &QueueHandle<Self>,
        source: WindowId,
        send_data: Box<dyn DataTransferSend>,
        action_mask: &[DndAction],
        icon: Option<DragIcon>,
    ) -> Result<DataTransferId, TransferError> {
        let dnd_actions = action_mask
            .iter()
            .copied()
            .map(dnd_action_winit_to_wl)
            .fold(WlDndAction::empty(), BitOr::bitor);

        let mime_types = send_data.available_types().into_iter().flat_map(MimeType::from_dyn);

        let data_device_manager = self
            .data_device_manager_state
            .as_ref()
            .ok_or(NotSupportedError::new("Tried to initiate drag, but data device not enabled"))?;
        let data_source =
            data_device_manager.create_drag_and_drop_source(queue_handle, mime_types, dnd_actions);

        let icon_surface = icon.and_then(|icon| {
            let rgba = icon.icon.cast_ref::<RgbaIcon>()?;

            let width = rgba.width().try_into().ok()?;
            let height = rgba.height().try_into().ok()?;

            let mut pool = self.image_pool.lock().unwrap();
            let buffer =
                image_to_buffer(width, height, rgba.buffer(), Format::Argb8888, &mut pool).ok()?;

            let surface = self.compositor_state.create_surface(queue_handle);
            if surface.version() >= 5 {
                buffer.attach_to(&surface).ok()?;
                surface.offset(icon.offset_x, icon.offset_y);
            } else {
                surface.attach(Some(buffer.wl_buffer()), icon.offset_x, icon.offset_y);
            }

            Some(Surface::from(surface))
        });

        let windows = self.windows.borrow();
        let window = windows
            .get(&source)
            .ok_or(os_error!("Tried to initiate drag, but source window ID was invalid"))?
            .lock()
            .unwrap();

        const NO_POINTER_CAP: &str =
            "Tried to initiate drag, but source window does not have the pointer capability";

        let seat = window
            .focused_seats()
            // HACK: How do we get the correct seat for pointers here?
            .find_map(|seat| {
                self.seats
                    .get(seat)
                    .filter(|seat| seat.data_device().is_some() && seat.pointer_data().is_some())
            })
            .ok_or(NotSupportedError::new(NO_POINTER_CAP))?;
        let data_device = seat.data_device().ok_or(NotSupportedError::new(NO_POINTER_CAP))?;

        let serial = seat
            .pointer_data()
            .ok_or(NotSupportedError::new(NO_POINTER_CAP))?
            .latest_button_serial()
            .unwrap_or_default();

        data_source.start_drag(
            data_device,
            window.window.wl_surface(),
            icon_surface.as_ref().map(Surface::wl_surface),
            serial,
        );
        let transfer_id = make_data_transfer_id(data_device.inner().id(), serial);

        // For some reason, if we commit before starting the drag then the offset isn't applied.
        // This doesn't seem to be documented anywhere, and it's possible that it's a bug in KDE.
        if let Some(surface) = &icon_surface {
            surface.wl_surface().commit();
        }

        self.data_transfer_state.send_drag =
            Some(DragSource::new(transfer_id, data_source, send_data, icon_surface, source));

        Ok(transfer_id)
    }
}

impl DataTransferState {
    pub(crate) fn has_undecided_on_seat(&self, seat: &ObjectId) -> bool {
        self.clipboard_selection.has_undecided_on(seat)
            || self.primary_selection.has_undecided_on(seat)
    }

    pub(crate) fn settle_drops(&mut self) {
        for session in self.drags.values_mut() {
            if session.phase == Phase::Dropped {
                session.phase = Phase::Concluding;
            }
        }

        let concluded: Vec<ObjectId> = self
            .drags
            .iter()
            .filter(|(_, session)| session.ready_to_conclude())
            .map(|(device, _)| device.clone())
            .collect();

        for device in concluded {
            self.drags.remove(&device).unwrap().conclude();
        }
    }

    fn send_drag(&self) -> Option<&DragSource> {
        self.send_drag.as_ref()
    }

    fn set_target_drag_action(&mut self, action: WlDndAction) {
        if let Some(source) = &mut self.send_drag {
            source.selected_action = action;
        }
    }

    /// Returns `true` if a drag operation was in progress, `false` if no drag operation was in
    /// progress.
    fn clear_send_drag(&mut self) -> bool {
        self.send_drag.take().is_some()
    }
}

impl DataOfferHandler for WinitState {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        offer: &mut DragOffer,
        actions: WlDndAction,
    ) {
        if let Some(session) = self
            .data_transfer_state
            .drags
            .values_mut()
            .find(|session| session.offer.data == *offer.inner())
        {
            session.source_actions = actions;
        }
    }

    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        offer: &mut DragOffer,
        actions: WlDndAction,
    ) {
        if let Some(session) = self
            .data_transfer_state
            .drags
            .values_mut()
            .find(|session| session.offer.data == *offer.inner())
        {
            session.selected_action = actions;
        }
    }
}

impl DataDeviceHandler for WinitState {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
        wl_surface: &WlSurface,
    ) {
        let Some(data) = data_device.data::<DataDeviceData>() else {
            return;
        };

        let Some(drag) = data.drag_offer() else {
            return;
        };

        let device = data_device.id();
        let window_id = crate::make_wid(wl_surface);

        let view = drag.with_mime_types(|types| {
            DataOffer::new(types, make_data_transfer_id(device.clone(), drag.serial))
        });
        let offer = OfferHandle { data: drag.inner().clone(), serial: drag.serial };

        let id = view.transfer_id();

        let mut session = DragSession::new(offer, view, window_id, drag.source_actions);
        session.set_actions(&[]);

        if let Some(old) = self.data_transfer_state.drags.insert(device, session) {
            old.abort();
        }

        let scale_factor = self
            .windows
            .borrow()
            .get(&window_id)
            .map(|window| window.lock().unwrap().scale_factor())
            .unwrap_or(1.);
        let position: PhysicalPosition<f64> = LogicalPosition::new(x, y).to_physical(scale_factor);

        self.events_sink.push_window_event(
            WindowEvent::DragEntered { id, position: Some(position) },
            window_id,
        );
    }

    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, data_device: &WlDataDevice) {
        if let Entry::Occupied(entry) = self.data_transfer_state.drags.entry(data_device.id())
            && entry.get().phase == Phase::Hovering
        {
            let session = entry.remove();

            self.events_sink.push_window_event(
                WindowEvent::DragLeft { id: session.data.transfer_id() },
                session.window_id,
            );

            session.abort();
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
        x: f64,
        y: f64,
    ) {
        let Some(session) = self.data_transfer_state.drags.get(&data_device.id()) else {
            return;
        };

        let id = session.data.transfer_id();
        let window_id = session.window_id;
        let proposed_action = session.proposed_action();

        let scale_factor = self
            .windows
            .borrow()
            .get(&window_id)
            .map(|window| window.lock().unwrap().scale_factor())
            .unwrap_or(1.);
        let position: PhysicalPosition<f64> = LogicalPosition::new(x, y).to_physical(scale_factor);

        self.events_sink.push_window_event(
            WindowEvent::DragPosition { id, position, proposed_action },
            window_id,
        );
    }

    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, data_device: &WlDataDevice) {
        let device = data_device.id();

        let serial = &mut self.data_transfer_state.clipboard_serial;
        *serial = serial.wrapping_add(1);
        let serial = *serial;

        let Some(seat) = self.seats.iter().find_map(|(seat, state)| {
            (state.data_device()?.inner() == data_device).then(|| seat.clone())
        }) else {
            return;
        };

        let offer = data_device.data::<DataDeviceData>().and_then(|data| data.selection_offer());
        let Some(offer) = offer else {
            self.data_transfer_state.clipboards.remove(&device);
            self.reconcile_selection(Selection::Clipboard, &seat, None);
            return;
        };

        let mimes = offer.with_mime_types(|types| types.to_vec());
        let session = ClipboardSession {
            data: offer.with_mime_types(|types| {
                DataOffer::new(types, make_data_transfer_id(offer.inner().id(), serial))
            }),
            offer: SelectionOffer::Clipboard(offer),
            seat: seat.clone(),
            fetches: HashSet::default(),
        };

        self.data_transfer_state.clipboards.insert(device, session);
        self.reconcile_selection(Selection::Clipboard, &seat, Some(&mimes));
    }

    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        data_device: &WlDataDevice,
    ) {
        let Some(session) = self.data_transfer_state.drags.get_mut(&data_device.id()) else {
            return;
        };

        session.phase = Phase::Dropped;

        self.events_sink.push_window_event(
            WindowEvent::DragDropped {
                id: session.data.transfer_id(),
                proposed_action: session.proposed_action(),
            },
            session.window_id,
        );
    }
}

impl PrimarySelectionDeviceHandler for WinitState {
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        device: &ZwpPrimarySelectionDeviceV1,
    ) {
        let device_id = device.id();

        let serial = &mut self.data_transfer_state.clipboard_serial;
        *serial = serial.wrapping_add(1);
        let serial = *serial;

        let Some(data) = device.data::<PrimarySelectionDeviceData>() else {
            return;
        };
        let seat = data.seat().id();

        let Some(offer) = data.selection_offer() else {
            self.data_transfer_state.primary_selections.remove(&device_id);
            self.reconcile_selection(Selection::Primary, &seat, None);
            return;
        };

        let mimes = offer.with_mime_types(|types| types.to_vec());
        let session = ClipboardSession {
            data: offer.with_mime_types(|types| {
                DataOffer::new(types, make_data_transfer_id(device_id.clone(), serial))
            }),
            offer: SelectionOffer::Primary(offer),
            seat: seat.clone(),
            fetches: HashSet::default(),
        };

        self.data_transfer_state.primary_selections.insert(device_id, session);
        self.reconcile_selection(Selection::Primary, &seat, Some(&mimes));
    }
}

impl PrimarySelectionSourceHandler for WinitState {
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
        mime: String,
        fd: WritePipe,
    ) {
        let mime = MimeType::parse(mime);
        let Some(data) = self
            .data_transfer_state
            .primary_selection
            .data_mut(|candidate| candidate.inner() == source)
        else {
            return;
        };

        let Some(send_data) = data.data_for_type(&mime) else {
            return;
        };

        self.write_send_data(mime, send_data, fd);
    }

    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
    ) {
        self.data_transfer_state.primary_selection.cancel(|candidate| candidate.inner() == source);
    }
}

#[cfg(test)]
mod selection_slot_tests {
    use std::os::unix::net::UnixStream;

    use sctk::reexports::client::backend::ObjectId;
    use wayland_client::protocol::wl_callback::WlCallback;
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};

    use std::ops::ControlFlow;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use winit_core::data_transfer::{
        DataTransfer, DataTransferSend, SendData, TransferType, TypeHint,
    };

    use super::{
        Candidate, MimeType, SelectionSlot, SelectionSyncData, SourceEntry,
        UNKNOWN_SEAT_UNDECIDED_CAP, marker_mime,
    };
    use crate::{Selection, SelectionToken};

    struct Fixture {
        connection: Connection,
        _queue: EventQueue<Fixture>,
        handle: QueueHandle<Fixture>,
        registry: WlRegistry,
    }

    impl Dispatch<WlRegistry, ()> for Fixture {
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

    delegate_noop!(Fixture: ignore WlSeat);

    impl Dispatch<WlCallback, SelectionSyncData> for Fixture {
        fn event(
            _: &mut Self,
            _: &WlCallback,
            _: <WlCallback as Proxy>::Event,
            _: &SelectionSyncData,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl Fixture {
        fn new() -> Self {
            let (client, _server) = UnixStream::pair().expect("socketpair");
            let connection = Connection::from_socket(client).expect("connection");
            let queue = connection.new_event_queue::<Fixture>();
            let handle = queue.handle();
            let registry = connection.display().get_registry(&handle, ());
            Self { connection, _queue: queue, handle, registry }
        }

        fn seat(&self, global: u32) -> ObjectId {
            self.registry.bind::<WlSeat, _, _>(global, 1, &self.handle, ()).id()
        }

        fn sync(&self, token: SelectionToken) -> WlCallback {
            self.connection
                .display()
                .sync(&self.handle, SelectionSyncData { selection: Selection::Clipboard, token })
        }

        fn candidate(&self, token: SelectionToken, seat: &ObjectId) -> Candidate<SelectionToken> {
            self.candidate_with_serial(token, 100, seat)
        }

        fn candidate_with_serial(
            &self,
            token: SelectionToken,
            serial: u32,
            seat: &ObjectId,
        ) -> Candidate<SelectionToken> {
            Candidate {
                entry: entry_with_serial(token, serial, seat),
                _sync: self.sync(token),
                focus_epoch: 7,
            }
        }
    }

    fn entry(token: SelectionToken, seat: &ObjectId) -> SourceEntry<SelectionToken> {
        entry_with_serial(token, 100, seat)
    }

    fn entry_with_serial(
        token: SelectionToken,
        serial: u32,
        seat: &ObjectId,
    ) -> SourceEntry<SelectionToken> {
        SourceEntry {
            token,
            serial,
            marker: marker_mime(token),
            seat: seat.clone(),
            source: token,
            mime_types: vec!["text/plain;charset=utf-8".to_owned()],
            payload: dummy_value(),
        }
    }

    fn echo(tokens: &[u64]) -> Vec<String> {
        tokens.iter().map(|token| marker_mime(SelectionToken(*token))).collect()
    }

    fn pending_tokens(slot: &SelectionSlot<SelectionToken>) -> Vec<u64> {
        slot.pending.iter().map(|candidate| candidate.entry.token.0).collect()
    }

    fn undecided_tokens(slot: &SelectionSlot<SelectionToken>) -> Vec<u64> {
        slot.undecided
            .values()
            .flat_map(|sources| sources.tokens().into_iter().map(|token| token.0))
            .collect()
    }

    fn undecided_sources_for(slot: &SelectionSlot<SelectionToken>, seat: &ObjectId) -> Vec<u64> {
        match slot.undecided.get(seat) {
            None => Vec::new(),
            Some(super::UndecidedSources::Echoes(entry)) => vec![entry.source.0],
            Some(super::UndecidedSources::Unknown(entries)) => {
                entries.iter().map(|entry| entry.source.0).collect()
            },
        }
    }

    fn current_token(slot: &SelectionSlot<SelectionToken>) -> Option<u64> {
        slot.current.last().map(|entry| entry.token.0)
    }

    fn current_token_for(slot: &SelectionSlot<SelectionToken>, seat: &ObjectId) -> Option<u64> {
        slot.current.iter().rev().find(|entry| &entry.seat == seat).map(|entry| entry.token.0)
    }

    fn dummy_value() -> Box<dyn winit_core::data_transfer::DataTransferSend> {
        Box::new(winit_core::data_transfer::DataTransferSendBuilder::new(()))
    }

    #[test]
    fn confirmed_candidate_promotes_and_retires_older_candidates() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(3), &seat));

        assert!(slot.reconcile(&seat, Some(&echo(&[3]))));

        assert_eq!(current_token(&slot), Some(3));
        assert!(pending_tokens(&slot).is_empty());
    }

    #[test]
    fn rejected_candidate_adopts_onto_a_live_source() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat));

        // No echo named source 2 and source 1 is still live: the compositor
        // silently ignored the store. The live channel keeps serving, now
        // under the newest token, so own reads see the newest value (R4-2).
        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(current_token(&slot), Some(2));
        assert!(pending_tokens(&slot).is_empty());
    }

    #[test]
    fn rejected_candidate_without_a_live_source_is_not_owned_when_seat_echoes() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate(SelectionToken(1), &seat));

        // No echo, seat never lost focus, and compositor is known to echo:
        // the compositor ignored the store, so drop it and clear value (R4-1, N-b).
        slot.settle(SelectionToken(1), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert!(slot.is_empty());
        assert_eq!(slot.token_for_seat(&seat), None);
    }

    #[test]
    fn silent_store_stays_owned_while_seat_echo_behavior_is_unknown() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate(SelectionToken(1), &seat));

        // On an untested compositor that never echoes markers back to the
        // owner (SeatEchoBehavior::Unknown), silence stays owned optimistically (R6-2).
        slot.settle(SelectionToken(1), 7, crate::seat::SeatEchoBehavior::Unknown);

        assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(1)));
        assert!(!slot.is_empty());
        assert!(pending_tokens(&slot).is_empty());
        assert_eq!(undecided_tokens(&slot), vec![1]);
    }

    #[test]
    fn rejected_candidate_with_reordered_mime_set_adopts_payload() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        let drops_old = Arc::new(AtomicUsize::new(0));
        let drops_new = Arc::new(AtomicUsize::new(0));
        let mut current = tagged_entry(SelectionToken(1), 100, &seat, 0x11, &drops_old);
        current.mime_types = vec!["text/plain".to_owned(), "text/html".to_owned()];
        slot.current.push(current);
        let mut candidate = tagged_entry(SelectionToken(2), 101, &seat, 0x22, &drops_new);
        candidate.mime_types = vec!["text/html".to_owned(), "text/plain".to_owned()];
        slot.pending.push(candidate_with_entry(&fixture, candidate));

        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(
            slot.take_events(),
            vec![
                super::SlotEvent::Lost(SelectionToken(1)),
                super::SlotEvent::Accepted(SelectionToken(2)),
            ],
        );
        assert_eq!(current_token(&slot), Some(2));
        assert_eq!(
            slot.current[0].mime_types,
            vec!["text/html".to_owned(), "text/plain".to_owned()],
        );
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), Some(0x22));
        assert_eq!(served_tag(&mut slot, SelectionToken(2)), None);
        assert_eq!(drops_old.load(Ordering::SeqCst), 1);
        assert_eq!(drops_new.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancel_reports_survivor_from_the_rejected_sources_seat() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat_a));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat_b));

        assert!(slot.cancel(|source| *source == SelectionToken(2)));
        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected { token: SelectionToken(2), surviving: None }],
        );

        slot.current.push(entry(SelectionToken(3), &seat_b));
        slot.pending.push(fixture.candidate(SelectionToken(4), &seat_b));
        assert!(slot.cancel(|source| *source == SelectionToken(4)));
        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected {
                token: SelectionToken(4),
                surviving: Some(SelectionToken(3)),
            }],
        );
    }

    #[test]
    fn clear_seat_rejections_have_no_surviving_token() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat_a));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat_b));

        slot.clear_seat(&seat_b);
        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected { token: SelectionToken(2), surviving: None }],
        );
    }

    #[test]
    fn rejected_candidate_with_other_types_is_not_adopted() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat));
        let mut candidate = fixture.candidate(SelectionToken(2), &seat);
        candidate.entry.mime_types = vec!["image/png".to_owned()];
        slot.pending.push(candidate);

        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(current_token(&slot), Some(1));
        assert!(pending_tokens(&slot).is_empty());
    }

    #[test]
    fn focus_changed_candidate_stays_undecided_and_settles_on_focus_return() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate(SelectionToken(1), &seat));

        // The seat lost focus before the sync, so silence decides nothing.
        slot.settle(SelectionToken(1), 8, crate::seat::SeatEchoBehavior::Echoes);

        assert!(pending_tokens(&slot).is_empty());
        assert_eq!(undecided_tokens(&slot), vec![1]);
        assert!(slot.has_undecided_on(&seat));

        // Focus returns with an empty clipboard (`None` offer): `reconcile(None)`
        // leaves undecided alone until the focus-enter sync finishes (R6-1).
        assert!(!slot.reconcile(&seat, None));
        assert_eq!(undecided_tokens(&slot), vec![1]);
        slot.settle_undecided_on_seat(&seat, crate::seat::SeatEchoBehavior::Echoes);

        assert!(slot.is_empty());
        assert_eq!(slot.token_for_seat(&seat), None);
    }

    #[test]
    fn undecided_candidates_are_capped_per_seat() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate(SelectionToken(1), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat));

        slot.settle(SelectionToken(1), 8, crate::seat::SeatEchoBehavior::Echoes);
        slot.settle(SelectionToken(2), 8, crate::seat::SeatEchoBehavior::Echoes);

        assert!(pending_tokens(&slot).is_empty());
        assert_eq!(undecided_tokens(&slot), vec![2]);
    }

    #[test]
    fn a_newer_store_never_drops_an_unresolved_older_candidate() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(3), &seat));

        // Source 2's sync fires first and is rejected; the newer source 3 is
        // still unresolved and must survive.
        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(current_token(&slot), Some(2));
        assert_eq!(pending_tokens(&slot), vec![3]);
    }

    #[test]
    fn promoting_on_one_seat_preserves_other_seats_live_current() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat_a));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat_b));

        assert!(slot.reconcile(&seat_b, Some(&echo(&[2]))));

        assert_eq!(current_token_for(&slot, &seat_a), Some(1));
        assert_eq!(current_token_for(&slot, &seat_b), Some(2));
        assert_eq!(slot.token_for_seat(&seat_a), Some(SelectionToken(1)));
        assert_eq!(slot.token_for_seat(&seat_b), Some(SelectionToken(2)));
    }

    #[test]
    fn echo_without_our_marker_never_clears_ownership() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat));

        // An incoming offer is not a liveness signal for our own source;
        // only its `cancelled` event proves a foreign takeover.
        assert!(!slot.reconcile(&seat, Some(&["text/plain".to_owned()])));
        assert!(!slot.reconcile(&seat, None));

        assert_eq!(current_token(&slot), Some(1));
    }

    #[test]
    fn source_cancelled_clears_only_the_matching_entry() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat));

        assert!(slot.cancel(|source| *source == SelectionToken(2)));
        assert_eq!(current_token(&slot), Some(1));
        assert!(pending_tokens(&slot).is_empty());

        assert!(slot.cancel(|source| *source == SelectionToken(1)));
        assert!(slot.is_empty());
        assert!(!slot.cancel(|source| *source == SelectionToken(1)));
    }

    #[test]
    fn seat_removal_clears_only_that_seats_sources() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat_a));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat_b));

        slot.clear_seat(&seat_b);
        assert_eq!(current_token(&slot), Some(1));
        assert!(pending_tokens(&slot).is_empty());

        slot.clear_seat(&seat_a);
        assert!(slot.is_empty());
    }

    #[test]
    fn disown_without_focus_targets_the_newest_seat() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        assert_eq!(slot.newest_seat(), None);
        slot.current.push(entry(SelectionToken(1), &seat_a));
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat_b));

        assert_eq!(slot.newest_seat(), Some(seat_a.clone()));
        assert!(slot.has_source_on(&seat_a));
        assert!(slot.has_source_on(&seat_b));

        slot.clear_seat(&seat_a);
        assert!(!slot.has_source_on(&seat_a));
        assert!(slot.has_source_on(&seat_b));
    }

    #[test]
    fn ownership_token_is_scoped_to_the_focused_seat() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        slot.current.push(entry(SelectionToken(1), &seat_a));

        assert_eq!(slot.token_for_seat(&seat_a), Some(SelectionToken(1)));
        assert_eq!(slot.token_for_seat(&seat_b), None);
        assert_eq!(slot.token(), Some(SelectionToken(1)));
    }

    /// Non-echoing compositor that ACCEPTS every store: the accepted store
    /// must stay owned and keep serving the value.
    #[test]
    fn non_echo_accepting_compositor_keeps_ownership() {
        use crate::seat::SeatEchoBehavior::Unknown;
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate(SelectionToken(1), &seat));
        slot.settle(SelectionToken(1), 7, Unknown);
        // The compositor accepts store 2 and cancels source 1 before 2's done.
        slot.pending.push(fixture.candidate(SelectionToken(2), &seat));
        assert!(slot.cancel(|source| *source == SelectionToken(1)));
        slot.settle(SelectionToken(2), 7, Unknown);
        assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(2)));
        assert!(!slot.is_empty());
        // Focus return on an Unknown seat settles nothing.
        slot.settle_undecided_on_seat(&seat, Unknown);
        assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(2)));
    }

    /// Non-echoing compositor that silently REJECTS a same-serial store:
    /// store 1 is the compositor's selection, store 2 was ignored. Within one
    /// serial group only the oldest uncancelled source can be live, so store 2
    /// folds its token onto source 1 and drops its rejected proxy (R7-1, R8-1).
    #[test]
    fn non_echo_rejecting_compositor_retains_older_undecided_sources() {
        use crate::seat::SeatEchoBehavior::Unknown;
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(1), 42, &seat));
        slot.settle(SelectionToken(1), 7, Unknown);
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(2), 42, &seat));
        slot.settle(SelectionToken(2), 7, Unknown);
        assert!(pending_tokens(&slot).is_empty());
        assert_eq!(
            undecided_sources_for(&slot, &seat),
            vec![1],
            "same-serial group shrinks to oldest live source 1",
        );
        assert!(slot.data_mut(|source| *source == SelectionToken(1)).is_some());
        assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(2)));
    }

    /// Same-serial reject burst of N=9 and N=20 on a hypothetical non-echoing
    /// compositor that silently rejects equal serials: source 1 (the
    /// compositor's live selection) survives every rejection because the serial
    /// group stays size 1 (R8-1).
    #[test]
    fn unknown_seat_same_serial_reject_burst_past_cap_keeps_compositor_selection() {
        use crate::seat::SeatEchoBehavior::Unknown;
        for burst in [UNKNOWN_SEAT_UNDECIDED_CAP as u64, UNKNOWN_SEAT_UNDECIDED_CAP as u64 + 1, 20]
        {
            let fixture = Fixture::new();
            let seat = fixture.seat(2);
            let mut slot = SelectionSlot::default();
            for token in 1..=burst {
                slot.pending.push(fixture.candidate_with_serial(SelectionToken(token), 42, &seat));
                slot.settle(SelectionToken(token), 7, Unknown);
            }
            assert_eq!(
                undecided_sources_for(&slot, &seat),
                vec![1],
                "burst of {burst}: source 1 must survive as the sole group member",
            );
            assert!(slot.data_mut(|source| *source == SelectionToken(1)).is_some());
            assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(burst)));
        }
    }

    /// Mixed-serial stores on an Unknown seat: each serial group shrinks to its
    /// oldest uncancelled entry, distinct serial groups stay ordered by Wayland
    /// serial with the newest serial's token reported as current, and an echo
    /// of an older group promotes it and adopts newer groups (R8-1).
    #[test]
    fn unknown_seat_mixed_serial_groups_order_by_serial_and_shrink_per_group() {
        use crate::seat::SeatEchoBehavior::Unknown;
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();

        // Serial 100: stores 1 and 2 -> shrinks to source 1 with token 2.
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(1), 100, &seat));
        slot.settle(SelectionToken(1), 7, Unknown);
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(2), 100, &seat));
        slot.settle(SelectionToken(2), 7, Unknown);

        // Serial 101: stores 3 and 4 -> shrinks to source 3 with token 4.
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(3), 101, &seat));
        slot.settle(SelectionToken(3), 7, Unknown);
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(4), 101, &seat));
        slot.settle(SelectionToken(4), 7, Unknown);

        assert_eq!(undecided_sources_for(&slot, &seat), vec![1, 3]);
        assert_eq!(undecided_tokens(&slot), vec![2, 4]);
        assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(4)));
        assert!(slot.data_mut(|source| *source == SelectionToken(1)).is_some());
        assert!(slot.data_mut(|source| *source == SelectionToken(3)).is_some());

        // Echoing source 1's marker promotes source 1 and adopts serial 101's token (4).
        assert!(slot.reconcile(&seat, Some(&echo(&[1]))));
        assert!(undecided_sources_for(&slot, &seat).is_empty());
        assert_eq!(current_token_for(&slot, &seat), Some(4));
    }

    #[test]
    fn unknown_seat_distinct_serial_backstop_keeps_oldest_and_newest_and_settles_on_decisive_events()
     {
        use crate::seat::SeatEchoBehavior::Unknown;
        let fixture = Fixture::new();
        let seat = fixture.seat(2);

        // Backstop cap across distinct uncancelled serials preserves the oldest
        // (1) and newest (total) groups, evicting from the middle.
        let mut slot = SelectionSlot::default();
        let total = (UNKNOWN_SEAT_UNDECIDED_CAP + 2) as u64;
        for token in 1..=total {
            slot.pending.push(fixture.candidate_with_serial(
                SelectionToken(token),
                100 + token as u32,
                &seat,
            ));
            slot.settle(SelectionToken(token), 7, Unknown);
        }
        let mut expected = vec![1];
        expected.extend(4..=total);
        assert_eq!(undecided_sources_for(&slot, &seat), expected);
        assert!(slot.data_mut(|source| *source == SelectionToken(1)).is_some());
        assert!(slot.data_mut(|source| *source == SelectionToken(total)).is_some());

        // Decisive event 1: a later echo of an older undecided source promotes
        // it, drops older entries, and adopts newer rejected undecided entries.
        assert!(slot.reconcile(&seat, Some(&echo(&[4]))));
        assert!(undecided_tokens(&slot).is_empty());
        assert_eq!(current_token_for(&slot, &seat), Some(total));

        // Decisive event 2: a foreign offer settles all undecided sources on
        // the seat and clears `value` once no sources remain.
        let mut foreign_slot = SelectionSlot::default();
        foreign_slot.pending.push(fixture.candidate_with_serial(SelectionToken(1), 200, &seat));
        foreign_slot.settle(SelectionToken(1), 7, Unknown);
        foreign_slot.pending.push(fixture.candidate_with_serial(SelectionToken(2), 201, &seat));
        foreign_slot.settle(SelectionToken(2), 7, Unknown);
        assert!(foreign_slot.cancel(|source| *source == SelectionToken(1)));
        assert_eq!(undecided_sources_for(&foreign_slot, &seat), vec![2]);
        assert!(!foreign_slot.reconcile(&seat, Some(&["text/plain".to_owned()])));
        assert!(foreign_slot.is_empty());
    }

    struct TaggedPayload {
        tag: u8,
        drops: Arc<AtomicUsize>,
    }

    impl std::fmt::Debug for TaggedPayload {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("TaggedPayload").field("tag", &self.tag).finish()
        }
    }

    impl Drop for TaggedPayload {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl DataTransfer for TaggedPayload {
        fn for_each_available_type<'this>(
            &'this self,
            func: &'_ mut dyn FnMut(&'this dyn TransferType) -> ControlFlow<()>,
        ) {
            let _ = func(&TypeHint::Plaintext);
        }
    }

    impl DataTransferSend for TaggedPayload {
        fn data_for_type(&self, _: &dyn TransferType) -> Option<SendData> {
            Some(SendData::SharedBytes(Arc::from(vec![self.tag])))
        }
    }

    fn tagged_entry(
        token: SelectionToken,
        serial: u32,
        seat: &ObjectId,
        tag: u8,
        drops: &Arc<AtomicUsize>,
    ) -> SourceEntry<SelectionToken> {
        let mut entry = entry_with_serial(token, serial, seat);
        entry.payload = Box::new(TaggedPayload { tag, drops: Arc::clone(drops) });
        entry
    }

    fn candidate_with_entry(
        fixture: &Fixture,
        entry: SourceEntry<SelectionToken>,
    ) -> Candidate<SelectionToken> {
        let token = entry.token;
        Candidate { entry, _sync: fixture.sync(token), focus_epoch: 7 }
    }

    fn served_tag(slot: &mut SelectionSlot<SelectionToken>, source: SelectionToken) -> Option<u8> {
        let payload = slot.data_mut(|candidate| *candidate == source)?;
        let SendData::SharedBytes(bytes) = payload.data_for_type(&TypeHint::Plaintext)? else {
            return None;
        };
        bytes.first().copied()
    }

    #[test]
    fn exact_mime_types_preserve_spelling_and_reject_invalid_input() {
        let plain = MimeType::new("text/plain").expect("valid MIME");
        assert_eq!(plain.as_str(), "text/plain");
        assert_eq!(plain.hint, Some(TypeHint::Plaintext));

        let utf8 = MimeType::new("text/plain;charset=utf-8").expect("valid MIME");
        assert_eq!(utf8.as_str(), "text/plain;charset=utf-8");
        assert_eq!(utf8.hint, Some(TypeHint::Plaintext));
        assert_ne!(plain, utf8);

        let custom = MimeType::new("application/x-neomacs-selection+test").expect("valid MIME");
        assert_eq!(custom.as_str(), "application/x-neomacs-selection+test");
        assert_eq!(custom.hint, None);

        assert_eq!(MimeType::new("").unwrap_err().to_string(), "MIME type is empty");
        assert_eq!(
            MimeType::new("text/plain\0suffix").unwrap_err().to_string(),
            "MIME type contains NUL"
        );
    }

    #[test]
    fn accepted_sources_serve_their_own_payload_and_supersession_reports_loss() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        let drops_first = Arc::new(AtomicUsize::new(0));
        let drops_second = Arc::new(AtomicUsize::new(0));

        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(1), 100, &seat, 0x11, &drops_first),
        ));
        assert!(slot.reconcile(&seat, Some(&echo(&[1]))));
        assert_eq!(slot.take_events(), vec![super::SlotEvent::Accepted(SelectionToken(1))]);
        assert_eq!(drops_first.load(Ordering::SeqCst), 0);
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), Some(0x11));

        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(2), 101, &seat, 0x22, &drops_second),
        ));
        assert!(slot.reconcile(&seat, Some(&echo(&[2]))));
        assert_eq!(
            slot.take_events(),
            vec![
                super::SlotEvent::Lost(SelectionToken(1)),
                super::SlotEvent::Accepted(SelectionToken(2)),
            ],
        );
        assert_eq!(drops_first.load(Ordering::SeqCst), 1);
        assert_eq!(drops_second.load(Ordering::SeqCst), 0);
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), None);
        assert_eq!(served_tag(&mut slot, SelectionToken(2)), Some(0x22));

        assert!(slot.cancel(|source| *source == SelectionToken(2)));
        assert_eq!(slot.take_events(), vec![super::SlotEvent::Lost(SelectionToken(2))]);
        assert_eq!(drops_second.load(Ordering::SeqCst), 1);
        assert_eq!(served_tag(&mut slot, SelectionToken(2)), None);
    }

    #[test]
    fn adopted_live_source_reports_loss_and_acceptance_and_serves_new_payload() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        let drops_old = Arc::new(AtomicUsize::new(0));
        let drops_new = Arc::new(AtomicUsize::new(0));

        slot.current.push(tagged_entry(SelectionToken(1), 100, &seat, 0x11, &drops_old));
        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(2), 101, &seat, 0x22, &drops_new),
        ));
        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(
            slot.take_events(),
            vec![
                super::SlotEvent::Lost(SelectionToken(1)),
                super::SlotEvent::Accepted(SelectionToken(2)),
            ],
        );
        assert_eq!(drops_old.load(Ordering::SeqCst), 1);
        assert_eq!(drops_new.load(Ordering::SeqCst), 0);
        assert_eq!(current_token(&slot), Some(2));
        // The live proxy keeps its source identity while the adopted token
        // names the newest value served through that proxy.
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), Some(0x22));
        assert_eq!(served_tag(&mut slot, SelectionToken(2)), None);
    }

    #[test]
    fn rejected_store_drops_its_payload_and_keeps_the_live_source() {
        let fixture = Fixture::new();
        let seat_a = fixture.seat(2);
        let seat_b = fixture.seat(3);
        let mut slot = SelectionSlot::default();
        let drops_live = Arc::new(AtomicUsize::new(0));
        let drops_rejected = Arc::new(AtomicUsize::new(0));

        slot.current.push(tagged_entry(SelectionToken(1), 100, &seat_a, 0x11, &drops_live));
        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(2), 101, &seat_b, 0x22, &drops_rejected),
        ));
        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected { token: SelectionToken(2), surviving: None }]
        );
        assert_eq!(drops_rejected.load(Ordering::SeqCst), 1);
        assert_eq!(drops_live.load(Ordering::SeqCst), 0);
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), Some(0x11));
    }

    #[test]
    fn same_serial_fold_keeps_one_source_and_drops_superseded_payload() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        let drops_first = Arc::new(AtomicUsize::new(0));
        let drops_second = Arc::new(AtomicUsize::new(0));

        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(1), 42, &seat, 0x11, &drops_first),
        ));
        slot.settle(SelectionToken(1), 7, crate::seat::SeatEchoBehavior::Unknown);
        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(2), 42, &seat, 0x22, &drops_second),
        ));
        slot.settle(SelectionToken(2), 7, crate::seat::SeatEchoBehavior::Unknown);

        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected {
                token: SelectionToken(1),
                surviving: Some(SelectionToken(2)),
            }],
        );
        assert_eq!(undecided_sources_for(&slot, &seat), vec![1]);
        assert_eq!(undecided_tokens(&slot), vec![2]);
        assert_eq!(drops_first.load(Ordering::SeqCst), 1);
        assert_eq!(drops_second.load(Ordering::SeqCst), 0);
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), Some(0x22));

        // Mismatched MIME targets leave the oldest source untouched and reject
        // the incoming candidate's payload.
        let drops_third = Arc::new(AtomicUsize::new(0));
        let mut mismatched = entry_with_serial(SelectionToken(3), 42, &seat);
        mismatched.mime_types = vec!["application/x-other".to_owned()];
        mismatched.payload = Box::new(TaggedPayload { tag: 0x33, drops: Arc::clone(&drops_third) });
        slot.pending.push(candidate_with_entry(&fixture, mismatched));
        slot.settle(SelectionToken(3), 7, crate::seat::SeatEchoBehavior::Unknown);

        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected {
                token: SelectionToken(3),
                surviving: Some(SelectionToken(2)),
            }],
        );
        assert_eq!(undecided_sources_for(&slot, &seat), vec![1]);
        assert_eq!(undecided_tokens(&slot), vec![2]);
        assert_eq!(drops_third.load(Ordering::SeqCst), 1);
        assert_eq!(served_tag(&mut slot, SelectionToken(1)), Some(0x22));
    }

    #[test]
    fn focus_lost_echo_queue_replacement_rejects_and_drops_previous_payload() {
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        let drops_first = Arc::new(AtomicUsize::new(0));
        let drops_second = Arc::new(AtomicUsize::new(0));

        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(1), 100, &seat, 0x11, &drops_first),
        ));
        slot.settle(SelectionToken(1), 8, crate::seat::SeatEchoBehavior::Echoes);
        slot.pending.push(candidate_with_entry(
            &fixture,
            tagged_entry(SelectionToken(2), 101, &seat, 0x22, &drops_second),
        ));
        slot.settle(SelectionToken(2), 8, crate::seat::SeatEchoBehavior::Echoes);

        assert_eq!(
            slot.take_events(),
            vec![super::SlotEvent::Rejected {
                token: SelectionToken(1),
                surviving: Some(SelectionToken(2)),
            }],
        );
        assert_eq!(drops_first.load(Ordering::SeqCst), 1);
        assert_eq!(drops_second.load(Ordering::SeqCst), 0);
        assert_eq!(undecided_tokens(&slot), vec![2]);
        assert_eq!(served_tag(&mut slot, SelectionToken(2)), Some(0x22));
    }

    #[test]
    fn echoes_push_after_unknown_queue_settles_unknown_queue_explicitly() {
        use crate::seat::SeatEchoBehavior::{Echoes, Unknown};
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut slot = SelectionSlot::default();
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(1), 100, &seat));
        slot.settle(SelectionToken(1), 7, Unknown);
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(2), 101, &seat));
        slot.settle(SelectionToken(2), 7, Unknown);
        assert_eq!(undecided_sources_for(&slot, &seat), vec![1, 2]);

        // Once the seat is known to echo, settling a focus-changed candidate
        // settles the stale Unknown queue and retains only the single Echoes
        // focus-lost candidate.
        slot.pending.push(fixture.candidate_with_serial(SelectionToken(3), 102, &seat));
        slot.settle(SelectionToken(3), 8, Echoes);
        assert_eq!(undecided_sources_for(&slot, &seat), vec![3]);
        assert_eq!(slot.token_for_seat(&seat), Some(SelectionToken(3)));
    }

    /// On keyboard focus return, CLIPBOARD and PRIMARY offers arrive back to
    /// back. Latching `Echoes` on the CLIPBOARD offer must not eagerly drain
    /// PRIMARY's `Unknown` queue before PRIMARY's own echo is dispatched;
    /// un-echoed sibling entries are settled by the focus-enter sync (R9-1).
    #[test]
    fn latch_on_one_selection_does_not_drain_sibling_before_sibling_echo() {
        use crate::seat::SeatEchoBehavior::{Echoes, Unknown};
        let fixture = Fixture::new();
        let seat = fixture.seat(2);
        let mut echo_behavior = Unknown;

        let mut clipboard = SelectionSlot::default();
        clipboard.pending.push(fixture.candidate_with_serial(SelectionToken(1), 100, &seat));
        clipboard.settle(SelectionToken(1), 8, echo_behavior);

        let mut primary = SelectionSlot::default();
        primary.pending.push(fixture.candidate_with_serial(SelectionToken(2), 101, &seat));
        primary.settle(SelectionToken(2), 8, echo_behavior);
        assert_eq!(undecided_sources_for(&primary, &seat), vec![2]);

        // Focus returns: CLIPBOARD echo arrives first and latches Echoes.
        assert!(super::reconcile_selection_slots(
            &mut clipboard,
            &mut primary,
            Selection::Clipboard,
            &seat,
            Some(&echo(&[1])),
            &mut echo_behavior,
        ));
        assert_eq!(echo_behavior, Echoes);
        assert_eq!(current_token_for(&clipboard, &seat), Some(1));
        assert_eq!(
            undecided_sources_for(&primary, &seat),
            vec![2],
            "CLIPBOARD latch must not destroy PRIMARY's undecided source before PRIMARY's offer",
        );

        // Next event in the same enter batch: PRIMARY's own echo promotes source 2.
        assert!(super::reconcile_selection_slots(
            &mut clipboard,
            &mut primary,
            Selection::Primary,
            &seat,
            Some(&echo(&[2])),
            &mut echo_behavior,
        ));
        assert_eq!(current_token_for(&primary, &seat), Some(2));
        assert!(!primary.is_empty());

        // When PRIMARY was NOT echoed (empty/stale on enter), the subsequent
        // focus-enter sync settles it cleanly now that echo_behavior == Echoes.
        let mut un_echoed_primary = SelectionSlot::default();
        un_echoed_primary.pending.push(fixture.candidate_with_serial(
            SelectionToken(3),
            102,
            &seat,
        ));
        un_echoed_primary.settle(SelectionToken(3), 8, Unknown);
        un_echoed_primary.settle_undecided_on_seat(&seat, echo_behavior);
        assert!(un_echoed_primary.is_empty());
    }
}
