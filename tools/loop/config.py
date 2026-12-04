"""Settings of the block loop, all in this one file.

Every setting and every modelling choice has a default below and can be changed by an environment
variable of the same name. An empty value, or one of spaces only, counts as unset: the default
applies. (docker compose passes a name set to nothing in the shell or in an .env file, NAME=, as an
empty value.)

  NODE_URL             the node to follow. Default: the local node on loopback, port 9944.
                       Forms: host:port (0:9944, 127.0.0.1:9944, node:9944), read as http; or a
                       full http, https, ws or wss address. A node answers JSON-RPC over HTTP and
                       websockets on the same port, so ws is read as http and wss as https on
                       that port. The host 0 or 0.0.0.0 (a listen address) means this machine,
                       127.0.0.1.
  REQUEST_SPACING      seconds between two HTTP posts to the node. Default 0. A known public
                       endpoint (any host under PUBLIC_DOMAIN) gets at least
                       PUBLIC_SPACING_FLOOR seconds whatever this says; a lower value is raised and
                       one WARN line says so. Loopback, private addresses and local names such as
                       host.docker.internal or a compose service name use the value as given.
  RETENTION_BLOCKS     how many block-numbered files to keep. Default 7200 (one day of blocks).
  HORIZONS             the simulation horizons in blocks, strictly increasing. Default
                       7200,50400,201600 (1, 7 and 28 days).
  OUT_DIR              where every file the loop writes goes, temp files included. Default /data
                       (the volume of the container).
  BIN                  the native replay binary.
  SIM_CMD              the simulation. Empty (the default) = THE FORECAST: tools/loop/forecast.py runs
                       "<BIN> simulate" once per sell scenario from the same seed (miners_hold =
                       --scenario root, miners_sell = --scenario root-miner) with the fast engine at
                       FORECAST_STEP, and merges the two into one result. "off" = never start a
                       simulation. Any other value = that command prefix, given the arguments a
                       simulate command takes, with --scenario none (one run, no forecast group
                       names; for tests and checks).
  FORECAST_STEP        the forecast's step in blocks. Default 360: the fast engine (--engine fast
                       --step 360), both scenarios in about 60 s on one core. 1 = the exact engine
                       (the runtime's whole block hook every block; one scenario of four weeks took
                       1 h 46 min on one core): the verify mode.
  SIM_MAX_SECONDS      the wall-clock limit of one simulation run: a run still going after this many
                       seconds is stopped and counts as failed. Default 21600 (6 hours).
  POLL_SECONDS         seconds between two reads of the finalized head. Default 3.
  MAX_CALLS_PER_BLOCK  HTTP posts allowed for one block; reaching it skips that block. Default 10.
  CATCHUP_MAX_BLOCKS   when the new finalized head is at most this many blocks past the last block
                       read, every block in between is read and written, in order, each at its own
                       hash; further behind, the loop jumps to the head with one WARN line naming the
                       missed blocks. Default 100: up to 99 missed blocks, then the head. 0 and 1
                       act the same: a missed block always means a jump (the next block is never a
                       catch-up).
  BATCH_REQUESTS       JSON-RPC requests in one HTTP post at most. Default 32.
  LOG_LEVEL            DEBUG, INFO, WARN or ERROR. Default INFO: one line per block plus warnings.
  MAX_BLOCKS           exit cleanly after writing this many block files. Default 0 = no limit.
  MAX_CALLS            a cap on the HTTP posts of the whole run, every post counted. The loop never
                       sends a post past it: when the next reads would pass it, it stops before
                       sending them. Default 0 = no limit.
  ALPHA_OUT, ALPHA_HELD, ALPHA_BURNED, ROOT_PROP, BURN_PCT, YIELD_BASE, ROOT_SELL, MINER_SELL
                       the Python program's eight modelling choices, with its names, values and
                       defaults (CHOICES below). The first five pick how the legacy keys alpha_out,
                       alpha_held, alpha_burned, root_prop and burnpct are counted, and every key made
                       from them (legacy.py), five observed keys included: alpha_held_rao, eq_price,
                       low_ratio_pct, liq_ratio_pct and alpha_burned_pct, as in the Python program.
                       No other observed key follows them: the rest are the chain's own numbers
                       (alpha_out_rao, alpha_out_unburned, alpha_burned_counter, root_prop_stored and
                       burn_share among them) or null. YIELD_BASE changes no key of this file: the
                       Python program uses it for its CSV yield columns. ROOT_SELL and MINER_SELL pick
                       the forecast value of yield_4wpct, as in the Python program: all and all (the
                       defaults) take sim.miners_sell's 4-week est_yield_pct; all and none take
                       sim.miners_hold's 4-week net_yield_pct; none and none leave it null (the
                       forecast runs no scenario without a sale). All eight are recorded in
                       meta.choices. A value not listed stops the start, and so does ROOT_SELL=none
                       with MINER_SELL=all, as in the Python program.
loop.py also takes --max-blocks N, --max-calls N, --no-sim (= SIM_CMD off: no simulation and no
read for it) and one option per choice (--alpha-out VALUE ... --miner-sell VALUE); a flag wins over
the environment.
"""
import dataclasses
import os
import shlex
import sys
import urllib.parse

