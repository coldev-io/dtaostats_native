"""Offline submission checks. This script never opens a wallet or sends a transaction."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

LICENSE_SHA256 = "c96a508091d480a7516e2c7e711cd9c1aca1cc3f23e217a6003cca945682e0c9"
ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"


def public_key(address):
    value = 0
    for char in address:
        value = value * 58 + ALPHABET.index(char)
    raw = value.to_bytes((value.bit_length() + 7) // 8, "big")
    raw = b"\x00" * (len(address) - len(address.lstrip("1"))) + raw
    if len(raw) != 35 or raw[0] != 42:
        raise ValueError("Expected a Bittensor SS58-format-42 public address")
    expected = hashlib.blake2b(b"SS58PRE" + raw[:-2], digest_size=64).digest()[:2]
    if expected != raw[-2:]:
        raise ValueError("Invalid SS58 checksum")
    return raw[1:33]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--allow-dirty", action="store_true", help="Inspect before committing; this does not produce a final submission hash")
    args = parser.parse_args(argv)
    root = Path(__file__).resolve().parents[1]
    def git(*args):
        return subprocess.check_output(["git", "-C", str(root), *args], text=True).strip()
    try:
        if hashlib.sha256((root / "LICENSE").read_bytes()).hexdigest() != LICENSE_SHA256:
            raise ValueError("Upstream LICENSE changed")
        config = json.loads((root / "coldev.json").read_text())
        hotkeys = config.get("hotkeys")
        if not isinstance(hotkeys, list) or not hotkeys or len(set(hotkeys)) != len(hotkeys):
            raise ValueError("coldev.json needs unique public hotkeys")
        for hotkey in hotkeys:
            public_key(hotkey)
        status = git("status", "--porcelain")
        if status and not args.allow_dirty:
            raise ValueError("Working tree is not clean. Commit the final files first, then rerun preflight.")
        result = {"repository": root.name, "license": "unchanged MIT-0", "hotkeys": hotkeys,
                  "working_tree_clean": not bool(status), "deadline_block": 9680000,
                  "commit": git("rev-parse", "HEAD") if not status else None,
                  "chain_submission_performed": False,
                  "remaining_checks": ["Hotkey currently registered on SN72", "Commitment finalized before deadline",
                                       "On-chain commitment matches this exact Git hash", "After on-chain commitment, publish PR no later than 24h after deadline; keep PR unchanged"]}
        print(json.dumps(result, indent=2))
        return 0
    except (ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f"Preflight failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
