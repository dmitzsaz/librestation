# /// script
# requires-python = ">=3.10"
# dependencies = ["websockets>=15,<18"]
# ///
"""Cross-process checks after cargo build --workspace. All peers stay on this machine."""
import base64
import json
import os
import socket
import ssl
import subprocess
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from websockets.sync.client import connect

BIN = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug"


def address():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{s.getsockname()[1]}"


def send(stream, **message):
    stream.write(json.dumps(message).encode() + b"\n")


def request(stream):
    while "id" not in (msg := json.loads(stream.readline())):
        pass  # Skip notifications such as ring.set_state.
    return msg


def check_voice(stack, root, start, ipc):
    # Reply to the subscription, then hold the first maind read open.
    listener = stack.enter_context(socket.socket(socket.AF_UNIX))
    listener.bind(str(root / "maind.sock"))
    listener.settimeout(5)
    listener.listen()
    start("llmd", {"session": "loopback", "earcon": "", "dual_vqe": True,
                   "wake_word": {"models": ["deploy/wakeword/default/moysha.json"]}})

    def accept_main():
        peer = stack.enter_context(listener.accept()[0])
        peer.settimeout(3)
        main = stack.enter_context(peer.makefile("rwb", buffering=0))
        subscription = request(main)
        assert subscription["method"] == "subscribe"
        send(main, id=subscription["id"], result=None)
        return main

    main = accept_main()
    request(main)
    voice = ipc("llmd")

    def assistant(method):
        send(voice, id=1, method="assistant." + method)
        reply = json.loads(voice.readline())
        assert "result" in reply, reply
        return reply["result"]

    started = time.monotonic()
    assistant("activate")
    assert assistant("status")["state"] != "idle"
    assistant("cancel")
    assert assistant("status")["state"] == "idle"
    assert time.monotonic() - started < 1, "voice control waited for a maind timeout"

    # The timed-out link must reconnect. An event supersedes an in-flight snapshot.
    main = accept_main()
    reads = {"mic.get", "volume.get", "timer.list", "alarm.list", "geo.get", "dnd.get"}
    while reads:
        req = request(main)
        reads.remove(req["method"])
        if req["method"] == "mic.get":
            send(main, event="mic.muted", data={"muted": True})
            send(main, event="timer.dismissed", data={})
        send(main, id=req["id"], result={"muted": False} if req["method"] == "mic.get" else {})
    # The extra read only starts after the initial snapshot has been applied.
    retry = request(main)
    assert retry["method"] == "timer.list"
    send(main, id=retry["id"], result={})
    assistant("activate")
    assert assistant("status")["state"] == "idle", "old snapshot undid mute"
    listener.close()


def check_home_assistant(http, api, ha):
    with connect(f"ws://{http}/api/v1/events", proxy=None, open_timeout=3) as events:
        snapshot = json.loads(events.recv(timeout=3))["state"]
        assert snapshot["home_assistant"] == {"connected": False}

        def changed(connected):
            while True:
                patch = json.loads(events.recv(timeout=3))
                if patch.get("key") == "home_assistant":
                    assert patch["value"] == {"connected": connected}, patch
                    assert api("state")["home_assistant"] == patch["value"]
                    return

        tls = ssl.create_default_context(cadata=base64.b64decode(ha["cert"]))
        with connect(f"wss://{ha['listen']}", ssl=tls, server_hostname="librestation.local",
                     proxy=None, open_timeout=3) as client:
            client.send(json.dumps({"type": "auth", "token": ha["token"]}))
            changed(True)
        changed(False)


