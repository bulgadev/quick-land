# quick-land

Quick Write is the part of Claude Desktop where you hold right Ctrl, talk, and the words land in whatever app you're using. On Linux, Anthropic only supports it on X11 for now. quick-land makes it work on Wayland compositors like MangoWC, sway and niri.

It's a small Rust program that starts Claude Desktop for you and sits between it and XWayland. The app itself isn't patched or modified.

```sh
cargo install --git https://github.com/bulgadev/quick-land
quick-land doctor
quick-land run
```

## What works

| Compositor | State |
|---|---|
| MangoWC | Works. It's the one I use. |
| sway, labwc, niri | Passes my tests, with simulated keys and not real dictation. niri needs [a window rule](#niri). |
| Hyprland, River, Wayfire | Not tried yet. They have the same protocols, so it should work. |
| GNOME, KDE, COSMIC | Not tried yet. They're missing some of the protocols, so expect problems. |

[claude-desktop-extra](https://github.com/patrickjaja/claude-desktop-extra) also has Quick Write on sway, Hyprland, Wayfire, KDE and GNOME. It's a repackaged Claude Desktop with patches, and quick-land leaves the app alone.

If you try it somewhere else, open an issue with the output of `quick-land doctor` and tell me how it went, even if it just worked.

## What you need

- Claude Desktop for Linux, 19.28495.0 or newer.
- Rust 1.88 or newer to build it.
- Read access to your keyboard, because that's how it knows you're holding the key. Usually that's `sudo usermod -aG input $USER` and logging in again. Any program you run can then read the keyboard too, so think about whether you're fine with that.
- Accessibility turned on, since that's how Quick Write finds the text field.

  ```sh
  gsettings set org.gnome.desktop.interface toolkit-accessibility true
  ```

## Using it

`quick-land run` opens Claude Desktop. If it's already open, use `quick-land run --replace` to close it and start it again through quick-land.

In Claude, go to Settings, Desktop app, Quick write and turn on Dictate anywhere. Then click on a text field, hold right Ctrl, talk, and let go.

To make the normal Claude icon in your app menu go through quick-land, run `quick-land install-desktop`. `quick-land uninstall-desktop` puts it back.

### niri

niri would open the dictation window as a normal, focused window, and that cancels the dictation. Add this to `~/.config/niri/config.kdl`. You also need `xwayland-satellite`, which niri uses for X11 apps.

```kdl
window-rule {
    match app-id="^quick-land-hud$"
    open-floating true
    open-focused false
    default-floating-position x=0 y=20 relative-to="bottom"
    draw-border-with-background false
    focus-ring { off; }
    border { off; }
    shadow { off; }
}
```

## How it works

Claude Desktop talks to a small X11 proxy. Almost everything goes straight to XWayland, and quick-land only answers the parts XWayland can't do for Wayland windows.

```
 Claude Desktop
      |  DISPLAY=:42
      v
 quick-land ------------------> XWayland (drawing)
      |
      |-- hold keys       from  /dev/input
      |-- Ctrl+V          to    zwp_virtual_keyboard_v1 or /dev/uinput
      |-- active window   from  zwlr_foreign_toplevel_manager_v1 and AT-SPI2
      `-- clipboard       with  zwlr_data_control_v1
```

- Wayland windows get made-up window ids, above the range real X11 ids use.
- wlroots doesn't let an unfocused XWayland app touch the clipboard, and Claude is always unfocused while you dictate. So Claude gets its own private clipboard and quick-land copies it to the real one. What you had copied before comes back after each dictation.
- The little dictation window never takes focus. The one you type in does.

## What it can see

quick-land reads key presses from `/dev/input` and passes them to Claude Desktop, which is what any X11 app could already see on X11. It doesn't write them to disk or to the logs, and it makes no network requests. Its socket only accepts connections from your own user.

## When something goes wrong

- If it says "Copied" and types nothing, Quick Write couldn't find a text field, usually because the app has accessibility off. The text is on your clipboard. Chromium and Electron apps usually work after you start them with `--force-renderer-accessibility`.
- If holding the key does nothing, run `quick-land doctor`. Most of the time your user isn't in the `input` group yet.
- Cancelling with Esc also sends Esc to the app underneath. quick-land only listens to the keyboard and can't stop a key from getting there.
- For anything else, run `quick-land run --replace -v` and put the log in an issue. It has window titles in it, so read it before you paste it.

## License

MIT, see [LICENSE](LICENSE). This isn't an Anthropic project. If they ship Wayland support, you won't need it anymore.
