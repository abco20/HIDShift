import unittest
from contextlib import redirect_stderr
from io import StringIO
from pathlib import Path
from unittest.mock import call, patch

from tools import check_iram


class IramSelectionTests(unittest.TestCase):
    def test_checks_only_selected_release_elfs(self) -> None:
        host = call("objdump", Path("host.elf"), check_iram.HOST)
        device = call("objdump", Path("device.elf"), check_iram.DEVICE)
        args = ["--objdump", "objdump", "--host-elf", "host.elf", "--device-elf", "device.elf"]
        for flags, expected in (
            ([], [host, device]),
            (["--host-only"], [host]),
            (["--device-only"], [device]),
        ):
            with (
                self.subTest(flags=flags),
                patch.object(check_iram, "inspect", return_value=[]) as inspect,
            ):
                self.assertEqual(check_iram.main(args + flags), 0)
                self.assertEqual(inspect.call_args_list, expected)

    def test_rejects_conflicting_selection(self) -> None:
        with redirect_stderr(StringIO()), self.assertRaises(SystemExit) as error:
            check_iram.main(["--host-only", "--device-only"])
        self.assertEqual(error.exception.code, 2)
