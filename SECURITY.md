# Reporting a security issue

Send a private report to [fwx5618177@gmail.com](mailto:fwx5618177@gmail.com) with `[Security] RTP` in the subject. Keep exploit details and sensitive call information out of public issues and pull requests.

## What to include

- The affected commit or image tag and the component involved.
- The deployment layout, enabled transports and authentication settings.
- Minimal steps to reproduce with synthetic data, the observed result and the impact.
- A redacted log excerpt and any temporary mitigation you have tested.

Remove access tokens, database URLs, private keys, Digest values, SDP, SRTP key material, resume headers, phone numbers and participant identifiers. Use generated tones when audio is essential to reproduction. Keep real recordings private.

## Response

We will acknowledge a report within 48 hours and release a patch within seven days of confirming a vulnerability. Maintainers assess the impact and test fixes privately before publishing an advisory.

## Deployment checks

- The [Compose stack](docker-compose.yml) is for Linux loopback testing. Keep `.env` private and use distinct credentials for administration, media and recording.
- Use [media mutual TLS](media-engine/README.md#media-mutual-tls) between hosts. For remote browsers, set `PUBLIC_ORIGIN` to the HTTPS origin and forward `/api/` and `/ws` through a proxy that preserves Host and WebSocket upgrades.
- For [SIP TLS](gateway/src/sip/transport.rs), set `SIP_TRANSPORT=tls`, `SIP_TLS_CERT` and `SIP_TLS_KEY`. Configure `SIP_TLS_CLIENT_CA` for client certificates or `SIP_DIGEST_FILE` for extension authentication. Setting both requires both checks.
- Restrict the PostgreSQL writer and administration endpoints. Limit access to logs, exports and recordings. Review retained files when removing a node.
- Use a disposable database for fault tests. Keep test tokens and traffic separate from live calls.
