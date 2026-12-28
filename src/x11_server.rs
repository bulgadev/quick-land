//! Minimal virtual X11 server speaking the exact subset of Core X11, XInput2, XTEST,
//! XKEYBOARD, EWMH, and ICCCM Clipboard Selection required by Claude Desktop's Quick Write.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tracing::{debug, info, trace, warn};

use crate::clipboard::text_formats;
use crate::keymap::keysyms_for_x11_keycode;
use crate::socket::DisplaySocket;
use crate::state::{InputEvent, SharedState, WlCmd};

pub const ROOT_WINDOW: u32 = 0x0000_0426;
const CLIPBOARD_BRIDGE_WINDOW: u32 = 0x0000_0427;
const ROOT_VISUAL: u32 = 0x0000_0021;
const DEFAULT_COLORMAP: u32 = 0x0000_0020;

const EXT_XINPUT_MAJOR: u8 = 131;
const EXT_XINPUT_FIRST_EVENT: u8 = 64;
const EXT_XINPUT_FIRST_ERROR: u8 = 128;

const EXT_XTEST_MAJOR: u8 = 132;
const EXT_XKEYBOARD_MAJOR: u8 = 135;

// Predefined X11 atoms
const ATOM_CARDINAL: u32 = 6;
const ATOM_STRING: u32 = 31;
const ATOM_WINDOW: u32 = 33;
const ATOM_WM_NAME: u32 = 39;
const ATOM_WM_CLASS: u32 = 67;

struct AtomTable {
    by_name: HashMap<String, u32>,
    by_id: HashMap<u32, String>,
    next_id: u32,
}

impl AtomTable {
    fn new() -> Self {
        let mut t = Self {
            by_name: HashMap::new(),
            by_id: HashMap::new(),
            next_id: 200,
        };
        for (id, name) in [
            (1, "PRIMARY"),
            (2, "SECONDARY"),
            (4, "ATOM"),
            (6, "CARDINAL"),
            (19, "PIXMAP"),
            (31, "STRING"),
            (33, "WINDOW"),
            (39, "WM_NAME"),
            (67, "WM_CLASS"),
            (68, "WM_TRANSIENT_FOR"),
        ] {
            t.by_name.insert(name.to_string(), id);
            t.by_id.insert(id, name.to_string());
        }
        // Pre-intern common atoms so we know their IDs
        for name in [
            "_NET_ACTIVE_WINDOW",
            "_NET_WM_PID",
            "_NET_WM_NAME",
            "_NET_WORKAREA",
            "_GTK_APPLICATION_ID",
            "UTF8_STRING",
            "CLIPBOARD",
            "TARGETS",
            "QUICKLAND_CLIP",
            "x-kde-passwordManagerHint",
            "ClaudePastedText",
        ] {
            t.intern(name, false);
        }
        t
    }

    fn intern(&mut self, name: &str, only_if_exists: bool) -> u32 {
        if let Some(&id) = self.by_name.get(name) {
            return id;
        }
        if only_if_exists {
            return 0;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.by_name.insert(name.to_string(), id);
        self.by_id.insert(id, name.to_string());
        id
    }

    fn name(&self, id: u32) -> Option<&str> {
        self.by_id.get(&id).map(|s| s.as_str())
    }
}

/// (type, format, data)
type Property = (u32, u8, Vec<u8>);

struct ServerGlobals {
    atoms: RwLock<AtomTable>,
    selections: RwLock<HashMap<u32, u32>>, // selection_atom -> owner_win
    properties: RwLock<HashMap<(u32, u32), Property>>, // keyed by (window, property)
    next_client_id: AtomicU32,
}

impl ServerGlobals {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            atoms: RwLock::new(AtomTable::new()),
            selections: RwLock::new(HashMap::new()),
            properties: RwLock::new(HashMap::new()),
            next_client_id: AtomicU32::new(1),
        })
    }

    fn atom(&self, name: &str) -> u32 {
        self.atoms
            .read()
            .unwrap()
            .by_name
            .get(name)
            .copied()
            .unwrap_or(0)
    }
}

pub struct VirtualX11Server {
    pub display_num: u32,
    socket: DisplaySocket,
    shared: Arc<SharedState>,
    globals: Arc<ServerGlobals>,
}

impl VirtualX11Server {
    pub fn bind(shared: Arc<SharedState>, preferred_display: Option<u32>) -> Result<Self> {
        let socket = DisplaySocket::bind(preferred_display, None)?;
        info!(display = %format!(":{}", socket.display_num), "virtual X11 bridge listening");
        Ok(Self {
            display_num: socket.display_num,
            socket,
            shared,
            globals: ServerGlobals::new(),
        })
    }

