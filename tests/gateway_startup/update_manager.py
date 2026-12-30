#!/usr/bin/env python3
"""Linux boundary fixture: only systemctl is mocked; clients and gateways are real."""

import base64, fcntl, json, math, os, pathlib, shlex, signal, socket, struct, subprocess, sys, time
import urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

P = pathlib.Path


def until(check, limit=20):
    until_at = time.monotonic() + limit
    while time.monotonic() < until_at:
        if value := check():
            return value
        time.sleep(0.03)
    raise AssertionError("timed out waiting for " + str(check))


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
        try:
            return json.loads(P(runtime).read_text())["pid"] == pid and (
                P(f"/proc/{pid}/stat").read_text().split(") ", 1)[1][0] != "Z"
            )
        except FileNotFoundError:
            return False

    if op in ("is-enabled", "is-active"):
        print("enabled" if op == "is-enabled" else ("active" if active() else "inactive"))
        return
    with (root / "operations").open("a") as out:
        out.write(op + "\n")
    if (root / ("pause-" + op)).exists():
        (root / ("entered-" + op)).touch()
        until(lambda: not (root / ("pause-" + op)).exists())
    if op == "stop" and active():
        pid, runtime = json.loads(job.read_text())
        job.unlink()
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


def run(cli, root):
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

    def command(path, *args, background=False):
        env = dict(
            PATH=str(root) + ":/usr/bin:/bin",
            HOME=str(home),
            USERPROFILE=str(home),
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
            [cli, "--no-tui", *args],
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
        return command(path, "service", "ensure", "--if-idle", "--json")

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

    def websocket(bind):
        host, port = bind.split(":")
        sock = socket.create_connection((host, int(port)), timeout=8)
        key = base64.b64encode(os.urandom(16)).decode()
        sock.sendall(
            f"GET /v1/responses HTTP/1.1\r\nHost: {bind}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode()
        )
        incoming = sock.makefile("rb")
        assert b" 101 " in incoming.readline()
        while incoming.readline().strip():
            pass
        return sock, incoming

    def new_ws_turn(sock, incoming):
        data = b'{"type":"response.create","model":"test-local","input":"hello"}'
        mask = os.urandom(4)
        sock.sendall(
            bytes([0x81, 0x80 | len(data)]) + mask + bytes(v ^ mask[i % 4] for i, v in enumerate(data))
        )
        assert incoming.read(1) == b"\x88"
        size = incoming.read(1)[0]
        assert struct.unpack(">H", incoming.read(size)[:2])[0] == 1013

    foreground = None
    try:
        output(command(b, "service", "autostart", "enable"))
        old_b = older(b)
        bind = old_b["bind"]
        foreground = command(a, "start", background=True)
        until(lambda: (a / "runtime.json").exists())
        old_a = older(a)
        operations = (root / "operations").read_text()
        output(handoff(a))
        assert runtime(a)["pid"] == old_a["pid"] and runtime(b)["pid"] == old_b["pid"]
        assert (root / "operations").read_text() == operations and req(bind)[0] == req(old_a["bind"])[
            0
        ] == 200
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

        # A 202 receipt ends the HTTP request, not the user's running benchmark.
        bench = "/v1/model-benchmarks"
        (root / "hold-upstream").touch()
        code, body, _ = req(
            bind,
            bench,
            {
                "timeout_seconds": 60,
                "target_output_tokens": 10,
                "providers": ["local"],
                "models": ["test-local"],
            },
        )
        assert code == 202 and json.loads(body)["snapshot"]["status"] == "running", (code, body)
        until(lambda: (root / "upstream-entered").exists())
        assert json.loads(req(bind, "/healthz")[1])["activity"]["active_requests"] >= 1
        output(handoff(b))
        assert runtime(b)["pid"] == old_b["pid"] and (root / "operations").read_text() == operations
        (root / "hold-upstream").unlink()

        def result():
            return json.loads(req(bind, bench)[1])["snapshot"]

        finished = until(lambda: (r if (r := result())["status"] != "running" else None))
        assert finished["status"] == "completed" and finished["results"][0]["status"] == "completed", (
            finished
        )

        # New HTTP and turns on an established WS are retryable while exclusive;
        # health requests never need the lease, no late work reaches the upstream.
        gate = b / ("config.json.admission-" + str(old_b["pid"]))
        ws, reader = websocket(bind)
        before = len(calls)
        with gate.open("r+b") as file:
            fcntl.flock(file, fcntl.LOCK_EX)
            assert req(bind, "/healthz")[0] == 200
            assert req(bind)[::2] == (503, "1")
            new_ws_turn(ws, reader)
            reader.close()
            ws.close()
        assert len(calls) == before

        # Kill only the fixture's new control process after it durably revoked
        # admission, and the old gateway before orderly metadata cleanup.
        # A surviving standby must never issue a global stop or lose the intent.
        older(b)
        (root / "fail-start").touch()
        upgrade = handoff(b)
        until(lambda: gate.read_bytes()[:1] == b"!")
        upgrade.kill()
        upgrade.communicate(timeout=10)
        try:
            assert req(bind)[::2] == (503, "1")
        except (OSError, urllib.error.URLError):
            pass  # The committed listener may already have gone away.
        assert len(calls) == before
        assert runtime(b)["update_nonce"] == old_b["update_nonce"]
        os.kill(old_b["pid"], signal.SIGKILL)
        until(lambda: (root / "start-refused").exists())
        assert "stop" not in (root / "operations").read_text().splitlines()[len(operations.splitlines()) :]
        assert status(b)["gateway"] == "stopped" and status(b)["gateway_update_pending"]
        (root / "fail-start").unlink()
        output(handoff(b))
        assert req(bind)[0] == 200 and runtime(b)["pid"] != old_b["pid"]
        restored = result()
        for after, before in zip(restored["results"], finished["results"], strict=True):
            # A cached f64 and its persisted JSON round-trip may differ by one ULP.
            actual, expected = after.pop("tps"), before.pop("tps")
            assert actual == expected or (
                actual is not None and expected is not None and abs(actual - expected) <= math.ulp(expected)
            ), (actual, expected)
        assert restored == finished, (restored, finished)
        assert not status(b)["gateway_update_pending"]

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
    finally:
        for which in ("hold-upstream", "fail-start", "pause-start"):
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
        run(sys.argv[1], P(sys.argv[2]))
