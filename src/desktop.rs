use std::path::PathBuf;

use anyhow::{Context, Result};

const DESKTOP_ID: &str = "com.anthropic.Claude.desktop";

fn user_desktop_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("could not determine ~/.local/share")?;
    Ok(base.join("applications").join(DESKTOP_ID))
}

pub fn install_desktop() -> Result<()> {
    let self_exe =
        std::env::current_exe().context("could not resolve current quick-land executable path")?;
    let self_str = self_exe.display();

    let dest = user_desktop_path()?;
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
    println!("Launching Claude from your app menu will now automatically use quick-land.");
    Ok(())
}

pub fn uninstall_desktop() -> Result<()> {
    let dest = user_desktop_path()?;
    if dest.exists() {
        std::fs::remove_file(&dest)?;
        println!("Removed desktop launcher override: {}", dest.display());
    } else {
        println!("No desktop override found at {}", dest.display());
    }
    Ok(())
}
