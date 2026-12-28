//! Keeps Claude Desktop's clipboard and the Wayland clipboard in sync.
//!
//! wlroots only lets an XWayland client read or write the clipboard while an XWayland window
//! has focus. Quick Write works on *other* windows, so its text would never reach a native
//! Wayland app, and restoring the previous clipboard afterwards would wipe it.
//!
//! The proxy therefore renames the `CLIPBOARD` atom for Claude Desktop only (see
//! [`Names`]). Claude Desktop still speaks plain ICCCM to XWayland, but on a
//! selection the compositor does not know about, and this module is the clipboard manager that
//! mirrors that selection to and from `zwlr_data_control_v1`.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::Event;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property,
    SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, SelectionRequestEvent, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::state::{SharedState, Waker, WlCmd};

/// Names private to one quick-land instance, so that several can share an XWayland server.
pub struct Names {
    /// Replaces `CLIPBOARD` in Claude Desktop's InternAtom requests, hence the same length
    pub selection: [u8; 9],
    /// Marks clipboard contents we published ourselves, so they are not mirrored back
    pub own_mime: String,
}

impl Names {
    pub fn new(display_num: u32) -> Self {
        let id = display_num % 1000;
        let mut selection = *b"QLCLIP000";
        selection[6..].copy_from_slice(format!("{id:03}").as_bytes());
        Self {
            selection,
            own_mime: format!("application/x-quick-land-{id}"),
        }
    }
}

/// Every name under which clients ask for plain text.
const TEXT_NAMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

const OWNER_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Format {
    pub name: String,
    pub data: Arc<Vec<u8>>,
}

/// All the formats a plain-text clipboard should offer.
pub fn text_formats(text: Vec<u8>) -> Vec<Format> {
    let data = Arc::new(text);
    TEXT_NAMES
        .iter()
        .map(|n| Format {
            name: n.to_string(),
            data: Arc::clone(&data),
        })
        .collect()
}

/// What the Wayland thread tells this module.
pub enum FromWayland {
    /// Another application owns the clipboard and offers these MIME types.
    Offer(Vec<String>),
    Cleared,
}

struct Atoms {
    selection: Atom,
    targets: Atom,
    timestamp: Atom,
    incr: Atom,
    utf8: Atom,
    property: Atom,
}

struct Bridge {
    conn: RustConnection,
    window: u32,
    atoms: Atoms,
    shared: Arc<SharedState>,
    /// Events that arrived while waiting for a selection transfer
    deferred: VecDeque<Event>,
    /// Target atom -> MIME type to request from the Wayland owner
    offered: Vec<(Atom, String)>,
    names: HashMap<Atom, String>,
}

/// Connect to the real XWayland and start mirroring on a background thread.
pub fn spawn(
    display: &str,
    names: &Names,
    shared: Arc<SharedState>,
    from_wayland: Receiver<FromWayland>,
    wake: Arc<Waker>,
) -> Result<()> {
    let (conn, screen) = RustConnection::connect(Some(display))
        .context("clipboard bridge could not reach XWayland")?;
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id()?;
    conn.create_window(
        0,
        window,
        root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE)
            .override_redirect(1),
    )?;
    let intern = |name: &[u8]| -> Result<Atom> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
    let atoms = Atoms {
        selection: intern(&names.selection)?,
        targets: intern(b"TARGETS")?,
        timestamp: intern(b"TIMESTAMP")?,
        incr: intern(b"INCR")?,
        utf8: intern(b"UTF8_STRING")?,
        property: intern(b"QUICK_LAND_TRANSFER")?,
    };
    conn.xfixes_query_version(5, 0)?.reply()?;
    conn.xfixes_select_selection_input(
        window,
        atoms.selection,
        SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE,
    )?;
    conn.sync()?;

    let mut bridge = Bridge {
        conn,
        window,
        atoms,
        shared,
        deferred: VecDeque::new(),
        offered: Vec::new(),
        names: HashMap::new(),
    };
    std::thread::Builder::new()
        .name("quick-land-clip".into())
        .spawn(move || {
            if let Err(e) = bridge.run(&from_wayland, &wake) {
                warn!(error = %e, "clipboard bridge stopped");
            }
        })?;
    info!("clipboard bridge active");
    Ok(())
}

