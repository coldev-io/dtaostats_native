#!/bin/sh
# The recorder tests, with no network at all (R-NET): a new network namespace has no route.
cd "$(dirname "$0")" && exec unshare -rn python3 -I -B test_record_seed.py "$@"
