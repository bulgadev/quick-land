use std::collections::HashMap;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use crate::clipboard::{Format, FromWayland, Names};
use crate::injector::UinputInjector;
use crate::keymap::VIRTUAL_XKB_KEYMAP;
use crate::state::{ScreenGeometry, SharedState, Waker, WlCmd};

struct ToplevelInfo {
    /// Never reused, unlike Wayland object IDs.
    serial: u32,
    handle: ZwlrForeignToplevelHandleV1,
    title: String,
    app_id: String,
    activated: bool,
}

struct WaylandApp {
    shared: Arc<SharedState>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// The user's own XKB keymap. Claude Desktop looks keycodes up in the X11 mapping, which
    /// XWayland derives from this one, so injecting with it keeps Ctrl+V on the V key.
    seat_keymap: Option<(OwnedFd, u32)>,
    vk_manager: Option<ZwpVirtualKeyboardManagerV1>,
    vk: Option<ZwpVirtualKeyboardV1>,
    vk_mods: u32,
    toplevel_manager: Option<ZwlrForeignToplevelManagerV1>,
    toplevels: HashMap<u32, ToplevelInfo>,
    next_serial: u32,
    dc_manager: Option<ZwlrDataControlManagerV1>,
    dc_device: Option<ZwlrDataControlDeviceV1>,
    dc_source: Option<ZwlrDataControlSourceV1>,
    clipboard: Vec<Format>,
    /// MIME types announced so far for each live offer
    offers: HashMap<ObjectId, Vec<String>>,
    /// The clipboard contents of whichever other application owns it
    current_offer: Option<ZwlrDataControlOfferV1>,
    clip_tx: std::sync::mpsc::Sender<FromWayland>,
    clip_wake: Arc<Waker>,
    names: Names,
    uinput: Option<UinputInjector>,
    start: Instant,
}

impl WaylandApp {
    fn ensure_virtual_keyboard(&mut self, qh: &QueueHandle<Self>) {
        if self.vk.is_some() {
            return;
        }
        let (Some(mgr), Some(seat)) = (&self.vk_manager, &self.seat) else {
            return;
        };
        let vk = mgr.create_virtual_keyboard(seat, qh, ());
        let own_layout = self.seat_keymap.is_some();
        let keymap = match self.seat_keymap.take() {
            Some(k) => Ok(k),
            None => create_keymap_memfd(VIRTUAL_XKB_KEYMAP.as_bytes()),
        };
        match keymap {
            Ok((fd, size)) => {
                // wl_keyboard::KeymapFormat::XkbV1 = 1
                vk.keymap(1, fd.as_fd(), size);
                info!(
                    own_layout,
                    "initialized Wayland zwp_virtual_keyboard_v1 injector"
                );
                self.vk = Some(vk);
            }
            Err(e) => {
                warn!(error = %e, "failed to upload XKB keymap to virtual keyboard");
            }
        }
    }

    fn ensure_data_control_device(&mut self, qh: &QueueHandle<Self>) {
        if self.dc_device.is_some() {
            return;
        }
        let (Some(mgr), Some(seat)) = (&self.dc_manager, &self.seat) else {
            return;
        };
        let dev = mgr.get_data_device(seat, qh, ());
        info!("initialized Wayland zwlr_data_control_v1 clipboard bridge");
        self.dc_device = Some(dev);
    }

    fn handle(&mut self, cmd: WlCmd, qh: &QueueHandle<Self>) {
        match cmd {
            WlCmd::SetClipboard(formats) => self.set_clipboard(formats, qh),
            WlCmd::ClearClipboard => {
                if let (Some(src), Some(dev)) = (self.dc_source.take(), &self.dc_device) {
                    dev.set_selection(None);
                    src.destroy();
                }
            }
            WlCmd::ReadClipboard { mime, reply } => {
                if let (Some(offer), Ok((read, write))) = (&self.current_offer, pipe()) {
                    offer.receive(mime, write.as_fd());
                    let _ = reply.send(read);
                }
            }
            WlCmd::ActivateWindow { xid } => {
                let target = self
                    .toplevels
                    .values()
                    .find(|t| SharedState::toplevel_xid(t.serial) == xid);
                match (target, &self.seat) {
                    (Some(t), Some(seat)) => {
                        debug!(app_id = %t.app_id, title = %t.title, "activating Wayland toplevel");
                        t.handle.activate(seat);
                    }
                    _ => debug!(
                        xid = format_args!("0x{xid:x}"),
                        "no Wayland toplevel to activate"
                    ),
                }
            }
            WlCmd::Key {
                evdev_code,
                pressed,
            } => {
                self.inject_key(evdev_code, pressed);
            }
        }
    }

