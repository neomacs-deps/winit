# Neomacs winit fork

This branch, `neomacs-0.31.0-beta.5`, starts at upstream
[`v0.31.0-beta.5`](https://github.com/rust-windowing/winit/releases/tag/v0.31.0-beta.5).
Neomacs pins an exact revision. The old beta.3 pin is preserved by
`neomacs-pin-0.31.0-beta.3`.

## Upstream replacements

- Wayland popup retirement uses upstream `0d0d0625` and `7f8ca80d` to drop
  pending compositor updates and suppress events for a retired window. The
  Neomacs `linux_wayland_native_menu_replacement_stress` row exercises
  replacement inside resize callbacks.
- X11 cursor hit testing uses upstream `35666a00`. X11 drag sessions use
  upstream `abae6d20` for enter/leave/drop state. The fork retains protocol
  handling for the drop source and timestamp, errors, completion and flushing.
- Wayland's upstream data-transfer API uses distinct drag and clipboard
  sessions. Winit owns the only `wl_data_device` per seat, including
  keyboard-only seats; applications read and write CLIPBOARD through Winit and
  do not bind a second device. `set_clipboard` and `clear_clipboard` own
  selection stores and disowns, and serve `wl_data_source.send` from Winit's
  non-blocking calloop writer. `ClipboardOffer` no longer hands out the
  `wl_data_offer`. Callers read `mime_types`, `seat()` as a `SeatKey` (the
  `wl_registry` global name, stable across independently bound `wl_seat`
  proxies), and initiate transfers with non-blocking `start_receive(mime, fd)`.
  The request is marshaled under the proxy lock and flushed on Winit's
  connection without blocking on the selection owner, so a retired offer is
  `ClipboardReceiveError::Retired` and not an empty selection while the caller
  drives pipe reading in its own poll loop. `clipboard_offer()` dispatches
  Winit's queue before it snapshots the selection, so an offer the compositor
  has already sent is never reported as missing.

## Other retained behavior

- Wayland stores minimum and maximum constraints in inner surface coordinates,
  adding decorations only to the requests sent to the compositor.
- X11 wakes when concurrent XCB users queue events, preserves XI2 continuous
  scroll units and physical device identity, and routes loss of an established
  X11 connection through the owned terminal policy.
- Windows supports opt-in Direct Manipulation precision touchpad panning with
  gesture reset tests, and names Ctrl+Alt command chords without changing
  composed AltGr input.
- AppKit wakes the main run loop after queueing closures during
  `BeforeWaiting` and checks borderless or non-resizable maximization without
  changing the style mask in a query.
- Android preserves named keys, publishes modifier transitions, and handles
  IME composition and input context transitions.

## Android named keys and modifiers

Android's character map can report LF for Enter. Preserve the named Enter
identity before Unicode lookup, keeping it distinct from an actual Ctrl-J.
The same rule applies to other named control keys. Publish each changed
Android modifier sample before its keyboard event, and clear modifiers when
focus is lost.

The Enter regression failed on a Redmi K20 Pro (Android 12), returning
`Character("\n")` instead of `Named(Enter)`. After the fix, all three Android
key translation tests passed on-device, including Ctrl-J distinction and
Ctrl+Shift modifier sampling. These are backend tests, not a claim that
Neomacs's complete Android input/IME integration is finished.

Run the tests with an Android NDK toolchain and an ADB runner configured:

```sh
cargo nextest run --target aarch64-linux-android -p winit-android \
  --features game-activity --lib -E 'test(/keycodes::tests/)' --test-threads 1
```
