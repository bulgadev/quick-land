//! Transparent X11 proxy sitting between Claude Desktop (`--ozone-platform=x11`)
//! and the real XWayland server (`$DISPLAY`).
//!
//! All normal rendering, transparency, XShape click-through, and HUD positioning pass
//! straight through to XWayland unmodified. The proxy intercepts only the operations
//! that XWayland cannot perform across native Wayland windows:
//!   - XInput2 raw keyboard/mouse events & GrabKey -> fed by global `evdev`
//!   - XTEST key injection (`XTestFakeInput`) -> routed to `zwp_virtual_keyboard_v1` / `/dev/uinput`
//!   - `QueryKeymap` -> fed by global `evdev`
//!   - Active-window EWMH queries (`_NET_ACTIVE_WINDOW`, `_NET_WM_PID`, `WM_CLASS`,
//!     `_NET_WM_NAME`, `_GTK_APPLICATION_ID`, `GetInputFocus`, `GetGeometry`,
//!     `TranslateCoordinates`) -> return native Wayland window info when a non-Claude
//!     Wayland window is focused, and pass through to XWayland when Claude itself is focused.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tracing::{debug, info, trace};

use crate::clipboard::Names;
use crate::hud::{Huds, ShapeRequest};
use crate::socket::DisplaySocket;
use crate::state::{InputEvent, SharedState, WlCmd};

const ATOM_CARDINAL: u32 = 6;
const ATOM_STRING: u32 = 31;
const ATOM_WINDOW: u32 = 33;
const ATOM_WM_NAME: u32 = 39;
const ATOM_WM_CLASS: u32 = 67;
const ATOM_WM_TRANSIENT_FOR: u32 = 68;

pub struct X11ProxyServer {
    pub display_num: u32,
    upstream_socket: PathBuf,
    socket: DisplaySocket,
    shared: Arc<SharedState>,
    atoms: Arc<Atoms>,
    huds: Arc<Huds>,
    next_cid: AtomicU32,
}

impl X11ProxyServer {
    pub fn bind(
        shared: Arc<SharedState>,
        upstream_display: &str,
        preferred_display: Option<u32>,
    ) -> Result<Self> {
        let upstream_socket = resolve_x11_socket(upstream_display).with_context(|| {
            format!("could not resolve upstream XWayland DISPLAY={upstream_display}")
        })?;

        let socket = DisplaySocket::bind(preferred_display, Some(&upstream_socket))?;
        info!(
            display = %format!(":{}", socket.display_num),
            upstream = %upstream_display,
            "X11 transparent proxy listening"
        );
        let huds = Huds::connect(upstream_display, Arc::clone(&shared))?;
        Ok(Self {
            display_num: socket.display_num,
            socket,
            upstream_socket,
            shared,
            atoms: Arc::default(),
            huds,
            next_cid: AtomicU32::new(1),
        })
    }

    pub fn display_env(&self) -> String {
        format!(":{}", self.display_num)
    }

    pub async fn serve(self) -> Result<()> {
        let mut input_rx = self.shared.input_tx.subscribe();
        let huds = Arc::clone(&self.huds);
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match input_rx.recv().await {
                    Ok(InputEvent::Button { pressed: true, .. }) => {
                        let huds = Arc::clone(&huds);
                        let _ = tokio::task::spawn_blocking(move || huds.clicked()).await;
                    }
                    Err(RecvError::Closed) => break,
                    _ => {}
                }
            }
        });
        loop {
            let client = self.socket.accept().await?;
            let cid = self.next_cid.fetch_add(1, Ordering::Relaxed);
            let upstream_path = self.upstream_socket.clone();
            let shared = Arc::clone(&self.shared);
            let atoms = Arc::clone(&self.atoms);
            let huds = Arc::clone(&self.huds);
            let selection = Names::new(self.display_num).selection;
            tokio::spawn(async move {
                let res =
                    proxy_connection(client, &upstream_path, cid, shared, atoms, &huds, selection)
                        .await;
                if let Err(e) = res {
                    debug!(client = cid, error = %e, "X11 proxy client closed");
                }
                huds.client_gone(cid);
            });
        }
    }
}

pub fn resolve_x11_socket(display: &str) -> Option<PathBuf> {
    let trimmed = display.trim();
    let after_colon = trimmed.rsplit(':').next()?;
    let num_str = after_colon.split('.').next()?;
    let num: u32 = num_str.parse().ok()?;
    let path = PathBuf::from(format!("/tmp/.X11-unix/X{num}"));
    if path.exists() { Some(path) } else { None }
}

/// Atoms are server-global, so one table serves every proxied connection.
#[derive(Default)]
struct Atoms {
    net_active: AtomicU32,
    net_pid: AtomicU32,
    net_name: AtomicU32,
    gtk_app_id: AtomicU32,
    utf8: AtomicU32,
}

