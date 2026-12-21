# TakeOff on Linux

Status 2026-12-20: steps 1-3 are written and work on a test desktop (Ubuntu 24.04
in WSL, openbox, X11). Not committed to CI, not on a real desktop, not released.

## Where the code is

- `linux.rs`: `.desktop` files, icons, launching, scripts, Steam path, single
  instance, facts about the PC.
- `x11.rs`: raw window calls (EWMH). `linux_windows.rs`: which window belongs to
  which item, for placement, Close All / Group, the red X and Capture.
- An app item's `path` is its `.desktop` file. A workspace is saved as 16 bytes, like
  a Windows GUID: the marker `takeoff-ws-\x01` plus its number. A Windows GUID in an
  imported config is ignored.
- Windows are moved to their workspace after opening; unlike Windows there is no
  desktop switching during a launch.
- `scripts/release-linux.ps1` runs after `release.ps1`: takes the installers from the
  CI build of that tag, signs them, uploads them, adds them to `latest.json`. Only its
  `-DryRun` has been run. Never publish installers built in WSL: too new a glibc for
  Linux Mint 21.

## Checked in the test desktop

Unit tests; exact placement and size; workspaces; an app that takes 7s; a splash
screen; scripts in a terminal; force close; Close All sparing TakeOff; second start
handing over; Edit Layout saved, launched, closed and relaunched from the bar to the
same pixel; app list, icons, Capture; both installers build; the AppImage runs as
another user; autostart file points at the AppImage.

## Not checked

- A real desktop: Cinnamon, Xfce, MATE; tray icon, transparency, global hotkeys,
  dragging a group off the bar, right-click menus, several monitors, display scaling.
- Firefox / Chrome (websites, bookmarks), Flatpak and Snap apps, Steam.
- Installing the .deb, an actual update, the CI build.
- Wayland. TakeOff runs through XWayland there and can only see other XWayland
  windows, so placement, Close and Capture miss most apps. Those controls still show;
  hide them or build the backends below before advertising Ubuntu or Fedora.

## The hard part: controlling other apps' windows

- **X11**: any app may list, move and close windows (EWMH: `_NET_CLIENT_LIST`,
  `_NET_MOVERESIZE_WINDOW`, `_NET_WM_DESKTOP`, `_NET_CLOSE_WINDOW`). One backend
  covers Linux Mint, Xfce, MATE and every other X11 session.
- **Wayland**: apps may not. Each desktop needs its own door:
  - GNOME (Ubuntu 26.04 is Wayland-only): our own GNOME Shell extension over D-Bus,
    which the user has to install and which must be kept up with GNOME releases.
  - KDE Plasma: KWin scripts over D-Bus. Nothing extra to install.

So all window work goes behind one interface (list, place, move to workspace,
close, pid/app id of a window), with X11 first. When no backend works, hide
the controls that need it rather than offering buttons that do nothing.

## Order

1. Basics on any desktop: app list, icons, launching, scripts, Steam, monitors,
   single instance, autostart, fingerprint, analytics.
2. X11 window backend: placement, workspaces, Close, Capture.
3. Packaging: .deb + AppImage, updater entry, website download.
4. KDE Wayland, then GNOME Wayland.

Release steps 1-3 as a beta before starting 4.

## Do not break

- Windows behaviour. Linux code goes in its own files behind `cfg`.
- `launch_virtual_desktop` holds a Windows GUID; a config imported from another
  OS must ignore it, not misplace windows.
- The updater feed: adding `linux-x86_64` must leave the Windows entry as is.

## Testing

Unit tests can run here: the Windows manifest problem that stops
`cargo test` does not exist on Linux. Window tests can run unattended under Xvfb
with a real window manager, in CI or WSL. A real desktop is still needed for the
tray icon, transparency, drag and hotkeys.
