# /// script
# requires-python = ">=3.10"
# ///
"""Runs the station's install and rollback scripts in a directory, with stubs for mount and the
init scripts. Nothing outside the directory is touched."""
import json
import os
import subprocess
import tempfile
from pathlib import Path

INIT = Path(__file__).resolve().parent.parent / "deploy" / "init"
OURS = ["S96librestation", "S41ls-bled"]


class Station:
    def __init__(self, root):
        self.root, self.log = Path(root), Path(root) / "calls"
        self.etc, self.base = self.root / "etc/init.d", self.root / "data/librestation"
        for f in OURS:
            self.stub(self.base / "init" / f, f)
        self.stub(self.etc / "S97quasar", "S97quasar", '[ "$1" != start ] || [ -z "$NO_QUASAR" ]')
        self.stub(self.etc / "S99zdropbear", "S99zdropbear")
        self.stub(self.root / "system/vendor/quasar/q", "q")
        self.stub(self.base / "bin/lsctl", "lsctl", '[ -z "$NO_MAIND" ]')
        (self.root / "data/quasar").mkdir()
        (self.root / "data/quasar/activate_adb_quasmodrom").touch()
        (self.root / "proc/net").mkdir(parents=True)
        (self.root / "proc/net/tcp").write_text(" 0: 00000000:15B3 00000000:0000 0A\n")
        # A failure of a file command on one path: FAIL="mv off.S97quasar".
        for cmd in "cp", "mv", "rm", "chmod", "awk":
            self.stub(self.root / "bin" / cmd, None, f'''
                case "$FAIL" in "{cmd} "*) case "$*" in *"${{FAIL#* }}"*) exit 1;; esac;; esac
                PATH=/usr/bin:/bin exec {cmd} "$@"''')
        self.stub(self.root / "bin/mount", "mount", 'case "$*" in "$NO_MOUNT") exit 1;; esac')
        self.stub(self.root / "bin/sleep", None)
        self.stub(self.root / "bin/sync", None)

    def stub(self, path, name, body=":"):
        path.parent.mkdir(parents=True, exist_ok=True)
        call = f'echo "{name} $*" >> "{self.log}"\n' if name else ""
        path.write_text(f"#!/bin/sh\n{call}{body}\n")
        path.chmod(0o755)

    def run(self, script, **env):
        text = (INIT / script).read_text()
        for d in "/etc/init.d", "/data/", "/system/", "/proc/":
            text = text.replace(d, f"{self.root}{d}")
        self.log.write_text("")
        path = f"{self.root}/bin:/usr/bin:/bin:/sbin"
        r = subprocess.run(["sh", "-c", text], env={"PATH": path, **env}, capture_output=True, text=True, timeout=30)
        return r.returncode, r.stdout + r.stderr, self.log.read_text().splitlines()

    def boot(self):
        return {p.name for p in self.etc.iterdir()} - {"S99zdropbear"}


def station(check):
    with tempfile.TemporaryDirectory() as root:
        check(Station(root))
    print("ok", check.__name__)


STOCK, SWITCHED = {"S97quasar"}, {*OURS, "off.S97quasar"}


def switch_and_back(s):
    code, out, calls = s.run("enable.sh")
    assert code == 0 and "running: librestation" in out and s.boot() == SWITCHED, out
    assert calls[-4:] == ["q stop", "S41ls-bled start", "S96librestation start", "lsctl maind volume.get"], calls
    code, out, calls = s.run("enable.sh")
    assert code == 0 and "no change" in out and not calls, out
    code, out, calls = s.run("rollback.sh")
    assert code == 0 and "running: stock Quasar" in out and s.boot() == STOCK, out
    assert calls[-1] == "S97quasar start", calls


def failed_switch_keeps_stock(s):
    for fail in "cp S41ls-bled", "chmod S96", "mv S41ls-bled", "mv off.S97quasar":
        code, out, calls = s.run("enable.sh", FAIL=fail)
        assert code == 1 and s.boot() == STOCK, (fail, out, s.boot())
        assert calls[-1] == "mount -o remount,ro /", (fail, calls)
    code, out, _ = s.run("enable.sh", NO_MOUNT="-o remount,rw /")
    assert code == 1 and s.boot() == STOCK, out


def failed_update_keeps_ours(s):
    assert s.run("enable.sh")[0] == 0
    (s.base / "init/S41ls-bled").write_text("#!/bin/sh\n# newer\n")
    old = (s.etc / "S41ls-bled").read_text()
    for fail in "cp S41ls-bled", "mv S41ls-bled":
        code, out, _ = s.run("enable.sh", FAIL=fail)
        assert code == 1 and s.boot() == SWITCHED, out
        assert (s.etc / "S41ls-bled").read_text() == old
    assert s.run("enable.sh")[0] == 0
    assert (s.etc / "S41ls-bled").read_text() != old


def silent_daemon_is_no_success(s):
    code, out, _ = s.run("enable.sh", NO_MAIND="1")
    assert code == 1 and "running: librestation" not in out, out


def failed_rollback_keeps_ours(s):
    assert s.run("enable.sh")[0] == 0
    for env in {"FAIL": "mv off.S97quasar"}, {"NO_MOUNT": "-o remount,rw /"}:
        code, out, calls = s.run("rollback.sh", **env)
        assert code == 1 and s.boot() == SWITCHED, out
        assert not any("stop" in c for c in calls), calls
    code, out, _ = s.run("rollback.sh", NO_QUASAR="1")
    assert code == 1 and "running" not in out and s.boot() == STOCK, out
    (s.etc / "S97quasar").unlink()
    code, out, calls = s.run("rollback.sh")
    assert code == 1 and not calls, out


def proxy(s):
    config, tidal = s.base / "etc/llmd.json", s.root / "data/local/opt/tidal-connect/etc/tidal.conf"
    config.parent.mkdir(), tidal.parent.mkdir(parents=True)
    url = 'user:a\\b&c@192.0.2.1:1080'
    tidal.write_text(f"SOCKS5_PROXY='{url}'\n")
    for old in "{}", "{\n}\n", '{"a": 1}', '{\n  "a": {},\n  "b": "}"\n}\n', '\n{\n\n  "a": 1}':
        config.write_text(old)
        code, out, _ = s.run("llmd-proxy.sh")
        assert code == 0, out
        assert json.loads(config.read_text()) == {**json.loads(old), "proxy": url}, config.read_text()
        assert config.stat().st_mode & 0o777 == 0o600
    for old, fail in ("", ""), ("{}", "awk ENVIRON"), ("{}", "chmod 600"), ("{}", "mv llmd.json"):
        config.write_text(old)
        code, out, _ = s.run("llmd-proxy.sh", FAIL=fail)
        assert code == 1 and "taken" not in out and config.read_text() == old, (fail, out)
        assert os.listdir(config.parent) == ["llmd.json"]


for check in (switch_and_back, failed_switch_keeps_stock, failed_update_keeps_ours,
              silent_daemon_is_no_success, failed_rollback_keeps_ours, proxy):
    station(check)
