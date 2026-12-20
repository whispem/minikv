# Certificates

Every minikv node needs a certificate, its private key and the certificate of
the cluster certificate authority (CA). `minikv certs` creates them:

```bash
minikv certs --out ./certs coord-1 coord-2 coord-3 volume-1 volume-2 volume-3
```

It writes `ca.pem` and `ca-key.pem`, then `NAME.pem` and `NAME-key.pem` for each
name. Each name is the host name or the IP address that the other nodes and the
clients use to reach that node; every certificate is also valid for localhost,
127.0.0.1 and ::1. Run it again with the same `--out` to add nodes: it signs the
new certificates with the existing CA.

The private keys are readable by their owner only. Git ignores this directory,
apart from this file: never commit a key. Keep `ca-key.pem` off the nodes.

A node takes its files from `--tls-cert`, `--tls-key` and `--tls-ca`, or from
`MINIKV_TLS_CERT`, `MINIKV_TLS_KEY` and `MINIKV_TLS_CA`. The `minikv` client
only needs the CA certificate.
