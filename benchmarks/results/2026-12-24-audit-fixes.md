# Cost of the audit fixes, and brotli quality

2026-12-24. `main` (04d023c) against the audit fixes (cd22037), Churust only, on
`run_sharded`. Linux in Docker on an Apple Silicon Mac; server pinned to CPUs
0-7, `wrk` to 8-11, `-t4 -c64`, 3 s warm-up then 8 s measured, `/plaintext`,
seven rounds with the order alternating. The host was not idle.

| Workload | main req/s | fixes req/s | paired delta, median (range) | CPU µs/req | p99 ms |
|---|---:|---:|---|---|---|
| Keep-alive | 494,887 | 460,118 | -3.9% (-11.8 to +8.4) | 9.46 / 10.17 | 3.17 / 4.09 |
| Pipelined, depth 16 | 4,067,712 | 3,960,521 | -3.1% (-7.0 to +0.2) | 1.64 / 1.72 | n/a |
| New connection per request | 144,800 | 143,404 | -1.4% (-2.0 to +5.7) | 31.45 / 31.65 | 0.65 / 0.73 |

Keep-alive is inconclusive: the first four rounds ran near 450k and the last
three near 670k. One pipelined round of the fixes had 60 socket timeouts. `wrk`
reports no latency under the pipelining script.

## Brotli quality

1,931,148 bytes of synthetic, repetitive JSON, `brotli` command-line tool (the C
implementation, not the Rust crate Churust uses), best of three.

| Quality | seconds | output bytes |
|---|---:|---:|
| 4 | 0.011 | 227,137 |
| 5 | 0.020 | 167,666 |
| 6 | 0.025 | 168,288 |
| 9 | 0.049 | 116,129 |
| 11 | 2.147 | 89,039 |
| gzip -6 | 0.018 | 244,901 |

## Raw throughput lines

`R|workload|binary|req/s|CPU µs/req|p99|errors`

```text
R|keepalive|main|444109.43|9.460|3.17ms|
R|keepalive|branch|426754.98|10.168|4.09ms|
R|keepalive|branch|399505.24|10.197|4.16ms|
R|keepalive|main|453112.71|9.866|3.22ms|
R|keepalive|main|494887.38|10.470|7.20ms|
R|keepalive|branch|460118.13|10.415|8.56ms|
R|keepalive|branch|407487.82|11.350|12.43ms|
R|keepalive|main|445822.48|10.451|5.36ms|
R|keepalive|main|632016.18|8.847|795.00us|
R|keepalive|branch|684970.34|8.697|440.00us|
R|keepalive|branch|675895.97|8.723|432.00us|
R|keepalive|main|654949.33|8.533|587.00us|
R|keepalive|main|643671.98|8.723|1.33ms|
R|keepalive|branch|684499.76|8.437|338.00us|
R|pipelined|main|4019434.14|1.670|0.00us|
R|pipelined|branch|3753043.75|1.732|0.00us|Socket errors: connect 0, read 0, write 0, timeout 60
R|pipelined|branch|4043747.36|1.676|0.00us|
R|pipelined|main|4068841.81|1.695|0.00us|
R|pipelined|main|4067712.04|1.644|0.00us|
R|pipelined|branch|4077843.24|1.687|0.00us|
R|pipelined|branch|3960521.01|1.738|0.00us|
R|pipelined|main|4125671.04|1.641|0.00us|
R|pipelined|main|4085486.25|1.623|0.00us|
R|pipelined|branch|4063032.39|1.660|0.00us|
R|pipelined|branch|3751674.86|1.800|0.00us|
R|pipelined|main|4034576.41|1.669|0.00us|
R|pipelined|main|4026475.64|1.628|0.00us|
R|pipelined|branch|3901766.63|1.715|0.00us|
R|newconn|main|149976.99|29.905|593.00us|
R|newconn|branch|146929.32|30.687|643.00us|
R|newconn|branch|146457.65|30.475|631.00us|
R|newconn|main|147105.80|30.122|653.00us|
R|newconn|main|149267.34|29.890|608.00us|
R|newconn|branch|146936.36|29.893|739.00us|
R|newconn|branch|142826.49|31.844|834.00us|
R|newconn|main|144799.70|31.452|653.00us|
R|newconn|main|135690.87|32.307|4.76ms|
R|newconn|branch|143404.05|31.813|825.00us|
R|newconn|branch|141686.03|31.937|727.00us|
R|newconn|main|144060.98|31.785|663.00us|
R|newconn|main|142477.60|31.679|665.00us|
R|newconn|branch|142633.64|31.646|673.00us|
```
