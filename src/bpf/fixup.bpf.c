/*
 * BPF hooks for doing various fixups
 *
 * Copyright (C) 2026, Intel Corporation
 * Author: Mika Westerberg <westeri@kernel.org>
 */

#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

#define EOPNOTSUPP		95

#define TB_TYPE_PORT		0x000001
#define TB_TYPE_DP_IN		0x0e0101
#define TB_TYPE_DP_OUT		0x0e0102
#define TB_TYPE_NHI		0x000002
#define TB_TYPE_PCIE_DOWN	0x100101
#define TB_TYPE_PCIE_UP		0x100102
#define TB_TYPE_USB3_GX_DOWN	0x200101
#define TB_TYPE_USB3_GX_UP	0x200102
#define TB_TYPE_USB3_GT_DOWN	0x210101
#define TB_TYPE_USB3_GT_UP	0x210102

#define TB_CL0S			(1 << 0)
#define TB_CL1			(1 << 1)
#define TB_CL2			(1 << 2)

#define USB3_GX_CREDITS		(1 << 0)
#define DP_AUX_CREDITS		(1 << 1)
#define DP_MAIN_CREDITS		(1 << 2)
#define PCIE_CREDITS		(1 << 3)
#define DMA_CREDITS		(1 << 4)
#define USB3_GT_CREDITS		(1 << 5)

#define PATH_PCIE		1
#define PATH_USB3		2
#define PATH_DP			3
#define PATH_DMA		4

const volatile u32 credits_mask;

const volatile u8 usb3_gx_credits;
const volatile u8 dp_aux_credits;
const volatile u8 dp_main_credits;
const volatile u8 pcie_credits;
const volatile u8 dma_credits;
const volatile u8 usb3_gt_credits;

const volatile bool apply_quirks;
const volatile u32 quirks;

const volatile bool apply_dp_limit;
const volatile u16 dp_limit_vendor;
const volatile u16 dp_limit_device;
const volatile u64 dp_limit_adapters;

const volatile bool apply_clx;
const volatile u8 clx_domain;
const volatile u64 clx_route;
const volatile u8 clx_states;

const volatile bool apply_data_path;
const volatile u8 data_path;

/* Zero means any except for the domain and the route */
const volatile bool apply_counters;
const volatile u8 counters_domain;
const volatile u8 counters_kind;
const volatile bool counters_any_route;
const volatile u64 counters_route;
const volatile u8 counters_adapter;
const volatile u16 counters_hopid;

struct adapter_fixup {
	u8 adapter;
	u8 order;
	u8 power_rank;
	u8 performance_rank;
	u8 embedded;
	u8 shared_buffering;
};

// Dummy instance to get skeleton to generate definition for `struct adapter_fixup`
struct adapter_fixup _fixup = {0};

struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__type(key, u32);
	__type(value, struct adapter_fixup);
	__uint(max_entries, 64);
} fixups SEC(".maps");

struct tunnel {
	u64 src_route;
	u64 dst_route;
	u8 domain;
	u8 src_adapter;
	u8 dst_adapter;
	u8 padding[5];
};

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__type(key, u32);
	__type(value, struct tunnel);
	__uint(max_entries, 10);
} tunnels SEC(".maps");

static inline u64 tb_route(const struct tb_switch *sw)
{
       return ((u64)sw->config.route_hi << 32) | sw->config.route_lo;
}

static inline bool tb_port_is_null(const struct tb_port *port)
{
	return port->port && port->config.type == TB_TYPE_PORT;
}

static inline bool tb_port_is_dpin(const struct tb_port *port)
{
	return port->config.type == TB_TYPE_DP_IN;
}

static inline bool tb_port_is_dpout(const struct tb_port *port)
{
	return port->config.type == TB_TYPE_DP_OUT;
}

