use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

use crate::desktop;

/// Keeps the dictation window from being tiled, focused or decorated.
const NIRI_RULE: &str = r#"window-rule {
    match app-id="^quick-land-hud$"
    open-floating true
    open-focused false
    default-floating-position x=0 y=20 relative-to="bottom"
    draw-border-with-background false
    focus-ring { off; }
    border { off; }
    shadow { off; }
}
"#;

/// Looks through every `.kdl` file next to the config, since it can include others.
fn niri_rule_present() -> bool {
    let config = std::env::var_os("NIRI_CONFIG")
        .map(PathBuf::from)
        .or_else(|| {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
            Some(base.join("niri/config.kdl"))
        });
    let Some(dir) = config.as_deref().and_then(Path::parent) else {
        return false;
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "kdl"))
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .any(|text| text.contains(crate::hud::APP_ID))
}

struct ProbeGlobals {
    found: Vec<String>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ProbeGlobals {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = event {
            state.found.push(interface);
        }
    }
}

pub async fn run_doctor() -> i32 {
    println!("quick-land doctor, checking your Wayland environment\n");
    let mut errors = 0;
    let mut warnings = 0;

    // 1. Wayland session
    match std::env::var("WAYLAND_DISPLAY") {
        Ok(d) if !d.is_empty() => ok("Wayland display", &format!("WAYLAND_DISPLAY={d}")),
        _ => {
            fail(
                "Wayland display",
                "WAYLAND_DISPLAY is not set (are you on Wayland?)",
            );
            errors += 1;
        }
    }

    // 2. Claude Desktop binary
    let claude_path = find_claude_desktop();
    match &claude_path {
        Some(p) => ok("Claude Desktop", p),
        None => {
            fail(
                "Claude Desktop",
                "claude-desktop not found in PATH or /usr/lib/claude-desktop/claude-desktop",
            );
            errors += 1;
        }
    }

    // 3. evdev read access (/dev/input/event*)
    let (readable, total) = count_readable_evdev();
    if readable > 0 {
        ok(
            "Global key capture (evdev)",
            &format!("{readable}/{total} input devices readable"),
        );
    } else {
        fail(
            "Global key capture (evdev)",
            "no readable /dev/input/event* devices, run: sudo usermod -aG input $USER && re-login",
        );
        errors += 1;
    }

    // 4. Wayland protocols
    let globals = probe_wayland_globals();
    let has_vk = globals
        .iter()
        .any(|g| g == "zwp_virtual_keyboard_manager_v1");
    let has_toplevel = globals
        .iter()
        .any(|g| g == "zwlr_foreign_toplevel_manager_v1");
    let has_dc = globals
        .iter()
        .any(|g| crate::data_control::INTERFACES.contains(&g.as_str()));
    let has_uinput = Path::new("/dev/uinput")
        .metadata()
        .map(|_| {
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/uinput")
                .is_ok()
        })
        .unwrap_or(false);

    if has_vk {
        ok("Key injection", "zwp_virtual_keyboard_manager_v1 supported");
    } else if globals.iter().any(|g| g == "org_kde_kwin_fake_input") {
        ok("Key injection", "allowed by KWin");
    } else if has_uinput {
        ok("Key injection", "/dev/uinput writable");
    } else if desktop::is_gnome() {
        ok("Key injection", "through GNOME's remote control interface");
    } else if desktop::is_kde() {
        fail(
            "Key injection",
            "KWin hasn't allowed it yet, run: quick-land install-desktop",
        );
        errors += 1;
    } else {
        fail(
            "Key injection",
            "neither zwp_virtual_keyboard_manager_v1 nor writable /dev/uinput found",
        );
        errors += 1;
    }

    if has_dc {
        ok("Clipboard", "data control protocol supported");
    } else if desktop::is_gnome() {
        ok("Clipboard", "shared by GNOME");
    } else {
        warn(
            "Clipboard",
            "no data control protocol, pasting may not work",
        );
        warnings += 1;
    }

    if has_toplevel {
        ok(
            "Active window",
            "zwlr_foreign_toplevel_manager_v1 supported",
        );
    } else if desktop::is_gnome() || desktop::is_kde() {
        ok("Active window", "through accessibility");
    } else {
        warn(
            "Active window",
            "zwlr_foreign_toplevel_manager_v1 unavailable, relying on accessibility",
        );
        warnings += 1;
    }

    // niri: without a rule the HUD opens as a focused window, which cancels the dictation
    if std::env::var_os("NIRI_SOCKET").is_some() {
        if niri_rule_present() {
            ok("niri window rule", "found");
        } else {
            fail(
                "niri window rule",
                "missing, add this to ~/.config/niri/config.kdl:",
            );
            println!("\n{NIRI_RULE}");
            errors += 1;
        }
    }

    // 5. AT-SPI2 bus
    match check_atspi().await {
        Ok(addr) => ok("AT-SPI2 accessibility bus", &addr),
        Err(e) => {
            fail(
                "AT-SPI2 accessibility bus",
                &format!("unreachable ({e}), Quick Write needs AT-SPI2 to read text fields"),
            );
            errors += 1;
        }
    }

    // 6. toolkit-accessibility gsetting
    if let Ok(out) = Command::new("gsettings")
        .args([
            "get",
            "org.gnome.desktop.interface",
            "toolkit-accessibility",
        ])
        .output()
    {
        let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if val == "true" {
            ok("GTK/Electron accessibility", "toolkit-accessibility = true");
        } else {
            warn(
                "GTK/Electron accessibility",
                "toolkit-accessibility is false, run: gsettings set org.gnome.desktop.interface toolkit-accessibility true",
            );
            warnings += 1;
        }
    }

    // 7. /tmp/.X11-unix writable
    let x11_dir = Path::new("/tmp/.X11-unix");
    let x11_ok = x11_dir.exists()
        && x11_dir
            .metadata()
            .map(|m| (m.permissions().mode() & 0o222) != 0)
            .unwrap_or(false);
    if x11_ok {
        ok("Virtual X11 socket dir", "/tmp/.X11-unix is writable");
    } else {
        warn(
            "Virtual X11 socket dir",
            "/tmp/.X11-unix may not be writable",
        );
        warnings += 1;
    }

    println!();
    if errors == 0 && warnings == 0 {
        println!(
            "\x1b[32mAll checks passed!\x1b[0m Run `quick-land run` to launch Claude Desktop with Quick Write on Wayland."
        );
        0
    } else if errors == 0 {
        println!(
            "\x1b[33mReady with {warnings} warning(s).\x1b[0m Run `quick-land run` to launch Claude Desktop."
        );
        0
    } else {
        println!(
            "\x1b[31m{errors} check(s) failed\x1b[0m ({warnings} warning(s)). Fix the items marked [FAIL] above."
        );
        1
    }
}

