Test-only TLS fixtures for hashu-relay's TLS tests.

- test-ca.pem: a throwaway CA (its key was discarded), copied from hashu-proxy's fixtures.
- mine-cert.pem / mine-key.pem: a leaf for localhost and 127.0.0.1 signed by it.
- renewed-ca.pem: a second throwaway CA (key discarded).
- renewed-cert.pem / renewed-key.pem: a leaf for the same names signed by it, standing in for a renewed certificate.

Never trust these anywhere else.
