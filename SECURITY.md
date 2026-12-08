# Security Policy

## Reporting a vulnerability

Please do not report security vulnerabilities through public GitHub issues, pull
requests or discussions.

Report them privately through GitHub instead:
[Report a vulnerability](https://github.com/Blobscan/blobscan-indexer.rs/security/advisories/new)
(Security tab → Advisories → "Report a vulnerability"). Only the maintainers can see
the report.

Please include:

- The affected indexer version or commit.
- Steps to reproduce, or a proof of concept.
- The impact you expect, and any conditions it depends on (configuration, deployment).

## What to expect

- We acknowledge the report within 3 business days.
- We confirm or rule out the issue, and share our assessment and planned fix, within
  10 business days.
- We fix confirmed issues in a new release and publish a GitHub security advisory,
  with a CVE when it applies. We credit the reporter unless you prefer otherwise.

Please give us a reasonable time to release a fix before you disclose the issue.

## Supported versions

Only the latest release receives security fixes.

## Scope

In scope:

- The indexer in this repository (`blossomlabs/blobscan-indexer` images), including
  how it handles data from beacon and execution nodes and how it authenticates to the
  Blobscan API.
- The indexers we run for blobscan.com and its testnet explorers, for issues in this
  code or in how it is deployed.

Other Blobscan components have their own repositories; report their issues there:

- [blobscan](https://github.com/Blobscan/blobscan)
- [blobscan-ipld](https://github.com/Blobscan/blobscan-ipld)
- [blobscan-helm-charts](https://github.com/Blobscan/blobscan-helm-charts)

Out of scope:

- Denial of service by request volume, and rate-limiting thresholds.
- Data that is public by design (blocks, transactions, blobs and their metadata).
- Reports from automated scanners without a demonstrated impact.
- Social engineering and physical attacks.

## Testing guidelines

When you test against our instances, act in good faith:

- Do not access, modify or delete data that is not yours, and do not degrade the
  service for other users.
- Stop and report as soon as you confirm an issue; do not use it further.
- Do not run high-volume automated scans.

We do not run a bug bounty program.
