# Receiver bit error rate test, used by the ber-test.py and ber-selftest.py.
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>

import signal
import sys
import time

# Number of bits (trits in Gen 4) in each unit that is counted.
GEN2_GEN3 = {"unit": "bit", "size": 32, "max_errors": 0xffff}
GEN4 = {"unit": "trit", "size": 7, "max_errors": 0xffffffff}

# Current Link Speed in LANE_ADP_CS_1.
GENERATIONS = {0x8: 2, 0x4: 3, 0x2: 4}

# This is all ones. Getting here by counting takes at least most of a day.
MAX_COUNT = (1 << 48) - 1


class BerError(Exception):
    """The test could not be run, or the result is not valid."""


def exit_cleanly():
    """Makes sure cleanups are run when the script is interrupted or killed."""
    for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, lambda signum, _: sys.exit(128 + signum))


def check_adapter(adapter):
    """Returns the link generation if the test can be run on the port."""
    adapter.read_registers()

    # In compliance mode the lanes are not in CL0 so link_generation is not set.
    register = adapter.register("LANE_ADP_CS_1")
    generation = GENERATIONS.get(register["Current Link Speed"])
    if not generation:
        raise BerError("link is not up")

    # The receiver cannot lock on the pattern in low power state.
    for state in ("CL0s", "CL1", "CL2"):
        if register[f"{state} Enable"]:
            raise BerError(
                f"{state} is enabled, run for example SET_TX_COMPLIANCE on the port "
                "first, or use thunderbolt.clx=0"
            )

    return generation


def run_test(adapter, rx, seconds, pattern=None, retimer=None, burst=False):
    """Runs the test and prints the result. Returns True if there were no errors."""
    is_gen4 = check_adapter(adapter) == 4
    link = GEN4 if is_gen4 else GEN2_GEN3

    if burst and is_gen4:
        raise BerError("burst test is only for Gen 2 and Gen 3 links")
    if burst and rx == "rx2":
        raise BerError("burst test is only for rx0 and rx1")
    if not pattern:
        pattern = "prts19-pre-coded" if is_gen4 else "prbs31"

    sideband = adapter.sideband(retimer)
    was_managed = sideband.managed
    running = False

    print(f"Running {pattern} on {rx} for {seconds} s", flush=True)

    try:
        # If this times out the test may still have started.
        running = True
        sideband.run("START_BER_TEST", {"adapter": rx, "pattern": pattern})
        time.sleep(seconds)

        # If the burst operation is not supported the test is stopped below.
        if burst:
            lane = rx.replace("rx", "lane-")
            result = sideband.run("END_BURST_TEST", {"adapter": lane})
        else:
            result = sideband.run("END_BER_TEST", {"adapter": rx})
        running = False
    finally:
        try:
            # No other port operations are allowed until the test is stopped.
            if running:
                sideband.run("END_BER_TEST", {"adapter": rx})
        except OSError:
            pass
        finally:
            if was_managed and sideband.managed is False:
                sideband.set_managed(True)

    if burst:
        return print_burst_result(result, link)
    return print_result(result, link)


def check_count(count, link):
    if not count:
        raise BerError("nothing was received")
    if count == MAX_COUNT:
        raise BerError("no valid result, is the other end transmitting the pattern?")

    total = count * link["size"]
    print(f"Received: {total} {link['unit']}s")
    return total


def print_result(result, link):
    total = check_count(result["DW/Symbol Count"], link)
    errors = result["Bit/Trit Error Count"]
    is_full = errors >= link["max_errors"]

    if is_full:
        print(f"Errors: at least {errors} (counter is full)")
    else:
        print(f"Errors: {errors}")

    if errors:
        print(f"Error rate: {'at least ' if is_full else ''}{errors / total:.2e}")
    else:
        print(f"Error rate: less than {1 / total:.2e}")
    return not errors


def print_burst_result(result, link):
    check_count(result["DW Count"], link)
    restarts = result["Burst Restart Count"]
    events = result["Error Capture Count"]

    print(f"Error events: {events}")
    print(f"Burst restarts: {restarts}")
    if events:
        print(f"Burst restart probability: {restarts / events:.2e}")
    return not restarts
