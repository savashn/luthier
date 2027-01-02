# programs.luthier: plugins and sample libraries, declared.
#
# Everything here is applied by running luthier itself during activation,
# rather than by building the plugins as derivations: the manager already
# verifies every download against its manifest's checksum, never runs
# anything from a package, and never writes outside its own directories, and
# doing the same work twice in two languages is how the two drift apart.
#
# What each option turns into:
#
#   packages   a file in the format `luthier export` writes, applied with
#              `luthier import [--prune]`
#   locations  `luthier location set`
#   update     `luthier update` first, so a newly declared package can be
#              found
#   apply      where those run: a systemd user service the switch starts
#              and does not wait for (`background`), or the activation
#              script itself (`activation`)
#   notify     a desktop notification when the service finishes
#
# A failure — no network, a disk that is not mounted — is reported as a
# warning and does not fail the switch: the rest of a Home Manager
# configuration should not depend on a plugin registry being reachable.
#
# Applying in the background exists because installing sample libraries can
# take an hour, and the NixOS module gives activation five minutes before it
# kills it, and the rest of the switch with it. The switch records which
# declaration it wants (`wanted`, a link to the script that applies it); the
# service applies it and records it as done (`applied`) only once every
# step succeeded. So it runs when the declaration changed or the last run
# did not finish, one at a time, since systemd starts a unit only once; a
# switch while it runs leaves it to finish, and it then applies the newest
# declaration before it stops.
#
# The flake passes its own `packages` in (`lib.modules.importApply`), so the
# default packages are the very derivations `nix build github:savashn/luthier`
# gives, built against the flake's nixpkgs, and a binary cache that holds
# those serves a switch too. Evaluated against the configuration's `pkgs`
# instead, they would be built anew on every machine whose nixpkgs differs.
# Without the flake's (on another system, or as `import ./hm-module.nix { }`),
# they are built from the recipe here with `pkgs`.
{
  flakePackages ? { },
}:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  inherit (lib)
    concatMapStrings
    escapeShellArg
    literalExpression
    mkEnableOption
    mkIf
    mkOption
    optionalAttrs
    optionalString
    types
    ;

  cfg = config.programs.luthier;
  built = flakePackages.${pkgs.stdenv.hostPlatform.system} or { };
  toml = pkgs.formats.toml { };
  formatType = types.enum [
    "clap"
    "vst3"
    "lv2"
  ];

  packageType = types.coercedTo types.str (id: { inherit id; }) (
    types.submodule {
      options = {
        id = mkOption {
          type = types.str;
          example = "surge";
          description = "The package ID, as `luthier search` shows it.";
        };
        version = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "1.3.4";
          description = ''
            Hold the package at exactly this version. Applying fails while
            the registry no longer offers it. `null` follows the registry:
            installed at the newest version, and upgraded with
            `luthier upgrade`.
          '';
        };
        formats = mkOption {
          type = types.nullOr (types.listOf formatType);
          default = null;
          example = [ "clap" ];
          description = ''
            Install the package only in these plugin formats. `null`
            installs it in `formats`, or in every format it offers.
          '';
        };
        pin = mkOption {
          type = types.nullOr types.bool;
          default = null;
          description = ''
            `true` pins the package, as `luthier pin`: `luthier upgrade`, and
            Upgrade all in the desktop app, leave it where it is and say so.
            It is pinned at `version`, or without one at the version
            installed. `false` unpins it, as `luthier unpin`. `null` leaves
            the pin as it is, including one made by hand or in the desktop
            app.
          '';
        };
      };
    }
  );

  packagesOption = mkOption {
    type = types.listOf packageType;
    default = [ ];
    example = literalExpression ''
      [
        "surge"
        "lsp-plugins"
        { id = "dragonfly-reverb"; version = "3.2.10"; }
      ]
    '';
    description = ''
      Packages to install: plugins into `~/.clap`, `~/.vst3` and `~/.lv2`,
      sample libraries into the library directory. A plain string is a
      package ID; an attribute set can also hold it at a version.
      Dependencies need not be listed.
    '';
  };

  # The same format `luthier export --loose` writes. A version is a hard
  # requirement where one is given; the timestamp is fixed so the file, and
  # therefore the derivation, only changes when the declaration does.
  declared = toml.generate "luthier-packages.toml" {
    meta = {
      schema = 1;
      luthier = cfg.package.version;
      exported = "1970-01-01T00:00:00Z";
      pinned = false;
    };
    package = map (
      p:
      {
        inherit (p) id;
        reason = "explicit";
      }
      // optionalAttrs (p.version != null) { inherit (p) version; }
      # An empty list drops a choice made by hand or in the desktop app,
      # so `null` installs in `formats`, or every format, as it says.
      // {
        formats = if p.formats == null then [ ] else p.formats;
      }
      // optionalAttrs (p.pin == true && p.version != null) { pin = p.version; }
    ) cfg.packages;
  };

  # luthier finds its state, config and cache through the XDG variables,
  # and neither the user manager nor a switch run by the NixOS module need
  # have the ones a login shell does. Where Home Manager manages them, the
  # values it puts in the session are passed on, so the declaration is
  # applied to the installation an interactive `luthier` reads.
  exe = toString (
    lib.optionals config.xdg.enable [
      "${pkgs.coreutils}/bin/env"
      "XDG_CONFIG_HOME=${escapeShellArg config.xdg.configHome}"
      "XDG_DATA_HOME=${escapeShellArg config.xdg.dataHome}"
      "XDG_CACHE_HOME=${escapeShellArg config.xdg.cacheHome}"
    ]
    ++ [ (lib.getExe cfg.package) ]
  );
  globalFlags = [ "--yes" ] ++ lib.optional (!cfg.systemPlugins) "--no-system-plugins";
  pruneFlag = optionalString cfg.prune " --prune";

  # Applying an empty list only makes sense when it is meant to remove
  # everything; without prune it would ask for nothing and change nothing.
  applies = cfg.packages != [ ] || cfg.prune;

  # A location as a directory: `null` (left alone) and `"default"` (put
  # back) name none the module knows of.
  chosenDir = value: if value == null || value == "default" then null else value;
  pluginsDir = chosenDir cfg.locations.plugins;
  # Where hosts must look for one format: its own directory, or the one
  # beneath `plugins`, or nowhere new.
  formatDir =
    format:
    if chosenDir cfg.locations.${format} != null then
      cfg.locations.${format}
    else if pluginsDir != null then
      "${pluginsDir}/${format}"
    else
      null;

  # The steps, each through a `luthier` function the caller defines, which
  # returns its status: the activation script warns and goes on, the
  # service also remembers that something failed. `--keep-going`, so one
  # package that cannot be installed does not keep every one after it from
  # ever being installed.
  #
  # Nothing is imported while a location could not be set: the disk it
  # names may not be mounted yet, and the import would install into the
  # directory used before — the home disk, on a first run — which is what
  # refusing to create a location exists to prevent. Every step is part of
  # an `||` or an `if`, since activation runs under `set -e`.
  # A pin at a declared version travels in the export file; the others are
  # set once the import has installed what they name.
  pinSteps = concatMapStrings (
    p:
    if p.pin == true && p.version == null then
      "luthier pin ${escapeShellArg p.id} || :\n"
    else if p.pin == false then
      "luthier unpin ${escapeShellArg p.id} || :\n"
    else
      ""
  ) cfg.packages;

  steps = ''
    ${optionalString cfg.update "luthier update || :"}

    ${optionalString (cfg.formats == "all") ''
      luthier formats reset || :
    ''}
    ${optionalString (builtins.isList cfg.formats) ''
      luthier formats set ${lib.escapeShellArgs cfg.formats} || :
    ''}

    locations_set=1
    ${concatMapStrings
      (kind: ''
        luthier location ${
          if cfg.locations.${kind} == "default" then
            "reset ${kind}"
          else
            "set ${kind} ${escapeShellArg cfg.locations.${kind}}"
        } || locations_set=0
      '')
      (
        builtins.filter (kind: cfg.locations.${kind} != null) [
          "cache"
          "libraries"
          "plugins"
          "clap"
          "vst3"
          "lv2"
        ]
      )
    }

    ${optionalString applies ''
      if [ "$locations_set" = 1 ]; then
        luthier import --keep-going ${declared}${pruneFlag} || :
        ${pinSteps}
      else
        echo "luthier: a location could not be set, so nothing is imported" >&2
      fi
    ''}
  '';

  # One declaration, applied: its store path is what `wanted` and `applied`
  # name, so a change to anything it runs — the packages, a flag, luthier
  # itself — is a declaration not yet applied.
  applyScript = pkgs.writeShellScript "luthier-apply" ''
    failed=0
    luthier() {
      ${exe} ${lib.escapeShellArgs globalFlags} "$@" || {
        echo "luthier $*: failed" >&2
        failed=1
        return 1
      }
    }

    ${steps}

    exit "$failed"
  '';

  # Fixed when the configuration is built, not read from $XDG_STATE_HOME:
  # activation writes here and the user service reads, and the two need not
  # share an environment.
  stateDir = escapeShellArg "${config.xdg.stateHome}/luthier/home-manager";

  notifySend =
    urgency: message:
    optionalString cfg.notify ''
      ${pkgs.libnotify}/bin/notify-send --app-name=Luthier --urgency=${urgency} \
        Luthier ${escapeShellArg message} || true
    '';

  # A run that fails is started again this long after, this many times,
  # before it waits for the next login or switch: a network not up yet at
  # login fails one, and a download that keeps failing its checksum should
  # not be fetched again every quarter of an hour.
  retryMinutes = 15;
  retries = 3;
  # The runner's status that asks systemd for another try (EX_TEMPFAIL);
  # 1 is final.
  retryStatus = 75;

  # A run is announced once it has taken this long, so one with nothing to
  # download says nothing, when it starts or when it is done.
  announceAfterSeconds = 60;

  # Applies whatever the last switch declared, until nothing newer is.
  runner = pkgs.writeShellScript "luthier-home-manager" ''
    PATH=${lib.makeBinPath [ pkgs.coreutils ]}
    state=${stateDir}

    # `announced` is left once the user has been told a run is under way,
    # and stays through the retries until a run ends for good, so the try
    # that succeeds says so however quickly it does. One left by a run cut
    # short means the same for the run that finishes it.
    ${optionalString cfg.notify ''
      (
        trap 'kill "$sleeper" 2>/dev/null; exit' TERM
        sleep ${toString announceAfterSeconds} &
        sleeper=$!
        wait "$sleeper"
        if [ ! -e "$state/announced" ]; then
          : > "$state/announced"
          ${notifySend "normal" "Installing the declared packages in the background. You will be told when it is done; journalctl --user -u luthier -f follows it."}
        fi
      ) < /dev/null > /dev/null 2>&1 &
      announcer=$!
    ''}
    # Ends the announcement before the run says how it ended, so it cannot
    # come after: one already under way is let finish.
    quiet() {
      ${if cfg.notify then ''kill "$announcer" 2>/dev/null; wait "$announcer" 2>/dev/null'' else ":"}
    }
    trap quiet EXIT
    announced() {
      quiet
      [ -e "$state/announced" ]
    }

    # How many tries of the declaration `wanted` names have failed since the
    # last login or switch: its first line names the declaration, so one a
    # switch replaced starts again from none.
    # Read with the shell's own `read`: PATH holds coreutils alone.
    failures() {
      declaration= count=
      if [ -f "$state/attempts" ]; then
        { read -r declaration && read -r count; } < "$state/attempts"
      fi
      if [ "$declaration" = "$wanted" ] && [ -n "$count" ]; then
        echo "$count"
      else
        echo 0
      fi
    }

    while :; do
      wanted=$(readlink "$state/wanted") || exit 0
      if [ "$wanted" = "$(cat "$state/applied" 2>/dev/null)" ]; then
        exit 0
      fi
      # The generation that declared it was collected: a switch since has
      # declared something else, or nothing.
      if [ ! -x "$wanted" ]; then
        echo "$wanted is gone; switch again to apply the declaration" >&2
        exit 1
      fi

      # Not applied while it runs: a run cut short, or one that failed after
      # a switch back to what was applied before, has changed the
      # installation since, so that declaration must run again.
      rm -f "$state/applied"
      echo "Applying $wanted"
      if "$wanted"; then
        printf '%s\n' "$wanted" > "$state/applied.new"
        mv "$state/applied.new" "$state/applied"
        rm -f "$state/attempts"
        if [ "$(readlink "$state/wanted")" = "$wanted" ]; then
          echo "The declared packages are installed."
          if announced; then
            ${notifySend "normal" "The declared packages are installed."}
            :
          fi
          rm -f "$state/announced"
          exit 0
        fi
      elif [ "$(readlink "$state/wanted")" = "$wanted" ]; then
        tries=$(($(failures) + 1))
        if [ "$tries" -le ${toString retries} ]; then
          # Replaced whole, as `applied` is: a count cut off halfway would
          # read as none, and the tries would start over.
          printf '%s\n%s\n' "$wanted" "$tries" > "$state/attempts.new"
          mv "$state/attempts.new" "$state/attempts"
          echo "Applying failed; trying again in ${toString retryMinutes} minutes ($tries of ${toString retries})" >&2
          if announced; then
            ${notifySend "normal" "Some packages could not be installed yet; trying again in ${toString retryMinutes} minutes."}
            :
          fi
          exit ${toString retryStatus}
        fi
        rm -f "$state/attempts"
        echo "Applying failed again after ${toString retries} retries; trying again at the next login or switch" >&2
        quiet
        ${notifySend "critical" "Installing the declared packages failed. journalctl --user -u luthier says why."}
        rm -f "$state/announced"
        exit 1
      fi
      # A switch declared something newer meanwhile.
    done
  '';

  # Sets `luthier_verb` to what starts the service at once. While it waits
  # to try again, `start` only queues behind the wait, up to a quarter of
  # an hour; `restart` stops nothing then, since no run is under way.
  pickVerb = systemctl: ''
    if [ "$(${systemctl} --user show --property=SubState --value luthier.service 2>/dev/null)" = auto-restart ]; then
      luthier_verb=restart
    else
      luthier_verb=start
    fi
  '';

  # A login starts it afresh, with every retry to come.
  resume = pkgs.writeShellScript "luthier-resume" ''
    ${pkgs.coreutils}/bin/rm -f ${stateDir}/attempts
    ${pickVerb config.systemd.user.systemctlPath}
    exec ${config.systemd.user.systemctlPath} --user "$luthier_verb" --no-block luthier.service
  '';

  background = cfg.apply == "background";
  systemctl = ''env XDG_RUNTIME_DIR="''${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" ${config.systemd.user.systemctlPath}'';
