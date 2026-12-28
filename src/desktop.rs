use std::path::PathBuf;

use anyhow::{Context, Result};

const DESKTOP_ID: &str = "com.anthropic.Claude.desktop";

/// KWin lets a program press keys only if its desktop file asks for it.
const KWIN_ACCESS_ID: &str = "quick-land.desktop";

fn user_desktop_path(id: &str) -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("could not determine ~/.local/share")?;
    Ok(base.join("applications").join(id))
}

pub fn install_desktop() -> Result<()> {
    let self_exe =
        std::env::current_exe().context("could not resolve current quick-land executable path")?;
    let self_str = self_exe.display();

    let dest = user_desktop_path(DESKTOP_ID)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let system_path = PathBuf::from("/usr/share/applications").join(DESKTOP_ID);
    let content = if let Ok(orig) = std::fs::read_to_string(&system_path) {
        orig.replace("Exec=claude-desktop", &format!("Exec={self_str} run --"))
    } else {
        format!(
            "[Desktop Entry]\n\
             Name=Claude\n\
             Comment=Desktop application for Claude.ai (via quick-land)\n\
             Exec={self_str} run -- %U\n\
             Icon=claude-desktop\n\
             Type=Application\n\
             StartupNotify=true\n\
             StartupWMClass=com.anthropic.Claude\n\
             SingleMainWindow=true\n\
             Categories=Utility;Development;\n\
             MimeType=x-scheme-handler/claude;application/vnd.anthropic.mcpb;application/vnd.anthropic.skill;\n"
        )
    };

    std::fs::write(&dest, content)?;
    println!("Installed desktop launcher override: {}", dest.display());
    if is_kde() {
        let access = user_desktop_path(KWIN_ACCESS_ID)?;
        std::fs::write(
            &access,
            format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=quick-land\n\
                 Comment=Lets quick-land press Ctrl+V for Quick Write\n\
                 Exec={self_str}\n\
                 NoDisplay=true\n\
                 X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"
            ),
        )?;
        println!(
            "Allowed quick-land to press keys in KDE: {}",
            access.display()
        );
    }
    println!("Launching Claude from your app menu will now automatically use quick-land.");
    Ok(())
}

pub fn uninstall_desktop() -> Result<()> {
    let access = user_desktop_path(KWIN_ACCESS_ID)?;
    if access.exists() {
        std::fs::remove_file(&access)?;
        println!("Removed {}", access.display());
    }
    let dest = user_desktop_path(DESKTOP_ID)?;
    if dest.exists() {
        std::fs::remove_file(&dest)?;
        println!("Removed desktop launcher override: {}", dest.display());
    } else {
        println!("No desktop override found at {}", dest.display());
    }
    Ok(())
}

pub fn is_kde() -> bool {
    current_desktop_is("KDE")
}

pub fn is_gnome() -> bool {
    current_desktop_is("GNOME")
}

fn current_desktop_is(name: &str) -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|d| d.split(':').any(|part| part.eq_ignore_ascii_case(name)))
}
