#!/usr/bin/env python3
#
# Triggers Downstream Port Reset on an adapter. Can be useful for
# simulating hotplug for instance.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>
#

import argparse
import sys
import time

import tbtools


def reset_port(domain, route, number):
    adapter = tbtools.find_device(route, domain).adapter(number)

    if not adapter.is_lane0:
        raise ValueError(f"unsupported adapter type: {adapter.kind}")

    adapter.write("PORT_CS_19", {"DPR": 1})
    try:
        time.sleep(1)
    finally:
        # Do not leave the port in reset if interrupted.
        adapter.write("PORT_CS_19", {"DPR": 0})

    print(f"Domain {domain} Route {route:x} Adapter {number}: reset done")


def main():
    parser = argparse.ArgumentParser(
        description="Triggers Downstream Port Reset on adapter",
        usage="%(prog)s [DOMAIN] ROUTE ADAPTER",
    )
    parser.add_argument("address", nargs="+", help=argparse.SUPPRESS)
    address = parser.parse_args().address
    if len(address) == 2:
        address.insert(0, "0")
    if len(address) != 3:
        parser.error("route and adapter expected")

    try:
        domain, route, adapter = address
        tbtools.mount_debugfs()
        reset_port(int(domain), int(route, 16), int(adapter))
    except (OSError, KeyError, ValueError) as err:
        sys.exit(f"Error: {err}")


if __name__ == "__main__":
    main()
