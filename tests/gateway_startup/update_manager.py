#!/usr/bin/env python3
"""Linux boundary fixture: only systemctl is mocked; clients and gateways are real."""

import base64, json, os, pathlib, shlex, signal, socket, struct, subprocess, sys, time
import urllib.error, urllib.request, uuid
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
    if op in ("is-enabled", "is-active"):
        print("enabled" if op == "is-enabled" else ("active" if job.exists() else "inactive"))
        return
    with (root / "operations").open("a") as out:
        out.write(op + "\n")
    if (root / ("pause-" + op)).exists():
        (root / ("entered-" + op)).touch()
        until(lambda: not (root / ("pause-" + op)).exists())
    if op == "stop" and job.exists():
        pid, runtime = json.loads(job.read_text())
        job.unlink()
        os.kill(pid, signal.SIGTERM)
        until(lambda: not P(runtime).exists())
    if op == "start":
        if (failure := root / "fail-next-start").exists():
            failure.unlink()
            sys.exit(7)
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
            data = b'event: response.completed\ndata: {"type":"response.completed","response":{"id":"fixture","status":"completed","model":"test","output":[],"usage":{"input_tokens":1,"output_tokens":1}}}\n\n'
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
        (path / "config.json").write_text(
            json.dumps(
                {
                    "config_version": 4,
                    "gateway_bind": "127.0.0.1:0",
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

    def req(bind, route="/v1/responses"):
        data = (
            json.dumps({"model": "test-local", "input": "hello", "stream": True}).encode()
            if route != "/healthz"
            else None
        )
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
        foreground = command(a, "start", "--bind", "127.0.0.1:0", background=True)
        until(lambda: (a / "runtime.json").exists())
        old_a = older(a)
        operations = (root / "operations").read_text()
        output(handoff(a))
        assert runtime(a)["pid"] == old_a["pid"] and runtime(b)["pid"] == old_b["pid"]
        assert (root / "operations").read_text() == operations and req(bind)[0] == req(old_a["bind"])[
            0
        ] == 200
        ws, reader = websocket(bind)
        before = len(calls)
        (root / "pause-stop").touch()
        upgrade = handoff(b)
        until(lambda: (root / "entered-stop").exists())
        assert req(bind, "/healthz")[0] == 200
        code, _, retry = req(bind)
        assert (code, retry) == (503, "1")
        new_ws_turn(ws, reader)
        reader.close()
        ws.close()
        assert len(calls) == before
        (root / "pause-stop").unlink()
        output(upgrade)
        assert runtime(b)["pid"] != old_b["pid"] and req(bind)[0] == 200
        older(b)
        (root / "fail-next-start").touch()
        output(handoff(b), False)
        assert status(b)["gateway"] == "stopped" and status(b)["gateway_update_pending"]
        output(handoff(b))
        assert req(bind)[0] == 200 and not status(b)["gateway_update_pending"]
        older(b)
        (root / "fail-next-start").touch()
        output(handoff(b), False)
        output(stop(b))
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
    finally:
        for which in ("pause-stop", "pause-start"):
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
