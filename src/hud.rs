//! Makes the Quick Write HUD behave under a Wayland compositor.
//!
//! The HUD is one transparent 508x590 window that shows either a status pill, which must never
//! take focus from the app being dictated into, or a card with a text field, which needs the
//! keyboard. As a regular window, tiling compositors would tile it. As an override-redirect
//! window they leave its geometry alone, and decide about focus once, when it is mapped, from
//! its `_NET_WM_WINDOW_TYPE`.
//!
//! Claude Desktop always shows the HUD without activating it and then asks for activation if it
//! is a card. So mapping is held back for a moment to learn which of the two it is.
//!
//! wlroots gives a focusable override-redirect window the Wayland keyboard focus but refuses it
//! the X11 input focus, so its keys would go nowhere. It does tolerate keyboard grabs, which is
//! how X11 menus work. While a card is open we hold such a grab and pass the key events on.
//!
//! KWin and Mutter never focus an override-redirect window, so there a card becomes a regular
//! window for as long as it is open. They place windows where they ask to be, and give the focus
//! back when it closes. They are recognized by not having the wlroots window list protocol.
//!
//! niri has no XWayland of its own. xwayland-satellite turns the HUD into a normal Wayland window
//! there, so it gets the app id [`APP_ID`] for a window rule to match, and a card is focused
//! through its toplevel.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use std::sync::atomic::Ordering;

use anyhow::{Context, Result};
use tracing::{debug, warn};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _, EventMask,
    GrabMode, KeyPressEvent, PropMode,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::state::SharedState;

/// How long to wait for an activation request before showing the HUD as a passive overlay.
const ACTIVATION_GRACE: Duration = Duration::from_millis(40);

/// Map and activation requests travel over different connections, so they can swap places.
const EARLY_ACTIVATION: Duration = Duration::from_millis(250);

/// `WM_CLASS` of the HUD, which becomes its Wayland app id where it has one.
pub const APP_ID: &str = "quick-land-hud";

const SHAPE_RECTANGLES: u8 = 1;
const SHAPE_MASK: u8 = 2;
const SHAPE_KIND_BOUNDING: u8 = 0;
const SHAPE_KIND_INPUT: u8 = 2;

#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum Visibility {
    #[default]
    Hidden,
    /// Map requested, waiting out [`ACTIVATION_GRACE`]. The number tells requests apart.
    Pending(u32),
    Shown {
        focusable: bool,
    },
}

/// Delivers a made-up X11 event to the client that owns a window.
pub type Deliver = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

struct Hud {
    client: u32,
    deliver: Deliver,
    visibility: Visibility,
    /// When activation was requested while still hidden
    activated_early: Option<Instant>,
    shape: Shape,
}

pub struct Huds {
    conn: RustConnection,
    root: u32,
    /// The HUD currently holding the keyboard, if any
    focused: Mutex<Option<u32>>,
    window_type: Atom,
    active_window: Atom,
    user_time: Atom,
    passive: Atom,
    focusable: Atom,
    windows: Mutex<HashMap<u32, Hud>>,
    generation: Mutex<u32>,
    shared: Arc<SharedState>,
}