impl Atoms {
    fn slot(&self, name: &str) -> Option<&AtomicU32> {
        Some(match name {
            "_NET_ACTIVE_WINDOW" => &self.net_active,
            "_NET_WM_PID" => &self.net_pid,
            "_NET_WM_NAME" => &self.net_name,
            "_GTK_APPLICATION_ID" => &self.gtk_app_id,
            "UTF8_STRING" => &self.utf8,
            _ => return None,
        })
    }
}

/// Everything sent to the client goes through here, so that packets we make up carry the
/// sequence number of the last packet XWayland itself sent. Xlib and xcb both treat the
/// sequence number of an event as "every earlier request is done": stamping it with a newer
/// request makes them drop replies still in flight, and an older one corrupts their counter.
struct ClientOut {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    last_seq: Mutex<u16>,
}

impl ClientOut {
    fn forward_reply(&self, pkt: Vec<u8>) {
        let mut last = self.last_seq.lock().unwrap();
        // KeymapNotify is the one packet without a sequence number
        if pkt[0] & 0x7f != 11 {
            *last = get_u16(&pkt, 2);
        }
        let _ = self.tx.send(pkt);
    }

    fn synthetic_event(&self, mut pkt: Vec<u8>) {
        let last = self.last_seq.lock().unwrap();
        put_u16(&mut pkt, 2, *last);
        let _ = self.tx.send(pkt);
    }
}

#[derive(Default)]
struct ConnMeta {
    root_window: u32,
    xinput_major: u8,
    xtest_major: u8,
    shape_major: u8,
    xi_raw_key_press: bool,
    xi_raw_key_release: bool,
    xi_raw_button_press: bool,
    xi_raw_button_release: bool,
    grabbed_keys: HashSet<u8>,
}

enum PendingAction {
    TrackExtension(String),
    TrackAtom(String),
    /// Replace the upstream 32-byte dummy reply (or error) with this custom reply
    ReplaceReply(Vec<u8>),
    /// Pass through, but inspect `_NET_ACTIVE_WINDOW` reply if needed
    HideExtension,
}

