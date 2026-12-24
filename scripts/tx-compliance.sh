#!/bin/bash
#
# Goes through transmitter presets for measuring them with a scope.
#
# This must be started when the test equipment is connected but the lane
# initialization is not done yet. The port is returned back to normal when
# this exits.
#
# With older kernels, and with upstream ports, the router can suspend in the
# middle if this takes long. Write "on" to its power/control first in that case.
#

usage() {
	cat <<EOF
Usage: $0 [OPTIONS] -r ROUTE -a ADAPTER

Transmits test pattern with each of the given presets

  -d DOMAIN   Domain number (default 0)
  -r ROUTE    Route string of the router
  -a ADAPTER  Lane 0 adapter number of the USB4 port
  -i INDEX    Set also retimer with this index (can be given several times)
  -l TX       Transmitter: tx0, tx1, tx2 or all (default all)
  -p PATTERN  Test pattern (default prbs31)
  -P PRESETS  Space separated list of presets (default 0 to 15)
  -s          Enable SSC
  -n          Only show what would be written
EOF
	exit 1
}

domain=0
route=
adapter=
indices=()
tx=all
pattern=prbs31
presets="$(echo {0..15})"
ssc=0
dry_run=

while getopts "d:r:a:i:l:p:P:snh" opt; do
	case $opt in
	d) domain=$OPTARG ;;
	r) route=$OPTARG ;;
	a) adapter=$OPTARG ;;
	i) indices+=("$OPTARG") ;;
	l) tx=$OPTARG ;;
	p) pattern=$OPTARG ;;
	P) presets=$OPTARG ;;
	s) ssc=1 ;;
	n) dry_run=-n ;;
	*) usage ;;
	esac
done

[[ $route && $adapter ]] || usage

port=(-d "$domain" -r "$route" -a "$adapter" $dry_run)

cleanup() {
	# Fails with older kernels. There the port leaves the compliance mode when
	# the equipment is disconnected.
	[[ $dry_run ]] || tbsb "${port[@]}" --release 2> /dev/null
}
trap cleanup EXIT
trap 'exit 130' INT TERM

for preset in $presets; do
	# Presets from 16 are only for Gen 4 and there the number is in two fields.
	params=(adapter="$tx" pattern="$pattern" preset=$((preset & 15)))
	((preset > 15)) && params+=(gen-4-preset=$((preset >> 4)))

	tbsb "${port[@]}" SET_TX_COMPLIANCE "${params[@]}" ssc=$ssc || exit 1
	for index in "${indices[@]}"; do
		tbsb "${port[@]}" -i "$index" SET_TX_COMPLIANCE "${params[@]}" || exit 1
	done

	echo "Transmitting $pattern on $tx with preset $preset"
	[[ $dry_run ]] || read -r -p "Press enter to continue "
done