impl Huds {
    pub fn connect(display: &str, shared: Arc<SharedState>) -> Result<Arc<Self>> {
        let (conn, screen) =
            RustConnection::connect(Some(display)).context("could not reach XWayland")?;
        let atom = |name: &str| -> Result<Atom> {
            Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let huds = Arc::new(Self {
            root: conn.setup().roots[screen].root,
            focused: Mutex::default(),
            window_type: atom("_NET_WM_WINDOW_TYPE")?,
            active_window: atom("_NET_ACTIVE_WINDOW")?,
            user_time: atom("_NET_WM_USER_TIME")?,
            passive: atom("_NET_WM_WINDOW_TYPE_NOTIFICATION")?,
            focusable: atom("_NET_WM_WINDOW_TYPE_NORMAL")?,
            conn,
            windows: Mutex::default(),
            generation: Mutex::default(),
            shared,
        });
        let this = Arc::clone(&huds);
        std::thread::Builder::new()
            .name("quick-land-hud".into())
            .spawn(move || {
                if let Err(e) = this.event_loop() {
                    debug!(error = %e, "HUD connection closed");
                }
            })?;
        Ok(huds)
    }

    fn event_loop(&self) -> Result<()> {
        loop {
            match self.conn.wait_for_event()? {
                Event::MapNotify(e) => self.take_keyboard(e.window)?,
                Event::KeyPress(e) | Event::KeyRelease(e) => self.forward_key(e),
                // Mostly requests about a HUD that has just been destroyed
                Event::Error(e) => debug!(error = ?e.error_kind, "HUD request failed"),
                _ => {}
            }
        }
    }

    fn cards_are_managed(&self) -> bool {
        !self.shared.has_toplevels.load(Ordering::Relaxed)
    }

    /// A card has appeared: route the keyboard to it.
    fn take_keyboard(&self, wid: u32) -> Result<()> {
        if self.cards_are_managed() {
            if self
                .windows
                .lock()
                .unwrap()
                .get(&wid)
                .is_some_and(|h| h.visibility == (Visibility::Shown { focusable: true }))
            {
                debug!("asking the window manager to focus the Quick Write card");
                const FROM_PAGER: u32 = 2;
                self.conn.send_event(
                    false,
                    self.root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    ClientMessageEvent::new(32, wid, self.active_window, [FROM_PAGER, 0, 0, 0, 0]),
                )?;
                self.conn.flush()?;
            }
            return Ok(());
        }
        let deliver = match self.windows.lock().unwrap().get(&wid) {
            Some(h) if h.visibility == (Visibility::Shown { focusable: true }) => {
                Arc::clone(&h.deliver)
            }
            _ => return Ok(()),
        };
        let status = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?
            .status;
        debug!(?status, "Quick Write card takes the keyboard");
        *self.focused.lock().unwrap() = Some(wid);
        deliver(focus_event(FOCUS_IN, wid));
        Ok(())
    }

    fn forward_key(&self, mut ev: KeyPressEvent) {
        let Some(wid) = *self.focused.lock().unwrap() else {
            return;
        };
        ev.event = wid;
        ev.child = x11rb::NONE;
        ev.same_screen = true;
        if let Some(hud) = self.windows.lock().unwrap().get(&wid) {
            let bytes: [u8; 32] = ev.into();
            (hud.deliver)(bytes.to_vec());
        }
    }

    /// Give the keyboard back, because the HUD is going away or the user moved on.
    pub fn release_keyboard(&self) {
        let Some(wid) = self.focused.lock().unwrap().take() else {
            return;
        };
        debug!("Quick Write card gives the keyboard back");
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.conn.flush();
        if let Some(hud) = self.windows.lock().unwrap().get(&wid) {
            (hud.deliver)(focus_event(FOCUS_OUT, wid));
        }
    }

    /// A mouse button went down somewhere; if that was outside the card, it loses the keyboard.
    pub fn clicked(&self) {
        let Some(wid) = *self.focused.lock().unwrap() else {
            return;
        };
        let inside = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|p| p.child == wid);
        if !inside {
            self.release_keyboard();
        }
    }

    /// Claude Desktop creates the HUD with this fixed size.
    pub fn is_hud_size(width: u16, height: u16) -> bool {
        (500..=520).contains(&width) && (580..=600).contains(&height)
    }

    pub fn created(&self, wid: u32, client: u32, pid: u32, deliver: Deliver) {
        if pid > 0 {
            self.shared.claude_pid.store(pid, Ordering::Relaxed);
        }
        let hud = Hud {
            client,
            deliver,
            visibility: Visibility::default(),
            activated_early: None,
            shape: Shape::default(),
        };
        self.windows.lock().unwrap().insert(wid, hud);
    }

    pub fn destroyed(&self, wid: u32) {
        self.unmapped(wid);
        self.windows.lock().unwrap().remove(&wid);
    }

