# Graph Dracula

A small, fast viewer for time series in CSV, Excel, Parquet and other files. Runs on macOS, Windows and Linux, and in the browser at
[graph.torkleyy.com](https://graph.torkleyy.com).

![An e-bike ride with speed, power, motor temperature, error codes and status bits](docs/screenshot.png)

- **Opens CSV files as they are.** It detects the separator, decimal comma, thousands separators, encoding,
  header, units, preamble lines, column types and the time format. A time column becomes the x axis, or else
  one that rises in even steps; without either, you pick the x column.
- **And other formats**: Excel, OpenDocument, Parquet, Arrow and JSON, also compressed. See [Formats](#formats).
- **Fast.** 3 million rows (208 MB) load in about 0.1 s, and zooming takes about 1.4 ms of CPU time per
  frame on an Apple silicon laptop.
- **Lines, steps, bits, states and events.** Status registers become one lane per bit, codes become
  labelled blocks, and sparse comments become markers.
- **Joined files**: logs that are split into several files, or a whole folder, as one timeline. Folders that are
  too large for the memory or for a slow drive [load in parts](#large-folders).
- **A list of events**: when each error, state or bit began and how long it lasted. A click goes there.
- **Computed channels**, such as `battery * current` or `mean(Power, 120)`.
- **Configs** for recurring files, chosen automatically by file name and columns.
- **Names and values next to the lines**: in a column beside the plots or, to make these wider, in a row above each or
  in the plots as a legend. The values can stand at the pointer, too.
- **Live streams** from a serial port, TCP, UDP or another program. See [Live streams](#live-streams).
- **Works on phones**, upright and sideways, in the browser.
- **Loads from servers, too**, if a config names an address that answers with CSV.
- **Follows the file.** When it changes, the plots update and keep your zoom and arrangement. If a text file only got
  longer, just the new lines are read.
- **Copies the view as an image**, ready to paste into a chat or a report.
- **Catppuccin** themes: Latte, Frappé, Macchiato and Mocha, or following the system.

## Install

Download the archive for your system from the
[releases](https://github.com/torkleyy/graph-dracula/releases), unpack it and run `graph-dracula`. The
binaries are not signed: on macOS run `xattr -d com.apple.quarantine graph-dracula` once, on Windows choose
**More info › Run anyway**.

Or build it with a recent stable [Rust](https://rustup.rs):

```sh
cargo install --locked --git https://github.com/torkleyy/graph-dracula
```

### In the browser

[graph.torkleyy.com](https://graph.torkleyy.com) needs no installation, only a browser from 2023 or later. Your
files stay on your device. It cannot follow changes to a file or save configs, and it loads large files more slowly.
Files of 1 GB work in every format, but a table with some hundred million rows may need the desktop version.

## Use

```sh
cargo run --release -- samples/e-bike/ride_2025-06-14.csv samples/greenhouse.csv
```

You can also drop files onto the window. Several files open as tabs, and a folder as one timeline. `--join`,
**Join files …** on the start page or a right-click on a tab put several files on one timeline, too. Their columns
go by name. Rows with the same time become one, so it also works for devices that write a file each.

### Large folders

A folder loads as a whole if that takes less than about 5 seconds and its files have at most a quarter of the
size of the memory. Otherwise it opens with the latest files. The timeline still spans all of them, with a mark
where files are not loaded: these load when you move or zoom there, and make room for others.

**12 of 365 files** in the top bar tells how many are loaded, and has a button to load all of them anyway. Until
then, formulas such as `integral`, the limits of y and the list of events only know the loaded files. Times count
as they are written, even after a clock was set back.

This needs text files (CSV or JSON Lines, also packed) with dates that are written the same way in all of them.
Folders with other files load as a whole.

### Controls

| Input | Action |
| --- | --- |
| Scroll, pinch | Zoom at the pointer |
| Drag, sideways scroll, Shift + scroll | Pan |
| Right drag, Shift + left drag | Zoom to a range of x |
| ⌘/Ctrl + drag | Zoom to a box |
| Double-click | Reset the plot or axis |
| Any of these on an axis | Only that axis |
| ⌘/Ctrl + O, W, R | Open, close, reload |
| ⌘/Ctrl + Shift + O | Join files into one timeline |
| ⌘/Ctrl + L | Open a live stream |
| ⌘/Ctrl + S, C | Save the view as a config, copy it as an image |
| ⌘/Ctrl + Y, 0 | Fit y to the visible range, reset the view |
| ⌘/Ctrl + E | List the events |
| ⌘/Ctrl + B | Names beside the plots or, as chosen under **View › Names**, above or in them |
| Ctrl + Tab | Next file, with Shift the previous one |
| Right-click an axis | Type exact limits; ignore outliers; time zone and clock of the x axis |
| Right-click a plot | Hide it |
| Drag the gap between two plots | Change their heights; double-click evens them out |
| Click a name | Edit the channel: colour, formula, unit, style, axis; show it in another plot, too |
| Click a swatch | Show or hide the channel |
| Alt + click a swatch | Show only that channel; again, the others come back |
| Click the name of the x axis | Use another column |
| Drag a name | Move the channel to another plot, or below the last for a new one |

Over time, scrolling and dragging move x only, so that the lines stay in view; zoom y on its axis or with a
box. On curves, such as force over displacement, they move both. There, right drag and Shift +
left drag zoom to a box as well; a flat or narrow one selects a range.

With a finger, on a phone or a tablet:

| Touch | Action |
| --- | --- |
| Tap | Show the values there; a tap on the line removes it |
| Drag the time below the plots | Move the line |
| Swipe sideways | Pan |
| Swipe up or down | Scroll the plots; on a y axis or on curves, pan |
| Pinch | Zoom x |
| Pinch upright or on a y axis | Zoom y |
| Double-tap | Reset the plot or axis |
| Hold | What a right-click does |

On narrow screens, the names stand above the plots until you change that in the top bar. **Config** and
**Controls** are under **View** there.

**View** has the themes, and **Values at the pointer** for a card with the values of the plot. Hidden channels and new
formulas are under **+ more** below the names or, if these stand above or in the plots, under **Channels** in the top
bar. **Hide all channels** is there, too, to begin with an empty view and switch on only what you need.

## Formats

The content decides what a file is, not its name.

| Format | Files |
| --- | --- |
| Text | CSV, TSV and others with any separator or aligned columns |
| Spreadsheets | Excel (`.xlsx`, `.xlsm`, `.xls`), OpenDocument (`.ods`) |
| Parquet | with Snappy, zstd, gzip, LZ4 or no compression |
| Arrow | Feather, IPC files and streams |
| JSON | a list of records, one record per line, or lists by name, also inside of a document |
| Packed | any of these as `.gz` or `.zst`, or in a `.zip` |

Each sheet of a workbook and each file in an archive opens as its own tab, except for those without numbers and for
hidden sheets. `--join` and the menu of a tab put them on one timeline as well. In a sheet, the table may start below a title and notes. Nested fields become columns such as
`motor.temp`. Lists and binary data in Parquet and Arrow files are left out, which a message says.

Not supported are Brotli and LZO in Parquet files, binary Excel workbooks (`.xlsb`) and files with a password.

## Live streams

**Open › Live stream …** plots what a device or a program sends while it arrives. Or name it on the command line:

| Address | Rows come from |
| --- | --- |
| `serial:///dev/ttyUSB0?baud=9600`, `serial://COM3` | a serial port, by default at 115200 baud |
| `tcp://192.168.1.20:9000` | a server to connect to |
| `tcp://:9000` | devices that connect to this port |
| `udp://:9000` | datagrams to this port |
| `-` | the standard input, as in `my-logger \| graph-dracula -` |

Every line of text is a row. The app finds out which of these it is:

```
time,temp,hum                       CSV; the header is optional
21.5,40
temp:21.5,hum:40                    names and values, as for the plotter of the Arduino IDE
{"motor": {"temp": 21.5}}           JSON, one object per line
```

The x axis is the time in the rows, if there is one with a date or that only rises, or else the time at which they
arrived. The view goes along with the latest rows until you move away from them; **Latest** in the top bar goes back.
Zooming keeps them in view.

All rows stay in memory until you close the tab, which asks first if more than a minute of them is not saved.
**Live › Save the rows as CSV …** in the top bar writes them to a file. Lines without values, such as a greeting, are left
out. A lost connection is opened again as soon as possible.

Anyone in your network can send to a port that waits for TCP or UDP, as long as the tab is open.

## Configs

Arrange a view and choose **Config › Save view as config**, or write a TOML file. See
[`samples/e-bike/graph-dracula.toml`](samples/e-bike/graph-dracula.toml) for a complete example.

Configs are read from the config folder (**Config › Open config folder**) and from a `graph-dracula.toml`
next to the file. If several match, the most specific one is used. `--config FILE` forces one.

```toml
name = "Battery bench"
x = "time"                          # optional, otherwise detected

[match]                             # all conditions must hold
file = "bench_*.csv"
columns = ["voltage", "current"]

[csv]                               # optional, only if the detection of a text file is wrong
delimiter = ";"
decimal = ","
header = true                       # also for spreadsheets

[time]                              # optional
zone = "local"                      # or "utc", "+02:00"; otherwise as in the file
shift = "-1h"                       # corrects a clock that was wrong

[[plot]]                            # one per plot, from top to bottom
height = 1.5                        # relative to the others
# visible = false                   # hides the plot until you show it
left = { label = "V", min = 40.0, max = 60.0 }
right = { ignore_outliers = true }  # single values far off do not flatten the lines

[[channel]]
column = ["voltage", "U_bat"]       # the first one present is used; * and ? work too
name = "Voltage"
unit = "V"
plot = 1
axis = "left"                       # or "right"
color = "peach"                     # any Catppuccin accent
style = "line"                      # line, step, bits, state, events
decimals = 2
visible = true

[[channel]]
formula = "voltage * current / 1000"
name = "Power"
unit = "kW"

[[channel]]
column = "error"
lookup = "errors"                   # shows texts instead of codes

[[channel]]
column = "status"
bits = { 0 = "Running", 3 = "Hot" } # one lane per bit

[lookup.errors]
0 = "OK"
21 = "Overcurrent"
```

A config can also

- **build upon others**, next to it or in the config folder: `include = ["base.toml", "private.toml?"]`. One that
  ends in `?` may be missing. A channel with the name of an included one only changes what it mentions. The app does
  not write to such a config; saving the view makes a copy that stands alone.
- **scale columns by their names**, such as fixed-point numbers: `[csv.scale]` with `"*_FP10" = 0.1`.
- **say more about a bit**: `3 = { name = "Valve", on = "heat", off = "cool", color = "red" }`. Bits that are never
  set get no lane, unless they have `always = true`.
- **say more about a code**: `21 = { text = "Overcurrent", detail = "Check the wiring" }`. The list of events shows it.
- **have texts in several languages**: `name = { en = "Supply air", de = "Zuluft" }`, and in the same way for labels,
  bits and lookups. The system decides, or `language = "de"` in `settings.toml`.

Times that jump back are either sorted, if the rows are out of order, or go on where the clock was set back. The
data decides, or `backwards = "sort"` or `"continue"` under `[time]`.

### Data from a server

A config with a `[source]` loads from any address that answers with a table, such as InfluxDB, QuestDB, ClickHouse or
a script of yours. It then appears on the start page and under **Open**. This one is for InfluxDB 1:

```toml
name = "Heat pump"

[source]
url = "https://influx.example/query?db=plant&q=SELECT * FROM unit WHERE id = '{system}' AND time >= {from:ms}ms AND time < {to:ms}ms"
span = "24h"                        # loaded at once; more follows when you move there

[source.headers]
Accept = "application/csv"
Authorization = "Token {secret:token}"

[source.choices]                    # what to ask before loading: a list, or a column of a table
system = { url = "https://influx.example/query?db=plant&q=SHOW TAG VALUES WITH KEY = id", column = "value" }
```

- `{from}` and `{to}` are the time to load, like `2025-06-14T15:00:00.000Z` or as a number with `:s`, `:ms`, `:us` or
  `:ns`. `{system}` is what was chosen. Spaces and quotes in an address need no encoding.
- `{secret:token}` is asked for once and kept in `secrets.toml` next to the settings, not in the config, so you can
  share the config. It is only ever sent to this server; all addresses of a source have to be on the same one.
- `url` may be a list. The rows are joined by time, like those of several files.
- `latest` is an address that answers with the last row, for servers whose data does not reach until now.
- `body` is sent along as a POST. `insecure = true` accepts any certificate, for servers that signed their own. Secrets
  are asked for anew then, as anyone could pose as the server.

### Live streams with a config

The `url` of a source may also be the address of a [live stream](#live-streams), which then has nothing else under
`[source]`:

```toml
name = "Test bench"

[source]
url = "udp://:9000"

[[channel]]
column = "temp"
unit = "°C"
```

### Formulas

Channels are used by name; quote names that contain other characters: `"Outlet temp" - inlet`. `t` is the
x value, in seconds on a time axis.

- Operators: `+ - * / % ^`, `< <= > >= == !=`, `&& || !`
- Per value: `abs sqrt exp ln log10 sin cos tan floor ceil round sign`, `min(a, b, …)`, `max(a, b, …)`,
  `clamp(x, lo, hi)`, `if(cond, a, b)`, `bit(x, n)`
- Over x: `delta(x)`, `deriv(x)`, `integral(x)`, `mean(x, width)`

Empty cells stay empty. `min` and `max` ignore them as long as one of their channels has a value.

## Develop

```sh
cargo test
cargo build --release                               # one file, about 6 MB
cargo run --example generate                        # rewrites the synthetic files in samples/
cargo run --example generate -- 3000000 big.csv     # a large file for speed tests
uv run tests/files/generate.py                      # rewrites the test files in other formats
```

The web version is built with [Trunk](https://trunkrs.dev), and every push to `main` publishes it:

```sh
rustup target add wasm32-unknown-unknown
trunk serve --release
```

To be small, it is two programs: the page, and [`loader`](loader), which reads files in the background. The browser
draws the texts instead of the libraries that do it on the desktop, see [`vendor`](vendor/README.md).

`--features script` adds scripted input, screenshots and frame timing for visual checks; see
[`src/script.rs`](src/script.rs). `GRAPH_DRACULA_DIR` moves the settings and configs elsewhere.

Drawing happens in two steps. `engine/src/draw.rs` reduces each channel to at most four points per pixel column,
using a min/max pyramid, so the cost depends on the plot width and not on the number of rows. `src/gpu.rs`
draws the anti-aliased result into a texture that is reused until the view changes.

## License

Copyright © 2026 Thomas Schaller

Graph Dracula is free software under the [GNU General Public License](LICENSE), version 3 or, at your option,
any later version. It comes without any warranty.

The interface uses a subset of [IBM Plex Sans](https://github.com/IBM/plex), renamed as its license asks. It is
under the [SIL Open Font License](assets/Sans-LICENSE.txt). `THIRD-PARTY.txt` in the release archives and
[licenses.txt](https://graph.torkleyy.com/licenses.txt) on the website have the licenses of the libraries.
