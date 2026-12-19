# canbus-socketcan

Linux SocketCAN backend for the [`canbus`](https://crates.io/crates/canbus)
crate family (interface name `"socketcan"`).

Opens kernel CAN network interfaces such as `can0` or `vcan0`. Configure the
interface with `ip link` before opening it. The crate builds on every
platform; outside Linux, opening a bus fails with an error. Most applications
should use this through `canbus` rather than directly.

License: MIT
