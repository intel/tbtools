#!/bin/bash
#
# Runs receiver bit error rate test between two USB4 ports of the same router.
#
# Connect the ports with a cable. Can be used with a single port as well if it
# has a loopback dongle connected. Test equipment is not needed.
#

usage() {
	cat <<EOF
Usage: $0 [OPTIONS] -a ADAPTER [-b ADAPTER]

Runs receiver BER test over a cable between two USB4 ports

  -d DOMAIN   Domain number (default 0)
  -r ROUTE    Route string of the router (default 0)
  -a ADAPTER  Lane 0 adapter number of the first USB4 port
  -b ADAPTER  Lane 0 adapter number of the second USB4 port, leave out if
              the first one has a loopback dongle connected
  -t SECONDS  How long to run on each lane (default 10)

Everything connected to the ports is disconnected during the test.
EOF
	exit 1
}

die() {
	echo "Error: $*" 1>&2
	exit 1
}

domain=0
route=0
ports=()
seconds=10

while getopts "d:r:a:b:t:h" opt; do
	case $opt in
	d) domain=$OPTARG ;;
	r) route=$OPTARG ;;
	a) ports[0]=$OPTARG ;;
	b) ports[1]=$OPTARG ;;
	t) seconds=$OPTARG ;;
	*) usage ;;
	esac
done

[[ ${ports[0]} ]] || usage
[[ ${ports[0]} != "${ports[1]}" ]] || die "the ports must be different"

router=(-d "$domain" -r "$route")
debugfs=/sys/kernel/debug/thunderbolt/$domain-$route
unmanaged=()

cleanup() {
	# This also ends the compliance mode.
	for port in "${unmanaged[@]}"; do
		echo 1 > "$debugfs/port$port/managed"
	done
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Prints state of both lanes of the port.
lanes() {
	tbadapters "${router[@]}" -S | awk -F, -v a="$1" '$1 == a || $1 == a + 1 { print $3 }'
}

all_lanes() {
	local port

	for port in "${ports[@]}"; do
		lanes "$port"
	done
}

wait_for_link() {
	local i

	for ((i = 0; i < 50; i++)); do
		all_lanes | grep -qvx CL0 || return 0
		sleep 0.2
	done
	return 1
}

# This mounts debugfs too if needed.
for port in "${ports[@]}"; do
	tbget "${router[@]}" -a "$port" -s "Vendor ID" > /dev/null || exit 1
	managed=$debugfs/port$port/managed
	[[ -e $managed ]] || die "kernel does not support unmanaged ports, or $port is upstream port"
	[[ $(< "$managed") == 1 ]] || die "port $port is not managed already"
done

for port in "${ports[@]}"; do
	unmanaged+=("$port")
	echo 0 > "$debugfs/port$port/managed" || exit 1
done

wait_for_link || die "link is not up: $(all_lanes | paste -sd ' ')"

for port in "${ports[@]}"; do
	speed=$(tbget "${router[@]}" -a "$port" "LANE_ADP_CS_1.Current Link Speed") || exit 1
	case $speed in
	0x8) speed="Gen 2" ;;
	0x4) speed="Gen 3" ;;
	*) die "only Gen 2 and Gen 3 links are supported" ;;
	esac
	echo "Port $port: $speed"
done

# When one end starts sending the pattern the other one loses the link. Set
# both so that neither of them gives up.
for port in "${ports[@]}"; do
	tbsb "${router[@]}" -a "$port" SET_TX_COMPLIANCE adapter=all pattern=prbs31 ssc=1 || exit 1
done

# The result is not valid if nothing is received.
check_link() {
	local port

	if all_lanes | grep -qvxE "CL0|Training/Bonding"; then
		die "link went down: $(all_lanes | paste -sd ' ')"
	fi
	for port in "${ports[@]}"; do
		tbget "${router[@]}" -a "$port" -s "Vendor ID" > /dev/null || exit 1
	done
}

sleep 1

result=0
for port in "${ports[@]}"; do
	for rx in rx0 rx1; do
		check_link
		echo
		echo "Port $port $rx"
		"${0%/*}/ber-test.sh" "${router[@]}" -a "$port" -l "$rx" -p prbs31 \
			-t "$seconds" || result=1
	done
done

exit $result
