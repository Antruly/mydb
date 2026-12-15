"""Offline coverage for the native readiness harness's loopback allocation."""
from contextlib import ExitStack
import errno
from pathlib import Path
import socket
import tempfile
import unittest
from unittest.mock import patch

import test_native_readiness as readiness


class NativeReadinessPorts(unittest.TestCase):
    def test_replica_start_with_immediate_port_reuse(self):
        # Simulate a kernel that always recycles the first available port.
        bind = socket.socket.bind
        allocated = []

        def reuse(sock, address):
            if address == ("127.0.0.1", 0):
                for number in allocated:
                    try:
                        return bind(sock, ("127.0.0.1", number))
                    except OSError as error:
                        if error.errno != errno.EADDRINUSE:
                            raise
            bind(sock, address)
            if address[1] == 0:
                allocated.append(sock.getsockname()[1])

        class Started(Exception):
            pass

        with ExitStack() as stack:
            root = stack.enter_context(tempfile.TemporaryDirectory())

            def start(servers, name, port, extra):
                for number in (port, int(extra["WB_REPL_PORT"])):
                    listener = stack.enter_context(socket.socket())
                    listener.bind(("127.0.0.1", number))
                    listener.listen()
                if name == "replica":
                    raise Started
                return None, None

            stack.enter_context(patch.object(socket.socket, "bind", reuse))
            stack.enter_context(patch.object(readiness.Servers, "start", start))
            stack.enter_context(patch.object(readiness, "query"))
            with self.assertRaises(Started):
                readiness.replica_case("unused", Path(root), buffered=False, commit=True)
            self.assertEqual(len(set(allocated)), 4)
