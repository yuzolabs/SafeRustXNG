# Fuzzing harnesses

Standalone `cargo-fuzz` targets exercising SafeRustXNG's parsers that consume untrusted bytes:

- `resp_reply`: Valkey / Redis RESP reply parser (`src/engines/valkey_server.rs`) fed over a loopback socket, testing bounded bulk lengths, array counts, nesting depth, and non-ASCII framing.
- `proxy_signature`: `/image_proxy` HMAC signature verification (`is_valid`) and public-URL validation (`is_public_url`) in `src/web/image_proxy.rs`.

## Running locally

Requires a nightly Rust toolchain and `cargo-fuzz`:

```bash
cargo install cargo-fuzz
cargo +nightly fuzz run resp_reply -- -max_total_time=60
cargo +nightly fuzz run proxy_signature -- -max_total_time=60
```
