#!/usr/bin/env python3
"""Exercise in-flight input against an actual xdg client being closed.

Pass the xr-window-server and the upstream Wayland simple_window binary.
This socket peer deliberately orders FocusChanged after WindowRemoved.
"""
from contextlib import ExitStack
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time


def run(server, window):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="xr-focus-")))
        env = dict(os.environ, XDG_RUNTIME_DIR=str(root), WAYLAND_DISPLAY="xr-test",
                   XDG_CONFIG_HOME=str(root/"config"), XDG_DATA_HOME=str(root/"data"))
        applications = root/"data/applications"
        applications.mkdir(parents=True)
        (applications/"startup.desktop").write_text(
            '[Desktop Entry]\nType=Application\nName=Window\nExec="' + str(Path(window).resolve()) + '"\n')
        settings = root/"config/xr/desktop.json"
        settings.parent.mkdir(parents=True)
        settings.write_text(json.dumps(dict(size="large", startup=["startup.desktop"])))
        listener = stack.enter_context(socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET))
        listener.bind(str(root / "shell"))
        listener.listen()
        listener.settimeout(10)

        def start(command):
            proc = subprocess.Popen(command, env=env)
            def finish():
                if proc.poll() is None:
                    proc.kill()
                proc.wait()
            stack.callback(finish)
            return proc

        provider = start([server, "--socket-name", "xr-test", "--shell-socket", str(root / "shell")])
        peer = stack.enter_context(listener.accept()[0])
        peer.settimeout(10)
        def receive(kind):
            while True:
                data = peer.recv(65536)
                assert data, f"window server closed before {kind}"
                packet = json.loads(data)
                if packet["type"] == kind:
                    return packet["payload"]
                assert packet["type"] != "Error", packet
        def send(message_type, **fields):
            peer.sendall(json.dumps({"type": message_type, "request_id": "1", "payload": fields}).encode())

        caps = receive("Hello")["required_capabilities"]
        send("Welcome", component_generation="1", component_id="2",
             session_generation="1", capabilities=caps, dmabuf_feedback=None, default_window_size=[1280, 800])
        for _ in range(100):
            if (root / "xr-test").is_socket():
                break
            time.sleep(.02)
        # The first client starts from the same desktop entry used by the launcher.
        initial = receive("WindowState")
        assert initial["initial_size"] == "large", initial
        first = receive("ShmBufferCommit")
        send("BufferRelease", surface_id=first["surface_id"], buffer_id=first["buffer_id"],
             frame_id=first["frame_id"], status="consumed")
        send("WindowIntent", intent="close", surface_id=first["surface_id"])
        assert receive("WindowRemoved")["surface_id"] == first["surface_id"]
        settings.write_text(json.dumps(dict(size="small", startup=[])))
        client = start([window])
        assert receive("WindowState")["initial_size"] == "small"
        print("desktop_autostart=ok new_window_size=large,small")
        commit = receive("ShmBufferCommit")
        surface = commit["surface_id"]
        send("BufferRelease", surface_id=surface, buffer_id=commit["buffer_id"], frame_id=commit["frame_id"], status="consumed")
        send("FocusChanged", focus_epoch="1", surface_id=surface)
        assert receive("FocusApplied")["success"]
        send("WindowIntent", intent="close", surface_id=surface)
        assert receive("WindowRemoved")["surface_id"] == surface
        assert client.wait(timeout=5) == 0
        late = dict(surface_id=surface, focus_epoch="1", kind="key",
                    keycode=1, pressed=False, origin_component_id="7", origin_request_id="9")
        send("SurfaceInput", **late)
        assert receive("SurfaceInputCancelled") == {
            "surface_id": surface, "focus_epoch": "1", "reason": "surface_removed"}
        result = receive("RequestResult")
        assert result["success"] is False and result["message"] == "surface_removed", result
        print("removed_surface_input=cancelled forwarded_request_success=false")
        send("FocusChanged", focus_epoch="2", surface_id=None)
        assert receive("FocusApplied")["success"]
        send("SurfaceInput", **late)
        assert receive("RequestResult")["success"] is False
        assert receive("Error")["message"] == "stale input focus"
        print("old_epoch_after_ack=protocol_error")
        send("SessionEnding", reason="acceptance complete")
        assert provider.wait(timeout=5) == 0

if __name__ == "__main__":
    run(*sys.argv[1:])
