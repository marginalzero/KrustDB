"""Import non-null integral and UTF-8 Parquet columns for the KrustDB scan reader.

Each data file is a q fixed-width vector, optionally in a kxzipped container.
Text uses a dictionary local to a part, with offsets and a byte vector.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile

import numpy as np
import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq

BLOCK = 1 << 20
NAME = re.compile(r"[a-zA-Z_][a-zA-Z0-9_]*")


def write_vector(path, tag, payload, codec, block_size=BLOCK):
    algorithm, level = {"zstd": (5, 1), "lz4_raw": (4, 0)}[codec.name]
    header = struct.pack("<4B12x", 254, 32, tag, 0)
    payload = memoryview(payload).cast("B")
    size = len(payload) + 16
    with path.open("xb") as out:
        if size < 4096:
            out.write(header)
            out.write(payload)
        else:
            out.write(b"kxzipped")
            entries = []
            for start in range(0, size, block_size):
                raw = header + payload[:block_size-16] if not start else payload[start-16:start-16+block_size]
                packed = codec.compress(raw)
                if len(packed) < len(raw):
                    entries.append((algorithm << 32) | len(packed))
                    out.write(packed)
                else:
                    entries.append(len(raw))
                    out.write(raw)
            out.write(struct.pack("<IBB2xQQQ", 3, algorithm, level, size, out.tell(), block_size))
            out.write(struct.pack(f"<{len(entries)+1}Q", *entries, len(entries)))
        out.flush()
        os.fsync(out.fileno())


def integer_statistics(values, lo, hi):
    # At most one million signed integers per partition. The high and
    # low halves each fit in an int64 reduction, including at the limits.
    if values.dtype.itemsize < 8:
        total = int(values.sum(dtype=np.int64))
    else:
        halves = values.view("<u4").reshape(-1, 2)
        low = int(halves[:, 0].sum(dtype=np.int64))
        high = int(halves[:, 1].view("<i4").sum(dtype=np.int64))
        total = (high << 32) + low
    return struct.pack("<qq", lo, hi) + total.to_bytes(16, "little", signed=True)


def number(path, column, codec, block_size=BLOCK, statistics=False):
    bounds = pc.min_max(column).as_py()
    lo, hi = bounds["min"], bounds["max"]
    for tag, dtype in [(4, "u1"), (5, "<i2"), (6, "<i4"), (7, "<i8")]:
        limits = np.iinfo(dtype)
        if limits.min <= lo and hi <= limits.max:
            values = column.to_numpy().astype(dtype, copy=False)
            write_vector(path, tag, values, codec, block_size)
            return integer_statistics(values, lo, hi) if statistics else b""
    raise ValueError("value outside signed 64-bit range")


def save_part(root, index, column, text, indexed=False, compression="zstd"):
    if column.null_count:
        raise ValueError("nullable input is unsupported")
    codec = pa.Codec("lz4_raw") if compression == "lz4" else pa.Codec("zstd", compression_level=1)
    target = root / str(index)
    block = 1 << 16 if indexed else BLOCK
    if not text:
        return number(target, column, codec, block, statistics=True)
    encoded = pc.dictionary_encode(column)
    dictionary = encoded.dictionary
    if pa.types.is_binary(dictionary.type):
        dictionary = pc.cast(dictionary, pa.string())
    ids = encoded.indices
    if indexed and len(dictionary) > 1:
        # Co-locate common prefixes within compression and filter blocks.
        # A small unsorted partition would prevent ordered scans of the
        # whole column. Remap only the local IDs, keeping rows in place.
        order = pc.sort_indices(dictionary)
        remap = np.empty(len(dictionary), dtype=np.int32)
        remap[order.to_numpy()] = np.arange(len(dictionary), dtype=np.int32)
        ids = pa.array(remap[ids.to_numpy()])
        dictionary = pc.take(dictionary, order)
    number(target, ids, codec, block)
    _, offsets, data = dictionary.buffers()
    start = dictionary.offset * 4
    limits = np.frombuffer(offsets, dtype="<i4", count=len(dictionary) + 1, offset=start)
    base, end = map(int, (limits[0], limits[-1]))
    write_vector(target.with_suffix(".off"), 6, limits - base if base else limits, codec, block)
    # Match the substring filter's block size to bound read amplification.
    write_vector(target.with_suffix(".str"), 4, memoryview(data or b"")[base:end], codec,
                 (1 << 14) if indexed else BLOCK)
    return b""


def import_table(paths, dest, name, batch_size, workers, indexer=None, compression="zstd"):
    if compression not in ("zstd", "lz4"):
        raise ValueError("compression must be zstd or lz4")
    if not paths or not 1 <= batch_size <= 1_000_000 or not 1 <= workers <= 32:
        raise ValueError("need input paths, batch size 1..1000000 and 1..32 workers")
    if not NAME.fullmatch(name) or dest.exists() or dest.is_symlink():
        raise ValueError("use a valid relation name and a new output directory")
    schema = pq.ParquetFile(paths[0], pre_buffer=False).schema_arrow
    if not 1 <= len(schema) <= 4096:
        raise ValueError("expected 1 to 4096 columns")
    if len(set(n.lower() for n in schema.names)) != len(schema) or not all(NAME.fullmatch(n) for n in schema.names):
        raise ValueError("expected unique, simple column names")
    kinds = []
    for field in schema:
        if pa.types.is_binary(field.type) or pa.types.is_string(field.type):
            kinds.append("text")
        elif pa.types.is_integer(field.type):
            kinds.append("long")
        else:
            raise ValueError(f"unsupported field {field}")
    dest.parent.mkdir(parents=True, exist_ok=True)
    stage = Path(tempfile.mkdtemp(prefix=".columns-", dir=dest.parent))
    counts = []
    stats = bytearray(b"KrustStats1\n")
    try:
        with ThreadPoolExecutor(max_workers=workers) as executor:
            for path in paths:
                file = pq.ParquetFile(path, pre_buffer=False)
                if file.schema_arrow != schema:
                    raise ValueError(f"schema mismatch in {path}")
                for batch in file.iter_batches(batch_size=batch_size):
                    if not batch.num_rows:
                        continue
                    if len(counts) >= 4096:
                        raise ValueError("archive exceeds 4096 partitions")
                    part = stage / str(len(counts))
                    part.mkdir()
                    jobs = [executor.submit(save_part, part, i, col, kinds[i] == "text", indexer is not None, compression)
                            for i, col in enumerate(batch.columns)]
                    for job in jobs:
                        stats.extend(job.result())
                    counts.append(batch.num_rows)
                    print(f"part {len(counts)}: {sum(counts)} rows", flush=True)
        if not counts:
            raise ValueError("empty input")
        with (stage / "columns").open("x") as manifest:
            print("KrustColumns1", name, file=manifest)
            print(*counts, file=manifest)
            for field, kind in zip(schema, kinds):
                print(field.name, kind, file=manifest)
            manifest.flush()
            os.fsync(manifest.fileno())
        if "long" in kinds:
            digest = hashlib.sha256((stage / "columns").read_bytes())
            digest.update(stats)
            with (stage / "statistics").open("xb") as out:
                out.write(stats)
                out.write(digest.digest())
                out.flush()
                os.fsync(out.fileno())
        if indexer is not None:
            del batch
            pa.default_memory_pool().release_unused()
            subprocess.run([Path(indexer).resolve(), "--index-archive", stage], check=True)
        stage.rename(dest)
    finally:
        if stage.exists():
            shutil.rmtree(stage)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--table", default="hits")
    parser.add_argument("--batch", type=int, default=1_000_000)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--compression", choices=("zstd", "lz4"), default="zstd",
                        help="vector compression, zstd for compact storage or lz4 for fast decoding")
    parser.add_argument("--index-with", type=Path, metavar="KRUSTDB",
                        help="build optional scan indexes with this SQL-enabled binary before publishing")
    parser.add_argument("paths", type=Path, nargs="+")
    args = parser.parse_args()
    if not 0 < args.batch <= 1_000_000 or not 0 < args.workers <= 32:
        parser.error("batch must be 1..1000000 and workers must be 1..32")
    import_table(args.paths, args.out, args.table, args.batch, args.workers, args.index_with, args.compression)