pub fn find_claude_desktop() -> Option<String> {
    for candidate in [
        "/usr/bin/claude-desktop",
        "/usr/local/bin/claude-desktop",
        "/usr/lib/claude-desktop/claude-desktop",
    ] {
        if Path::new(candidate).exists() {
            return Some(candidate.to_string());
        }
    }
    if let Ok(out) = Command::new("which").arg("claude-desktop").output()
        && out.status.success()
    {
        let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !p.is_empty() {
            return Some(p);
        }
    }
    None
}

fn count_readable_evdev() -> (usize, usize) {
    let Ok(rd) = std::fs::read_dir("/dev/input") else {
        return (0, 0);
    };
    let mut readable = 0;
    let mut total = 0;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with("event"))
        {
            total += 1;
            if std::fs::File::open(&p).is_ok() {
                readable += 1;
            }
        }
    }
    (readable, total)
}

fn probe_wayland_globals() -> Vec<String> {
    let Ok(conn) = Connection::connect_to_env() else {
        return vec![];
    };
    let mut queue = conn.new_event_queue::<ProbeGlobals>();
    let qh = queue.handle();
    let mut state = ProbeGlobals { found: Vec::new() };
    conn.display().get_registry(&qh, ());
    let _ = queue.roundtrip(&mut state);
    state.found
}

async fn check_atspi() -> anyhow::Result<String> {
    let conn = zbus::Connection::session().await?;
    let addr: String = conn
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    Ok(addr)
}

fn ok(label: &str, detail: &str) {
    println!("  \x1b[32m[ OK ]\x1b[0m {label}: {detail}");
}

fn warn(label: &str, detail: &str) {
    println!("  \x1b[33m[WARN]\x1b[0m {label}: {detail}");
}

fn fail(label: &str, detail: &str) {
    println!("  \x1b[31m[FAIL]\x1b[0m {label}: {detail}");
}
