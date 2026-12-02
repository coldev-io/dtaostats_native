import bittensor as bt
import argparse
import sys
import json

HASH_LENGTH = 40

if __name__ == '__main__':
    parser = argparse.ArgumentParser(
            description="Coldev work commitment")
    parser.add_argument("wallet",
            help="Wallet name")
    parser.add_argument("hotkey",
            help="Hotkey name")
    parser.add_argument("hash",
            help="Git hash to commit")
    parser.add_argument("--netuid", type=int, default=72,
            help="Netuid")
    parser.add_argument("--network", default="finney", help="Subtensor network")
    args = parser.parse_args()

    if len(args.hash) != 40:
        print(f"Hash to commit should be {HASH_LENGTH} long")
        sys.exit()

    w = bt.Wallet(args.wallet, hotkey=args.hotkey)
    with open("coldev.json", "r") as f:
        cfg = json.load(f)
    if w.hotkey.ss58_address not in cfg['hotkeys']:
        print("Please make sure the hotkey you commit to is whitelisted in coldev.json")
        sys.exit()

    st = bt.Subtensor(args.network)

    print(f"Committing '{args.hash}' for hotkey {w.hotkey.ss58_address} around block {st.block}")
    response = st.set_commitment(w, args.netuid, args.hash,
            wait_for_inclusion=True, wait_for_finalization=False)
    print(f"Result: {response}")