    pub fn client_gone(&self, client: u32) {
        let focused = *self.focused.lock().unwrap();
        if let Some(wid) = focused
            && self
                .windows
                .lock()
                .unwrap()
                .get(&wid)
                .is_some_and(|h| h.client == client)
        {
            self.release_keyboard();
        }
        self.windows
            .lock()
            .unwrap()
            .retain(|_, h| h.client != client);
    }

    pub fn contains(&self, wid: u32) -> bool {
        self.windows.lock().unwrap().contains_key(&wid)
    }

    /// Take over a MapWindow request. Returns false if `wid` is not a HUD.
    pub fn map(self: &Arc<Self>, wid: u32) -> bool {
        let mut windows = self.windows.lock().unwrap();
        let Some(hud) = windows.get_mut(&wid) else {
            return false;
        };
        if hud.visibility != Visibility::Hidden {
            return true;
        }
        if hud
            .activated_early
            .take()
            .is_some_and(|t| t.elapsed() < EARLY_ACTIVATION)
        {
            hud.visibility = Visibility::Shown { focusable: true };
            self.show(wid, true, false);
            return true;
        }
        let generation = {
            let mut g = self.generation.lock().unwrap();
            *g = g.wrapping_add(1);
            *g
        };
        hud.visibility = Visibility::Pending(generation);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(ACTIVATION_GRACE).await;
            let mut windows = this.windows.lock().unwrap();
            if let Some(hud) = windows.get_mut(&wid)
                && hud.visibility == Visibility::Pending(generation)
            {
                hud.visibility = Visibility::Shown { focusable: false };
                this.show(wid, false, false);
            }
        });
        true
    }

    pub fn unmapped(&self, wid: u32) {
        if let Some(hud) = self.windows.lock().unwrap().get_mut(&wid) {
            hud.visibility = Visibility::Hidden;
            self.shared.card_open.store(false, Ordering::Relaxed);
        }
        if *self.focused.lock().unwrap() == Some(wid) {
            self.release_keyboard();
        }
    }

    /// Give the HUD keyboard focus. Returns false if `wid` is not a HUD.
    pub fn activate(&self, wid: u32) -> bool {
        let mut windows = self.windows.lock().unwrap();
        let Some(hud) = windows.get_mut(&wid) else {
            return false;
        };
        let remap = match hud.visibility {
            Visibility::Hidden => {
                hud.activated_early = Some(Instant::now());
                return true;
            }
            Visibility::Shown { focusable: true } => return true,
            Visibility::Pending(_) => false,
            // Focus is only decided on map, so a passive HUD has to be mapped again
            Visibility::Shown { focusable: false } => true,
        };
        hud.visibility = Visibility::Shown { focusable: true };
        self.show(wid, true, remap);
        true
    }

    fn show(&self, wid: u32, focusable: bool, remap: bool) {
        debug!(
            wid = format_args!("0x{wid:x}"),
            focusable, remap, "showing Quick Write HUD"
        );
        let kind = if focusable {
            self.focusable
        } else {
            self.passive
        };
        self.shared
            .card_wants_focus
            .store(focusable, Ordering::Relaxed);
        self.shared.card_open.store(focusable, Ordering::Relaxed);
        let managed = focusable && self.cards_are_managed();
        let run = || -> Result<()> {
            self.conn.change_window_attributes(
                wid,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )?;
            if remap {
                self.conn.unmap_window(wid)?;
            }
            self.conn.change_window_attributes(
                wid,
                &ChangeWindowAttributesAux::new().override_redirect(u32::from(!managed)),
            )?;
            if managed {
                // Electron sets this to 0, which means "never focus this window on its own"
                self.conn.delete_property(wid, self.user_time)?;
            }
            self.conn.change_property32(
                PropMode::REPLACE,
                wid,
                self.window_type,
                AtomEnum::ATOM,
                &[kind],
            )?;
            self.conn.change_property8(
                PropMode::REPLACE,
                wid,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                format!("{APP_ID}\0{APP_ID}\0").as_bytes(),
            )?;
            self.conn.map_window(wid)?;
            self.conn.flush()?;
            Ok(())
        };
        if let Err(e) = run() {
            warn!(error = %e, "could not show the Quick Write HUD");
        }
    }

    /// Rewrite a SHAPE request for a HUD window; `None` forwards it unchanged.
    pub fn translate_shape(&self, wid: u32, pkt: &[u8]) -> Option<ShapeRequest> {
        self.windows
            .lock()
            .unwrap()
            .get_mut(&wid)?
            .shape
            .translate(pkt)
    }
}

