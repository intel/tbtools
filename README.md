# Thunderbolt/USB4 debugging tools

This is a collection of tools for Linux Thunderbolt/USB4 development,
debugging and validation but may be useful to others as well. This
consists of a library (`tbtools`) that can be used as standalone for a
custom tools, and a basic set of debugging tools built on top of this
library.

Following tools are currently available:

`tblist`
: Lists all the Thunderbolt/USB4 devices, including retimers.

`tbauth`
: Authorizes and De-authorizes (if supported) devices.

`tbadapters`
: Displays all adapters of given router.

`tbdump`
: Reads registers from various config spaces.

`tbget`
: Read specified registers from various config spaces. This is similar
  to `tbdump` but more suitable for scripting.

`tbsb`
: Run port operations on USB4 ports and retimers over the sideband. This
  requires that the kernel has `CONFIG_USB4_DEBUGFS_WRITE=y` set.

`tbset`
: Write various config spaces. In order to write registers the kernel
  must have `CONFIG_USB4_DEBUGFS_WRITE=y` set. Can also run port
  operations through the sideband registers.

`tbmargin`
: Run receiver lane margining on given USB4 port. This requires that the
  kernel is build with `CONFIG_USB4_DEBUGFS_MARGINING=y` set.

`tbmonitor`
: Command line monitor for events in the Thunderbolt/USB4 domains.

`tbpd`
: Type-C port power delivery control. Currently only supports ChromeOS
  style through their embedded controller. To use this on Chromebooks
  you need to enable `CONFIG_CROS_EC_CHARDEV` in the kernel config.

`tbtrace`
: Helper utility for tracing the control channel traffic. This requires
  that the kernel driver has tracepoint support. If you need to enable
  tracing already from boot, you can pass `trace_event=:mod:thunderbolt` in
  the kernel command line (v6.14 or later), or `trace_event=thunderbolt:*`
  if the driver is built into the kernel. All this also requires that you
  have `CONFIG_TRACING=y` in your kernel config.

