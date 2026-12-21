# Architecture

Batter’s application boundary follows the lifetime of the work. The core owns transient operations and process shutdown. Runledger owns work that must survive process death. Applications own the meaning of provider outcomes and the authority to replay them.

Cargo resolves the package graph for each feature selection. To inspect the default adoption path, run `cargo tree -p batter -e normal`. [Architecture decisions](adr/README.md)

The experimental [flags adapter](adr/017-typed-flags-control-plane.md) captures one view per request, job or periodic run. The catalog evaluates decisions without a clock. The PostgreSQL store owns audited changes and the adapter owns refresh and presence through supervised components.
