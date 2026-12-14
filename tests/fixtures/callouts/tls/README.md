# Test certificates for callout mTLS (5c task 3)

Throwaway EC P-256 certificates for `src/callout/client_tests.rs`, valid for 100 years. They are not secrets and protect nothing.

- `ca.crt`: the test CA. Its key was deleted after signing, so nothing else can be signed with it.
- `server.crt` and `server.key`: the callout server, for `127.0.0.1` and `localhost`, signed by `ca.crt`.
- `client.crt` and `client.key`: Garmr's client certificate (client authentication only), signed by `ca.crt`.
- `other-ca.crt`: an unrelated CA (its key also deleted), so a test can show that pinning the wrong CA fails.