    pub fn display_env(&self) -> String {
        format!(":{}", self.display_num)
    }

    pub async fn serve(self) -> Result<()> {
        loop {
            let stream = self.socket.accept().await?;
            let cid = self.globals.next_client_id.fetch_add(1, Ordering::Relaxed);
            let shared = Arc::clone(&self.shared);
            let globals = Arc::clone(&self.globals);
            tokio::spawn(async move {
                if let Err(e) = handle_client(stream, cid, shared, globals).await {
                    debug!(client = cid, error = %e, "X11 client disconnected");
                }
            });
        }
    }
}

#[derive(Default)]
struct ClientEventState {
    xi_raw_key_press: bool,
    xi_raw_key_release: bool,
    xi_raw_button_press: bool,
    xi_raw_button_release: bool,
    grabbed_keys: HashSet<u8>, // X11 keycodes grabbed via GrabKey
}

async fn handle_client(
    stream: UnixStream,
    cid: u32,
    shared: Arc<SharedState>,
    globals: Arc<ServerGlobals>,
) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();

    // 1. Read X11 connection setup (12-byte header)
    let mut setup_hdr = [0u8; 12];
    reader.read_exact(&mut setup_hdr).await?;
    let _byte_order = setup_hdr[0]; // 'l' (0x6c) on x86_64/arm64 Linux
    let auth_name_len = u16::from_le_bytes([setup_hdr[6], setup_hdr[7]]) as usize;
    let auth_data_len = u16::from_le_bytes([setup_hdr[8], setup_hdr[9]]) as usize;
    let pad_auth = pad4(auth_name_len) + pad4(auth_data_len);
    if pad_auth > 0 {
        let mut discard = vec![0u8; pad_auth];
        reader.read_exact(&mut discard).await?;
    }

    // 2. Send SetupSuccess
    let screen = *shared.screen.read().unwrap();
    let setup_reply = build_setup_reply(cid, screen.width, screen.height);
    writer.write_all(&setup_reply).await?;
    debug!(client = cid, "X11 client connected");

    // Channel for outbound replies + async events to this client
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let write_task = tokio::spawn(async move {
        while let Some(pkt) = out_rx.recv().await {
            if writer.write_all(&pkt).await.is_err() {
                break;
            }
        }
    });

    let ev_state = Arc::new(RwLock::new(ClientEventState::default()));
    let seq_atomic = Arc::new(AtomicU32::new(0));

    // Forward global evdev events as XInput2 GE_Generic and grabbed Core KeyPress/KeyRelease
    let mut input_rx = shared.input_tx.subscribe();
    let ev_state_fwd = Arc::clone(&ev_state);
    let out_tx_fwd = out_tx.clone();
    let seq_fwd = Arc::clone(&seq_atomic);
    let shared_fwd = Arc::clone(&shared);
    let event_task = tokio::spawn(async move {
        loop {
            match input_rx.recv().await {
                Ok(ev) => {
                    let st = ev_state_fwd.read().unwrap();
                    let seq = seq_fwd.load(Ordering::Relaxed) as u16;
                    match ev {
                        InputEvent::Key {
                            evdev_code,
                            pressed,
                            repeat,
                            time_ms,
                        } => {
                            let x11_kc = (evdev_code + 8) as u8;
                            // Grabbed key -> Core KeyPress(2) / KeyRelease(3)
                            if st.grabbed_keys.contains(&x11_kc) && !repeat {
                                let mods = shared_fwd.modifier_mask.load(Ordering::Relaxed);
                                let pkt = build_core_key_event(pressed, x11_kc, seq, time_ms, mods);
                                let _ = out_tx_fwd.send(pkt);
                            }
                            // XInput2 XI_RawKeyPress(13) / XI_RawKeyRelease(14)
                            if (pressed && st.xi_raw_key_press)
                                || (!pressed && st.xi_raw_key_release)
                            {
                                let evtype: u16 = if pressed { 13 } else { 14 };
                                let flags: u32 = if repeat { 0x0001_0000 } else { 0 };
                                let pkt = build_xi_raw_event(
                                    evtype,
                                    3,
                                    time_ms,
                                    x11_kc as u32,
                                    flags,
                                    seq,
                                );
                                let _ = out_tx_fwd.send(pkt);
                            }
                        }
                        InputEvent::Button {
                            button,
                            pressed,
                            time_ms,
                        } => {
                            if (pressed && st.xi_raw_button_press)
                                || (!pressed && st.xi_raw_button_release)
                            {
                                let evtype: u16 = if pressed { 15 } else { 16 };
                                let pkt =
                                    build_xi_raw_event(evtype, 2, time_ms, button as u32, 0, seq);
                                let _ = out_tx_fwd.send(pkt);
                            }
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    // 3. Main request loop
    let mut seq: u16 = 0;
    let mut req_hdr = [0u8; 4];
    loop {
        if reader.read_exact(&mut req_hdr).await.is_err() {
            break;
        }
        let op = req_hdr[0];
        let sub = req_hdr[1];
        let mut req_words = u16::from_le_bytes([req_hdr[2], req_hdr[3]]) as usize;
        let body: Vec<u8> = if req_words == 0 {
            // BigRequests (not expected, but handle safely)
            let mut ext_len = [0u8; 4];
            reader.read_exact(&mut ext_len).await?;
            req_words = u32::from_le_bytes(ext_len) as usize;
            let mut b = vec![0u8; req_words.saturating_sub(2) * 4];
            reader.read_exact(&mut b).await?;
            b
        } else {
            let mut b = vec![0u8; req_words.saturating_sub(1) * 4];
            reader.read_exact(&mut b).await?;
            b
        };

        seq = seq.wrapping_add(1);
        seq_atomic.store(seq as u32, Ordering::Relaxed);

        match op {
            // No-op window/server lifecycle requests
            1 | 2 | 4 | 8 | 10 | 12 | 36 | 37 | 42 | 127 => {
                trace!(client = cid, seq, op, "X11 no-op request");
            }
            3 => {
                // GetWindowAttributes
                let mut r = vec![0u8; 44];
                r[0] = 1;
                r[1] = 0; // backing_store
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 4, 3); // extra 12 bytes
                put_u32(&mut r, 8, ROOT_VISUAL);
                put_u16(&mut r, 12, 1); // InputOutput
                r[26] = 2; // IsViewable
                put_u32(&mut r, 28, DEFAULT_COLORMAP);
                let _ = out_tx.send(r);
            }
            14 => {
                // GetGeometry
                let drawable = get_u32(&body, 0);
                let scr = *shared.screen.read().unwrap();
                let active = shared.active.read().unwrap().clone();
                let (x, y, w, h) = if drawable == ROOT_WINDOW {
                    (0i16, 0i16, scr.width, scr.height)
                } else {
                    (
                        active.bounds.x,
                        active.bounds.y,
                        active.bounds.width.max(1),
                        active.bounds.height.max(1),
                    )
                };
                let mut r = vec![0u8; 32];
                r[0] = 1;
                r[1] = 24; // depth
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 8, ROOT_WINDOW);
                put_i16(&mut r, 12, x);
                put_i16(&mut r, 14, y);
                put_u16(&mut r, 16, w);
                put_u16(&mut r, 18, h);
                let _ = out_tx.send(r);
            }
            15 => {
                // QueryTree
                let win = get_u32(&body, 0);
                let active_xid = shared.active.read().unwrap().xid;
                let children: Vec<u32> = if win == ROOT_WINDOW && active_xid != 0 {
                    vec![active_xid]
                } else {
                    vec![]
                };
                let mut r = vec![0u8; 32 + children.len() * 4];
                r[0] = 1;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 4, children.len() as u32);
                put_u32(&mut r, 8, ROOT_WINDOW);
                put_u32(&mut r, 12, if win == ROOT_WINDOW { 0 } else { ROOT_WINDOW });
                put_u16(&mut r, 16, children.len() as u16);
                for (i, &c) in children.iter().enumerate() {
                    put_u32(&mut r, 32 + i * 4, c);
                }
                let _ = out_tx.send(r);
            }
            16 => {
                // InternAtom
                let only_if_exists = sub != 0;
                let nlen = get_u16(&body, 0) as usize;
                let name =
                    String::from_utf8_lossy(&body[4..4 + nlen.min(body.len().saturating_sub(4))]);
                let id = globals.atoms.write().unwrap().intern(&name, only_if_exists);
                trace!(client = cid, atom = %name, id, "InternAtom");
                let mut r = vec![0u8; 32];
                r[0] = 1;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 8, id);
                let _ = out_tx.send(r);
            }
            17 => {
                // GetAtomName
                let atom_id = get_u32(&body, 0);
                let name = globals
                    .atoms
                    .read()
                    .unwrap()
                    .name(atom_id)
                    .unwrap_or("")
                    .to_string();
                let bytes = name.as_bytes();
                let padded = pad4(bytes.len());
                let mut r = vec![0u8; 32 + padded];
                r[0] = 1;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 4, (padded / 4) as u32);
                put_u16(&mut r, 8, bytes.len() as u16);
                r[32..32 + bytes.len()].copy_from_slice(bytes);
                let _ = out_tx.send(r);
            }
            18 => {
                // ChangeProperty
                let win = get_u32(&body, 0);
                let prop = get_u32(&body, 4);
                let typ = get_u32(&body, 8);
                let format = body.get(12).copied().unwrap_or(8);
                let data_len = get_u32(&body, 16) as usize;
                let byte_len = data_len * (format as usize / 8).max(1);
                let payload = body
                    .get(20..20 + byte_len.min(body.len().saturating_sub(20)))
                    .unwrap_or(&[])
                    .to_vec();

                let quickland_clip = globals.atom("QUICKLAND_CLIP");
                if win == CLIPBOARD_BRIDGE_WINDOW && prop == quickland_clip {
                    debug!(
                        bytes = payload.len(),
                        "captured X11 CLIPBOARD selection for Wayland bridge"
                    );
                    shared
                        .wl
                        .send(WlCmd::SetClipboard(text_formats(payload.clone())));
                }
                globals
                    .properties
                    .write()
                    .unwrap()
                    .insert((win, prop), (typ, format, payload));
            }
            19 => {
                // DeleteProperty
                let win = get_u32(&body, 0);
                let prop = get_u32(&body, 4);
                globals.properties.write().unwrap().remove(&(win, prop));
            }
            20 => {
                // GetProperty
                let win = get_u32(&body, 0);
                let prop = get_u32(&body, 4);
                let reply = handle_get_property(seq, win, prop, &shared, &globals);
                let _ = out_tx.send(reply);
            }
            22 => {
                // SetSelectionOwner
                let owner = get_u32(&body, 0);
                let selection = get_u32(&body, 4);
                let time = get_u32(&body, 8);
                globals.selections.write().unwrap().insert(selection, owner);

                let clip_atom = globals.atom("CLIPBOARD");
                if selection == clip_atom && owner != 0 {
                    // Immediately ask the client for UTF8_STRING so we push it to Wayland clipboard!
                    let utf8 = globals.atom("UTF8_STRING");
                    let dest_prop = globals.atom("QUICKLAND_CLIP");
                    let mut ev = vec![0u8; 32];
                    ev[0] = 30; // SelectionRequest
                    put_u16(&mut ev, 2, seq);
                    put_u32(&mut ev, 4, time);
                    put_u32(&mut ev, 8, owner);
                    put_u32(&mut ev, 12, CLIPBOARD_BRIDGE_WINDOW);
                    put_u32(&mut ev, 16, selection);
                    put_u32(&mut ev, 20, utf8);
                    put_u32(&mut ev, 24, dest_prop);
                    let _ = out_tx.send(ev);
                    debug!(
                        owner,
                        "sent SelectionRequest(UTF8_STRING) to bridge X11 CLIPBOARD -> Wayland"
                    );
                }
            }
            23 => {
                // GetSelectionOwner
                let selection = get_u32(&body, 0);
                let owner = globals
                    .selections
                    .read()
                    .unwrap()
                    .get(&selection)
                    .copied()
                    .unwrap_or(0);
                let mut r = vec![0u8; 32];
                r[0] = 1;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 8, owner);
                let _ = out_tx.send(r);
            }
            25 => {
                // SendEvent (e.g. SelectionNotify or _NET_ACTIVE_WINDOW ClientMessage)
                trace!(client = cid, seq, "SendEvent");
            }
            33 => {
                // GrabKey: grab_window(0..4), modifiers(4..6), key(6), pointer_mode(7), keyboard_mode(8)
                let keycode = body.get(6).copied().unwrap_or(0);
                if keycode != 0 {
                    ev_state.write().unwrap().grabbed_keys.insert(keycode);
                    debug!(client = cid, keycode, "GrabKey registered");
                }
            }
            34 => {
                // UngrabKey
                let keycode = sub;
                if keycode == 0 {
                    ev_state.write().unwrap().grabbed_keys.clear();
                    debug!(client = cid, "UngrabKey(AnyKey)");
                } else {
                    ev_state.write().unwrap().grabbed_keys.remove(&keycode);
                }
            }
            38 => {
                // QueryPointer
                let active_xid = shared.active.read().unwrap().xid;
                let mods = shared.modifier_mask.load(Ordering::Relaxed);
                let mut r = vec![0u8; 32];
                r[0] = 1;
                r[1] = 1; // same_screen
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 8, ROOT_WINDOW);
                put_u32(&mut r, 12, active_xid);
                put_u16(&mut r, 24, mods);
                let _ = out_tx.send(r);
            }
            40 => {
                // TranslateCoordinates
                let src_win = get_u32(&body, 0);
                let src_x = get_i16(&body, 8);
                let src_y = get_i16(&body, 10);
                let active = shared.active.read().unwrap().clone();
                let (dx, dy) = if src_win == ROOT_WINDOW {
                    (src_x, src_y)
                } else {
                    (
                        src_x.saturating_add(active.bounds.x),
                        src_y.saturating_add(active.bounds.y),
                    )
                };
                let mut r = vec![0u8; 32];
                r[0] = 1;
                r[1] = 1; // same_screen
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 8, 0); // child
                put_i16(&mut r, 12, dx);
                put_i16(&mut r, 14, dy);
                let _ = out_tx.send(r);
            }
            43 => {
                // GetInputFocus
                let active_xid = shared.active.read().unwrap().xid;
                let focus = if active_xid != 0 {
                    active_xid
                } else {
                    ROOT_WINDOW
                };
                let mut r = vec![0u8; 32];
                r[0] = 1;
                r[1] = 1; // RevertToPointerRoot
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 8, focus);
                let _ = out_tx.send(r);
            }
            44 => {
                // QueryKeymap
                let bits = *shared.keymap_bits.read().unwrap();
                let mut r = vec![0u8; 40];
                r[0] = 1;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 4, 2); // 8 extra bytes (total 40 = 8 hdr + 32 keys)
                r[8..40].copy_from_slice(&bits);
                let _ = out_tx.send(r);
            }
            98 => {
                // QueryExtension
                let nlen = get_u16(&body, 0) as usize;
                let name =
                    String::from_utf8_lossy(&body[4..4 + nlen.min(body.len().saturating_sub(4))]);
                let (present, major, first_ev, first_err) = match name.as_ref() {
                    "XInputExtension" => (
                        1,
                        EXT_XINPUT_MAJOR,
                        EXT_XINPUT_FIRST_EVENT,
                        EXT_XINPUT_FIRST_ERROR,
                    ),
                    "XTEST" => (1, EXT_XTEST_MAJOR, 0, 0),
                    "XKEYBOARD" => (1, EXT_XKEYBOARD_MAJOR, 85, 137),
                    _ => (0, 0, 0, 0),
                };
                debug!(client = cid, ext = %name, present, major, "QueryExtension");
                let mut r = vec![0u8; 32];
                r[0] = 1;
                put_u16(&mut r, 2, seq);
                r[8] = present;
                r[9] = major;
                r[10] = first_ev;
                r[11] = first_err;
                let _ = out_tx.send(r);
            }
            101 => {
                // GetKeyboardMapping
                let first_kc = body.first().copied().unwrap_or(8);
                let count = body.get(1).copied().unwrap_or(0) as usize;
                let syms_per_kc = 2usize;
                let mut r = vec![0u8; 32 + count * syms_per_kc * 4];
                r[0] = 1;
                r[1] = syms_per_kc as u8;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 4, (count * syms_per_kc) as u32);
                for i in 0..count {
                    let kc = first_kc.saturating_add(i as u8);
                    let (s0, s1) = keysyms_for_x11_keycode(kc);
                    let off = 32 + i * syms_per_kc * 4;
                    put_u32(&mut r, off, s0);
                    put_u32(&mut r, off + 4, s1);
                }
                let _ = out_tx.send(r);
            }
            119 => {
                // GetModifierMapping (8 modifiers * 2 keycodes per modifier)
                let kpm = 2u8;
                let mut r = vec![0u8; 32 + 16];
                r[0] = 1;
                r[1] = kpm;
                put_u16(&mut r, 2, seq);
                put_u32(&mut r, 4, 4); // 16 bytes
                let map: [u8; 16] = [
                    50, 62, // Shift: Shift_L, Shift_R
                    66, 0, // Lock: Caps_Lock
                    37, 105, // Control: Control_L, Control_R
                    64, 108, // Mod1: Alt_L, Alt_R
                    77, 0, // Mod2: Num_Lock
                    0, 0, // Mod3
                    133, 134, // Mod4: Super_L, Super_R
                    0, 0, // Mod5
                ];
                r[32..48].copy_from_slice(&map);
                let _ = out_tx.send(r);
            }
            EXT_XINPUT_MAJOR => {
                handle_xinput(sub, seq, &body, &ev_state, &out_tx);
            }
            EXT_XTEST_MAJOR => {
                handle_xtest(sub, seq, &body, &shared, &out_tx);
            }
            EXT_XKEYBOARD_MAJOR => {
                handle_xkb(sub, seq, &body, &out_tx);
            }
            other => {
                warn!(client = cid, seq, op = other, sub, "unhandled X11 opcode");
            }
        }
    }

    event_task.abort();
    write_task.abort();
    Ok(())
}

