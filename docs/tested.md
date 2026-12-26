# What we tested

## GPUI apps, as released

Downloaded in December 2026 and not changed, on Linux with X11. The numbers are the controls on the first screen.

| App | Controls | Without a name | What we did |
| --- | --- | --- | --- |
| [Zedis](https://github.com/vicanso/zedis) 0.20.1 | 7 | 0 | Opened a dialog and filled it in |
| [Flea](https://github.com/thisisgm/flea) 0.6.1 | 20 | 0 | Switched views, opened settings, changed folder |
| [Athas](https://github.com/athasdev/athas) 0.21.3 | 24 | 0 | Chose the dark theme, went through setup, opened the file tree |
| [DBDelve](https://github.com/ShayanAbbas1/dbdelve) 0.9.0 | 16 | 15 | Opened a connection form and filled in a name. The buttons work, but an agent cannot tell which is which |
| [Zed](https://github.com/zed-industries/zed) 1.33.0 | 23 | 2 | Answered the trust dialog. Zed shows nothing unless started with `ZED_EXPERIMENTAL_A11Y=1` |

Some parts cannot be read, such as Athas's theme cards and the text in Zed's editor.

## One GPUI app on every platform

A script opens an item, checks it and goes back, ten times on each platform.

| Where the app runs | What the app needs | Passed |
| --- | --- | --- |
| macOS, Windows, Linux (X11) | Labels | 10 of 10 on each |
| iOS Simulator, Android emulator | [`playdesk-probe`](../crates/playdesk-probe) | 10 of 10 on each |
| Browser (WebAssembly) | `playdesk-probe`, called from a browser tool | 10 of 10 |

Not tested yet: real iPhones, Wayland, Linux with a real GPU.

## Text or screenshot?

Median of 10 runs with playdesk 0.1.2. Time is for reading the window only, without the model.

| App | Text | Screenshot |
| --- | --- | --- |
| macOS, small form | 50 ms, 0.4 KB | 200 ms, 180 KB |
| Windows, Calculator | 0.7 s, 1.5 KB | 0.3 s, 14 KB |
| Linux, GNOME Calculator | 0.8–1.0 s, 3.5 KB | 0.2 s, 23 KB |
| Android, Settings | 2.6 s, 3.3 KB | 1.2 s, 150 KB |

Text is much smaller and names every control. Except on macOS, it is also slower to read. Large windows take longer: File Explorer with 294 elements took 1.8 s on Windows.