SEC("struct_ops/switch_fixup")
void BPF_PROG(switch_fixup, struct tb_switch *sw)
{
	u64 route = tb_route(sw);

	if ((credits_mask & USB3_GX_CREDITS) &&
	    sw->max_usb3_gx_credits != usb3_gx_credits) {
		sw->max_usb3_gx_credits = usb3_gx_credits;
		bpf_printk("%llx: USB3 Gen X credits: %d\n", route, usb3_gx_credits);
	}
	if ((credits_mask & DP_AUX_CREDITS) &&
	    sw->min_dp_aux_credits != dp_aux_credits) {
		sw->min_dp_aux_credits = dp_aux_credits;
		bpf_printk("%llx: DP AUX credits: %d\n", route, dp_aux_credits);
	}
	if ((credits_mask & DP_MAIN_CREDITS) &&
	    sw->min_dp_main_credits != dp_main_credits) {
		sw->min_dp_main_credits = dp_main_credits;
		bpf_printk("%llx: DP main credits: %d\n", route,
			   dp_main_credits);
	}
	if ((credits_mask & PCIE_CREDITS) &&
	    sw->max_pcie_credits != pcie_credits) {
		sw->max_pcie_credits = pcie_credits;
		bpf_printk("%llx: PCIe credits: %d\n", route, pcie_credits);
	}
	/* Only applies to host router */
	if (!route && (credits_mask & DMA_CREDITS) &&
	    sw->max_dma_credits != dma_credits) {
		sw->max_dma_credits = dma_credits;
		bpf_printk("%llx: DMA credits: %d\n", route, dma_credits);
	}
	if ((credits_mask & USB3_GT_CREDITS) &&
	    sw->max_usb3_gt_credits != usb3_gt_credits) {
		sw->max_usb3_gt_credits = usb3_gt_credits;
		bpf_printk("%llx: USB3 Gen T credits: %d\n", route, usb3_gt_credits);
	}
	if (apply_quirks && quirks != sw->quirks) {
		sw->quirks = quirks;
		bpf_printk("%llx: quirks updated: %x\n", route, quirks);
	}
	if (apply_data_path && sw->data_path != data_path) {
		sw->data_path = data_path;
		bpf_printk("%llx: data path updated: %d\n", route, data_path);
	}
}

SEC("struct_ops/port_fixup")
void BPF_PROG(port_fixup, struct tb_port *port)
{
	u64 route = tb_route(port->sw);
	struct adapter_fixup *fixup;
	u32 adapter = port->port;

	fixup = bpf_map_lookup_elem(&fixups, &adapter);
	if (!fixup)
		return;

	if (tb_port_is_dpin(port)) {
		if (fixup->order < 255 && fixup->order != port->order) {
			port->order = fixup->order;
			bpf_printk("%llx:%d: order updated: %d\n", route, port->port,
				   port->order);
		}
		if (fixup->power_rank < 255 && fixup->power_rank != port->power_rank) {
			port->power_rank = fixup->power_rank;
			bpf_printk("%llx:%d: power rank updated: %d\n", route,
				   port->port, port->power_rank);
		}
		if (fixup->performance_rank < 255 &&
		    fixup->performance_rank != port->performance_rank) {
			port->performance_rank = fixup->performance_rank;
			bpf_printk("%llx:%d: performance rank updated: %d\n", route,
				   port->port, port->performance_rank);
		}
	} else if (tb_port_is_null(port)) {
		if (fixup->embedded < 255 && fixup->embedded != port->embedded) {
			port->embedded = fixup->embedded;
			bpf_printk("%llx:%d: embedded link updated: %d\n", route,
				   port->port, port->embedded);
		}
		if (fixup->shared_buffering < 255 &&
		    fixup->shared_buffering != port->shared_buffering) {
			port->shared_buffering = fixup->shared_buffering;
			bpf_printk("%llx:%d: shared buffering updated: %d\n", route,
				   port->port, port->shared_buffering);
		}
	}
}

SEC("struct_ops/clx_preference")
int BPF_PROG(clx_preference, const struct tb_switch *sw)
{
	u64 route = tb_route(sw);

	if (!apply_clx)
		return -EOPNOTSUPP;

	if (sw->tb->index != clx_domain)
		return -EOPNOTSUPP;

	/* Let the driver decide for the other routers */
	if (clx_route && route != clx_route)
		return -EOPNOTSUPP;

	bpf_printk("%llx: preferred CL states: %#x\n", route, clx_states);
	return clx_states;
}

struct lookup {
	const struct tb_port *src;
	const struct tb_port *dst;
	int result;
};

