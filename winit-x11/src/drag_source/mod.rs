//! Source side of XDND. The pointer grab ends on release; the selection
//! survives until the destination acknowledges the transfer with XdndFinished.

mod preview;

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit_core::cursor::CursorIcon;
use winit_core::data_transfer::{DataTransferId, DataTransferSend, SendData};
use winit_core::event_loop::{DndAction, DragIcon};
use winit_core::window::WindowId;
use x11_dl::{keysym, xinput2, xlib};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self as x, ConnectionExt, EventMask, GrabMode, GrabStatus, PropMode,
};
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{CURRENT_TIME, NONE};

use crate::atoms;
use crate::dnd::{SelectionType, action_atom, atom_action};
use crate::event_loop::{ActiveEventLoop, X11Error};
use crate::xdisplay::XConnection;

/// Bound the time we wait for a destination after button release.
/// A window that has gone away must not retain our selection indefinitely.
const FINISH_TIMEOUT: Duration = Duration::from_secs(2);
const XDND_VERSION: u32 = 5;

pub(crate) enum Handled {
    No,
    Yes,
    Finished(Completion),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Completion {
    Canceled,
    Dropped(Option<DndAction>),
}

impl Completion {
    fn from_peer(version: u32, success: bool, action: Option<DndAction>) -> Self {
        // Before XDND version 5 neither of the result fields is defined.
        // Reporting no action keeps the source from deleting the selection.
        if version < 5 {
            Self::Dropped(None)
        } else if success && action.is_some() {
            Self::Dropped(action)
        } else {
            Self::Canceled
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Target {
    window: x::Window,
    recipient: x::Window,
    version: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Motion {
    x: i16,
    y: i16,
    action: x::Atom,
    time: u32,
}

#[derive(Debug)]
enum Phase {
    Tracking,
    ReleasePending(Instant),
    Dropped(Instant),
}

#[derive(Debug)]
pub(crate) struct Source {
    conn: Arc<XConnection>,
    root: x::Window,
    pub(crate) window: x::Window,
    pub(crate) id: DataTransferId,
    data: Box<dyn DataTransferSend>,
    formats: Vec<x::Atom>,
    actions: Vec<x::Atom>,
    target: Option<Target>,
    accepted: Option<x::Atom>,
    pending_status: bool,
    next: Option<Motion>,
    pointer: u16,
    grabbed: bool,
    keyboard_grabbed: bool,
    phase: Phase,
    preview: Option<preview::Preview>,
    last: Option<Motion>,
}

impl Source {
    pub(crate) fn start(
        event_loop: &ActiveEventLoop,
        source: WindowId,
        data: Box<dyn DataTransferSend>,
        actions: &[DndAction],
        icon: Option<DragIcon>,
    ) -> Result<Self, X11Error> {
        let conn = &event_loop.xconn;
        let atoms = conn.atoms();
        let xcb = conn.xcb_connection();
        let window = source.into_raw() as x::Window;
        let actions: Vec<_> =
            actions.iter().filter_map(|action| action_atom(atoms, *action)).collect();
        let mut formats = Vec::new();
        data.for_each_available_type(&mut |ty| {
            if let Some(native) = ty.cast_ref::<SelectionType>() {
                formats.push(native.atom());
            } else {
                for name in [
                    atoms::UTF8_STRING,
                    atoms::TextPlainCharsetUtf8,
                    atoms::TextPlain,
                    atoms::TextUriList,
                    atoms::TextHtml,
                    atoms::ApplicationRtf,
                    atoms::ImagePng,
                    atoms::ImageJpeg,
                    atoms::ImageGif,
                    atoms::ImageWebp,
                    atoms::ImageBmp,
                    atoms::ImageSvg,
                    atoms::ImageTiff,
                    atoms::AudioOgg,
                    atoms::AudioWave,
                    atoms::AudioMpeg,
                ] {
                    let atom = atoms[name];
                    if ty.matches(&SelectionType::new(atoms, atom)) && !formats.contains(&atom) {
                        formats.push(atom);
                    }
                }
            }
            ControlFlow::Continue(())
        });
        if actions.is_empty() || formats.is_empty() {
            return Err(X11Error::UnexpectedNull("No supported XDND actions or data formats"));
        }

        let id = crate::dnd::next_transfer_id();
        let mut drag = Self {
            conn: conn.clone(),
            root: event_loop.root,
            window,
            id,
            data,
            formats,
            actions,
            target: None,
            accepted: None,
            pending_status: false,
            next: None,
            pointer: event_loop
                .drag_pointer
                .get()
                .ok_or(X11Error::UnexpectedNull("No XInput pointer press for drag"))?,
            grabbed: false,
            keyboard_grabbed: false,
            phase: Phase::Tracking,
            preview: None,
            last: None,
        };
        let pointer = xcb.query_pointer(window)?.reply()?;
        if !pointer.mask.contains(x::KeyButMask::BUTTON1) {
            return Err(X11Error::UnexpectedNull(
                "Starting an XDND drag requires a held pointer button",
            ));
        }
        drag.grab_pointer(None)?;
        drag.grabbed = true;
        let status = xcb
            .grab_keyboard(false, window, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?
            .reply()?
            .status;
        if status != GrabStatus::SUCCESS {
            return Err(X11Error::UnexpectedNull("Could not acquire the XDND keyboard grab"));
        }
        drag.keyboard_grabbed = true;
        xcb.set_selection_owner(window, atoms[atoms::XdndSelection], CURRENT_TIME)?.check()?;
        if xcb.get_selection_owner(atoms[atoms::XdndSelection])?.reply()?.owner != window {
            return Err(X11Error::UnexpectedNull("Could not own XdndSelection"));
        }
        xcb.change_property32(
            PropMode::REPLACE,
            window,
            atoms[atoms::XdndTypeList],
            x::AtomEnum::ATOM,
            &drag.formats,
        )?
        .check()?;
        xcb.change_property32(
            PropMode::REPLACE,
            window,
            atoms[atoms::XdndActionList],
            x::AtomEnum::ATOM,
            &drag.actions,
        )?
        .check()?;
        if let Some(icon) = icon {
            match preview::Preview::new(conn.clone(), icon, pointer.root_x, pointer.root_y) {
                Ok(preview) => drag.preview = Some(preview),
                Err(error) => tracing::warn!("Cannot show XDND drag image: {error}"),
            }
        }
        drag.motion(
            pointer.root_x,
            pointer.root_y,
            u16::from(pointer.mask) as u32,
            conn.timestamp(),
        )?;
        Ok(drag)
    }

    fn grab_pointer(&self, action: Option<x::Atom>) -> Result<(), X11Error> {
        let atoms = self.conn.atoms();
        let icon = match action {
            Some(atom) if atom == atoms[atoms::XdndActionMove] => CursorIcon::Move,
            Some(_) => CursorIcon::Copy,
            None => CursorIcon::NoDrop,
        };
        // Winit receives the initiating press through XI2. Replacing its
        // implicit grab with a core XGrabPointer fails with AlreadyGrabbed.
        let cursor = self.conn.cached_cursor(Some(icon)).unwrap_or(NONE);
        let status = self
            .conn
            .xcb_connection()
            .xinput_xi_grab_device(
                self.window,
                CURRENT_TIME,
                cursor,
                self.pointer,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                xinput::GrabOwner::NO_OWNER,
                &[u32::from(xinput::XIEventMask::MOTION | xinput::XIEventMask::BUTTON_RELEASE)],
            )?
            .reply()?
            .status;
        if status != GrabStatus::SUCCESS {
            return Err(X11Error::UnexpectedNull("Could not acquire the XDND pointer grab"));
        }
        Ok(())
    }

    pub(crate) fn pointer_event(
        &mut self,
        kind: i32,
        event: &xinput2::XIDeviceEvent,
    ) -> Result<Handled, X11Error> {
        if !self.grabbed || event.deviceid as u16 != self.pointer {
            return Ok(Handled::No);
        }
        if kind == xinput2::XI_Motion {
            self.motion(
                event.root_x as i16,
                event.root_y as i16,
                event.mods.effective as u32,
                event.time as u32,
            )?;
            Ok(Handled::Yes)
        } else if kind == xinput2::XI_ButtonRelease && event.detail == 1 {
            self.release(event.time as u32)
        } else {
            Ok(Handled::No)
        }
    }

    pub(crate) fn remaining(&self, now: Instant) -> Option<Duration> {
        match self.phase {
            Phase::Tracking => None,
            Phase::Dropped(deadline) | Phase::ReleasePending(deadline) => {
                Some(deadline.saturating_duration_since(now))
            },
        }
    }

    fn send(
        &self,
        target: Target,
        message: atoms::AtomName,
        data: [u32; 5],
    ) -> Result<(), X11Error> {
        self.conn
            .send_client_msg(
                target.window,
                target.recipient,
                self.conn.atoms()[message],
                None,
                data,
            )?
            .ignore_error();
        Ok(())
    }

    fn motion(&mut self, x: i16, y: i16, mask: u32, time: u32) -> Result<(), X11Error> {
        if !matches!(self.phase, Phase::Tracking) {
            return Ok(());
        }
        if let Some(preview) = &self.preview {
            preview.position(x, y)?;
        }
        let target = self.target_at(x, y)?;
        if target != self.target {
            if let Some(old) = self.target {
                self.send(old, atoms::XdndLeave, [self.window, 0, 0, 0, 0])?;
            }
            self.pending_status = false;
            self.next = None;
            if self.accepted.take().is_some() && self.grabbed {
                self.grab_pointer(None)?;
            }
            self.last = None;
            self.target = target;
            if let Some(target) = target {
                let mut enter = [
                    self.window,
                    target.version << 24 | u32::from(self.formats.len() > 3),
                    0,
                    0,
                    0,
                ];
                for (slot, atom) in enter[2..].iter_mut().zip(&self.formats) {
                    *slot = *atom;
                }
                self.send(target, atoms::XdndEnter, enter)?;
            }
        }
        let Some(target) = target else { return Ok(()) };
        let atoms = self.conn.atoms();
        let preferred = if mask & xlib::ControlMask != 0 {
            atoms[atoms::XdndActionCopy]
        } else if mask & xlib::ShiftMask != 0 || target.window == self.window {
            atoms[atoms::XdndActionMove]
        } else {
            self.actions[0]
        };
        let action = if self.actions.contains(&preferred) { preferred } else { self.actions[0] };
        let motion = Motion { x, y, time, action };
        if self.pending_status {
            self.next = Some(motion);
        } else {
            self.send_position(target, motion)?;
        }
        Ok(())
    }

    fn target_at(&self, x: i16, y: i16) -> Result<Option<Target>, X11Error> {
        let conn = self.conn.xcb_connection();
        let atoms = self.conn.atoms();
        let mut parent = self.root;
        // Descend through window-manager frames until a client advertises XDND.
        // translate_coordinates also honors the drag image's empty input shape.
        loop {
            let child = conn.translate_coordinates(self.root, parent, x, y)?.reply()?.child;
            if child == NONE || child == parent {
                return Ok(None);
            }
            let property = |window, property, ty| -> Result<Option<u32>, X11Error> {
                Ok(conn
                    .get_property(false, window, property, ty, 0, 1)?
                    .reply()?
                    .value32()
                    .and_then(|mut values| values.next()))
            };
            let proxy = property(child, atoms[atoms::XdndProxy], x::AtomEnum::WINDOW)?;
            let recipient = match proxy {
                Some(proxy)
                    if property(proxy, atoms[atoms::XdndProxy], x::AtomEnum::WINDOW)?
                        == Some(proxy) =>
                {
                    proxy
                },
                _ => child,
            };
            if let Some(version) =
                property(recipient, atoms[atoms::XdndAware], x::AtomEnum::ATOM)?.filter(|v| *v >= 3)
            {
                return Ok(Some(Target {
                    window: child,
                    recipient,
                    version: version.min(XDND_VERSION),
                }));
            }
            parent = child;
        }
    }

    fn send_position(&mut self, target: Target, motion: Motion) -> Result<(), X11Error> {
        let packed = (u32::from(motion.x as u16) << 16) | u32::from(motion.y as u16);
        self.send(target, atoms::XdndPosition, [
            self.window,
            0,
            packed,
            motion.time,
            motion.action,
        ])?;
        self.pending_status = true;
        self.last = Some(motion);
        self.conn.xcb_connection().flush()?;
        Ok(())
    }

    fn release(&mut self, time: u32) -> Result<Handled, X11Error> {
        self.ungrab();
        self.preview = None;
        let Some(target) = self.target else { return Ok(Handled::Finished(Completion::Canceled)) };
        if self.pending_status {
            self.phase = Phase::ReleasePending(Instant::now() + FINISH_TIMEOUT);
        } else if self.accepted.is_some() {
            self.send(target, atoms::XdndDrop, [self.window, 0, time, 0, 0])?;
            self.phase = Phase::Dropped(Instant::now() + FINISH_TIMEOUT);
        } else {
            return Ok(Handled::Finished(Completion::Canceled));
        }
        self.conn.xcb_connection().flush()?;
        Ok(Handled::Yes)
    }

    pub(crate) fn event(&mut self, event: &xlib::XEvent) -> Result<Handled, X11Error> {
        match event.get_type() {
            xlib::KeyPress | xlib::KeyRelease if self.keyboard_grabbed => {
                // SAFETY: XLookupKeysym takes a mutable pointer to an initialized copy of the key
                // event.
                let mut key = unsafe { event.key };
                // SAFETY: XLookupKeysym reads the initialized XKeyEvent copy.
                let sym = unsafe { (self.conn.xlib.XLookupKeysym)(&mut key, 0) } as u32;
                let pressed = event.get_type() == xlib::KeyPress;
                if pressed && sym == keysym::XK_Escape {
                    return Ok(Handled::Finished(Completion::Canceled));
                }
                let mask = match sym {
                    keysym::XK_Control_L | keysym::XK_Control_R => xlib::ControlMask,
                    keysym::XK_Shift_L | keysym::XK_Shift_R => xlib::ShiftMask,
                    _ => 0,
                };
                if mask != 0 {
                    self.motion(
                        key.x_root as i16,
                        key.y_root as i16,
                        if pressed { key.state | mask } else { key.state & !mask },
                        key.time as u32,
                    )?;
                }
            },
            xlib::ClientMessage => {
                // SAFETY: The event discriminator identifies XClientMessageEvent.
                let e = unsafe { event.client_message };
                let Some(target) = self.target else { return Ok(Handled::No) };
                if e.window as u32 != self.window
                    || e.format != 32
                    || e.data.get_long(0) as u32 != target.window
                {
                    return Ok(Handled::No);
                }
                let atoms = self.conn.atoms();
                let flags = e.data.get_long(1);
                let message = e.message_type as u32;
                if message == atoms[atoms::XdndStatus] && self.pending_status {
                    self.pending_status = false;
                    let action = e.data.get_long(4) as u32;
                    let accepted =
                        (flags & 1 != 0 && self.actions.contains(&action)).then_some(action);
                    if self.grabbed && self.accepted != accepted {
                        self.grab_pointer(accepted)?;
                    }
                    self.accepted = accepted;
                    if let Some(motion) = self.next.take() {
                        self.send_position(target, motion)?;
                    } else if matches!(self.phase, Phase::ReleasePending(_)) {
                        return self.release(self.last.map_or(CURRENT_TIME, |m| m.time));
                    }
                } else if message == atoms[atoms::XdndFinished]
                    && matches!(self.phase, Phase::Dropped(_))
                {
                    // Only version 5 confirms the outcome and action. Never
                    // delete the source based on an old, unqualified reply.
                    let atom = e.data.get_long(2) as u32;
                    let action =
                        self.actions.contains(&atom).then(|| atom_action(atoms, atom)).flatten();
                    return Ok(Handled::Finished(Completion::from_peer(
                        target.version,
                        flags & 1 != 0,
                        action,
                    )));
                } else {
                    return Ok(Handled::No);
                }
            },
            xlib::SelectionRequest => {
                // SAFETY: This is an XSelectionRequestEvent.
                let e = unsafe { event.selection_request };
                if e.owner as u32 != self.window
                    || e.selection as u32 != self.conn.atoms()[atoms::XdndSelection]
                {
                    return Ok(Handled::No);
                }
                self.serve(e)?;
            },
            xlib::SelectionClear => {
                // SAFETY: This is an XSelectionClearEvent.
                if unsafe { event.selection_clear }.selection as u32
                    != self.conn.atoms()[atoms::XdndSelection]
                {
                    return Ok(Handled::No);
                }
                return Ok(Handled::Finished(Completion::Canceled));
            },
            xlib::DestroyNotify => {
                // SAFETY: This is an XDestroyWindowEvent.
                let window = unsafe { event.destroy_window }.window as u32;
                if window == self.window
                    || self.target.is_some_and(|target| target.recipient == window)
                {
                    return Ok(Handled::Finished(Completion::Canceled));
                }
                return Ok(Handled::No);
            },
            _ => return Ok(Handled::No),
        }
        Ok(Handled::Yes)
    }

    fn serve(&self, event: xlib::XSelectionRequestEvent) -> Result<(), X11Error> {
        let conn = self.conn.xcb_connection();
        let atoms = self.conn.atoms();
        let target = event.target as u32;
        let property = if event.property == 0 { target } else { event.property as u32 };
        let requestor = event.requestor as u32;
        let mut delivered = false;
        if target == atoms[atoms::TARGETS] {
            let mut formats = self.formats.clone();
            formats.push(target);
            conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                x::AtomEnum::ATOM,
                &formats,
            )?
            .check()?;
            delivered = true;
        } else if let Some(data) = self
            .formats
            .iter()
            .find(|atom| **atom == target)
            .and_then(|atom| self.data.data_for_type(&SelectionType::new(atoms, *atom)))
        {
            let bytes = match data {
                SendData::String(s) => s.into_bytes(),
                SendData::Bytes(b) => b,
                SendData::Uris(uris) => uris.join("\r\n").into_bytes(),
                _ => Vec::new(),
            };
            // Split property writes at the server's request limit. Notify the
            // destination only once the entire property has been written.
            let chunk = conn.maximum_request_bytes().saturating_sub(32).max(1);
            conn.change_property8(PropMode::REPLACE, requestor, property, target, &[])?
                .ignore_error();
            for part in bytes.chunks(chunk) {
                conn.change_property8(PropMode::APPEND, requestor, property, target, part)?
                    .check()?;
            }
            delivered = true;
        }
        let reply = x::SelectionNotifyEvent {
            response_type: x::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: event.time as u32,
            requestor,
            selection: event.selection as u32,
            target,
            property: if delivered { property } else { NONE },
        };
        conn.send_event(false, requestor, EventMask::NO_EVENT, reply)?.ignore_error();
        conn.flush()?;
        Ok(())
    }

    fn ungrab(&mut self) {
        let conn = self.conn.xcb_connection();
        if std::mem::take(&mut self.grabbed) {
            if let Ok(cookie) = conn.xinput_xi_ungrab_device(CURRENT_TIME, self.pointer) {
                cookie.ignore_error();
            }
        }
        if std::mem::take(&mut self.keyboard_grabbed) {
            if let Ok(cookie) = conn.ungrab_keyboard(CURRENT_TIME) {
                cookie.ignore_error();
            }
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.ungrab();
        if let Some(target) = self.target.filter(|_| !matches!(self.phase, Phase::Dropped(_))) {
            if let Err(error) = self.send(target, atoms::XdndLeave, [self.window, 0, 0, 0, 0]) {
                tracing::debug!("XDND peer disappeared: {error}");
            }
        }
        let conn = self.conn.xcb_connection();
        let selection = self.conn.atoms()[atoms::XdndSelection];
        let owns_selection = conn
            .get_selection_owner(selection)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.owner == self.window);
        if owns_selection {
            if let Ok(cookie) = conn.set_selection_owner(NONE, selection, CURRENT_TIME) {
                cookie.ignore_error();
            }
        }
        if let Err(error) = conn.flush() {
            tracing::debug!("Could not flush XDND teardown: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_move_allows_source_deletion() {
        assert_eq!(
            Completion::from_peer(4, true, Some(DndAction::Move)),
            Completion::Dropped(None)
        );
        assert_eq!(Completion::from_peer(5, false, Some(DndAction::Move)), Completion::Canceled);
        assert_eq!(Completion::from_peer(5, true, None), Completion::Canceled);
        assert_eq!(
            Completion::from_peer(5, true, Some(DndAction::Move)),
            Completion::Dropped(Some(DndAction::Move))
        );
    }
}
