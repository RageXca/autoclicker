# Autoclicker

Rust autoclicker for Windows with:

- a **GUI**
- **mouse click** control with left or right button selection
- **key repeat** control for repeating a keyboard key
- the ability to run **mouse clicks and key repeats together**
- **fixed or random interval timing**
- **multi-click batches** on each timer tick
- mouse targeting at the **current cursor**, a **fixed position**, or a **random point inside an area**
- a **global hotkey** that starts and stops the configured actions

## Run it

Launch the GUI:

```powershell
cargo run
```

You can also prefill the GUI with command-line options:

```powershell
cargo run -- --mode keyboard --key space --interval-ms 50 --hotkey ctrl+alt+f8
```

To prefill both actions at once:

```powershell
cargo run -- --button left --key space --interval-ms 50 --hotkey ctrl+alt+f8
```

To prefill random timing and area clicking:

```powershell
cargo run -- --button left --click-count 3 --mouse-target area --mouse-x 400 --mouse-y 300 --area-width 250 --area-height 180 --random-interval-min-ms 40 --random-interval-max-ms 90
```

## GUI controls

- Enable **Mouse click**, **Key repeat**, or both
- Choose the mouse button and/or keyboard key
- Set **clicks per interval** for mouse mode
- Choose the mouse target:
  - **Current cursor**
  - **Fixed position**
  - **Random area**
- Use the **Record Current Cursor** button to capture the live mouse location into the fixed-position fields
- Use **Use Current Cursor as Area Origin, Then Click Destination** to capture the current cursor as the first corner and the next mouse click as the destination corner of the random area
- Set either a fixed interval or a random **minimum/maximum** interval in milliseconds
- Choose the hotkey modifiers and hotkey key
- Click **Apply Settings**
- Click **Start** or press the hotkey to begin
- Press the same hotkey again or click **Stop** to end the actions

When both actions are enabled, each timer tick sends the configured mouse clicks and the key press together.
When **Random area** is enabled, each mouse click picks a new point inside the configured rectangle. The area capture button uses the current cursor as the first corner and your next mouse click as the opposite corner.

The default hotkey is `Ctrl+Alt+F6`, and the default interval is `100` ms.

## Supported keys

The GUI supports:

- `A` to `Z`
- `0` to `9`
- `F1` to `F24`
- `Space`, `Tab`, `Enter`, `Backspace`, `Escape`
- `Insert`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`
- `Left Arrow`, `Right Arrow`, `Up Arrow`, `Down Arrow`

Supported hotkey modifiers:

- `Ctrl`
- `Alt`
- `Shift`
- `Win`

## Test

```powershell
cargo test
```

## Bundle for another Windows machine

Build a distributable release bundle:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\Build-Bundle.ps1
```

That creates:

- `dist\autoclicker-windows-x64\`
- `dist\autoclicker-windows-x64.zip`

The bundle includes the GUI executable, a launcher script, and a bundle README. The release build uses a static C runtime, and the packaged executable depends only on normal Windows system DLLs such as `user32.dll` and `kernel32.dll`.
