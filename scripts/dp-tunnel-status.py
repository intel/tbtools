#!/usr/bin/env python3
#
# Dumps the DisplayPort tunnel status.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>
#

import argparse
import sys

import tbtools

# These are in Mb/s.
GRANULARITIES = {0: 250, 1: 500, 2: 1000}
LINK_RATES = {0: 1620, 1: 2700, 2: 5400, 3: 8100, 4: 10000, 5: 20000, 6: 13500}


def lookup(values, value, what):
    if value not in values:
        raise ValueError(f"unsupported {what}: {value:#x}")
    return values[value]


def dp_tunnel_status(adapter):
    if adapter.kind != "DisplayPort IN":
        raise ValueError("DisplayPort IN adapter expected")

    if not adapter.register("ADP_DP_CS_0")["Video Enable"]:
        print("No active tunnel")
        return

    status = adapter.register("DP_STATUS")
    request = adapter.register("ADP_DP_CS_8")

    if request["DPTX BW Allocation Mode Enable"]:
        cs_2 = adapter.register("ADP_DP_CS_2")
        granularity = lookup(GRANULARITIES, cs_2["Granularity"], "granularity")

        print(f"Group       : {cs_2['Group_ID']}")
        print(f"Estimated   : {cs_2['Estimated BW'] * granularity} Mb/s")
        print(f"Requested   : {request['Requested BW'] * granularity} Mb/s")
        print(f"Allocated   : {status['Allocated BW'] * granularity} Mb/s")
    else:
        rate = lookup(LINK_RATES, status["Link Rate"], "rate")
        print(f"Rate        : {rate} Mb/s x {status['Lane Count']}")

    print("Capabilities:")
    capabilities = adapter.register("DP_COMMON_CAP")
    for name, value in capabilities.fields().items():
        value_name = capabilities.value_name(name)
        print(f"  {value:#5x} {name}{f' → {value_name}' if value_name else ''}")


def main():
    parser = argparse.ArgumentParser(
        description="Dumps DP tunnel status",
        usage="%(prog)s [DOMAIN] ROUTE ADAPTER",
    )
    parser.add_argument("address", nargs="+", help=argparse.SUPPRESS)
    address = parser.parse_args().address
    if len(address) == 2:
        address.insert(0, "0")
    if len(address) != 3:
        parser.error("route and adapter expected")

    try:
        domain, route, number = address
        tbtools.mount_debugfs()
        router = tbtools.find_device(int(route, 16), int(domain))
        dp_tunnel_status(router.adapter(int(number)))
    except (OSError, KeyError, ValueError) as err:
        sys.exit(f"Error: {err}")


if __name__ == "__main__":
    main()
