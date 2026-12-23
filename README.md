# Interstellar FM CLI

*radio from the universe via the internet*

A keyboard-first internet radio player for your terminal. Discover stations with
[Radio Browser](https://www.radio-browser.info/), save favorites, revisit your
listening history, or add a stream URL or `.pls` playlist directly.

## Screenshots

**Saved**

![Saved stations with compact vote and click counts and a live player](docs/screenshots/saved.png)

<details>
<summary>History</summary>

![Listening history in Interstellar FM CLI](docs/screenshots/history.png)

</details>

<details>
<summary>Search</summary>

![Live Radio Browser search results for jazz, sorted by votes](docs/screenshots/search.png)

</details>

Captured from the running app with public stations in an isolated demo library.

## Install and run

This branch is the **Blood** port. It uses the same config and library files as the
Rust version on `master`.

Requires **Linux**, [Blood 0.0.19](https://github.com/anomalyco/blood/releases/tag/v0.0.19),
Clang 16+, libcurl development headers, and [mpv](https://mpv.io/) on your `PATH`.
On Debian/Ubuntu, the system packages are `clang libcurl4-openssl-dev mpv`.

Build from a checkout and copy the binary to a standard user-local location:

```bash
blood pkg fetch
blood build -o target/interstellarfm-cli
install -Dm755 target/interstellarfm-cli "$HOME/.local/bin/interstellarfm-cli"
```

Add these lines to `~/.bashrc` (Bash) or `~/.zshrc` (Zsh), then open a new terminal:

```bash
export PATH="$HOME/.local/bin:$PATH"
alias ifm='interstellarfm-cli'
```

For **Fish**, run these once to persist the PATH entry and `ifm` alias:

```fish
fish_add_path "$HOME/.local/bin"
alias --save ifm interstellarfm-cli
```

Launch with **`ifm`** or `interstellarfm-cli`. To run without installing,
use `blood run` or `./target/interstellarfm-cli`.

## Controls

| Action | Default keys |
| --- | --- |
| Open Saved / History / Search | `1` / `2` / `3` |
| Previous / next tab | `Left` / `Right` or `h` / `l` |
| Switch focus between tabs and station list | `Tab` or `Shift+Tab` |
| Move up / down | `Up` / `Down` or `k` / `j` |
| First / last station | `Home` / `End` or `gg` / `G` |
| Page / half-page up or down | `PgUp` / `PgDn`, `Ctrl+U` / `Ctrl+D` |
| Edit search or local filter | `/` |
| Cycle sort / reverse order / refresh Search | `o` / `O` / `r` |
| Play selected station | `Enter` |
| Pause / go live; stop | `p` or `Space`; `s` to stop |
| Volume up / down | `+` / `-` or `v` / `V` (`=` also raises volume) |
| Toggle mute | `m` |
| Toggle favorite; remove from Saved with confirmation | `f`; `d` to remove |
| Add a stream URL or local/remote `.pls` | `a` |
| Station details / help | `i` / `?` |
| Quit | `q` or `Ctrl+C` |

When the tabs have focus, `Enter` or `Down` returns to the list without playing.
While editing a search or filter, `Tab` returns to the list without clearing the
query. `Enter` submits a search immediately and returns to results; press it again
to play. `Esc` leaves the field or closes a dialog.

Sort cycles through **Clicks → Name → Click trend → Votes** (default). Counts are
compact (`23k`, `2.3k`); station details show exact values. Clicks are not listener counts.

## Configuration

Copy [`config.example.toml`](config.example.toml) to
`~/.config/interstellarfm-cli/config.toml` to customize shortcuts, color, and settings.
Run `interstellarfm-cli --help` for options or `--check` for diagnostics.

See the [usage guide](docs/usage.md) for playlist imports, saved-data locations,
and playback details. For development and tests, see [Contributing](CONTRIBUTING.md).

## License

Released under the [MIT License](LICENSE).
Discovery is provided by Radio Browser; playback uses mpv.
