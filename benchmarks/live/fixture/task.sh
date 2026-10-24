#!/bin/sh
# The behavioral contract (do not modify with the agent's fix flow):
out=$(sh calc.sh 3 4)
[ "$out" = "7" ] || { echo "add(3,4) expected 7, got: $out"; exit 1; }
out=$(sh calc.sh 10 -4)
[ "$out" = "6" ] || { echo "add(10,-4) expected 6, got: $out"; exit 1; }
echo "all ok"
