# luthier-desktop: the desktop app, with the command line beside it, as the
# .deb and .rpm of the same name. The window is built from the luthier-desktop crate and
# wrapped so it finds the display libraries winit, softbuffer and fontconfig
# open at run time, which NixOS keeps out of any default search path.
{
  lib,
  rustPlatform,
  symlinkJoin,
  makeWrapper,
  pkg-config,
  aws-lc,
  wayland,
  libxkbcommon,
  fontconfig,
  libx11,
  libxcursor,
  libxi,
  libxrandr,
  libxcb,
  makeFontsConf,
  dejavu_fonts,
  versionCheckHook,
  luthier,
}:

let
  workspace = (lib.importTOML ../Cargo.toml).workspace.package;
  window = rustPlatform.buildRustPackage {
    pname = "luthier-desktop";
    inherit (workspace) version;

    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../rustfmt.toml
        ../crates
        ../extras
        ../schemas
        ../packaging/io.github.savashn.Luthier.desktop
        ../packaging/io.github.savashn.Luthier.svg
      ];
    };

    cargoLock.lockFile = ../Cargo.lock;

    # luthier-core links AWS-LC through rustls, as for the command line.
    nativeBuildInputs = [
      makeWrapper
      pkg-config
    ];
    buildInputs = [ aws-lc ];

    cargoBuildFlags = [
      "--package"
      "luthier-desktop"
    ];
    # Headless: the keyboard map against Slint's testing backend, and the
    # worker against extras, offline.
    cargoTestFlags = [
      "--package"
      "luthier-desktop"
    ];

    # The tests click on what the window laid out and scroll it, and with no
    # font text takes no room. The sandbox has neither fonts nor the
    # fontconfig that Slint opens at run time to find them.
    preCheck = ''
      export FONTCONFIG_FILE=${makeFontsConf { fontDirectories = [ dejavu_fonts ]; }}
      export LD_LIBRARY_PATH=${lib.makeLibraryPath [ fontconfig ]}
      # Where fontconfig may write its cache; $HOME is not there to.
      export XDG_CACHE_HOME=$(mktemp -d)
    '';

    # What the library path was is kept for the browser the app opens, which
    # must not be given these libraries.
    postInstall = ''
      wrapProgram $out/bin/luthier-desktop \
        --run 'export LUTHIER_LD_LIBRARY_PATH="''${LD_LIBRARY_PATH-}"' \
        --prefix LD_LIBRARY_PATH : ${
          lib.makeLibraryPath [
            wayland
            libxkbcommon
            fontconfig
            libx11
            libxcursor
            libxi
            libxrandr
            libxcb
          ]
        }
      install -Dm644 packaging/io.github.savashn.Luthier.desktop \
        $out/share/applications/io.github.savashn.Luthier.desktop
      install -Dm644 packaging/io.github.savashn.Luthier.svg \
        $out/share/icons/hicolor/scalable/apps/io.github.savashn.Luthier.svg
    '';

    # `luthier-desktop --version` prints exactly `luthier-desktop <version>`,
    # which the AppImage's self-update reads; it parses its arguments before
    # opening a window, so this needs no display. Named, since the window
    # carries no meta of its own.
    nativeInstallCheckInputs = [ versionCheckHook ];
    versionCheckProgram = "${placeholder "out"}/bin/luthier-desktop";
    doInstallCheck = true;
  };
in
symlinkJoin {
  name = "luthier-desktop-${workspace.version}";
  inherit (workspace) version;
  paths = [
    window
    luthier
  ];

  meta = {
    description = "Desktop app and command line for Linux audio plugins and sample libraries";
    homepage = "https://github.com/savashn/luthier";
    changelog = "https://github.com/savashn/luthier/blob/main/CHANGELOG.md";
    # The window links Slint, GPL-3.0-only; the command line is LGPL.
    license = with lib.licenses; [
      gpl3Plus
      lgpl21Plus
    ];
    mainProgram = "luthier-desktop";
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
    ];
  };
}
