"""Keep what is not public out of the files and commit messages of this repository.

`check-public.py --hash "Some Name"` prints the line to add below for a name that must not appear.
"""

import hashlib
import re
import subprocess
import sys
import tomllib
from pathlib import Path

# Labels, and places that exist on one machine only.
LABELS = re.compile(
    r"""\bADR-\d{4}\b | \bM\d-T\d{2}\b | \bQ\d{2,4}\b | \b[Tt]icket\ \#?\d{2,} | \b[IT][0-3]/[IT][0-3]\b
      | \.scratch/ | \bcoding-agent/ | /Users/(?!you\b|me\b|x\b)\w+ | \btail[0-9a-f]{6}\.ts\.net\b""",
    re.VERBOSE,
)
# Names, as the start of the SHA-256 of their letters and digits in lower case: a list of them
# here would be what it is against.
NAMES = {
    "65be477283df86fc",  # "Sample Rival", for the check of this check
    "0380db97ec507816",
    "21e5f89a6975f501",
    "26ae1a253561b82f",
    "3c38aafb0579dafe",
    "3f584baa09d4137b",
    "5394dd39da24db23",
    "546cf27bd3d20c26",
    "59bc772979c50f3f",
    "6272da2c8504e1b2",
    "68a32dd6b2c35412",
    "6accd937d574615b",
    "78193ef266c1e3c2",
    "79d51394bd7e8dbf",
    "9fb3aae2de6d5d93",
    "a94553a978a53f0d",
    "ab6b4844279d6b3d",
    "c6de3c105315372c",
    "d40fe73ab6259b67",
    "dd0ff16cf0a100cd",
    "e0c924608fdcda85",
    "f063ff9f0c5ba70e",
    "f36569b43ab9dbcb",
    "f72ae0c9ef66c9b2",
    "fc5d59d6913ddf04",
}
WORD = re.compile(r"[A-Za-z][a-z]*[0-9]*|[0-9]+")
SKIPPED = ("vendor/", "Cargo.lock", "LICENSE", "scripts/check-public.py")


def hashed(name: str) -> str:
    return hashlib.sha256(name.encode()).hexdigest()[:16]


def found(text: str):
    """What does not belong in it, with its line."""
    for number, line in enumerate(text.splitlines(), 1):
        for label in LABELS.finditer(line):
            yield number, label[0]
        # `FirstLast`, `first-last` and `First Last` are one name.
        words = [word.lower() for word in WORD.findall(line)]
        whole = [word.lower() for word in re.findall(r"[A-Za-z0-9]+", line)]
        pairs = ["".join(pair) for pair in zip(words, words[1:])]
        for name in {*words, *whole, *pairs}:
            if hashed(name) in NAMES:
                yield number, name


def used() -> set[str]:
    """Packages that a crate here uses directly. Code cannot do that without their names."""
    crates = [tomllib.loads(path.read_text()) for path in Path("crates").glob("*/Cargo.toml")]
    return {name for crate in crates for name in crate.get("dependencies", {})}


def git(*args: str) -> str:
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def main() -> int:
    if sys.argv[1:2] == ["--hash"]:
        print(f'    "{hashed(re.sub("[^a-z0-9]", "", sys.argv[2].lower()))}",')
        return 0
    for sample in ["SampleRival", "sample-rival/x", "as Sample Rival does", "see ADR" + "-0001"]:
        assert list(found(sample)), sample
    assert not list(found("a sample of rivals, ticket 7"))
    bad = 0
    dependencies = used()
    # New files count too, so that it also works before a commit.
    for path in git("ls-files", "--cached", "--others", "--exclude-standard").splitlines():
        if path.startswith(SKIPPED) or not Path(path).is_file():
            continue
        try:
            text = Path(path).read_text()
        except UnicodeDecodeError:
            continue
        in_code = path.endswith((".rs", "/Cargo.toml"))
        for number, what in [*found(path), *found(text)]:
            if in_code and what in dependencies:
                continue
            print(f"{path}:{number}: {what}")
            bad += 1
    for commit in git("log", "--format=%h%x00%B%x01").split("\x01"):
        name, _, message = commit.strip().partition("\0")
        for _, what in found(message):
            print(f"commit {name}: {what}")
            bad += 1
    if bad:
        print(f"{bad} places name something that is not public", file=sys.stderr)
    return min(bad, 1)


if __name__ == "__main__":
    sys.exit(main())
