# Security

Docs View opens files from untrusted sources, so parser and sandbox bugs matter.

## Reporting a vulnerability

Please don't post exploit details or malicious sample files in a public issue. Use [**Report a vulnerability**](https://github.com/afrizz19/DocsView/security/advisories/new) to send a private report.

If that page isn't available, open an issue that says only that you have a security report, and the maintainer will arrange a private channel.

## What counts

- Escaping the EPUB sandbox: running scripts, reaching the network, or reading files outside the book
- Memory or CPU exhaustion that gets past the archive limits
- A crafted file that crashes the app instead of showing an error
- Reading or exposing files the user didn't open

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#handling-untrusted-files) describes the protections in place.
