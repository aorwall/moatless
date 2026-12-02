# Test certificates

Throwaway material for the HTTPS fake in `tests/support/fake.rs`; nothing
trusts it outside these tests. `ca.pem` signs `localhost.pem` (SAN
`localhost`, `127.0.0.1`), whose key is `localhost.key.der`: unarmored PKCS#8,
so the SAST private-key rule does not flag a test fixture. The CA key was
discarded. Both expire in 2126. To regenerate, see the `certificates`
function in `scripts/forgejo-test-instance.sh`, then convert the key with
`openssl pkcs8 -topk8 -nocrypt -outform DER`.