fn handle_get_property(
    seq: u16,
    win: u32,
    prop: u32,
    shared: &SharedState,
    globals: &ServerGlobals,
) -> Vec<u8> {
    let active = shared.active.read().unwrap().clone();
    let scr = *shared.screen.read().unwrap();

    let net_active = globals.atom("_NET_ACTIVE_WINDOW");
    let net_workarea = globals.atom("_NET_WORKAREA");
    let net_pid = globals.atom("_NET_WM_PID");
    let net_name = globals.atom("_NET_WM_NAME");
    let gtk_app_id = globals.atom("_GTK_APPLICATION_ID");
    let utf8 = globals.atom("UTF8_STRING");

    let (typ, format, data): (u32, u8, Vec<u8>) = if win == ROOT_WINDOW {
        if prop == net_active {
            if active.xid != 0 {
                (ATOM_WINDOW, 32, active.xid.to_le_bytes().to_vec())
            } else {
                (0, 0, vec![])
            }
        } else if prop == net_workarea {
            let mut v = Vec::with_capacity(16);
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&(scr.width as u32).to_le_bytes());
            v.extend_from_slice(&(scr.height as u32).to_le_bytes());
            (ATOM_CARDINAL, 32, v)
        } else {
            (0, 0, vec![])
        }
    } else if win == active.xid && active.xid != 0 {
        if prop == net_pid {
            (ATOM_CARDINAL, 32, active.pid.to_le_bytes().to_vec())
        } else if prop == ATOM_WM_CLASS {
            let inst = if !active.exe.is_empty() {
                &active.exe
            } else {
                &active.app_id
            };
            let cls = if !active.app_id.is_empty() {
                &active.app_id
            } else {
                inst
            };
            let mut v = Vec::new();
            v.extend_from_slice(inst.as_bytes());
            v.push(0);
            v.extend_from_slice(cls.as_bytes());
            v.push(0);
            (ATOM_STRING, 8, v)
        } else if prop == net_name || prop == ATOM_WM_NAME {
            (utf8, 8, active.title.as_bytes().to_vec())
        } else if prop == gtk_app_id {
            (utf8, 8, active.app_id.as_bytes().to_vec())
        } else {
            (0, 0, vec![])
        }
    } else if let Some((t, f, d)) = globals
        .properties
        .read()
        .unwrap()
        .get(&(win, prop))
        .cloned()
    {
        (t, f, d)
    } else {
        (0, 0, vec![])
    };

    let value_len = match format {
        32 => (data.len() / 4) as u32,
        16 => (data.len() / 2) as u32,
        8 => data.len() as u32,
        _ => 0,
    };
    let padded = pad4(data.len());
    let mut r = vec![0u8; 32 + padded];
    r[0] = 1;
    r[1] = format;
    put_u16(&mut r, 2, seq);
    put_u32(&mut r, 4, (padded / 4) as u32);
    put_u32(&mut r, 8, typ);
    put_u32(&mut r, 12, 0); // bytes_after
    put_u32(&mut r, 16, value_len);
    r[32..32 + data.len()].copy_from_slice(&data);
    r
}

