This directory contains the Rust wrapper from qpdf 0.3.7, published from
ancwrd1/qpdf-rs commit `8b5e45f456c06b4c41bb9cfacd94be5c90e3367c`.
It is distributed here under Apache 2.0. The `qpdf-sys` dependency is still
resolved from the registry.

LocalPDF adds byte-preserving name and dictionary accessors for PDF names that
contain non-UTF-8 bytes. The original string APIs retain their behavior.