    fn inject_key(&mut self, evdev_code: u16, pressed: bool) {
        if let Some(vk) = &self.vk {
            let t = self.start.elapsed().as_millis() as u32;
            let state_u32 = if pressed { 1 } else { 0 };
            let mod_bit: u32 = match evdev_code {
                42 | 54 => 1 << 0,   // Shift
                29 | 97 => 1 << 2,   // Control
                56 | 100 => 1 << 3,  // Alt / Mod1
                125 | 126 => 1 << 6, // Super / Mod4
                _ => 0,
            };
            if mod_bit != 0 {
                if pressed {
                    self.vk_mods |= mod_bit;
                } else {
                    self.vk_mods &= !mod_bit;
                }
                vk.key(t, evdev_code as u32, state_u32);
                vk.modifiers(self.vk_mods, 0, 0, 0);
            } else {
                vk.key(t, evdev_code as u32, state_u32);
            }
            debug!(
                evdev_code,
                pressed,
                mods = self.vk_mods,
                "injected key via zwp_virtual_keyboard_v1"
            );
            return;
        }

        // Lazy fallback to /dev/uinput on compositors without zwp_virtual_keyboard_v1 (GNOME, KDE, COSMIC)
        if self.uinput.is_none() {
            match UinputInjector::new() {
                Ok(u) => self.uinput = Some(u),
                Err(e) => {
                    warn!(error = %e, "neither zwp_virtual_keyboard_v1 nor /dev/uinput is available for key injection");
                    return;
                }
            }
        }
        if let Some(u) = &mut self.uinput {
            if let Err(e) = u.send_key(evdev_code, pressed) {
                warn!(error = %e, "uinput key injection failed");
            } else {
                debug!(evdev_code, pressed, "injected key via /dev/uinput");
            }
        }
    }