fn handle_xinput(
    minor: u8,
    seq: u16,
    body: &[u8],
    ev_state: &RwLock<ClientEventState>,
    out_tx: &mpsc::UnboundedSender<Vec<u8>>,
) {
    match minor {
        47 => {
            // XIQueryVersion -> 2.2
            let mut r = vec![0u8; 32];
            r[0] = 1;
            put_u16(&mut r, 2, seq);
            put_u16(&mut r, 8, 2);
            put_u16(&mut r, 10, 2);
            let _ = out_tx.send(r);
        }
        48 => {
            // XIQueryDevice -> 2 master devices (id=2 pointer, id=3 keyboard)
            let mut devs = Vec::new();
            for (id, typ, attach, name) in [
                (2u16, 1u16, 3u16, "Virtual core pointer"),
                (3u16, 2u16, 2u16, "Virtual core keyboard"),
            ] {
                let nb = name.as_bytes();
                let mut d = vec![0u8; 12 + pad4(nb.len())];
                put_u16(&mut d, 0, id);
                put_u16(&mut d, 2, typ);
                put_u16(&mut d, 4, attach);
                put_u16(&mut d, 6, 0); // num_classes
                put_u16(&mut d, 8, nb.len() as u16);
                d[10] = 1; // enabled
                d[12..12 + nb.len()].copy_from_slice(nb);
                devs.extend_from_slice(&d);
            }
            let mut r = vec![0u8; 32 + devs.len()];
            r[0] = 1;
            put_u16(&mut r, 2, seq);
            put_u32(&mut r, 4, (devs.len() / 4) as u32);
            put_u16(&mut r, 8, 2); // num_infos
            r[32..].copy_from_slice(&devs);
            let _ = out_tx.send(r);
        }
        46 => {
            // XISelectEvents: window(4), num_mask(2), pad(2), masks...
            let num_mask = get_u16(body, 4) as usize;
            let mut off = 8usize;
            let mut st = ev_state.write().unwrap();
            for _ in 0..num_mask {
                if off + 4 > body.len() {
                    break;
                }
                let _devid = get_u16(body, off);
                let mask_len_u32 = get_u16(body, off + 2) as usize;
                off += 4;
                let mask_bytes = mask_len_u32 * 4;
                if off + mask_bytes > body.len() {
                    break;
                }
                let m = &body[off..off + mask_bytes];
                let has_bit = |bit: usize| -> bool {
                    m.get(bit / 8).is_some_and(|b| (b & (1 << (bit % 8))) != 0)
                };
                if has_bit(13) {
                    st.xi_raw_key_press = true;
                }
                if has_bit(14) {
                    st.xi_raw_key_release = true;
                }
                if has_bit(15) {
                    st.xi_raw_button_press = true;
                }
                if has_bit(16) {
                    st.xi_raw_button_release = true;
                }
                off += mask_bytes;
            }
            debug!(
                raw_kp = st.xi_raw_key_press,
                raw_kr = st.xi_raw_key_release,
                raw_bp = st.xi_raw_button_press,
                "XISelectEvents registered"
            );
        }
        _ => {
            debug!(minor, "unhandled XInputExtension minor opcode");
        }
    }
}