# The forecast (SIM_CMD empty): both sell scenarios of one update, one result (forecast.py).
FORECAST_PY = os.path.join(os.path.dirname(os.path.abspath(__file__)), "forecast.py")

# The local node on loopback: the one deploy default, and the only node address in this repository.
DEFAULT_NODE_URL = "http://127.0.0.1:9944"

# Known public endpoints: every host under the main network's public domain (its entrypoint, its
# archive host and any other), matched by suffix, so that this repository names no node host. This
# only ever slows the loop down; it is never a default. The repository test that bans public node
# names everywhere allows this one line, here, and nothing else.
PUBLIC_DOMAIN = "opentensor.ai"
PUBLIC_SPACING_FLOOR = 2.0

DEFAULTS = {
    "NODE_URL": DEFAULT_NODE_URL,
    "REQUEST_SPACING": "0",
    "RETENTION_BLOCKS": "7200",
    "HORIZONS": "7200,50400,201600",
    "OUT_DIR": "/data",
    "BIN": "/usr/local/bin/dtaostats-native-s3",
    "SIM_CMD": "",
    "FORECAST_STEP": "360",
    "SIM_MAX_SECONDS": "21600",
    "POLL_SECONDS": "3",
    "MAX_CALLS_PER_BLOCK": "10",
    "CATCHUP_MAX_BLOCKS": "100",
    "BATCH_REQUESTS": "32",
    "LOG_LEVEL": "INFO",
    "MAX_BLOCKS": "0",
    "MAX_CALLS": "0",
}
LOG_LEVELS = ("DEBUG", "INFO", "WARN", "ERROR")
# The modelling choices, as the Python program defines them (its dtaostats/choices.py OPTIONS): setting ->
# (allowed values, default), in its order. "site" is today's site definition; the other value is the chain's
# own number. ALPHA_OUT defaults to the chain's: the site's patch counts the chain's own correction twice.
CHOICES = {
    "ALPHA_OUT": (("chain", "site"), "chain"),
    "ALPHA_HELD": (("site", "unburned"), "site"),
    "ALPHA_BURNED": (("site", "counter"), "site"),
    "ROOT_PROP": (("site", "stored"), "site"),
    "BURN_PCT": (("site", "slot"), "site"),
    "YIELD_BASE": (("site", "stake"), "site"),
    "ROOT_SELL": (("all", "none"), "all"),
    "MINER_SELL": (("all", "none"), "all"),
}
DEFAULT_CHOICES = tuple((name, default) for name, (_, default) in CHOICES.items())
# The Python program's line for the one pair of selling choices it has no forecast scenario for.
REFUSED_SELL = "ROOT_SELL=none with MINER_SELL=all has no forecast scenario; use all/all, all/none or none/none"


class ConfigError(ValueError):
    """A setting that cannot be used; the loop stops at start and names it."""


