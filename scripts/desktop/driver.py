"""Drive the desktop client through its test driver.

A build with `--features test-driver`, started with `OWNPLAYER_TEST_PORT`,
answers on that loopback port (`crates/ownplayer-desktop/src/test_driver.rs`).
Controls are found by the `accessible-id` they carry in `ui/*.slint` and used
through their accessibility actions, as a screen reader would use them.
"""

import base64
import json
import re
import socket
import struct
import time
import zlib


class DriverError(Exception):
    pass


class App:
    def __init__(self, port=9315, host="127.0.0.1"):
        self.address = (host, port)
        self._socket = None
        self._file = None

    # ---- The protocol ----

    def _connect(self):
        if self._socket is None:
            self._socket = socket.create_connection(self.address, timeout=30)
            self._file = self._socket.makefile("rw", encoding="utf-8", newline="\n")

    def close(self):
        if self._socket is not None:
            self._socket.close()
            self._socket = self._file = None

    def call(self, op, **arguments):
        self._connect()
        try:
            self._file.write(json.dumps({"op": op, **arguments}) + "\n")
            self._file.flush()
            line = self._file.readline()
        except OSError:
            self.close()
            raise
        if not line:
            self.close()
            raise DriverError("the app closed the connection")
        answer = json.loads(line)
        if not answer.get("ok"):
            raise DriverError(f"{op}: {answer.get('error')}")
        return answer

    def wait_reachable(self, seconds=60):
        deadline = time.time() + seconds
        while True:
            try:
                self.call("ids")
                return
            except (OSError, DriverError):
                if time.time() > deadline:
                    raise DriverError("the app's test driver did not come up") from None
                time.sleep(0.5)

    # ---- Elements ----

    def ids(self):
        return self.call("ids")["ids"]

    def find_all(self, element_id):
        return self.call("find", id=element_id)["elements"]

    def exists(self, element_id):
        return bool(self.find_all(element_id))

    def find(self, element_id, seconds=20):
        """The element with this id, waited for."""
        deadline = time.time() + seconds
        while True:
            found = self.find_all(element_id)
            if found:
                return found[0]
            if time.time() > deadline:
                raise DriverError(f"no element {element_id} after {seconds} s; on screen: {self.ids()}")
            time.sleep(0.2)

    def wait_gone(self, element_id, seconds=20):
        deadline = time.time() + seconds
        while self.find_all(element_id):
            if time.time() > deadline:
                raise DriverError(f"{element_id} is still there after {seconds} s")
            time.sleep(0.2)

    def text(self, element_id, seconds=20):
        """What a screen reader says for the element: its label."""
        return self.find(element_id, seconds)["label"]

    def wait_text(self, element_id, pattern, seconds=20):
        """Wait until the element's label matches the pattern; the label."""
        deadline = time.time() + seconds
        text = None
        while True:
            found = self.find_all(element_id)
            if found:
                text = found[0]["label"]
                if re.search(pattern, text):
                    return text
            if time.time() > deadline:
                raise DriverError(f"{element_id} is {text!r}, not /{pattern}/, after {seconds} s")
            time.sleep(0.2)

    def invoke(self, element_id, seconds=20):
        """Press the control, once it is there and enabled."""
        deadline = time.time() + seconds
        while not self.find(element_id, seconds)["enabled"]:
            if time.time() > deadline:
                raise DriverError(f"{element_id} stayed disabled for {seconds} s")
            time.sleep(0.2)
        self.call("invoke", id=element_id)

    def click(self, element_id, seconds=20):
        """Click the control with the pointer, once it is there and enabled."""
        deadline = time.time() + seconds
        while not self.find(element_id, seconds)["enabled"]:
            if time.time() > deadline:
                raise DriverError(f"{element_id} stayed disabled for {seconds} s")
            time.sleep(0.2)
        self.call("click", id=element_id)

    def set_value(self, element_id, value, seconds=20):
        """Set a field's text or a slider's value."""
        self.find(element_id, seconds)
        self.call("set", id=element_id, value=str(value))

    def slider(self, element_id, seconds=20):
        """(minimum, maximum, value) of a slider."""
        element = self.find(element_id, seconds)
        return (element["minimum"], element["maximum"], float(element["value"]))

    def key(self, text, *modifiers):
        """Press a key in the window: key("p", "control"), key("escape")."""
        self.call("key", text=text, modifiers=list(modifiers))

    def screenshot(self, path):
        answer = self.call("screenshot")
        width, height = answer["width"], answer["height"]
        rgba = base64.b64decode(answer["rgba"])
        rows = b"".join(b"\x00" + rgba[y * width * 4:(y + 1) * width * 4] for y in range(height))

        def chunk(kind, data):
            body = kind + data
            return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

        with open(path, "wb") as file:
            file.write(b"\x89PNG\r\n\x1a\n"
                       + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
                       + chunk(b"IDAT", zlib.compress(rows, 6))
                       + chunk(b"IEND", b""))
        return path


if __name__ == "__main__":
    # driver.py [--port N] screenshot FILE | ids | find ID | text ID | invoke ID | click ID
    #           | set ID VALUE | key TEXT [MODIFIER...]
    import sys

    arguments = sys.argv[1:]
    port = 9315
    if arguments[:1] == ["--port"]:
        port = int(arguments[1])
        arguments = arguments[2:]
    app = App(port)
    command, rest = arguments[0], arguments[1:]
    if command == "screenshot":
        print(app.screenshot(rest[0]))
    elif command == "ids":
        print(" ".join(app.ids()))
    elif command == "find":
        print(json.dumps(app.find_all(rest[0]), indent=1, ensure_ascii=False))
    elif command == "text":
        print(app.text(rest[0], seconds=2))
    elif command == "invoke":
        app.invoke(rest[0], seconds=5)
    elif command == "click":
        app.click(rest[0], seconds=5)
    elif command == "set":
        app.set_value(rest[0], rest[1], seconds=5)
    elif command == "key":
        app.key(rest[0], *rest[1:])
    else:
        sys.exit(f"unknown command {command}")