fn handle_xtest(
    minor: u8,
    seq: u16,
    body: &[u8],
    shared: &SharedState,
    out_tx: &mpsc::UnboundedSender<Vec<u8>>,
) {
    match minor {
        0 => {
            // XTestGetVersion -> 2.2
            let mut r = vec![0u8; 32];
            r[0] = 1;
            r[1] = 2; // major
            put_u16(&mut r, 2, seq);
            put_u16(&mut r, 8, 2); // minor
            let _ = out_tx.send(r);
        }
        2 => {
            // XTestFakeInput: type(1), detail(1), pad(2), time(4), root(4), ...
            let evtype = body.first().copied().unwrap_or(0);
            let detail = body.get(1).copied().unwrap_or(0);
            // Ignore dummy keycode 255 (used by X11 apps solely to cancel Alt menu activation)
            if (evtype == 2 || evtype == 3) && (8..255).contains(&detail) {
                let pressed = evtype == 2;
                let evdev_code = (detail - 8) as u16;
                debug!(
                    x11_keycode = detail,
                    evdev_code, pressed, "XTestFakeInput -> Wayland inject"
                );
                shared.wl.send(WlCmd::Key {
                    evdev_code,
                    pressed,
                });
            }
        }
        _ => {}
    }
}

fn handle_xkb(minor: u8, seq: u16, body: &[u8], out_tx: &mpsc::UnboundedSender<Vec<u8>>) {
    match minor {
        0 => {
            // XkbUseExtension -> supported=1, major=1, minor=0
            let mut r = vec![0u8; 32];
            r[0] = 1;
            r[1] = 1; // supported
            put_u16(&mut r, 2, seq);
            put_u16(&mut r, 8, 1); // serverMajor
            put_u16(&mut r, 10, 0); // serverMinor
            let _ = out_tx.send(r);
        }
        21 => {
            // XkbPerClientFlags -> echo requested flags as supported/value
            let mut r = vec![0u8; 32];
            r[0] = 1;
            r[1] = 3; // deviceID
            put_u16(&mut r, 2, seq);
            let change = get_u32(body, 4);
            let value = get_u32(body, 8);
            put_u32(&mut r, 8, change | value);
            put_u32(&mut r, 12, value);
            let _ = out_tx.send(r);
        }
        _ => {
            // Generic empty 32-byte reply for any other XKB query
            let mut r = vec![0u8; 32];
            r[0] = 1;
            put_u16(&mut r, 2, seq);
            let _ = out_tx.send(r);
        }
    }
}