@dataclasses.dataclass(frozen=True)
class Config:
    node_url: str
    request_spacing: float  # the spacing in force, after the public-host floor
    retention_blocks: int
    horizons: tuple
    out_dir: str
    bin: str
    sim_cmd: tuple  # the command prefix; empty tuple = no simulation
    poll_seconds: float
    max_calls_per_block: int
    batch_requests: int
    log_level: str
    max_blocks: int = 0
    max_calls: int = 0
    catchup_max_blocks: int = 100
    sim_max_seconds: int = 21600
    forecast_step: int = 360  # FORECAST_STEP: the forecast's step (1 = the exact engine)
    forecast: bool = False  # True when SIM_CMD is empty: the simulation is the two-scenario forecast
    warnings: tuple = ()  # WARN lines the loop prints once at start
    choices: tuple = DEFAULT_CHOICES  # ((setting, value), ...) in CHOICES order

    @property
    def chosen(self):
        """The modelling choices as {setting: value}, in CHOICES order."""
        return dict(self.choices)


def url_host(url):
    """The host name of a URL, lower case, without a trailing dot; '' when there is none."""
    host = urllib.parse.urlsplit(url).hostname or ""
    return host.rstrip(".").lower()


def redact(url):
    """The node URL as logged: scheme, host, port and path; no user, password, query or fragment."""
    u = urllib.parse.urlsplit(url)
    host = u.hostname or ""
    if ":" in host:
        host = f"[{host}]"
    try:
        port = u.port
    except ValueError:  # not a number: shown as given
        port = u.netloc.rpartition("@")[2].rpartition("]")[2].rpartition(":")[2]
    if port:
        host += f":{port}"
    return urllib.parse.urlunsplit((u.scheme, host, u.path, "", ""))


# NODE_URL forms (node_url below): the scheme a websocket address stands for on the same port, and
# the listen-all hosts that mean this machine.
WS_SCHEMES = {"ws": "http", "wss": "https"}
ANY_HOSTS = ("0", "0.0.0.0")
LOOPBACK = "127.0.0.1"


def node_url(raw):
    """The URL the loop posts to, from a NODE_URL in any accepted form (see the top of this file);
    raises ConfigError naming the forms."""
    text = raw.strip()
    forms = "give host:port (for example 0:9944 or 127.0.0.1:9944) or an http, https, ws or wss address"
    if not text or any(c.isspace() for c in text):
        raise ConfigError(f"NODE_URL={text!r} is not a node address: {forms}")
    bare = "://" not in text
    if bare:
        # host:port with no scheme: http. urlsplit would take "node:9944" as scheme "node".
        netloc, slash, path = text.partition("/")
        text = urllib.parse.urlunsplit(("http", netloc, slash + path, "", ""))
    try:
        parts = urllib.parse.urlsplit(text)
    except ValueError as e:  # not shown: a URL that does not parse cannot be redacted
        raise ConfigError(f"NODE_URL does not parse as a URL ({e}): {forms}") from None
    scheme = parts.scheme.lower()
    scheme = WS_SCHEMES.get(scheme, scheme)
    try:
        port = parts.port
    except ValueError:
        raise ConfigError(f"NODE_URL={redact(text)!r} has a port that is not a number from 0 to 65535: {forms}")
    if bare and port is None:
        raise ConfigError(f"NODE_URL={redact(text).split('//', 1)[1]!r} has no scheme and no port: {forms}")
    if scheme not in ("http", "https") or not parts.hostname:
        raise ConfigError(f"NODE_URL={redact(text)!r} is not a node address: {forms}")
    host = LOOPBACK if parts.hostname in ANY_HOSTS else parts.hostname
    if ":" in host:
        host = f"[{host}]"
    user = parts.netloc.rpartition("@")[0]
    netloc = (user + "@" if user else "") + host + ("" if port is None else f":{port}")
    return urllib.parse.urlunsplit((scheme, netloc, parts.path, parts.query, parts.fragment))


def is_public_host(host):
    """True for PUBLIC_DOMAIN and any host under it (host as url_host gives it: lower case, no
    trailing dot); a look-alike such as x<domain> or <domain>.example is not."""
    return host == PUBLIC_DOMAIN or host.endswith("." + PUBLIC_DOMAIN)


def spacing_for(url, requested):
    """(spacing in force, warning or None): the floor for a public host, else the value given."""
    host = url_host(url)
    if is_public_host(host) and requested < PUBLIC_SPACING_FLOOR:
        return PUBLIC_SPACING_FLOOR, (
            f"REQUEST_SPACING {requested:g} s is below the {PUBLIC_SPACING_FLOOR:g} s floor of the public "
            f"endpoint {host}; using {PUBLIC_SPACING_FLOOR:g} s")
    return requested, None


