"""The gamma add-on of a simulation seed: the exact gamma-mint keys that the seed's gamma pairs need.

A subnet's SubnetGammaEmission lists the target subnets its gamma emission goes to. Minting that
gamma reads, for each source -> target pair, items the seed does not hold (subtensor
pallets/subtensor/src/subnets/gamma.rs: mint_gamma_emission, the share, credit_gamma,
insert_gamma_deposit). Their key layouts (pallets/subtensor/src/lib.rs):
  GammaDeposits        double map: target netuid (Identity), the source's owner hotkey (Blake2_128Concat)
  ColdkeyGammaHotkeys  double map: target netuid (Identity), the source's owner coldkey (Blake2_128Concat)
  Owner                map: the source's owner hotkey (Blake2_128Concat)
The owner hotkey and coldkey of a source are SubnetOwnerHotkey and SubnetOwner in the seed.

The one-block replay (the next values) does not need these keys; a simulation over many blocks does,
or its gamma credits would run on absent deposits, unlike the chain. The loop reads them in one post
at the seed's own block hash and merges them into the simulation's copy of the seed.
The keys hold account ids: nothing here prints a key or a value.
"""
import hashlib

import seeder


class BadAddon(ValueError):
    """A seed value or a node answer that the add-on cannot use."""


def _b2c(b):
    return hashlib.blake2b(b, digest_size=16).digest() + b


def _compact(b, i):
    m = b[i] & 3
    if m == 0:
        return b[i] >> 2, i + 1
    if m == 1:
        return int.from_bytes(b[i:i + 2], "little") >> 2, i + 2
    if m == 2:
        return int.from_bytes(b[i:i + 4], "little") >> 2, i + 4
    raise BadAddon("a compact length too big for a gamma target list")


def _by_netuid(kv, item):
    p = "0x" + seeder.prefix("SubtensorModule", item).hex()
    return {int.from_bytes(bytes.fromhex(k[len(p):]), "little"): v for k, v in kv.items()
            if k.startswith(p) and len(k) == len(p) + 4}


def derive_keys(seed):
    """The sorted, distinct add-on keys (0x-hex) for every source -> target pair the seed holds."""
    kv = seed["kv"]
    targets_of = {}
    for n, v in _by_netuid(kv, "SubnetGammaEmission").items():
        if v is None:
            continue
        b = bytes.fromhex(v[2:])
        count, i = _compact(b, 0)
        targets = []
        for _ in range(count):
            targets.append(int.from_bytes(b[i:i + 2], "little"))  # (target netuid u16, parts u64)
            i += 10
        if i != len(b):
            raise BadAddon(f"SubnetGammaEmission[{n}] does not parse as a list of (netuid, parts)")
        if targets:
            targets_of[n] = targets
    hot_of, cold_of = _by_netuid(kv, "SubnetOwnerHotkey"), _by_netuid(kv, "SubnetOwner")
    owner, deposits, coldkeys = (seeder.prefix("SubtensorModule", item)
                                 for item in ("Owner", "GammaDeposits", "ColdkeyGammaHotkeys"))
    keys = set()
    for source, targets in targets_of.items():
        hot = bytes.fromhex((hot_of.get(source) or "0x")[2:])
        cold = bytes.fromhex((cold_of.get(source) or "0x")[2:])
        if len(hot) != 32 or len(cold) != 32:
            raise BadAddon(f"subnet {source} has a gamma target but no 32-byte owner hotkey and coldkey")
        keys.add(owner + _b2c(hot))
        for t in targets:
            tb = t.to_bytes(2, "little")
            keys.add(deposits + tb + _b2c(hot))
            keys.add(coldkeys + tb + _b2c(cold))
    return sorted("0x" + k.hex() for k in keys)


def read(rpc, seed, keys):
    """{key: value or None} for the keys, in ONE post at the seed's block hash."""
    head = seed["hash"]
    res = rpc.batch([("state_queryStorageAt", [list(keys), head])])[0]
    if not (isinstance(res, list) and len(res) == 1 and isinstance(res[0], dict) and res[0].get("block") == head):
        raise BadAddon("the answer does not name the seed's block hash")
    got = {}
    for pair in res[0].get("changes") or []:
        if not (isinstance(pair, list) and len(pair) == 2) or pair[0] in got:
            raise BadAddon("a malformed or repeated change in the answer")
        k, v = pair
        if v is not None and not (isinstance(v, str) and seeder.verify.HEX_VALUE.match(v)):
            raise BadAddon("a value in the answer is not hex")
        got[k] = v
    if set(got) != set(keys):
        raise BadAddon(f"the answer holds {len(set(got) & set(keys))} of the {len(keys)} keys asked for")
    return got


def merged(seed, addon):
    """A copy of the seed whose kv also holds the add-on keys."""
    out = dict(seed)
    out["kv"] = {**seed["kv"], **addon}
    return out
