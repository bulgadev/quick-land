//! Clipboard access that doesn't depend on focus.
//!
//! The same protocol exists under two names. wlroots compositors have long had
//! `zwlr_data_control_v1`, and `ext_data_control_v1` is its standardized successor, the only one
//! KWin still offers. The messages are identical, so both are driven from here.

use std::io::Write;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::sync::Arc;

use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

use crate::clipboard::FromWayland;
use crate::wayland_client::WaylandApp;

pub const INTERFACES: [&str; 2] = [
    "ext_data_control_manager_v1",
    "zwlr_data_control_manager_v1",
];

macro_rules! both {
    ($self:expr, $x:ident => $e:expr) => {
        match $self {
            Self::Ext($x) => $e,
            Self::Wlr($x) => $e,
        }
    };
}

macro_rules! protocol {
    ($variant:ident, $module:path, $manager:ident, $device:ident, $offer:ident, $source:ident,
     $manager_mod:ident, $device_mod:ident, $offer_mod:ident, $source_mod:ident) => {
        mod $manager_mod {
            use super::*;
            use $module as proto;
            use proto::{
                $device_mod::{self as device, $device},
                $manager_mod::$manager,
                $offer_mod::{self as offer, $offer},
                $source_mod::{self as source, $source},
            };

            impl Dispatch<$manager, ()> for WaylandApp {
                fn event(
                    _: &mut Self,
                    _: &$manager,
                    _: <$manager as Proxy>::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                }
            }

            impl Dispatch<$device, ()> for WaylandApp {
                fn event(
                    state: &mut Self,
                    _: &$device,
                    event: device::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        device::Event::DataOffer { id } => {
                            state.offers.insert(id.id(), Vec::new());
                        }
                        device::Event::Selection { id } => {
                            state.selection_changed(id.map(Offer::$variant));
                        }
                        device::Event::PrimarySelection { id: Some(offer) } => {
                            state.offers.remove(&offer.id());
                            offer.destroy();
                        }
                        _ => {}
                    }
                }

                wayland_client::event_created_child!(WaylandApp, $device, [
                    device::EVT_DATA_OFFER_OPCODE => ($offer, ())
                ]);
            }

            impl Dispatch<$offer, ()> for WaylandApp {
                fn event(
                    state: &mut Self,
                    offer: &$offer,
                    event: offer::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    if let offer::Event::Offer { mime_type } = event
                        && let Some(mimes) = state.offers.get_mut(&offer.id())
                    {
                        mimes.push(mime_type);
                    }
                }
            }

            impl Dispatch<$source, ()> for WaylandApp {
                fn event(
                    state: &mut Self,
                    src: &$source,
                    event: source::Event,
                    _: &(),
                    _: &Connection,
                    _: &QueueHandle<Self>,
                ) {
                    match event {
                        source::Event::Send { mime_type, fd } => {
                            state.send_clipboard(&mime_type, fd);
                        }
                        source::Event::Cancelled => {
                            if state.dc_source.as_ref().is_some_and(|s| s.id() == src.id()) {
                                state.dc_source = None;
                            }
                            src.destroy();
                        }
                        _ => {}
                    }
                }
            }
        }
        use $module::{
            $device_mod::$device, $manager_mod::$manager, $offer_mod::$offer, $source_mod::$source,
        };
    };
}

protocol!(
    Ext,
    wayland_protocols::ext::data_control::v1::client,
    ExtDataControlManagerV1,
    ExtDataControlDeviceV1,
    ExtDataControlOfferV1,
    ExtDataControlSourceV1,
    ext_data_control_manager_v1,
    ext_data_control_device_v1,
    ext_data_control_offer_v1,
    ext_data_control_source_v1
);
protocol!(
    Wlr,
    wayland_protocols_wlr::data_control::v1::client,
    ZwlrDataControlManagerV1,
    ZwlrDataControlDeviceV1,
    ZwlrDataControlOfferV1,
    ZwlrDataControlSourceV1,
    zwlr_data_control_manager_v1,
    zwlr_data_control_device_v1,
    zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1
);

pub enum Manager {
    Ext(ExtDataControlManagerV1),
    Wlr(ZwlrDataControlManagerV1),
}

pub enum Device {
    Ext(ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlDeviceV1),
}

pub enum Offer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

pub enum Source {
    Ext(ExtDataControlSourceV1),
    Wlr(ZwlrDataControlSourceV1),
}

impl Manager {
    pub fn bind(
        registry: &WlRegistry,
        name: u32,
        interface: &str,
        version: u32,
        qh: &QueueHandle<WaylandApp>,
    ) -> Self {
        if interface == INTERFACES[0] {
            Self::Ext(registry.bind(name, 1, qh, ()))
        } else {
            Self::Wlr(registry.bind(name, version.min(2), qh, ()))
        }
    }

    pub fn device(&self, seat: &WlSeat, qh: &QueueHandle<WaylandApp>) -> Device {
        match self {
            Self::Ext(m) => Device::Ext(m.get_data_device(seat, qh, ())),
            Self::Wlr(m) => Device::Wlr(m.get_data_device(seat, qh, ())),
        }
    }

    pub fn source(&self, qh: &QueueHandle<WaylandApp>) -> Source {
        match self {
            Self::Ext(m) => Source::Ext(m.create_data_source(qh, ())),
            Self::Wlr(m) => Source::Wlr(m.create_data_source(qh, ())),
        }
    }
}

impl Device {
    pub fn set_selection(&self, source: Option<&Source>) {
        match (self, source) {
            (Self::Ext(d), Some(Source::Ext(s))) => d.set_selection(Some(s)),
            (Self::Wlr(d), Some(Source::Wlr(s))) => d.set_selection(Some(s)),
            (Self::Ext(d), None) => d.set_selection(None),
            (Self::Wlr(d), None) => d.set_selection(None),
            _ => unreachable!("sources and devices come from the same manager"),
        }
    }
}

impl Offer {
    pub fn id(&self) -> ObjectId {
        both!(self, o => o.id())
    }

    pub fn receive(&self, mime: String, fd: BorrowedFd<'_>) {
        both!(self, o => o.receive(mime, fd));
    }

    pub fn destroy(&self) {
        both!(self, o => o.destroy());
    }
}

impl Source {
    pub fn id(&self) -> ObjectId {
        both!(self, s => s.id())
    }

    pub fn offer(&self, mime: String) {
        both!(self, s => s.offer(mime));
    }

    pub fn destroy(&self) {
        both!(self, s => s.destroy());
    }
}

impl WaylandApp {
    fn selection_changed(&mut self, offer: Option<Offer>) {
        if let Some(old) = self.current_offer.take() {
            old.destroy();
        }
        let msg = match offer {
            Some(offer) => {
                let mimes = self.offers.remove(&offer.id()).unwrap_or_default();
                if mimes.contains(&self.names.own_mime) {
                    offer.destroy();
                    return;
                }
                self.current_offer = Some(offer);
                FromWayland::Offer(mimes)
            }
            None => FromWayland::Cleared,
        };
        let _ = self.clip_tx.send(msg);
        self.clip_wake.wake();
    }

    fn send_clipboard(&self, mime: &str, fd: OwnedFd) {
        let data = self
            .clipboard
            .iter()
            .find(|f| f.name == mime)
            .map(|f| Arc::clone(&f.data));
        // A slow reader must not hold up key injection
        std::thread::spawn(move || {
            if let Some(data) = data {
                let _ = std::fs::File::from(fd).write_all(&data);
            }
        });
    }
}
