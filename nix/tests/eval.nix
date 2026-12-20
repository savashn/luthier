# programs.luthier, evaluated by real Home Manager: its options type-check,
# its activation block renders, and it installs what it says it does. Nothing
# is built or activated, so it runs in CI (nix.yml) on every change to the
# module; by hand, from the repository's root:
#
#   nix eval --impure --raw --file nix/tests/eval.nix
#
# A check that fails throws, naming what is wrong; otherwise this prints the
# activation block. nix/tests/hm/run.sh is the one that runs what the module
# generates, and needs the network.
let
  flake = builtins.getFlake (toString ../..);
  inherit (flake.inputs) nixpkgs;
  inherit (nixpkgs) lib;
  system = builtins.currentSystem;
  built = flake.packages.${system};
  hm = builtins.fetchTarball "https://github.com/nix-community/home-manager/archive/master.tar.gz";

  configure =
    pkgs: extra:
    (import "${hm}/modules" {
      inherit pkgs;
      configuration = {
        imports = [
          flake.homeManagerModules.default
          extra
        ];
        home.username = "ci";
        home.homeDirectory = "/home/ci";
        home.stateVersion = "25.05";
        programs.luthier = {
          enable = true;
          prune = true;
          packages = [
            "surge"
            {
              id = "lsp-plugins";
              version = "1.2.35";
            }
          ];
          locations.plugins = "/mnt/plugins";
        };
      };
    }).config;

  check = what: ok: lib.assertMsg ok "programs.luthier: ${what}";

  config = configure nixpkgs.legacyPackages.${system} { };

  # A nixpkgs on which the recipe gives another luthier than the flake's, as
  # any configuration's own nixpkgs can. The defaults are still the flake's
  # derivations, which a binary cache of the flake's builds holds.
  elsewhere =
    (configure (import nixpkgs {
      inherit system;
      overlays = [
        (_final: prev: { aws-lc = prev.aws-lc.overrideAttrs { LUTHIER_ELSEWHERE = "1"; }; })
      ];
    }) { }).programs.luthier;

  # A luthier of the user's own: the desktop app is built around it, as it
  # always was, rather than carrying the flake's.
  own = built.luthier.overrideAttrs { LUTHIER_OWN = "1"; };
  withOwn =
    (configure nixpkgs.legacyPackages.${system} { programs.luthier.package = own; }).programs.luthier;

  # Imported a second and a third time, as `sharedModules` and a user's own
  # `imports` can, and by both names: still one module, whose options are
  # declared once.
  twice =
    (configure nixpkgs.legacyPackages.${system} {
      imports = [
        flake.homeManagerModules.luthier
        flake.homeManagerModules.default
      ];
    }).programs.luthier;

  # Not Linux: refused by the module's own assertion, not by a package or
  # attribute that happens to be missing. Home Manager throws a failed
  # assertion as soon as `config` is read, so that is what is caught; the
  # same configuration with the module off evaluates, so the refusal is the
  # module's. Applied in the activation script, so that no systemd unit
  # brings in an assertion of Home Manager's own.
  evaluatesOnDarwin =
    extra:
    (builtins.tryEval
      (configure nixpkgs.legacyPackages.aarch64-darwin {
        imports = [
          { programs.luthier.apply = "activation"; }
          extra
        ];
      }).home.username
    ).success;
in
assert check "the default package is not the flake's own luthier" (
  elsewhere.package.outPath == built.luthier.outPath
);
assert check "the default desktop package is not the flake's own luthier-desktop" (
  elsewhere.desktop.package.outPath == built.luthier-desktop.outPath
);
assert check "the desktop app is not built around the package set" (
  withOwn.desktop.package.outPath != built.luthier-desktop.outPath
);
assert check "imported twice, it is not one module" twice.enable;
assert check "a configuration without it does not evaluate on aarch64-darwin" (evaluatesOnDarwin {
  programs.luthier.enable = lib.mkForce false;
});
assert check "it is not refused on aarch64-darwin" (!evaluatesOnDarwin { });
config.home.activation.luthier.data
