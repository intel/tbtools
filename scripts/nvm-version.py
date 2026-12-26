#!/usr/bin/env python3
#
# Dumps Intel USB4 router NVM image version. Can be useful at least with
# the integrated hosts that do not expose all NVM operations.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>
#

import argparse
import sys

import tbtools


def nvm_read(router, offset, count):
    """Reads up to 15 double words from the router NVM."""
    result = router.run_operation("NVM Read", {"NVM Offset": offset, "Length": count})
    if result.status:
        raise OSError(f"NVM read: {result.status_name}")
    return result.data[:count]


def main():
    parser = argparse.ArgumentParser(
        description="Reads Intel USB4 router NVM image version",
        usage="%(prog)s [DOMAIN] ROUTE",
    )
    parser.add_argument("address", nargs="+", help=argparse.SUPPRESS)
    address = parser.parse_args().address
    if len(address) == 1:
        address.insert(0, "0")
    if len(address) != 2:
        parser.error("route expected")

    try:
        domain, route = address
        tbtools.mount_debugfs()
        router = tbtools.find_device(int(route, 16), int(domain))
        (value,) = nvm_read(router, 2, 1)
    except (OSError, KeyError, ValueError) as err:
        sys.exit(f"Error: {err}")

    print(f"Thunderbolt binary version: {value >> 16 & 0xff:x}.{value >> 8 & 0xff:x}")


if __name__ == "__main__":
    main()
