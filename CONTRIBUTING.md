# Contributing

Bug reports and pull requests are welcome. Include reproduction steps, terminal size,
OS, and mpv version when reporting playback or rendering issues. Redact private stream
URLs/tokens and avoid sharing your library file without checking its contents.

## Development

Use the Blood toolchain pinned in `package.blood`. Run with an isolated library:

```bash
blood pkg fetch
blood run -- --data-dir /tmp/interstellarfm-dev
blood test
blood check
blood lint blood/*.blood
```

Application code lives in `blood/`. `blood/view.blood` uses Blood's `terminal` grid
and diff encoder; the POSIX shim in `native/platform.c` still owns terminal I/O and
libcurl bindings. Playback is handled by mpv via JSON IPC. See [Blood's agent skill](https://github.com/anomalyco/blood/blob/dev/skills/blood/SKILL.md) for the language workflow.

Tests use local fixtures and do not need public APIs or audio devices. To run the
interactive integration checks:

```bash
blood build -o target/interstellarfm-cli
python3 scripts/smoke-test.py        # Real TUI + mpv, local HTTP, silent output
python3 scripts/smoke-test.py --codecs  # Also MP3/AAC/Ogg/HLS; requires ffmpeg
python3 scripts/smoke-test.py --meter-mode loudness
```

CI runs the Blood checks, native build, and mpv smoke tests on Linux. See
[Repository automation](docs/maintenance.md) for information about the default branch.

## README screenshots

Install `mpv`, `xorg-server-xvfb`/`xvfb`, `xterm`, `xdotool`, and ImageMagick, plus
a monospace font such as DejaVu Sans Mono. Then run:

```bash
blood build -o target/interstellarfm-cli
python3 scripts/screenshots.py
```

This captures Saved, History, and Search from the actual application running in xterm
on a private Xvfb display. It fetches public Radio Browser stations, plays streams with
mpv's **null audio output** to populate genuine History, and searches for jazz. Your
normal library/config are never opened. Internet access and available streams are
required; counts and metadata naturally change between captures.

Images are saved in `docs/screenshots/`. Review them before committing; do not include
private URLs or desktop windows. See [PLAN.md](docs/PLAN.md) for implementation context and
the remaining roadmap.