async fn proxy_connection(
    client: UnixStream,
    upstream_path: &PathBuf,
    cid: u32,
    shared: Arc<SharedState>,
    atoms: Arc<Atoms>,
    huds: &Arc<Huds>,
    selection: [u8; 9],
) -> Result<()> {
    let client_pid = client
        .peer_cred()
        .ok()
        .and_then(|c| c.pid())
        .map_or(0, |p| p as u32);
    let upstream = UnixStream::connect(upstream_path).await.with_context(|| {
        format!(
            "failed to connect to upstream XWayland {}",
            upstream_path.display()
        )
    })?;

    let (mut c_read, mut c_write) = client.into_split();
    let (mut u_read, mut u_write) = upstream.into_split();

    // --- 1. Handshake: Client -> Upstream ---
    let mut setup_hdr = [0u8; 12];
    c_read.read_exact(&mut setup_hdr).await?;
    let nlen = u16::from_le_bytes([setup_hdr[6], setup_hdr[7]]) as usize;
    let dlen = u16::from_le_bytes([setup_hdr[8], setup_hdr[9]]) as usize;
    let auth_len = pad4(nlen) + pad4(dlen);
    let mut auth_buf = vec![0u8; auth_len];
    if auth_len > 0 {
        c_read.read_exact(&mut auth_buf).await?;
    }
    u_write.write_all(&setup_hdr).await?;
    if !auth_buf.is_empty() {
        u_write.write_all(&auth_buf).await?;
    }

    // --- 2. Handshake: Upstream -> Client ---
    let mut reply_hdr = [0u8; 8];
    u_read.read_exact(&mut reply_hdr).await?;
    let add_words = u16::from_le_bytes([reply_hdr[6], reply_hdr[7]]) as usize;
    let mut reply_body = vec![0u8; add_words * 4];
    u_read.read_exact(&mut reply_body).await?;

    let root_window = parse_root_window_from_setup(&reply_hdr, &reply_body).unwrap_or(0);
    trace!(
        client = cid,
        root = format_args!("0x{root_window:x}"),
        "X11 proxy setup complete"
    );

    c_write.write_all(&reply_hdr).await?;
    c_write.write_all(&reply_body).await?;

    if reply_hdr[0] != 1 {
        return Ok(());
    }

    let meta = Arc::new(RwLock::new(ConnMeta {
        root_window,
        ..Default::default()
    }));
    let pending: Arc<Mutex<HashMap<u16, PendingAction>>> = Arc::new(Mutex::new(HashMap::new()));
    // Outbound channel to client writer so upstream replies and evdev events never interleave mid-packet
    let (to_client_tx, mut to_client_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let c_writer_task = tokio::spawn(async move {
        while let Some(pkt) = to_client_rx.recv().await {
            if c_write.write_all(&pkt).await.is_err() {
                break;
            }
        }
    });

    // Forward global evdev events into this connection when it subscribed to XInput2 raw events or GrabKey
    let out = Arc::new(ClientOut {
        tx: to_client_tx,
        last_seq: Mutex::new(0),
    });
    let mut input_rx = shared.input_tx.subscribe();
    let meta_ev = Arc::clone(&meta);
    let out_ev = Arc::clone(&out);
    let shared_ev = Arc::clone(&shared);
    let evdev_fwd_task = tokio::spawn(async move {
        loop {
            match input_rx.recv().await {
                Ok(ev) => {
                    let m = meta_ev.read().unwrap();
                    let xinput_major = m.xinput_major;
                    match ev {
                        InputEvent::Key {
                            evdev_code,
                            pressed,
                            repeat,
                            time_ms,
                        } => {
                            let x11_kc = (evdev_code + 8) as u8;
                            if m.grabbed_keys.contains(&x11_kc) && !repeat {
                                let mods = shared_ev.modifier_mask.load(Ordering::Relaxed);
                                let pkt = build_core_key_event(
                                    pressed,
                                    x11_kc,
                                    time_ms,
                                    m.root_window,
                                    mods,
                                );
                                out_ev.synthetic_event(pkt);
                            }
                            if xinput_major != 0
                                && ((pressed && m.xi_raw_key_press)
                                    || (!pressed && m.xi_raw_key_release))
                            {
                                let evtype: u16 = if pressed { 13 } else { 14 };
                                let pkt = build_xi_raw_event(
                                    xinput_major,
                                    evtype,
                                    3,
                                    time_ms,
                                    x11_kc as u32,
                                );
                                out_ev.synthetic_event(pkt);
                            }
                        }
                        InputEvent::Button {
                            button,
                            pressed,
                            time_ms,
                        } => {
                            if xinput_major != 0
                                && ((pressed && m.xi_raw_button_press)
                                    || (!pressed && m.xi_raw_button_release))
                            {
                                let evtype: u16 = if pressed { 15 } else { 16 };
                                let pkt = build_xi_raw_event(
                                    xinput_major,
                                    evtype,
                                    2,
                                    time_ms,
                                    button as u32,
                                );
                                out_ev.synthetic_event(pkt);
                            }
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });

    // Upstream -> Client reader task
    let meta_u2c = Arc::clone(&meta);
    let pending_u2c = Arc::clone(&pending);
    let out_u2c = Arc::clone(&out);
    let atoms_u2c = Arc::clone(&atoms);
    let u2c_task = tokio::spawn(async move {
        let mut hdr = [0u8; 32];
        loop {
            if u_read.read_exact(&mut hdr).await.is_err() {
                break;
            }
            let rtype = hdr[0];
            let base_type = rtype & 0x7f;

            let extra_bytes = if rtype == 1 || base_type == 35 {
                let extra_words = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                extra_words * 4
            } else {
                0
            };

            let mut pkt = Vec::with_capacity(32 + extra_bytes);
            pkt.extend_from_slice(&hdr);
            if extra_bytes > 0 {
                pkt.resize(32 + extra_bytes, 0);
                if u_read.read_exact(&mut pkt[32..]).await.is_err() {
                    break;
                }
            }

            if rtype == 1 || rtype == 0 {
                let seq = u16::from_le_bytes([pkt[2], pkt[3]]);
                let action = pending_u2c.lock().unwrap().remove(&seq);
                match action {
                    Some(PendingAction::TrackExtension(name)) if rtype == 1 => {
                        let present = pkt[8];
                        let major = pkt[9];
                        if present != 0 {
                            let mut m = meta_u2c.write().unwrap();
                            if name == "XInputExtension" {
                                m.xinput_major = major;
                            } else if name == "XTEST" {
                                m.xtest_major = major;
                            } else if name == "SHAPE" {
                                m.shape_major = major;
                            }
                        }
                        out_u2c.forward_reply(pkt);
                    }
                    Some(PendingAction::HideExtension) if rtype == 1 => {
                        // Report extension as not present (e.g. DRI3 so Chromium avoids SCM_RIGHTS fd passing)
                        let mut fake = vec![0u8; 32];
                        fake[0] = 1;
                        put_u16(&mut fake, 2, seq);
                        out_u2c.forward_reply(fake);
                    }
                    Some(PendingAction::TrackAtom(name)) if rtype == 1 => {
                        let atom = u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
                        if let Some(slot) = atoms_u2c.slot(&name) {
                            slot.store(atom, Ordering::Relaxed);
                        }
                        out_u2c.forward_reply(pkt);
                    }
                    Some(PendingAction::ReplaceReply(mut custom)) => {
                        put_u16(&mut custom, 2, seq);
                        out_u2c.forward_reply(custom);
                    }
                    _ => {
                        out_u2c.forward_reply(pkt);
                    }
                }
            } else {
                // Suppress upstream XInput2 raw key/button events when we supply them via evdev
                if base_type == 35 {
                    let ext = pkt[1];
                    let evtype = u16::from_le_bytes([pkt[8], pkt[9]]);
                    let m = meta_u2c.read().unwrap();
                    if ext == m.xinput_major && matches!(evtype, 13..=16) {
                        continue;
                    }
                }
                out_u2c.forward_reply(pkt);
            }
        }
    });

    // Client -> Upstream request loop
    let mut seq: u16 = 0;
    let mut req_hdr = [0u8; 4];
    loop {
        if c_read.read_exact(&mut req_hdr).await.is_err() {
            break;
        }
        let op = req_hdr[0];
        let sub = req_hdr[1];
        let words16 = u16::from_le_bytes([req_hdr[2], req_hdr[3]]) as usize;

        let full_pkt: Vec<u8> = if words16 == 0 {
            // BIG-REQUESTS
            let mut len32 = [0u8; 4];
            c_read.read_exact(&mut len32).await?;
            let total_words = u32::from_le_bytes(len32) as usize;
            let body_len = total_words.saturating_sub(2) * 4;
            let mut p = Vec::with_capacity(8 + body_len);
            p.extend_from_slice(&req_hdr);
            p.extend_from_slice(&len32);
            p.resize(8 + body_len, 0);
            c_read.read_exact(&mut p[8..]).await?;
            p
        } else {
            let body_len = words16.saturating_sub(1) * 4;
            let mut p = Vec::with_capacity(4 + body_len);
            p.extend_from_slice(&req_hdr);
            p.resize(4 + body_len, 0);
            c_read.read_exact(&mut p[4..]).await?;
            p
        };

        let body = if words16 == 0 {
            &full_pkt[8..]
        } else {
            &full_pkt[4..]
        };

        seq = seq.wrapping_add(1);

        let (xinput_major, xtest_major, shape_major, root_win) = {
            let m = meta.read().unwrap();
            (m.xinput_major, m.xtest_major, m.shape_major, m.root_window)
        };
        let [atom_active, atom_pid, atom_name, atom_gtk, atom_utf8] = [
            &atoms.net_active,
            &atoms.net_pid,
            &atoms.net_name,
            &atoms.gtk_app_id,
            &atoms.utf8,
        ]
        .map(|a| a.load(Ordering::Relaxed));

        let mut owned_override: Option<Vec<u8>> = None;
        let mut forward: Option<&[u8]> = Some(&full_pkt);

        match op {
            1 => {
                // CreateWindow: wid(0..4), parent(4..8), x(8..10), y(10..12), w(12..14), h(14..16),
                // border(16..18), class(18..20), visual(20..24), value_mask(24..28), value_list(28..)
                if body.len() >= 28 {
                    let wid = get_u32(body, 0);
                    let parent = get_u32(body, 4);
                    let w = get_u16(body, 12);
                    let h = get_u16(body, 14);
                    if parent == root_win {
                        debug!(
                            client = cid,
                            wid = format_args!("0x{wid:x}"),
                            w,
                            h,
                            "top-level CreateWindow"
                        );
                    }
                    // Claude Desktop's Quick Write HUD is created as a 508x590 top-level window.
                    // Mark it override-redirect so Wayland tiling compositors (MangoWC, Hyprland,
                    // Sway, Niri, etc.) never tile it, blur its transparent area, or steal focus!
                    if parent == root_win && Huds::is_hud_size(w, h) {
                        let to_client = Arc::clone(&out);
                        huds.created(
                            wid,
                            cid,
                            client_pid,
                            Arc::new(move |pkt| to_client.synthetic_event(pkt)),
                        );
                        if let Some(patched) = patch_create_window_override_redirect(&full_pkt) {
                            info!(
                                client = cid,
                                wid = format_args!("0x{wid:x}"),
                                w,
                                h,
                                "marked Quick Write HUD window as override-redirect"
                            );
                            owned_override = Some(patched);
                            forward = None;
                        }
                    }
                }
            }
            2 => {
                // ChangeWindowAttributes: keep override_redirect=1 on HUD windows
                if body.len() >= 8 {
                    let wid = get_u32(body, 0);
                    if SharedState::is_synthetic_xid(wid) {
                        forward = Some(&NOP_REQ);
                    } else if huds.contains(wid)
                        && let Some(patched) = patch_change_attrs_override_redirect(&full_pkt)
                    {
                        owned_override = Some(patched);
                        forward = None;
                    }
                }
            }
            4 => {
                // DestroyWindow
                if body.len() >= 4 {
                    let wid = get_u32(body, 0);
                    huds.destroyed(wid);
                }
            }
            8 if huds.map(get_u32(body, 0)) => {
                // MapWindow: shown by `Huds` once it is known whether it needs focus
                forward = Some(&NOP_REQ);
            }
            10 => huds.unmapped(get_u32(body, 0)),
            98 => {
                // QueryExtension
                let nlen = get_u16(body, 0) as usize;
                let name =
                    String::from_utf8_lossy(&body[4..4 + nlen.min(body.len().saturating_sub(4))])
                        .to_string();
                if name == "DRI3" {
                    // Disable DRI3 so Electron uses SHM/software/GLX without SCM_RIGHTS fd passing over the proxy socket
                    pending
                        .lock()
                        .unwrap()
                        .insert(seq, PendingAction::HideExtension);
                } else if matches!(name.as_str(), "XInputExtension" | "XTEST" | "SHAPE") {
                    pending
                        .lock()
                        .unwrap()
                        .insert(seq, PendingAction::TrackExtension(name));
                }
            }
            16 => {
                // InternAtom
                let nlen = get_u16(body, 0) as usize;
                let name =
                    String::from_utf8_lossy(&body[4..4 + nlen.min(body.len().saturating_sub(4))])
                        .to_string();
                if name == "CLIPBOARD" && shared.clipboard_bridged.load(Ordering::Relaxed) {
                    // Give Claude Desktop a clipboard the compositor does not police by focus
                    let mut patched = full_pkt.clone();
                    let at = full_pkt.len() - body.len() + 4;
                    patched[at..at + 9].copy_from_slice(&selection);
                    owned_override = Some(patched);
                }
                if atoms.slot(&name).is_some() {
                    pending
                        .lock()
                        .unwrap()
                        .insert(seq, PendingAction::TrackAtom(name));
                }
            }
            33 => {
                // GrabKey on root window (used by Quick Write's sableOtterSwallow)
                let win = get_u32(body, 0);
                let keycode = body.get(6).copied().unwrap_or(0);
                if win == root_win && keycode != 0 {
                    meta.write().unwrap().grabbed_keys.insert(keycode);
                    debug!(client = cid, keycode, "proxy GrabKey intercepted");
                    forward = Some(&NOP_REQ);
                }
            }
            34 => {
                // UngrabKey on root window
                let win = get_u32(body, 0);
                if win == root_win {
                    let mut m = meta.write().unwrap();
                    if sub == 0 {
                        m.grabbed_keys.clear();
                    } else {
                        m.grabbed_keys.remove(&sub);
                    }
                    forward = Some(&NOP_REQ);
                }
            }
            44 => {
                // QueryKeymap -> return real evdev keymap state!
                let bits = *shared.keymap_bits.read().unwrap();
                let mut r = vec![0u8; 40];
                r[0] = 1;
                put_u32(&mut r, 4, 2);
                r[8..40].copy_from_slice(&bits);
                pending
                    .lock()
                    .unwrap()
                    .insert(seq, PendingAction::ReplaceReply(r));
                forward = Some(&DUMMY_REPLY_REQ);
            }
            43 => {
                // GetInputFocus: if a non-Claude Wayland window is active, return its synthetic XID
                if !shared.is_claude_active() {
                    let active_xid = shared.active.read().unwrap().xid;
                    if SharedState::is_synthetic_xid(active_xid) {
                        let mut r = vec![0u8; 32];
                        r[0] = 1;
                        r[1] = 1;
                        put_u32(&mut r, 8, active_xid);
                        pending
                            .lock()
                            .unwrap()
                            .insert(seq, PendingAction::ReplaceReply(r));
                        forward = Some(&DUMMY_REPLY_REQ);
                    }
                }
            }
            20 => {
                // GetProperty
                let win = get_u32(body, 0);
                let prop = get_u32(body, 4);
                if win == root_win && prop == atom_active && atom_active != 0 {
                    if !shared.is_claude_active() {
                        let active_xid = shared.active.read().unwrap().xid;
                        if SharedState::is_synthetic_xid(active_xid) {
                            let r = build_prop_reply(ATOM_WINDOW, 32, &active_xid.to_le_bytes());
                            pending
                                .lock()
                                .unwrap()
                                .insert(seq, PendingAction::ReplaceReply(r));
                            forward = Some(&DUMMY_REPLY_REQ);
                        }
                    }
                } else if SharedState::is_synthetic_xid(win) {
                    let active = shared.window(win).unwrap_or_default();
                    let r = if prop == atom_pid && atom_pid != 0 {
                        build_prop_reply(ATOM_CARDINAL, 32, &active.pid.to_le_bytes())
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
                        build_prop_reply(ATOM_STRING, 8, &v)
                    } else if (prop == atom_name && atom_name != 0) || prop == ATOM_WM_NAME {
                        let typ = if atom_utf8 != 0 {
                            atom_utf8
                        } else {
                            ATOM_STRING
                        };
                        build_prop_reply(typ, 8, active.title.as_bytes())
                    } else if prop == atom_gtk && atom_gtk != 0 {
                        let typ = if atom_utf8 != 0 {
                            atom_utf8
                        } else {
                            ATOM_STRING
                        };
                        build_prop_reply(typ, 8, active.app_id.as_bytes())
                    } else {
                        build_prop_reply(0, 0, &[])
                    };
                    pending
                        .lock()
                        .unwrap()
                        .insert(seq, PendingAction::ReplaceReply(r));
                    forward = Some(&DUMMY_REPLY_REQ);
                }
            }
            14 => {
                // GetGeometry for a synthetic Wayland window
                let drawable = get_u32(body, 0);
                if SharedState::is_synthetic_xid(drawable) {
                    let b = shared.window(drawable).unwrap_or_default().bounds;
                    let mut r = vec![0u8; 32];
                    r[0] = 1;
                    r[1] = 24;
                    put_u32(&mut r, 8, root_win);
                    put_i16(&mut r, 12, b.x);
                    put_i16(&mut r, 14, b.y);
                    put_u16(&mut r, 16, b.width.max(1));
                    put_u16(&mut r, 18, b.height.max(1));
                    pending
                        .lock()
                        .unwrap()
                        .insert(seq, PendingAction::ReplaceReply(r));
                    forward = Some(&DUMMY_REPLY_REQ);
                }
            }
            40 => {
                // TranslateCoordinates for a synthetic Wayland window
                let src_win = get_u32(body, 0);
                if SharedState::is_synthetic_xid(src_win) {
                    let b = shared.window(src_win).unwrap_or_default().bounds;
                    let sx = get_i16(body, 8);
                    let sy = get_i16(body, 10);
                    let mut r = vec![0u8; 32];
                    r[0] = 1;
                    r[1] = 1; // same_screen
                    put_i16(&mut r, 12, sx.saturating_add(b.x));
                    put_i16(&mut r, 14, sy.saturating_add(b.y));
                    pending
                        .lock()
                        .unwrap()
                        .insert(seq, PendingAction::ReplaceReply(r));
                    forward = Some(&DUMMY_REPLY_REQ);
                }
            }
            25 => {
                // SendEvent: if ClientMessage _NET_ACTIVE_WINDOW for a synthetic Wayland window,
                // ask Wayland zwlr_foreign_toplevel to activate it!
                if body.len() >= 40 {
                    let ev = &body[8..40];
                    if ev[0] == 33 {
                        let target_win = get_u32(ev, 4);
                        let msg_type = get_u32(ev, 8);
                        if msg_type == atom_active && huds.activate(target_win) {
                            forward = Some(&NOP_REQ);
                        } else if SharedState::is_synthetic_xid(target_win)
                            && msg_type == atom_active
                        {
                            shared.wl.send(WlCmd::ActivateWindow { xid: target_win });
                            forward = Some(&NOP_REQ);
                        }
                    }
                }
            }
            18 | 19 => {
                // ChangeProperty / DeleteProperty: drop anything that names a synthetic window,
                // either as the target or as the HUD's WM_TRANSIENT_FOR owner.
                let transient_for_synthetic = op == 18
                    && get_u32(body, 4) == ATOM_WM_TRANSIENT_FOR
                    && SharedState::is_synthetic_xid(get_u32(body, 20));
                if SharedState::is_synthetic_xid(get_u32(body, 0)) || transient_for_synthetic {
                    forward = Some(&NOP_REQ);
                }
            }
            3 if SharedState::is_synthetic_xid(get_u32(body, 0)) => {
                // GetWindowAttributes: an ordinary, viewable InputOutput window
                let mut r = vec![0u8; 44];
                r[0] = 1;
                put_u32(&mut r, 4, 3);
                put_u16(&mut r, 12, 1);
                r[26] = 2;
                pending
                    .lock()
                    .unwrap()
                    .insert(seq, PendingAction::ReplaceReply(r));
                forward = Some(&DUMMY_REPLY_REQ);
            }
            15 if SharedState::is_synthetic_xid(get_u32(body, 0)) => {
                // QueryTree: a childless direct child of the root
                let mut r = vec![0u8; 32];
                r[0] = 1;
                put_u32(&mut r, 8, root_win);
                put_u32(&mut r, 12, root_win);
                pending
                    .lock()
                    .unwrap()
                    .insert(seq, PendingAction::ReplaceReply(r));
                forward = Some(&DUMMY_REPLY_REQ);
            }
            12 | 42 if SharedState::is_synthetic_xid(get_u32(body, 0)) => {
                // ConfigureWindow (raise) / SetInputFocus: map to a Wayland activation
                if op == 42 {
                    shared.wl.send(WlCmd::ActivateWindow {
                        xid: get_u32(body, 0),
                    });
                }
                forward = Some(&NOP_REQ);
            }
            _ if xinput_major != 0 && op == xinput_major && sub == 46 => {
                // XISelectEvents: detect raw key/button subscription
                let num_mask = get_u16(body, 4) as usize;
                let mut off = 8usize;
                let mut want_raw = false;
                let mut m = meta.write().unwrap();
                for _ in 0..num_mask {
                    if off + 4 > body.len() {
                        break;
                    }
                    let mask_len_u32 = get_u16(body, off + 2) as usize;
                    off += 4;
                    let mask_bytes = mask_len_u32 * 4;
                    if off + mask_bytes > body.len() {
                        break;
                    }
                    let mb = &body[off..off + mask_bytes];
                    let has_bit = |bit: usize| -> bool {
                        mb.get(bit / 8).is_some_and(|b| (b & (1 << (bit % 8))) != 0)
                    };
                    if has_bit(13) {
                        m.xi_raw_key_press = true;
                        want_raw = true;
                    }
                    if has_bit(14) {
                        m.xi_raw_key_release = true;
                        want_raw = true;
                    }
                    if has_bit(15) {
                        m.xi_raw_button_press = true;
                        want_raw = true;
                    }
                    if has_bit(16) {
                        m.xi_raw_button_release = true;
                        want_raw = true;
                    }
                    off += mask_bytes;
                }
                if want_raw {
                    debug!(
                        client = cid,
                        "proxy XISelectEvents raw input hooked to evdev"
                    );
                }
            }
            _ if shape_major != 0 && op == shape_major => {
                match huds.translate_shape(get_u32(body, 4), &full_pkt) {
                    Some(ShapeRequest::Send(patched)) => owned_override = Some(patched),
                    Some(ShapeRequest::Drop) => forward = Some(&NOP_REQ),
                    None => {}
                }
            }
            _ if xtest_major != 0 && op == xtest_major && sub == 2 => {
                // XTestFakeInput -> route to Wayland virtual keyboard / uinput!
                let evtype = body.first().copied().unwrap_or(0);
                let detail = body.get(1).copied().unwrap_or(0);
                if (evtype == 2 || evtype == 3) && (8..255).contains(&detail) {
                    let pressed = evtype == 2;
                    let evdev_code = (detail - 8) as u16;
                    debug!(
                        x11_keycode = detail,
                        evdev_code, pressed, "proxy XTestFakeInput -> Wayland inject"
                    );
                    shared.wl.send(WlCmd::Key {
                        evdev_code,
                        pressed,
                    });
                }
                forward = Some(&NOP_REQ);
            }
            _ => {}
        }

        let out_bytes: Option<&[u8]> = if let Some(ref patched) = owned_override {
            Some(patched.as_slice())
        } else {
            forward
        };

        if let Some(bytes) = out_bytes
            && u_write.write_all(bytes).await.is_err()
        {
            break;
        }
    }

    evdev_fwd_task.abort();
    u2c_task.abort();
    c_writer_task.abort();
    debug!(client = cid, "X11 proxy client disconnected");
    Ok(())
}

// 4-byte X11 NoOperation request (advances upstream sequence number by 1 with zero side effects)
const NOP_REQ: [u8; 4] = [127, 0, 1, 0];
// 4-byte X11 GetInputFocus request (always returns a 32-byte reply advancing sequence by 1)
const DUMMY_REPLY_REQ: [u8; 4] = [43, 0, 1, 0];

const CW_OVERRIDE_REDIRECT: u32 = 1 << 9;

/// Patch a core `CreateWindow` (op=1) packet to ensure `CWOverrideRedirect = 1`.
fn patch_create_window_override_redirect(pkt: &[u8]) -> Option<Vec<u8>> {
    // Only handles standard (non-BigRequest) CreateWindow: 4-byte hdr + 28-byte fixed body + value_list
    if pkt.len() < 32 || get_u16(pkt, 2) == 0 {
        return None;
    }
    patch_cw_mask_and_list(pkt, 28, 32)
}

/// Patch a core `ChangeWindowAttributes` (op=2) packet if it touches `CWOverrideRedirect`
/// so it cannot clear override-redirect back to 0.
fn patch_change_attrs_override_redirect(pkt: &[u8]) -> Option<Vec<u8>> {
    if pkt.len() < 12 || get_u16(pkt, 2) == 0 {
        return None;
    }
    let mask = get_u32(pkt, 8);
    if (mask & CW_OVERRIDE_REDIRECT) == 0 {
        return None;
    }
    patch_cw_mask_and_list(pkt, 8, 12)
}

fn patch_cw_mask_and_list(pkt: &[u8], mask_off: usize, list_off: usize) -> Option<Vec<u8>> {
    let mask = get_u32(pkt, mask_off);
    let slot = (mask & (CW_OVERRIDE_REDIRECT - 1)).count_ones() as usize;
    let byte_pos = list_off + slot * 4;

    if (mask & CW_OVERRIDE_REDIRECT) != 0 {
        if byte_pos + 4 > pkt.len() {
            return None;
        }
        let mut out = pkt.to_vec();
        put_u32(&mut out, byte_pos, 1);
        Some(out)
    } else {
        if byte_pos > pkt.len() {
            return None;
        }
        let old_words = get_u16(pkt, 2);
        let new_words = old_words.checked_add(1)?;
        let mut out = Vec::with_capacity(pkt.len() + 4);
        out.extend_from_slice(&pkt[..byte_pos]);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&pkt[byte_pos..]);
        put_u16(&mut out, 2, new_words);
        put_u32(&mut out, mask_off, mask | CW_OVERRIDE_REDIRECT);
        Some(out)
    }
}

fn parse_root_window_from_setup(hdr: &[u8; 8], body: &[u8]) -> Option<u32> {
    if hdr[0] != 1 || body.len() < 32 {
        return None;
    }
    let vendor_len = u16::from_le_bytes([body[16], body[17]]) as usize;
    let num_formats = body[21] as usize;
    let screen_off = 32 + pad4(vendor_len) + num_formats * 8;
    if body.len() < screen_off + 4 {
        return None;
    }
    Some(u32::from_le_bytes([
        body[screen_off],
        body[screen_off + 1],
        body[screen_off + 2],
        body[screen_off + 3],
    ]))
}

fn build_prop_reply(typ: u32, format: u8, data: &[u8]) -> Vec<u8> {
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
    put_u32(&mut r, 4, (padded / 4) as u32);
    put_u32(&mut r, 8, typ);
    put_u32(&mut r, 12, 0);
    put_u32(&mut r, 16, value_len);
    r[32..32 + data.len()].copy_from_slice(data);
    r
}

fn build_xi_raw_event(
    xinput_major: u8,
    evtype: u16,
    deviceid: u16,
    time: u32,
    detail: u32,
) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    e[0] = 35; // GE_Generic
    e[1] = xinput_major;
    put_u32(&mut e, 4, 0);
    put_u16(&mut e, 8, evtype);
    put_u16(&mut e, 10, deviceid);
    put_u32(&mut e, 12, time);
    put_u32(&mut e, 16, detail);
    put_u16(&mut e, 20, deviceid);
    put_u16(&mut e, 22, 0);
    put_u32(&mut e, 24, 0);
    e
}

fn build_core_key_event(pressed: bool, keycode: u8, time: u32, root: u32, mods: u16) -> Vec<u8> {
    let mut e = vec![0u8; 32];
    e[0] = if pressed { 2 } else { 3 };
    e[1] = keycode;
    put_u32(&mut e, 4, time);
    put_u32(&mut e, 8, root);
    put_u32(&mut e, 12, root);
    put_u32(&mut e, 16, 0);
    put_u16(&mut e, 28, mods);
    e[30] = 1;
    e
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_create_window_inserting_override_redirect() {
        // CreateWindow with mask = CWBackPixel (1<<1) | CWEventMask (1<<11)
        let mut pkt = vec![0u8; 40];
        pkt[0] = 1;
        put_u16(&mut pkt, 2, 10); // 40 bytes = 10 words
        let mask: u32 = (1 << 1) | (1 << 11);
        put_u32(&mut pkt, 28, mask);
        put_u32(&mut pkt, 32, 0x1111_1111); // bit 1
        put_u32(&mut pkt, 36, 0x2222_2222); // bit 11

        let patched = patch_create_window_override_redirect(&pkt).unwrap();
        assert_eq!(patched.len(), 44);
        assert_eq!(get_u16(&patched, 2), 11);
        assert_eq!(get_u32(&patched, 28), mask | CW_OVERRIDE_REDIRECT);
        assert_eq!(get_u32(&patched, 32), 0x1111_1111); // bit 1 stays first
        assert_eq!(get_u32(&patched, 36), 1); // bit 9 inserted in order
        assert_eq!(get_u32(&patched, 40), 0x2222_2222); // bit 11 shifted after bit 9
    }

    #[test]
    fn patches_create_window_updating_existing_override_redirect() {
        let mut pkt = vec![0u8; 40];
        pkt[0] = 1;
        put_u16(&mut pkt, 2, 10);
        let mask: u32 = (1 << 1) | CW_OVERRIDE_REDIRECT;
        put_u32(&mut pkt, 28, mask);
        put_u32(&mut pkt, 32, 0xaaaa_aaaa);
        put_u32(&mut pkt, 36, 0); // override_redirect = 0

        let patched = patch_create_window_override_redirect(&pkt).unwrap();
        assert_eq!(patched.len(), 40);
        assert_eq!(get_u16(&patched, 2), 10);
        assert_eq!(get_u32(&patched, 36), 1);
    }
}
