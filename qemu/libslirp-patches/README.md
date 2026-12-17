# libslirp patches

The macOS QEMU build compiles libslirp from the upstream archive pinned in `pin.env` (`build-macos.sh`,
`build_libslirp`) and applies the patches here, in name order. Homebrew's bottle is not used. The Windows build is
unchanged: it takes MSYS2's libslirp. The concurrent-SSH tests pass on Windows hosts in CI; the burst measured below has
not been run on one.

## Why

libslirp opens each host forwarding socket (`-netdev user,hostfwd=...`) with `listen(s, 1)`. On a macOS host a
connection that overflows that one-slot queue is reset. Concurrent SSH logins into a guest then fail during the
handshake. Measured on macOS 27.2 with a Linux arm64 guest and a burst of 5 rounds of 4 connections: Homebrew's libslirp
4.9.7 reset 155 and 160 of 400 in two runs; with `listen(s, SOMAXCONN)`, 0 of 400, twice.

## When to drop it

Delete this directory, the libslirp pins in `pin.env` and `build_libslirp` (take libslirp from Homebrew again) when both
hold:

- a libslirp release has `SlirpConfig.hostfwd_listen_backlog`, which upstream master has and 4.9.8 lacks;
- the QEMU that devvm builds sets it above 1.

Tracked in bindreams/devvm#271.
