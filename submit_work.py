"""Coldev Raw40 commitment protocol, with SDK compatibility and readback.

No wallet or SDK is loaded in --dry-run. Live execution signs a transaction.
The upstream script is retained in tools/upstream_submit_work.py for review.
"""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys


def prepare(root, args):
    if not re.fullmatch(r"[0-9a-f]{40}", args.hash):
        raise ValueError("Hash must be the full 40-character lowercase hexadecimal Git commit")
    head = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"], text=True).strip()
    if head != args.hash:
        raise ValueError("Hash does not match this checkout's HEAD")
    if subprocess.check_output(["git", "-C", str(root), "status", "--porcelain"], text=True).strip():
        raise ValueError("Commit the final files first; working tree must be clean")
    config = json.loads((root / "coldev.json").read_text())
    public = args.wallet_path / args.wallet / "hotkeys" / (args.hotkey + "pub.txt")
    address = json.loads(public.read_text()).get("ss58Address")
    if not address or address not in config.get("hotkeys", []):
        raise ValueError("Wallet's public hotkey is not in this commit's coldev.json")
    return {"wallet": args.wallet, "hotkey_name": args.hotkey, "hotkey": address,
            "netuid": args.netuid, "network": args.network, "hash": args.hash,
            "payload_type": "Raw40", "deadline_block": args.deadline,
            "wait_for_finalization": True, "dry_run": args.dry_run}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wallet")
    parser.add_argument("hotkey")
    parser.add_argument("hash")
    parser.add_argument("--netuid", type=int, default=72)
    parser.add_argument("--network", default="finney")
    parser.add_argument("--deadline", type=int, default=9680000)
    parser.add_argument("--wallet-path", type=Path, default=Path.home() / ".bittensor" / "wallets")
    parser.add_argument("--dry-run", action="store_true", help="Offline validation only; no SDK, wallet unlock, signing or RPC")
    args = parser.parse_args(argv)
    if args.netuid < 1 or args.netuid > 65535 or args.deadline < 1:
        parser.error("Invalid subnet or deadline")
    root = Path(__file__).resolve().parent
    try:
        plan = prepare(root, args)
        print(json.dumps(plan, indent=2), flush=True)
        if args.dry_run:
            return 0
        import bittensor as bt
        from bittensor.core.extrinsics.serving import publish_metadata

        wallet = bt.Wallet(name=args.wallet, hotkey=args.hotkey, path=str(args.wallet_path))
        if wallet.hotkey.ss58_address != plan["hotkey"]:
            raise ValueError("Private key does not match public hotkey metadata")
        with bt.Subtensor(network=args.network) as st:
            block = st.get_current_block()
            if block >= args.deadline:
                raise ValueError(f"Deadline reached at block {block}; no commitment sent")
            if not st.is_hotkey_registered(hotkey_ss58=plan["hotkey"], netuid=args.netuid):
                raise ValueError("Hotkey is not registered on this subnet; no commitment sent")
            # SDK 9.12.2's set_commitment alias lacks wait_for_* keywords.
            # Use its underlying publisher with explicit finalization waiting.
            success = publish_metadata(subtensor=st, wallet=wallet, netuid=args.netuid,
                data_type="Raw40", data=args.hash.encode("ascii"),
                wait_for_inclusion=True, wait_for_finalization=True, period=32)
            if not success:
                raise RuntimeError("Publisher did not report success; inspect the chain before retrying")
            uid = st.get_uid_for_hotkey_on_subnet(hotkey_ss58=plan["hotkey"], netuid=args.netuid)
            recorded = st.get_commitment(netuid=args.netuid, uid=uid)
            if recorded != args.hash:
                raise RuntimeError("Finalized readback differs; inspect the chain before retrying")
            registration = st.substrate.query(module="Commitments", storage_function="CommitmentOf",
                params=[args.netuid, plan["hotkey"]]).value
            committed_at = int(registration["block"])
            if committed_at >= args.deadline:
                raise RuntimeError(f"Commitment finalized but was included too late, at {committed_at}")
            print(json.dumps({"finalized": True, "readback_matches": True,
                              "commitment_block": committed_at, "hash": recorded}))
        return 0
    except Exception as error:
        print(f"Submission failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
