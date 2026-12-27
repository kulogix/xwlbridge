# Contributing

## Build

The default build is pure Rust and has only the wlroots backend. Rust is pinned by `rust-toolchain.toml`.

```sh
cargo build --release --features gnome,xvfb
```

The `gnome` feature adds the GNOME backend. The `xvfb` feature adds the stock engines. Build dependencies per distribution are listed in the install documentation.

## Tests

```sh
cargo test --features gnome,xvfb
cargo test
bash packaging/tests/test_ctl.sh
python3 -m unittest discover -s tools/x11-a11y-proxy/tests -p test_unit.py
```

- The first command runs more than 1800 tests. They need no desktop and no RealVNC. Tests that need Xvfb, Xwayland or a session bus (`dbus-daemon`) are skipped where these are not installed. Three tests depend on real time and can fail on a busy host or in a virtual machine: `the_seats_motion_latency_is_within_a_millisecond_of_xtests`, `workspaces_changed_asks_for_the_workspaces_and_reads_them` and `a_grab_that_ends_with_its_client_leaves_no_press_waiting`. Run them again on their own before you look for a fault. The tests on the testbed (`src/xvfb/reverse/testbed.rs`) have a clock of their own for how long a commit is held back, a pointer lock waits, and the like: it stands still until the test moves it (`advance`).
- `cargo test` runs about 300 tests, those of the default features.
- `test_ctl.sh` checks `xwlbridge-ctl`, `install.sh`, `uninstall.sh` and migrate. It uses fakes only: the machine's own processes, listeners and services (a live `xwlbridge-realvnc.service`, RealVNC's system service) and system-wide installed files (this project's .deb) do not change its results, and it changes nothing outside its temporary directory, so it also runs on a desktop with the live service. System-wide settings files (`/etc/xwlbridge`, RealVNC's `/etc/vnc`) still reach the scripts; the test prints a `note` line for each it finds. CI cannot see a dependence on the machine, so run it once on such a desktop before a release.
- The proxy unit tests need PyGObject with GTK 4 and Atspi typelibs.
- The suites in `contrib/gnome-shell/tests/` run in a container or VM (see [docs/testing.md](docs/testing.md)). They never remove an X socket or lock file they did not make: a live desktop's X clients find it by those. A new suite finds its displays with `xsockets.sh` instead of clearing `/tmp/.X11-unix`; `xsockets_test.sh` (container only) runs most suites up to their gnome-shell beside other X servers and checks those servers' files.
- Container tests in `tools/x11-a11y-proxy/tests/*.sh` need a GNOME test-bed image (see `tools/x11-a11y-proxy/tests/bed/README.md`).

CI runs on GitHub Actions: `cargo fmt --check`, clippy, tests, a release build, `test_ctl.sh` and the proxy unit tests.

## Formatting and lints

```sh
cargo fmt
cargo clippy --all-targets --features gnome,xvfb -- -D warnings
cargo clippy --all-targets --features xvfb -- -D warnings
cargo clippy --all-targets --features gnome -- -D warnings
```

## Commits

- One logical change per commit.
- Say what was tested, and where.

## Documentation

- Every flag a document mentions must exist in `xwlbridge -help`.
- Claims say what was tested and where. Say "not tested" when it was not.

## Licence

xwlbridge is MIT licensed. Contributions are accepted under the same licence.

## Upstream

xwlbridge is based on xwlrvnc by Patrick Gaskin (https://github.com/pgaskin/xwlrvnc). Fixes that apply to upstream's code may be offered there too.
