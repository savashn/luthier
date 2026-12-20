# luthier: the command line, built from this repository. The desktop app,
# `luthier-desktop`, is desktop.nix.
#
# Only `luthier` is built: `luthier-registry` is for maintaining
# extras, not for using the manager. The test suite runs as the check phase —
# it is offline by design (the one HTTP server it starts is on localhost), so
# the sandbox is not a reason to skip it.
{
  lib,
  stdenv,
  rustPlatform,
  installShellFiles,
  pkg-config,
  aws-lc,
  cacert,
  versionCheckHook,
}:

let
  workspace = (lib.importTOML ../Cargo.toml).workspace.package;
in
rustPlatform.buildRustPackage {
  pname = "luthier";
  inherit (workspace) version;

  src = lib.fileset.toSource {
    root = ../.;
    # What the build and the suite read: the workspace, extras, which the
    # build embeds and the validator tests against, and the schema a test
    # compares to its source.
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../rustfmt.toml
      ../crates
      ../extras
      ../schemas
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  # aws-lc-sys, under rustls, links nixpkgs' AWS-LC rather than building its
  # own copy. Since 2026-11 nixpkgs exports AWS_LC_SYS_USE_SYSTEM=1 for every
  # Rust package (`cargoUseSystemLibs`), so without one here the build fails
  # outright instead of falling back to the vendored C. aws-lc-sys finds it
  # through pkg-config, and a system install needs no bindgen. The release
  # binaries are built outside Nix and still compile the vendored copy.
  nativeBuildInputs = [
    installShellFiles
    pkg-config
  ];
  buildInputs = [ aws-lc ];

  # The suite's local HTTP server is plain HTTP, but building a client at
  # all needs a CA store, and the sandbox has none.
  nativeCheckInputs = [ cacert ];

  cargoBuildFlags = [
    "--package"
    "luthier"
  ];
  # The desktop app is not part of this package, and needs nothing it tests.
  cargoTestFlags = [
    "--workspace"
    "--exclude"
    "luthier-desktop"
  ];

  # The binary writes its own man page and completions, so they cannot drift
  # from the arguments it actually accepts. Only where the build machine can
  # run it: a cross build would write empty files and fail, so it goes
  # without them, as nixpkgs' installShellFiles asks.
  postInstall = lib.optionalString (stdenv.buildPlatform.canExecute stdenv.hostPlatform) ''
    $out/bin/luthier man > luthier.1
    installManPage luthier.1
    installShellCompletion --cmd luthier \
      --bash <($out/bin/luthier completions bash) \
      --zsh <($out/bin/luthier completions zsh) \
      --fish <($out/bin/luthier completions fish)
  '';

  # `luthier --version` prints exactly `luthier <version>`, which
  # `upgrade --self` reads off every release; this runs the installed
  # binary, with no environment, and fails the build if the version is not
  # in what it prints.
  nativeInstallCheckInputs = [ versionCheckHook ];
  doInstallCheck = true;

  meta = {
    description = "Package manager for Linux audio plugins and sample libraries";
    longDescription = ''
      Installs CLAP, VST3 and LV2 plugins and the sample libraries that play
      in them, from the Open Audio Stack registry and extras, into
      the directories hosts already scan. Nothing is ever run to install a
      package: it is downloaded, checked against its checksum, extracted and
      copied.
    '';
    homepage = "https://github.com/savashn/luthier";
    changelog = "https://github.com/savashn/luthier/blob/main/CHANGELOG.md";
    license = lib.licenses.lgpl21Plus;
    mainProgram = "luthier";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