def check_cover(root, api, ipc):
    # A player hands over a file. The link to it comes from mediad.
    picture = b"\x89PNG\r\n\x1a\ncover"
    covers = root / "covers" / "picture"
    covers.mkdir(parents=True)
    (covers / "1").write_bytes(picture)
    player = ipc("mediad")

    def call(method, **params):
        send(player, id=1, method=method, params={"player": "picture", **params})
        assert "result" in (reply := request(player)), reply

    def cover():
        shown, = (p for p in api("state")["media"]["players"] if p["id"] == "picture")
        return shown["metadata"].get("art_url"), shown.get("item")

    call("player.register", caps=[], transient=True)
    call("player.update", state="playing", item={"title": "Song"},
         metadata={"title": "Song", "art_url": f"file://{covers}/1"})
    deadline = time.monotonic() + 3
    while not (url := cover()[0]):
        assert time.monotonic() < deadline, "no cover link"
        time.sleep(0.02)
    assert url.startswith("http://") and cover()[1] == {"title": "Song", "image": url}
    with urlopen(url, timeout=3) as response:
        assert response.headers["Content-Type"] == "image/png" and response.read() == picture
    (root / "secret.png").write_bytes(picture)
    call("player.update", metadata={"title": "Other", "art_url": f"file://{root}/secret.png"})
    try:
        urlopen(url, timeout=3)
    except HTTPError as e:
        assert e.code == 404
    else:
        raise AssertionError("an old cover is still served")
    status = ipc("mediad")
    send(status, id=1, method="media.status")
    players = request(status)["result"]["players"]
    assert [p["metadata"] for p in players if p["id"] == "picture"] == [{"title": "Other"}]
    call("player.unregister")


def check_music(api, ipc):
    # A transport-only player needs no catalog or streaming account.
    commands = {"seek": {"position_ms": 1200}, "restart": {},
                "shuffle": {"on": True}, "repeat": {"mode": "one"}}
    player = ipc("mediad")
    send(player, id=1, method="player.register", params={"player": "test", "caps": list(commands)})
    # Registration can send the current volume before the RPC reply.
    assert "result" in request(player)
    for cmd, params in commands.items():
        api("music/" + cmd, {"player": "test", **params})
        event = json.loads(player.readline())
        assert event["event"] == "player.command", event
        assert event["data"] == {"cmd": cmd, "player": "test", **params}, event

    # A service can use a different name from its player and only offer its own refs.
    catalog = {"name": "library", "kinds": ["track"], "features": ["list", "queue", "enqueue"],
               "library": {"mixes": "library:lists:1", "wrong": "different:bad"}}
    send(player, id=2, method="player.register", params={"player": "test", "caps": [], "provider": catalog})
    assert "result" in request(player)
    provider, = api("music/providers", {})["providers"]
    assert provider["name"] == "library" and provider["player"] == "test"
    assert provider["library"] == {"mixes": "library:lists:1"}

    # The default and the active provider both have queues. Only the active one gets these calls.
    other = ipc("mediad")
    send(other, id=1, method="player.register", params={
        "player": "default", "caps": [], "provider": {"name": "default", "features": ["queue", "enqueue"]}
    })
    assert "result" in request(other)
    send(player, id=3, method="player.update", params={"player": "test", "state": "playing"})
    assert "result" in json.loads(player.readline())
    controller = ipc("mediad")
    for method, params in [("queue", {}), ("enqueue", {"query": "Song", "at": "next"})]:
        send(controller, id=1, method="music." + method, params=params)
        event = json.loads(player.readline())
        assert event["event"] == "provider.request" and event["data"]["method"] == method, event
        send(player, method="provider.reply", params={"rid": event["data"]["rid"], "result": {}})
        assert "result" in json.loads(controller.readline())


def check_location(http, api, config, cache):
    zones = api("timezones")
    assert "Europe/Lisbon" in zones and "Europe/Moscow" in zones and "UTC" in zones
    before = config.read_bytes()
    for bad in ({"city": "Москва", "timezone": "Nowhere/City"}, {"city": "a\nb"},
                {"city": "Berlin 123"}, {"city": "A" * 65}, {"timezone": "UTC+9"}):
        try:
            api("settings", bad, "PATCH")
        except HTTPError as e:
            assert e.code == 400
        else:
            raise AssertionError(f"accepted invalid location {bad}")
    assert config.read_bytes() == before

    with connect(f"ws://{http}/api/v1/events", proxy=None, open_timeout=3) as events:
        initial = json.loads(events.recv(timeout=3))["state"]["geo"]
        assert initial["geo"]["city"] == "Berlin"

        def change(**fields):
            settings = api("settings", fields, "PATCH")["settings"]
            deadline = time.monotonic() + 3
            while True:
                event = json.loads(events.recv(timeout=deadline - time.monotonic()))
                if event["key"] == "geo":
                    return settings, event["value"]

        settings, geo = change(city="  Лиссабон ", timezone="Europe/Lisbon")
        assert geo["city_override"] == settings["city"] == "Лиссабон"
        assert geo["home_timezone"] == settings["timezone"] == "Europe/Lisbon"
        assert geo["tz_source"] == "config" and geo["geo"] == initial["geo"]
        saved = json.loads(config.read_text())
        assert saved["geo"]["city"] == "Лиссабон" and saved["display"]["tz"] == "Europe/Lisbon"
        settings, geo = change(timezone="")
        assert settings["timezone"] == "" and geo["home_timezone"] == "Europe/Berlin"
        assert geo["city_override"] == "Лиссабон"
        settings, geo = change(city="")
        assert settings["city"] == "" and geo == initial
        assert json.loads(cache.read_text()) == initial["geo"]


