"""Copy the versioned history seeds into a working fuzz corpus."""

import argparse
from pathlib import Path
from shutil import copyfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    default_dir = Path(__file__).parent / "corpus" / "history_read_parity"
    parser.add_argument("directory", nargs="?", type=Path, default=default_dir)
    directory = parser.parse_args().directory
    directory.mkdir(parents=True, exist_ok=True)
    seeds = sorted((Path(__file__).parent / "seeds/history_read_parity").glob("*.bin"))
    for seed in seeds:
        copyfile(seed, directory / seed.stem)
    print(f"Copied {len(seeds)} named seeds to {directory}")


if __name__ == "__main__":
    main()
