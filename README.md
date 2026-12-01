[![Rust](https://github.com/henriclinden/modbus-tcp2rtu/actions/workflows/rust.yml/badge.svg)](https://github.com/henriclinden/modbus-tcp2rtu/actions/workflows/rust.yml)

# Modbus TCP to RTU Bridge

This gateway allows a Modbus TCP client (master) to communicate with Modbus RTU servers (slaves). It translates between the protocols by reframing the Protocol Data Unit (PDU).

```text
       MODBUS TCP                                             MODBUS RTU
    +--------------+              GATEWAY                 +---------------+
    |              |         +---------------+            |               |
    |  TCP CLIENT  | ------> |  [MBAP PDU]   | ---------> |   RTU SERVER  |
    |   (Master)   |   TCP   |       |       |   RS485    |   (Device)    |
    |              |         |   (Strip)     |   Serial   |               |
    +--------------+         |       v       |            +---------------+
                             |   [ PDU ]     | 
                             |       |       | 
                             |    (Wrap)     | 
                             |       v       | 
                             |  [ID PDU CRC] | 
                             +---------------+
```

The gateway listens for incoming TCP connections. When a packet is received, it performs a "strip-and-wrap" process to convert the message format:

- De-encapsulation: It strips the MBAP Header (7 bytes) from the incoming Modbus TCP frame.
- Identification: It extracts the Unit ID from the MBAP header to use as the RTU Slave Address.
- Reframing: It appends a 16-bit CRC (Cyclic Redundancy Check) to the end of the PDU.
- Transmission: The resulting RTU frame is sent over the serial line to the physical hardware.

The gateway processes requests sequentially and accepts one TCP connection at a time; additional connections are immediately closed. TCP transaction and unit IDs are preserved in responses. RTU responses are checked for a matching unit, function and CRC. RTU exceptions are forwarded unchanged.

The gateway waits up to three seconds for a complete RTU response after writing the request to the serial driver. If no valid response arrives, it returns Modbus exception `0x0B` (gateway target device failed to respond). Serial I/O failures return `0x0A` (gateway path unavailable). RTU broadcasts (unit ID 0) are rejected with `0x0A` without being sent, because they have no response; reserved RTU unit IDs 248–255 are also rejected. Invalid MBAP headers close the connection; malformed known request layouts receive exception `0x03`.

The serial line is checked for an idle RTU frame interval before each request, and unexpected buffered data is discarded. RTU has no transaction ID: a response that arrives late, after another request has been sent to the same unit and function, cannot always be distinguished from the new response.

## Build
The bridge is written in Rust and compiled using Cargo.

    cargo build

This builds the bridge.

## Run Instructions
You can start the bridge right away. By default it binds to TCP port 5020 and uses `/dev/ttyUSB0` at 9600 baud, 8 data bits, no parity, one stop bit, and no flow control. The serial device must exist and be accessible.

    # Run with defaults
    cargo run --release --bin modbus-tcp2rtu
    # Run with custom arguments
    cargo run --release --bin modbus-tcp2rtu -- --tcp-bind 0.0.0.0:5020 --serial-port /dev/ttyUSB0 --baud-rate 115200

To get detailed information when running, change the log level using the RUST_LOG environment variable.

    RUST_LOG=debug cargo run --bin modbus-tcp2rtu

Open firewall (example)

    iptables -I INPUT -p tcp -m tcp --dport 5020 -j ACCEPT

## Tests

Run `cargo test --all-targets` for automated gateway tests. On Unix, the tests create their own pseudo-terminal pairs and TCP listeners; no `socat`, serial device, or manual setup is needed. They exercise a Modbus TCP client and RTU test server, as well as raw-frame and timeout handling.