in
{
  options.programs.luthier = {
    enable = mkEnableOption "Luthier, a package manager for Linux audio plugins and sample libraries";

    package = mkOption {
      type = types.package;
      default = built.luthier or (pkgs.callPackage ./package.nix { });
      defaultText = literalExpression "luthier built from this flake";
      description = "The luthier package to install and to apply the declaration with.";
    };

    desktop = {
      enable = mkEnableOption "the desktop app, `luthier-desktop`, listed in the menu as Luthier, beside the command line";
      package = mkOption {
        type = types.package;
        # Around `package`, whichever it is: with the default one this is the
        # flake's own luthier-desktop, derivation for derivation.
        default =
          if built ? luthier-desktop then
            built.luthier-desktop.override { luthier = cfg.package; }
          else
            pkgs.callPackage ./desktop.nix { luthier = cfg.package; };
        defaultText = literalExpression "the desktop app built from this flake, around `package`";
        description = "The desktop app to install. It carries the command line as well.";
      };
    };

    packages = packagesOption;

    prune = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Remove installed packages the declaration does not list, so the
        installation ends up exactly as declared. Off by default, so enabling the module never removes
        something installed by hand; turn it on once the declaration lists
        everything you want to keep. Files changed since they were installed
        are kept either way.
      '';
    };

    update = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Run `luthier update` before applying, so a newly declared package can
        be found. It asks for the package list each time the declaration is
        applied, which downloads it only when it changed. Off, the list is
        asked for only once a day has passed, as it is by any command.
      '';
    };

    apply = mkOption {
      type = types.enum [
        "background"
        "activation"
      ];
      default = "background";
      description = ''
        Where the declaration is applied.

        `background`
        : In `luthier.service`, a systemd user service the switch starts
          and does not wait for. It runs only when the declaration changed
          or the last run did not finish, one at a time, and after a login
          if a run was cut short. A run that fails is tried again a quarter
          of an hour later, three times. Follow it with
          `journalctl --user -u luthier -f`.

        `activation`
        : During the switch, which waits for every download. The NixOS
          module stops activation after five minutes, so this suits a
          declaration that installs little at a time, or a system without a
          systemd user session.
      '';
    };

    notify = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Desktop notifications from `luthier.service`: once a run has taken a
        minute, again when it is done, and whenever it gives up. A run with
        nothing to download says nothing. Without a notification daemon
        nothing is shown. Only with `apply = "background"`.
      '';
    };

    systemPlugins = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Count plugins installed outside Luthier — by nixpkgs, or by your
        distribution — when deciding whether a sample library has something to
        play it. Off is `--no-system-plugins`.
      '';
    };

    locations =
      let
        location =
          what:
          mkOption {
            type = types.nullOr types.str;
            default = null;
            example = "/mnt/samples";
            description = ''
              Keep ${what} in this directory instead of the default, for
              instance on another disk. It must already exist: Luthier never
              creates it, so an unmounted disk is noticed instead of filled
              underneath. `null` leaves the setting as it is, including one
              made with `luthier location set` or the desktop app;
              `"default"` puts it back where it is by default. Moving a
              location that packages are installed in is refused until they
              are removed.
            '';
          };
      in
      {
        cache = location "downloaded archives";
        libraries = location "sample libraries";
        plugins = location "plugins, in `clap`, `vst3` and `lv2` subdirectories,";
        clap = location "CLAP plugins, wherever the other formats are,";
        vst3 = location "VST3 plugins, wherever the other formats are,";
        lv2 = location "LV2 plugins, wherever the other formats are,";
      };

    formats = mkOption {
      type = types.nullOr (types.either (types.enum [ "all" ]) (types.listOf formatType));
      default = null;
      example = [
        "clap"
        "lv2"
      ];
      description = ''
        The plugin formats a package is installed in when its entry in
        `packages` names none, as `luthier formats set`. `"all"` is every
        format a package offers, as `luthier formats reset`. `null` leaves
        the setting as it is, including one made by hand or in the desktop
        app.
      '';
    };

    setSearchPath = mkOption {
      type = types.bool;
      default = true;
      description = ''
        With `locations.plugins`, or a format's own location, set, export
        `CLAP_PATH`, `VST3_PATH` and
        `LV2_PATH` so hosts find the plugins there, as
        `luthier location search-path` would.
      '';
    };
  };

  config = mkIf cfg.enable {
    # Luthier installs Linux plugins, and applies through a systemd user
    # service: said here rather than as a missing package or attribute.
    assertions = [
      (lib.hm.assertions.assertPlatform "programs.luthier" pkgs lib.platforms.linux)
    ];

    # The desktop app carries the command line, so it replaces it here
    # rather than colliding with it.
    home.packages = [ (if cfg.desktop.enable then cfg.desktop.package else cfg.package) ];

    # CLAP_PATH and VST3_PATH add to a host's own search path, so the
    # directory is simply put in front. LV2_PATH replaces it, so the places
    # a host would otherwise have looked are listed again — the user's
    # ~/.lv2, the Nix profiles and the conventional system directories.
    home.sessionVariables = mkIf cfg.setSearchPath (
      optionalAttrs (formatDir "clap" != null) {
        CLAP_PATH = "${formatDir "clap"}\${CLAP_PATH:+:$CLAP_PATH}";
      }
      // optionalAttrs (formatDir "vst3" != null) {
        VST3_PATH = "${formatDir "vst3"}\${VST3_PATH:+:$VST3_PATH}";
      }
      // optionalAttrs (formatDir "lv2" != null) {
        LV2_PATH = lib.concatStringsSep ":" [
          "${formatDir "lv2"}"
          "\${LV2_PATH:-$HOME/.lv2:$HOME/.nix-profile/lib/lv2:/etc/profiles/per-user/$USER/lib/lv2:/run/current-system/sw/lib/lv2:/usr/lib/lv2:/usr/local/lib/lv2:/usr/lib/${pkgs.stdenv.hostPlatform.parsed.cpu.name}-linux-gnu/lv2:/usr/lib64/lv2:/usr/local/lib64/lv2}"
        ];
      }
    );

    home.activation =
      if background then
        {
          # Before sd-switch starts anything, so a service it starts already
          # reads this declaration rather than the last one.
          luthierDeclare = lib.hm.dag.entryBetween [ "reloadSystemd" ] [ "writeBoundary" ] ''
            run mkdir -p ${stateDir}
            run ln -sfn ${applyScript} ${stateDir}/wanted
          '';

          luthier = lib.hm.dag.entryAfter [ "reloadSystemd" ] ''
            ${pickVerb systemctl}
            if [ "$(readlink ${stateDir}/wanted)" = "$(cat ${stateDir}/applied 2>/dev/null)" ]; then
              verboseEcho "luthier: the declaration is already applied"
            # A switch starts it afresh, with every retry to come, and at
            # once if it was waiting for one.
            elif run rm -f ${stateDir}/attempts \
              && run ${systemctl} --user "$luthier_verb" --no-block luthier.service; then
              echo "luthier: applying the declaration in the background;" \
                "follow it with journalctl --user -u luthier -f"
            else
              warnEcho "luthier: could not start luthier.service; it applies the declaration at the next login"
            fi
          '';
        }
      else
        {
          luthier = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
            luthier() {
              run ${exe} ${lib.escapeShellArgs globalFlags} "$@" || {
                warnEcho "luthier $*: failed; the rest of the switch goes ahead"
                return 1
              }
            }

            ${steps}
          '';
        };

    systemd.user.services = mkIf background {
      luthier = {
        Unit = {
          Description = "Install the packages programs.luthier declares";
          # A switch never stops a run halfway: the run picks up what the
          # switch declared once it is done.
          X-SwitchMethod = "keep-old";
        };
        Service = {
          Type = "oneshot";
          ExecStart = "${runner}";
          # Downloading and unpacking gigabytes is not what the desktop
          # should wait behind.
          Nice = 10;
          # Started again only when the runner asks, with its own status,
          # which it does a bounded number of times. Restart=on-failure would
          # also restart a run the OOM killer took, or one that crashed,
          # every quarter of an hour without end, since neither counts.
          RestartForceExitStatus = retryStatus;
          RestartSec = "${toString retryMinutes}min";
        };
      };

      # Starts it after a login, in case a run was cut short or the switch
      # could not reach the user manager. Not luthier.service itself wanted
      # by default.target: the login, and sd-switch on the first switch,
      # would wait for an hour of downloads.
      luthier-resume = {
        Unit.Description = "Finish installing what programs.luthier declares";
        Service = {
          Type = "oneshot";
          ExecStart = "${resume}";
        };
        Install.WantedBy = [ "default.target" ];
      };
    };
  };
}