fn build_xi_raw_event(
    evtype: u16,
    deviceid: u16,
    time: u32,
    detail: u32,
    flags: u32,
    seq: u16,
) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    e[0] = 35; // GE_Generic
    e[1] = EXT_XINPUT_MAJOR;
    put_u16(&mut e, 2, seq);
    put_u32(&mut e, 4, 0); // 0 extra words (total 32 bytes)
    put_u16(&mut e, 8, evtype);
    put_u16(&mut e, 10, deviceid);
    put_u32(&mut e, 12, time);
    put_u32(&mut e, 16, detail);
    put_u16(&mut e, 20, deviceid); // sourceid
    put_u16(&mut e, 22, 0); // valuators_len
    put_u32(&mut e, 24, flags);
    e
}

fn build_core_key_event(pressed: bool, keycode: u8, seq: u16, time: u32, mods: u16) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    e[0] = if pressed { 2 } else { 3 }; // KeyPress / KeyRelease
    e[1] = keycode;
    put_u16(&mut e, 2, seq);
    put_u32(&mut e, 4, time);
    put_u32(&mut e, 8, ROOT_WINDOW);
    put_u32(&mut e, 12, ROOT_WINDOW);
    put_u32(&mut e, 16, 0); // child
    put_u16(&mut e, 28, mods);
    e[30] = 1; // same_screen
    e
}

