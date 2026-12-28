use anyhow::{Context, Result};
use std::time::Duration;

use evdev::uinput::VirtualDeviceBuilder;
use evdev::{AttributeSet, EventType, InputEvent, Key};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zbus::zvariant::OwnedObjectPath;

use crate::evdev_input::VIRTUAL_DEVICE_NAME;

pub struct UinputInjector {
    dev: evdev::uinput::VirtualDevice,
}

impl UinputInjector {
    pub fn new() -> Result<Self> {
        let mut keys = AttributeSet::<Key>::new();
        for code in 1u16..=247 {
            keys.insert(Key::new(code));
        }
        let dev = VirtualDeviceBuilder::new()
            .context("failed to open /dev/uinput")?
            .name(VIRTUAL_DEVICE_NAME)
            .with_keys(&keys)?
            .build()
            .context("failed to create uinput virtual keyboard")?;
        info!("initialized /dev/uinput fallback keyboard injector");
        Ok(Self { dev })
    }

    pub fn send_key(&mut self, evdev_code: u16, pressed: bool) -> Result<()> {
        let val = if pressed { 1 } else { 0 };
        let ev = InputEvent::new(EventType::KEY, evdev_code, val);
        let syn = InputEvent::new(EventType::SYNCHRONIZATION, 0, 0);
        self.dev.emit(&[ev, syn])?;
        Ok(())
    }
}

const MUTTER_BUS: &str = "org.gnome.Mutter.RemoteDesktop";

/// GNOME shows its sharing indicator while a session is open, so it is closed when idle.
const MUTTER_IDLE: Duration = Duration::from_secs(2);

/// Presses keys through GNOME's own remote control interface, which needs no device access.
pub struct MutterInjector {
    keys: mpsc::UnboundedSender<(u16, bool)>,
}

impl MutterInjector {
    pub fn new(runtime: &tokio::runtime::Handle) -> Self {
        let (keys, mut rx) = mpsc::unbounded_channel();
        runtime.spawn(async move {
            while let Some(first) = rx.recv().await {
                if let Err(e) = mutter_session(first, &mut rx).await {
                    warn!(error = %e, "could not press keys through GNOME");
                }
            }
        });
        Self { keys }
    }

    pub fn send_key(&self, evdev_code: u16, pressed: bool) {
        let _ = self.keys.send((evdev_code, pressed));
    }
}

async fn mutter_session(
    first: (u16, bool),
    rx: &mut mpsc::UnboundedReceiver<(u16, bool)>,
) -> Result<()> {
    let bus = zbus::Connection::session().await?;
    let session: OwnedObjectPath = bus
        .call_method(
            Some(MUTTER_BUS),
            "/org/gnome/Mutter/RemoteDesktop",
            Some(MUTTER_BUS),
            "CreateSession",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    let session = zbus::Proxy::new(
        &bus,
        MUTTER_BUS,
        session,
        "org.gnome.Mutter.RemoteDesktop.Session",
    )
    .await?;
    session.call_method("Start", &()).await?;
    debug!("GNOME remote control session started");

    let mut next = Some(first);
    while let Some((code, pressed)) = next {
        session
            .call_method("NotifyKeyboardKeycode", &(u32::from(code), pressed))
            .await?;
        next = tokio::time::timeout(MUTTER_IDLE, rx.recv())
            .await
            .unwrap_or(None);
    }
    session.call_method("Stop", &()).await?;
    Ok(())
}
