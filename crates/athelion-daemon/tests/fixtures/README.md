# Test fixtures

`test-cert.pem` and `test-key.pem` are a self-signed certificate for
`localhost` and `127.0.0.1` with its private key. They were generated for
the HTTPS test in `tests/tls.rs` only, protect nothing, and must never be
used to serve anything.
