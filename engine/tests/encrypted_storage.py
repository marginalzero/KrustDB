"""Exercise encrypted q files in both directions using local, independent processes."""

import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile


FIXTURES = Path(__file__).resolve().parent / "fixtures" / "encoded"
MARKER = "`krustdb_encrypted_fixture_pass"
OLD_KEY = '-36!(`:kek.key;"mypassword")'
NEW_KEY = '-36!(`:wrong.key;"mypassword")'
# More than two 128 KiB logical blocks. The range crosses the header and a
# block boundary, while the nested table exercises the symbol dictionary.
DATA = "til 49155"
TABLE = '([]id:1 2 3;n:(1 2;3 4 5;6 7);mixed:(1;`a;"xy"))'


def run(binary, cwd, *steps):
    # A single q expression stops on its first error. A parse or startup failure
    # cannot accidentally print the completion marker from a subsequent line.
    source = "{[] " + ";".join((*steps, MARKER)) + "}[]\n"
    process = subprocess.run(
        [str(binary), "-q"], cwd=cwd, input=source, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=60, check=False,
    )
    if process.returncode or MARKER not in process.stdout.splitlines():
        raise RuntimeError(f"{binary.name} failed in {cwd.name}\n{source}\n{process.stdout}\n{process.stderr}")


def require(expression):
    return f'if[not ({expression});\'`fixture]'


def exchange(writer, reader, directory):
    directory.mkdir()
    for key in ("kek.key", "wrong.key"):
        shutil.copyfile(FIXTURES / key, directory / key)
    run(writer, directory, OLD_KEY, f"v:{DATA}", f"t:{TABLE}",
        "`:plain set v", "(`:data;17;18;6) set v", "(`:rows/;17;18;6) set t")
    run(reader, directory,
        require('@[{get x;0b};`:data;{1b}]'),
        require('@[{get x;0b};`:rows/mixed;{1b}]'), NEW_KEY,
        require('@[{get x;0b};`:data;{1b}]'), OLD_KEY,
        require(f"(get `:data)~{DATA}"), require(f"(get `:rows/)~{TABLE}"),
        require("18=(-21!`:data)`algorithm"),
        require('(read1 (`:data;17;131072))~read1 (`:plain;17;131072)'),
        "v:get `:data", NEW_KEY, "(`:rotated;17;18;6) set v")
    run(writer, directory, OLD_KEY, require('@[{get x;0b};`:rotated;{1b}]'),
        require(f"(get `:data)~{DATA}"), NEW_KEY, require(f"(get `:rotated)~{DATA}"))
    print(f"PASS {writer.name} wrote, {reader.name} read and rotated, {writer.name} reopened")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--subject", required=True, type=Path, help="path to the KrustDB executable")
    parser.add_argument("--reference", type=Path, help="path to the licensed q executable")
    args = parser.parse_args()
    subject = args.subject.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="krustdb-encrypted-") as work:
        root = Path(work)
        if args.reference:
            reference = args.reference.resolve(strict=True)
            if reference.samefile(subject):
                parser.error("--reference must be independent of --subject")
            exchange(reference, subject, root / "reference-write")
            exchange(subject, reference, root / "subject-write")
        else:
            print("Single-engine key rotation and restart check")
            exchange(subject, subject, root / "subject-write")


if __name__ == "__main__":
    main()
