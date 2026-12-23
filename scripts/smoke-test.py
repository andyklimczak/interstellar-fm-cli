#!/usr/bin/env python3
"""Opt-in Linux TUI/playback smoke test; uses local HTTP and mpv's null audio output.

Run after blood build -o target/interstellarfm-cli: python3 scripts/smoke-test.py
No public radio server, speakers, or changes to your normal library are needed.
"""
import argparse
import contextlib
import fcntl
import http.server
import io
import json
import math
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import socket
import struct
import subprocess
import tempfile
import threading
import time
import wave
from urllib.parse import urlsplit

BINARY = Path(__file__).resolve().parents[1] / "target/interstellarfm-cli"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--codecs", action="store_true", help="Also test MP3, AAC, Ogg, and HLS (requires ffmpeg)")
    parser.add_argument("--meter-mode", choices=["bands", "loudness"], default="bands")
    parser.add_argument("--binary", type=Path, default=BINARY, help="Test an alternate build")
    args = parser.parse_args()
    binary = args.binary.resolve()
    if not binary.is_file():
        raise SystemExit("Run blood build -o target/interstellarfm-cli first")
    mpv = shutil.which("mpv")
    if not mpv:
        raise SystemExit("Install mpv first")
    with tempfile.TemporaryDirectory(prefix="interstellarfm-smoke-") as temp:
        root = Path(temp)
        audio = io.BytesIO()
        with wave.open(audio, "wb") as wav:
            wav.setnchannels(1)
            wav.setsampwidth(2)
            rate = 24000
            wav.setframerate(rate)
            # Quiet bass followed by loud mids and treble.
            def tone(amplitude, hz):
                samples = (round(amplitude * math.sin(math.tau * hz * i / rate)) for i in range(rate))
                return struct.pack(f"<{rate}h", *samples) * 2
            wav.writeframes((tone(600, 80) + tone(26000, 800) + tone(26000, 5000)) * 20)
        streams = {"/live.wav": ("audio/wav", audio.getvalue())}
        if args.codecs:
            ffmpeg = shutil.which("ffmpeg")
            if not ffmpeg:
                raise SystemExit("Install ffmpeg to use --codecs")
            common = [ffmpeg, "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=44100"]
            for ext, codec in [("mp3", "libmp3lame"), ("aac", "aac"), ("ogg", "libvorbis")]:
                subprocess.run(common + ["-t", "8", "-c:a", codec, str(root / f"test.{ext}")], check=True)
            subprocess.run(common + ["-t", "20", "-c:a", "aac", "-f", "hls", "-hls_time", "1", "-hls_list_size", "0", str(root / "test.m3u8")], check=True)
            for path in root.glob("test*"):
                streams[f"/{path.name}"] = ("application/octet-stream", path.read_bytes())
            manifest = (root / "test.m3u8").read_bytes()

            def set_hls_title(index, title):
                tag = ('#EXT-X-KAST-STATION-NAME:SmokeKast\n'
                       f'#EXT-X-DATERANGE:ID="np-{index}",CLASS="com.kast.nowplaying",'
                       f'START-DATE="2026-01-01T00:00:{index:02}Z",X-TITLE="{title}",X-ARTIST="TestArtist"\n')
                payload = manifest.replace(b"#EXTM3U\n", b"#EXTM3U\n" + tag.encode(), 1)
                streams["/test.m3u8"] = ("application/vnd.apple.mpegurl", payload)

            set_hls_title(0, "TrackAlpha")

        live_requested = threading.Event()

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                path = urlsplit(self.path).path
                if path == "/live.wav":
                    live_requested.set()
                entry = streams.get(path)
                if entry is None:
                    self.send_error(404)
                    return
                mime, payload = entry
                self.send_response(200)
                self.send_header("Content-Type", mime)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                with contextlib.suppress(BrokenPipeError, ConnectionResetError):
                    self.wfile.write(payload)

            def log_message(self, *_args):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stream = f"http://127.0.0.1:{server.server_port}/live.wav"
        wrapper = root / "mpv-null"
        wrapper.write_text(f'#!/bin/sh\necho $$ >> "{root}/player-pids"\nexec "{mpv}" --ao=null "$@"\n')
        wrapper.chmod(0o700)
        config = root / "config.toml"
        config.write_text(f'mpv_path = "{wrapper}"\naudio_meter_mode = "{args.meter_mode}"\n')
        library_path = root / "data/library.json"
        transcript = bytearray()
        pid, fd = pty.fork()
        if pid == 0:
            os.environ["TERM"] = "xterm-256color"
            os.execv(str(binary), [str(binary), "--offline", "--data-dir", str(root / "data"), "--config", str(config)])
        fcntl.ioctl(fd, 0x5414, struct.pack("HHHH", 32, 110, 0, 0))  # TIOCSWINSZ
        exited = False

        def pump(seconds=0.25):
            deadline = time.monotonic() + seconds
            while time.monotonic() < deadline:
                ready, _, _ = select.select([fd], [], [], 0.05)
                if ready:
                    try:
                        transcript.extend(os.read(fd, 65536))
                    except OSError:
                        return

        def send(text):
            os.write(fd, text.encode())
            pump()

        def library():
            try:
                return json.loads(library_path.read_text())
            except (FileNotFoundError, json.JSONDecodeError):
                return {}

        def latest_player_pid():
            return (root / "player-pids").read_text().splitlines()[-1]

        def player_property(name):
            try:
                player_pid = latest_player_pid()
                command = Path(f"/proc/{player_pid}/cmdline").read_bytes().decode().split("\0")
                ipc = next(arg.split("=", 1)[1] for arg in command if arg.startswith("--input-ipc-server="))
                with socket.socket(socket.AF_UNIX) as client:
                    client.settimeout(1)
                    client.connect(ipc)
                    client.sendall((json.dumps({"command": ["get_property", name], "request_id": 99}) + "\n").encode())
                    with client.makefile() as response:
                        for line in response:
                            value = json.loads(line)
                            if value.get("request_id") == 99:
                                return value.get("data")
            except (OSError, ValueError, StopIteration, IndexError):
                return None

        def wait_for(predicate, label):
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                pump(0.1)
                if predicate():
                    return
            raise AssertionError(f"Timed out: {label}\nTerminal output:\n{transcript.decode(errors='replace')}")

        try:
            pump(0.5)
            send("a")
            send(f"\x1b[200~{stream}\x1b[201~")
            send("\tSmoke radio")
            send("\r")
            wait_for(lambda: b"Choose favorites" in transcript, "add preview")
            send("p")
            wait_for(lambda: len(library().get("history", [])) == 1, "successful mpv playback/history")
            assert len(library()["favorites"]) == 1
            check_cmd = [str(binary), "--check", "--data-dir", str(root / "data"), "--config", str(config)]
            locked = subprocess.run(check_cmd, capture_output=True, text=True, timeout=5)
            assert locked.returncode != 0 and "Another Interstellar FM instance" in locked.stderr
            quiet, loud = ("⣀", "⣿") if args.meter_mode == "bands" else ("▂", "█")
            wait_for(lambda: quiet.encode() in transcript, "quiet tone registers on the audio meter")
            wait_for(lambda: loud.encode() in transcript, "loud tone fills the audio meter")
            first_player = latest_player_pid()
            first_play = library()["history"]
            send("p")
            wait_for(lambda: "Ⅱ".encode() in transcript, "pause indicator")
            wait_for(lambda: not Path(f"/proc/{first_player}").exists(), "pause disconnects mpv")
            assert latest_player_pid() == first_player, "pause should not start another player"
            live_requested.clear()
            send(" ")
            wait_for(live_requested.is_set, "resume makes a new stream request")
            wait_for(
                lambda: latest_player_pid() != first_player and player_property("time-pos") is not None,
                "a fresh mpv session plays the stream",
            )
            send("+")
            wait_for(lambda: player_property("volume") == 75, "volume")
            send("m")
            wait_for(lambda: player_property("mute") is True, "mute")
            send("m")
            wait_for(lambda: player_property("mute") is False, "unmute")
            assert library()["history"] == first_play, "going live should not re-record playback"
            send("d")
            send("n")
            assert len(library()["favorites"]) == 1
            send("d")
            send("\r")
            wait_for(lambda: library().get("favorites") == [], "favorite removal")
            assert len(library()["history"]) == 1
            # Import two entries, select all, save without interrupting playback.
            pls = root / "stations.pls"
            pls.write_text(f"[playlist]\nFile1={stream}?one\nTitle1=One\nFile3={stream}?two\nTitle3=Two\n")
            transcript.clear()
            send("a")
            send(f"\x1b[200~{pls}\x1b[201~")
            send("\r")
            wait_for(lambda: b"Choose favorites" in transcript, "PLS preview")
            send("a")
            send("\r")
            wait_for(lambda: len(library().get("favorites", [])) == 2, "multiple PLS favorites")
            pls.unlink()
            assert len(library()["history"]) == 1  # Import did not autoplay.
            if args.codecs:
                for count, ext in enumerate(["mp3", "aac", "ogg", "m3u8"], start=2):
                    transcript.clear()
                    send("a")
                    send(f"\x1b[200~http://127.0.0.1:{server.server_port}/test.{ext}\x1b[201~")
                    send("\r")
                    wait_for(lambda: b"Choose favorites" in transcript, f"{ext} preview")
                    send("p")
                    wait_for(lambda: len(library().get("history", [])) == count, f"{ext} playback")
                    if ext == "m3u8":
                        # Terminal diffs can split text across cursor movements.
                        wait_for(lambda: b"SmokeKast" in transcript, "Kast station display name")
                        wait_for(lambda: b"TestArtist" in transcript and b"TrackAlpha" in transcript, "Kast now-playing metadata")
                        set_hls_title(5, "SecondTune")
                        wait_for(lambda: b"SecondTune" in transcript, "Kast track change")
                        print("PASS: Kast HLS station name, title/artist, and live metadata refresh")
                    print(f"PASS: {ext} playback through TUI and mpv")
            send("s")
            backup_path = library_path.with_suffix(".json.bak")
            backup_before_quit = backup_path.read_bytes()
            assert backup_before_quit != library_path.read_bytes(), "backup should contain the previous snapshot"
            send("q")
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                child, status = os.waitpid(pid, os.WNOHANG)
                if child:
                    exited = True
                    assert os.waitstatus_to_exitcode(status) == 0
                    break
                pump(0.1)
            assert exited, "TUI did not exit"
            assert backup_path.read_bytes() == backup_before_quit, "clean quit overwrote the previous snapshot"
            check = subprocess.run(check_cmd, capture_output=True, text=True, check=True, timeout=5)
            assert f"{6 if args.codecs else 2} favorites, {5 if args.codecs else 1} history entries" in check.stdout
            assert library()["volume"] == 75
            for player_pid in (root / "player-pids").read_text().splitlines():
                try:
                    os.kill(int(player_pid), 0)
                except ProcessLookupError:
                    continue
                raise AssertionError(f"Owned mpv child still running: {player_pid}")
            print("PASS: TUI input, custom stream playback, pause/go-live, history, removal/cancel, multi-entry PLS import, persistence, and child cleanup")
        finally:
            if not exited:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGTERM)
                with contextlib.suppress(ChildProcessError):
                    os.waitpid(pid, 0)
            os.close(fd)
            server.shutdown()


if __name__ == "__main__":
    main()
