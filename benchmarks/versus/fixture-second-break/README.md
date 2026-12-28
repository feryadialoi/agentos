# stockroom

Reserves goods for orders. The shop calls `reserve` once for every line of an order, and calls it again
when it got no answer, so the same line can arrive twice.

`python3 -m unittest` runs the tests.