def check(stack, root):
    env = {"HOME": str(root), "LS_RUN_DIR": str(root), "PATH": os.environ["PATH"]}

    def start(name, config):
        path = root / (name + ".json")
        path.write_text(json.dumps(config))
        proc = stack.enter_context(subprocess.Popen([BIN / name, "--config", path], env=env))
        stack.callback(proc.kill)

    def ipc(service):
        s = stack.enter_context(socket.socket(socket.AF_UNIX))
        s.settimeout(3)
        s.connect(str(root / (service + ".sock")))
        return stack.enter_context(s.makefile("rwb", buffering=0))

    check_voice(stack, root, start, ipc)
    # A preference saved on Orion survives a boot without the firmware.
    cache = root / "geo.json"
    cache.write_text(json.dumps({"provider": "test", "city": "Berlin", "timezone": "Europe/Berlin",
                                 "region": None, "country": "DE", "lat": 52.5, "lon": 13.4, "updated": 1}))
    start("ls-maind", {"voice": {"enabled": True, "wake_word": "alisa"}, "geo": {"cache_file": str(cache)}})
    # Start with a disconnected HA client to exercise a change after the HTTP snapshot.
    ha_path = root / "hassd.json"
    subprocess.run([BIN / "hassd", "pair", "--config", ha_path], env=env,
                   stdout=subprocess.DEVNULL, check=True)
    ha = json.loads(ha_path.read_text())
    ha["listen"] = address()
    start("hassd", ha)
    start("mediad", {"music": {"default_provider": "default"}})
    http = address()
    start("ls-httpd", {"listen": http, "mdns": False})

    def api(path, body=None, method=None):
        data = None if body is None else json.dumps(body).encode()
        request = Request(f"http://{http}/api/v1/{path}", data, {"Content-Type": "application/json"}, method=method)
        with urlopen(request, timeout=3) as response:
            return json.load(response)

    deadline = time.monotonic() + 5
    while True:
        try:
            state = api("state")
            if all(state[k] is not None for k in ("media", "home_assistant", "mic", "assistant")):
                break
        except URLError:
            pass
        assert time.monotonic() < deadline, "HTTP services did not start"
        time.sleep(0.02)

    config = root / "ls-maind.json"
    settings = api("settings")
    assert settings["wake_word"] == "custom"
    assert [w["id"] for w in settings["wake_word_options"]] == ["custom"]
    for invalid in ("alisa", {"custom": None}):
        try:
            api("settings", {"wake_word": invalid}, "PATCH")
        except HTTPError as e:
            assert e.code == 400
        else:
            raise AssertionError(f"accepted invalid wake word {invalid}")
    assert json.loads(config.read_text())["voice"]["wake_word"] == "alisa"
    api("settings", {"wake_word": "custom"}, "PATCH")
    assert json.loads(config.read_text())["voice"]["wake_word"] == "custom"

    check_location(http, api, config, cache)
    check_home_assistant(http, api, ha)
    check_music(api, ipc)
    check_cover(root, api, ipc)


if __name__ == "__main__":
    with ExitStack() as stack:
        check(stack, Path(stack.enter_context(tempfile.TemporaryDirectory(dir="/tmp"))))
