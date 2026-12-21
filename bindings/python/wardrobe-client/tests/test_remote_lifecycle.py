import json
import socket
import struct
import threading
import unittest

from wardrobe_client import ClientPoolConfig, WardrobeClient


def _read_frame(conn):
    header = b""
    while len(header) < 7:
        chunk = conn.recv(7 - len(header))
        if not chunk:
            return None
        header += chunk
    length = struct.unpack(">I", header[3:7])[0]
    payload = b""
    while len(payload) < length:
        chunk = conn.recv(length - len(payload))
        if not chunk:
            return None
        payload += chunk
    return json.loads(payload.decode("utf-8"))


def _write_result(conn, result):
    payload = json.dumps(result).encode("utf-8")
    conn.sendall(b"WD" + bytes([0x02]) + struct.pack(">I", len(payload)) + payload)


class MockServer:
    def __init__(self, hold=None):
        self.listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen()
        self.listener.settimeout(0.2)
        self.port = self.listener.getsockname()[1]
        self.commands = []
        self.accepts = 0
        self.hold = hold
        self._stop = False
        self.thread = threading.Thread(target=self._serve, daemon=True)
        self.thread.start()

    def _serve(self):
        workers = []
        while not self._stop:
            try:
                conn, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self.accepts += 1
            worker = threading.Thread(target=self._handle, args=(conn,), daemon=True)
            worker.start()
            workers.append(worker)
        for worker in workers:
            worker.join(timeout=1)

    def _handle(self, conn):
        conn.settimeout(5)
        try:
            while True:
                command = _read_frame(conn)
                if command is None:
                    return
                self.commands.append(command)
                if self.hold is not None:
                    self.hold.wait(timeout=5)
                if "count" in command:
                    _write_result(conn, {"count": 1})
                elif "upsert" in command:
                    _write_result(conn, {"upsert": {"Pointers": ["@books:1"]}})
                else:
                    _write_result(conn, {"count": 1})
        finally:
            conn.close()

    def close(self):
        self._stop = True
        self.listener.close()
        self.thread.join(timeout=2)


class RemoteLifecycleTest(unittest.TestCase):
    def test_read_only_rejects_writes_before_dispatch(self):
        server = MockServer()
        try:
            client = WardrobeClient.open(
                f"wardrobe://127.0.0.1:{server.port}", access_mode="read_only"
            )
            self.assertEqual(client.access_mode(), "read_only")
            self.assertEqual(client.count({"Drawer": "books"}), 1)
            with self.assertRaises(PermissionError):
                client.upsert({"_id": "1"}, {"Drawer": "books"})
            self.assertEqual(len(server.commands), 1)
            self.assertIn("count", server.commands[0])
            client.close()
        finally:
            server.close()

    def test_read_write_reuse_close_and_pool_limit(self):
        hold = threading.Event()
        hold.set()
        server = MockServer()
        try:
            client = WardrobeClient.open(
                f"wardrobe://127.0.0.1:{server.port}",
                pool=ClientPoolConfig(max_connections=1),
            )
            self.assertEqual(client.access_mode(), "read_write")
            client.upsert({"_id": "1"}, {"Drawer": "books"})
            self.assertEqual(client.count({"Drawer": "books"}), 1)
            self.assertEqual(server.accepts, 1)
            self.assertEqual(client.pool_config().max_connections, 1)
            client.close()
            with self.assertRaises(RuntimeError):
                client.count({"Drawer": "books"})
        finally:
            server.close()

    def test_one_client_serializes_calls_and_reuses_one_connection(self):
        server = MockServer()
        client = WardrobeClient.open(
            f"wardrobe://127.0.0.1:{server.port}",
            pool=ClientPoolConfig(max_connections=1),
        )
        results = []

        def worker():
            results.append(client.count({"Drawer": "books"}))

        workers = [threading.Thread(target=worker) for _ in range(3)]
        for worker in workers:
            worker.start()
        for worker in workers:
            worker.join(timeout=2)
        self.assertEqual(results, [1, 1, 1])
        self.assertEqual(server.accepts, 1)
        client.close()
        server.close()

    def test_invalid_tls_profile_is_rejected(self):
        with self.assertRaises(Exception):
            WardrobeClient.open(
                "wardrobe://127.0.0.1:1",
                profile="/tmp/missing-wardrobe-profile.toml",
            )


if __name__ == "__main__":
    unittest.main()
