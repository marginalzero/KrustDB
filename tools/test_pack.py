"""Check the numeric metadata produced by the ordinary archive importer."""
import hashlib
from pathlib import Path
import struct
import tempfile
import unittest

import pyarrow as pa
import pyarrow.parquet as pq

if __package__:
    from .pack import import_table
else:
    from pack import import_table


class StatisticsTests(unittest.TestCase):
    def test_extreme_values_in_mixed_partitions(self):
        lo = -(1 << 63)
        hi = (1 << 63) - 1
        columns = {
            "small": pa.array([0, 255, 7, 99, 37, 255, 0], pa.uint8()),
            "name": pa.array(["a", "b", "c", "", "a", "b", "c"]),
            "medium": pa.array([-32768, 3, 0, 1, -1, 32767, 2], pa.int16()),
            "large": pa.array([1 << 31, 3, 7, 0, (1 << 32) - 1, 1, 0], pa.uint32()),
            "wide": pa.array([hi, hi, hi, lo, lo, lo, hi], pa.int64()),
        }
        expected = bytearray(b"KrustStats1\n")
        for first in range(0, 7, 3):
            for column in columns.values():
                if pa.types.is_integer(column.type):
                    values = column.slice(first, 3).to_pylist()
                    expected.extend(struct.pack("<qq", min(values), max(values)))
                    expected.extend(sum(values).to_bytes(16, "little", signed=True))
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            source = path / "input.parquet"
            pq.write_table(pa.table(columns), source)
            for codec in ["zstd", "lz4"]:
                dest = path / codec
                import_table([source], dest, "events", 3, 2, compression=codec)
                self.assertEqual((dest / "columns").read_text().splitlines()[1], "3 3 1")
                digest = hashlib.sha256((dest / "columns").read_bytes() + expected).digest()
                self.assertEqual((dest / "statistics").read_bytes(), expected + digest)

    def test_text_only_and_out_of_range_integer(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory)
            source = path / "input.parquet"
            pq.write_table(pa.table({"s": ["a", "b"]}), source)
            import_table([source], path / "strings", "t", 4, 1)
            self.assertFalse((path / "strings/statistics").exists())
            pq.write_table(pa.table({"v": pa.array([1 << 63], pa.uint64())}), source)
            with self.assertRaisesRegex(ValueError, "outside signed 64-bit range"):
                import_table([source], path / "bad", "t", 4, 1)
            self.assertFalse((path / "bad").exists())


if __name__ == "__main__":
    unittest.main()
