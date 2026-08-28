# Thunderbolt/USB4 debug tools
#
# Copyright (C) 2026, Intel Corporation
# Author: Mika Westerberg <westeri@kernel.org>

"""Tests that use a saved state so they don't need any hardware."""

import json
import pathlib
import select
import sys
import tempfile
import unittest
import warnings

import tbtools
from tbtools import kmsg, trace

STATE = pathlib.Path(__file__).parent / "state.json"

DROM = bytes.fromhex(
    "00000000000000000030e7a77c032f00058500004105860000430801496e74656c"
    "00080247656e3134000308000f0910048780b27e01090000000000"
)


@unittest.skipUnless(hasattr(tbtools, "tune"), "built without BPF")
class Tune(unittest.TestCase):
    def test_invalid(self):
        """These are found before the BPF program is loaded."""
        tune = tbtools.tune
        with self.assertRaises(ValueError):
            tune.credits(0x8086, 0x1234, pcie=128)
        with self.assertRaises(ValueError):
            tune.credits(0x8086, 0x1234, dp_main=0)
        with self.assertRaises(ValueError):
            tune.data_path(0x8086, 0x1234, "dp")
        with self.assertRaises(ValueError):
            tune.limit_dp(0x8086, 0x1234, [13, 64])
        with self.assertRaises(ValueError):
            tune.force_tunnel(0, 0, 1, 13)
        with self.assertRaises(ValueError):
            tune.fixup(0x8086, 0x1234, 64, order=1)
        with self.assertRaises(ValueError):
            tune.counters("sata")
        with self.assertRaises(ValueError):
            tune.counters("dma", adapter=64)
        with self.assertRaises(ValueError):
            tune.counters(hopid=0)


