use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use evdev::{Device, InputEventKind, Key};
use tracing::{debug, info, warn};

use crate::state::{InputEvent, SharedState};

pub const VIRTUAL_DEVICE_NAME: &str = "quick-land-virtual-keyboard";

fn is_relevant_device(dev: &Device) -> bool {
    if let Some(name) = dev.name()
        && name.contains(VIRTUAL_DEVICE_NAME)
    {
        return false;
    }
    let Some(keys) = dev.supported_keys() else {
        return false;
    };
    let is_keyboard = keys.contains(Key::KEY_A)
        || keys.contains(Key::KEY_RIGHTCTRL)
        || keys.contains(Key::KEY_LEFTCTRL)
        || keys.contains(Key::KEY_ESC);
    let is_mouse = keys.contains(Key::BTN_LEFT) || keys.contains(Key::BTN_RIGHT);
    is_keyboard || is_mouse
}

pub async fn run_evdev_listener(state: Arc<SharedState>) {
    let start = Instant::now();
    let watched: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();

    if let Some(path) = std::env::var_os("QUICK_LAND_INPUT_FIFO") {
        warn!(path = %path.display(), "reading keys from a FIFO instead of real input devices");
        return run_fifo_listener(state, PathBuf::from(path), start).await;
    }

    loop {
        match std::fs::read_dir("/dev/input") {
            Ok(entries) => {
                let mut opened_any = false;
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if !fname.starts_with("event") || watched.lock().unwrap().contains(&path) {
                        continue;
                    }
                    match Device::open(&path) {
                        Ok(dev) => {
                            if !is_relevant_device(&dev) {
                                continue;
                            }
                            let name = dev.name().unwrap_or("unknown").to_string();
                            match dev.into_event_stream() {
                                Ok(mut stream) => {
                                    watched.lock().unwrap().insert(path.clone());
                                    let watched_dev = Arc::clone(&watched);
                                    opened_any = true;
                                    info!(path = %path.display(), device = %name, "watching input device");
                                    let st = Arc::clone(&state);
                                    let p_clone = path.clone();
                                    tokio::spawn(async move {
                                        loop {
                                            match stream.next_event().await {
                                                Ok(ev) => {
                                                    let t = start.elapsed().as_millis() as u32;
                                                    if let InputEventKind::Key(key) = ev.kind() {
                                                        let val = ev.value();
                                                        let code = key.code();
                                                        match code {
                                                            // Mouse buttons (BTN_LEFT=272, BTN_RIGHT=273, BTN_MIDDLE=274)
                                                            272..=274 => {
                                                                let btn = match code {
                                                                    272 => 1,
                                                                    274 => 2,
                                                                    273 => 3,
                                                                    _ => 1,
                                                                };
                                                                let pressed = val != 0;
                                                                st.update_button_state(
                                                                    btn, pressed,
                                                                );
                                                                let _ = st.input_tx.send(
                                                                    InputEvent::Button {
                                                                        button: btn,
                                                                        pressed,
                                                                        time_ms: t,
                                                                    },
                                                                );
                                                            }
                                                            0..=247 => {
                                                                // Ignore kernel auto-repeat (val == 2); XInput2 hold detection
                                                                // expects only true press (1) and release (0) transitions.
                                                                if val == 2 {
                                                                    continue;
                                                                }
                                                                let pressed = val != 0;
                                                                st.update_key_state(code, pressed);
                                                                let _ = st.input_tx.send(
                                                                    InputEvent::Key {
                                                                        evdev_code: code,
                                                                        pressed,
                                                                        repeat: false,
                                                                        time_ms: t,
                                                                    },
                                                                );
                                                            }
                                                            _ => {}
                                                        }
                                                    }
                                                }
                                                Err(e) => {
                                                    debug!(path = %p_clone.display(), error = %e, "input device stream closed");
                                                    // Lets a device that comes back on the same path be picked up
                                                    watched_dev.lock().unwrap().remove(&p_clone);
                                                    break;
                                                }
                                            }
                                        }
                                    });
                                }
                                Err(e) => {
                                    debug!(path = %path.display(), error = %e, "could not create event stream");
                                }
                            }
                        }
                        Err(_) => {
                            // Permission denied or busy — doctor command explains how to join `input` group
                        }
                    }
                }
                if watched.lock().unwrap().is_empty() && !opened_any {
                    warn!(
                        "no readable /dev/input/event* keyboard devices found (is your user in the `input` group?)"
                    );
                }
            }
            Err(e) => {
                warn!(error = %e, "failed to read /dev/input");
            }
        }

        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Test hook: reads `down <evdev code>` / `up <evdev code>` lines, so the whole bridge can be
/// exercised without pressing keys in the user's own session.
async fn run_fifo_listener(state: Arc<SharedState>, path: PathBuf, start: Instant) {
    use tokio::io::AsyncBufReadExt;
    // Opened read-write so the FIFO never reports EOF between writers
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) => {
            warn!(error = %e, "could not open input FIFO");
            return;
        }
    };
    let Ok(rx) = tokio::net::unix::pipe::Receiver::from_file(file) else {
        warn!("input path is not a FIFO");
        return;
    };
    let mut lines = tokio::io::BufReader::new(rx).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Some((verb, code)) = line.split_once(' ') else {
            continue;
        };
        let (Ok(evdev_code @ 0..=247), pressed) = (code.trim().parse::<u16>(), verb == "down")
        else {
            continue;
        };
        state.update_key_state(evdev_code, pressed);
        let _ = state.input_tx.send(InputEvent::Key {
            evdev_code,
            pressed,
            repeat: false,
            time_ms: start.elapsed().as_millis() as u32,
        });
    }
}
