import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

from run import Experiment, network, peer_ip, verify_bundle


class RecoveryTests(unittest.TestCase):
    def test_slow_wal_probe_does_not_consume_write_window(self):
        lab = object.__new__(Experiment)
        lab.case = "flushStall"
        lab.inject = Mock(return_value="route")
        lab.restart = Mock()
        lab.observe = Mock()
        lab.heal = Mock()
        lab.record = Mock()
        clock = [0.0]

        def probe(_node):
            if not clock[0]:
                clock[0] = 1
                return "0.001"
            if clock[0] == 1:
                clock[0] += 16
                return "16.0"
            return "0.002"

        lab.probe = probe
        writes = []
        with (
            patch("run.time.monotonic", side_effect=lambda: clock[0]),
            patch(
                "run.time.sleep",
                side_effect=lambda delay: clock.__setitem__(0, clock[0] + delay),
            ),
        ):
            lab.block(
                "follower", "leader", lambda node: writes.append((node, clock[0]))
            )
        self.assertEqual(writes[0], ("leader", 17))
        self.assertGreaterEqual(writes[-1][1], 31)
        lab.heal.assert_called_once_with("route")

    def test_failed_capture_is_reported_after_full_cleanup(self):
        for failed in (0, 1):
            with self.subTest(failed=failed), tempfile.TemporaryDirectory() as root:
                lab = object.__new__(Experiment)
                lab.work = Path(root) / "work"
                lab.work.mkdir()
                lab.collection_errors = []
                lab.runs = ["owned"]
                lab.taps = {}
                lab.initial_tables = set()
                lab.fixture = Mock(images=lab.work, media=lab.work)
                lab.admin = True
                lab.server = Mock()
                lab.server.poll.return_value = None
                lab.record = Mock()
                lab.restart = Mock()
                lab.stop = Mock()
                results = [None, None]
                results[failed] = subprocess.CalledProcessError(1, "collect")
                lab.collect = Mock(side_effect=results)
                lab.api = Mock(
                    return_value={"state": "closed", "resources": [], "faults": []}
                )
                verdict = {}
                with (
                    patch.object(network, "tables", return_value=set()),
                    patch.object(network, "command", return_value=""),
                    self.assertRaisesRegex(
                        ExceptionGroup, "evidence collection failed"
                    ),
                ):
                    lab.finalize(verdict)
                self.assertTrue(verdict["clean"])
                self.assertFalse(lab.work.exists())
                lab.api.assert_called_once_with("POST", "/runs/owned/cleanup")
                lab.fixture.cleanup.assert_called_once()
                lab.stop.assert_called_once()
                self.assertEqual(lab.collect.call_count, 2)


class EvidenceTests(unittest.TestCase):
    def test_mysql_grant_uses_canonical_ipv6(self):
        self.assertEqual(peer_ip("44b37203e0", 2), "fd44:b372:3e0:1::2")

    def test_requires_observed_active_then_inactive_and_serial(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            (out / "serial").mkdir()
            (out / "serial/a.log").write_text("boot")
            files = {
                "run": {"id": out.name, "state": "closed"},
                "manifest": {"partial": False, "issues": []},
                "topology": [{"name": "a"}],
                "faults": [{"id": "f", "state": "healed"}],
            }
            for name, value in files.items():
                (out / (name + ".json")).write_text(json.dumps(value))
            (out / "events.jsonl").write_text('{"seq":1}\n{"seq":2}\n')

            def samples(states):
                (out / "observations.jsonl").write_text(
                    "\n".join(
                        json.dumps({"subject": "f", "detail": {"activeOnHost": s}})
                        for s in states
                    )
                )
                verify_bundle(out, ["a"])

            for states in ([], [False], [True], [False, True]):
                with self.assertRaises(AssertionError):
                    samples(states)
            samples([True, False])
            (out / "serial/a.log").write_text("")
            with self.assertRaises(AssertionError):
                samples([True, False])