`tbtune`
: Utility that can be used to tune some parts of the driver. This is
  built on top of BPF so it is only built if the `bpf` feature is
  enabled (see [Building](#building) below).

`tbtunnels`
: Utility that dumps all tunnels in the domain.

`tbstream`
: Helper utility for managing USB4STREAM. Helps user list, create and remove
Streams. Allows to quickly setup USB4STREAM between two machines with one
command (tbstream auto).

`tbman`
: Live device manager tool. This can be used to view the device topology
  in more visual manner. This too requires `debugfs` access but mounts
  it automatically (which implies that the user needs to have `root`
  privileges). Press <kbd>&lt;F1&gt;</kbd> to see all the keys, for example
  <kbd>&lt;F12&gt;</kbd> shows the tunnels and the paths they consist of.

  The default dark theme needs a terminal with 24-bit colors. If the colors
  look wrong use `--theme classic`. This is the default on basic terminals such
  as the Linux console (`TERM=linux`) and serial consoles (`TERM=vt220`).

![tbman in action](src/bin/tbman/tbman.png)

## Building

The tools are written in Rust so you need to have Rust build tools
installed. Check from [Rust home page](https://www.rust-lang.org/tools/install)
how to install it if not already installed.

You can the build the tools by running
```
$ cargo build
```

If you don't need all the tools you can build just the binaries you want
by passing `--bin` option to cargo:
```
$ cargo build --bin tblist --bin tbdump
```

`tbtune` needs to compile a BPF program so it is not built by default.
If you want it too, you need `clang` (with BPF target support) and the
`libelf` development files installed, and then enable the `bpf` feature:
```
$ cargo build --features bpf
```

When building through the `Makefile` this is done automatically if
`clang` is found. It can be forced either way with `make BPF=1` or
`make BPF=0`. The Python module has the same as `tbtools.tune` if it is built with
`bpf` too.

The tools can be built on other Unix systems too. There is no access to the
devices but for example traces taken on a Linux system can be viewed there:
```
$ tbtrace dump --input trace.out --dmesg dmesg.out --html > trace.html
```

## Generating `vmlinux.h` for `tbtune`

In case there are changes in the BTF format the `vmlinux.h` for `tbtune`
can be regenerated as follows:

```
$ bpftool btf dump file /sys/kernel/btf/thunderbolt -B /sys/kernel/btf/vmlinux format c > vmlinux.h
```

Or if in kernel source directory:
```
$ bpftool btf dump file drivers/thunderbolt/thunderbolt.ko -B vmlinux format c > vmlinux.h
```

## Installing

You can also install the tools to the default Cargo directory by running

```
$ cargo install --path .
```

Selected binaries can be installed using `--bin` option similar than
with `cargo build` above.

## Uninstalling

To uninstall the binaries, run

```
$ cargo uninstall
```

## Buildroot

You can enable tbtools in [buildroot](https://github.com/andy-shev/buildroot)
by setting `BR2_PACKAGE_TBTOOLS=y` (or from nconfig select `Target Packages` →
`Debugging, profiling and benchmark` → `tbtools`).

## Addressing

All the tools that take device (router, host, retimer) address use
similar addressing than the kernel. For example a second depth router
(or host) as in the below kernel device name:
```
  0-301
  ^  ^
  |  |
  |  +---- route == 0x301
  +------- domain == 0
```
Can be addressed in the tools such as `tbauth` like:
```
  # tbauth -d 0 -r 301
```
And a retimer such as this:
```
  0-0:3.1
  ^ ^ ^ ^
  | | | |
  | | | +- index == 1
  | | +--- adapter == 3
  | +----- route == 0x0
  +------- domain == 0

```
Can be addressed in a tool that accepts retimers such as `tbmargin`
using following command line:
```
  # tbmargin -d 0 -r 0 -a 3 -i 1
```
Any adapter can be addressed in the same way. For example host router
(kernel name `0-0`) lane adapter `1` can be addressed like below
(command dumps 10 first double words of the adapter config space):
```
  # tbdump -d 0 -r 0 -a 1 -N 10 0
```

## Named registers

The library currently knows the names of registers in USB4 spec and
these are available in tools such as `tbdump`, `tbget` and `tbset`. For
instance reading `PORT_CS_18` register of downstream port of the host
router can also be done like this:
```
# tbdump -r 0 -N 1 -a 3 PORT_CS_18 -vv
0x00a2 0x00000410 0b00000000 00000000 00000100 00010000 PORT_CS_18
  [00:07]       0x10 Cable USB4 Support → Cable supports USB4
  [08:08]        0x0 Bonding Enabled (BE)
  [09:09]        0x0 TBT3-Compatible Mode (TCM)
  [10:10]        0x1 CLx Protocol Support (CPS)
  [11:11]        0x0 RS-FEC Enabled (Gen 2) (RE2)
  [12:12]        0x0 RS-FEC Enabled (Gen 3) (RE3)
  [13:13]        0x0 Router Detected (RD)
  [16:16]        0x0 Wake on Connect Status
  [17:17]        0x0 Wake on Disconnect Status
  [18:18]        0x0 Wake on USB4 Wake Status
  [19:19]        0x0 Wake on Inter-Domain Status
  [20:20]        0x0 Cable Gen 3 Support (CG3)
  [21:21]        0x0 Cable Gen 4 Support (CG4)
  [22:22]        0x0 Cable Asymmetric Support (CSA)
  [23:23]        0x0 Cable CLx Support (CSC)
  [24:24]        0x0 AsymmetricTransitionInProgress (TIP)
```
For a accessing single fields, `tbget` and `tbset` can be used instead.
They accept the long names and the short ones. The below commands read
the same field in `PORT_CS_18` register:
```
  # tbget -r 0 -a 1 "PORT_CS_18.Cable Asymmetric Support"
  0x0
  # tbget -r 0 -a 1 PORT_CS_18.CSA
  0x0
```

For write side, `tbset` allows to write register fields using their
names, for example:
```
  # tbset -r 0 -a 1 PORT_CS_19.DPR=1
```
If the router is USB4, `tbset` warns about writes that have no effect or
that the USB4 spec does not allow, such as changing vendor defined bits.
The value is still written.

The currently known registers can be seen in [registers.json](src/data/registers.json).

## Sideband registers

The sideband registers of USB4 ports and retimers can be accessed by
passing `-s` to `tbdump`, `tbget` and `tbset`. The adapter must be the
lane 0 adapter of the USB4 port. For example this reads one register of
the USB4 port and one of the first retimer of the same port:
```
  # tbdump -r 0 -a 1 -s -N 1 "Link Configuration" -vv
  # tbget -r 0 -a 1 -i 1 -s "Firmware Version"
```
Port operations are run by writing to the `Opcode` register. The
registers are written in the order they are in the command line, so any
metadata and data must come before the opcode. With `--wait` the command
returns when the operation is complete, and fails if the operation did.
Below runs `QUERY_LAST_RE-TIMER` on the first retimer and reads back the
completion metadata:
```
  # tbset -r 0 -a 1 -i 1 -s --wait Metadata=0 Opcode=LAST
  # tbget -r 0 -a 1 -i 1 -s Metadata
  0x1
```
The opcode can be any FourCC or hexadecimal number so vendor specific
operations work the same way. Note that some of the operations can take
the link down.

`Data` is 16 double words. Use for example `Data=1,2` to write the first
two of them, and `Data.1` to access only the second one.

Debug capabilities are used through the `Debug Configuration` and `Debug`
registers. For example Scrambler Re-Sync helps an oscilloscope to decode
the captured high-speed data. Below checks if the USB4 port supports it and
then enables it for the transmitters at Gen 2 or Gen 3 speed. Do not enable
it if it is not supported:
```
  # tbdump -r 0 -a 1 -s -N 1 "Debug Configuration" -vv
  # tbset -r 0 -a 1 -s "Debug Configuration.ESRS23=1"
```
The port then sends the scrambler state to the `Debug` register of the link
partner. What is in the register depends on the capability, and that can be
selected by writing the ID:
```
  # tbset -r 0 -a 1 -s Debug.ID=1
```

The register names are in [sideband.json](src/data/sideband.json).

`tbman` shows the same registers in the register view when `Sideband` is
selected as the config space, or when it is opened for a retimer. There
they are read-only. <kbd>←</kbd> and <kbd>→</kbd> go to the previous and next
register without closing the register details, unless the value is being edited.

## Port operations

`tbsb` runs port operations without need to know how the metadata and data
are laid out. It waits for the operation to complete, shows what was
returned, and fails if the operation did. For example this makes the port
transmit PRBS31 on all lanes and then runs a receiver test on the first
one:
```
  # tbsb -r 0 -a 1 SET_TX_COMPLIANCE adapter=all pattern=prbs31 preset=3 ssc=1
  # tbsb -r 0 -a 1 START_BER_TEST adapter=rx0 pattern=prbs31
  # tbsb -r 0 -a 1 END_BER_TEST adapter=rx0
  DW/Symbol Count: 3221225472
  Bit/Trit Error Count: 0
```
Pass `-i` to run the operation on a retimer. The known operations are
listed with `tbsb --list`, and parameters of one of them with
`tbsb --list START_BER_TEST`. Use `--dry-run` to see what would be written
to the hardware. Values are decimal unless they start with `0x`.

These operations typically take the link down or make it unusable, so do
not run them on a port that is in use. The compliance operations, such as
the ones above, reserve the port first if the kernel supports it. This
disconnects everything behind the port and keeps the kernel from using it.
Return the port back to normal when all the testing is done:
```
  # tbsb -r 0 -a 1 --release
```
Reserving resets the link. If two ports are connected together run
`SET_TX_COMPLIANCE` on the first one again after the second one is reserved.

The USB4 specification does not allow any other operations while a BER test
is running. The receiver also needs to have a signal all the time, so the CL
states must be disabled. Reserving the port takes care of these. With older
kernels start the test only after the retimers have been enumerated, and
disable CL states with `thunderbolt.clx=0` in the kernel command line.

The receivers can be tested without test equipment by connecting two USB4
ports of the same router with a cable. For example the ports with lane 0
adapters 1 and 3 of the host router:
```
  # scripts/ber-selftest.py -a 1 -b 3
```
This tells the kernel to leave the ports alone, makes both transmit PRBS31,
runs the BER test on each lane and finally returns the ports back to normal.
If there is a loopback dongle connected instead of a cable leave out `-b`.
Only Gen 2 and Gen 3 links are supported.

There are two more example scripts. [ber-test.py](scripts/ber-test.py) runs the
receiver test and calculates the error rate, and
[tx-compliance.sh](scripts/tx-compliance.sh) goes through the transmitter
presets.

Some of the tests are just a single operation, and the result is measured with
test equipment. For example these put the first transmitter into electrical
idle, and make it send LFPS continuously:
```
  # tbsb -r 0 -a 1 ENTER_EI_TEST adapter=tx0
  # tbsb -r 0 -a 1 LFPS_TEST adapter=lane-0 mode=continuous
```
Run these on the component next to the connector. If there is an on-board
retimer that is the one, so pass `-i` and `port=remote` as well.

Any opcode can be used even if it is not known. In that case pass the
metadata and data as numbers. The completion is shown in the same way:
```
  # tbsb -r 0 -a 1 XxYZ metadata=0x1 data=0x10,0x20
```
Vendors can describe their own operations in a JSON file that is passed
with `--operations`, or added as `src/data/VENDOR-operations.json` when
building. The format is the same as in
[operations.json](src/data/operations.json) but `vendor_id` is required. It
is an array of decimal vendor IDs that is matched with the `Vendor ID`
sideband register. Set `exclusive` to `true` if the operation needs to
reserve the port. For example:
```
[
  {"name": "VENDOR_TEST", "opcode": "XxYZ", "vendor_id": [4660], "timeout": 10000,
   "metadata": [
     {"start_bit": 0, "end_bit": 3, "name": "Level", "required": true}
   ],
   "completion_data": [
     {"start_bit": 0, "end_bit": 47, "name": "Count"}
   ]}
]
```

## Vendor defined registers

The USB4 specification supports VSC (Vendor Specific Capability) and
VSEC (Vendor Specific Extended Capability) registers. Some of these have
generic placeholder name in the spec and the tool but vendors can extend
this if needed.

The library supports optional `src/data/VENDOR-registers.json` that can
be used to amend (if generic spec name exists) or add (if generic name
does not exist) the register metadata. The format is exactly the same as
in `registers.json` but there is an additional field `vendor_id` that is
an array of decimal vendor IDs (this is matched with the
`ROUTER_CS_0.Vendor ID` field), such as in below example:

```
  {"offset": 0, "vendor_id": [32902, 32903], "cap_id": 5, "vs_cap_id": 1, "name": "VENDOR_REG_0"},
  {"offset": 1, "vendor_id": [32902, 32903], "cap_id": 5, "vs_cap_id": 1, "name": "VENDOR_REG_1"},
  ...
```

## Vendor names

The names of the most common USB4 vendors are shown next to the vendor
IDs that are assigned by the USB-IF. These come from
[vendors.json](src/data/vendors.json). To get names for all the vendors,
download the list of vendor IDs from [USB-IF](https://www.usb.org/developers),
convert it (this needs `pdftotext`) and build the tools again:

```
$ scripts/usb-if-vendors.py vendor_ids.pdf > src/data/usb-if-vendors.json
$ cargo clean -p tbtools
```

The names in `vendors.json` are used first if the vendor is in both.

## Scripting

Some of the tools, such as `tblist` and `tbadapters` accept `-S` option.
This turns the output into [CSV](https://datatracker.ietf.org/doc/html/rfc4180)
format that should be more suitable for parsing in scripts. For example:
```
# tblist -S
domain,route,adapter,index,vendor,device,vendor_name,device_name,type
0,0,,,7eb2,8087,Intel,Gen14,Router
0,1,,,1234,8087,Intel Thunderbolt generic vendor name,Intel Thunderbolt generic model name,Router
1,0,,,7eb2,8087,Intel,Gen14,Router
```

The field ordering is guaranteed not to change but it is possible that
more fields will be added in the future at the end.

## Python

The library can be used from Python 3.9 and later too. The module and the
scripts using it are installed as part of `make install` if there is Python in
`PREFIX`, or separately. For example for the current user only:
```
$ make install-python PREFIX=~/.local PYTHON_SITE=$(python3 -m site --user-site)
```
It can be used without installing as well:
```
$ make build-python
$ PYTHONPATH=target/release python3
```
This prints the link speed of a USB4 port and then disables its lane 1:
```python
import tbtools

router = tbtools.find_device(0x1)
print(router.adapter(3).register("LANE_ADP_CS_1")["Current Link Speed"])
router.adapter(4).write("LANE_ADP_CS_1", {"Lane Disable": 1})
```

`tbpy` starts a Python prompt with everything imported and with completion for
the register names. Use `tbpy --input state.json` for a
[saved state](#saving-state-of-the-system).

See `help(tbtools)` and the Python [scripts](scripts) for more.

## Saving state of the system

Registers and other information of all the devices can be saved to a file and
looked at later, for example on another system. This is useful if you need to
debug an issue on a system that you don't have access to:
```
  # tbdump --export state.json
```
Use `-` as the file name to write to the standard output instead.

Pass the file to `tblist`, `tbadapters`, `tbdump`, `tbget` or `tbtunnels` with
`--input` (or `-I`). This does not need `root` permissions, or the hardware:
```
  $ tblist --input state.json -tA
  $ tbtunnels --input state.json -v
  $ tbdump --input state.json -r 1 -a 9 -N 1 -vv ADP_PCIE_CS_0
```

`tbman` can view the file too. It shows at the bottom of the screen that this is
a saved state, and commands that need the hardware are not available:
```
  $ tbman --input state.json
```
On a live system press <kbd>e</kbd> in `tbman` to save the state.

Sideband registers of the USB4 ports and retimers are not saved by default. Add
`--sideband` (or select it in the `tbman` dialog) to include them:
```
  # tbdump --export state.json --sideband
  $ tbdump --input state.json -r 0 -a 1 --sideband -vv
```

The current trace buffer can be included with `--trace`, or from the same dialog in
`tbman`. It is read first so it does not have the traffic caused by the export
itself. See [tracing](#tracing) how to enable it. The trace can then be viewed
with <kbd>&lt;F4&gt;</kbd> in `tbman`, or passed to `tbtrace`:
```
  # tbdump --export state.json --trace
  $ tbtrace dump --input state.json -vv
```
This works better than a separate trace file because the names of all the
registers come from the saved state, and `--time` shows the wall clock time of
the system where it was taken.

Use `--dmesg` to include the kernel log too. `tbman` shows it together with the
trace, and `tbtrace dump --html` adds it to the page. See [debug
logs](#debug-logs) how to get more details to the log.

To include all of these use `--all`:
```
  # tbdump --export state.json --all
```

Note the file may include sensitive data so check it before sharing. It has UUIDs
and DROMs of the devices, the trace has contents of all the packets, and the
kernel log is not limited to the Thunderbolt/USB4 driver.

The file is JSON and it has names and fields of the registers so it can be used
with custom scripts:
```python
import json

with open("state.json") as f:
    state = json.load(f)

for device in state["devices"]:
    for adapter in device["adapters"] or []:
        for reg in adapter["registers"] or []:
            if reg.get("name") == "ADP_PCIE_CS_0":
                enabled = reg["fields"]["Path Enable"]
                print(device["name"], adapter["adapter"], enabled)
```
The same can be done with the `state` module of the library, or in
[Python](#python).

## Bash command line completion

Bash command line completion is built on top of
[bash-completion](https://github.com/scop/bash-completion/) package.
Once enabled it will try to complete the device address (`domain`,
`route`, and `adapter`) and also known register names. The
[Makefile](Makefile) has `install-completion` target that installs the
completion script and creates symlinks for each tool accordingly.

By default, `install-completion` target creates symlinks for buildroot usage.
If using different system (e.g., Ubuntu), change `PREFIX` environment variable
when using the script.

For example:
```
  make install-completion PREFIX=/usr
```
This will install completions for each tool in
`/usr/share/bash-completion/completions` directory.

## Debug logs

In addition to these the kernel driver logs useful information when
debug logging is enabled. You can do this either by passing
`thunderbolt.dyndbg=+p` in the kernel command line, or runtime by:
```
  # echo -n 'module thunderbolt =p' > /sys/kernel/debug/dynamic_debug/control
```
The logs can be read by running `dmesg` command. The kernel needs to
have `CONFIG_DYNAMIC_DEBUG=y` set.

## Tracing

Recent addition to the kernel driver allows tracing of the transport
layer control packets. There is a tool `tbtrace` that can be used to
control this.

First you enable tracing:
```
  # tbtrace enable
```
Then do whatever you want to trace. Once you are done you can stop the
tracing:
```
  # tbtrace disable
```
Both accept `--dyndbg` to enable or disable the driver [debug logs](#debug-logs)
at the same time.

You can then dump the tracing buffer in parsed format. If you run
against live system you can ask more details such as registers being
accessed and their contents. Note it is recommended that you don't have
tracing enabled at this point if you use `-vv` because this causes the
tool itself to perform lots of register accesses that fill up the trace
buffer as well.
```
  # tbtrace dump -vv
  [   186.463000] tb_tx Read Request Domain 0 Route 0 Adapter 9
                  0x0000 0x00000000 0b00000000 00000000 00000000 00000000 ....        Route String High
                  0x0001 0x00000000 0b00000000 00000000 00000000 00000000 ....        Route String Low
                  0x0002 0x02482039 0b00000010 01001000 00100000 00111001 .H.9
                    [00:12]       0x39 Address
                    [13:18]        0x1 Read Size
                    [19:24]        0x9 Adapter Num
                    [25:26]        0x1 Configuration Space (CS) → Adapter Configuration Space
                    [27:28]        0x0 Sequence Number (SN)
  [   186.463359] tb_rx Read Response Domain 0 Route 0 Adapter 9
                  0x0000 0x80000000 0b10000000 00000000 00000000 00000000 ....        Route String High
                  0x0001 0x00000000 0b00000000 00000000 00000000 00000000 ....        Route String Low
                  0x0002 0x02482039 0b00000010 01001000 00100000 00111001 .H.9
                    [00:12]       0x39 Address
                    [13:18]        0x1 Read Size
                    [19:24]        0x9 Adapter Num
                    [25:26]        0x1 Configuration Space (CS) → Adapter Configuration Space
                    [27:28]        0x0 Sequence Number (SN)
                  0x0003 0x2186043a 0b00100001 10000110 00000100 00111010 .... 0x0039 ADP_PCIE_CS_0
                    [00:07]       0x3a Next Capability Pointer
                    [08:15]        0x4 Capability ID
                    [16:16]        0x0 Link
                    [17:17]        0x1 TX EI
                    [18:18]        0x1 RX EI
                    [19:19]        0x0 RST
                    [25:28]        0x0 LTSSM
                    [31:31]        0x0 Path Enable (PE)
  ...
```
### Sideband accesses

Accessing sideband registers of USB4 ports and retimers takes several control
packets each. Use `--sideband` to show just the accesses, and the port
operations that are run through them:
```
  # tbtrace dump --sideband
  [ 2862.451013] Domain 0 Route 0 Adapter 1 Retimer 1 Write Metadata 0x00000000
  [ 2862.454002] Domain 0 Route 0 Adapter 1 Retimer 1 Write Data 0x00000000
  [ 2862.457094] Domain 0 Route 0 Adapter 1 Retimer 1 Write Opcode 0x5453414c (LAST) → QUERY_LAST_RE-TIMER started
  [ 2862.472624] Domain 0 Route 0 Adapter 1 Retimer 1 Read Opcode 0x00000000 → QUERY_LAST_RE-TIMER completed (15.530 ms, polled 1x)
  [ 2862.475628] Domain 0 Route 0 Adapter 1 Retimer 1 Read Metadata 0x00000001
```
Pass `-v` to see the register fields, and the parameters and results of the
operations. The reads that only wait for an operation to complete are left out
unless `-vv` is used. Works with `--input` as well but if the trace does not
have the enumeration of the router, accesses before the first successful one
are not shown.

To see these together with the control packets use `-vvv` instead.

### Router operations

The driver uses router operations for example to allocate DP resources and to
read the DROM. These take several control packets as well. Use
`--router-operations` to show each of them on a single line:
```
  # tbtrace dump --router-operations
  [  761.091754] Domain 0 Route 0 Query DP Resource Availability (DisplayPort Number: 13) → resource is available (0.255 ms, polled 1x)
  [  761.680343] Domain 0 Route 1 Buffer Allocation Request (Lane Adapter Number: 0) → completed (0.253 ms, polled 1x)
```
Pass `-v` to see what the router returned. These are included in the `-vvv`
output too. If the firmware runs the operations on behalf of the driver, they
are not shown.

### DMA rings

If the driver supports it, the DMA rings can be traced as well. This shows
when frames are posted and completed, when the hardware is notified and
when the ring interrupt triggers. Busy rings fill the trace buffer quickly
so it is good idea to limit this to a single ring, and to increase
`/sys/kernel/tracing/buffer_size_kb`:
```
  # tbtrace enable --ring --hop 1
```
Passing `trace_event=:mod:thunderbolt` in the kernel command line enables
these too. To get only the control packets use
`trace_event=tb_tx:mod:thunderbolt,tb_rx:mod:thunderbolt,tb_event:mod:thunderbolt`
instead.

### HTML output

Everything in the trace buffer can be turned into a single interactive HTML
page that can be viewed offline. On a live system the kernel log is
included too (use `--no-dmesg` to leave it out):
```
  # tbtrace dump -vv --html > trace.html
```
The same works with files taken from another system, or with a [saved
state](#saving-state-of-the-system) that has the trace:
```
  $ tbtrace dump --input trace.out --dmesg dmesg.out --html > trace.html
```
The input is contents of `/sys/kernel/tracing/trace` and output of `dmesg`
(or `dmesg -x` to include the log levels). The trace can also be text output
of `tbtrace dump -vv`. This is useful because it has the register names from
the system where the trace was taken. Otherwise only the registers that are
always in the same place (basic router and adapter registers, and path
configuration space) have names. Note the kernel log can contain
information about your system so check it before sharing the page.

The page also shows the topology at the selected row. It only has the routers
and hosts that were seen in the input. The device names come from the kernel
log. Click a router to show only its control packets.

Add `#time=` and seconds from boot to the address, for example
`trace.html#time=123.456789`, to open the page with the closest control packet
selected.

Register writes show what they change, like `0x4814001c → 0x4814003c`, if the
previous value is in the trace. The hardware can change the register too so it
may have had some other value right before the write.

Sideband register accesses and router operations are shown on the row where they
end. Selecting any of the packets that belong to one shows the details. Click
`Sideband` or `Router operations` to see only these instead of all the control
packets.

Below the topology are the tunnels at the selected row. Click one to see its
hops, and to go to where it was set up. This needs that the driver sets up the
tunnel during the capture, so tunnels that were there already or the ones set up
by the firmware connection manager are not shown.

To copy rows as text, for example to an email, mark them by dragging the mouse
over them (or press <kbd>v</kbd> and move) and then press <kbd>y</kbd>. With
<kbd>Y</kbd> the packet contents is included too.

Custom parsers can use the `trace` module of the library. It reads the same
inputs as `tbtrace`, and can write the result as text (`TextWriter`) that works
as input for `tbtrace` again, or as an HTML page (`HtmlPage`).

`tbman` supports tracing too. You can press <kbd>&lt;F3&gt;</kbd> to enable and disable tracing and <kbd>&lt;F4&gt;</kbd> to view
the current trace buffer merged with the kernel log. In the trace view <kbd>&lt;F7&gt;</kbd> selects what is shown,
<kbd>/</kbd> searches and <kbd>p</kbd> jumps between request and response. <kbd>&lt;F8&gt;</kbd> saves everything as the
HTML page described above. The packet view shows what a
write changes too. Rows that look like a problem are marked
with `!`. Sideband register accesses and router operations are shown on the row
where they end, and in the packet view. <kbd>←</kbd> and <kbd>→</kbd> go to the
previous and next row without closing the packet view.

If the router is USB4, a write is also a problem if it changes vendor defined
bits of a register, or sets reserved bits that must be zero. The previous value
needs to be in the trace.

## Development

Please make sure following commands pass without warnings before
submitting patches:

```
  $ cargo fmt
  $ cargo test
  $ cargo clippy
```

## Documentation

Documentation of the library itself can be generated by running `cargo
doc`. The documentation is accessible through `target/doc/tbtools/index.html`.
