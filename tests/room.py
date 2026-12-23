# /// script
# requires-python = ">=3.10"
# dependencies = ["websockets>=15,<18"]
# ///
"""Exercise synthetic capture, adaptation, the HTTP switch and events. No hardware."""

import json
import math
import os
import socket
import struct
import subprocess
import tempfile
import time
import wave
from contextlib import ExitStack
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from station import BIN, address, request, send
from websockets.sync.client import connect


def fixture(path):
    # Raise one spectral line by 6 dB only on the microphone channels.
    with wave.open(str(path), "wb") as w:
        w.setparams((13, 2, 96000, 0, "NONE", ""))
        for i in range(12288):
            t = math.tau * i / 12288
            peak = 2000 * math.sin(37 * t)
            x = 2000 * (math.sin(34 * t) + math.sin(40 * t)) + peak
            w.writeframesraw(
                struct.pack(
                    "<13h",
                    *([round(x + peak)] * 6 + [0] * 3 + [round(x)] * 2 + [0] * 2),
                )
            )


def check(stack, root):
    fixture(root / "in.wav")
    http = address()
    env = {"HOME": str(root), "LS_RUN_DIR": str(root), "PATH": os.environ["PATH"]}

    def start(name, config):
        path = root / (name + ".json")
        path.write_text(json.dumps(config))
        proc = stack.enter_context(
            subprocess.Popen([BIN / name, "--config", path], env=env)
        )
        stack.callback(proc.kill)
        return proc

    def api(path="room-correction", enabled=None):
        data = None if enabled is None else json.dumps({"enabled": enabled}).encode()
        r = Request(
            f"http://{http}/api/v1/{path}",
            data,
            {"Content-Type": "application/json"},
            method="GET" if data is None else "PUT",
        )
        with urlopen(r, timeout=3) as response:
            return json.load(response)

    config = {
        "mode": "device",
        "outputs": {"audio": True},
        "music_output": {
            "model": "orion",
            "pcm": "unconfigured-test-sink",
            "profile_dir": str(root),
            "state_file": str(root / "switch"),
        },
    }
    # A broken local profile must leave the PCM socket and drain handshake
    # working. An empty stream never opens a hardware device.
    profile = root / "orion.json"
    profile.write_text("{}")
    broken = start("mediad", config)
    pcm = root / "music-pcm.sock"
    end = time.monotonic() + 5
    while not pcm.exists():
        assert time.monotonic() < end and broken.poll() is None
        time.sleep(0.02)
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(3)
        s.connect(str(pcm))
        s.sendall(struct.pack("<4sIII", b"LSP1", 48000, 16, 0))
        with s.makefile("rb") as replies:
            assert replies.read(8) == bytes(8)
    broken.kill()
    broken.wait()
    profile.unlink()
    (root / "switch").write_bytes(b"invalid")
    start(
        "ls-maind",
        {
            "voice": {
                "enabled": True,
                "room_analysis": True,
                "source": f"file:{root}/in.wav",
            }
        },
    )
    start("mediad", config)
    start("ls-httpd", {"listen": http, "mdns": False})
    end = time.monotonic() + 8
    while True:
        try:
            state = api("state")
            if (state.get("room_correction") or {}).get(
                "analyzer_available"
            ) and state.get("volume"):
                break
        except URLError:
            pass
        assert time.monotonic() < end, "analyzer not connected"
        time.sleep(0.1)
    assert not api()["enabled"]
    try:
        api(enabled="yes")
    except HTTPError as e:
        assert e.code == 422, e
        e.close()
    else:
        raise AssertionError("accepted a non-boolean switch")
    assert state["volume"]["level"] > 0 and not state["volume"]["muted"], state[
        "volume"
    ]

    def peer(service):
        s = stack.enter_context(socket.socket(socket.AF_UNIX))
        s.settimeout(4)
        s.connect(str(root / (service + ".sock")))
        stream = stack.enter_context(s.makefile("rwb", buffering=0))

        def call(method, **params):
            send(stream, id=1, method=method, params=params)
            reply = request(stream)
            assert "result" in reply, reply
            return reply["result"]

        return call

    player = peer("mediad")
    caps = ["pause", "play"]
    player("player.register", player="tidal", caps=caps)
    player("player.register", player="demo", caps=caps, shared_output=True)
    for name in ("tidal", "demo"):
        player("player.update", player=name, state="playing")
    token = player("focus.acquire", app="test", mode="duck")["token"]
    players = player("media.status")["players"]
    assert [p["id"] for p in players if p["paused_by_focus"]] == ["tidal"], players
    player("focus.release", token=token)
    player("player.unregister", player="tidal")
    token = player("focus.acquire", app="test", mode="pause")["token"]
    assert player("media.status")["players"][0]["paused_by_focus"]
    player("focus.release", token=token)
    main = peer("maind")
    with connect(f"ws://{http}/api/v1/events", proxy=None, open_timeout=3) as ws:
        assert not json.loads(ws.recv(timeout=3))["state"]["room_correction"]["enabled"]
        assert api(enabled=True)["enabled"]
        deadline = time.monotonic() + 35
        while True:
            remaining = deadline - time.monotonic()
            assert remaining > 0, "missing correction event"
            event = json.loads(ws.recv(timeout=remaining))
            if event.get("key") == "room_correction" and (event["value"] or {}).get(
                "updates"
            ):
                break
        room = api()
        assert room == event["value"] and room["updates"] == 1, room
        assert [x for x in room["bands"] if x["gain_db"]] == [
            {"hz": 289.0625, "gain_db": -0.5}
        ], room
        # A window collected before a master volume change cannot be
        # combined with the first window at the new level.
        main("volume.set", level=25)
        time.sleep(13)
        assert api()["updates"] == 1
        main("sim.mic", muted=True)
        time.sleep(13)
        assert api()["updates"] == 1
        assert not api(enabled=False)["enabled"]
        assert (root / "switch").read_bytes() == b"0"
        print("289 Hz cut, volume change, mic mute, events and bypass passed")


if __name__ == "__main__":
    with ExitStack() as stack:
        check(stack, Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp"))))
