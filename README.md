# WinMacDock

A light macOS-style desktop for Windows 11, written in Rust + Win32 (no WebView, no .NET). One `.exe` of about 1.3 MB, one process.

![Desktop with the menu bar and Dock](docs/screenshots/desktop.jpg)

| Genie minimize into the Dock | Launchpad with folders |
|---|---|
| ![A window flowing into its Dock icon](docs/screenshots/genie.jpg) | ![Launchpad](docs/screenshots/launchpad.jpg) |

## Install

Run `dist\WinMacDock-Setup-<version>.exe`. It installs for the current user only (no administrator rights) into `%LOCALAPPDATA%\Programs\WinMacDock`, adds Start-menu entries, and can start WinMacDock at sign-in.

Uninstall from **Settings → Apps → Installed apps → WinMacDock**. Uninstalling quits WinMacDock and brings the Windows taskbar back.

## Features

- **Dock**: pinned and running apps, magnification, launch bounce, running dots, name labels and auto-hide. It sits at the bottom, or at the left or right side of the screen (Settings → Dock → Position on screen).
  - Clicking an app that is not in front brings all of its windows forward.
  - Clicking the app in front minimizes all of its windows (the front one with the genie effect).
  - Shift+click (or right-click → New Window) starts the app again, which opens a new window in most apps.
  - Right-click shows the app's windows, plus Keep in Dock / Remove from Dock and Quit.
  - Right-click also lists the app's **recent files** (from Windows' Recent Items, so it needs "Show recently opened items" turned on in Windows Settings → Personalization → Start).
  - **Minimized windows** get their own place right of the separator, as a small picture of the window with its app's icon. Click one to bring the window back. (Settings → Dock turns this off.)
  - **Downloads** sits next to the Recycle Bin: click it for your newest downloads.
  - Optional **clock and weather** tile (Settings → Dock, off by default). The weather comes from [Open-Meteo](https://open-meteo.com); your position, rounded to about 10 km, is sent to it and nothing else. Windows provides the position (Settings → Privacy → Location), or set `latitude` and `longitude` under `[dock]` in the configuration file.
  - Optional extras on top of the Dock (Settings → Dock, off by default): a **pixel-art cat** that blinks, strolls, dances to music and sleeps when you are away, and **bars that move with the sound** your PC plays (only the output level is read; nothing is recorded).
  - **Drop files** on an app in the Dock to open them in that app, or on the Recycle Bin to delete them (they can be restored from there).
  - **Intelligent hiding** (Settings → Dock): with auto-hide on, the Dock stays in view until a window needs its place.
- **Menu bar**: the system menu, the active app's name and a **Window** menu (Minimize, Zoom, Bring All to Front and the list of windows).
  - The logo menu has **About This PC** (Windows version, processor, memory, graphics, display and storage), your **recent apps**, and **Force Quit…**, which lists open apps, marks the ones that stopped responding and ends the one you pick after asking first.
  - Optional **system monitor**: CPU, memory and network speed (Settings → Menu bar). Click it for Task Manager.
  - An orange dot while an app uses the **microphone** and a green dot for the **camera**, like macOS; hover it to see which app.
  - The **keyboard language** when more than one is installed; click it to switch.
  - A **notch** in the middle of the bar while something plays: the cover, the title and moving level bars. Rest the pointer on it for the time line and the previous / play / next buttons. It also shows the volume or screen brightness for a moment after they change, and the battery when the charger is plugged in or out or the battery runs low (also when nothing plays). And it keeps a **shelf** of files: drag files onto the notch (or the middle of the bar) to keep them close, then drag them out to wherever they should go, click to open, or remove them with ×. The shelf holds links to the files (up to 12), not copies. The notch shows on the main display; each part can be turned off in Settings → Menu bar.
  - On the right:
    - other apps' **tray icons**. Click and right-click are passed through to each app.
    - Wi-Fi, Sound, Battery, **Control Center** and the clock. Each opens WinMacDock's own panel, not the Windows flyout:
      - Wi-Fi: on/off, network list and joining a network. A password is entered right in the panel.
      - Sound: volume, mute and choice of output device.
      - Battery: charge and power source.
      - Control Center: Wi-Fi, Bluetooth and Dark Mode toggles, display brightness, volume, Now Playing controls, Lock Screen and Screenshot.
      - Clock: a calendar.
- **Launchpad**: the first page shows the apps you **pinned**, then what you used lately (**Recommended**), then **All apps** by name; more pages follow (scroll, arrow keys, Page Up/Down or the dots). Type to search every app; Return opens the highlighted one. Right-click an app to pin or unpin it, add it to the Dock, hide it from All apps or show it in its folder. Drag pinned icons to rearrange them; drop one onto another to make a folder; click a folder to open it, click its name to rename it, and drag an app out of the panel to take it out of the folder. **Show all** lists every pinned app when they do not fit in two rows. Your name (bottom left) opens your account settings; the power button has Lock, Log Out, Sleep, Restart and Shut Down.
- **Finder**: a light file manager of WinMacDock's own, opened from its Dock icon. It runs inside WinMacDock (no extra program) and gives its memory back when you close it.
  - Sidebar with your folders, the drives and the Recycle Bin; list view (sort by name, date, size or kind) and icon view; back, forward and a path bar you can click; tabs (`Ctrl+T`, `Ctrl+W`).
  - Type in the search field to filter the folder on show; type a name in the list to jump to it.
  - **Quick Look**: Space shows a picture or the start of a text file without opening it; the arrow keys move on to the next file.
  - Files: new folder (`Ctrl+Shift+N`), rename (`F2`), duplicate (`Ctrl+D`), copy, cut and paste, `Delete` to the Recycle Bin, and `Ctrl+Z` to take the last step back. Windows' own engine does the work, so progress, name clashes and the Recycle Bin behave as in File Explorer.
  - Drag files onto a folder, a place in the sidebar, the Dock or another program, and drop files from other programs into it. On the same drive a drop moves, onto another drive it copies; hold Ctrl to copy or Shift to move.
  - In the Recycle Bin: Put Back and Empty.
  - Folders opened from the Dock (Downloads, Recycle Bin), Spotlight and Launchpad open in Finder. Windows itself is not changed: File Explorer stays the default everywhere else, and one switch in Settings → General sends these back to it.
- **Spotlight**: a keyboard shortcut that you choose in Settings. Type to search, then Enter to open. It finds:
  - apps;
  - files and folders in your user folder, by name, through the Windows Search index (the same index File Explorer uses; nothing is sent anywhere);
  - Windows Settings pages ("wifi", "bluetooth", "dark mode" …);
  - sums, such as `12*(3+4)`, `15% * 80` or `sqrt(2)`. Enter copies the answer;
  - a web search for what you typed, always last.
- **Window buttons**: Windows' own minimize / maximize / close buttons are replaced in place by red, yellow and green buttons, also in apps that draw their own title bar (browsers, Electron apps). Office and apps such as Docker Desktop, which do not report their buttons to Windows, are handled too; other apps of that kind keep their own.
- **Touchscreen**: while you use a finger or pen, extra controls appear (Settings → General → Touch controls: Automatic / Always / Off):
  - A handle at the Dock's edge of the screen: tap it to open an auto-hidden Dock. Tap an icon to open it, hold it for its menu, or slide along the Dock to magnify.
  - Larger, spread-out window buttons.
  - Search and on-screen keyboard buttons in the menu bar.
  - Launchpad: flick to change page, hold then release for the menu, hold then move to rearrange, and tap the search field to open the keyboard.
- **Genie minimize**: every minimized window flows into its Dock icon along an S-shaped curve, whether it is minimized from the Dock, the yellow button, Win+Down or the app itself (Windows' own minimize animation is turned off while WinMacDock runs).
- **Window previews**: hover a running app in the Dock to see live thumbnails of its windows; click one to switch, or its × to close it.
- **Power menu** (menu-bar logo): Sleep, Hibernate (when enabled on the PC), Restart…, Shut Down…, Lock Screen and Log Out…; the last three ask first.
- **Wallpaper gallery**: 24 pictures to choose from in Settings, or all of them in turn every 1 minute to 1 hour. Windows shows and changes the pictures itself, so this costs nothing and keeps working when WinMacDock is closed. Choosing a picture replaces any slideshow set in Windows Settings.
- **Animated wallpaper**: Apple's aerial films (landscapes, cities, underwater, space; 139 of them) played behind the desktop icons. A film is downloaded when you choose it (about 50 MB to 1 GB) and played from disk. It pauses when the desktop is covered, the screen is locked or (optionally) the PC runs on battery.
- **Several displays**: every display gets the menu bar, the wallpaper and its own Dock (or, if you prefer, one Dock that follows the pointer to the display you use).

## Starting with Windows

With "Start WinMacDock when you sign in" on, a restart or sign-out leaves the Windows taskbar hidden, so the next sign-in shows WinMacDock instead of the taskbar. Windows still waits a few seconds after sign-in before starting startup apps; **Settings → General → Skip Windows' startup delay** removes that wait (it applies to all of your startup apps).

If a shutdown or restart fails because another app would not close, Windows does not start the apps it already closed again. The installer therefore adds a scheduled task, **WinMacDock Recovery**, that starts WinMacDock after such a failure (not if you had quit it yourself). Uninstalling removes the task.

## Settings

Open **Settings** from the menu-bar logo (WinMacDock Settings…), from the Dock's right-click menu, or from the Start-menu entry **WinMacDock Settings**. Changes apply immediately.

Settings are stored in `%APPDATA%\WinMacDock\config.toml`. If you edit that file by hand, run `winmacdock.exe --reload` to apply it.

## Command line

| Command | What it does |
|---|---|
| `winmacdock.exe` | start |
| `--settings` | open Settings (starts WinMacDock if needed) |
| `--launchpad`, `--spotlight` | open Launchpad / Spotlight |
| `--finder [folder]` | open Finder, at a folder if you give one |
| `--reload` | re-read `config.toml` |
| `--quit` | quit (`Ctrl+Alt+Shift+Q` also works) |
| `--restore` | bring the Windows taskbar back after a forced kill |
| `--frame-stats` | log animation frame timing to `%APPDATA%\WinMacDock\log.txt` |

## Building

Needs Rust (MSVC toolchain) and Visual Studio Build Tools (C++ workload). The installer also needs Inno Setup 6 (`winget install JRSoftware.InnoSetup`).

```powershell
cargo build --release              # target\release\winmacdock.exe
.\scripts\build-installer.ps1      # dist\WinMacDock-Setup-<version>.exe
.\scripts\make-icon.ps1            # regenerate assets\app.ico
```

## Resource use

Measured on a laptop with Intel Iris Xe graphics, 1920×1080 at 125%:

| State | RAM (working set) | CPU |
|---|---|---|
| Idle, wallpaper paused | about 20 MB | under 1% of one core |
| Animated wallpaper (a 1080p film) | about 30 MB while paused, up to about 180 MB after playing | not measured for these films |

The Dock and Launchpad animate at 60 fps on that machine.

## Limitations

- WinMacDock cannot show other apps' own menus (File / Edit / View) in the menu bar, because Windows does not expose them.
- Apps that do not report their title-bar buttons to Windows keep their own buttons (except Office and apps built like Docker Desktop).
- When a window minimizes by itself (Win+Down, its own button), the genie uses a picture taken in the background up to a few seconds earlier.
- With several displays, every display gets the menu bar and live wallpaper. Each display has its own Dock with the same apps; a window minimizes into the Dock of its own display. With Settings → Dock → "Show the Dock on every display" off, there is one Dock instead, which moves to another display when you push the pointer against that display's edge (like macOS). Launchpad and Spotlight open on the main display. A secondary display with a different scale uses the main display's scale.
- Another program that also hosts tray icons can hold that role first, for example another dock app. In that case WinMacDock leaves it alone and shows no tray icons.
- Finder is deliberately small: search looks only in the folder on show, there are no picture thumbnails or column view, and a folder's size is not added up. Network places and phones are reached through File Explorer.
- WinMacDock uses no Apple artwork. App icons come from Windows.

## Wallpapers

No wallpaper is part of this project or its installer; they are downloaded to your PC when you choose them in Settings.

- The pictures come from the public gallery of the [Muelle](https://github.com/crafter-station/Muelle) project and belong to their authors (see its `wallpapers/SOURCES.md`). Each download is checked against the gallery's size and SHA-256.
- The films are Apple's aerial screen savers. They belong to Apple, which gives no licence for other uses; WinMacDock only downloads them from Apple's own server, the way an Apple TV does, and Apple may change or remove that at any time. Do not pass them on.

## License

[MIT No Attribution](LICENSE). Use, change, rebrand (white-label) and sell it freely, with no need to credit this project.
