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
import time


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


def decode_commitment(registration):
    """Strictly read the Raw40 payload from either SDK storage result shape."""
    registration = getattr(registration, "value", registration)
    fields = registration["info"]["fields"]
    if len(fields) != 1 or len(fields[0]) != 1 or set(fields[0][0]) != {"Raw40"}:
        raise ValueError("Expected exactly one Raw40 commitment field")
    payload = fields[0][0]["Raw40"]
    if len(payload) == 1 and isinstance(payload[0], (bytes, list, tuple)):
        payload = payload[0]
    raw = bytes(payload)
    if len(raw) != 40:
        raise ValueError("Expected exactly 40 commitment bytes")
    recorded = raw.decode("ascii")
    if not re.fullmatch(r"[0-9a-f]{40}", recorded):
        raise ValueError("Commitment is not a full lowercase Git hash")
    return int(registration["block"]), recorded


def verify_finalized(substrate, netuid, hotkey, expected, attempts=20):
    # Public RPC endpoints can briefly serve a finalized head behind the
    # transaction receipt. Retry reads only; never resubmit a signed transaction.
    observed = None
    for attempt in range(attempts):
        finalized_hash = substrate.get_chain_finalised_head()
        registration = substrate.query(module="Commitments", storage_function="CommitmentOf",
            params=[netuid, hotkey], block_hash=finalized_hash)
        if getattr(registration, "value", registration) is not None:
            committed_at, recorded = decode_commitment(registration)
            observed = {"commitment_block": committed_at, "hash": recorded,
                        "finalized_head_hash": finalized_hash}
            if recorded == expected:
                return observed
        if attempt + 1 < attempts:
            time.sleep(3)
    raise RuntimeError(f"Finalized readback differs; inspect the chain before retrying: {observed}")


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
            # get_commitment() first downloads a metagraph using a legacy runtime
            # API incompatible with runtime 498's NetUid wrapper. Query storage
            # directly at the finalized head, and accept plain or ScaleObj results.
            receipt = verify_finalized(st.substrate, args.netuid, plan["hotkey"], args.hash)
            committed_at = receipt["commitment_block"]
            if committed_at >= args.deadline:
                raise RuntimeError(f"Commitment finalized but was included too late, at {committed_at}")
            print(json.dumps({"finalized": True, "readback_matches": True,
                              **receipt}))
        return 0
    except Exception as error:
        print(f"Submission failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
