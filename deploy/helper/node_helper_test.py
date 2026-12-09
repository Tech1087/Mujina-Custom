"""Tests for mujina-node-helper (run: python3 -B -m unittest discover -s deploy/helper -p '*_test.py')."""

import importlib.machinery
import importlib.util
import os
import socket
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
_loader = importlib.machinery.SourceFileLoader("node_helper", os.path.join(HERE, "mujina-node-helper"))
_spec = importlib.util.spec_from_loader("node_helper", _loader)
h = importlib.util.module_from_spec(_spec)
_loader.exec_module(h)


class ConfEdits(unittest.TestCase):
    def test_top_level_key_goes_before_the_first_section(self):
        text = "server=1\n[test]\nrpcport=18332\n"
        out = h.conf_with(text, "ipcbind", "unix", None)
        self.assertEqual(out, "server=1\nipcbind=unix\n[test]\nrpcport=18332\n")

    def test_ipcbind_already_there_is_left_alone(self):
        text = "ipcbind=unix\n"
        self.assertEqual(h.conf_with(text, "ipcbind", "unix", None), text)

    def test_single_value_keys_keep_one_line(self):
        text = "rpccookieperms=owner\nprune=550\nrpccookieperms=all\n"
        out = h.conf_with(text, "rpccookieperms", "group", None)
        self.assertEqual(out, "rpccookieperms=group\nprune=550\n")

    def test_section_keys_go_into_their_section(self):
        text = "server=1\n[test]\nrpcport=18332\n[main]\nprune=0\n"
        out = h.conf_with(text, "ipcbind", "unix", "test")
        self.assertEqual(out, "server=1\n[test]\nrpcport=18332\nipcbind=unix\n[main]\nprune=0\n")
        out = h.conf_with("server=1\n", "server", "1", "signet")
        self.assertIn("[signet]\nserver=1", out)

    def test_only_mujinas_rpcauth_line_is_replaced(self):
        text = "rpcauth=alice:aa$bb\nrpcauth=mujina:old$old\n"
        out = h.conf_with(text, "rpcauth", "mujina:new$new", None)
        self.assertIn("rpcauth=alice:aa$bb", out)
        self.assertIn("rpcauth=mujina:new$new", out)
        self.assertNotIn("old", out)

    def test_command_keys_are_never_written(self):
        with self.assertRaises(SystemExit):
            h.conf_with("", "blocknotify", "curl x", None)

    def test_rpcauth_is_reproducible_for_one_password(self):
        a = h.rpcauth_line("mujina", "x" * 30)
        self.assertEqual(a, h.rpcauth_line("mujina", "x" * 30))
        self.assertNotEqual(a, h.rpcauth_line("mujina", "y" * 30))
        self.assertTrue(a.startswith("mujina:"))


class Describe(unittest.TestCase):
    def test_reads_a_data_folder(self):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "bitcoin.conf"), "w") as f:
                f.write("chain=regtest\nprune=550\n[regtest]\nrpcport=18555\nipcbind=unix\n"
                        "rpcauth=mujina:aa$bb\n")
            os.makedirs(os.path.join(d, "regtest"))
            with open(os.path.join(d, "regtest", ".cookie"), "w") as f:
                f.write("__cookie__:x")
            sock = os.path.join(d, "regtest", "node.sock")
            s = socket.socket(socket.AF_UNIX)
            s.bind(sock)
            try:
                me = h.user_ids(__import__("pwd").getpwuid(os.getuid()).pw_name)
                n = h.describe(d, os.path.join(d, "bitcoin.conf"), {}, "", me)
            finally:
                s.close()
            self.assertEqual(n["chain"], "regtest")
            self.assertEqual(n["rpc_port"], 18555)
            self.assertEqual(n["prune"], "550")
            self.assertEqual(n["cookie"], os.path.join(d, "regtest", ".cookie"))
            self.assertTrue(n["cookie_readable_by_mujina"])
            self.assertEqual(n["ipc_socket"], sock)
            self.assertTrue(n["ipc_socket_usable_by_mujina"])
            self.assertEqual(n["rpcauth_users"], ["mujina"])

    def test_command_line_chain_wins(self):
        self.assertEqual(h.chain_of({"chain": "main"}, {"testnet4": ""}), "testnet4")
        self.assertEqual(h.chain_of({}, {}), "main")
        self.assertEqual(h.chain_of({"testnet": "1"}, {}), "test")

    def test_process_arguments(self):
        args = h.parse_args(["/opt/x/bitcoind", "-datadir=/var/lib/bitcoind", "-conf=/etc/b.conf", "-daemon"])
        self.assertEqual(args["datadir"], "/var/lib/bitcoind")
        self.assertEqual(args["conf"], "/etc/b.conf")
        self.assertIn("daemon", args)


if __name__ == "__main__":
    unittest.main()
