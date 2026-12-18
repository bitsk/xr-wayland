#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Send input to Firefox's render-only wl_subsurface via the real window service."""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


PAGE = """<!doctype html><title>XR-ready</title>
<style>body {height:4000px} input {position:fixed;left:10%;top:10%;width:80%;height:80%}</style>
<input id="field">
<script>
field.onclick = event => { if (event.isTrusted) document.title = "XR-click"; };
field.oninput = () => document.title = "XR-type-" + field.value;
window.onscroll = () => { if (scrollY > 0) document.title = "XR-scroll"; };
</script>"""


def run(server, firefox):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="xr-input-")))
        profile = root / "profile"
        profile.mkdir()
        (profile / "user.js").write_text(
            'user_pref("browser.shell.checkDefaultBrowser", false);\n'
            'user_pref("browser.aboutwelcome.enabled", false);\n'
            'user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);\n')
        page = root / "test.html"
        page.write_text(PAGE)
        env = dict(os.environ, HOME=str(root), XDG_RUNTIME_DIR=str(root),
                   XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
                   XDG_CACHE_HOME=str(root / "cache"), WAYLAND_DISPLAY="xr-test",
                   GDK_BACKEND="wayland", MOZ_ENABLE_WAYLAND="1")
        env.pop("DISPLAY", None)
        listener = stack.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET))
        listener.bind(str(root / "shell"))
        listener.listen()
        listener.settimeout(10)

        def start(args):
            proc = subprocess.Popen(args, env=env)

            def finish():
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
            stack.callback(finish)
            return proc

        provider = start([server, "--socket-name", "xr-test", "--shell-socket", str(root / "shell")])
        peer = stack.enter_context(listener.accept()[0])
        windows = {}

        def send(message_type, **payload):
            peer.sendall(json.dumps(dict(type=message_type, request_id="1", payload=payload)).encode())

        def wait_for(description, matches):
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                peer.settimeout(max(.01, deadline - time.monotonic()))
                try:
                    packet = json.loads(peer.recv(65536))
                except TimeoutError:
                    break
                kind, p = packet["type"], packet["payload"]
                if kind == "Error":
                    raise AssertionError(p)
                if kind == "WindowState":
                    windows[p["surface_id"]] = p
                elif kind == "WindowRemoved":
                    windows.pop(p["surface_id"], None)
                elif kind == "ShmBufferCommit":
                    send("BufferRelease", surface_id=p["surface_id"], buffer_id=p["buffer_id"],
                         frame_id=p["frame_id"], status="consumed")
                if matches(kind, p):
                    return p
            raise AssertionError("Timed out waiting for " + description)

        hello = wait_for("handshake", lambda t, p: t == "Hello")
        send("Welcome", component_generation="1", component_id="2", session_generation="1",
             capabilities=hello["required_capabilities"], dmabuf_feedback=None,
             default_window_size=[1280, 800])
        for _ in range(100):
            if (root / "xr-test").is_socket():
                break
            time.sleep(.02)
        browser = start([firefox, "-no-remote", "-profile", str(profile), page.as_uri()])

        def title(value):
            return wait_for(value, lambda t, p: t == "WindowState" and
                            p.get("title", "").startswith(value))

        parent = title("XR-ready")

        def render_plane():
            return next((w for w in windows.values() if w["role"] == "subsurface"
                         and w["parent_surface_id"] == parent["surface_id"] and w["mapped"]
                         and w["width"] >= 640 and w["height"] >= 400), None)

        if not render_plane():
            wait_for("Firefox subsurface", lambda t, p: render_plane())
        target = render_plane()["surface_id"]
        send("FocusChanged", surface_id=target, focus_epoch="1")
        wait_for("child focus", lambda t, p: t == "FocusApplied" and p["success"]
                 and p["surface_id"] == target and p["focus_epoch"] == "1")

        def input_event(kind, **fields):
            send("SurfaceInput", surface_id=target, focus_epoch="1", kind=kind, **fields)

        input_event("pointer_motion", x=500, y=400)
        for down in (True, False):
            input_event("pointer_button", button=272, pressed=down)
        title("XR-click")
        for down in (True, False):
            input_event("key", keycode=45, pressed=down)
        title("XR-type-x")
        input_event("scroll", dx=0, dy=12)
        title("XR-scroll")
        send("WindowIntent", intent="close", surface_id=parent["surface_id"])
        wait_for("close", lambda t, p: t == "WindowRemoved" and p["surface_id"] == parent["surface_id"])
        if browser.wait(timeout=10):
            raise AssertionError("Firefox exited abnormally")
        send("SessionEnding", reason="test complete")
        if provider.wait(timeout=5):
            raise AssertionError("Window service exited abnormally")
        print("Firefox subsurface click, typing and scroll passed")


if __name__ == "__main__":
    run(*sys.argv[1:])
