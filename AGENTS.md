# Working on the GitHub Collector

- Keep the collector stateless. The ledger owns persistent platform facts.
- Communicate with the ledger directly over the internal network. Report under the ledger-owned platform-sync contract, [ledger:CON-0023](https://github.com/please-behave/ledger/blob/main/why/contracts/ingest/platform-sync.md).
- Never log credentials, including GitHub tokens and authorization headers.
