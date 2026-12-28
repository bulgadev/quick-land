mod atspi_tracker;
mod clipboard;
mod data_control;
mod desktop;
mod doctor;
mod evdev_input;
mod hud;
mod injector;
mod keymap;
mod socket;
mod state;
mod wayland_client;
mod x11_proxy;
mod x11_server;

use std::process::Stdio;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::state::{SharedState, Waker, WlSender};
use crate::x11_proxy::{X11ProxyServer, resolve_x11_socket};
use crate::x11_server::VirtualX11Server;

enum BridgeServer {
    Proxy(X11ProxyServer),
    Virtual(VirtualX11Server),
}

impl BridgeServer {
    fn display_env(&self) -> String {
        match self {
            Self::Proxy(p) => p.display_env(),
            Self::Virtual(v) => v.display_env(),
        }
    }

    fn display_num(&self) -> u32 {
        match self {
            Self::Proxy(p) => p.display_num,
            Self::Virtual(v) => v.display_num,
        }
    }

    fn is_proxy(&self) -> bool {
        matches!(self, Self::Proxy(_))
    }

    async fn serve(self) -> Result<()> {
        match self {
            Self::Proxy(p) => p.serve().await,
            Self::Virtual(v) => v.serve().await,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "quick-land",
    version,
    about = "Run Claude Desktop's Quick Write on Wayland, with no patches to the app"
)]
struct Cli {
    /// Increase log verbosity (-v = debug, -vv = trace)
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch Claude Desktop with the quick-land Wayland bridge active (default)
    Run {
        /// Path to claude-desktop executable
        #[arg(long)]
        claude_bin: Option<String>,

        /// Pin a specific virtual X11 display number (e.g. 42 for :42)
        #[arg(long)]
        display: Option<u32>,

        /// Terminate any already-running claude-desktop instance before launching
        #[arg(long)]
        replace: bool,

        /// Force virtual X11 mode (with --ozone-platform=wayland) instead of XWayland proxy mode
        #[arg(long)]
        virtual_only: bool,

        /// Extra arguments passed straight to claude-desktop
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Run only the Wayland <-> X11 bridge daemon and print its DISPLAY
    Daemon {
        /// Pin a specific virtual X11 display number (e.g. 42 for :42)
        #[arg(long)]
        display: Option<u32>,

        /// Force virtual X11 mode instead of XWayland proxy mode
        #[arg(long)]
        virtual_only: bool,
    },
    /// Diagnose Wayland protocols, evdev permissions, AT-SPI2, and Claude Desktop setup
    Doctor,
    /// Override ~/.local/share/applications/com.anthropic.Claude.desktop to launch via quick-land
    InstallDesktop,
    /// Remove the user desktop launcher override
    UninstallDesktop,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let default_level = match cli.verbose {
        0 => "quick_land=info",
        1 => "quick_land=debug",
        _ => "quick_land=trace",
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    match cli.command.unwrap_or(Commands::Run {
        claude_bin: None,
        display: None,
        replace: false,
        virtual_only: false,
        args: vec![],
    }) {
        Commands::Doctor => {
            let code = doctor::run_doctor().await;
            std::process::exit(code);
        }
        Commands::InstallDesktop => {
            desktop::install_desktop()?;
        }
        Commands::UninstallDesktop => {
            desktop::uninstall_desktop()?;
        }
        Commands::Daemon {
            display,
            virtual_only,
        } => {
            let (server, _shared) = start_bridge(display, virtual_only)?;
            let disp = server.display_env();
            let ozone = if server.is_proxy() { "x11" } else { "wayland" };
            println!("DISPLAY={disp}");
            info!(
                display = %disp,
                mode = if server.is_proxy() { "xwayland-proxy" } else { "virtual-x11" },
                "bridge running, launch Claude Desktop with: DISPLAY={disp} XDG_SESSION_TYPE=x11 claude-desktop --ozone-platform={ozone}"
            );

            tokio::select! {
                res = server.serve() => res?,
                _ = stop_requested() => {
                    info!("shutting down quick-land daemon");
                }
            }
        }
        Commands::Run {
            claude_bin,
            display,
            replace,
            virtual_only,
            args,
        } => {
            let bin = claude_bin
                .or_else(doctor::find_claude_desktop)
                .context("could not find claude-desktop, install it first or pass --claude-bin")?;

            if replace {
                let _ = std::process::Command::new("pkill")
                    .args(["-TERM", "-f", "/usr/lib/claude-desktop/claude-desktop"])
                    .status();
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            }

            let (server, shared) = start_bridge(display, virtual_only)?;
            let disp = server.display_env();
            let ozone = if server.is_proxy() { "x11" } else { "wayland" };

            let server_task = tokio::spawn(async move {
                if let Err(e) = server.serve().await {
                    warn!(error = %e, "X11 bridge server stopped");
                }
            });

            // Give AT-SPI2 and Wayland a brief moment to populate initial active window & screen size
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;

            let launched_at = std::time::Instant::now();
            info!(bin = %bin, display = %disp, ozone = %ozone, "launching Claude Desktop under quick-land");
            let mut cmd = Command::new(&bin);
            cmd.env("DISPLAY", &disp)
                .env("XDG_SESSION_TYPE", "x11")
                .env("ACCESSIBILITY_ENABLED", "1")
                .arg(format!("--ozone-platform={ozone}"))
                .args(&args)
                .stdin(Stdio::null());

            let mut child = cmd
                .spawn()
                .with_context(|| format!("failed to spawn {bin}"))?;
            if let Some(pid) = child.id() {
                shared.claude_pid.store(pid, Ordering::Relaxed);
            }

            tokio::select! {
                status = child.wait() => {
                    let st = status?;
                    if launched_at.elapsed() < std::time::Duration::from_secs(3) && st.success() {
                        warn!("Claude Desktop exited immediately, so another instance is probably running. Re-run with `quick-land run --replace` to restart it under quick-land.");
                    } else {
                        info!(code = ?st.code(), "Claude Desktop exited");
                    }
                }
                _ = stop_requested() => {
                    info!("stopping Claude Desktop");
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            }

            server_task.abort();
        }
    }

    Ok(())
}

/// Resolves on Ctrl+C or SIGTERM, so the display socket is always cleaned up.
async fn stop_requested() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn start_bridge(
    preferred_display: Option<u32>,
    virtual_only: bool,
) -> Result<(BridgeServer, std::sync::Arc<SharedState>)> {
    let (wl_tx, commands) = mpsc::unbounded_channel();
    let wake = std::sync::Arc::new(Waker::new()?);
    let shared = SharedState::new(WlSender::new(wl_tx, std::sync::Arc::clone(&wake)));

    // 1. Prefer transparent XWayland proxy (renders Quick Write HUD natively with XShape & no focus steal)
    let server = if !virtual_only {
        if let Ok(upstream) = std::env::var("DISPLAY") {
            if resolve_x11_socket(&upstream).is_some() {
                BridgeServer::Proxy(X11ProxyServer::bind(
                    std::sync::Arc::clone(&shared),
                    &upstream,
                    preferred_display,
                )?)
            } else {
                BridgeServer::Virtual(VirtualX11Server::bind(
                    std::sync::Arc::clone(&shared),
                    preferred_display,
                )?)
            }
        } else {
            BridgeServer::Virtual(VirtualX11Server::bind(
                std::sync::Arc::clone(&shared),
                preferred_display,
            )?)
        }
    } else {
        BridgeServer::Virtual(VirtualX11Server::bind(
            std::sync::Arc::clone(&shared),
            preferred_display,
        )?)
    };

    // 2. Wayland thread (wl_output, zwlr_foreign_toplevel, zwp_virtual_keyboard, zwlr_data_control + uinput fallback)
    wayland_client::spawn_wayland_thread(wayland_client::WaylandThread {
        shared: std::sync::Arc::clone(&shared),
        commands,
        wake,
        display_num: server.display_num(),
        clipboard_display: server
            .is_proxy()
            .then(|| std::env::var("DISPLAY").ok())
            .flatten(),
    });

    // 3. Global evdev keyboard & mouse listener
    let st_evdev = std::sync::Arc::clone(&shared);
    tokio::spawn(async move {
        evdev_input::run_evdev_listener(st_evdev).await;
    });

    // 4. AT-SPI2 focus tracker
    let st_atspi = std::sync::Arc::clone(&shared);
    tokio::spawn(async move {
        atspi_tracker::run_atspi_tracker(st_atspi).await;
    });

    Ok((server, shared))
}
