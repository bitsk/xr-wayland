#!/usr/bin/python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Start an application's private bus service in its selected display context."""
import subprocess
import sys
import time


def main():
    name, program, *arguments = sys.argv[1:]

    def owned():
        result = subprocess.run(
            ['gdbus', 'call', '--session', '--dest', 'org.freedesktop.DBus',
             '--object-path', '/org/freedesktop/DBus', '--method',
             'org.freedesktop.DBus.NameHasOwner', name],
            capture_output=True, text=True, timeout=2)
        if result.returncode:
            raise RuntimeError('Application session bus is unavailable')
        return result.stdout.strip() == '(true,)'

    daemon = None
    try:
        if not owned():
            # The service must inherit the selected per-application display,
            # rather than the bus daemon's generic activation environment.
            daemon = subprocess.Popen([program], stdin=subprocess.DEVNULL)
            deadline = time.monotonic() + 10
            while not owned():
                if daemon.poll() is not None:
                    raise RuntimeError('Application service exited before registering its bus name')
                if time.monotonic() >= deadline:
                    raise RuntimeError('Application service did not become ready')
                time.sleep(.05)
        result = subprocess.run([program, *arguments], stdin=subprocess.DEVNULL)
        if result.returncode == 0 and daemon is not None:
            # Retain the tray service lifetime in this owned process group even
            # when the short GUI invocation has already finished.
            daemon.wait()
        return result.returncode
    finally:
        if daemon is not None and daemon.poll() is None:
            daemon.terminate()
            try:
                daemon.wait(timeout=2)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()


if __name__ == '__main__':
    try:
        sys.exit(main())
    except Exception as error:
        print('XR_APPLICATION_SERVICE_ERROR=' + str(error), file=sys.stderr)
        sys.exit(1)
