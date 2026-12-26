# Third-party routing algorithm notice

The explicit `round_robin`, `weighted_round_robin`, and `priority_fill` account
routing modes adapt the selection ideas used by
[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI), including its
round-robin, smooth weighted round-robin, and fill-first selectors.

CLIProxyAPI is distributed under the MIT License. This project uses the ideas
and a compatible implementation in its Rust native account scheduler. The
adaptation keeps the account manager's existing eligibility, quota, cooldown,
session-affinity, and concurrency checks.