def _get(env, name):
    """The value given for a setting or a choice, or its default (DEFAULTS, CHOICES) when the name is
    missing, empty or only spaces."""
    raw = env.get(name)
    if raw is not None and raw.strip():
        return raw
    return DEFAULTS[name] if name in DEFAULTS else CHOICES[name][1]


def _number(env, name, kind, low, low_inclusive=True):
    raw = _get(env, name)
    try:
        value = kind(raw)
    except ValueError:
        raise ConfigError(f"{name}={raw!r} is not a{'n integer' if kind is int else ' number'}")
    if value != value or value in (float("inf"), float("-inf")):
        raise ConfigError(f"{name}={raw!r} is not a finite number")
    if value < low or (value == low and not low_inclusive):
        raise ConfigError(f"{name}={raw!r} must be {'at least' if low_inclusive else 'more than'} {low}")
    return value


def load(env):
    """The settings from a mapping such as os.environ; a missing or empty name takes its default."""
    url = node_url(_get(env, "NODE_URL"))
    spacing, warning = spacing_for(url, _number(env, "REQUEST_SPACING", float, 0.0))

    raw = _get(env, "HORIZONS")
    try:
        horizons = tuple(int(x) for x in raw.split(","))
    except ValueError:
        raise ConfigError(f"HORIZONS={raw!r} is not a comma-separated list of integers")
    if not horizons or horizons[0] < 1 or any(b <= a for a, b in zip(horizons, horizons[1:])):
        raise ConfigError(f"HORIZONS={raw!r} must be positive and strictly increasing")

    out_dir = _get(env, "OUT_DIR")
    binary = _get(env, "BIN")
    step = _number(env, "FORECAST_STEP", int, 1)
    raw = _get(env, "SIM_CMD").strip()
    forecast = raw == ""
    if raw == "off":
        sim_cmd = ()
    elif forecast:
        sim_cmd = (sys.executable or "python3", "-I", FORECAST_PY, binary, str(step))
    else:
        try:
            sim_cmd = tuple(shlex.split(raw))
        except ValueError as e:
            raise ConfigError(f"SIM_CMD cannot be split into words: {e}")

    level = _get(env, "LOG_LEVEL").upper()
    level = "WARN" if level == "WARNING" else level
    if level not in LOG_LEVELS:
        raise ConfigError(f"LOG_LEVEL={level!r} is not one of {', '.join(LOG_LEVELS)}")

    chosen = []
    for name, (allowed, _) in CHOICES.items():  # the Python program's check and words: the first bad one
        value = _get(env, name)  # a blank choice is unset, as for the settings above
        if value not in allowed:
            raise ConfigError(f"{name} must be one of {', '.join(allowed)}, not {value!r}")
        chosen.append((name, value))
    if dict(chosen)["ROOT_SELL"] == "none" and dict(chosen)["MINER_SELL"] == "all":
        raise ConfigError(REFUSED_SELL)

    return Config(
        node_url=url,
        request_spacing=spacing,
        retention_blocks=_number(env, "RETENTION_BLOCKS", int, 1),
        horizons=horizons,
        out_dir=out_dir,
        bin=binary,
        sim_cmd=sim_cmd,
        poll_seconds=_number(env, "POLL_SECONDS", float, 0.0, low_inclusive=False),
        max_calls_per_block=_number(env, "MAX_CALLS_PER_BLOCK", int, 1),
        batch_requests=_number(env, "BATCH_REQUESTS", int, 1),
        log_level=level,
        max_blocks=_number(env, "MAX_BLOCKS", int, 0),
        max_calls=_number(env, "MAX_CALLS", int, 0),
        catchup_max_blocks=_number(env, "CATCHUP_MAX_BLOCKS", int, 0),
        sim_max_seconds=_number(env, "SIM_MAX_SECONDS", int, 1),
        forecast_step=step,
        forecast=forecast,
        warnings=(warning,) if warning else (),
        choices=tuple(chosen),
    )
