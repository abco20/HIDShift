import csv
import pathlib
import re
import shlex
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[2]


class PartitionLayoutTests(unittest.TestCase):
    def partition_rows(self) -> dict[str, dict[str, int | str]]:
        rows: dict[str, dict[str, int | str]] = {}
        with (ROOT / "partitions" / "bridge.csv").open(encoding="utf-8") as source:
            for row in csv.reader(line for line in source if not line.startswith("#")):
                name, kind, subtype, offset, size, *_ = [value.strip() for value in row]
                rows[name] = {
                    "kind": kind,
                    "subtype": subtype,
                    "offset": int(offset, 0),
                    "size": int(size, 0),
                }
        return rows

    def test_dual_ota_slots_and_data_partitions_fit_four_megabytes(self) -> None:
        rows = self.partition_rows()

        self.assertEqual(rows["ota_0"]["size"], 0x180000)
        self.assertEqual(rows["ota_1"]["size"], 0x180000)
        self.assertEqual(rows["otadata"]["subtype"], "ota")
        self.assertEqual(rows["bridge"]["offset"], 0x320000)
        self.assertEqual(rows["mirror"]["offset"], 0x324000)

        ordered = sorted(rows.items(), key=lambda item: item[1]["offset"])
        for (_, left), (_, right) in zip(ordered, ordered[1:]):
            self.assertLessEqual(left["offset"] + left["size"], right["offset"])
        self.assertLessEqual(
            max(value["offset"] + value["size"] for value in rows.values()),
            4 * 1024 * 1024,
        )

    def test_release_factory_images_match_flash_layout(self) -> None:
        workflow = (ROOT / ".github" / "workflows" / "release.yml").read_text(
            encoding="utf-8"
        )
        commands = re.findall(r"espflash save-image\b[^\n]*", workflow.replace("\\\n", ""))
        self.assertTrue(commands, "release workflow must build a factory image")
        for command in commands:
            with self.subTest(command=command):
                args = shlex.split(command)
                self.assertIn("--merge", args)
                for flag, value in {
                    "--flash-mode": "dio",
                    "--flash-freq": "80mhz",
                    "--flash-size": "4mb",
                    "--partition-table": "partitions/bridge.csv",
                    "--target-app-partition": "ota_0",
                }.items():
                    self.assertIn(flag, args)
                    self.assertEqual(args[args.index(flag) + 1], value)

        self.assertEqual(self.partition_rows()["ota_0"]["kind"], "app")


if __name__ == "__main__":
    unittest.main()