    fn set_clipboard(&mut self, formats: Vec<Format>, qh: &QueueHandle<Self>) {
        self.clipboard = formats;
        if let (Some(mgr), Some(dev)) = (&self.dc_manager, &self.dc_device) {
            let src = mgr.create_data_source(qh, ());
            for f in &self.clipboard {
                src.offer(f.name.clone());
            }
            src.offer(self.names.own_mime.clone());
            dev.set_selection(Some(&src));
            if let Some(old) = self.dc_source.replace(src) {
                old.destroy();
            }
            debug!(
                formats = self.clipboard.len(),
                "published clipboard via zwlr_data_control_v1"
            );
        } else if let Some(text) = self
            .clipboard
            .iter()
            .find(|f| f.name.starts_with("text/plain"))
        {
            // Fallback to `wl-copy` if compositor doesn't expose zwlr_data_control_v1
            let bytes = Arc::clone(&text.data);
            std::thread::spawn(move || {
                if let Ok(mut child) = std::process::Command::new("wl-copy")
                    .arg("--type")
                    .arg("text/plain;charset=utf-8")
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(&bytes);
                    }
                    let _ = child.wait();
                }
            });
            debug!("published clipboard via wl-copy fallback");
        }
    }
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    let seat = registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ());
                    state.seat = Some(seat);
                    state.ensure_data_control_device(qh);
                }
                "wl_output" => {
                    registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                }
                "zwp_virtual_keyboard_manager_v1" if state.vk_manager.is_none() => {
                    let mgr = registry.bind::<ZwpVirtualKeyboardManagerV1, _, _>(name, 1, qh, ());
                    state.vk_manager = Some(mgr);
                }
                "zwlr_foreign_toplevel_manager_v1" if state.toplevel_manager.is_none() => {
                    let mgr = registry.bind::<ZwlrForeignToplevelManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    state.toplevel_manager = Some(mgr);
                    state
                        .shared
                        .has_toplevels
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    info!("tracking active windows via zwlr_foreign_toplevel_manager_v1");
                }
                "zwlr_data_control_manager_v1" if state.dc_manager.is_none() => {
                    let mgr = registry.bind::<ZwlrDataControlManagerV1, _, _>(
                        name,
                        version.min(2),
                        qh,
                        (),
                    );
                    state.dc_manager = Some(mgr);
                    state.ensure_data_control_device(qh);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Keyboard)
            && state.keyboard.is_none()
            && state.vk.is_none()
        {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
            && state.vk.is_none()
        {
            state.seat_keymap = Some((fd, size));
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Mode { width, height, .. } = event
            && width > 0
            && height > 0
        {
            if let Ok(mut scr) = state.shared.screen.write() {
                *scr = ScreenGeometry {
                    width: width.min(u16::MAX as i32) as u16,
                    height: height.min(u16::MAX as i32) as u16,
                };
            }
            debug!(width, height, "updated screen geometry from wl_output");
        }
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardManagerV1,
        _: <ZwpVirtualKeyboardManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardV1,
        _: <ZwpVirtualKeyboardV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            let id = toplevel.id().protocol_id();
            let serial = state.next_serial;
            state.next_serial += 1;
            state.toplevels.insert(
                id,
                ToplevelInfo {
                    serial,
                    handle: toplevel,
                    title: String::new(),
                    app_id: String::new(),
                    activated: false,
                },
            );
        }
    }

    wayland_client::event_created_child!(WaylandApp, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(info) = state.toplevels.get_mut(&id) {
                    info.title = title;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(info) = state.toplevels.get_mut(&id) {
                    info.app_id = app_id;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::State { state: raw } => {
                let mut activated = false;
                for chunk in raw.as_chunks::<4>().0 {
                    let s = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    // zwlr_foreign_toplevel_handle_v1::State::Activated == 2
                    if s == 2 {
                        activated = true;
                    }
                }
                if let Some(info) = state.toplevels.get_mut(&id) {
                    info.activated = activated;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                let Some(info) = state.toplevels.get(&id) else {
                    return;
                };
                if info.app_id == crate::hud::APP_ID {
                    // Never the window being dictated into. Only a card asks for focus.
                    if !info.activated
                        && let Some(seat) = &state.seat
                        && state.shared.card_wants_focus.swap(false, Ordering::Relaxed)
                    {
                        debug!("focusing the Quick Write card");
                        info.handle.activate(seat);
                    }
                    return;
                }
                if info.activated {
                    let moved = state.shared.update_active_from_toplevel(
                        info.serial,
                        &info.app_id,
                        &info.title,
                    );
                    if moved {
                        let pid = state.shared.active.read().unwrap().pid;
                        debug!(app_id = %info.app_id, title = %info.title, pid, "active Wayland toplevel changed");
                    }
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.remove(&id);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlManagerV1,
        _: <ZwlrDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: <ZwlrDataControlDeviceV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_device_v1::Event;
        match event {
            Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            Event::Selection { id } => {
                if let Some(old) = state.current_offer.take() {
                    old.destroy();
                }
                let msg = match id {
                    Some(offer) => {
                        let mimes = state.offers.remove(&offer.id()).unwrap_or_default();
                        if mimes.contains(&state.names.own_mime) {
                            offer.destroy();
                            return;
                        }
                        state.current_offer = Some(offer);
                        FromWayland::Offer(mimes)
                    }
                    None => FromWayland::Cleared,
                };
                let _ = state.clip_tx.send(msg);
                state.clip_wake.wake();
            }
            Event::PrimarySelection { id: Some(offer) } => {
                state.offers.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandApp, ZwlrDataControlDeviceV1, [
        wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ())
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        offer: &ZwlrDataControlOfferV1,
        event: <ZwlrDataControlOfferV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_offer_v1::Event;
        if let Event::Offer { mime_type } = event
            && let Some(mimes) = state.offers.get_mut(&offer.id())
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        src: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                let data = state
                    .clipboard
                    .iter()
                    .find(|f| f.name == mime_type)
                    .map(|f| Arc::clone(&f.data));
                // A slow reader must not hold up key injection
                std::thread::spawn(move || {
                    if let Some(data) = data {
                        let _ = std::fs::File::from(fd).write_all(&data);
                    }
                });
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                if state.dc_source.as_ref().is_some_and(|s| s.id() == src.id()) {
                    if let Some(old) = state.dc_source.take() {
                        old.destroy();
                    }
                } else {
                    src.destroy();
                }
            }
            _ => {}
        }
    }
}

fn create_keymap_memfd(bytes: &[u8]) -> Result<(OwnedFd, u32)> {
    let name = std::ffi::CString::new("quick-land-keymap").unwrap();
    let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw_fd < 0 {
        return Err(anyhow::anyhow!(
            "memfd_create failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(raw_fd) };
    file.write_all(bytes)?;
    file.write_all(&[0])?; // NUL-terminated for libxkbcommon
    let len = (bytes.len() + 1) as u32;
    Ok((OwnedFd::from(file), len))
}

pub struct WaylandThread {
    pub shared: Arc<SharedState>,
    pub commands: mpsc::UnboundedReceiver<WlCmd>,
    pub wake: Arc<Waker>,
    /// The display number we serve Claude Desktop on
    pub display_num: u32,
    /// XWayland display whose clipboard to bridge, when Claude Desktop runs through the proxy
    pub clipboard_display: Option<String>,
}

/// Start the Wayland thread and wait until it knows what the compositor supports.
pub fn spawn_wayland_thread(args: WaylandThread) {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("quick-land-wl".into())
        .spawn(move || {
            if let Err(e) = run_wayland_loop(args, ready_tx) {
                warn!(error = %e, "Wayland thread exited with error");
            }
        })
        .expect("failed to spawn Wayland thread");
    let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(2));
}

fn run_wayland_loop(args: WaylandThread, ready: std::sync::mpsc::Sender<()>) -> Result<()> {
    let WaylandThread {
        shared,
        mut commands,
        wake,
        display_num,
        clipboard_display,
    } = args;
    let (clip_tx, clip_rx) = std::sync::mpsc::channel();
    let clip_wake = Arc::new(Waker::new()?);
    let conn = Connection::connect_to_env().context("failed to connect to Wayland display")?;
    let display = conn.display();
    let mut queue = conn.new_event_queue::<WaylandApp>();
    let qh = queue.handle();

    let mut app = WaylandApp {
        shared,
        seat: None,
        keyboard: None,
        seat_keymap: None,
        vk_manager: None,
        vk: None,
        vk_mods: 0,
        toplevel_manager: None,
        toplevels: HashMap::new(),
        next_serial: 1,
        dc_manager: None,
        dc_device: None,
        dc_source: None,
        clipboard: Vec::new(),
        offers: HashMap::new(),
        current_offer: None,
        clip_tx,
        clip_wake,
        names: Names::new(display_num),
        uinput: None,
        start: Instant::now(),
    };

    display.get_registry(&qh, ());
    // Globals, then seat capabilities, then the keyboard's keymap
    for _ in 0..3 {
        queue.roundtrip(&mut app)?;
    }
    app.ensure_virtual_keyboard(&qh);
    if let Some(kbd) = app.keyboard.take() {
        // Only the keymap was needed
        kbd.release();
    }

    if let (Some(display), true) = (clipboard_display, app.dc_device.is_some()) {
        match crate::clipboard::spawn(
            &display,
            &app.names,
            Arc::clone(&app.shared),
            clip_rx,
            Arc::clone(&app.clip_wake),
        ) {
            Ok(()) => app
                .shared
                .clipboard_bridged
                .store(true, std::sync::atomic::Ordering::Relaxed),
            Err(e) => warn!(error = %e, "Claude Desktop will use the regular XWayland clipboard"),
        }
    }
    let _ = ready.send(());

    loop {
        while let Ok(cmd) = commands.try_recv() {
            let is_key = matches!(cmd, WlCmd::Key { .. });
            app.handle(cmd, &qh);
            conn.flush()?;
            if is_key {
                // Tiny pacing between injected key events so Chromium/GTK/Qt never drop Ctrl+V chords
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        }
        queue.dispatch_pending(&mut app)?;
        conn.flush()?;

        if let Some(guard) = conn.prepare_read() {
            wake.wait(conn.as_fd(), None);
            // Reads whatever is there; WouldBlock just means a command woke us up
            match guard.read() {
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() != std::io::ErrorKind::WouldBlock =>
                {
                    return Err(e.into());
                }
                Err(e @ wayland_client::backend::WaylandError::Protocol(_)) => return Err(e.into()),
                _ => {}
            }
        }
    }
}
