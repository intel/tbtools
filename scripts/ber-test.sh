#!/bin/bash
#
# Runs receiver bit error rate test on a USB4 port or retimer.
#
# The link must be up, and the other end must transmit the same pattern.
#

usage() {
	cat <<EOF
Usage: $0 [OPTIONS] -r ROUTE -a ADAPTER

Runs receiver BER test on USB4 port or retimer

  -d DOMAIN   Domain number (default 0)
  -r ROUTE    Route string of the router
  -a ADAPTER  Lane 0 adapter number of the USB4 port
  -i INDEX    Run on retimer instead of the USB4 port
  -l RX       Receiver to test: rx0, rx1 or rx2 (default rx0)
  -p PATTERN  Test pattern (default prbs31, or prts19-pre-coded for Gen 4)
  -t SECONDS  How long to run (default 10)
  -b          Count error bursts that restart instead of bit errors (Gen 2 and
              Gen 3 only, optional for the hardware)
EOF
	exit 1
}

die() {
	echo "Error: $*" 1>&2
	exit 1
}

domain=0
route=
adapter=
index=
rx=rx0
pattern=
seconds=10
burst=

while getopts "d:r:a:i:l:p:t:bh" opt; do
	case $opt in
	d) domain=$OPTARG ;;
	r) route=$OPTARG ;;
	a) adapter=$OPTARG ;;
	i) index=$OPTARG ;;
	l) rx=$OPTARG ;;
	p) pattern=$OPTARG ;;
	t) seconds=$OPTARG ;;
	b) burst=1 ;;
	*) usage ;;
	esac
done

[[ $route && $adapter ]] || usage
[[ $seconds =~ ^[1-9][0-9]*$ ]] || die "invalid time: $seconds"
[[ $burst && $rx == rx2 ]] && die "burst test is only for rx0 and rx1"

port=(-d "$domain" -r "$route" -a "$adapter")
control=/sys/bus/thunderbolt/devices/$domain-$route/power/control
saved_control=
running=

end_test() {
	tbsb "${port[@]}" ${index:+-i "$index"} -S END_BER_TEST adapter="$rx"
}

end_burst_test() {
	tbsb "${port[@]}" ${index:+-i "$index"} -S END_BURST_TEST adapter="${rx/rx/lane-}"
}

cleanup() {
	# No other port operations are allowed until the test is stopped.
	[[ $running ]] && end_test > /dev/null
	[[ $saved_control ]] && echo "$saved_control" > "$control"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Number of bits (trits in Gen 4) in each unit that is counted.
speed=$(tbget "${port[@]}" "LANE_ADP_CS_1.Current Link Speed") || exit 1
case $speed in
0x8 | 0x4)
	unit=bit
	size=32
	max_errors=65535
	: "${pattern:=prbs31}"
	;;
0x2)
	[[ $burst ]] && die "burst test is only for Gen 2 and Gen 3 links"
	unit=trit
	size=7
	max_errors=4294967295
	: "${pattern:=prts19-pre-coded}"
	;;
*)
	die "link is not up"
	;;
esac

# The receiver cannot lock on the pattern in low power state.
for cl in CL0s CL1 CL2; do
	enabled=$(tbget "${port[@]}" "LANE_ADP_CS_1.$cl Enable") || exit 1
	[[ $enabled == 0x0 ]] || die "$cl is enabled, disable CL states first (thunderbolt.clx=0)"
done

# Nothing accesses the router during the test so keep it from suspending.
if [[ -w $control ]]; then
	saved_control=$(< "$control")
	echo on > "$control"
fi

echo "Running $pattern on $rx for $seconds s"

# If this times out the test may still have started.
running=1
tbsb "${port[@]}" ${index:+-i "$index"} START_BER_TEST adapter="$rx" pattern="$pattern" || exit 1

sleep "$seconds"

# If the burst operation is not supported cleanup() stops the test.
if [[ $burst ]]; then
	result=$(end_burst_test) || exit 1
else
	result=$(end_test) || exit 1
fi
running=
# The last one is only in the burst test.
IFS=, read -r _ _ _ _ _ count errors events <<< "$(sed 1d <<< "$result")"

[[ $count && $errors ]] || die "unexpected result: $result"
((count > 0)) || die "nothing was received"
# All ones. Getting here by counting takes at least most of a day.
((count < 281474976710655)) || die "no valid result, is the other end transmitting $pattern?"

total=$((count * size))
echo "Received: $total ${unit}s"

if [[ $burst ]]; then
	restarts=$errors
	echo "Error events: $events"
	echo "Burst restarts: $restarts"
	((events == 0)) || awk -v r="$restarts" -v e="$events" \
		'BEGIN { printf "Burst restart probability: %.2e\n", r / e }'
	((restarts == 0))
	exit
fi

if ((errors >= max_errors)); then
	echo "Errors: at least $errors (counter is full)"
else
	echo "Errors: $errors"
fi

awk -v e="$errors" -v t="$total" -v max="$max_errors" 'BEGIN {
	if (e == 0)
		printf "Error rate: less than %.2e\n", 1 / t
	else
		printf "Error rate: %s%.2e\n", e >= max ? "at least " : "", e / t
}'

((errors == 0))