const FOCUS_IN: u8 = 9;
const FOCUS_OUT: u8 = 10;

fn focus_event(kind: u8, wid: u32) -> Vec<u8> {
    const NOTIFY_NONLINEAR: u8 = 3;
    let mut e = vec![0u8; 32];
    e[0] = kind;
    e[1] = NOTIFY_NONLINEAR;
    e[4..8].copy_from_slice(&wid.to_le_bytes());
    e
}

#[derive(Debug, PartialEq)]
pub enum ShapeRequest {
    Send(Vec<u8>),
    Drop,
}

/// Rootless XWayland paints everything outside a window's bounding shape black instead of
/// leaving it out. The HUD is transparent there anyway, so its bounding shape is only used to
/// decide where it takes clicks.
#[derive(Default)]
struct Shape {
    /// The last bounding-shape request, rewritten to set the input shape
    clickable: Option<Vec<u8>>,
    ignores_mouse: bool,
}

impl Shape {
    fn translate(&mut self, pkt: &[u8]) -> Option<ShapeRequest> {
        let (minor, kind) = (*pkt.get(1)?, *pkt.get(5)?);
        if !matches!(minor, SHAPE_RECTANGLES | SHAPE_MASK) {
            return None;
        }
        match kind {
            SHAPE_KIND_BOUNDING => {
                let mut input = pkt.to_vec();
                input[5] = SHAPE_KIND_INPUT;
                self.clickable = Some(input.clone());
                Some(if self.ignores_mouse {
                    ShapeRequest::Drop
                } else {
                    ShapeRequest::Send(input)
                })
            }
            SHAPE_KIND_INPUT => {
                // Electron ignores the mouse by shrinking the input shape to one pixel
                let size = |r: &[u8], at: usize| u16::from_le_bytes([r[at], r[at + 1]]);
                self.ignores_mouse = minor == SHAPE_RECTANGLES
                    && pkt
                        .get(16..)
                        .unwrap_or_default()
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .all(|r| size(r, 4) <= 1 && size(r, 6) <= 1);
                if self.ignores_mouse {
                    None
                } else {
                    self.clickable.clone().map(ShapeRequest::Send)
                }
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounding_shape_becomes_the_click_region() {
        let request = |kind: u8, w: u16, h: u16| {
            let mut p = vec![0u8; 24];
            p[1] = SHAPE_RECTANGLES;
            p[5] = kind;
            p[20..22].copy_from_slice(&w.to_le_bytes());
            p[22..24].copy_from_slice(&h.to_le_bytes());
            p
        };
        let mut shape = Shape::default();
        let bounding = request(SHAPE_KIND_BOUNDING, 420, 100);
        let clickable = || ShapeRequest::Send(request(SHAPE_KIND_INPUT, 420, 100));
        assert_eq!(shape.translate(&bounding), Some(clickable()));
        // Click-through passes unchanged and survives a resize
        assert_eq!(shape.translate(&request(SHAPE_KIND_INPUT, 1, 1)), None);
        assert_eq!(shape.translate(&bounding), Some(ShapeRequest::Drop));
        // Interactive again: only the visible part takes clicks
        let whole = request(SHAPE_KIND_INPUT, 508, 590);
        assert_eq!(shape.translate(&whole), Some(clickable()));
    }
}
