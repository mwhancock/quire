Vendored copy of `tjpgd-rs` 0.1.0 from crates.io (MIT, per its manifest; the
published crate carries no licence file). Tests and their assets are omitted.

Local changes: an unused constant was removed, and `src/huffman.rs` rejects a Huffman table with more than 256
codes, which otherwise indexed out of bounds on damaged files.

Arithmetic on damaged data can overflow, so keep `overflow-checks` off for
this package (the firmware release profile already does).
