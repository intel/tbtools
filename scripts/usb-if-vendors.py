#!/usr/bin/env python3
#
# Converts the USB-IF vendor ID list (PDF) to JSON that can be built into the
# tools. The list is available at https://www.usb.org/developers. Needs
# pdftotext from poppler-utils.
#
# Usage: usb-if-vendors.py vendor_ids.pdf > src/data/usb-if-vendors.json

import json
import re
import subprocess
import sys

def main():
    if len(sys.argv) != 2:
        sys.exit(f"Usage: {sys.argv[0]} vendor_ids.pdf > src/data/usb-if-vendors.json")

    try:
        text = subprocess.run(["pdftotext", "-layout", "--", sys.argv[1], "-"],
                              check=True, stdout=subprocess.PIPE,
                              encoding="utf-8").stdout
    except FileNotFoundError:
        sys.exit("Error: pdftotext not found, install poppler-utils")
    except subprocess.CalledProcessError:
        sys.exit(f"Error: failed to read {sys.argv[1]}")

    # Company name followed by the ID in decimal.
    pattern = re.compile(r"^\s*(\S.*?)\s+(\d{1,5})\s*$")
    vendors = {}

    for line in text.splitlines():
        match = pattern.match(line)
        if match and int(match[2]) <= 0xffff:
            vendors[f"{int(match[2]):04x}"] = " ".join(match[1].split())

    if not vendors:
        sys.exit(f"Error: no vendor IDs found in {sys.argv[1]}")

    json.dump(vendors, sys.stdout, indent=0, sort_keys=True, ensure_ascii=False)
    print()
    print(f"{len(vendors)} vendors", file=sys.stderr)

if __name__ == "__main__":
    main()
