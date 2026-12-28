use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};

use crate::clipboard::Format;

#[derive(Debug, Clone)]
pub struct WindowRect {
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone)]
pub struct ActiveWindow {
    pub xid: u32,
    pub pid: u32,
    pub app_id: String,
    pub exe: String,
    pub title: String,
    pub bounds: WindowRect,
}

impl Default for ActiveWindow {
    fn default() -> Self {
        Self {
            xid: 0,
            pid: 0,
            app_id: String::new(),
            exe: String::new(),
            title: String::new(),
            bounds: WindowRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ScreenGeometry {
    pub width: u16,
    pub height: u16,
}

impl ScreenGeometry {
    fn full(self) -> WindowRect {
        WindowRect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }
}

impl Default for ScreenGeometry {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum InputEvent {
    Key {
        evdev_code: u16,
        pressed: bool,
        repeat: bool,
        time_ms: u32,
    },
    Button {
        button: u8,
        pressed: bool,
        time_ms: u32,
    },
}

/// Work for the Wayland thread.
pub enum WlCmd {
    Key {
        evdev_code: u16,
        pressed: bool,
    },
    /// Focus the Wayland toplevel that was exposed under this synthetic XID.
    ActivateWindow {
        xid: u32,
    },
    SetClipboard(Vec<Format>),
    /// Drop the clipboard contents we published, if they are still current.
    ClearClipboard,
    /// Ask the current clipboard owner for `mime`; the read end of the pipe goes to `reply`.
    ReadClipboard {
        mime: String,
        reply: std::sync::mpsc::Sender<OwnedFd>,
    },
}

/// Interrupts a thread blocked in `poll`.
pub struct Waker(OwnedFd);

impl Waker {
    pub fn new() -> std::io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub fn wake(&self) {
        let one = 1u64.to_ne_bytes();
        unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()) };
    }

    /// Block until `other` is readable or [`Waker::wake`] was called.
    pub fn wait(&self, other: BorrowedFd<'_>, timeout: Option<Duration>) {
        crate::clipboard::poll_in(&[other.as_raw_fd(), self.0.as_raw_fd()], timeout);
        let mut buf = [0u8; 8];
        unsafe { libc::read(self.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    }
}

/// Sends commands to the Wayland thread and wakes it up.
pub struct WlSender {
    tx: mpsc::UnboundedSender<WlCmd>,
    wake: Arc<Waker>,
}

impl WlSender {
    pub fn new(tx: mpsc::UnboundedSender<WlCmd>, wake: Arc<Waker>) -> Self {
        Self { tx, wake }
    }

    pub fn send(&self, cmd: WlCmd) {
        let _ = self.tx.send(cmd);
        self.wake.wake();
    }
}

/// Synthetic window IDs live above the 29-bit range the X11 protocol allows for real
/// resource IDs ("the top three bits are guaranteed to be zero"), so they can never collide
/// with a window, pixmap or GC that XWayland handed out to a client.
const SYNTHETIC_BASE: u32 = 0x4000_0000;
/// Sub-range for windows known only through AT-SPI2 (compositors without foreign-toplevel).
const SYNTHETIC_PID_BASE: u32 = 0x5000_0000;
const SYNTHETIC_LOW_MASK: u32 = 0x0fff_ffff;

/// How far apart a compositor focus change and the app's own AT-SPI2 `window:activate`
/// may be and still be considered the same event.
const ACTIVATE_PAIRING: Duration = Duration::from_millis(600);
const REMEMBERED_WINDOWS: usize = 16;

/// Facts used to work out which process owns the focused Wayland toplevel, since
/// `zwlr_foreign_toplevel_manager_v1` does not expose PIDs.
#[derive(Default)]
struct PidHints {
    by_app_id: HashMap<String, u32>,
    last_activate: Option<(u32, Instant)>,
    toplevel_since: Option<Instant>,
}

pub struct SharedState {
    pub active: RwLock<ActiveWindow>,
    /// Recently focused windows, so queries about a window that just lost focus stay truthful.
    recent: RwLock<VecDeque<ActiveWindow>>,
    hints: Mutex<PidHints>,
    /// Signalled when the focused toplevel's process could not be determined.
    pub pid_wanted: tokio::sync::Notify,
    /// Set once the compositor reports toplevels; AT-SPI2 then only refines PID and bounds.
    pub has_toplevels: AtomicBool,
    /// A Quick Write card was just shown and should get the keyboard
    pub card_wants_focus: AtomicBool,
    /// A Quick Write card is on screen
    pub card_open: AtomicBool,
    pub screen: RwLock<ScreenGeometry>,
    pub keymap_bits: RwLock<[u8; 32]>,
    pub modifier_mask: AtomicU16,
    pub claude_pid: AtomicU32,
    pub input_tx: broadcast::Sender<InputEvent>,
    pub wl: WlSender,
    /// Set once Claude Desktop's clipboard goes through [`crate::clipboard`].
    pub clipboard_bridged: AtomicBool,
}

impl SharedState {
    pub fn new(wl: WlSender) -> Arc<Self> {
        let (input_tx, _) = broadcast::channel(512);
        Arc::new(Self {
            active: RwLock::new(ActiveWindow::default()),
            recent: RwLock::new(VecDeque::new()),
            hints: Mutex::new(PidHints::default()),
            pid_wanted: tokio::sync::Notify::new(),
            has_toplevels: AtomicBool::new(false),
            card_wants_focus: AtomicBool::new(false),
            card_open: AtomicBool::new(false),
            screen: RwLock::new(ScreenGeometry::default()),
            keymap_bits: RwLock::new([0u8; 32]),
            modifier_mask: AtomicU16::new(0),
            claude_pid: AtomicU32::new(0),
            input_tx,
            wl,
            clipboard_bridged: AtomicBool::new(false),
        })
    }

    pub fn toplevel_xid(serial: u32) -> u32 {
        SYNTHETIC_BASE | (serial & SYNTHETIC_LOW_MASK)
    }

    fn pid_xid(pid: u32) -> u32 {
        SYNTHETIC_PID_BASE | (pid & SYNTHETIC_LOW_MASK)
    }

    pub fn is_synthetic_xid(xid: u32) -> bool {
        matches!(
            xid & !SYNTHETIC_LOW_MASK,
            SYNTHETIC_BASE | SYNTHETIC_PID_BASE
        )
    }

    /// Look up a window previously exposed under a synthetic XID.
    pub fn window(&self, xid: u32) -> Option<ActiveWindow> {
        let active = self.active.read().unwrap();
        if active.xid == xid {
            return Some(active.clone());
        }
        drop(active);
        let recent = self.recent.read().unwrap();
        recent.iter().find(|w| w.xid == xid).cloned()
    }

    fn replace_active(&self, next: ActiveWindow) {
        let mut active = self.active.write().unwrap();
        let prev = std::mem::replace(&mut *active, next);
        let xid = active.xid;
        drop(active);
        let mut recent = self.recent.write().unwrap();
        recent.retain(|w| w.xid != prev.xid && w.xid != xid);
        if prev.xid != 0 {
            recent.push_front(prev);
            recent.truncate(REMEMBERED_WINDOWS);
        }
    }

    pub fn is_claude_active(&self) -> bool {
        let claude_pid = self.claude_pid.load(Ordering::Relaxed);
        let active = self.active.read().unwrap();
        if claude_pid > 0 && active.pid == claude_pid {
            return true;
        }
        is_claude_app_id(&active.app_id) || active.exe.eq_ignore_ascii_case("claude-desktop")
    }

    pub fn update_key_state(&self, evdev_code: u16, pressed: bool) {
        let x11_kc = evdev_code.saturating_add(8);
        if (x11_kc as usize) < 256
            && let Ok(mut bits) = self.keymap_bits.write()
        {
            let byte_idx = (x11_kc / 8) as usize;
            let bit_mask = 1u8 << (x11_kc % 8);
            if pressed {
                bits[byte_idx] |= bit_mask;
            } else {
                bits[byte_idx] &= !bit_mask;
            }
        }
        // Update X11 modifier mask (Shift=1, Control=4, Mod1/Alt=8, Mod4/Super=64, Mod5/AltGr=128)
        let mod_bit: u16 = match evdev_code {
            42 | 54 => 1 << 0,   // Shift_L / Shift_R
            29 | 97 => 1 << 2,   // Control_L / Control_R
            56 => 1 << 3,        // Alt_L
            100 => 1 << 3,       // Alt_R (Mod1)
            125 | 126 => 1 << 6, // Super_L / Super_R
            _ => 0,
        };
        if mod_bit != 0 {
            if pressed {
                self.modifier_mask.fetch_or(mod_bit, Ordering::Relaxed);
            } else {
                self.modifier_mask.fetch_and(!mod_bit, Ordering::Relaxed);
            }
        }
    }

    pub fn update_button_state(&self, button: u8, pressed: bool) {
        let bit: u16 = match button {
            1 => 1 << 8,  // Button1Mask
            2 => 1 << 9,  // Button2Mask
            3 => 1 << 10, // Button3Mask
            _ => 0,
        };
        if bit != 0 {
            if pressed {
                self.modifier_mask.fetch_or(bit, Ordering::Relaxed);
            } else {
                self.modifier_mask.fetch_and(!bit, Ordering::Relaxed);
            }
        }
    }

    /// Feed an AT-SPI2 focus or window-activate event from `pid`.
    ///
    /// Any application may emit focus events, including ones in the background, so when the
    /// compositor tells us the focused toplevel this only fills in that toplevel's PID and
    /// bounds. It never changes which window counts as active.
    pub fn update_active_from_atspi(
        &self,
        pid: u32,
        exe: String,
        title: Option<String>,
        bounds: Option<WindowRect>,
        is_activate: bool,
    ) {
        if self.has_toplevels.load(Ordering::Relaxed) {
            let mut hints = self.hints.lock().unwrap();
            let now = Instant::now();
            if is_activate {
                hints.last_activate = Some((pid, now));
            }
            let just_focused = hints
                .toplevel_since
                .is_some_and(|t| now.duration_since(t) < ACTIVATE_PAIRING);
            let mut active = self.active.write().unwrap();
            if active.pid != pid {
                let belongs = pid_matches_app_id(pid, &active.app_id)
                    || (just_focused
                        && (is_activate || active.pid == 0)
                        && !pid_matches_app_id(active.pid, &active.app_id));
                if !belongs {
                    return;
                }
                active.pid = pid;
                active.exe = exe;
                let app_id = active.app_id.clone();
                hints.by_app_id.insert(app_id, pid);
            }
            if let Some(b) = bounds {
                active.bounds = b;
            }
            return;
        }

        if self.card_open.load(Ordering::Relaxed) && pid == self.claude_pid.load(Ordering::Relaxed)
        {
            // The card is typed into on behalf of the window underneath, which stays the target
            return;
        }

        let xid = Self::pid_xid(pid);
        let current = self.active.read().unwrap().clone();
        let same = current.xid == xid;
        let screen = *self.screen.read().unwrap();
        let next = ActiveWindow {
            xid,
            pid,
            app_id: exe.clone(),
            exe,
            title: title.filter(|t| !t.is_empty()).unwrap_or(if same {
                current.title
            } else {
                String::new()
            }),
            bounds: bounds.unwrap_or(if same { current.bounds } else { screen.full() }),
        };
        self.replace_active(next);
    }

    /// The compositor reports `serial` as the focused toplevel. Returns whether focus moved.
    pub fn update_active_from_toplevel(&self, serial: u32, app_id: &str, title: &str) -> bool {
        let xid = Self::toplevel_xid(serial);
        {
            let mut active = self.active.write().unwrap();
            if active.xid == xid && active.app_id == app_id {
                if active.title != title {
                    active.title = title.to_string();
                }
                return false;
            }
        }

        let claude_pid = self.claude_pid.load(Ordering::Relaxed);
        let pid = if is_claude_app_id(app_id) && claude_pid > 0 {
            claude_pid
        } else {
            let mut hints = self.hints.lock().unwrap();
            hints.toplevel_since = Some(Instant::now());
            let activated = hints
                .last_activate
                .filter(|(_, t)| t.elapsed() < ACTIVATE_PAIRING)
                .map(|(p, _)| p);
            let cached = hints
                .by_app_id
                .get(app_id)
                .copied()
                .filter(|&p| read_proc_exe_name(p).is_some());
            activated
                .filter(|&p| pid_matches_app_id(p, app_id))
                .or(cached)
                .or_else(|| find_pid_for_app_id(app_id))
                .or(activated)
                .unwrap_or(0)
        };

        let exe = read_proc_exe_name(pid).unwrap_or_else(|| app_id.to_string());
        let screen = *self.screen.read().unwrap();
        self.replace_active(ActiveWindow {
            xid,
            pid,
            app_id: app_id.to_string(),
            exe,
            title: title.to_string(),
            bounds: screen.full(),
        });
        if pid == 0 {
            self.pid_wanted.notify_one();
        }
        true
    }

    /// Record the PID found for window `xid`, unless it has been resolved in the meantime.
    pub fn resolve_pid(&self, xid: u32, pid: u32) {
        let mut hints = self.hints.lock().unwrap();
        let mut active = self.active.write().unwrap();
        if active.xid == xid && active.pid == 0 {
            active.pid = pid;
            active.exe = read_proc_exe_name(pid).unwrap_or_default();
            hints.by_app_id.insert(active.app_id.clone(), pid);
        }
    }
}

fn is_claude_app_id(app_id: &str) -> bool {
    matches!(
        app_id.to_lowercase().as_str(),
        "claude" | "claude-desktop" | "com.anthropic.claude"
    )
}

pub fn read_proc_exe_name(pid: u32) -> Option<String> {
    if let Ok(path) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && let Some(name) = path.file_name().and_then(|s| s.to_str())
    {
        return Some(name.to_string());
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn pid_matches_app_id(pid: u32, app_id: &str) -> bool {
    if app_id.is_empty() || pid == 0 {
        return false;
    }
    let lower = app_id.to_lowercase();
    let short = lower.rsplit('.').next().unwrap_or(&lower);
    if let Some(exe) = read_proc_exe_name(pid) {
        let el = exe.to_lowercase();
        if el == lower || el == short || el.contains(short) || short.contains(&el) {
            return true;
        }
    }
    false
}

/// Best-effort scan of `/proc` for user-owned processes matching a Wayland `app_id`.
pub fn find_pid_for_app_id(app_id: &str) -> Option<u32> {
    if app_id.is_empty() {
        return None;
    }
    let my_uid = unsafe { libc::getuid() };
    let lower = app_id.to_lowercase();
    let short = lower.rsplit('.').next().unwrap_or(&lower);

    let entries = std::fs::read_dir("/proc").ok()?;
    let mut best: Option<(u8, u32)> = None;

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Ok(pid) = fname.to_string_lossy().parse::<u32>() else {
            continue;
        };
        // Skip processes owned by other users
        if let Ok(meta) = std::fs::metadata(entry.path()) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != my_uid {
                continue;
            }
        }
        let comm = std::fs::read_to_string(entry.path().join("comm"))
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let exe = std::fs::read_link(entry.path().join("exe"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
            .unwrap_or_default();

        let score = if exe == lower || comm == lower {
            3
        } else if exe == short || comm == short {
            2
        } else if !short.is_empty()
            && short.len() >= 3
            && (exe.contains(short) || comm.contains(short))
        {
            1
        } else {
            0
        };

        if score > 0 && best.is_none_or(|(bs, bp)| score > bs || (score == bs && pid < bp)) {
            best = Some((score, pid));
        }
    }
    best.map(|(_, pid)| pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Arc<SharedState> {
        let (tx, _) = mpsc::unbounded_channel();
        SharedState::new(WlSender::new(tx, Arc::new(Waker::new().unwrap())))
    }

    #[test]
    fn synthetic_ids_never_overlap_real_x11_ids() {
        // Regression: 0x00e0_0000 is an ordinary XWayland client base. Treating it as synthetic
        // made the proxy drop every property Claude Desktop set on its own windows.
        for base in (0u32..0x2000_0000).step_by(0x20_0000) {
            assert!(!SharedState::is_synthetic_xid(base));
            assert!(!SharedState::is_synthetic_xid(base | 0x1f_ffff));
        }
        assert!(SharedState::is_synthetic_xid(SharedState::toplevel_xid(1)));
        assert!(SharedState::is_synthetic_xid(SharedState::pid_xid(
            4_194_304
        )));
        assert!(!SharedState::is_synthetic_xid(0));
    }

    #[test]
    fn background_atspi_focus_does_not_steal_the_active_window() {
        let st = shared();
        st.has_toplevels.store(true, Ordering::Relaxed);
        assert!(st.update_active_from_toplevel(7, "no-such-app-id", "Editor"));
        let before = st.active.read().unwrap().xid;
        st.hints.lock().unwrap().toplevel_since = None;
        st.update_active_from_atspi(std::process::id(), "other".into(), None, None, false);
        let after = st.active.read().unwrap().clone();
        assert_eq!(after.xid, before);
        assert_ne!(after.pid, std::process::id());
    }

    #[test]
    fn title_changes_keep_the_same_window_and_old_windows_stay_queryable() {
        let st = shared();
        assert!(st.update_active_from_toplevel(1, "a-app", "one"));
        assert!(!st.update_active_from_toplevel(1, "a-app", "two"));
        assert!(st.update_active_from_toplevel(2, "b-app", "other"));
        let old = st.window(SharedState::toplevel_xid(1)).unwrap();
        assert_eq!(old.title, "two");
        assert_eq!(old.app_id, "a-app");
    }
}
