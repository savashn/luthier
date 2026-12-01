.PHONY: build test lint fmt nix-build nix-build-desktop run run-desktop update upgrade flake-update

# Every crate in the workspace, the desktop app included.
build:
	cargo build --workspace

# The whole suite; it is fully offline.
test:
	cargo test --workspace

# Clippy with warnings as errors, as CI runs it.
lint:
	cargo clippy --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

# The command line through the flake, which also runs the suite in the
# Nix sandbox.
nix-build:
	nix build .#luthier -L

nix-build-desktop:
	nix build .#luthier-desktop -L

# Build the command line and run it, with ARGS after it: `make run ARGS="list"`.
# It works under ROOT, never the real ~/.clap and ~/.vst3; override ROOT to
# point it somewhere else.
ROOT ?= /tmp/luthier-test

run:
	nix run .#luthier -L -- --root $(ROOT) $(ARGS)

# Build the desktop app and open it, under ROOT as above.
run-desktop:
	nix run .#luthier-desktop -L -- --root $(ROOT)

# The newest versions Cargo.toml's ranges and the MSRV allow.
update:
	cargo update

# Raise the ranges across major versions too, then lock them. Review the
# diff: zip and sevenz-rust2 change behaviour between majors. fontique is
# left out: it has to stay the version Slint uses (see luthier-desktop/Cargo.toml).
upgrade:
	cargo upgrade --incompatible --exclude fontique
	cargo update

# The flake inputs (nixpkgs and the others) in flake.lock.
flake-update:
	nix flake update
