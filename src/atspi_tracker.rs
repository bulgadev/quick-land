use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::{debug, info, warn};
use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream};

use crate::state::{SharedState, WindowRect, read_proc_exe_name};

/// Connects to the session AT-SPI2 accessibility bus and tracks focused elements/windows
/// across native Wayland and XWayland apps on any compositor.
pub async fn run_atspi_tracker(state: Arc<SharedState>) {
    loop {
        match run_once(Arc::clone(&state)).await {
            Ok(()) => break,
            Err(e) => {
                warn!(error = %e, "AT-SPI2 tracker disconnected; retrying in 3s");
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        }
    }
}

async fn get_atspi_address() -> Result<String> {
    let session = Connection::session()
        .await
        .context("failed to connect to session D-Bus")?;
    let reply: String = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await
        .context("org.a11y.Bus.GetAddress failed (is at-spi-bus-launcher running?)")?
        .body()
        .deserialize()?;
    Ok(reply)
}

async fn run_once(state: Arc<SharedState>) -> Result<()> {
    let addr = get_atspi_address().await?;
    debug!(address = %addr, "connecting to AT-SPI2 bus");

    let conn = zbus::connection::Builder::address(addr.as_str())?
        .build()
        .await
        .context("failed to connect to AT-SPI2 bus")?;

    // Register focus and window-activation events with the AT-SPI2 registry
    for ev in ["object:state-changed:focused", "window:activate"] {
        let _ = conn
            .call_method(
                Some("org.a11y.atspi.Registry"),
                "/org/a11y/atspi/registry",
                Some("org.a11y.atspi.Registry"),
                "RegisterEvent",
                &(ev,),
            )
            .await;
    }

    let dbus = DBusProxy::new(&conn).await?;

    // Subscribe to AT-SPI2 focus/activate signals
    let rule_focus = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.a11y.atspi.Event.Object")?
        .member("StateChanged")?
        .build();
    let rule_win = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.a11y.atspi.Event.Window")?
        .member("Activate")?
        .build();

    dbus.add_match_rule(rule_focus).await?;
    dbus.add_match_rule(rule_win).await?;

    info!("AT-SPI2 focus tracker active");

    let resolver = tokio::spawn({
        let (conn, state) = (conn.clone(), Arc::clone(&state));
        async move {
            loop {
                state.pid_wanted.notified().await;
                let (xid, title) = {
                    let active = state.active.read().unwrap();
                    (active.xid, active.title.clone())
                };
                let search = find_pid_by_window_title(&conn, &title);
                if let Ok(Some(pid)) = tokio::time::timeout(Duration::from_secs(2), search).await {
                    debug!(pid, title = %title, "found window owner via AT-SPI2");
                    state.resolve_pid(xid, pid);
                }
            }
        }
    });
    // The connection above ends with this function, and the resolver along with it
    let _stop_resolver = AbortOnDrop(resolver);

    let mut pid_cache: HashMap<String, u32> = HashMap::new();
    let mut stream = MessageStream::from(&conn);

    use futures_util_shim::StreamNext;
    while let Some(msg_res) = stream.next_msg().await {
        let Ok(msg) = msg_res else {
            continue;
        };
        let header = msg.header();
        let Some(iface) = header.interface() else {
            continue;
        };
        let Some(member) = header.member() else {
            continue;
        };
        let Some(sender) = header.sender() else {
            continue;
        };
        let sender_str = sender.as_str().to_string();

        // AT-SPI2 Event signature: (siiv(so)) -> detail: String, detail1: i32, detail2: i32, ...
        let body = msg.body();
        let Ok((detail, detail1, _detail2)) = body.deserialize_unchecked::<(String, i32, i32)>()
        else {
            continue;
        };

        let is_focus = iface == "org.a11y.atspi.Event.Object"
            && member == "StateChanged"
            && detail == "focused"
            && detail1 == 1;
        // Toolkits disagree on detail1 for window events (GTK sends 0), so it is not checked.
        let is_activate = iface == "org.a11y.atspi.Event.Window" && member == "Activate";

        if !is_focus && !is_activate {
            continue;
        }

        let pid = if let Some(&cached) = pid_cache.get(&sender_str) {
            cached
        } else {
            let bus_name: BusName = match BusName::try_from(sender_str.as_str()) {
                Ok(n) => n,
                Err(_) => continue,
            };
            match dbus.get_connection_unix_process_id(bus_name).await {
                Ok(p) => {
                    if pid_cache.len() > 256 {
                        pid_cache.clear();
                    }
                    pid_cache.insert(sender_str.clone(), p);
                    p
                }
                Err(_) => continue,
            }
        };

        if pid == 0 {
            continue;
        }

        let exe = read_proc_exe_name(pid).unwrap_or_default();

        // Optionally fetch accessible Name for window title when window:activate fires
        let title = if is_activate {
            if let Some(path) = header.path() {
                query_accessible_name(&conn, &sender_str, path.as_str()).await
            } else {
                None
            }
        } else {
            None
        };

        let bounds = if is_activate {
            if let Some(path) = header.path() {
                query_component_extents(&conn, &sender_str, path.as_str()).await
            } else {
                None
            }
        } else {
            None
        };

        debug!(pid, exe = %exe, title = ?title, kind = if is_activate { "activate" } else { "focus" }, "AT-SPI2 focus update");
        state.update_active_from_atspi(pid, exe, title, bounds, is_activate);
    }

    Ok(())
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Look through every accessible application for a window called `title`.
async fn find_pid_by_window_title(conn: &Connection, title: &str) -> Option<u32> {
    const ROOT: &str = "/org/a11y/atspi/accessible/root";
    if title.is_empty() {
        return None;
    }
    let dbus = DBusProxy::new(conn).await.ok()?;
    for (app, root) in query_children(conn, "org.a11y.atspi.Registry", ROOT).await? {
        // An application that hangs must not hide the ones after it
        let windows = tokio::time::timeout(
            Duration::from_millis(250),
            query_children(conn, &app, root.as_str()),
        );
        for (dest, path) in windows.await.ok().flatten().unwrap_or_default() {
            if query_accessible_name(conn, &dest, path.as_str())
                .await
                .as_deref()
                == Some(title)
            {
                let name = BusName::try_from(dest.as_str()).ok()?;
                return dbus.get_connection_unix_process_id(name).await.ok();
            }
        }
    }
    None
}

async fn query_children(
    conn: &Connection,
    dest: &str,
    path: &str,
) -> Option<Vec<(String, OwnedObjectPath)>> {
    conn.call_method(
        Some(dest),
        path,
        Some("org.a11y.atspi.Accessible"),
        "GetChildren",
        &(),
    )
    .await
    .ok()?
    .body()
    .deserialize()
    .ok()
}

async fn query_accessible_name(conn: &Connection, dest: &str, path: &str) -> Option<String> {
    let reply = conn
        .call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Name"),
        )
        .await
        .ok()?;
    let val: zbus::zvariant::OwnedValue = reply.body().deserialize().ok()?;
    String::try_from(val).ok()
}

async fn query_component_extents(conn: &Connection, dest: &str, path: &str) -> Option<WindowRect> {
    // CoordType 0 = ATSPI_COORD_TYPE_SCREEN
    let reply = conn
        .call_method(
            Some(dest),
            path,
            Some("org.a11y.atspi.Component"),
            "GetExtents",
            &(0u32,),
        )
        .await
        .ok()?;
    let (x, y, w, h): (i32, i32, i32, i32) = reply.body().deserialize().ok()?;
    if w > 0 && h > 0 {
        Some(WindowRect {
            x: x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            y: y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            width: w.clamp(1, u16::MAX as i32) as u16,
            height: h.clamp(1, u16::MAX as i32) as u16,
        })
    } else {
        None
    }
}

/// Minimal async `Stream::poll_next` adapter so we don't need an extra `futures` dependency.
mod futures_util_shim {
    use std::future::poll_fn;
    use std::pin::Pin;
    use zbus::{Message, MessageStream};

    pub trait StreamNext {
        async fn next_msg(&mut self) -> Option<zbus::Result<Message>>;
    }

    impl StreamNext for MessageStream {
        async fn next_msg(&mut self) -> Option<zbus::Result<Message>> {
            // `zbus::MessageStream` implements `futures_core::Stream`
            use zbus::export::futures_core::Stream;
            poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
        }
    }
}
