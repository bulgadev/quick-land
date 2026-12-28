use anyhow::{Context, Result};
use evdev::uinput::VirtualDeviceBuilder;
use evdev::{AttributeSet, EventType, InputEvent, Key};
use tracing::info;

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
