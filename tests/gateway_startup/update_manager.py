#!/usr/bin/env python3
"""Real Linux CLI/gateways with a fixture manager and controlled retirement timing."""

import fcntl, json, os, pathlib, shlex, signal, socket, subprocess, sys, time
import urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

P = pathlib.Path
RETIRING_PID = 999999937


def until(check, limit=20):
    until_at = time.monotonic() + limit
    while time.monotonic() < until_at:
        if value := check():
            return value
        time.sleep(0.03)
    raise AssertionError("timed out waiting for " + str(check))


def process_exited(pid):
    try:
        return P(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1][0] == "Z"
    except FileNotFoundError:
        return True  # A reaped child no longer has a procfs entry.


def systemctl(args):
    root = P(os.environ["HANDOFF_FIXTURE"])
    job = root / "job"
    op = args[0]
    assert (
        op == "daemon-reload"
        or args[1] == "codex-mixin-" + os.environ["CODEX_GATEWAY_SERVICE_ID"] + ".service"
    )

    def active():
        if not job.exists():
            return False
        pid, runtime = json.loads(job.read_text())
        if pid == RETIRING_PID and (root / "retiring").exists():
            return not (root / "booted-out").exists()
        try:
            return json.loads(P(runtime).read_text())["pid"] == pid and not process_exited(pid)
        except FileNotFoundError:
            return False

    if op == "show":
        print(json.loads(job.read_text())[0] if active() else 0)
        return
    if op in ("is-enabled", "is-active"):
        print("enabled" if op == "is-enabled" else ("active" if active() else "inactive"))
        return
    with (root / "operations").open("a") as out:
        out.write(op + "\n")
    pause = root / ("pause-" + op)
    if pause.exists() and pause.read_text() in ("", os.environ["CODEX_GATEWAY_CONFIG"]):
        (root / ("entered-" + op)).touch()
        until(lambda: not pause.exists())
    if op == "stop" and (root / "retiring").exists():
        # Model a native bootout that returns before the process exits.
        job.unlink()
        (root / "booted-out").touch()
        if (root / "retiring").read_text() == "publishing":
            P(os.environ["CODEX_GATEWAY_RUNTIME_FILE"]).unlink()
        replacement = root / "next-owner"
        if replacement.exists():
            replacement.replace(os.environ["CODEX_GATEWAY_RUNTIME_FILE"])
        return
    if op == "stop" and active():
        pid, runtime = json.loads(job.read_text())
        job.unlink()
        if (root / "force-stop").exists():
            os.kill(pid, signal.SIGKILL)
            until(lambda: process_exited(pid))
        else:
            os.kill(pid, signal.SIGTERM)
            until(lambda: not P(runtime).exists())
    if op == "start":
        if (root / "fail-start").exists():
            (root / "start-refused").touch()
            sys.exit(7)
        if active():
            return
        unit = (P(os.environ["XDG_CONFIG_HOME"]) / "systemd/user" / args[1]).read_text().splitlines()
        childenv = dict(os.environ)
        for line in unit:
            if line.startswith("Environment="):
                name, value = shlex.split(line[len("Environment=") :])[0].split("=", 1)
                childenv[name] = value
        profile = P(childenv["CODEX_GATEWAY_CONFIG"]).parent
        runtime = profile / "runtime.json"
        childenv.update(
            CODEX_GATEWAY_RUNTIME_FILE=str(runtime), CODEX_GATEWAY_DAEMON_FILE=str(profile / "daemon.json")
        )
        cmd = shlex.split(next(s[len("ExecStart=") :] for s in unit if s.startswith("ExecStart=")))
        child = subprocess.Popen(
            cmd,
            env=childenv,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        job.write_text(json.dumps([child.pid, str(runtime)]))


def run(cli, root, scenario="handoff"):
    home = root / "home"
    home.mkdir()
    shim = root / "systemctl"
    shim.symlink_to(P(__file__).resolve())
    calls = []

    class Mock(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            calls.append(self.rfile.read(int(self.headers["Content-Length"])))
            if (root / "hold-upstream").exists():
                (root / "upstream-entered").touch()
                until(lambda: not (root / "hold-upstream").exists())
            data = b'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","delta":"hello"}\n\nevent: response.completed\ndata: {"type":"response.completed","response":{"id":"fixture","status":"completed","model":"test","output":[],"usage":{"input_tokens":1,"output_tokens":1}}}\n\n'
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Mock)
    Thread(target=upstream.serve_forever, daemon=True).start()
    a, b = root / "a", root / "b"
    for path in (a, b):
        path.mkdir()
        (path / "home").mkdir()
        (path / "tmp").mkdir()
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            bind = "127.0.0.1:" + str(sock.getsockname()[1])
        (path / "config.json").write_text(
            json.dumps(
                {
                    "config_version": 4,
                    "gateway_bind": bind,
                    "providers": [
                        {
                            "id": "local",
                            "display_name": "Local",
                            "enabled": True,
                            "protocol": "open_ai_responses",
                            "base_url": f"http://127.0.0.1:{upstream.server_port}",
                            "api_path": "/v1/responses",
                            "auth": {"header": "authorization_bearer", "api_key": "fixture"},
                            "model_source": {"kind": "static"},
                            "selected_models": ["test"],
                            "cached_models": [{"id": "test"}],
                        }
                    ],
                }
            )
        )
    templates = {path: json.loads((path / "config.json").read_text()) for path in (a, b)}

    def saved_bind(path, bind):
        # Write a valid full fixture config, including when a previous start
        # has persisted an encrypted envelope.
        tmp = path / "saved.tmp"
        tmp.write_text(json.dumps(dict(templates[path], gateway_bind=bind)))
        tmp.replace(path / "config.json")

    service_id = os.environ["CODEX_GATEWAY_SERVICE_ID"]
    assert service_id.startswith("test-")

    def command(path, *args, background=False, internal=False):
        env = dict(
            PATH=str(root) + ":/usr/bin:/bin",
            HOME=str(path / "home"),
            USERPROFILE=str(path / "home"),
            TMPDIR=str(path / "tmp"),
            HANDOFF_FIXTURE=str(root),
            CODEX_HOME=str(home / "codex"),
            CODEX_MIXIN_HOME=str(path / "mixin"),
            XDG_CONFIG_HOME=str(home / "config"),
            DSH_HOME=str(home / "dsh"),
            GROK_HOME=str(home / "grok"),
            CODEX_GATEWAY_CONFIG=str(path / "config.json"),
            CODEX_GATEWAY_RUNTIME_FILE=str(path / "runtime.json"),
            CODEX_GATEWAY_DAEMON_FILE=str(path / "daemon.json"),
            CODEX_GATEWAY_SERVICE_ID=service_id,
            HTTP_PROXY="http://127.0.0.1:9",
            HTTPS_PROXY="http://127.0.0.1:9",
            NO_PROXY="127.0.0.1,localhost",
            LANG="C",
        )
        return subprocess.Popen(
            [cli, *args] if internal else [cli, "--no-tui", *args],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL if background else subprocess.PIPE,
            stderr=subprocess.DEVNULL if background else subprocess.PIPE,
        )

    def output(p, success=True):
        out, err = p.communicate(timeout=35)
        assert (p.returncode == 0) == success, (p.args, out, err)
        return out

    def status(path):
        return json.loads(output(command(path, "service", "status", "--json")))

    def handoff(path):
        return command(path, "service", "ensure", "--after-update", "--json")

    def stop(path):
        return command(path, "service", "stop", "--allow-codex-disconnect")

    def runtime(path):
        return json.loads((path / "runtime.json").read_text())

    def older(path):
        # A fresh config revision forces the live watcher past its initial publication.
        os.utime(path / "config.json")
        wanted = status(path)["config_revision"]
        until(lambda: runtime(path).get("config_fingerprint") == wanted)
        marker = runtime(path)
        marker["version"] = "0.0.0"
        tmp = path / "version.tmp"
        tmp.write_text(json.dumps(marker))
        tmp.replace(path / "runtime.json")
        return marker

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def req(bind, route="/v1/responses", payload=None):
        if route == "/v1/responses" and payload is None:
            payload = {"model": "test-local", "input": "hello", "stream": True}
        data = json.dumps(payload).encode() if payload is not None else None
        try:
            with opener.open(
                urllib.request.Request(
                    "http://" + bind + route, data=data, headers={"Content-Type": "application/json"}
                ),
                timeout=8,
            ) as res:
                return res.status, res.read(), None
        except urllib.error.HTTPError as e:
            return e.code, e.read(), e.headers.get("Retry-After")

    def check_managed_restart(old_a, old_b, bind):
        restart = ("--json-errors", "service", "restart", "--managed", "--json")

        def verify_new_listener(out, previous_pid):
            report = json.loads(out)
            pid, filename = json.loads((root / "job").read_text())
            running = runtime(b)
            assert report["gateway"] == "running" and report["bind"] == running["bind"] == bind
            assert P(filename) == b / "runtime.json" and pid == running["pid"] != previous_pid
            assert req(bind)[0] == 200

        before = (root / "operations").read_text().splitlines()
        verify_new_listener(output(command(b, *restart)), old_b["pid"])
        assert (root / "operations").read_text().splitlines()[len(before):] == ["stop", "start"]

        # Deterministically retire the old PID after the controller's liveness
        # probe but before its identity recheck. All other listeners are real.
        kill = root / "kill"
        kill.write_text(f"""#!/bin/sh
r=$HANDOFF_FIXTURE
if [ "$2" = "{RETIRING_PID}" ]; then
    if [ "$1" != -0 ]; then echo "$@" >> "$r/unexpected-signals"; exit 1; fi
    [ -e "$r/booted-out" ] || exit 0
    mode=$(cat "$r/retiring")
    if [ "$mode" = publishing ]; then touch "$r/first-probe"; exit 1; fi
    if [ ! -e "$r/first-probe" ]; then
        touch "$r/first-probe"
        if [ "$mode" != successor ]; then rm -f "$CODEX_GATEWAY_RUNTIME_FILE"; fi
        exit 0
    fi
    [ "$mode" = live ]; exit $?
fi
if [ "$1" != -0 ] && [ "$2" = "{old_a['pid']}" ]; then
    echo "$@" >> "$r/unexpected-signals"; exit 1
fi
exec /bin/kill "$@"
""")
        kill.chmod(0o700)
        record = b / "runtime.json"
        for mode in ("exit", "successor", "locked", "live", "publishing"):
            output(stop(b))
            record.write_text(json.dumps(dict(old_b, pid=RETIRING_PID)))
            (root / "job").write_text(json.dumps([RETIRING_PID, str(record)]))
            (root / "retiring").write_text(mode)
            if mode == "successor":
                # Simulate a distinct, still-serving owner publishing during bootout.
                (root / "next-owner").write_text(json.dumps(old_a))
            if mode != "exit":
                (root / "fail-start").touch()  # Fail fast if an unwanted start is dispatched.
            before = (root / "operations").read_text().splitlines()
            with (b / "runtime.json.lock").open("a") as lock:
                if mode in ("locked", "publishing"):
                    fcntl.flock(lock, fcntl.LOCK_EX)
                out = output(command(b, *restart), success=(mode == "exit"))
            after = (root / "operations").read_text().splitlines()[len(before):]
            assert not (root / "unexpected-signals").exists() and (root / "first-probe").exists()
            assert req(old_a["bind"])[0] == 200 and runtime(a)["pid"] == old_a["pid"]
            if mode == "exit":
                verify_new_listener(out, RETIRING_PID)
                assert after == ["stop", "start"]
            else:
                assert after == ["stop"], (mode, after)
                if mode == "successor":
                    assert runtime(b) == old_a
                    record.unlink()
            (root / "fail-start").unlink(missing_ok=True)
            for name in ("retiring", "first-probe", "booted-out"):
                (root / name).unlink()
        kill.unlink()

    foreground = None
    try:
        output(command(b, "service", "autostart", "enable"))
        old_b = older(b)
        bind = old_b["bind"]
        foreground = command(a, "start", background=True)
        until(lambda: (a / "runtime.json").exists())
        old_a = older(a)
        if scenario == "managed-restart":
            check_managed_restart(old_a, old_b, bind)
            return
        operations = (root / "operations").read_text()
        output(handoff(a))
        assert runtime(a)["pid"] == old_a["pid"] and runtime(b)["pid"] == old_b["pid"]
        assert (root / "operations").read_text() == operations and req(bind)[0] == req(old_a["bind"])[
            0
        ] == 200
        unit = next((home / "config/systemd/user").glob("*.service"))
        original = unit.read_text()
        # Simulate an externally edited on-disk definition while the actual
        # loaded manager still owns B. MainPID must disprove ownership of A.
        unit.write_text(original.replace(str(b), str(a)))
        output(handoff(a))
        assert runtime(a)["pid"] == old_a["pid"] and runtime(b)["pid"] == old_b["pid"]
        assert (root / "operations").read_text() == operations
        unit.write_text(original)
        # An edited address has not been applied to this running listener.
        # Never retire B to probe or start on the other real gateway A.
        saved_bind(b, old_a["bind"])
        old_b = older(b)
        deferred = json.loads(output(handoff(b)))
        assert deferred["gateway_bind_pending"] == old_a["bind"] and not deferred["gateway_update_pending"]
        assert runtime(b)["pid"] == old_b["pid"] and req(bind)[0] == req(old_a["bind"])[0] == 200
        assert json.loads((b / "config.json").read_text())["gateway_bind"] == old_a["bind"]
        saved_bind(b, bind)
        old_b = older(b)

        # The legacy service definition has no supervisor marker. Recognize
        # it by exact profile and MainPID, then install the current definition.
        unit = next((home / "config/systemd/user").glob("*.service"))
        unit.write_text(unit.read_text().replace('Environment="CODEX_MIXIN_SUPERVISED_GATEWAY=1"\n', ''))
        # Trigger normal stop/start even with an admitted HTTP request.
        (root / "hold-upstream").touch()
        result = []
        def blocked_request():
            try:
                result.append(req(bind)[1])
            except OSError:
                result.append(b"")
        thread = Thread(target=blocked_request)
        thread.start()
        until(lambda: (root / "upstream-entered").exists())
        assert json.loads(req(bind, "/healthz")[1])["activity"]["active_requests"] == 1
        upgraded = json.loads(output(handoff(b)))
        assert upgraded["gateway_version"] != "0.0.0" and runtime(b)["pid"] != old_b["pid"]
        (root / "hold-upstream").unlink()
        thread.join(10)
        assert len(result) == 1 and b"response.completed" not in result[0], result
        assert req(bind)[0] == req(old_a["bind"])[0] == 200
        assert runtime(a)["pid"] == old_a["pid"]
        changes = (root / "operations").read_text().splitlines()[len(operations.splitlines()):]
        assert changes.count("stop") == changes.count("start") == 1, changes
        operations = (root / "operations").read_text()
        output(handoff(b))
        assert (root / "operations").read_text() == operations

        # A manager may kill the old gateway leaving stale records. A transient
        # start failure is retried without a second stop or choosing a new endpoint.
        old_b = older(b)
        (root / "force-stop").touch()
        (root / "fail-start").touch()
        output(handoff(b), False)
        assert status(b)["gateway"] == "stopped" and status(b)["gateway_update_pending"]
        (root / "force-stop").unlink()
        (root / "fail-start").unlink()
        output(handoff(b))
        assert req(bind)[0] == 200 and runtime(b)["pid"] != old_b["pid"]
        assert not status(b)["gateway_update_pending"]
        assert (root / "operations").read_text().splitlines()[len(operations.splitlines()):].count("stop") == 1

        # A user stop cancels the failed handoff even if the manager recovers.
        older(b)
        (root / "fail-start").touch()
        output(handoff(b), False)
        output(stop(b))
        (root / "fail-start").unlink()
        output(handoff(b))
        assert status(b)["gateway"] == "stopped" and not status(b)["gateway_update_pending"]
        output(command(b, "service", "ensure", "--json"))
        older(b)
        (root / "pause-start").touch()
        upgrade = handoff(b)
        until(lambda: (root / "entered-start").exists())
        stopper = stop(b)
        time.sleep(0.1)
        assert stopper.poll() is None
        (root / "pause-start").unlink()
        output(upgrade)
        output(stopper)
        output(handoff(b))
        assert status(b)["gateway"] == "stopped" and foreground.poll() is None

        # Change the saved address after retirement and after manager start was
        # dispatched. The child must refuse B's new address without touching A.
        output(command(b, "service", "ensure", "--json"))
        older(b)
        (root / "entered-start").unlink(missing_ok=True)
        (root / "pause-start").touch()
        upgrade = handoff(b)
        until(lambda: (root / "entered-start").exists())
        saved_bind(b, old_a["bind"])
        s = status(b)
        assert (
            s["gateway"] == "stopped"
            and s["gateway_update_pending"]
            and s["gateway_bind_pending"] == old_a["bind"]
        ), s
        (root / "pause-start").unlink()
        output(upgrade, False)
        output(handoff(b), False)
        assert json.loads((b / "config.json").read_text())["gateway_bind"] == old_a["bind"]
        assert runtime(a)["pid"] == old_a["pid"] and req(old_a["bind"])[0] == 200
        assert not (b / "runtime.json").exists()

        # The owner chooses an available new address, then explicitly restarts.
        for port in range(8000, 9001):
            with socket.socket() as sock:
                try:
                    sock.bind(("127.0.0.1", port))
                except OSError:
                    continue
            address = "127.0.0.1:" + str(port)
            if address not in (bind, old_a["bind"]):
                break
        else:
            raise AssertionError("no free test address")
        saved_bind(b, address)
        output(command(b, "service", "restart", "--managed", "--json"))
        restored = status(b)
        assert (
            restored["bind"] == address
            and not restored["gateway_update_pending"]
            and not restored["gateway_bind_pending"]
        ), restored
        assert req(address)[0] == req(old_a["bind"])[0] == 200
        assert runtime(a)["pid"] == old_a["pid"]

        # B's stop request has been dispatched using the shared native job
        # name, but the manager has not handled it. A's explicit autostart
        # migration must not reassign that name until B's transaction ends.
        older(b)
        (root / "pause-stop").write_text(str(b / "config.json"))
        upgrade = handoff(b)
        until(lambda: (root / "entered-stop").exists())
        operations_before = (root / "operations").read_text()
        switching = command(a, "service", "autostart", "enable")
        time.sleep(3)
        raced = (root / "operations").read_text() != operations_before
        (root / "pause-stop").unlink()
        upgrade_out, upgrade_err = upgrade.communicate(timeout=35)
        switch_out, switch_err = switching.communicate(timeout=35)
        assert not raced, (upgrade_out, upgrade_err, switch_out, switch_err)
        assert switching.returncode == 0, switch_err
        changes = (root / "operations").read_text().splitlines()[len(operations_before.splitlines()):]
        assert changes[0] == "start" and "stop" in changes[1:], changes
        # A is now the deliberate new owner. B's delayed update cannot
        # subsequently stop A, including a retried update on B's stopped profile.
        new_a = runtime(a)
        assert req(new_a["bind"])[0] == 200 and status(b)["gateway"] == "stopped"
        before = (root / "operations").read_text()
        output(handoff(b))
        assert runtime(a)["pid"] == new_a["pid"] and req(new_a["bind"])[0] == 200
        assert (root / "operations").read_text() == before
        # The helper must not mutate on invocation alone: without a go byte
        # from its transaction-owning parent, EOF cancels it.
        unit_name = "codex-mixin-" + service_id + ".service"
        before = (root / "operations").read_text()
        assert output(command(a, "--internal-startup-operation", "systemctl", "--user", "stop", unit_name, internal=True)) == b"R"
        output(command(a, "--internal-startup-operation", "systemctl", "--user", "stop", "unrelated.service", internal=True), False)
        assert (root / "operations").read_text() == before and req(new_a["bind"])[0] == 200

        # Fault injection: the updating CLI vanishes after its authorized
        # native stop was dispatched but before the manager processes it.
        # The independent operation helper must keep B's mutation waiting.
        older(a)
        (root / "entered-stop").unlink()
        (root / "pause-stop").write_text(str(a / "config.json"))
        upgrade = handoff(a)
        until(lambda: (root / "entered-stop").exists())
        operations_before = (root / "operations").read_text()
        upgrade.kill()
        upgrade.communicate(timeout=10)
        switching = command(b, "service", "autostart", "enable")
        time.sleep(3)
        raced = (root / "operations").read_text() != operations_before
        (root / "pause-stop").unlink()
        switch_out, switch_err = switching.communicate(timeout=35)
        assert not raced, (switch_out, switch_err)
        assert switching.returncode == 0, switch_err
        new_b = runtime(b)
        assert req(new_b["bind"])[0] == 200 and status(a)["gateway"] == "stopped"
        # The receipt is recoverable, but its old manager has deliberately
        # moved to B, so A must never issue another manager start or stop.
        before = (root / "operations").read_text()
        output(handoff(a), False)
        assert (root / "operations").read_text() == before and runtime(b)["pid"] == new_b["pid"]
        assert req(new_b["bind"])[0] == 200
        output(stop(b))
    finally:
        for which in ("hold-upstream", "fail-start", "pause-start", "pause-stop", "force-stop"):
            (root / which).unlink(missing_ok=True)
        if foreground and foreground.poll() is None:
            foreground.terminate()
            foreground.wait(10)
        if (root / "job").exists():
            output(stop(b))
        upstream.shutdown()


if __name__ == "__main__":
    if sys.argv[1] == "--user":
        systemctl(sys.argv[2:])
    else:
        run(sys.argv[1], P(sys.argv[2]), *sys.argv[3:])
