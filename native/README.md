Vendored FairPlay SAP code: the one part of AirPlay mirroring that can't be reimplemented from a spec. It is a table-driven white-box cipher.

- `playfair/`: playfair, GPL-3.0 (see `playfair/LICENSE.md`), taken unmodified from UxPlay's `lib/playfair`.
- `fairplay_v2/`: FairPlay selector-2 support (UxPlay, LGPL-2.1+, © 2026 Omar Roth), unmodified.
- `fairplay.c`: UxPlay's `fairplay_playfair.c` (LGPL-2.1+), unmodified except for building against the local `fairplay.h` shim, which drops the logger dependency.

Source revision: FDH2/UxPlay @ dcbeb072d537521037d9a3f99e9ce00cf0a93b71.