class SavedState(unittest.TestCase):
    def setUp(self):
        self.state = tbtools.State.read(STATE)
        self.device = self.state.find_device(0)

    def test_state(self):
        self.assertEqual(self.state.kernel, "7.4.0-rc2+")
        kinds = [device.kind for device in self.state.find_devices()]
        self.assertEqual(kinds, ["domain", "router"])

        with self.assertRaises(FileNotFoundError):
            self.state.find_device(0x501)
        with self.assertRaises(FileNotFoundError):
            tbtools.State.read("/nonexistent")

    def test_write_state(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / "state.json"
            self.state.write(path)
            state = tbtools.State.read(path)
            self.assertEqual(state.time, self.state.time)
            self.assertEqual(len(state.trace()), len(self.state.trace()))
            self.assertEqual(
                [register.value for register in state.find_device(0).registers],
                [register.value for register in self.device.registers],
            )
            with self.assertRaises(FileNotFoundError):
                self.state.write(path.parent / "nonexistent" / "state.json")

    def test_state_in_memory(self):
        contents = self.state.to_json()
        self.assertEqual(json.loads(contents)["kernel"], self.state.kernel)
        state = tbtools.State.parse(contents)
        self.assertEqual(state.to_json(), contents)
        with self.assertRaises(OSError):
            tbtools.State.parse("{}")

    def test_margining(self):
        with self.assertRaises(OSError):
            self.device.adapter(1).margining()
        with self.assertRaises(OSError):
            self.device.adapter(1).margining(retimer=1)

    def test_device(self):
        self.assertEqual(self.device.kernel_name, "0-0")
        self.assertEqual(self.device.vendor, 0x8087)
        self.assertTrue(self.device.is_host_router)
        self.assertTrue(self.device.is_saved)

        self.assertIsNone(self.device.parent_route)

        domain = self.state.find_device(domain=0)
        self.assertEqual(domain.security_level, "user")
        self.assertTrue(domain.iommu_dma_protection)
        self.assertTrue(domain.deauthorization)
        with self.assertRaises(ValueError):
            domain.registers
        with self.assertRaises(ValueError):
            domain.authorize()
        with self.assertRaises(OSError):
            self.device.authorize(False)
        with self.assertRaises(ValueError):
            self.device.authorize(False, challenge=True)
        with self.assertRaises(OSError):
            self.device.authorize(challenge=True)

        # The key is not saved.
        self.assertIsNone(self.device.key)
        with self.assertRaises(OSError):
            self.device.set_key("00" * 32)

    def test_vendor_name(self):
        self.assertEqual(tbtools.vendor_name(0x8087), "Intel")
        self.assertIsNone(tbtools.vendor_name(0))

    def test_xdomain(self):
        state = self.read_changed(
            lambda router: router.update(
                name="0-501",
                type="thunderbolt_xdomain",
                route=0x501,
                registers=None,
                adapters=None,
            )
        )
        device = state.find_device(0x501)
        self.assertEqual(device.kernel_name, "0-501")
        self.assertTrue(device.is_xdomain)
        self.assertEqual(device.parent_route, 0x1)
        with self.assertRaisesRegex(ValueError, "not a router"):
            device.registers

    def test_retimer(self):
        state = self.read_changed(
            lambda router: router.update(
                name="0-1:3.2",
                type="thunderbolt_retimer",
                route=1,
                adapter=3,
                index=2,
                registers=None,
                adapters=None,
            )
        )
        device = state.find_device(1, adapter=3, index=2)
        self.assertEqual(device.kernel_name, "0-1:3.2")
        self.assertEqual((device.adapter_number, device.index), (3, 2))
        self.assertEqual(device.parent_route, 1)
        with self.assertRaisesRegex(FileNotFoundError, "0-1:3.1"):
            state.find_device(1, adapter=3, index=1)
        with self.assertRaises(FileNotFoundError):
            state.find_device(1)
        for args in ({"adapter": 3}, {"index": 2}):
            with self.assertRaises(ValueError):
                state.find_device(1, **args)
        with self.assertRaises(ValueError):
            state.find_device(adapter=3, index=2)

    def test_domain(self):
        self.assertEqual(self.state.find_device(domain=0).kind, "domain")
        with self.assertRaisesRegex(FileNotFoundError, "domain1"):
            self.state.find_device(domain=1)

    def test_register(self):
        register = self.device.register("router_cs_0")
        self.assertEqual(register.name, "ROUTER_CS_0")
        self.assertEqual(int(register), 0xa0018087)
        self.assertEqual(hex(register), "0xa0018087")
        self.assertEqual(register["Vendor ID"], 0x8087)
        self.assertIn("Product ID", register)
        self.assertNotIn("Nope", register)
        self.assertEqual(
            register.fields(), {"Vendor ID": 0x8087, "Product ID": 0xa001}
        )
        self.assertEqual(self.device.register(0).value, register.value)
        self.assertEqual(
            register._ipython_key_completions_(), ["Vendor ID", "Product ID"]
        )
        # Reading a saved state again does not change anything.
        for device in (self.device, self.device.adapter(1)):
            again = device.register(0, cached=False)
            self.assertEqual(again.value, device.register(0).value)

        with self.assertRaises(KeyError):
            register["Nope"]
        with self.assertRaises(KeyError):
            self.device.register("NOPE")
        with self.assertRaises(KeyError):
            self.device.register(0x1000)

    def test_adapter(self):
        adapter = self.device.adapter(1)
        self.assertIs(adapter, self.device.adapter(1))
        self.assertTrue(adapter.is_lane0)
        self.assertEqual(adapter.state, "CL0")
        self.assertEqual(adapter.link_generation, 3)
        self.assertTrue(adapter.has_sideband)
        # The state is from a version that did not save this.
        self.assertIsNone(adapter.has_margining)
        self.assertIs(self.device.adapter(2).has_margining, False)
        with self.assertRaises(OSError):
            adapter.margining_caps()
        self.assertIsNone(self.device.adapter(2).margining_caps())
        self.assertEqual(adapter.min_hop, 8)
        self.assertEqual(adapter.downstream_route, 1)
        self.assertIsNone(adapter.upstream_route)
        register = adapter.register("LANE_ADP_CS_1")
        self.assertEqual(register["Adapter State"], 2)
        self.assertEqual(register.value_name("Current Link Speed"), "Gen 3")

        path = adapter.paths[0]
        self.assertEqual((path.in_adapter, path.in_hop), (1, 8))
        self.assertEqual((path.out_adapter, path.out_hop), (12, 8))
        self.assertEqual(len(adapter.counter_registers), 3)

        credits = adapter.read_credits()
        pool = credits.pools[0]
        self.assertEqual((pool.name, pool.used, pool.total), ("common", 56, 118))
        self.assertEqual((credits.shared.pool, credits.shared.credits), ("common", 14))
        # The kernel did not have these for the other one.
        self.assertIsNone(self.device.adapter(2).read_credits())

        with self.assertRaises(KeyError):
            self.device.adapter(50)

    def test_inactive_adapter(self):
        adapter = self.device.adapter(11)
        self.assertEqual(adapter.kind, "Inactive")
        self.assertEqual(adapter.registers, [])
        self.assertEqual(adapter.paths, [])
        self.assertEqual(adapter.counter_registers, [])

    def test_write(self):
        adapter = self.device.adapter(1)
        before = adapter.register("LANE_ADP_CS_1").value

        # Nothing can be written to a saved state.
        with self.assertRaises(OSError):
            adapter.write("LANE_ADP_CS_1", {"Lane Disable": 1})
        with self.assertRaises(OSError):
            self.device.write("ROUTER_CS_5", 0)
        with self.assertRaises(OSError):
            adapter.write_path(16, 0)
        with self.assertRaises(OSError):
            adapter.clear_counters()
        with self.assertRaises(OSError):
            self.device.run_operation(0x22, metadata=0)
        self.assertEqual(adapter.register("LANE_ADP_CS_1").value, before)

    def test_router_operation_arguments(self):
        run = self.device.run_operation

        # These are fine, but cannot be run.
        for operation in ("NVM Read", "nvm-read", 0x22):
            with self.assertRaisesRegex(OSError, "saved"):
                run(operation, {"NVM Offset": 2, "Length": 1})
        with self.assertRaisesRegex(OSError, "saved"):
            run("Get NVM Sector Size")
        with self.assertRaisesRegex(OSError, "saved"):
            run(0x1234, metadata=1)

        with self.assertRaises(KeyError):
            run("Read NVM")
        with self.assertRaises(KeyError):
            run(0x1234, {"Length": 1})
        with self.assertRaisesRegex(ValueError, "needs parameter NVM Offset"):
            run("NVM Read", {"Length": 1})
        with self.assertRaisesRegex(ValueError, "does not fit"):
            run("NVM Read", {"NVM Offset": 0, "Length": 17})

    def test_router_operations(self):
        operations = tbtools.router_operations()

        self.assertEqual(operations["NVM Read"], {"NVM Offset": [], "Length": ["16"]})
        self.assertEqual(operations["Get NVM Sector Size"], {})
        self.assertIn("all", operations["Get Capabilities"]["Capability Index"])
        with self.assertRaisesRegex(OSError, "saved"):
            self.device.run_operation("Get Capabilities", {"Capability Index": "all"})

    def test_port_operations(self):
        port = tbtools.port_operations()
        retimer = tbtools.port_operations(retimer=True)

        self.assertIn("prbs31", port["START_BER_TEST"]["pattern"])
        self.assertIn("rx0", port["START_BER_TEST"]["adapter"])
        self.assertEqual(port["START_BER_TEST"]["port"], [])
        self.assertEqual(retimer["START_BER_TEST"]["port"], ["local", "remote"])

    def test_write_arguments(self):
        adapter = self.device.adapter(1)

        with self.assertRaises(KeyError):
            adapter.write("LANE_ADP_CS_1", {"Nope": 1})
        with self.assertRaises(KeyError):
            adapter.write("NOPE", 0)
        with self.assertRaises(ValueError):
            adapter.write("LANE_ADP_CS_1", {"Lane Disable": 2})
        with self.assertRaises(OverflowError):
            adapter.write("LANE_ADP_CS_1", 1 << 32)
        with self.assertRaises(TypeError):
            adapter.write("LANE_ADP_CS_1", "1")

    def test_write_warning(self):
        with warnings.catch_warnings():
            warnings.simplefilter("error")
            with self.assertRaisesRegex(UserWarning, "read-only.*Vendor ID"):
                self.device.write("ROUTER_CS_0", {"Vendor ID": 1})

    def test_sideband(self):
        sideband = self.device.adapter(1).sideband()
        self.assertFalse(sideband.is_retimer)
        register = sideband.register("Vendor ID")
        self.assertEqual(register["Vendor ID"], 0x8087)
        self.assertEqual(register.data, b"\x87\x80\0\0")
        self.assertEqual(register.dwords, [0x8087])
        self.assertEqual(
            sideband.register("Vendor ID", cached=False).dwords, register.dwords
        )

        self.assertIsNone(sideband.managed)
        with self.assertRaises(OSError):
            sideband.reserve()
        with self.assertRaises(OSError):
            sideband.set_managed(True)
        with self.assertRaises(OSError):
            sideband.write("Metadata", 0)
        with self.assertRaises(OSError):
            sideband.run("START_BER_TEST", {"adapter": "rx0", "pattern": "prbs31"})
        with self.assertRaises(ValueError):
            sideband.run("START_BER_TEST", {"adapter": "rx9"})
        with self.assertRaises(ValueError):
            sideband.run("NOT_KNOWN")

    def read_changed(self, change):
        """Reads the state after `change` has been called for the host router."""
        state = json.loads(STATE.read_text())
        change(state["devices"][-1])
        with tempfile.NamedTemporaryFile("w", suffix=".json") as output:
            json.dump(state, output)
            output.flush()
            return tbtools.State.read(output.name)

    def read_drom(self, drom):
        state = self.read_changed(lambda router: router.update(drom=drom.hex()))
        return state.find_device(0).read_drom()

    def test_drom(self):
        drom = self.read_drom(DROM)
        self.assertEqual(drom.version, 3)
        self.assertEqual(drom.crc32, 0x7ca7e730)
        self.assertTrue(drom.is_crc32_valid)
        self.assertFalse(drom.is_tb3_compatible)
        self.assertIsNone(drom.uuid)
        self.assertEqual(drom.bytes, DROM)
        self.assertEqual(bytes(drom), drom.header + drom.body)

        entries = drom.entries()
        self.assertEqual(b"".join(entry.bytes for entry in entries), drom.body)
        self.assertEqual(entries[0].offset, 16)
        self.assertTrue(entries[0].is_adapter)
        self.assertEqual(entries[0]["adapter_num"], 5)
        self.assertEqual(entries[2].fields(), {"value": "Intel"})
        product = entries[-1]
        self.assertEqual(product.kind, "ProductDescriptor")
        self.assertTrue(product.is_generic)
        self.assertEqual(product["product"], 0x7eb2)
        self.assertEqual(product["usb4_version"], "4.10")
        self.assertEqual(product["fw_version"], "9.1")
        self.assertIn("hw_revision", product)
        with self.assertRaises(KeyError):
            product["Nope"]

        with self.assertRaises(FileNotFoundError):
            self.device.read_drom()

    def test_invalid_drom(self):
        for length in (0, 1, 0xff):
            drom = bytearray(DROM)
            drom[16] = length
            drom = self.read_drom(drom)
            self.assertFalse(drom.is_crc32_valid)
            (entry,) = drom.entries()
            self.assertEqual(entry.kind, "Unknown")
            self.assertEqual(entry.bytes, drom.body)

    def test_tunnels(self):
        # The path in the state goes to an adapter that is not there.
        self.assertEqual(self.state.find_tunnels(), [])

        def add_dma_tunnel(router):
            lane, _, nhi = router["adapters"]
            path_cs_0 = next(r for r in lane["paths"] if r["offset"] == 16)
            nhi["type"] = "Host Interface"
            nhi["registers"] = [
                dict(r, value=2) if r["name"] == "ADP_CS_2" else r
                for r in lane["registers"]
                if r["name"].startswith("ADP_CS_")
            ]
            # Between HopID 8 of adapters 11 and 1.
            nhi["paths"] = [dict(path_cs_0, value=0x80400808)]
            path_cs_0["value"] = 0x80405808

        state = self.read_changed(add_dma_tunnel)
        self.assertEqual(state.find_tunnels(domain=1), [])
        (tunnel,) = state.find_tunnels(domain=0)
        self.assertEqual(tunnel.kind, "DMA")
        self.assertEqual(tunnel.direction, "downstream")
        self.assertTrue(tunnel.bidirectional)
        self.assertIsNone(tunnel.details())
        self.assertEqual(repr(tunnel), "<Tunnel DMA 0-0:11 -> 0-0:1>")
        self.assertEqual([path.name for path in tunnel.paths], ["DMA TX", "DMA RX"])
        self.assertIs(tunnel.paths[1].dst_adapter, tunnel.src_adapter)

        (hop,) = tunnel.paths[1].hops
        self.assertIs(hop.device, tunnel.src_device)
        self.assertIs(hop.in_adapter, tunnel.src_device.adapter(1))
        self.assertEqual((hop.in_hop, hop.out_hop), (8, 8))
        self.assertEqual(hop.in_adapter.register("LANE_ADP_CS_1")["Adapter State"], 2)

    def test_trace(self):
        entries = self.state.trace()
        self.assertEqual(entries[0].pdf, "Write Request")
        self.assertEqual(entries[0].route, 0x701)
        self.assertEqual(entries[0].fields[1].name, "Route String Low")
        self.assertEqual(entries[0].fields[1].value, 0x701)

        # The adapter is not in the state.
        with self.assertRaises(ValueError):
            entries[0].registers(self.device)
        (register,) = entries[0].registers()
        self.assertEqual(register.offset, 0x91)
        self.assertEqual(int(register), 0x80320400)

        messages = self.state.dmesg()
        self.assertIn("thunderbolt", messages[0].text)

    def test_operations_in_trace(self):
        def packet(ms, write, offset, value, adapter=0, space=2):
            function = (
                "tb_tx: type=TB_CFG_PKG_WRITE,"
                if write
                else "tb_rx: type=TB_CFG_PKG_READ, dropped=0,"
            )
            address = space << 25 | adapter << 19 | 1 << 13 | offset
            return (
                f"     kworker/0:1-10      [000] .....    1.{ms:03}000: {function} size=4,"
                f" domain=0, route=0, offset={offset:#x}, len=1, port={adapter},"
                f" config={space:#x}, seq=0,"
                f" data=[0x00000000, 0x00000000, {address:#010x}, {value:#010x}]"
            )

        def operations(*packets):
            contents = json.loads(STATE.read_text())
            contents["trace"] = [packet(*p) for p in packets]
            state = tbtools.State.parse(json.dumps(contents))
            return state.port_operations(), state.router_operations()

        self.assertEqual(operations(), ([], []))

        port, (operation,) = operations(
            (0, True, 25, 0x10), (0, True, 26, 0x80000022), (1, False, 26, 0x00000022)
        )
        self.assertEqual(port, [])
        self.assertEqual((operation.name, operation.opcode), ("NVM Read", 0x22))
        self.assertEqual((operation.domain, operation.route), (0, 0))
        self.assertEqual((operation.metadata, operation.polls), (0x10, 1))
        self.assertEqual((operation.status, operation.completion_status), ("success", 0))
        self.assertAlmostEqual(operation.ended - operation.started, 0.001)

        # PORT_CS_1 of adapter 1 with the opcode register of the first retimer.
        address = self.device.adapter(1).register("PORT_CS_1").offset
        gnss = int.from_bytes(b"GNSS", "little")
        packets = [
            (0, True, address + 1, gnss, 1, 1),
            (0, True, address, 0x81120408, 1, 1),
            (0, False, address, 0x01120408, 1, 1),
        ]
        for ms in range(5, 500, 5):
            packets += [
                (ms, True, address, 0x80120408, 1, 1),
                (ms, False, address, 0x00120408, 1, 1),
                (ms, False, address + 1, gnss, 1, 1),
            ]
        (operation,), router = operations(*packets)
        self.assertEqual(router, [])
        self.assertEqual(operation.name, "GET_NVM_SECTOR_SIZE")
        self.assertEqual((operation.route, operation.adapter), (0, 1))
        self.assertEqual((operation.target, operation.retimer), ("retimer", 1))
        self.assertEqual((operation.status, operation.polls), ("timed out", 99))
        self.assertAlmostEqual(operation.ended - operation.started, 0.495)

        contents = json.loads(STATE.read_text())
        del contents["trace"]
        state = tbtools.State.parse(json.dumps(contents))
        self.assertIsNone(state.port_operations())
        self.assertIsNone(state.router_operations())

    def test_kmsg(self):
        with tempfile.NamedTemporaryFile("w", suffix=".log") as output:
            output.write("[    1.500000] thunderbolt 0-0: hello\n")
            output.flush()
            (message,) = kmsg.read(output.name)
        self.assertEqual(message.timestamp, 1.5)
        self.assertEqual(message.text, "thunderbolt 0-0: hello")
        self.assertIsNone(message.level)

        with self.assertRaises(FileNotFoundError):
            kmsg.read("/nonexistent")

    def test_trace_file(self):
        lines = [
            "tbdump-1 [003] ..... 1.000002: tb_tx: type=TB_CFG_PKG_WRITE, size=4, "
            "domain=0, route=0, offset=0x5, len=1, port=0, config=0x2, seq=0, "
            "data=[0x00000000, 0x00000000, 0x04002005, 0x00000003]",
            "tbdump-1 [003] ..... 1.000003: tb_tx: type=TB_CFG_PKG_WRITE, size=4, "
            "domain=0, route=0, offset=0x37, len=1, port=1, config=0x1, seq=0, "
            "data=[0x00000000, 0x00000000, 0x02082037, 0x00004000]",
        ]
        with tempfile.NamedTemporaryFile("w", suffix=".out") as output:
            output.write("\n".join(lines) + "\n")
            output.flush()
            entries = trace.read(output.name)

        self.assertEqual([entry.config_space for entry in entries], ["Router", "Adapter"])
        (register,) = entries[0].registers()
        self.assertIsNone(register.name)
        (register,) = entries[0].registers(self.device)
        self.assertEqual(register.name, "ROUTER_CS_5")
        (register,) = entries[1].registers(self.device)
        self.assertEqual(register.name, "LANE_ADP_CS_1")
        self.assertEqual(register["Lane Disable"], 1)

        with self.assertRaises(FileNotFoundError):
            trace.read("/nonexistent")


@unittest.skipUnless(sys.platform == "linux", "needs udev")
class Monitor(unittest.TestCase):
    def test_no_events(self):
        monitor = tbtools.Monitor()
        self.assertEqual(monitor.read(0), [])
        self.assertEqual(monitor.read(timeout=0.01), [])
        readable, _, _ = select.select([monitor], [], [], 0)
        self.assertEqual(readable, [])
        self.assertIs(iter(monitor), monitor)

    def test_kind(self):
        tbtools.Monitor("router")
        with self.assertRaises(ValueError):
            tbtools.Monitor(kind="adapter")


if __name__ == "__main__":
    unittest.main()