fn build_setup_reply(client_id: u32, width: u16, height: u16) -> Vec<u8> {
    let vendor = b"quick-land";
    let vendor_padded = pad4(vendor.len());

    // Body after 8-byte SetupSuccess prefix:
    // 32 bytes fixed + vendor_padded + 8 bytes (1 PixmapFormat) + Screen (40 + 8 Depth + 24 VisualType = 72)
    let body_len = 32 + vendor_padded + 8 + 72;
    let mut buf = vec![0u8; 8 + body_len];

    // Header
    buf[0] = 1; // Success
    put_u16(&mut buf, 2, 11); // major
    put_u16(&mut buf, 4, 0); // minor
    put_u16(&mut buf, 6, (body_len / 4) as u16);

    // Fixed fields (offset 8..40)
    put_u32(&mut buf, 8, 12_000_000); // release_number
    put_u32(&mut buf, 12, (client_id & 0x1ff) << 21); // resource_id_base
    put_u32(&mut buf, 16, 0x001f_ffff); // resource_id_mask
    put_u32(&mut buf, 20, 256); // motion_buffer_size
    put_u16(&mut buf, 24, vendor.len() as u16);
    put_u16(&mut buf, 26, 65535); // maximum_request_length
    buf[28] = 1; // roots_len
    buf[29] = 1; // pixmap_formats_len
    buf[30] = 0; // image_byte_order (LSBFirst)
    buf[31] = 0; // bitmap_format_bit_order (LeastSignificant)
    buf[32] = 32; // scanline_unit
    buf[33] = 32; // scanline_pad
    buf[34] = 8; // min_keycode
    buf[35] = 255; // max_keycode

    // Vendor
    let mut off = 40;
    buf[off..off + vendor.len()].copy_from_slice(vendor);
    off += vendor_padded;

    // PixmapFormat (depth 24, bpp 32, scanline_pad 32)
    buf[off] = 24;
    buf[off + 1] = 32;
    buf[off + 2] = 32;
    off += 8;

    // Screen (40 bytes)
    put_u32(&mut buf, off, ROOT_WINDOW);
    put_u32(&mut buf, off + 4, DEFAULT_COLORMAP);
    put_u32(&mut buf, off + 8, 0x00ff_ffff); // white_pixel
    put_u32(&mut buf, off + 12, 0x0000_0000); // black_pixel
    put_u32(&mut buf, off + 16, 0); // current_input_masks
    put_u16(&mut buf, off + 20, width);
    put_u16(&mut buf, off + 22, height);
    put_u16(&mut buf, off + 24, width / 4); // mm
    put_u16(&mut buf, off + 26, height / 4);
    put_u16(&mut buf, off + 28, 1); // min_installed_maps
    put_u16(&mut buf, off + 30, 1); // max_installed_maps
    put_u32(&mut buf, off + 32, ROOT_VISUAL);
    buf[off + 36] = 0; // backing_stores
    buf[off + 37] = 0; // save_unders
    buf[off + 38] = 24; // root_depth
    buf[off + 39] = 1; // allowed_depths_len
    off += 40;

    // Depth (8 bytes)
    buf[off] = 24;
    put_u16(&mut buf, off + 2, 1); // visuals_len
    off += 8;

    // VisualType (24 bytes)
    put_u32(&mut buf, off, ROOT_VISUAL);
    buf[off + 4] = 4; // TrueColor
    buf[off + 5] = 8; // bits_per_rgb_value
    put_u16(&mut buf, off + 6, 256); // colormap_entries
    put_u32(&mut buf, off + 8, 0x00ff_0000);
    put_u32(&mut buf, off + 12, 0x0000_ff00);
    put_u32(&mut buf, off + 16, 0x0000_00ff);

    buf
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}
fn put_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_i16(b: &mut [u8], o: usize, v: i16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn get_u16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .unwrap_or(0)
}
fn get_i16(b: &[u8], o: usize) -> i16 {
    b.get(o..o + 2)
        .map(|s| i16::from_le_bytes([s[0], s[1]]))
        .unwrap_or(0)
}
fn get_u32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .unwrap_or(0)
}
