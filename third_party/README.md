# Vendored crates

The upstream BlueBubbles app and server are also cloned here as
read-only references; they are gitignored and never built.

## gpui-pre-linux 0.3.8

GPUI's Linux platform, from crates.io (Apache-2.0, Zed Industries). The
first commit that adds it here is the published crate unchanged (without
its `Cargo.lock`), so `git log -p third_party/gpui-pre-linux` shows every
change made since. The workspace uses it through `[patch.crates-io]`.
Drop it when upstream has equivalents.

Patches:

- `set_activation_token`: the next window activation uses an
  xdg-activation token the app was handed, so GNOME and other Wayland
  compositors raise the window when a notification is clicked or a second
  launch hands over. Without it they refuse, since the app isn't focused.
- Naming windows at once: a Wayland toplevel gets its title and app id as
  soon as it is created, not after its renderer, whose setup can flush the
  connection first. GNOME otherwise showed the window as an unknown app,
  a second dock icon, for the ~180 ms in between.
- Pasting files: a `text/uri-list` clipboard offer of local files reads as
  `ClipboardEntry::ExternalPaths`, followed by the paths as text, on Wayland
  and X11. Other URI lists still read as text.
- Copying and pasting images: `write_to_clipboard` offers and serves
  `ClipboardEntry::Image` MIME types on Wayland and X11 instead of only text,
  and Wayland reads image offers before plain text (matching X11).

Run its tests on their own, since it isn't a workspace member:

```sh
cd third_party/gpui-pre-linux
CARGO_TARGET_DIR=../../target/vendored cargo test --features gpui/test-support --lib
rm Cargo.lock
```

