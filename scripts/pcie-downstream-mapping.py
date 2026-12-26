#!/usr/bin/env python3
#
# Runs Get PCIe Downstream Entry Mapping router operation and prints the
# results.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>
#

import argparse
import sys

import tbtools


def routing_id(value):
    return f"{value >> 8:02x}:{value >> 3 & 0x1f:02x}.{value & 0x7:x}"


def read_mappings(router):
    # The router returns the next entry each time.
    while True:
        result = router.run_operation("Get PCIe Downstream Entry Mapping")
        if result.status:
            raise OSError(f"operation failed: {result.status_name}")

        entries = result["Total Number of Entries"]
        if not entries:
            return

        yield result

        if result["Entry Index"] >= entries - 1:
            return


def main():
    parser = argparse.ArgumentParser(
        description="Runs Get PCIe Downstream Entry Mapping router operation",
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

        for mapping in read_mappings(router):
            if mapping["Native PCIe Link"]:
                kind = "Native"
            else:
                kind = f"Tunneled {mapping['PCIe Adapter Number']}"
            fpb = routing_id(mapping["FPB Routing ID"])
            non_fpb = routing_id(mapping["Non-FPB Routing ID"])
            print(f"{mapping['Entry Index']}: {kind} FPB: {fpb} Non-FPB: {non_fpb}")
    except (OSError, KeyError, ValueError) as err:
        sys.exit(f"Error: {err}")


if __name__ == "__main__":
    main()
