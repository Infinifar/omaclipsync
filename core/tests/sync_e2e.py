#!/usr/bin/env python3
"""Isolated real-Wayland RustClipSync integration test; never uses the user's clipboard.

Run with XDG_RUNTIME_DIR and WAYLAND_DISPLAY pointing to a disposable compositor:
    RCS_TEST_DISPOSABLE_WAYLAND=1 python3 core/tests/sync_e2e.py /path/to/syncclipd /path/to/rustclipsync-server
"""
import base64
import contextlib
import http.client
import json
import os
from pathlib import Path
import queue
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PASSWORD = "integration-password-only"
DB_KEY = "2a" * 32


def available_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def until(check, message, timeout=30):
    end = time.monotonic() + timeout
    last_error = None
    while time.monotonic() < end:
        try:
            value = check()
            if value:
                return value
        except (OSError, ValueError, urllib.error.URLError, subprocess.TimeoutExpired) as error:
            last_error = type(error).__name__
        time.sleep(0.1)
    raise AssertionError(f"{message} (last error: {last_error})")


def run():
    if (len(sys.argv) != 3 or os.environ.get("RCS_TEST_DISPOSABLE_WAYLAND") != "1"
            or not os.environ.get("WAYLAND_DISPLAY") or not os.environ.get("XDG_RUNTIME_DIR")):
        raise SystemExit(__doc__)
    daemon_binary, server_binary = map(lambda x: str(Path(x).resolve()), sys.argv[1:])
    with tempfile.TemporaryDirectory(prefix="rcs-sync-e2e-") as directory:
        root = Path(directory)
        backend_port = available_port()
        proxy_port = available_port()
        env = os.environ.copy()
        env.update({"RCS_USER": "fixture", "RCS_PASSWORD": PASSWORD, "RCS_DB_KEY": DB_KEY,
                    "RCS_DATA_DIR": str(root / "server"), "RCS_LISTEN": f"127.0.0.1:{backend_port}"})
        server = None
        daemon = None
        proxy = None

        def start_server():
            process = subprocess.Popen([server_binary], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            until(lambda: urllib.request.urlopen(f"http://127.0.0.1:{backend_port}/healthz", timeout=1).status == 200,
                  "isolated service did not start")
            return process

        try:
            server = start_server()
            key, cert = root / "key.pem", root / "cert.pem"
            subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                            "-subj", "/CN=localhost", "-keyout", str(key), "-out", str(cert)],
                           check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

            class Proxy(BaseHTTPRequestHandler):
                protocol_version = "HTTP/1.1"

                def log_message(self, *args):
                    pass

                def handle(self):
                    with contextlib.suppress(BrokenPipeError, ConnectionResetError, TimeoutError):
                        super().handle()

                def handle_request(self):
                    connection = http.client.HTTPConnection("127.0.0.1", backend_port, timeout=32)
                    try:
                        length = int(self.headers.get("Content-Length", "0"))
                        if length > 10 * 1024 * 1024 + 4096:
                            self.send_error(413)
                            return
                        body = self.rfile.read(length) if length else None
                        forwarded = {k: v for k, v in self.headers.items() if k.lower() not in {"host", "connection"}}
                        connection.request(self.command, self.path, body=body, headers=forwarded)
                        response = connection.getresponse()
                        self.send_response(response.status)
                        for name, value in response.getheaders():
                            if name.lower() not in {"connection", "transfer-encoding", "server", "date"}:
                                self.send_header(name, value)
                        self.end_headers()
                        while chunk := response.read(65536):
                            self.wfile.write(chunk)
                    except (OSError, http.client.HTTPException):
                        with contextlib.suppress(OSError):
                            self.send_error(502)
                    finally:
                        connection.close()

                do_GET = do_POST = do_PUT = do_DELETE = handle_request

            proxy = ThreadingHTTPServer(("127.0.0.1", proxy_port), Proxy)
            proxy.daemon_threads = True
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            tls.load_cert_chain(cert, key)
            proxy.socket = tls.wrap_socket(proxy.socket, server_side=True)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            base = f"https://127.0.0.1:{proxy_port}"
            tls_client = ssl._create_unverified_context()  # Disposable test certificate only.

            def api(method, path, authorization, body=None, headers=None):
                request_headers = {"Authorization": authorization, "X-RCS-Protocol": "3", **(headers or {})}
                request = urllib.request.Request(base + path, data=body, headers=request_headers, method=method)
                with urllib.request.urlopen(request, timeout=12, context=tls_client) as response:
                    return response.status, response.read()

            basic = "Basic " + base64.b64encode(f"fixture:{PASSWORD}".encode()).decode()
            peer = str(uuid.uuid4())
            token = "4b" * 32
            bearer = f"Bearer {peer}:{token}"
            body = json.dumps({"deviceId": peer, "deviceToken": token}).encode()
            _, result = api("POST", "/api/devices", basic, body, {"Content-Type": "application/json"})
            registration = json.loads(result)
            epoch = registration["epoch"]
            assert registration["ackRevision"] == 0
            session_id = str(uuid.uuid4())
            direction_version = 0

            def report_direction(connect=False):
                nonlocal direction_version
                direction_version += 1
                payload = json.dumps({"sessionId": session_id, "version": direction_version,
                                      "direction": "BIDIRECTIONAL", "paused": False, "connect": connect}).encode()
                api("PUT", f"/api/devices/{peer}/sync-direction", bearer, payload,
                    {"Content-Type": "application/json"})

            def data(method, path, body=None, headers=None):
                args = method, path, bearer, body, {"X-RCS-Sync-Session": session_id, **(headers or {})}
                try:
                    return api(*args)
                except urllib.error.HTTPError as error:
                    if error.code != 409 or json.load(error).get("code") != "SESSION_OFFLINE":
                        raise
                    report_direction()
                    return api(*args)

            report_direction(connect=True)

            def state():
                return json.loads(data("GET", "/api/state")[1])

            def content(message_id):
                return data("GET", f"/api/messages/{message_id}/content")[1].decode()

            def send(text, revision, message_id=None, sensitive=False):
                message_id = message_id or str(uuid.uuid4())
                _, result = data("PUT", f"/api/messages/{message_id}", text.encode(),
                                 {"X-RCS-Epoch": epoch, "X-RCS-Base-Revision": str(revision),
                                  "X-RCS-Sensitive": "1" if sensitive else "0", "Content-Type": "text/plain; charset=utf-8"})
                return message_id, json.loads(result)

            bindir = root / "bin"
            bindir.mkdir()
            secret_tool = bindir / "secret-tool"
            secret_tool.write_text("""#!/usr/bin/python3
import pathlib, sys
account = sys.argv[-1]
path = pathlib.Path(__file__).parent / 'fixture-key'
if sys.argv[1] == 'lookup':
    if account == 'fixture': print('integration-password-only')
    elif path.exists(): print(path.read_text())
    else: sys.exit(1)
elif sys.argv[1] == 'store':
    path.write_text(sys.stdin.read().strip())
    path.chmod(0o600)
else: sys.exit(1)
""")
            secret_tool.chmod(0o700)
            config = root / "config/omaclipsync/config.json"
            config.parent.mkdir(parents=True)
            config.write_text(json.dumps({"server": {"url": base, "user": "fixture", "insecure": True},
                                          "sync": {"intervalSec": 30, "enabled": True}}))
            config.chmod(0o600)
            daemon_env = os.environ.copy()
            daemon_env.update({"PATH": str(bindir) + os.pathsep + daemon_env.get("PATH", ""),
                               "XDG_CONFIG_HOME": str(root / "config"), "XDG_DATA_HOME": str(root / "data"),
                               "XDG_STATE_HOME": str(root / "state")})

            def copy(text):
                subprocess.run(["wl-copy"], input=text.encode(), env=daemon_env, check=True, timeout=4)

            def paste():
                result = subprocess.run(["wl-paste", "--no-newline"], env=daemon_env,
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=4)
                return result.stdout.decode() if result.returncode == 0 else None

            copy("initial clipboard is not an event")
            def start_daemon():
                process = subprocess.Popen([daemon_binary], env=daemon_env, stdin=subprocess.PIPE,
                                           stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1)
                results = queue.Queue()
                threading.Thread(target=lambda: [results.put(json.loads(line)) for line in process.stdout], daemon=True).start()
                return process, results

            daemon, messages = start_daemon()
            next_id = 0

            def rpc(method, params=None):
                nonlocal next_id
                next_id += 1
                daemon.stdin.write(json.dumps({"id": next_id, "method": method, "params": params or {}}) + "\n")
                daemon.stdin.flush()
                deadline = time.monotonic() + 2
                while time.monotonic() < deadline:
                    try:
                        message = messages.get(timeout=0.2)
                        if message.get("id") == next_id:
                            return message
                    except queue.Empty:
                        pass
                return {}

            def status():
                return rpc("status").get("result", {})

            until(lambda: status().get("watching") and status().get("state") == "connected", "desktop did not connect")
            assert state()["revision"] == 0, "initial selection was incorrectly uploaded"
            copy("fixture-A")
            until(lambda: state()["revision"] == 1, "desktop copy was not uploaded")
            assert content(state()["messageId"]) == "fixture-A"
            _, result = send("fixture-B", 1)
            assert result["revision"] == 2
            until(lambda: paste() == "fixture-B", "remote text was not applied")
            time.sleep(1)
            assert state()["revision"] == 2, "remote write was echoed back"
            subprocess.run(["wl-copy", "--clear"], env=daemon_env, check=True, timeout=4)
            time.sleep(2)
            assert paste() is None and state()["revision"] == 2, "cleared clipboard was restored or uploaded"
            message_id, result = send("fixture-A", 2)
            assert result["revision"] == 3
            until(lambda: paste() == "fixture-A", "A→B→A was incorrectly suppressed")
            _, duplicate = send("fixture-A", 2, message_id)
            assert duplicate["duplicate"] and duplicate["revision"] == 3
            subprocess.run(["wl-copy", "--clear"], env=daemon_env, check=True, timeout=4)
            send("fixture-A", 2, message_id)
            time.sleep(2)
            assert paste() is None and state()["revision"] == 3, "duplicate restored a cleared clipboard"

            daemon.terminate()
            daemon.wait(timeout=5)
            copy("local-after-restart")
            daemon, messages = start_daemon()
            until(lambda: status().get("watching") and status().get("state") == "connected", "desktop did not reconnect")
            time.sleep(2)
            assert paste() == "local-after-restart" and state()["revision"] == 3, "daemon restart replayed an old message"

            subprocess.run(["wl-copy", "--sensitive"], input=b"local-sensitive", env=daemon_env, check=True, timeout=4)
            time.sleep(2)
            assert state()["revision"] == 3, "marked sensitive local content was uploaded by default"
            subprocess.run(["wl-copy", "--clear"], env=daemon_env, check=True, timeout=4)

            _, secret_result = send("marked-sensitive", 3, sensitive=True)
            assert secret_result["revision"] == 4
            desktop_id = status()["deviceId"]
            def desktop_ack():
                devices = json.loads(api("GET", "/api/devices", basic)[1])
                return any(item["deviceId"] == desktop_id and item["ackRevision"] >= 4 for item in devices)
            until(desktop_ack, "sensitive skip was not acknowledged")
            assert paste() is None, "sensitive content was received despite the default policy"
            updated_config = json.loads(config.read_text())
            updated_config["sync"]["allowSensitive"] = True
            config.write_text(json.dumps(updated_config))
            until(lambda: status().get("watching") and status().get("state") == "connected", "desktop did not adopt sensitive policy")
            # Wait for the file watcher to apply the update, not just the previous status.
            time.sleep(2)
            _, secret_result = send("marked-sensitive-allowed", 4, sensitive=True)
            assert secret_result["revision"] == 5
            until(lambda: paste() == "marked-sensitive-allowed", "enabled sensitive receive failed")
            types = subprocess.run(["wl-paste", "--list-types"], env=daemon_env, check=True,
                                   stdout=subprocess.PIPE, timeout=4).stdout.decode().splitlines()
            assert "x-kde-passwordManagerHint" in types, "sensitive marker was lost on receive"
            subprocess.run(["wl-copy", "--sensitive"], input=b"local-sensitive-allowed", env=daemon_env, check=True, timeout=4)
            until(lambda: state()["revision"] == 6, "enabled sensitive upload failed")
            assert state()["sensitive"] is True, "sensitive marker was lost on upload"

            server.terminate()
            server.wait(timeout=5)
            server = None
            for text in ("offline-first", "offline-middle", "offline-latest"):
                copy(text)
                time.sleep(0.5)
            server = start_server()
            until(lambda: state()["revision"] >= 7, "latest offline copy was not uploaded", timeout=45)
            latest = state()
            assert latest["revision"] == 7 and content(latest["messageId"]) == "offline-latest", "offline copies did not collapse to latest"
            server.terminate()
            server.wait(timeout=5)
            server = None
            copy("stale-pending")
            time.sleep(2)
            daemon.terminate()
            daemon.wait(timeout=5)
            copy("changed-while-daemon-stopped")
            daemon, messages = start_daemon()
            until(lambda: status().get("watching"), "restarted desktop did not watch clipboard")
            time.sleep(1)
            server = start_server()
            until(lambda: status().get("state") == "connected", "desktop did not recover from outage", timeout=45)
            time.sleep(2)
            assert state()["revision"] == 7 and paste() == "changed-while-daemon-stopped", "stale outbox survived a changed clipboard"
            copy("fresh-after-restart")
            until(lambda: state()["revision"] == 8, "new copy after recovery was not uploaded", timeout=30)
            assert content(state()["messageId"]) == "fresh-after-restart"
            old_device = status()["deviceId"]
            assert api("DELETE", f"/api/devices/{old_device}", basic)[0] == 204
            until(lambda: status().get("state") == "re_pair", "revocation was not detected", timeout=40)
            assert rpc("re_pair", {"confirm": False}).get("error") == "confirmation_required"
            assert rpc("re_pair", {"confirm": True}).get("ok") is False
            saved_config = rpc("get_config")["result"]
            forgotten = rpc("forget_pairing", {"confirmRemoteRevocationUnconfirmed": True})["result"]
            assert forgotten == {"localPairingRemoved": True, "remoteRevocationConfirmed": False}
            assert rpc("set_config", {"config": saved_config}).get("ok") is True
            until(lambda: status().get("state") == "connected", "re-pairing failed")
            assert status()["deviceId"] != old_device
            time.sleep(1)
            assert state()["revision"] == 8 and paste() == "fresh-after-restart", "re-pairing replayed old clipboard"
            # Old saved configurations preserve automatic sensitive application.
            updated_config = rpc("get_config")["result"]
            assert updated_config["sync"]["autoApplySensitive"] is True
            updated_config["sync"].update({"allowSensitive": True, "autoApplySensitive": False, "direction": "receive"})
            updated_config["history"]["enabled"] = True
            assert rpc("set_config", {"config": updated_config}).get("ok") is True
            until(lambda: status().get("state") == "connected", "inbox policy was not applied")
            device = status()["deviceId"]
            copy("local clipboard remains untouched")
            time.sleep(0.5)
            first_id, received = send("inbox-sensitive-fixture", 8, sensitive=True)
            assert received["revision"] == 9
            until(lambda: (status().get("inbox") or {}).get("id") == first_id, "sensitive item did not reach inbox")
            meta = status()["inbox"]
            assert set(meta) == {"id", "receivedAt"} and meta["receivedAt"] > 0
            assert "inbox-sensitive-fixture" not in json.dumps(status())
            assert paste() == "local clipboard remains untouched", "inbox receive wrote the OS clipboard"
            assert rpc("read_inbox", {"id": first_id, "offset": 0})["result"]["text"] == "inbox-sensitive-fixture"
            assert rpc("read_inbox", {"id": str(uuid.uuid4()), "offset": 0}).get("error") == "inbox_stale"
            daemon.terminate()
            daemon.wait(timeout=5)
            daemon, messages = start_daemon()
            until(lambda: status().get("state") == "connected", "inbox restart failed")
            assert status()["inbox"] == meta and status()["deviceId"] == device
            assert state()["revision"] == 9 and paste() == "local clipboard remains untouched"
            # Re-enable pushing to prove explicit copying is not uploaded as a new copy.
            updated_config["sync"]["direction"] = "both"
            assert rpc("set_config", {"config": updated_config}).get("ok") is True
            until(lambda: status().get("state") == "connected", "direction switch failed")
            # Copying an inbox item also supersedes any queued offline clipboard.
            server.terminate()
            server.wait(timeout=5)
            server = None
            copy("queued-before-inbox-copy")
            time.sleep(1)
            assert rpc("copy_inbox", {"id": first_id}).get("ok") is True
            until(lambda: paste() == "inbox-sensitive-fixture", "inbox copy did not write original")
            server = start_server()
            until(lambda: status().get("state") == "connected", "offline inbox copy did not recover", timeout=45)
            time.sleep(1)
            assert state()["revision"] == 9, "explicit inbox copy was reuploaded"
            types = subprocess.run(["wl-paste", "--list-types"], env=daemon_env, check=True, stdout=subprocess.PIPE, timeout=4).stdout.decode()
            assert "x-kde-passwordManagerHint" in types
            long_secret = '<img src="https://invalid.test">😀中文' * 5000
            second_id, received = send(long_secret, 9, sensitive=True)
            assert received["revision"] == 10
            until(lambda: (status().get("inbox") or {}).get("id") == second_id, "latest inbox did not replace old item")
            for method in ("read_inbox", "copy_inbox", "clear_inbox"):
                assert rpc(method, {"id": first_id, "offset": 0}).get("error") == "inbox_stale", "stale command affected replacement"
            chunk = rpc("read_inbox", {"id": second_id, "offset": 0})["result"]
            assert len(chunk["text"].encode()) <= 16384 and chunk["total"] == len(long_secret.encode())
            assert rpc("read_inbox", {"id": second_id, "offset": chunk["total"] + 1}).get("error") == "invalid_request"
            assert rpc("copy_inbox", {"id": second_id}).get("ok") is True
            until(lambda: paste() == long_secret, "copy truncated the sensitive original")
            time.sleep(1)
            assert state()["revision"] == 10, "long inbox copy was reuploaded"
            assert rpc("history")["result"]["entries"] == [], "sensitive content entered ordinary history"
            assert rpc("clear_inbox", {"id": second_id}).get("ok") is True
            assert status().get("inbox") is None
            assert rpc("pull").get("ok") is True
            time.sleep(1)
            assert status().get("inbox") is None and state()["revision"] == 10, "deleted item was received again"
            assert paste() == long_secret, "deleting the inbox unexpectedly changed the clipboard"
            state_files = list((root / "state").rglob("v1-*.state"))
            assert len(state_files) == 1 and (state_files[0].stat().st_mode & 0o777) == 0o600
            assert b"inbox-sensitive-fixture" not in state_files[0].read_bytes()
            daemon.terminate()
            daemon.wait(timeout=5)
            daemon, messages = start_daemon()
            until(lambda: status().get("state") == "connected", "restart after inbox deletion failed")
            assert status().get("inbox") is None and state()["revision"] == 10
            updated_config["sync"]["autoApplySensitive"] = True
            assert rpc("set_config", {"config": updated_config}).get("ok") is True
            until(lambda: status().get("state") == "connected", "automatic reception switch failed")
            _, received = send("sensitive-auto-after-inbox", 10, sensitive=True)
            assert received["revision"] == 11
            until(lambda: paste() == "sensitive-auto-after-inbox", "automatic sensitive application did not resume")
            assert status().get("inbox") is None
            assert rpc("history")["result"]["entries"] == [], "automatic sensitive receive entered history"
            subprocess.run(["wl-copy", "--sensitive"], input=b"sensitive-upload-with-history", env=daemon_env, check=True, timeout=4)
            until(lambda: state()["revision"] == 12, "sensitive upload with history failed")
            assert rpc("history")["result"]["entries"] == [], "sensitive upload entered history"
            logs = b"".join(p.read_bytes() for p in (root / "state").rglob("*.jsonl"))
            assert b"inbox-sensitive-fixture" not in logs and b"sensitive-upload-with-history" not in logs
            print("PASS: RustClipSync recovery and pairing; sensitive inbox restart, latest-only, metadata-only status, bounded reads, stale IDs, marked full copy without upload, delete without replay, automatic mode and sensitive-history exclusion")
        finally:
            if daemon is not None:
                daemon.terminate()
                with contextlib.suppress(subprocess.TimeoutExpired): daemon.wait(timeout=5)
                if daemon.poll() is None: daemon.kill()
            if proxy is not None:
                proxy.shutdown()
                proxy.server_close()
            if server is not None:
                server.terminate()
                with contextlib.suppress(subprocess.TimeoutExpired): server.wait(timeout=5)
                if server.poll() is None: server.kill()


if __name__ == "__main__":
    run()