impl Bridge {
    fn run(&mut self, from_wayland: &Receiver<FromWayland>, wake: &Waker) -> Result<()> {
        loop {
            while let Ok(msg) = from_wayland.try_recv() {
                self.wayland_changed(msg)?;
            }
            while let Some(ev) = self.next_queued()? {
                // One misbehaving client must not take the clipboard down
                if let Err(e) = self.handle(ev) {
                    if e.downcast_ref::<x11rb::errors::ConnectionError>().is_some() {
                        return Err(e);
                    }
                    debug!(error = %e, "clipboard transfer failed");
                }
            }
            self.conn.flush()?;
            wake.wait(self.conn.stream().as_fd(), None);
        }
    }

    fn next_queued(&mut self) -> Result<Option<Event>> {
        if let Some(ev) = self.deferred.pop_front() {
            return Ok(Some(ev));
        }
        Ok(self.conn.poll_for_event()?)
    }

    fn handle(&mut self, ev: Event) -> Result<()> {
        match ev {
            Event::XfixesSelectionNotify(e) if e.selection == self.atoms.selection => {
                if e.owner == x11rb::NONE {
                    self.shared.wl.send(WlCmd::ClearClipboard);
                } else if e.owner != self.window {
                    self.offered.clear();
                    let formats = self.fetch_all()?;
                    debug!(
                        formats = %formats.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", "),
                        "Claude Desktop set the clipboard"
                    );
                    if !formats.is_empty() {
                        self.shared.wl.send(WlCmd::SetClipboard(formats));
                    }
                }
            }
            Event::SelectionRequest(req) => self.serve(&req)?,
            _ => {}
        }
        Ok(())
    }

    /// Something else took the Wayland clipboard: offer it to Claude Desktop.
    fn wayland_changed(&mut self, msg: FromWayland) -> Result<()> {
        self.offered.clear();
        let owner = match msg {
            FromWayland::Offer(mimes) => {
                if let Some(text) = TEXT_NAMES.iter().find(|n| mimes.iter().any(|m| m == *n)) {
                    self.offered.push((self.atoms.utf8, text.to_string()));
                }
                for mime in mimes {
                    let atom = self.conn.intern_atom(false, mime.as_bytes())?.reply()?.atom;
                    if !self.offered.iter().any(|(a, _)| *a == atom) {
                        self.offered.push((atom, mime));
                    }
                }
                self.window
            }
            FromWayland::Cleared => x11rb::NONE,
        };
        self.conn
            .set_selection_owner(owner, self.atoms.selection, x11rb::CURRENT_TIME)?;
        Ok(())
    }

    /// Answer a ConvertSelection from Claude Desktop with data from the Wayland clipboard.
    fn serve(&mut self, req: &SelectionRequestEvent) -> Result<()> {
        let property = if req.property == x11rb::NONE {
            req.target
        } else {
            req.property
        };
        let served = if req.target == self.atoms.targets {
            let mut list = vec![self.atoms.targets, self.atoms.timestamp];
            list.extend(self.offered.iter().map(|(a, _)| *a));
            self.conn.change_property32(
                PropMode::REPLACE,
                req.requestor,
                property,
                AtomEnum::ATOM,
                &list,
            )?;
            true
        } else if req.target == self.atoms.timestamp {
            self.conn.change_property32(
                PropMode::REPLACE,
                req.requestor,
                property,
                AtomEnum::INTEGER,
                &[req.time],
            )?;
            true
        } else {
            let mime = self
                .offered
                .iter()
                .find(|(a, _)| *a == req.target)
                .map(|(_, m)| m.clone());
            match mime.and_then(|m| self.read_wayland(m)) {
                Some(data) if data.len() + 64 < self.conn.maximum_request_bytes() => {
                    self.conn.change_property8(
                        PropMode::REPLACE,
                        req.requestor,
                        property,
                        req.target,
                        &data,
                    )?;
                    true
                }
                _ => false,
            }
        };
        self.conn.send_event(
            false,
            req.requestor,
            EventMask::NO_EVENT,
            SelectionNotifyEvent {
                response_type: SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property: if served { property } else { x11rb::NONE },
            },
        )?;
        Ok(())
    }

    fn read_wayland(&self, mime: String) -> Option<Vec<u8>> {
        let (reply, fd) = channel();
        self.shared.wl.send(WlCmd::ReadClipboard { mime, reply });
        read_pipe(fd.recv_timeout(OWNER_TIMEOUT).ok()?)
    }

    /// Copy everything the current owner offers. Doing it up front means the text stays
    /// available even though the native module drops ownership right after pasting.
    fn fetch_all(&mut self) -> Result<Vec<Format>> {
        let raw = self.convert(self.atoms.targets)?;
        let targets: Vec<Atom> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let mut formats: Vec<Format> = Vec::new();
        for target in targets {
            let name = self.atom_name(target)?;
            if matches!(
                name.as_str(),
                "TARGETS" | "MULTIPLE" | "TIMESTAMP" | "SAVE_TARGETS" | "DELETE" | "INCR"
            ) || formats.iter().any(|f| f.name == name)
            {
                continue;
            }
            let is_text = TEXT_NAMES.contains(&name.as_str());
            // STRING and TEXT may be Latin-1; the UTF-8 names always come along with them
            if matches!(name.as_str(), "STRING" | "TEXT") {
                continue;
            }
            let Ok(data) = self.convert(target) else {
                continue;
            };
            if is_text {
                formats.retain(|f| !TEXT_NAMES.contains(&f.name.as_str()));
                formats.extend(text_formats(data));
            } else {
                formats.push(Format {
                    name,
                    data: Arc::new(data),
                });
            }
        }
        Ok(formats)
    }

    fn atom_name(&mut self, atom: Atom) -> Result<String> {
        if let Some(n) = self.names.get(&atom) {
            return Ok(n.clone());
        }
        let name =
            String::from_utf8_lossy(&self.conn.get_atom_name(atom)?.reply()?.name).into_owned();
        self.names.insert(atom, name.clone());
        Ok(name)
    }

    /// ICCCM ConvertSelection, including INCR transfers.
    fn convert(&mut self, target: Atom) -> Result<Vec<u8>> {
        let (window, property) = (self.window, self.atoms.property);
        self.conn.delete_property(window, property)?;
        self.conn.convert_selection(
            window,
            self.atoms.selection,
            target,
            property,
            x11rb::CURRENT_TIME,
        )?;
        let answered = self.wait_for(|ev| match ev {
            Event::SelectionNotify(e) if e.requestor == window && e.target == target => {
                Some(e.property != x11rb::NONE)
            }
            _ => None,
        })?;
        if !answered {
            bail!("clipboard owner refused a format");
        }
        let (kind, data) = self.take_property()?;
        if kind != self.atoms.incr {
            return Ok(data);
        }
        let mut whole = Vec::new();
        loop {
            self.wait_for(|ev| match ev {
                Event::PropertyNotify(e)
                    if e.window == window
                        && e.atom == property
                        && e.state == Property::NEW_VALUE =>
                {
                    Some(())
                }
                _ => None,
            })?;
            let (_, chunk) = self.take_property()?;
            if chunk.is_empty() {
                return Ok(whole);
            }
            whole.extend_from_slice(&chunk);
            if whole.len() > MAX_BYTES {
                bail!("clipboard contents are too large");
            }
        }
    }

    fn take_property(&self) -> Result<(Atom, Vec<u8>)> {
        let r = self
            .conn
            .get_property(
                true,
                self.window,
                self.atoms.property,
                AtomEnum::ANY,
                0,
                (MAX_BYTES / 4) as u32,
            )?
            .reply()?;
        Ok((r.type_, r.value))
    }

    fn wait_for<T>(&mut self, mut pick: impl FnMut(&Event) -> Option<T>) -> Result<T> {
        let deadline = Instant::now() + OWNER_TIMEOUT;
        self.conn.flush()?;
        loop {
            while let Some(ev) = self.conn.poll_for_event()? {
                if let Some(v) = pick(&ev) {
                    return Ok(v);
                }
                if !matches!(ev, Event::PropertyNotify(_)) {
                    self.deferred.push_back(ev);
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("clipboard owner did not answer");
            }
            poll_in(&[self.conn.stream().as_fd().as_raw_fd()], Some(left));
        }
    }
}

/// Wait until any of `fds` is readable.
pub fn poll_in(fds: &[i32], timeout: Option<Duration>) {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let ms = timeout.map_or(-1, |t| t.as_millis().clamp(1, i32::MAX as u128) as i32);
    unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ms) };
}

/// Read a clipboard pipe to the end, giving up if the other side stalls.
fn read_pipe(fd: OwnedFd) -> Option<Vec<u8>> {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut file = std::fs::File::from(fd);
    let mut data = Vec::new();
    let mut buf = [0u8; 65536];
    loop {
        let ready = unsafe { libc::poll(&mut pfd, 1, OWNER_TIMEOUT.as_millis() as i32) };
        if ready <= 0 {
            return None;
        }
        match file.read(&mut buf) {
            Ok(0) => return Some(data),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if data.len() > MAX_BYTES {
            return None;
        }
    }
}
