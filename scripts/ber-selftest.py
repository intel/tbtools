#!/usr/bin/env python3
#
# Runs receiver bit error rate test between two USB4 ports of the same router.
#
# Connect the ports with a cable. Can be used with a single port as well if it
# has a loopback dongle connected. Test equipment is not needed.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>
#

import argparse
import contextlib
import sys
import time

import ber
import tbtools

LINK_TIMEOUT = 10


@contextlib.contextmanager
def reserved(sidebands):
    """Keeps the kernel from using the ports."""
    changed = []
    try:
        for sideband in sidebands:
            changed.append(sideband)
            sideband.set_managed(False)
        yield
    finally:
        # This also ends the compliance mode. Try all of them even if one fails.
        errors = []
        for sideband in changed:
            try:
                sideband.set_managed(True)
            except OSError as err:
                errors.append(err)
        if errors:
            raise errors[0]


def lane_states(lanes):
    for lane in lanes:
        lane.read_registers()
    return [lane.state for lane in lanes]


def wait_for_link(lanes):
    end = time.monotonic() + LINK_TIMEOUT
    while True:
        states = lane_states(lanes)
        if all(state == "CL0" for state in states):
            return
        if time.monotonic() >= end:
            raise ber.BerError(f"link is not up: {' '.join(states)}")
        time.sleep(0.2)


def check_link(lanes):
    # The result is not valid if nothing is received.
    states = lane_states(lanes)
    if any(state not in ("CL0", "Training/Bonding") for state in states):
        raise ber.BerError(f"link went down: {' '.join(states)}")


def selftest(router, numbers, seconds):
    ports = [router.adapter(number) for number in numbers]
    lanes = [router.adapter(n) for number in numbers for n in (number, number + 1)]
    sidebands = [port.sideband() for port in ports]

    for number, sideband in zip(numbers, sidebands):
        if sideband.managed is None:
            raise ber.BerError(
                f"kernel does not support unmanaged ports, or {number} is upstream port"
            )
        if not sideband.managed:
            raise ber.BerError(f"port {number} is not managed already")

    with reserved(sidebands):
        wait_for_link(lanes)

        for port in ports:
            if port.link_generation not in (2, 3):
                raise ber.BerError("only Gen 2 and Gen 3 links are supported")
            print(f"Port {port.number}: Gen {port.link_generation}")

        # When one end starts sending the pattern the other one loses the link.
        # Set both so that neither of them gives up.
        for sideband in sidebands:
            sideband.run(
                "SET_TX_COMPLIANCE", {"adapter": "all", "pattern": "prbs31", "ssc": 1}
            )
        time.sleep(1)

        passed = True
        for port in ports:
            for rx in ("rx0", "rx1"):
                check_link(lanes)
                print(f"\nPort {port.number} {rx}")
                try:
                    passed &= ber.run_test(port, rx, seconds, "prbs31")
                except (OSError, ber.BerError) as err:
                    # Run the others still.
                    print(f"Error: {err}", file=sys.stderr)
                    passed = False
        return passed


def main():
    parser = argparse.ArgumentParser(
        description="Runs receiver BER test over a cable between two USB4 ports",
        epilog="Everything connected to the ports is disconnected during the test.",
    )
    parser.add_argument("-d", "--domain", type=int, default=0, help="Domain number")
    parser.add_argument(
        "-r",
        "--route",
        type=lambda route: int(route, 16),
        default=0,
        help="Route string of the router (default 0)",
    )
    parser.add_argument(
        "-a",
        type=int,
        required=True,
        metavar="ADAPTER",
        help="Lane 0 adapter number of the first USB4 port",
    )
    parser.add_argument(
        "-b",
        type=int,
        metavar="ADAPTER",
        help="Lane 0 adapter number of the second USB4 port, leave out if the "
        "first one has a loopback dongle connected",
    )
    parser.add_argument(
        "-t",
        "--seconds",
        type=int,
        default=10,
        help="How long to run on each lane (default %(default)s)",
    )
    args = parser.parse_args()
    if args.seconds < 1:
        parser.error("invalid time")
    if args.a == args.b:
        parser.error("the ports must be different")

    ber.exit_cleanly()
    try:
        tbtools.mount_debugfs()
        router = tbtools.find_device(args.route, args.domain)
        numbers = [args.a] if args.b is None else [args.a, args.b]
        passed = selftest(router, numbers, args.seconds)
    except (OSError, KeyError, ValueError, ber.BerError) as err:
        sys.exit(f"Error: {err}")
    sys.exit(not passed)


if __name__ == "__main__":
    main()
