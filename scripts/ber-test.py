#!/usr/bin/env python3
#
# Runs receiver bit error rate test on a USB4 port or retimer.
#
# The link must be up, and the other end must transmit the same pattern.
#
# With older kernels, and with upstream ports, the router can suspend in the
# middle if this takes long. Write "on" to its power/control first in that case.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>
#

import argparse
import sys

import ber
import tbtools


def main():
    parser = argparse.ArgumentParser(
        description="Runs receiver BER test on USB4 port or retimer"
    )
    parser.add_argument("-d", "--domain", type=int, default=0, help="Domain number")
    parser.add_argument(
        "-r",
        "--route",
        type=lambda route: int(route, 16),
        required=True,
        help="Route string of the router",
    )
    parser.add_argument(
        "-a",
        "--adapter",
        type=int,
        required=True,
        help="Lane 0 adapter number of the USB4 port",
    )
    parser.add_argument(
        "-i", "--index", type=int, help="Run on retimer instead of the USB4 port"
    )
    parser.add_argument(
        "-l",
        "--rx",
        choices=["rx0", "rx1", "rx2"],
        default="rx0",
        help="Receiver to test (default %(default)s)",
    )
    parser.add_argument(
        "-p",
        "--pattern",
        help="Test pattern (default prbs31, or prts19-pre-coded for Gen 4)",
    )
    parser.add_argument(
        "-t",
        "--seconds",
        type=int,
        default=10,
        help="How long to run (default %(default)s)",
    )
    parser.add_argument(
        "-b",
        "--burst",
        action="store_true",
        help="Count error bursts that restart instead of bit errors (Gen 2 and "
        "Gen 3 only, optional for the hardware)",
    )
    args = parser.parse_args()
    if args.seconds < 1:
        parser.error("invalid time")

    ber.exit_cleanly()
    try:
        tbtools.mount_debugfs()
        adapter = tbtools.find_device(args.route, args.domain).adapter(args.adapter)
        passed = ber.run_test(
            adapter, args.rx, args.seconds, args.pattern, args.index, args.burst
        )
    except (OSError, KeyError, ValueError, ber.BerError) as err:
        sys.exit(f"Error: {err}")
    sys.exit(not passed)


if __name__ == "__main__":
    main()