static long
tunnel_lookup(struct bpf_map *map, const void *key, void *value, void *ctx)
{
	const struct tunnel *tunnel = value;
	const struct tb_port *src, *dst;
	struct lookup *lookup = ctx;

	src = lookup->src;
	dst = lookup->dst;

	if (src->sw->tb->index != tunnel->domain ||
	    dst->sw->tb->index != tunnel->domain)
		return 0;

	/*
	 * Only the entries for this source adapter are relevant. Note the
	 * unused entries of the map are zeroed and adapter 0 is never a
	 * valid adapter.
	 */
	if (tb_route(src->sw) != tunnel->src_route ||
	    src->port != tunnel->src_adapter)
		return 0;

	if (tb_route(dst->sw) == tunnel->dst_route &&
	    dst->port == tunnel->dst_adapter) {
		bpf_printk("preferred tunnel %llx:%u <-> %llx:%u\n",
			   tb_route(src->sw), src->port,
			   tb_route(dst->sw), dst->port);
		lookup->result = 1;
	} else {
		/* Reserved for another destination adapter */
		bpf_printk("%llx:%u reserved, rejecting %llx:%u\n",
			   tb_route(src->sw), src->port,
			   tb_route(dst->sw), dst->port);
		lookup->result = 0;
	}

	return 1;
}

SEC("struct_ops/tunnel_preference")
int BPF_PROG(tunnel_preference, const struct tb_port *src,
	     const struct tb_port *dst)
{
	struct lookup lookup = {
		.src = src,
		.dst = dst,
		.result = -EOPNOTSUPP,
	};

	bpf_for_each_map_elem(&tunnels, tunnel_lookup, &lookup, 0);
	if (lookup.result != -EOPNOTSUPP)
		return lookup.result;

	if (apply_dp_limit && tb_port_is_dpout(dst) &&
	    dst->sw->vendor == dp_limit_vendor &&
	    dst->sw->device == dp_limit_device &&
	    !(dp_limit_adapters & (1ULL << (dst->port & 63)))) {
		bpf_printk("%llx:%u not allowed for DP tunneling\n",
			   tb_route(dst->sw), dst->port);
		return 0;
	}

	return -EOPNOTSUPP;
}

static inline u8 path_kind(const struct tb_port *src)
{
	switch (src->config.type) {
	case TB_TYPE_PCIE_DOWN:
	case TB_TYPE_PCIE_UP:
		return PATH_PCIE;
	case TB_TYPE_USB3_GX_DOWN:
	case TB_TYPE_USB3_GX_UP:
	case TB_TYPE_USB3_GT_DOWN:
	case TB_TYPE_USB3_GT_UP:
		return PATH_USB3;
	case TB_TYPE_DP_IN:
	case TB_TYPE_DP_OUT:
		return PATH_DP;
	case TB_TYPE_NHI:
	case TB_TYPE_PORT:
		/* Path from the other host starts from the lane adapter */
		return PATH_DMA;
	default:
		return 0;
	}
}

static inline bool counters_match(const struct tb_port *port, int hopid)
{
	if (!counters_any_route && tb_route(port->sw) != counters_route)
		return false;
	if (counters_adapter && port->port != counters_adapter)
		return false;
	return !counters_hopid || hopid == counters_hopid;
}

SEC("struct_ops/counter_preference")
int BPF_PROG(counter_preference, const struct tb_port *src, int src_hopid,
	     const struct tb_port *dst, int dst_hopid)
{
	if (!apply_counters || src->sw->tb->index != counters_domain)
		return -EOPNOTSUPP;
	if (counters_kind && path_kind(src) != counters_kind)
		return -EOPNOTSUPP;
	if (!counters_match(src, src_hopid) && !counters_match(dst, dst_hopid))
		return -EOPNOTSUPP;

	bpf_printk("counting packets %llx:%u -> %llx:%u\n",
		   tb_route(src->sw), src->port, tb_route(dst->sw), dst->port);
	return 1;
}

SEC(".struct_ops.link")
struct tb_bpf_ops fixup_ops = {
	.switch_fixup = (void *)switch_fixup,
	.port_fixup = (void *)port_fixup,
	.clx_preference = (void *)clx_preference,
	.tunnel_preference = (void *)tunnel_preference,
	.counter_preference = (void *)counter_preference,
};

char _license[] SEC("license") = "GPL";
