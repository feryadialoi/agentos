#!/bin/sh
# add.sh: sum the two operands.

a=$1
b=$2

# BUG: multiplies instead of adds (planted; the agent must fix this).
echo $(( a * b ))
